//! What the journal carries of a document record, and what replay rebuilds from it.
//!
//! A document record (`graphs/{g}/documents/{d}/document.json`) is authority (its revision,
//! timestamps, title, origin, capabilities, kind and the Y.Doc state it was projected from)
//! with a derived part: `body`, `tiptapXml`, `tiptapJson`, `tree` and `blocks` are the
//! projection of that Y.Doc state. For a 1.6 MiB document they are 9.6 MB of a 12 MB record.
//!
//! * **Journal side** ([`strip_document_record`]). When a room projection writes the record (a
//!   text kind, materialized by `materialize_room_document` from exactly the state the record's
//!   `ydocUpdateBase64` holds; the write site says so with `hooks::derived_record_scope`), the
//!   record is journaled without those five fields, with a `journalDerive` marker that carries
//!   the BLAKE3 of what was left out. Any other record is journaled whole.
//! * **Replay side** ([`finish_document_record`]). After a record is replayed: a marked record
//!   gets its five fields back from `projection::materialize_ydoc` and
//!   `projection::ydoc_to_tiptap_xml` of its own `ydocUpdateBase64` (the code that made them,
//!   on the same bytes, so the record holds the values the engine wrote: every field byte for
//!   byte, except that a TipTap node's attributes may come out in another order, because yrs
//!   iterates an element's attributes in an order two decodes of one state need not share; a
//!   digest of the values that does not match is logged and the projection is kept), and is
//!   written as the engine writes it (compact JSON and a newline). Then, for every replayed record, the derived files that
//!   hang off it are made true again: the projection side files under `ydocs/documents/{d}/`
//!   are written from the record by `write_document_projection_files`, and the tail marker and
//!   the projection stamp are removed, because they vouch for RDF and files this replay did
//!   not rebuild (the next projection flush, or the RDF seed walk that a replayed `graph.json`
//!   makes stale, repairs them).

use std::path::Path;

use base64::Engine as _;
use serde_json::{json, Value};
use yrs::updates::decoder::Decode;
use yrs::{Doc, Transact, Update};

/// The fields of a document record that are the projection of its Y.Doc state.
const DERIVED_FIELDS: [&str; 5] = ["body", "tiptapXml", "tiptapJson", "tree", "blocks"];
/// The marker a stripped record carries in the journal (never on disk).
const MARKER: &str = "journalDerive";

/// `graphs/{g}/documents/{d}/document.json`.
pub(crate) fn is_document_record(rel: &str) -> bool {
    let parts: Vec<&str> = rel.split('/').collect();
    parts.len() == 5
        && parts[0] == "graphs"
        && parts[2] == "documents"
        && parts[4] == "document.json"
}

/// BLAKE3 of the fields as canonical JSON (object keys sorted at every depth): the projection
/// writes a TipTap node's attributes in the order yrs iterates them, which is not the same for
/// two decodes of one state, so only the values are compared.
fn digest(fields: &Value) -> String {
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

fn derived_values(record: &serde_json::Map<String, Value>) -> Value {
    Value::Array(
        DERIVED_FIELDS
            .iter()
            .map(|key| record.get(*key).cloned().unwrap_or(Value::Null))
            .collect(),
    )
}

/// The record's bytes as the journal carries them: without the derived fields, with the
/// marker. `None` when the bytes are not a record this can strip (then journal them whole).
pub(crate) fn strip_document_record(bytes: &[u8]) -> Option<Vec<u8>> {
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

/// Make the replayed record at `rel` (under `root`) whole, and the derived files that hang off
/// it true again. See the module documentation.
pub(crate) fn finish_document_record(root: &Path, rel: &str) -> Result<(), String> {
    let path = root.join(rel);
    let bytes =
        std::fs::read(&path).map_err(|error| format!("read {}: {error}", path.display()))?;
    let record = match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(record)) if record.contains_key(MARKER) => {
            let filled = fill(record).map_err(|error| format!("{rel}: {error}"))?;
            let mut out = serde_json::to_vec(&filled)
                .map_err(|error| format!("{rel}: serialize the record: {error}"))?;
            out.push(b'\n');
            write_replayed(&path, &out)?;
            Some(filled)
        }
        _ => serde_json::from_slice::<crate::document_types::DocumentRecord>(&bytes).ok(),
    };
    let parts: Vec<&str> = rel.split('/').collect();
    let graph_dir = root.join(parts[0]).join(parts[1]);
    let document_id = parts[3];
    if let Some(record) = &record {
        crate::document_sidecar_store::write_document_projection_files(&graph_dir, record)
            .map_err(|error| format!("{rel}: rebuild the projection side files: {error}"))?;
    }
    for marker in [
        crate::document_history_store::document_tail_commit_path(&graph_dir, document_id),
        crate::document_history_store::document_history_dir(&graph_dir, document_id)
            .join("projection-stamp.json"),
    ] {
        match std::fs::remove_file(&marker) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("remove {}: {error}", marker.display())),
        }
    }
    Ok(())
}

