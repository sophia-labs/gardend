//! One result envelope for every MCP `tools/call` answer (worklist W5: B14, F5, B23, B25).
//!
//! Tool handlers build their answers by hand, in about fifty files, and for years they wrote
//! most keys twice (`block_id` and `blockId`), timestamps in three formats, and SPARQL values as
//! N-Triples strings. This module is the one place where the answer is made uniform, applied by
//! [`crate::mcp_tool_dispatch::tool_success_result`] to the value the handler returned, before it
//! is serialised into `content[0].text` and `structuredContent`. REST routes that re-serialise a
//! handler's value never pass here, so their shapes do not change.
//!
//! The rules (docs: `plans/2026-12-11-hosted-mcp-worklist/W5-envelope-spec.md`):
//!
//! 1. **camelCase keys.** A snake_case key whose camelCase twin is present is dropped; one without
//!    a twin is renamed. Subtrees that carry user data ([`OPAQUE_KEYS`]) are left as they are.
//! 2. **ISO times.** A key ending in `At` (or `timestamp`, `lastActive`, `lastModified`) holding
//!    epoch milliseconds or seconds, as a number or a digit string, becomes
//!    `2026-12-12T00:21:18.223Z`. Strings that are not all digits pass untouched.
//! 3. **Typed SPARQL.** An object with `resultType`, `variables` and `rows` (the engine's
//!    `SparqlQueryResult`) becomes SPARQL 1.1 Query Results JSON: `head.vars` and
//!    `results.bindings` of `{type, value, datatype?, "xml:lang"?}`.
//! 4. **Lists.** `totalMatches`, `totalBlocks`, `totalDocs` become `total`; `page.nextCursor` is
//!    hoisted to `nextCursor`; a numeric `nextOffset` becomes the string `nextCursor`; the
//!    SPARQL answer's `next` becomes `nextCursor`; `hasMore` and `page.cursor` are dropped.

use serde_json::{Map, Value};

/// Tools whose answers are a protocol, not a result: [`shape_result`] never touches them. Each decision
/// here comes from the audit of the whole catalog (2026-12-12, after Shrubbery's `test:real` failed against
/// the first integration binary):
///
/// - `source_pull`, `source_push`, `source_rebuild`: the offline mirror's sync protocol. The client verifies
///   digests over the bundle's members (manifest, projection snapshot, workspace, `valuationStores` keyed by
///   path); renaming keys or converting times inside them breaks every digest.
/// - `crdt_operation`: its answer is the operation's ledger result, which a replay returns as it was stored.
///   Shaping the first answer but not the replay would make one operation answer in two spellings.
///
/// Considered and left shaped: `flush_crdt` (a plain status), `rdf_dump` and `rdf_load` (their payload is an
/// RDF string, which the shaper does not read), `datasheet_facts` and the other tools with fixed answer keys.
/// Answers that carry user-named or protocol-named maps keep them through [`OPAQUE_KEYS`] instead: `weights`
/// (`get_values`, whose keys are the names `revaluate` takes back) and `predicates` (`emporium_*`, keyed by
/// predicate names).
const UNSHAPED_TOOLS: &[&str] = &[
    "source_pull",
    "source_push",
    "source_rebuild",
    "crdt_operation",
];

/// Whether the answer of `tool` goes out exactly as the handler built it.
pub fn is_unshaped(tool: &str) -> bool {
    UNSHAPED_TOOLS.contains(&tool)
}

/// Keys whose subtree is data, not structure: their contents keep their own key spelling.
const OPAQUE_KEYS: &[&str] = &[
    "weights",
    "predicates",
    "bindings",
    "head",
    "properties",
    "metadata",
    "frontmatter",
    "attributes",
    "marks",
    "extra",
    // What a workflow run handed back (`workflow_run_results`, `latestItems` in a run's view): its keys are the
    // plan's own schema, so `first_seen` stays `first_seen` and a number stays a number.
    "item",
    "latestItems",
];

