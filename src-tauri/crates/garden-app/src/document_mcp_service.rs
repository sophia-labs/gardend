use crate::app_runtime::AppHandle;
use crate::app_runtime::Manager;
use crate::{
    document_block_rendering::document_blocks_for_read,
    document_export_rendering::document_markdown,
    document_record_store::DocumentSummary,
    document_service::{read_document, read_document_cold, read_graph_document_summaries},
    mcp_utils::{mcp_arg_string, mcp_arg_usize, mcp_required_document_id, mcp_required_graph_id},
    paths::existing_graph_dir,
};

const DEFAULT_LIST_LIMIT: usize = 100;
const MAX_LIST_LIMIT: usize = 500;
const DEFAULT_LIST_BYTES: usize = 64 * 1024;
const MIN_LIST_BYTES: usize = 8 * 1024;
const MAX_LIST_BYTES: usize = 256 * 1024;
const DEFAULT_READ_CHARS: usize = 64 * 1024;
const MAX_READ_CHARS: usize = 256 * 1024;

pub fn mcp_local_list_documents(
    app: AppHandle,
    arguments: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let graph_dir = existing_graph_dir(&app, &mcp_graph_id_argument(arguments))?;
    let mut documents: Vec<_> = read_graph_document_summaries(&graph_dir)?
        .iter()
        .map(|summary| document_summary(summary.as_ref()))
        .collect();
    for row in crate::document_body_availability::unavailable_documents(&graph_dir)? {
        documents.push(serde_json::json!({"documentId":row["documentId"],
            "title":row["metadata"]["title"],"createdAt":row["metadata"]["createdAt"],
            "updatedAt":row["metadata"]["updatedAt"],"revision":null,"blockCount":null,
            "bodyAvailability":{"state":"source-body-unavailable","reason":row["reason"],
                "inventorySha256":row["inventorySha256"]}}));
    }
    documents.sort_by(|left, right| {
        left["title"]
            .as_str()
            .unwrap_or("")
            .to_lowercase()
            .cmp(&right["title"].as_str().unwrap_or("").to_lowercase())
            .then_with(|| {
                left["documentId"]
                    .as_str()
                    .cmp(&right["documentId"].as_str())
            })
    });
    let cursor = decimal_cursor(arguments, "document")?;
    let limit = mcp_arg_usize(arguments, &["limit"], DEFAULT_LIST_LIMIT).clamp(1, MAX_LIST_LIMIT);
    let max_bytes = mcp_arg_usize(arguments, &["maxBytes", "max_bytes"], DEFAULT_LIST_BYTES)
        .clamp(MIN_LIST_BYTES, MAX_LIST_BYTES);
    let total = documents.len();
    let start = cursor.min(total);
    // Linear page fitting (R9): the rows' own sizes once, then a bisection over
    // how many fit, instead of rebuilding and serialising the page per row.
    let candidates: Vec<serde_json::Value> =
        documents.iter().skip(start).take(limit).cloned().collect();
    let sizes = crate::page_fit::row_sizes(&candidates)?;
    let fitted = crate::page_fit::largest_fitting_prefix(&sizes, max_bytes, |count| {
        let candidate_value = document_list_page(
            candidates[..count].to_vec(),
            total,
            start,
            start + count,
            limit,
            max_bytes,
        );
        finalize_document_list_bytes(candidate_value).map(|(_, bytes)| bytes)
    })?;
    let page = candidates[..fitted].to_vec();
    let next = start + page.len();
    let response = document_list_page(page, total, start, next, limit, max_bytes);
    let (response, _) = finalize_document_list_bytes(response)?;
    Ok(response)
}

fn finalize_document_list_bytes(
    mut value: serde_json::Value,
) -> Result<(serde_json::Value, usize), String> {
    loop {
        let bytes = serde_json::to_vec(&value)
            .map_err(|error| format!("serialize bounded document listing: {error}"))?
            .len();
        if value["page"]["serializedBytes"].as_u64() == Some(bytes as u64) {
            return Ok((value, bytes));
        }
        value["page"]["serializedBytes"] = serde_json::json!(bytes);
    }
}

