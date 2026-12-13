//! Which agent made a write, on the honor system (2026-12-11, W2).
//!
//! Several agents can share one credential. The credential proves the user
//! (`x-pn-user-id` on a hosted cell, the loopback principal on a desktop) and,
//! on an OAuth connection, the connected app (`x-pn-connected-app`, set by the
//! door from the grant). The agent's own label is only CLAIMED: the caller says
//! it, per call (`agentLabel`) or per session (`x-sophia-agent`), and it is
//! recorded and shown as claimed. Nothing in this module, and nothing that reads
//! what it writes, decides what anyone may do: the label is never an input to
//! authorization.
//!
//! Where it lives:
//!
//! - Payload: at enqueue the request's claim, the proven principal and the app
//!   are stamped into the operation payload under [`AGENT_PAYLOAD_KEY`] (a caller
//!   copy is dropped first), so a journaled operation keeps them.
//! - Y.Doc `agentStamps` map: block id to the last writer of that block.
//! - The write log, `documents/<id>/agent-log.json` beside the document (not in its
//!   Y.Doc, which every editor syncs): one entry per write (`operationId`, `at`, `kind`,
//!   `label`, `app`, `by`), the newest [`LOG_MAX_ENTRIES`] kept. It is a graph file the
//!   durable plane journals and checkpoints with the document, so it survives a restart
//!   and follows the document to the cold tier. History snapshots read it to say who
//!   wrote since the previous snapshot.
//! - Comments: `agentLabel` and `agentApp` next to `authorId`.
//! - History snapshot meta: `agents`.

use crate::app_runtime::AppHandle;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use yrs::types::ToJson;
use yrs::{Any, Doc, Map as YMap, MapRef, ReadTxn, RootRef, Transact, TransactionMut};

/// Server-only payload key; stripped from every caller payload at enqueue.
pub const AGENT_PAYLOAD_KEY: &str = "__gardenAgent";
/// Y.Doc root map: block id -> the last writer of that block.
pub const STAMPS_MAP: &str = "agentStamps";
/// The file, in a document's folder, that holds its write log.
pub const LOG_FILE: &str = "agent-log.json";
const LOG_SCHEMA_VERSION: u32 = 1;
const LOG_MAX_ENTRIES: usize = 500;
const LABEL_MAX_CHARS: usize = 80;

/// The comment fields this module owns (a caller's copies are dropped).
pub const COMMENT_AGENT_FIELDS: [&str; 2] = ["agentLabel", "agentApp"];

/// The operation kinds that stamp.
const STAMPED_KINDS: [&str; 7] = [
    "document.write",
    "document.createOnce",
    "document.editComment",
    "document.editComments",
    "block.insert",
    "block.update",
    "block.editText",
];

/// What the request says about who it is: a label (claimed) and an app (proven
/// by the door, never read from a caller's argument).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AgentClaim {
    pub label: Option<String>,
    pub app: Option<String>,
}

impl AgentClaim {
    pub fn is_empty(&self) -> bool {
        self.label.is_none() && self.app.is_none()
    }
}

tokio::task_local! {
    static AGENT_CLAIM: AgentClaim;
}

/// The claim of the request this task serves, if any.
pub fn current_claim() -> Option<AgentClaim> {
    AGENT_CLAIM.try_with(Clone::clone).ok()
}

/// Run `future` under `claim` (as is, when the claim is empty).
pub async fn claiming<F: Future>(claim: AgentClaim, future: F) -> F::Output {
    if claim.is_empty() {
        future.await
    } else {
        AGENT_CLAIM.scope(claim, future).await
    }
}