/// Keys, besides those ending in `At`, that hold a point in time.
const TIME_KEYS: &[&str] = &["timestamp", "lastActive", "lastModified"];

/// Count keys that all mean "how many match, ignoring the limit".
const TOTAL_ALIASES: &[&str] = &["totalMatches", "totalBlocks", "totalDocs"];

/// Shape one tool answer. Pure; never fails (a value it does not understand passes through).
pub fn shape_result(value: Value) -> Value {
    shape(value, false)
}

fn shape(value: Value, opaque: bool) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.into_iter().map(|v| shape(v, opaque)).collect()),
        Value::Object(map) if opaque => Value::Object(
            map.into_iter()
                .map(|(key, value)| (key, shape(value, true)))
                .collect(),
        ),
        Value::Object(map) => shape_object(map),
        other => other,
    }
}

fn shape_object(map: Map<String, Value>) -> Value {
    let map = if is_sparql_solutions(&map) {
        sparql_to_json(map)
    } else {
        map
    };
    let mut out = Map::with_capacity(map.len());
    // Pass 1: keys that are already camelCase (or neither), so a twin is known before a snake
    // key is considered.
    let twins: std::collections::HashSet<String> =
        map.keys().filter(|key| !is_snake(key)).cloned().collect();
    for (key, value) in map {
        let name = if is_snake(&key) {
            let camel = to_camel(&key);
            if twins.contains(&camel) {
                continue; // the camelCase twin carries the value
            }
            camel
        } else {
            key
        };
        let child_opaque = OPAQUE_KEYS.contains(&name.as_str());
        let value = shape(value, child_opaque);
        let value = if is_time_key(&name) {
            iso_time(value)
        } else {
            value
        };
        out.insert(name, value);
    }
    lists(&mut out);
    Value::Object(out)
}

/// Rule 4. Runs on the already-camelCased object.
fn lists(out: &mut Map<String, Value>) {
    for alias in TOTAL_ALIASES {
        if let Some(value) = out.remove(*alias) {
            out.entry("total".to_string()).or_insert(value);
        }
    }
    out.remove("hasMore");
    if let Some(next) = out.remove("nextOffset") {
        let cursor = match next {
            Value::Number(n) => Value::String(n.to_string()),
            Value::String(s) => Value::String(s),
            _ => Value::Null,
        };
        out.entry("nextCursor".to_string()).or_insert(cursor);
    }
    let hoisted = match out.get_mut("page") {
        Some(Value::Object(page)) => {
            page.remove("cursor");
            page.remove("nextCursor")
        }
        _ => None,
    };
    if let Some(next) = hoisted {
        out.entry("nextCursor".to_string()).or_insert(next);
    }
}

fn is_snake(key: &str) -> bool {
    let mut chars = key.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase())
        && key.contains('_')
        && !key.starts_with('_')
        && !key.ends_with('_')
        && !key.contains("__")
        && key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

fn to_camel(key: &str) -> String {
    let mut out = String::with_capacity(key.len());
    let mut upper = false;
    for c in key.chars() {
        if c == '_' {
            upper = true;
        } else if upper {
            out.push(c.to_ascii_uppercase());
            upper = false;
        } else {
            out.push(c);
        }
    }
    out
}

fn is_time_key(name: &str) -> bool {
    (name.len() > 2 && name.ends_with("At")) || TIME_KEYS.contains(&name)
}

