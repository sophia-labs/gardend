//! The text layer of an artifact's issues (contract E2a, `plans/2026-12-08-tragoedie-trauerspiel`):
//! an issue's text as blocks with stable addresses, read in the engine by `garden-text` (EPUB,
//! XHTML, HTML, markdown, plain text; no parser pool).
//!
//! **Issues.** An issue is an artifact revision (`artifact_revisions`): bytes that do not change
//! once written. `upload_artifact` records the uploaded bytes as an artifact's first issue. The
//! `issue` argument of the tools here is a revision id, or `latest` (the default): the artifact's
//! current bytes, its live `original/`, reported under the id of the newest revision that holds
//! the same bytes, or under none (`issue: null`) when no revision does, as for a file that came in
//! through the Files route or before E2a.
//!
//! **Storage.** `artifacts/{id}/text-layers/{format}-{sha256}.json`, keyed by what a layer is a
//! function of: the bytes, and the format they are read as (from the issue's MIME type and file
//! name). Issues with the same bytes share one file. The file is derived: `upload_artifact` writes
//! it; a read uses it when present and otherwise derives the layer again from the issue's bytes
//! and stores it (source sync carries only `original/` and `revisions/`, so a graph rebuilt from
//! source has no layers until they are read). A stored layer is never re-derived because the
//! parser changed: anchors are made on an issue's addresses, so a stored layer is the issue's
//! layer, and every layer records the `parser` that made it.

use crate::app_runtime::AppHandle;
use crate::{
    app_error::{AppError, AppResult},
    artifact_kinds::kind_from_mime,
    artifact_revisions::{list_artifact_revisions, read_artifact_revision},
    ids::validate_local_id,
    mcp_utils::{mcp_arg_bool, mcp_arg_string, mcp_arg_usize, mcp_required_graph_id},
    original_file_service::read_artifact_original_file,
    paths::{artifacts_dir, existing_graph_dir},
    storage::{create_dir_all, read_json, write_bytes},
};
use garden_text::{Format, Query, SelectError, TextLayer};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

const TEXT_LAYERS_DIR: &str = "text-layers";
/// Blocks per page of `read_artifact_text` when the caller names no `limit`.
const DEFAULT_PAGE_BLOCKS: usize = 50;
const MAX_PAGE_BLOCKS: usize = 1000;

/// The stored form: the layer and the SHA-256 of the bytes it was read from.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredLayer {
    sha256: String,
    layer: TextLayer,
}

/// One issue's bytes, as read for its text layer.
struct IssueBytes {
    issue: Option<String>,
    sha256: String,
    filename: String,
    mime_type: String,
    bytes: Vec<u8>,
}

/// An issue's text layer, and which issue and bytes it is of.
pub(crate) struct IssueText {
    pub(crate) issue: Option<String>,
    pub(crate) sha256: String,
    pub(crate) filename: String,
    pub(crate) mime_type: String,
    pub(crate) layer: TextLayer,
}

impl IssueText {
    pub(crate) fn kind(&self) -> &'static str {
        kind_from_mime(
            &self.mime_type,
            self.filename
                .rsplit_once('.')
                .map(|(_, extension)| extension),
        )
    }

    /// The counts `upload_artifact` reports.
    pub(crate) fn summary(&self) -> Value {
        let mut divisions = 0usize;
        let mut stack: Vec<&garden_text::Division> = self.layer.divisions.iter().collect();
        while let Some(division) = stack.pop() {
            divisions += 1;
            stack.extend(division.children.iter());
        }
        json!({
            "format": self.layer.format,
            "parser": self.layer.parser,
            "blocks": self.layer.blocks.len(),
            "divisions": divisions,
            "notes": self.layer.note_count(),
            "addressSource": self.layer.address_source,
            "addressCounts": self.layer.address_counts,
            "warnings": self.layer.warnings,
        })
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn format_slug(format: Format) -> &'static str {
    match format {
        Format::Epub => "epub",
        Format::Xhtml => "xhtml",
        Format::Html => "html",
        Format::Markdown => "markdown",
        Format::Text => "text",
    }
}

