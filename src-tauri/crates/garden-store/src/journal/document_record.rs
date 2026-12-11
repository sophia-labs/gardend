//! The journal side of a document record (`graphs/{g}/documents/{d}/document.json`): which
//! paths are records, and the record as the journal carries it when a room projection wrote it.
//!
//! A document record is authority (its revision, timestamps, title, origin, capabilities, kind
//! and the Y.Doc state it was projected from) with a derived part: `body`, `tiptapXml`,
//! `tiptapJson`, `tree` and `blocks` are the projection of that Y.Doc state. For a 1.6 MiB
//! document they are 9.6 MB of a 12 MB record. When a room projection writes the record (a text
//! kind, materialized by `materialize_room_document` from exactly the state the record's
//! `ydocUpdateBase64` holds; the write site says so with `hooks::derived_record_scope`), the
//! record is journaled without those five fields ([`strip_document_record`]), with a
//! `journalDerive` marker that carries the BLAKE3 of what was left out. Any other record is
//! journaled whole.
//!
//! The replay side, which makes the fields again from the Y.Doc state, needs the engine's
//! projection: it is `journal::derive::finish_document_record`, in the engine, which gives it to
//! the plane.

use serde_json::{json, Value};

/// The fields of a document record that are the projection of its Y.Doc state.
pub const DERIVED_FIELDS: [&str; 5] = ["body", "tiptapXml", "tiptapJson", "tree", "blocks"];
/// The marker a stripped record carries in the journal (never on disk).
pub const MARKER: &str = "journalDerive";

/// `graphs/{g}/documents/{d}/document.json`.
pub fn is_document_record(rel: &str) -> bool {
    let parts: Vec<&str> = rel.split('/').collect();
    parts.len() == 5
        && parts[0] == "graphs"
        && parts[2] == "documents"
        && parts[4] == "document.json"
}

/// BLAKE3 of the fields as canonical JSON (object keys sorted at every depth): the projection
/// writes a TipTap node's attributes in the order yrs iterates them, which is not the same for
/// two decodes of one state, so only the values are compared.
pub fn digest(fields: &Value) -> String {
    blake3::hash(&serde_json::to_vec(&canonical(fields)).unwrap_or_default())
        .to_hex()
        .to_string()
}

fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut sorted = serde_json::Map::new();
            for key in keys {
                sorted.insert(key.clone(), canonical(&map[key]));
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
        other => other.clone(),
    }
}

/// The derived fields of `record`, in [`DERIVED_FIELDS`] order (`null` where absent).
pub fn derived_values(record: &serde_json::Map<String, Value>) -> Value {
    Value::Array(
        DERIVED_FIELDS
            .iter()
            .map(|key| record.get(*key).cloned().unwrap_or(Value::Null))
            .collect(),
    )
}

/// The record's bytes as the journal carries them: without the derived fields, with the
/// marker. `None` when the bytes are not a record this can strip (then journal them whole).
pub fn strip_document_record(bytes: &[u8]) -> Option<Vec<u8>> {
    let Value::Object(mut record) = serde_json::from_slice::<Value>(bytes).ok()? else {
        return None;
    };
    let state = record.get("ydocUpdateBase64")?.as_str()?;
    if state.is_empty() || record.contains_key(MARKER) {
        return None;
    }
    let left_out = derived_values(&record);
    for key in DERIVED_FIELDS {
        record.remove(key);
    }
    record.insert(
        MARKER.to_string(),
        json!({ "v": 1, "fields": "text", "b3": digest(&left_out) }),
    );
    let mut out = serde_json::to_vec(&Value::Object(record)).ok()?;
    out.push(b'\n');
    Some(out)
}

/// Whether `bytes` are a record as [`strip_document_record`] left it (it carries the marker):
/// replay must make it whole before anything reads it.
pub fn is_stripped(bytes: &[u8]) -> bool {
    matches!(
        serde_json::from_slice::<Value>(bytes),
        Ok(Value::Object(record)) if record.contains_key(MARKER)
    )
}
