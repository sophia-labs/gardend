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
//! - Y.Doc `agentLog` map: operation id to one entry per write (`at`, `kind`,
//!   `label`, `app`, `by`), the newest [`LOG_MAX_ENTRIES`] kept. History
//!   snapshots read it to say who wrote since the previous snapshot.
//! - Comments: `agentLabel` and `agentApp` next to `authorId`.
//! - History snapshot meta: `agents`.

use crate::app_runtime::AppHandle;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use yrs::types::ToJson;
use yrs::updates::decoder::Decode;
use yrs::{Any, Doc, Map as YMap, MapRef, ReadTxn, RootRef, Transact, TransactionMut, Update};

/// Server-only payload key; stripped from every caller payload at enqueue.
pub const AGENT_PAYLOAD_KEY: &str = "__gardenAgent";
/// Y.Doc root map: block id -> the last writer of that block.
pub const STAMPS_MAP: &str = "agentStamps";
/// Y.Doc root map: operation id -> one entry per write.
pub const LOG_MAP: &str = "agentLog";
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
        label: call_label.or_else(|| session_label.and_then(sanitize_label)),
        app: connected_app
            .filter(|_| trusted_door)
            .and_then(sanitize_label),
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

/// Inside the transaction of a write that changed something: log the write and
/// stamp the blocks it created or changed. Does nothing when the payload has no
/// stamp. Never refuses: a record of authorship cannot fail a write.
pub fn record_write(
    txn: &mut TransactionMut<'_>,
    payload: &Value,
    operation_id: &str,
    kind: &str,
    at: &str,
    block_ids: &[String],
) {
    let Some(stamp) = payload.as_object().and_then(stamp_of) else {
        return;
    };
    let log = MapRef::root(LOG_MAP).get_or_create(txn);
    log.insert(
        txn,
        operation_id,
        any_map(vec![
            ("at", Some(at)),
            ("kind", Some(kind)),
            ("label", stamp.label.as_deref()),
            ("app", stamp.app.as_deref()),
            ("by", Some(stamp.by.as_str())),
        ]),
    );
    prune_log(txn, &log);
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

fn at_ms(entry: &Value) -> u128 {
    entry
        .get("at")
        .and_then(Value::as_str)
        .and_then(|at| at.parse::<u128>().ok())
        .unwrap_or(0)
}

fn prune_log(txn: &mut TransactionMut<'_>, log: &MapRef) {
    let mut text = String::new();
    log.to_json(&*txn).to_json(&mut text);
    let Some(entries) = serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|value| value.as_object().cloned())
    else {
        return;
    };
    if entries.len() <= LOG_MAX_ENTRIES {
        return;
    }
    let mut keyed: Vec<(u128, String)> = entries
        .iter()
        .map(|(key, entry)| (at_ms(entry), key.clone()))
        .collect();
    keyed.sort();
    let overflow = keyed.len() - LOG_MAX_ENTRIES;
    for (_, key) in keyed.into_iter().take(overflow) {
        log.remove(txn, key.as_str());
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

fn doc_from_bytes(bytes: &[u8]) -> Option<Doc> {
    let update = Update::decode_v1(bytes).ok()?;
    let doc = Doc::new();
    doc.transact_mut().apply_update(update).ok()?;
    Some(doc)
}

/// The writers logged in a Y.Doc strictly after `since_ms` (epoch ms), oldest
/// first, each once.
pub fn agents_since_in_doc(doc: &Doc, since_ms: u128) -> Vec<SnapshotAgent> {
    let txn = doc.transact();
    let entries = root_map_json(&txn, LOG_MAP);
    let mut rows: Vec<&Value> = entries
        .values()
        .filter(|entry| at_ms(entry) > since_ms)
        .collect();
    rows.sort_by_key(|entry| at_ms(entry));
    let mut out = Vec::new();
    for entry in rows {
        let text = |key: &str| {
            entry
                .get(key)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        let Some(by) = text("by") else { continue };
        merge_agents(
            &mut out,
            &[SnapshotAgent {
                label: text("label"),
                app: text("app"),
                by,
            }],
        );
    }
    out
}

/// The writers of a document since `since_ms`, read from its stored Y.Doc.
pub fn agents_since_for_document(
    graph_dir: &std::path::Path,
    document: &crate::document_types::DocumentRecord,
    since_ms: u128,
) -> Vec<SnapshotAgent> {
    use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
    let state_path = crate::paths::document_ydoc_state_path(graph_dir, &document.document_id);
    let bytes = crate::document_sidecar_store::read_ydoc_update_bytes(&state_path)
        .ok()
        .flatten()
        .or_else(|| BASE64_STANDARD.decode(&document.ydoc_update_base64).ok());
    bytes
        .as_deref()
        .and_then(doc_from_bytes)
        .map(|doc| agents_since_in_doc(&doc, since_ms))
        .unwrap_or_default()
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

    #[test]
    fn a_write_is_logged_and_its_blocks_stamped_and_history_reads_the_log() {
        let doc = Doc::new();
        {
            let mut txn = doc.transact_mut();
            record_write(
                &mut txn,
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
                &other,
                "op-2",
                "block.editText",
                "2000",
                &["b2".to_string()],
            );
        }
        let stamps = block_stamps_in_doc(&doc);
        assert_eq!(stamps["b1"]["label"], "Reviewer-2");
        assert_eq!(stamps["b2"]["label"], "Writer-3");
        assert!(stamps["b2"].get("app").is_none());

        let all = agents_since_in_doc(&doc, 0);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].label.as_deref(), Some("Reviewer-2"));
        assert_eq!(all[0].app.as_deref(), Some("Claude"));
        assert_eq!(all[0].by, "user:u-1");
        let later = agents_since_in_doc(&doc, 1000);
        assert_eq!(later.len(), 1);
        assert_eq!(later[0].label.as_deref(), Some("Writer-3"));
        assert!(all[0].matches("reviewer-2"));
        assert!(all[0].matches("CLAUDE"));
        assert!(!all[0].matches("Writer-3"));
    }

    #[test]
    fn a_payload_without_a_stamp_records_nothing() {
        let doc = Doc::new();
        {
            let mut txn = doc.transact_mut();
            record_write(
                &mut txn,
                &json!({ "text": "x" }),
                "op-1",
                "block.update",
                "1",
                &["b1".to_string()],
            );
        }
        assert!(agents_since_in_doc(&doc, 0).is_empty());
        assert!(block_stamps_in_doc(&doc).is_empty());
    }

    #[test]
    fn the_log_keeps_the_newest_entries() {
        let doc = Doc::new();
        for index in 0..(LOG_MAX_ENTRIES + 5) {
            let mut txn = doc.transact_mut();
            record_write(
                &mut txn,
                &stamped_payload(),
                &format!("op-{index}"),
                "block.update",
                &(index + 1).to_string(),
                &[],
            );
        }
        let txn = doc.transact();
        let log = root_map_json(&txn, LOG_MAP);
        assert_eq!(log.len(), LOG_MAX_ENTRIES);
        assert!(!log.contains_key("op-0"));
        assert!(log.contains_key(&format!("op-{}", LOG_MAX_ENTRIES + 4)));
    }
}