fn issue_bytes(
    app: &AppHandle,
    graph_id: &str,
    artifact_id: &str,
    issue: Option<&str>,
) -> AppResult<IssueBytes> {
    validate_local_id(artifact_id, "artifactId").map_err(AppError::validation)?;
    let named = issue
        .map(str::trim)
        .filter(|issue| !issue.is_empty() && *issue != "latest");
    if let Some(issue) = named {
        let entries = list_artifact_revisions(app, graph_id, artifact_id)?;
        if !entries.iter().any(|entry| entry.revision_id == issue) {
            let known: Vec<&str> = entries
                .iter()
                .map(|entry| entry.revision_id.as_str())
                .collect();
            return Err(AppError::not_found(format!(
                "issue {issue}: artifact {artifact_id} has no such issue; its issues are: {}",
                if known.is_empty() {
                    "none (send issue \"latest\" to read its current bytes)".to_string()
                } else {
                    known.join(", ")
                }
            )));
        }
        let (manifest, bytes) = read_artifact_revision(app, graph_id, artifact_id, issue)?;
        return Ok(IssueBytes {
            issue: Some(issue.to_string()),
            sha256: sha256_hex(&bytes),
            filename: manifest.filename,
            mime_type: manifest.mime_type,
            bytes,
        });
    }
    let (manifest, bytes) =
        read_artifact_original_file(app, graph_id, artifact_id).map_err(|error| {
            AppError::not_found(format!(
                "artifact {artifact_id}: no stored file in graph {graph_id} ({})",
                error.message_ref()
            ))
        })?;
    let sha256 = sha256_hex(&bytes);
    // Newest first: the newest issue holding these bytes.
    let issue = list_artifact_revisions(app, graph_id, artifact_id)
        .ok()
        .and_then(|entries| {
            entries
                .into_iter()
                .find(|entry| entry.content_hash_sha256 == sha256)
        })
        .map(|entry| entry.revision_id);
    Ok(IssueBytes {
        issue,
        sha256,
        filename: manifest.filename,
        mime_type: manifest.mime_type,
        bytes,
    })
}

fn layer_path(
    app: &AppHandle,
    graph_id: &str,
    artifact_id: &str,
    format: Format,
    sha256: &str,
) -> AppResult<PathBuf> {
    validate_local_id(artifact_id, "artifactId").map_err(AppError::validation)?;
    let graph_dir = existing_graph_dir(app, graph_id).map_err(AppError::not_found)?;
    Ok(artifacts_dir(&graph_dir)
        .join(artifact_id)
        .join(TEXT_LAYERS_DIR)
        .join(format!("{}-{sha256}.json", format_slug(format))))
}

fn store_layer(
    app: &AppHandle,
    graph_id: &str,
    path: &PathBuf,
    stored: &StoredLayer,
) -> AppResult<()> {
    let bytes = serde_json::to_vec(stored)
        .map_err(|error| AppError::serialization(format!("serialize text layer: {error}")))?;
    let _lease =
        crate::crdt_engine::persistence_coordinator::acquire_hot_write_blocking_if_managed(
            app, graph_id,
        )
        .map_err(AppError::storage)?;
    let _flush_guard = crate::cell_durability::write_guard();
    if let Some(dir) = path.parent() {
        create_dir_all(dir)?;
    }
    write_bytes(path, &bytes)
}

/// The text layer of one issue of an artifact (`issue`: a revision id, or `None`/`latest`).
/// Blocking: file reads, perhaps a parse; call it off the async workers.
pub(crate) fn issue_text(
    app: &AppHandle,
    graph_id: &str,
    artifact_id: &str,
    issue: Option<&str>,
) -> AppResult<IssueText> {
    let issue = issue_bytes(app, graph_id, artifact_id, issue)?;
    let Some(format) =
        garden_text::detect_format(&issue.bytes, Some(&issue.filename), Some(&issue.mime_type))
    else {
        return Err(AppError::validation(format!(
            "artifact {artifact_id} ({}, {}) has no text layer: the engine reads EPUB, XHTML, \
             HTML, markdown and plain text",
            issue.filename, issue.mime_type
        )));
    };
    let path = layer_path(app, graph_id, artifact_id, format, &issue.sha256)?;
    if path.is_file() {
        match read_json::<StoredLayer>(&path) {
            Ok(stored) if stored.sha256 == issue.sha256 => {
                return Ok(IssueText {
                    issue: issue.issue,
                    sha256: issue.sha256,
                    filename: issue.filename,
                    mime_type: issue.mime_type,
                    layer: stored.layer,
                });
            }
            Ok(_) => tracing::warn!(
                path = %path.display(),
                "stored text layer names other bytes; deriving it again"
            ),
            Err(error) => tracing::warn!(
                path = %path.display(),
                error = %error.message_ref(),
                "stored text layer is unreadable; deriving it again"
            ),
        }
    }
    let layer = garden_text::derive_as(&issue.bytes, format)
        .map_err(|error| AppError::validation(format!("artifact {artifact_id}: {error}")))?;
    let stored = StoredLayer {
        sha256: issue.sha256.clone(),
        layer,
    };
    if let Err(error) = store_layer(app, graph_id, &path, &stored) {
        // The layer is still the issue's; the next read derives it again.
        tracing::warn!(
            path = %path.display(),
            error = %error.message_ref(),
            "could not store a text layer"
        );
    }
    Ok(IssueText {
        issue: issue.issue,
        sha256: issue.sha256,
        filename: issue.filename,
        mime_type: issue.mime_type,
        layer: stored.layer,
    })
}

async fn issue_text_async(
    app: &AppHandle,
    graph_id: &str,
    artifact_id: &str,
    issue: Option<String>,
) -> AppResult<IssueText> {
    let (app, graph_id, artifact_id) = (app.clone(), graph_id.to_string(), artifact_id.to_string());
    crate::app_runtime::async_runtime::spawn_blocking(move || {
        issue_text(&app, &graph_id, &artifact_id, issue.as_deref())
    })
    .await
    .map_err(|error| AppError::internal(format!("text layer task failed: {error}")))?
}