/// Epoch milliseconds (13+ digits) or seconds (10 to 12 digits), as a number or a digit string,
/// to `2026-12-12T00:21:18.223Z`. Anything else is returned unchanged.
fn iso_time(value: Value) -> Value {
    let digits: Option<String> = match &value {
        Value::Number(n) => n.as_i64().filter(|v| *v > 0).map(|v| v.to_string()),
        Value::String(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
            Some(s.clone())
        }
        _ => None,
    };
    let Some(digits) = digits else {
        return value;
    };
    let Ok(n) = digits.parse::<i64>() else {
        return value;
    };
    let millis = match digits.len() {
        10..=12 => n.saturating_mul(1000),
        13.. => n,
        _ => return value,
    };
    match chrono::DateTime::from_timestamp_millis(millis) {
        Some(at) => Value::String(at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
        None => value,
    }
}

fn is_sparql_solutions(map: &Map<String, Value>) -> bool {
    map.get("resultType").is_some_and(Value::is_string)
        && map.get("variables").is_some_and(Value::is_array)
        && map.get("rows").is_some_and(Value::is_array)
}

/// Rule 3: SELECT and ASK answers into SPARQL 1.1 Query Results JSON; CONSTRUCT keeps its
/// N-Triples `graph` text.
fn sparql_to_json(mut map: Map<String, Value>) -> Map<String, Value> {
    let variables = map.remove("variables").unwrap_or(Value::Array(vec![]));
    let rows = map.remove("rows").unwrap_or(Value::Array(vec![]));
    let result_type = map
        .get("resultType")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let boolean = map.remove("boolean");
    // The SPARQL answer's own cursor (send the same query with `cursor` set to it).
    if let Some(next) = map.remove("next") {
        map.insert("nextCursor".to_string(), next);
    }
    for key in ["graph", "quadCount", "quad_count"] {
        if map.get(key).is_some_and(Value::is_null) {
            map.remove(key);
        }
    }
    match result_type.as_str() {
        "solutions" => {
            let bindings = rows
                .as_array()
                .map(|rows| rows.iter().map(binding_row).collect::<Vec<_>>())
                .unwrap_or_default();
            map.insert("head".to_string(), serde_json::json!({ "vars": variables }));
            map.insert(
                "results".to_string(),
                serde_json::json!({ "bindings": bindings }),
            );
        }
        "boolean" => {
            map.insert("head".to_string(), serde_json::json!({}));
            map.insert("boolean".to_string(), boolean.unwrap_or(Value::Null));
        }
        _ => {
            // graph: no head, no bindings; keep the text.
        }
    }
    map
}

fn binding_row(row: &Value) -> Value {
    let mut out = Map::new();
    if let Some(row) = row.as_object() {
        for (variable, term) in row {
            if let Some(term) = term.as_str() {
                out.insert(variable.clone(), term_to_json(term));
            }
        }
    }
    Value::Object(out)
}

/// One N-Triples term (as oxigraph prints it) as a SPARQL JSON term.
pub fn term_to_json(raw: &str) -> Value {
    let s = raw.trim();
    if s.starts_with("<<") {
        return serde_json::json!({ "type": "triple", "value": s });
    }
    if let Some(iri) = s.strip_prefix('<').and_then(|rest| rest.strip_suffix('>')) {
        return serde_json::json!({ "type": "uri", "value": iri });
    }
    if let Some(label) = s.strip_prefix("_:") {
        return serde_json::json!({ "type": "bnode", "value": label });
    }
    if let Some(body) = s.strip_prefix('"') {
        // The closing quote is the first one not escaped.
        let mut escaped = false;
        for (at, c) in body.char_indices() {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                let lexical = unescape(&body[..at]);
                let rest = body[at + 1..].trim();
                if let Some(datatype) = rest.strip_prefix("^^<").and_then(|dt| dt.strip_suffix('>'))
                {
                    return serde_json::json!({
                        "type": "literal", "value": lexical, "datatype": datatype
                    });
                }
                if let Some(language) = rest.strip_prefix('@').filter(|l| !l.is_empty()) {
                    return serde_json::json!({
                        "type": "literal", "value": lexical, "xml:lang": language
                    });
                }
                return serde_json::json!({ "type": "literal", "value": lexical });
            }
        }
    }
    serde_json::json!({ "type": "literal", "value": s })
}