/// The graph a call names, in either spelling and in the order the guards in
/// front of the tools read them; empty when it names none.
fn mcp_graph_id_argument(arguments: &serde_json::Value) -> String {
    crate::mcp_utils::mcp_arg_string(arguments, &["graphId", "graph_id"]).unwrap_or_default()
}

/// Validate authored references against the document's actual block inventory.
/// Shared by convenience writers so a missing target never becomes authority.
pub async fn require_document_target(
    app: &AppHandle,
    graph_id: &str,
    document_id: &str,
    block_id: Option<&str>,
) -> Result<(), String> {
    // Reference validation is a read-only admission check. Do not use the
    // authoring read, which may provision a missing workspace ghost's body.
    let graph_dir = existing_graph_dir(app, graph_id)?;
    crate::document_tombstone_store::require_document_not_tombstoned(&graph_dir, document_id)?;
    let manifest =
        crate::document_paths::document_dir(&graph_dir, document_id)?.join("document.json");
    let workspace = crate::crdt_engine::workspace_ops::workspace_room(app, graph_id, &graph_dir)
        .await
        .map_err(String::from)?;
    let exists = workspace
        .with_doc(|doc| {
            crate::crdt_engine::workspace_ops::document_exists_in_workspace(doc, document_id)
        })
        .await;
    // File-authored legacy documents may predate workspace membership.
    if !exists && !manifest.is_file() {
        return Err(format!(
            "document not found in graph {graph_id}: {document_id}"
        ));
    }
    if let Some(block_id) = block_id {
        let registry = app.state::<crate::crdt_engine::rooms::RoomRegistry>();
        let key = format!("doc:{graph_id}:{document_id}");
        let state_path =
            crate::ydoc_paths::checked_document_ydoc_state_path(&graph_dir, document_id)?;
        let room = match registry.peek(&key).await {
            Some(room) => Some(room),
            None if state_path.is_file() => Some(registry.get_or_create(&key, state_path).await?),
            None => None,
        };
        let authority = if let Some(room) = room {
            // Acknowledgement commits the room, not its debounced record.
            let (epoch, found) = room
                .with_doc_version(|doc| {
                    crate::crdt_engine::projection::materialize_ydoc(doc, document_id)
                        .blocks_json
                        .as_array()
                        .is_some_and(|blocks| blocks.iter().any(|block| block["id"] == block_id))
                })
                .await;
            // An untouched canonical-empty sidecar carries no block authority;
            // it must not hide a legacy file-authored body's inventory.
            (epoch > 0).then_some(found)
        } else {
            None
        };
        let found = if let Some(found) = authority {
            found
        } else {
            // Legacy file-authored documents may have no room authority yet.
            crate::crdt_engine::flush_ops::await_document_projections(
                app.clone(),
                graph_id.to_string(),
                Some(document_id.to_string()),
            )
            .await?;
            let document =
                crate::document_record_store::read_document_record_cold(&graph_dir, &manifest)?;
            document_blocks_for_read(&document)
                .iter()
                .any(|block| block.id == block_id)
        };
        if !found {
            return Err(format!(
                "block not found in {graph_id}/{document_id}: {block_id}"
            ));
        }
    }
    Ok(())
}

fn read_document_includes_comments(arguments: &serde_json::Value) -> bool {
    !matches!(
        arguments
            .get("includeComments")
            .or_else(|| arguments.get("include_comments")),
        Some(serde_json::Value::Bool(false))
    )
}

#[cfg_attr(not(any(test, feature = "test-support")), allow(dead_code))]
pub fn mcp_local_read_document(
    app: AppHandle,
    arguments: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    read_document_with_comments(app, arguments, None)
}