fn required_artifact_id(args: &Value) -> AppResult<String> {
    mcp_arg_string(args, &["artifactId", "artifact_id"])
        .ok_or_else(|| AppError::validation("artifactId is required"))
}

fn base(graph_id: &str, artifact_id: &str, text: &IssueText) -> serde_json::Map<String, Value> {
    let value = json!({
        "graphId": graph_id,
        "artifactId": artifact_id,
        "issue": text.issue,
        "sha256": text.sha256,
        "kind": text.kind(),
        "format": text.layer.format,
        "parser": text.layer.parser,
    });
    value.as_object().cloned().unwrap_or_default()
}

/// `artifact_outline {artifactId, issue?}`: the division tree with addresses, block and note
/// counts.
pub(super) async fn mcp_local_artifact_outline(app: AppHandle, args: &Value) -> AppResult<Value> {
    let graph_id = mcp_required_graph_id(args).map_err(AppError::validation)?;
    let artifact_id = required_artifact_id(args)?;
    let issue = mcp_arg_string(args, &["issue"]);
    let text = issue_text_async(&app, &graph_id, &artifact_id, issue).await?;
    let mut out = base(&graph_id, &artifact_id, &text);
    out.insert("addressSource".into(), json!(text.layer.address_source));
    out.insert("addressCounts".into(), json!(text.layer.address_counts));
    out.insert("blocks".into(), json!(text.layer.blocks.len()));
    out.insert("notes".into(), json!(text.layer.note_count()));
    out.insert("metadata".into(), json!(text.layer.metadata));
    out.insert("divisions".into(), json!(text.layer.divisions));
    out.insert("warnings".into(), json!(text.layer.warnings));
    Ok(Value::Object(out))
}

/// `read_artifact_text {artifactId, issue?, address? | from/to | division?, format?, limit?,
/// cursor?, includeNotes?, maxChars?}`: blocks in reading order, a page at a time.
pub(super) async fn mcp_local_read_artifact_text(app: AppHandle, args: &Value) -> AppResult<Value> {
    let graph_id = mcp_required_graph_id(args).map_err(AppError::validation)?;
    let artifact_id = required_artifact_id(args)?;
    let issue = mcp_arg_string(args, &["issue"]);
    let format = mcp_arg_string(args, &["format"]).unwrap_or_else(|| "blocks".to_string());
    if format != "blocks" && format != "markdown" {
        return Err(AppError::validation(format!(
            "format: \"{format}\" is not one of \"blocks\", \"markdown\""
        )));
    }
    for key in ["limit", "maxChars", "max_chars"] {
        if args.get(key).is_some_and(|value| !value.is_u64()) {
            return Err(AppError::validation(format!(
                "{key} must be a whole number"
            )));
        }
    }
    for key in ["includeNotes", "include_notes"] {
        if args.get(key).is_some_and(|value| !value.is_boolean()) {
            return Err(AppError::validation(format!("{key} must be true or false")));
        }
    }
    let limit = mcp_arg_usize(args, &["limit"], DEFAULT_PAGE_BLOCKS);
    if limit == 0 || limit > MAX_PAGE_BLOCKS {
        return Err(AppError::validation(format!(
            "limit must be between 1 and {MAX_PAGE_BLOCKS} blocks"
        )));
    }
    let query = Query {
        address: mcp_arg_string(args, &["address"]),
        from: mcp_arg_string(args, &["from"]),
        to: mcp_arg_string(args, &["to"]),
        division: mcp_arg_string(args, &["division"]),
        limit,
        cursor: mcp_arg_string(args, &["cursor"]),
        include_notes: mcp_arg_bool(args, &["includeNotes", "include_notes"], false),
        max_chars: mcp_arg_usize(args, &["maxChars", "max_chars"], 0),
    };
    let text = issue_text_async(&app, &graph_id, &artifact_id, issue).await?;
    let page = garden_text::select(&text.layer, &query).map_err(|error| match error {
        SelectError::UnknownAddress { .. } | SelectError::UnknownDivision { .. } => {
            AppError::not_found(error.to_string())
        }
        _ => AppError::validation(error.to_string()),
    })?;
    let mut out = base(&graph_id, &artifact_id, &text);
    out.insert("selection".into(), json!(page.selection));
    out.insert("matched".into(), json!(page.matched));
    out.insert("returned".into(), json!(page.blocks.len()));
    out.insert("nextCursor".into(), json!(page.next_cursor));
    if format == "markdown" {
        out.insert(
            "addresses".into(),
            json!(page
                .blocks
                .iter()
                .map(|block| block.address.as_str())
                .collect::<Vec<_>>()),
        );
        out.insert(
            "markdown".into(),
            json!(garden_text::render_markdown(&page.blocks, &page.notes)),
        );
    } else {
        out.insert("blocks".into(), json!(page.blocks));
        if query.include_notes {
            out.insert("notes".into(), json!(page.notes));
        }
    }
    Ok(Value::Object(out))
}
