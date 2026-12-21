//! Elide selected bodies **after** a complete source pull. No server cache,
//! new authority or shortcut around budgets, room flushes, or repair.
//! Only callers that offer parts from a previous pull understand a partial.
use super::sha256_bytes;
use serde_json::{json, Value};
use std::collections::BTreeMap;

const FORMAT: &str = "sophia.source-parts/1";
const LIMIT: usize = 256;
const MAX_KEY: usize = 1024;

#[derive(Default)]
pub(super) struct Offer(BTreeMap<String, usize>);

fn digest(v: &str) -> bool {
    v.len() == 64 && v.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

fn bounded(v: &str) -> bool {
    !v.is_empty() && v.len() <= MAX_KEY
}

// A reference names a payload, never the metadata around that payload.
// Hash a JSON array of strings and null. No floating point, object key
// order or ambiguity between a delimiter and part of an identifier.
fn key(graph: &str, life: &str, member: &Value) -> Option<String> {
    let id = member["objectId"].as_str()?;
    let kind = member["sourceKind"].as_str()?;
    let local = member["localDigest"].as_str()?;
    let incarnation = member["objectIncarnation"].as_str();
    if !bounded(id)
        || !bounded(kind)
        || !digest(local)
        || !member["objectIncarnation"].is_null() && !incarnation.is_some_and(bounded)
        || member["durable"] != true
    {
        return None;
    }
    let bytes = serde_json::to_vec(&(FORMAT, graph, life, kind, id, incarnation, local)).ok()?;
    Some(sha256_bytes(&bytes))
}

impl Offer {
    pub(super) fn parse(
        args: &Value,
        graph: &str,
        life: Option<&str>,
    ) -> Result<Self, &'static str> {
        let Some(parts) = args.get("knownSourceParts") else {
            return Ok(Self::default());
        };
        if !bounded(graph) || !life.is_some_and(bounded) {
            return Err("knownSourceParts requires a bounded graphId and graphIncarnation");
        }
        let parts = parts
            .as_array()
            .filter(|p| !p.is_empty() && p.len() <= LIMIT)
            .ok_or("offer between 1 and 256 source parts")?;
        let mut known = BTreeMap::new();
        for (index, part) in parts.iter().enumerate() {
            let value = part
                .as_str()
                .filter(|v| digest(v))
                .ok_or("invalid source part key")?;
            if known.insert(value.to_owned(), index).is_some() {
                return Err("duplicate source part key");
            }
        }
        Ok(Self(known))
    }

    pub(super) fn transfer(self, mut bundle: Value) -> Value {
        if self.0.is_empty() || bundle["complete"] != true || bundle["manifest"]["complete"] != true
        {
            return bundle;
        }
        let (Some(graph), Some(life), Some(members)) = (
            bundle["graphId"].as_str(),
            bundle["graphIncarnation"].as_str(),
            bundle["manifest"]["members"].as_array(),
        ) else {
            return bundle;
        };
        if !bounded(graph) || !bounded(life) {
            return bundle;
        }
        let mut slots = Slots::default();
        for member in members {
            let Some(id) = member["objectId"].as_str() else {
                continue;
            };
            if !eligible(id) {
                continue;
            }
            if let Some(index) = key(graph, life, member).and_then(|hash| self.0.get(&hash)) {
                if slots.matches.insert(id.to_owned(), *index).is_some() {
                    return bundle;
                }
            }
        }
        if slots.matches.is_empty() {
            return bundle;
        }

        // Keep all fresh ids, revisions, headers, receipt and conflict
        // records, plus the entire new manifest. The receiver validates
        // against that manifest only after resolving every placeholder.
        slots.hide(
            "legacy-rdf-baseline",
            bundle.pointer_mut("/legacyBaseline/rdfSnapshot/data"),
        );
        slots.hide(
            "rdf-projection-snapshot",
            bundle.pointer_mut("/projectionSnapshot/data"),
        );
        slots.hide("workspace", bundle.pointer_mut("/workspace/updateBase64"));
        slots.hide("semantic-corpus", bundle.get_mut("semanticCorpus"));
        for (name, prefix, id, field) in [
            ("documents", "document:", "documentId", "updateBase64"),
            ("resources", "resource:", "resourceId", "dataBase64"),
            (
                "documentHistory",
                "document-history:",
                "historyId",
                "payload",
            ),
        ] {
            if let Some(rows) = bundle.get_mut(name).and_then(Value::as_array_mut) {
                for row in rows {
                    let Some(row_id) = row[id].as_str().filter(|v| bounded(v)) else {
                        continue;
                    };
                    slots.hide(&format!("{prefix}{row_id}"), row.get_mut(field));
                }
            }
        }
        if slots.reused.is_empty() {
            return bundle;
        }
        bundle["complete"] = Value::Bool(false);
        let mut wire = json!({"transfer": FORMAT, "reused": slots.reused});
        wire["partial"] = bundle;
        wire
    }
}

fn eligible(id: &str) -> bool {
    matches!(
        id,
        "legacy-rdf-baseline" | "rdf-projection-snapshot" | "workspace" | "semantic-corpus"
    ) || id.starts_with("document:")
        || id.starts_with("document-history:")
        || id.starts_with("resource:")
}

#[derive(Default)]
struct Slots {
    matches: BTreeMap<String, usize>,
    reused: Vec<usize>,
}

impl Slots {
    fn hide(&mut self, id: &str, value: Option<&mut Value>) {
        if let (Some(slot), Some(body)) = (self.matches.remove(id), value) {
            if !body.is_null() {
                *body = Value::Null;
                self.reused.push(slot);
            }
        }
    }
}

#[cfg(test)]
mod tests;