/// N-Triples ECHAR and UCHAR escapes undone; an escape outside the grammar is kept as written.
fn unescape(lexical: &str) -> String {
    let mut out = String::with_capacity(lexical.len());
    let mut chars = lexical.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('t') => out.push('\t'),
            Some('b') => out.push('\u{8}'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('f') => out.push('\u{c}'),
            Some('"') => out.push('"'),
            Some('\'') => out.push('\''),
            Some('\\') => out.push('\\'),
            Some(marker @ ('u' | 'U')) => {
                let width = if marker == 'u' { 4 } else { 8 };
                let hex: String = chars.clone().take(width).collect();
                match u32::from_str_radix(&hex, 16)
                    .ok()
                    .filter(|_| hex.len() == width)
                    .and_then(char::from_u32)
                {
                    Some(decoded) => {
                        out.push(decoded);
                        for _ in 0..width {
                            chars.next();
                        }
                    }
                    None => {
                        out.push('\\');
                        out.push(marker);
                    }
                }
            }
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_snake_key_with_a_camel_twin_is_dropped_and_one_without_is_renamed() {
        let shaped = shape_result(json!({
            "document_id": "d", "documentId": "d", "snapshot_id": "s",
            "nested": [{"block_id": "b", "blockId": "b", "text_length": 3}],
        }));
        assert_eq!(
            shaped,
            json!({
                "documentId": "d", "snapshotId": "s",
                "nested": [{"blockId": "b", "textLength": 3}],
            })
        );
    }

    #[test]
    fn user_data_subtrees_keep_their_keys() {
        let shaped = shape_result(json!({
            "properties": {"my_key": 1, "inner": {"a_b": 2}},
            "results": {"bindings": [{"my_var": {"type": "uri", "value": "x"}}]},
        }));
        assert_eq!(shaped["properties"]["my_key"], 1);
        assert_eq!(shaped["properties"]["inner"]["a_b"], 2);
        assert_eq!(shaped["results"]["bindings"][0]["my_var"]["value"], "x");
    }

    #[test]
    fn what_a_run_handed_back_keeps_its_own_keys_and_values() {
        let item =
            json!({"first_seen": 1797034785188u64, "seenAt": 1797034785188u64, "total_docs": 2});
        let shaped = shape_result(json!({
            "results": {
                "run": {"startedAt": 1797034785188u64},
                "steps": [{"items": [{"item": item, "sitting": "s1"}]}],
            },
            "view": {"steps": [{"latestItems": [item]}]},
        }));
        assert_eq!(shaped["results"]["steps"][0]["items"][0]["item"], item);
        assert_eq!(shaped["view"]["steps"][0]["latestItems"][0], item);
        assert_eq!(
            shaped["results"]["run"]["startedAt"],
            "2026-12-12T00:19:45.188Z"
        );
    }

    #[test]
    fn times_become_iso_whether_ms_seconds_number_or_string() {
        let shaped = shape_result(json!({
            "createdAt": "1797034785188",
            "updated_at": 1797034878223u64,
            "grantedAt": 1797034785,
            "lastActive": "1797034785188",
            "restoredAt": "2026-12-12T00:21:18.223Z",
            "label": "1797034785188",
            "format": "1797034785188",
            "zeroAt": 0,
        }));
        assert_eq!(shaped["createdAt"], "2026-12-12T00:19:45.188Z");
        assert_eq!(shaped["updatedAt"], "2026-12-12T00:21:18.223Z");
        assert_eq!(shaped["grantedAt"], "2026-12-12T00:19:45.000Z");
        assert_eq!(shaped["lastActive"], "2026-12-12T00:19:45.188Z");
        assert_eq!(shaped["restoredAt"], "2026-12-12T00:21:18.223Z");
        assert_eq!(shaped["label"], "1797034785188");
        assert_eq!(shaped["format"], "1797034785188");
        assert_eq!(shaped["zeroAt"], 0);
    }

    #[test]
    fn sparql_select_becomes_w3c_json() {
        let shaped = shape_result(json!({
            "resultType": "solutions",
            "variables": ["s", "n", "t", "l"],
            "rows": [{
                "s": "<urn:x:1>",
                "n": "\"4\"^^<http://www.w3.org/2001/XMLSchema#integer>",
                "t": "\"say \\\"hi\\\"\\n\\u00e9\"",
                "l": "\"hola\"@es",
            }, {"s": "_:b0"}],
            "boolean": null, "graph": null, "quadCount": null,
            "warnings": ["w"], "next": "cur", "offset": 0,
        }));
        assert_eq!(shaped["head"]["vars"], json!(["s", "n", "t", "l"]));
        let first = &shaped["results"]["bindings"][0];
        assert_eq!(first["s"], json!({"type": "uri", "value": "urn:x:1"}));
        assert_eq!(
            first["n"],
            json!({"type": "literal", "value": "4",
                   "datatype": "http://www.w3.org/2001/XMLSchema#integer"})
        );
        assert_eq!(first["t"]["value"], "say \"hi\"\n\u{e9}");
        assert_eq!(
            first["l"],
            json!({"type": "literal", "value": "hola", "xml:lang": "es"})
        );
        assert_eq!(
            shaped["results"]["bindings"][1]["s"],
            json!({"type": "bnode", "value": "b0"})
        );
        for gone in ["rows", "variables", "boolean", "graph", "quadCount", "next"] {
            assert!(shaped.get(gone).is_none(), "{gone} should be gone");
        }
        assert_eq!(shaped["nextCursor"], "cur");
        assert_eq!(shaped["warnings"], json!(["w"]));
        assert_eq!(shaped["resultType"], "solutions");
    }

    #[test]
    fn sparql_ask_and_construct() {
        let ask = shape_result(json!({
            "resultType": "boolean", "variables": [], "rows": [], "boolean": true,
            "graph": null, "quadCount": null,
        }));
        assert_eq!(ask["boolean"], true);
        assert_eq!(ask["head"], json!({}));
        let construct = shape_result(json!({
            "resultType": "graph", "variables": [], "rows": [], "boolean": null,
            "graph": "<a> <b> <c> .\n", "quadCount": 3,
        }));
        assert_eq!(construct["graph"], "<a> <b> <c> .\n");
        assert!(construct.get("results").is_none());
        assert_eq!(construct["quadCount"], 3);
    }

    #[test]
    fn lists_get_total_and_next_cursor() {
        let shaped = shape_result(json!({
            "documents": [], "count": 3, "totalMatches": 9,
            "page": {"cursor": "0", "nextCursor": "50", "limit": 50, "complete": false},
        }));
        assert_eq!(shaped["total"], 9);
        assert_eq!(shaped["nextCursor"], "50");
        assert!(shaped["page"].get("nextCursor").is_none());
        assert!(shaped["page"].get("cursor").is_none());
        assert_eq!(shaped["page"]["limit"], 50);

        let read = shape_result(json!({
            "blocks": [], "total_blocks": 18, "has_more": true, "next_offset": 50,
        }));
        assert_eq!(read["total"], 18);
        assert_eq!(read["nextCursor"], "50");
        assert!(read.get("hasMore").is_none());
        assert!(read.get("nextOffset").is_none());
        let last = shape_result(json!({"blocks": [], "has_more": false, "next_offset": null}));
        assert_eq!(last["nextCursor"], Value::Null);
    }

    #[test]
    fn term_parser_handles_each_kind() {
        assert_eq!(
            term_to_json("<urn:a>"),
            json!({"type": "uri", "value": "urn:a"})
        );
        assert_eq!(
            term_to_json("\"plain\""),
            json!({"type": "literal", "value": "plain"})
        );
        assert_eq!(term_to_json("_:b1")["type"], "bnode");
        assert_eq!(term_to_json("<<a b c>>")["type"], "triple");
        assert_eq!(term_to_json("bare")["value"], "bare");
        assert_eq!(term_to_json("\"a\\tb\"")["value"], "a\tb");
        assert_eq!(term_to_json("\"\\ud\"")["value"], "\\ud");
    }
}