/// A label as it is stored: control characters become spaces, runs of white
/// space one space, at most 80 characters, `None` when nothing is left.
pub fn sanitize_label(raw: &str) -> Option<String> {
    let spaced: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let joined = spaced.split_whitespace().collect::<Vec<_>>().join(" ");
    let clipped: String = joined.chars().take(LABEL_MAX_CHARS).collect();
    let trimmed = clipped.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// A label as a request header carries it: percent-encoded UTF-8 (a header
/// value is ASCII), decoded, then cleaned as any label. `%` not followed by two
/// hex digits stays as it is.
pub fn label_from_header(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let decoded = std::str::from_utf8(&bytes[index + 1..index + 3])
                .ok()
                .and_then(|hex| u8::from_str_radix(hex, 16).ok());
            if let Some(byte) = decoded {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    sanitize_label(&String::from_utf8_lossy(&out))
}

/// The per-call label: `agentLabel` (or `agent_label`) in a `tools/call`'s
/// arguments. It is removed from the arguments either way, so no tool sees it.
pub fn take_call_label(params: &mut Value) -> Option<String> {
    let arguments = params.get_mut("arguments")?.as_object_mut()?;
    let first = arguments.remove("agentLabel");
    let second = arguments.remove("agent_label");
    first
        .or(second)
        .as_ref()
        .and_then(Value::as_str)
        .and_then(sanitize_label)
}

/// The claim of one request. A per-call label wins over the session's. The app
/// comes only from the door (`x-pn-connected-app`), and only a hosted cell's
/// verified lease lets the caller pass it.
pub fn claim_of(
    call_label: Option<String>,
    session_label: Option<&str>,
    connected_app: Option<&str>,
    trusted_door: bool,
) -> AgentClaim {
    AgentClaim {
        label: call_label.or_else(|| session_label.and_then(label_from_header)),
        app: connected_app
            .filter(|_| trusted_door)
            .and_then(label_from_header),
    }
}

/// One writer, as history shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotAgent {
    /// What the agent called itself. Claimed, not proven.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The connected app the door proved (an OAuth client name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    /// The proven principal the credential belongs to.
    pub by: String,
}

impl SnapshotAgent {
    pub fn to_json(&self) -> Value {
        json!({ "label": self.label, "app": self.app, "by": self.by, "labelClaimed": self.label.is_some() })
    }

    /// Whether `wanted` names this writer: its label or its app, ignoring case.
    pub fn matches(&self, wanted: &str) -> bool {
        let wanted = wanted.trim();
        !wanted.is_empty()
            && [self.label.as_deref(), self.app.as_deref()]
                .into_iter()
                .flatten()
                .any(|name| name.eq_ignore_ascii_case(wanted))
    }
}

/// Add each of `from` to `into` that it does not hold yet.
pub fn merge_agents(into: &mut Vec<SnapshotAgent>, from: &[SnapshotAgent]) {
    for agent in from {
        if !into.contains(agent) {
            into.push(agent.clone());
        }
    }
}

/// The stamp an operation payload carries, if the enqueue made one.
pub fn stamp_of(payload: &Map<String, Value>) -> Option<SnapshotAgent> {
    let stamp = payload.get(AGENT_PAYLOAD_KEY)?;
    let text = |key: &str| {
        stamp
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    Some(SnapshotAgent {
        label: text("label"),
        app: text("app"),
        by: text("by")?,
    })
}

/// At enqueue: drop any caller copy of the server-only key, then, for a kind
/// that writes, stamp the request's claim with the principal it acts for. Nothing
/// is stamped for an internal write (no request, no claim).
pub fn stamp_payload(app: &AppHandle, kind: &str, payload: &mut Value) {
    let Some(object) = payload.as_object_mut() else {
        return;
    };
    object.remove(AGENT_PAYLOAD_KEY);
    if !STAMPED_KINDS.contains(&kind) {
        return;
    }
    let claim = current_claim().unwrap_or_default();
    let author = crate::comment_authorship::current_comment_author(app);
    if claim.is_empty() && author.id == "local-runtime" {
        return;
    }
    object.insert(
        AGENT_PAYLOAD_KEY.to_string(),
        json!({ "label": claim.label, "app": claim.app, "by": author.id }),
    );
}

/// A stored comment's agent fields: the caller's are dropped; unchanged text
/// keeps what was stored; new text takes the writer's. Run it after
/// `comment_authorship::sign_comment`, with the same `existing`.
pub fn sign_comment_agent(
    data: &mut Map<String, Value>,
    payload: &Map<String, Value>,
    existing: Option<&Map<String, Value>>,
) {
    for field in COMMENT_AGENT_FIELDS {
        data.remove(field);
    }
    if let Some(existing) = existing.filter(|existing| {
        existing.get("authorId").is_some() && existing.get("text") == data.get("text")
    }) {
        for field in COMMENT_AGENT_FIELDS {
            if let Some(value) = existing.get(field) {
                data.insert(field.to_string(), value.clone());
            }
        }
        return;
    }
    if let Some(stamp) = stamp_of(payload) {
        if let Some(label) = stamp.label {
            data.insert("agentLabel".to_string(), json!(label));
        }
        if let Some(app) = stamp.app {
            data.insert("agentApp".to_string(), json!(app));
        }
    }
}

fn any_map(entries: Vec<(&str, Option<&str>)>) -> Any {
    let map: HashMap<String, Any> = entries
        .into_iter()
        .filter_map(|(key, value)| value.map(|value| (key.to_string(), Any::from(value))))
        .collect();
    Any::Map(Arc::new(map))
}

/// Where a document's write log lives: `documents/<id>/agent-log.json` in its graph folder.
#[derive(Debug, Clone)]
pub struct LogSite {
    pub graph_dir: PathBuf,
    pub document_id: String,
}

impl LogSite {
    pub fn new(graph_dir: &Path, document_id: &str) -> Self {
        Self {
            graph_dir: graph_dir.to_path_buf(),
            document_id: document_id.to_string(),
        }
    }

    pub fn path(&self) -> PathBuf {
        agent_log_path(&self.graph_dir, &self.document_id)
    }
}

pub fn agent_log_path(graph_dir: &Path, document_id: &str) -> PathBuf {
    crate::paths::documents_dir(graph_dir)
        .join(document_id)
        .join(LOG_FILE)
}

/// One write in a document's log.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LogEntry {
    pub operation_id: String,
    pub at: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    pub by: String,
}

impl LogEntry {
    fn at_ms(&self) -> u128 {
        self.at.parse::<u128>().unwrap_or(0)
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LogFile {
    #[serde(default)]
    schema_version: u32,
    #[serde(default)]
    entries: Vec<LogEntry>,
}

/// One writer at a time per process: the log is read, extended and written back whole.
static LOG_WRITE: Mutex<()> = Mutex::new(());

fn read_log(path: &Path) -> Vec<LogEntry> {
    if !path.is_file() {
        return Vec::new();
    }
    crate::storage::read_json::<LogFile>(path)
        .map(|file| file.entries)
        .unwrap_or_default()
}

/// Add one entry to a log and keep the newest [`LOG_MAX_ENTRIES`]. An entry with the same operation id replaces the
/// earlier one (a replayed operation does not count twice).
fn extend_log(entries: &mut Vec<LogEntry>, entry: LogEntry) {
    entries.retain(|existing| existing.operation_id != entry.operation_id);
    entries.push(entry);
    if entries.len() > LOG_MAX_ENTRIES {
        // Stable sort: entries with the same time stay in the order they were written.
        entries.sort_by_key(LogEntry::at_ms);
        let overflow = entries.len() - LOG_MAX_ENTRIES;
        entries.drain(..overflow);
    }
}

fn append_log(site: &LogSite, entry: LogEntry) {
    let _guard = LOG_WRITE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = site.path();
    let mut entries = read_log(&path);
    extend_log(&mut entries, entry);
    let file = LogFile {
        schema_version: LOG_SCHEMA_VERSION,
        entries,
    };
    let written = path
        .parent()
        .map(|dir| crate::storage::create_dir_all(dir).map_err(|error| error.to_string()))
        .unwrap_or(Ok(()))
        .and_then(|()| crate::storage::write_json(&path, &file).map_err(|error| error.to_string()));
    if let Err(error) = written {
        // A record of authorship cannot fail a write.
        log::warn!("agent log: could not write {}: {error}", path.display());
    }
}

/// Inside the transaction of a write that changed something: log the write in the document's log file (beside the
/// document, not in its Y.Doc) and stamp the blocks it created or changed (in the Y.Doc). Does nothing when the payload
/// has no stamp. Never refuses: a record of authorship cannot fail a write.
pub fn record_write(
    txn: &mut TransactionMut<'_>,
    site: &LogSite,
    payload: &Value,
    operation_id: &str,
    kind: &str,
    at: &str,
    block_ids: &[String],
) {
    let Some(stamp) = payload.as_object().and_then(stamp_of) else {
        return;
    };
    append_log(
        site,
        LogEntry {
            operation_id: operation_id.to_string(),
            at: at.to_string(),
            kind: kind.to_string(),
            label: stamp.label.clone(),
            app: stamp.app.clone(),
            by: stamp.by.clone(),
        },
    );
    if block_ids.is_empty() {
        return;
    }
    let stamps = MapRef::root(STAMPS_MAP).get_or_create(txn);
    for block_id in block_ids {
        stamps.insert(
            txn,
            block_id.as_str(),
            any_map(vec![
                ("at", Some(at)),
                ("operationId", Some(operation_id)),
                ("label", stamp.label.as_deref()),
                ("app", stamp.app.as_deref()),
                ("by", Some(stamp.by.as_str())),
            ]),
        );
    }
}

fn root_map_json<T: ReadTxn>(txn: &T, name: &str) -> Map<String, Value> {
    let Some(map) = txn.get_map(name) else {
        return Map::new();
    };
    let mut text = String::new();
    map.to_json(txn).to_json(&mut text);
    serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

/// The logged writers strictly after `since_ms` (epoch ms), oldest first, each once.
fn agents_since_in_entries(entries: &[LogEntry], since_ms: u128) -> Vec<SnapshotAgent> {
    let mut rows: Vec<&LogEntry> = entries
        .iter()
        .filter(|entry| entry.at_ms() > since_ms)
        .collect();
    rows.sort_by_key(|entry| entry.at_ms());
    let mut out = Vec::new();
    for entry in rows {
        if entry.by.is_empty() {
            continue;
        }
        let clean = |value: &Option<String>| value.clone().filter(|value| !value.is_empty());
        merge_agents(
            &mut out,
            &[SnapshotAgent {
                label: clean(&entry.label),
                app: clean(&entry.app),
                by: entry.by.clone(),
            }],
        );
    }
    out
}

/// The writers of a document since `since_ms`, read from its log file.
pub fn agents_since_for_document(
    graph_dir: &Path,
    document: &crate::document_types::DocumentRecord,
    since_ms: u128,
) -> Vec<SnapshotAgent> {
    let path = agent_log_path(graph_dir, &document.document_id);
    agents_since_in_entries(&read_log(&path), since_ms)
}

/// The last writer of each block: block id -> {label, app, by, at}.
pub fn block_stamps_in_doc(doc: &Doc) -> Map<String, Value> {
    let txn = doc.transact();
    root_map_json(&txn, STAMPS_MAP)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamped_payload() -> Value {
        json!({
            "text": "x",
            "__gardenAgent": { "label": "Reviewer-2", "app": "Claude", "by": "user:u-1" }
        })
    }

    #[test]
    fn a_label_is_cleaned_and_clipped() {
        assert_eq!(
            sanitize_label("  Reviewer \n 2\t"),
            Some("Reviewer 2".to_string())
        );
        assert_eq!(sanitize_label(" \n\t "), None);
        assert_eq!(
            sanitize_label(&"x".repeat(200)).unwrap().chars().count(),
            80
        );
    }

    #[test]
    fn the_call_label_is_taken_out_of_the_arguments_and_wins_over_the_session() {
        let mut params = json!({ "name": "write_document", "arguments": { "agentLabel": "A1", "documentId": "d" } });
        let label = take_call_label(&mut params);
        assert_eq!(label.as_deref(), Some("A1"));
        assert!(params["arguments"].get("agentLabel").is_none());
        assert_eq!(params["arguments"]["documentId"], "d");

        let claim = claim_of(label, Some("session-agent"), Some("Claude"), true);
        assert_eq!(claim.label.as_deref(), Some("A1"));
        let session_only = claim_of(None, Some("session-agent"), None, true);
        assert_eq!(session_only.label.as_deref(), Some("session-agent"));
    }

    #[test]
    fn the_connected_app_is_taken_only_from_a_trusted_door() {
        assert_eq!(claim_of(None, None, Some("Claude"), false).app, None);
        assert_eq!(
            claim_of(None, None, Some("Claude"), true).app.as_deref(),
            Some("Claude")
        );
    }

    #[test]
    fn a_header_label_is_percent_decoded_then_cleaned() {
        assert_eq!(
            label_from_header("Revisora%20%C3%91"),
            Some("Revisora \u{d1}".to_string())
        );
        assert_eq!(label_from_header("plain-agent"), Some("plain-agent".into()));
        assert_eq!(label_from_header("100%"), Some("100%".into()));
        assert_eq!(label_from_header("%zz%2"), Some("%zz%2".into()));
        assert_eq!(label_from_header("%20%0A"), None);
    }

    #[test]
    fn a_non_string_label_is_ignored() {
        let mut params = json!({ "arguments": { "agentLabel": { "x": 1 } } });
        assert_eq!(take_call_label(&mut params), None);
        assert!(params["arguments"].get("agentLabel").is_none());
    }

    #[test]
    fn a_comment_takes_the_writers_label_and_keeps_it_while_the_text_is_unchanged() {
        let payload = stamped_payload();
        let payload = payload.as_object().unwrap();
        let mut data = json!({ "text": "hello", "agentLabel": "forged", "agentApp": "forged" })
            .as_object()
            .cloned()
            .unwrap();
        sign_comment_agent(&mut data, payload, None);
        assert_eq!(data["agentLabel"], "Reviewer-2");
        assert_eq!(data["agentApp"], "Claude");

        let stored = data.clone();
        let mut stored_with_author = stored.clone();
        stored_with_author.insert("authorId".into(), json!("user:u-1"));
        let mut again = json!({ "text": "hello", "agentLabel": "someone else" })
            .as_object()
            .cloned()
            .unwrap();
        let other = json!({ "__gardenAgent": { "label": "Other", "by": "user:u-1" } });
        sign_comment_agent(
            &mut again,
            other.as_object().unwrap(),
            Some(&stored_with_author),
        );
        assert_eq!(again["agentLabel"], "Reviewer-2");

        let mut changed = json!({ "text": "rewritten" }).as_object().cloned().unwrap();
        sign_comment_agent(
            &mut changed,
            other.as_object().unwrap(),
            Some(&stored_with_author),
        );
        assert_eq!(changed["agentLabel"], "Other");
        assert!(changed.get("agentApp").is_none());
    }

    fn temp_site(document_id: &str) -> (PathBuf, LogSite) {
        let graph_dir =
            std::env::temp_dir().join(format!("sophia-agent-log-{}", uuid::Uuid::new_v4()));
        let site = LogSite::new(&graph_dir, document_id);
        (graph_dir, site)
    }

    fn document_record(document_id: &str) -> crate::document_types::DocumentRecord {
        serde_json::from_value(json!({
            "documentId": document_id, "graphId": "g", "title": "T", "revision": 1,
            "body": "", "origin": "test", "providerId": "test", "localPath": "",
            "rdfSubject": "", "createdAt": "0", "updatedAt": "0", "capabilities": []
        }))
        .expect("a minimal document record")
    }

    #[test]
    fn a_write_is_logged_beside_the_document_and_not_in_the_ydoc_and_history_reads_the_log() {
        let (graph_dir, site) = temp_site("doc-1");
        let doc = Doc::new();
        {
            let mut txn = doc.transact_mut();
            record_write(
                &mut txn,
                &site,
                &stamped_payload(),
                "op-1",
                "block.update",
                "1000",
                &["b1".to_string(), "b2".to_string()],
            );
        }
        {
            let other = json!({ "__gardenAgent": { "label": "Writer-3", "by": "user:u-1" } });
            let mut txn = doc.transact_mut();
            record_write(
                &mut txn,
                &site,
                &other,
                "op-2",
                "block.editText",
                "2000",
                &["b2".to_string()],
            );
        }
        // The Y.Doc carries the block stamps and no log.
        let stamps = block_stamps_in_doc(&doc);
        assert_eq!(stamps["b1"]["label"], "Reviewer-2");
        assert_eq!(stamps["b2"]["label"], "Writer-3");
        assert!(stamps["b2"].get("app").is_none());
        {
            let txn = doc.transact();
            assert!(
                txn.get_map("agentLog").is_none(),
                "no agentLog root in the Y.Doc"
            );
            assert!(txn.get_map(STAMPS_MAP).is_some());
        }
        // The log is in the file beside the document.
        assert!(site.path().is_file());
        assert_eq!(
            site.path(),
            graph_dir.join("documents/doc-1/agent-log.json")
        );
        let entries = read_log(&site.path());
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].operation_id, "op-1");

        // History reads it.
        let record = document_record("doc-1");
        let all = agents_since_for_document(&graph_dir, &record, 0);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].label.as_deref(), Some("Reviewer-2"));
        assert_eq!(all[0].app.as_deref(), Some("Claude"));
        assert_eq!(all[0].by, "user:u-1");
        let later = agents_since_for_document(&graph_dir, &record, 1000);
        assert_eq!(later.len(), 1);
        assert_eq!(later[0].label.as_deref(), Some("Writer-3"));
        // byAgent's matcher over what history read.
        assert!(all[0].matches("reviewer-2"));
        assert!(all[0].matches("CLAUDE"));
        assert!(!all[0].matches("Writer-3"));
        let _ = std::fs::remove_dir_all(&graph_dir);
    }

    #[test]
    fn the_log_survives_a_restart() {
        let (graph_dir, site) = temp_site("doc-1");
        {
            let doc = Doc::new();
            let mut txn = doc.transact_mut();
            record_write(
                &mut txn,
                &site,
                &stamped_payload(),
                "op-1",
                "block.update",
                "1000",
                &[],
            );
        }
        // A new process knows only the folder.
        let reopened = LogSite::new(&graph_dir, "doc-1");
        let entries = read_log(&reopened.path());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].label.as_deref(), Some("Reviewer-2"));
        // A write after the restart extends the same log; a replayed operation id counts once.
        {
            let doc = Doc::new();
            let mut txn = doc.transact_mut();
            record_write(
                &mut txn,
                &reopened,
                &stamped_payload(),
                "op-1",
                "block.update",
                "1000",
                &[],
            );
            record_write(
                &mut txn,
                &reopened,
                &stamped_payload(),
                "op-2",
                "block.update",
                "2000",
                &[],
            );
        }
        assert_eq!(read_log(&reopened.path()).len(), 2);
        let _ = std::fs::remove_dir_all(&graph_dir);
    }

    #[test]
    fn a_payload_without_a_stamp_records_nothing() {
        let (graph_dir, site) = temp_site("doc-1");
        let doc = Doc::new();
        {
            let mut txn = doc.transact_mut();
            record_write(
                &mut txn,
                &site,
                &json!({ "text": "x" }),
                "op-1",
                "block.update",
                "1",
                &["b1".to_string()],
            );
        }
        assert!(!site.path().exists());
        assert!(block_stamps_in_doc(&doc).is_empty());
        let _ = std::fs::remove_dir_all(&graph_dir);
    }

    #[test]
    fn the_log_keeps_the_newest_entries() {
        let (graph_dir, site) = temp_site("doc-1");
        let doc = Doc::new();
        for index in 0..(LOG_MAX_ENTRIES + 5) {
            let mut txn = doc.transact_mut();
            record_write(
                &mut txn,
                &site,
                &stamped_payload(),
                &format!("op-{index}"),
                "block.update",
                &(index + 1).to_string(),
                &[],
            );
        }
        let entries = read_log(&site.path());
        assert_eq!(entries.len(), LOG_MAX_ENTRIES);
        assert!(!entries.iter().any(|entry| entry.operation_id == "op-0"));
        assert!(!entries.iter().any(|entry| entry.operation_id == "op-4"));
        assert!(entries.iter().any(|entry| entry.operation_id == "op-5"));
        assert!(entries
            .iter()
            .any(|entry| entry.operation_id == format!("op-{}", LOG_MAX_ENTRIES + 4)));
        let _ = std::fs::remove_dir_all(&graph_dir);
    }
}