/// `read_document` as the tool serves it: when the document's room is
/// resident, its comments are read from the live Y.Doc (no decode of the
/// persisted history at all); otherwise from the sidecar's bytes.
pub async fn mcp_local_read_document_live(
    app: AppHandle,
    arguments: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let live = if read_document_includes_comments(arguments) {
        match (
            mcp_required_graph_id(arguments),
            mcp_required_document_id(arguments),
        ) {
            (Ok(graph_id), Ok(document_id)) => {
                live_room_comments(&app, &graph_id, &document_id).await
            }
            _ => None,
        }
    } else {
        None
    };
    read_document_with_comments(app, arguments, live)
}

async fn live_room_comments(
    app: &AppHandle,
    graph_id: &str,
    document_id: &str,
) -> Option<Vec<serde_json::Value>> {
    let registry = app.try_state::<crate::crdt_engine::rooms::RoomRegistry>()?;
    let room = registry
        .peek(&format!("doc:{graph_id}:{document_id}"))
        .await?;
    Some(
        room.with_doc(crate::document_comments_read::comments_in_doc)
            .await,
    )
}

fn read_document_with_comments(
    app: AppHandle,
    arguments: &serde_json::Value,
    live_comments: Option<Vec<serde_json::Value>>,
) -> Result<serde_json::Value, String> {
    let graph_id = mcp_required_graph_id(arguments)?;
    let document_id = mcp_required_document_id(arguments)?;
    let format = mcp_arg_string(arguments, &["format"]).unwrap_or_else(|| "xml".to_string());
    let include_comments = read_document_includes_comments(arguments);
    // R4: the history is not read into the record. A document with a sidecar is
    // read cold (content projection only) and its comments decoded from the
    // sidecar's bytes (or taken from the live room); a legacy document whose
    // history is only inline in the manifest keeps the hydrating read.
    let graph_dir = existing_graph_dir(&app, &graph_id)?;
    let has_sidecar = crate::paths::document_ydoc_state_path(&graph_dir, &document_id).is_file();
    let document = if has_sidecar || !include_comments {
        read_document_cold(app, graph_id.clone(), document_id.clone())?
    } else {
        read_document(app, graph_id.clone(), document_id.clone())?
    };
    let blocks = document_blocks_for_read(&document);

    if format == "ids_only" {
        let cursor = decimal_cursor(arguments, "block")?;
        let limit = mcp_arg_usize(arguments, &["limit"], 200).clamp(1, 1_000);
        let total = blocks.len();
        let start = cursor.min(total);
        let block_ids = blocks
            .iter()
            .skip(start)
            .take(limit)
            .map(|block| block.id.clone())
            .collect::<Vec<_>>();
        let next = start + block_ids.len();
        return Ok(serde_json::json!({
            "graph_id": graph_id,
            "document_id": document_id,
            "format": "ids_only",
            "block_ids": block_ids,
            "block_count": total,
            "page": {
                "cursor": start.to_string(),
                "nextCursor": if next >= total { serde_json::Value::Null } else { serde_json::json!(next.to_string()) },
                "limit": limit,
                "returned": next - start,
                "complete": next >= total,
            },
        }));
    }

    let content = match format.as_str() {
        "markdown" => document_markdown(&document),
        "json" => serde_json::to_string_pretty(&serde_json::json!({
            "tiptapJson": document.tiptap_json,
            "tree": document.tree,
            "blocks": document.blocks,
        }))
        .map_err(|error| format!("serialize document json: {error}"))?,
        "xml" => {
            if document.tiptap_xml.trim().is_empty() {
                document.body.clone()
            } else {
                document.tiptap_xml.clone()
            }
        }
        other => return Err(format!("unsupported read_document format: {other}")),
    };

    let total_chars = content.chars().count();
    // A page's `nextCursor` (the shaped answer's name for `nextOffset`) comes back as `cursor`, for every tool that
    // answers one; `offset` stays the explicit name. Block-offset `cursor` is for `ids_only`, handled above.
    let offset = if arguments.get("offset").is_some() {
        mcp_arg_usize(arguments, &["offset"], 0)
    } else {
        decimal_cursor(arguments, "document")?
    }
    .min(total_chars);
    let max_chars = mcp_arg_usize(arguments, &["maxChars", "max_chars"], DEFAULT_READ_CHARS)
        .clamp(1, MAX_READ_CHARS);
    let visible_content = content
        .chars()
        .skip(offset)
        .take(max_chars)
        .collect::<String>();
    let next_offset = offset + visible_content.chars().count();
    let complete = next_offset >= total_chars;

    // R6: the comments of THIS page, plus the document-level count. The whole
    // list used to ride on every page of a long document.
    let all_comments = if !include_comments {
        Vec::new()
    } else if let Some(live) = live_comments {
        live
    } else if has_sidecar {
        crate::document_comments_read::comments_for_read_from_sidecar(&graph_dir, &document_id)
            .unwrap_or_default()
    } else {
        crate::document_comments_read::comments_for_read(&document)
    };
    // `byAgent`: only the comments an agent (its claimed label, or its connected app) wrote.
    let all_comments = match mcp_arg_string(arguments, &["byAgent", "by_agent"]) {
        Some(wanted) => crate::document_comments_read::comments_by_agent(all_comments, &wanted),
        None => all_comments,
    };
    let comment_total = all_comments.len();
    let comments = if all_comments.is_empty() {
        all_comments
    } else {
        crate::document_comments_read::comments_for_page(
            all_comments,
            &content,
            &visible_content,
            offset,
            |block_id| {
                blocks
                    .iter()
                    .find(|block| block.id == block_id)
                    .map(|block| block.content.clone())
            },
        )
    };

    let mut result = serde_json::json!({
        "graph_id": graph_id,
        "document_id": document_id,
        "title": document.title,
        "format": format,
        "content": visible_content,
        "fragment": offset > 0 || !complete,
        "offset": offset,
        "nextOffset": if complete { serde_json::Value::Null } else { serde_json::json!(next_offset) },
        "complete": complete,
        "totalChars": total_chars,
        "maxChars": max_chars,
        "updated_at": document.updated_at,
        "created_at": document.created_at,
        "revision": document.revision,
        "block_count": blocks.len(),
        "rdfTripleCount": document.rdf_triple_count,
        "schemaVersion": document.schema_version,
    });
    if comment_total > 0 {
        // People's notes and highlights on this document (resolved ones
        // included, flagged). `commentCount` is the document's total; `comments`
        // are those anchored in this page's blocks (the unanchored ones come on
        // the first page). Pass includeComments:false to leave them out.
        result["commentCount"] = serde_json::json!(comment_total);
        if !comments.is_empty() {
            result["comments"] = serde_json::Value::Array(comments);
        }
    }
    Ok(result)
}