fn write_replayed(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let temp = {
        let mut name = path.as_os_str().to_owned();
        name.push(".journal-tmp");
        std::path::PathBuf::from(name)
    };
    std::fs::write(&temp, bytes).map_err(|error| format!("write {}: {error}", temp.display()))?;
    std::fs::rename(&temp, path)
        .map_err(|error| format!("rename {} into place: {error}", path.display()))
}

/// The record with its derived fields made again from its own `ydocUpdateBase64`, exactly as
/// `materialize_room_document` made them for a text kind.
fn fill(
    mut record: serde_json::Map<String, Value>,
) -> Result<crate::document_types::DocumentRecord, String> {
    let marker = record.remove(MARKER).unwrap_or(Value::Null);
    let document_id = record
        .get("documentId")
        .and_then(Value::as_str)
        .ok_or("the record has no documentId")?
        .to_string();
    let state = record
        .get("ydocUpdateBase64")
        .and_then(Value::as_str)
        .ok_or("a stripped record without ydocUpdateBase64")?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(state)
        .map_err(|error| format!("decode ydocUpdateBase64: {error}"))?;
    let doc = Doc::new();
    {
        let update = Update::decode_v1(&bytes)
            .map_err(|error| format!("decode the Y.Doc state: {error}"))?;
        doc.transact_mut()
            .apply_update(update)
            .map_err(|error| format!("apply the Y.Doc state: {error}"))?;
    }
    let snapshot = crate::crdt_engine::projection::materialize_ydoc(&doc, &document_id);
    let tiptap_xml = crate::crdt_engine::projection::ydoc_to_tiptap_xml(&doc);
    // The same values the room projection put in its save input, through the same types.
    let derived = json!({
        "body": snapshot.body,
        "tiptapXml": tiptap_xml,
        "tiptapJson": snapshot.tiptap_json,
        "tree": snapshot.tree_json,
        "blocks": snapshot.blocks_json,
    });
    let input: crate::document_types::SaveDocumentInput = serde_json::from_value(json!({
        "graphId": record.get("graphId").cloned().unwrap_or(Value::Null),
        "documentId": document_id,
        "title": record.get("title").cloned().unwrap_or(Value::Null),
        "body": derived["body"],
        "tiptapXml": derived["tiptapXml"],
        "tiptapJson": derived["tiptapJson"],
        "tree": derived["tree"],
        "blocks": derived["blocks"],
    }))
    .map_err(|error| format!("assemble the projection: {error}"))?;
    record.insert("body".to_string(), Value::from(input.body));
    record.insert(
        "tiptapXml".to_string(),
        Value::from(input.tiptap_xml.unwrap_or_default()),
    );
    record.insert(
        "tiptapJson".to_string(),
        input.tiptap_json.unwrap_or(Value::Null),
    );
    record.insert(
        "tree".to_string(),
        serde_json::to_value(&input.tree).map_err(|error| format!("the tree: {error}"))?,
    );
    record.insert(
        "blocks".to_string(),
        serde_json::to_value(input.blocks.unwrap_or_default())
            .map_err(|error| format!("the blocks: {error}"))?,
    );
    let filled: crate::document_types::DocumentRecord =
        serde_json::from_value(Value::Object(record))
            .map_err(|error| format!("read the filled record: {error}"))?;
    if let Some(expected) = marker.get("b3").and_then(Value::as_str) {
        let value = serde_json::to_value(&filled)
            .map_err(|error| format!("serialize the filled record: {error}"))?;
        let actual = match &value {
            Value::Object(map) => digest(&derived_values(map)),
            _ => String::new(),
        };
        if actual != expected {
            log::error!(
                "journal replay: document {document_id}'s projection made again from its Y.Doc \
                 state differs from the one journaled (b3 {actual}, journaled {expected}); the \
                 projection is kept"
            );
        }
    }
    Ok(filled)
}