fn document_summary(document: &DocumentSummary) -> serde_json::Value {
    serde_json::json!({
        "documentId": document.document_id,
        "title": document.title.chars().take(512).collect::<String>(),
        "createdAt": document.created_at,
        "updatedAt": document.updated_at,
        "blockCount": document.block_count,
        "rdfTripleCount": document.rdf_triple_count,
        "schemaVersion": document.schema_version,
    })
}

fn document_list_page(
    documents: Vec<serde_json::Value>,
    total: usize,
    start: usize,
    next: usize,
    limit: usize,
    max_bytes: usize,
) -> serde_json::Value {
    let complete = next >= total;
    serde_json::json!({
        "documents": documents,
        "count": total,
        "page": {
            "cursor": start.to_string(),
            "nextCursor": if complete { serde_json::Value::Null } else { serde_json::json!(next.to_string()) },
            "limit": limit,
            "maxBytes": max_bytes,
            "returned": next - start,
            "complete": complete,
            "serializedBytes": 0,
        },
    })
}

fn decimal_cursor(arguments: &serde_json::Value, label: &str) -> Result<usize, String> {
    let Some(value) = arguments.get("cursor") else {
        return Ok(0);
    };
    if let Some(offset) = value.as_u64() {
        return usize::try_from(offset).map_err(|_| format!("{label} cursor is too large"));
    }
    value
        .as_str()
        .ok_or_else(|| format!("{label} cursor must be a non-negative integer string"))?
        .parse::<usize>()
        .map_err(|_| format!("{label} cursor must be a non-negative integer string"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_graph_id_argument_preserves_route_defaults() {
        assert_eq!(
            mcp_graph_id_argument(&serde_json::json!({ "graph_id": "graph-b" })),
            "graph-b"
        );
        assert_eq!(
            mcp_graph_id_argument(
                &serde_json::json!({ "graph_id": "graph-b", "graphId": "graph-a" })
            ),
            "graph-a"
        );
        assert_eq!(mcp_graph_id_argument(&serde_json::json!({})), "");
        assert_eq!(
            mcp_graph_id_argument(&serde_json::json!({ "graphId": "graph-a" })),
            "graph-a"
        );
    }

    #[test]
    fn decimal_cursor_is_bounded_and_explicit() {
        assert_eq!(
            decimal_cursor(&serde_json::json!({"cursor": "12"}), "document").unwrap(),
            12
        );
        assert!(decimal_cursor(&serde_json::json!({"cursor": -1}), "document").is_err());
    }

    #[test]
    fn document_list_byte_metadata_is_exact() {
        let value = document_list_page(
            vec![serde_json::json!({"title": "x".repeat(10_000)})],
            1,
            0,
            1,
            100,
            DEFAULT_LIST_BYTES,
        );
        let (value, bytes) = finalize_document_list_bytes(value).unwrap();
        assert_eq!(value["page"]["serializedBytes"], bytes);
        assert_eq!(serde_json::to_vec(&value).unwrap().len(), bytes);
    }

    #[test]
    fn bisected_page_fit_matches_the_row_by_row_scan_on_real_pages() {
        let rows: Vec<serde_json::Value> = (0..120)
            .map(|i| {
                serde_json::json!({
                    "documentId": format!("doc-{i}"),
                    "title": "t".repeat(20 + (i * 13) % 90),
                    "createdAt": "1700000000000",
                    "updatedAt": "1700000000001",
                    "blockCount": i,
                    "rdfTripleCount": i * 3,
                    "schemaVersion": 3,
                })
            })
            .collect();
        for max_bytes in [MIN_LIST_BYTES, 10_000, 25_000, DEFAULT_LIST_BYTES] {
            for start in [0usize, 17] {
                let limit = 100;
                let total = rows.len();
                // The scan the bisection replaced.
                let mut scanned = Vec::new();
                for row in rows.iter().skip(start).take(limit) {
                    let mut candidate = scanned.clone();
                    candidate.push(row.clone());
                    let next = start + candidate.len();
                    let value = document_list_page(candidate, total, start, next, limit, max_bytes);
                    let (_, bytes) = finalize_document_list_bytes(value).unwrap();
                    if bytes > max_bytes {
                        break;
                    }
                    scanned.push(row.clone());
                }
                let candidates: Vec<_> = rows.iter().skip(start).take(limit).cloned().collect();
                let sizes = crate::page_fit::row_sizes(&candidates).unwrap();
                let fitted = crate::page_fit::largest_fitting_prefix(&sizes, max_bytes, |count| {
                    let value = document_list_page(
                        candidates[..count].to_vec(),
                        total,
                        start,
                        start + count,
                        limit,
                        max_bytes,
                    );
                    finalize_document_list_bytes(value).map(|(_, bytes)| bytes)
                })
                .unwrap();
                assert_eq!(
                    fitted,
                    scanned.len(),
                    "max_bytes {max_bytes}, start {start}"
                );
            }
        }
    }
}
