//! The block contract through the real store: every JSON write path runs the
//! one normaliser (document-primitives §2, first slice step 4).
//!
//! The web editor has no container lists and no node for unknown blocks; on
//! open, the collaborative binding deleted whatever its schema rejected
//! (the 2026-09-25 editor list-loss investigation: 24 shapes, senderos lists lost).
//! gardend normalised only `content` strings; `tiptapJson` on
//! `write_document`, `insert_blocks`, `create_document_once` and the `blocks`
//! array stored the caller's JSON verbatim. These tests drive the real MCP
//! handlers against a disposable graph and read the stored document back: a
//! nested bullet/ordered/task list lands as flat `listItem{listType, indent}`,
//! an image inside a paragraph or a list item is hoisted, an unknown block is
//! wrapped as a byte-exact `opaqueBlock`, an unknown mark is kept verbatim —
//! and every rewrite is reported in the write's `warnings` with its node path.
use crate::app_runtime::Manager;
use serde_json::{json, Value};

const GRAPH: &str = "block-contract";

fn with_graph(test: impl FnOnce(crate::app_runtime::AppHandle)) {
    let _serial = crate::test_support::profile_env_serial()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let previous = std::env::var_os("GARDEN_PROFILE_DIR");
    let profile =
        std::env::temp_dir().join(format!("garden-block-contract-{}", uuid::Uuid::new_v4()));
    std::env::set_var("GARDEN_PROFILE_DIR", &profile);
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let app = crate::test_support::build_mock_app_for_tests(true);
        crate::graph_service::create_graph_service(
            &app,
            crate::graph_service::CreateGraphInput {
                graph_id: Some(GRAPH.into()),
                title: "Block contract specimen".into(),
                description: None,
                operation_id: None,
            },
        )
        .unwrap();
        test(app);
    }));
    match previous {
        Some(value) => std::env::set_var("GARDEN_PROFILE_DIR", value),
        None => std::env::remove_var("GARDEN_PROFILE_DIR"),
    }
    let _ = std::fs::remove_dir_all(&profile);
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

fn text(t: &str) -> Value {
    json!({"type": "text", "text": t})
}

fn para(t: &str) -> Value {
    json!({"type": "paragraph", "content": [text(t)]})
}

/// A paragraph as the web editor writes it: its BlockId extension walks every
/// descendant (`doc.descendants`, never stopping at a list item or a cell), so
/// a nested paragraph carries its own `data-block-id` too.
fn para_id(id: &str, t: &str) -> Value {
    json!({"type": "paragraph", "attrs": {"data-block-id": id}, "content": [text(t)]})
}

fn item(children: Vec<Value>) -> Value {
    json!({"type": "listItem", "content": children})
}

/// The unknown block, kept as a value so the test can compare the stored
/// `originalJson` against its exact serialization.
fn callout() -> Value {
    json!({"type": "callout", "attrs": {"data-block-id": "co", "tone": "warn"},
           "content": [para("CALLOUT-TEXT")]})
}

/// One specimen covering every failure class of the list-loss battery that a
/// JSON write can carry: container lists (nested), invalid children, an
/// unknown block, unknown marks.
fn specimen() -> Vec<Value> {
    vec![
        json!({"type": "paragraph", "attrs": {"data-block-id": "anchor"},
               "content": [text("Anchor paragraph stays.")]}),
        json!({"type": "bulletList", "attrs": {"data-block-id": "bl"}, "content": [
            item(vec![para("BULLET-A"), json!({"type": "bulletList", "content": [
                item(vec![para("BULLET-A1")]),
            ]})]),
            item(vec![para("BULLET-B")]),
        ]}),
        json!({"type": "orderedList", "attrs": {"data-block-id": "ol"}, "content": [
            item(vec![para("ORDERED-A")]),
            item(vec![para("ORDERED-B")]),
        ]}),
        json!({"type": "taskList", "attrs": {"data-block-id": "tl"}, "content": [
            {"type": "taskItem", "attrs": {"checked": true}, "content": [para("TASK-A")]},
            {"type": "taskItem", "attrs": {"checked": false}, "content": [para("TASK-B")]},
        ]}),
        json!({"type": "paragraph", "attrs": {"data-block-id": "pimg"}, "content": [
            text("IMG-BEFORE "),
            {"type": "image", "attrs": {"src": "https://example.org/a.png", "alt": "ALT-A"}},
            text(" IMG-AFTER"),
        ]}),
        json!({"type": "listItem", "attrs": {"data-block-id": "li-img", "listType": "bullet", "indent": 0},
               "content": [para("LI-TEXT"),
                   {"type": "image", "attrs": {"src": "https://example.org/b.png", "alt": "ALT-B"}}]}),
        callout(),
        json!({"type": "paragraph", "attrs": {"data-block-id": "pm"}, "content": [
            {"type": "text", "text": "KBD-TEXT", "marks": [{"type": "kbd"}]},
            text(" and "),
            {"type": "text", "text": "SUP-TEXT", "marks": [{"type": "superscript"}, {"type": "bold"}]},
        ]}),
    ]
}

fn walk<'a>(node: &'a Value, out: &mut Vec<&'a Value>) {
    out.push(node);
    for child in node["content"].as_array().into_iter().flatten() {
        walk(child, out);
    }
}

fn nodes(doc: &Value) -> Vec<&Value> {
    let mut out = Vec::new();
    walk(doc, &mut out);
    out
}

fn node_text(node: &Value) -> String {
    if node["type"] == "text" {
        return node["text"].as_str().unwrap_or("").to_string();
    }
    node["content"]
        .as_array()
        .into_iter()
        .flatten()
        .map(node_text)
        .collect()
}

/// Match the MCP read fence before observing a disposable record or RDF.
async fn await_projection(app: &crate::app_runtime::AppHandle, document_id: Option<&str>) {
    crate::crdt_engine::flush_ops::await_document_projections(
        app.clone(),
        GRAPH.to_string(),
        document_id.map(str::to_string),
    )
    .await
    .unwrap();
}

async fn stored(app: &crate::app_runtime::AppHandle, document_id: &str) -> Value {
    await_projection(app, Some(document_id)).await;
    let read = crate::document_mcp_service::mcp_local_read_document(
        app.clone(),
        &json!({"graph_id": GRAPH, "document_id": document_id, "format": "json", "maxChars": 1_000_000}),
    )
    .unwrap();
    let parsed: Value = serde_json::from_str(read["content"].as_str().unwrap()).unwrap();
    parsed["tiptapJson"].clone()
}

async fn markdown(app: &crate::app_runtime::AppHandle, document_id: &str) -> String {
    await_projection(app, Some(document_id)).await;
    crate::document_mcp_service::mcp_local_read_document(
        app.clone(),
        &json!({"graph_id": GRAPH, "document_id": document_id, "format": "markdown", "maxChars": 1_000_000}),
    )
    .unwrap()["content"]
        .as_str()
        .unwrap()
        .to_string()
}

fn warnings(result: &Value) -> Vec<String> {
    result["warnings"]
        .as_array()
        .unwrap_or_else(|| panic!("write result carries no warnings array: {result}"))
        .iter()
        .map(|w| w.as_str().unwrap_or_default().to_string())
        .collect()
}

async fn create(app: &crate::app_runtime::AppHandle, document_id: &str) {
    crate::mcp_workspace_crdt_service::mcp_local_create_document(
        app.clone(),
        &json!({"graphId": GRAPH, "documentId": document_id, "title": document_id}),
    )
    .await
    .unwrap();
}

async fn write_tiptap(
    app: &crate::app_runtime::AppHandle,
    document_id: &str,
    content: Vec<Value>,
) -> Value {
    crate::document_mutation_service::mcp_local_write_document(
        app.clone(),
        &json!({"graph_id": GRAPH, "document_id": document_id,
                "tiptapJson": {"type": "doc", "content": content}}),
    )
    .await
    .unwrap()
}

fn incarnation(app: &crate::app_runtime::AppHandle) -> String {
    crate::graph_record_store::read_graph_record_no_heal(app, GRAPH)
        .unwrap()
        .1
        .incarnation_id
        .unwrap()
}

/// Object keys sorted and integral floats as integers: the store's Y.Doc
/// round trip reorders attrs and reads numbers back as f64.
fn semantic(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|k| (k.clone(), semantic(&map[k])))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(semantic).collect()),
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 => json!(f as i64),
            _ => value.clone(),
        },
        other => other.clone(),
    }
}

/// What every path must have stored for `specimen()`. `carrier` is the
/// receipt path prefix of the caller's carrier (`content` or `blocks`).
fn assert_specimen_canonical(doc: &Value, result: &Value, path: &str) {
    assert_specimen_canonical_in(doc, result, path, "content")
}

fn assert_specimen_canonical_in(doc: &Value, result: &Value, path: &str, carrier: &str) {
    let all = nodes(doc);
    for forbidden in [
        "bulletList",
        "orderedList",
        "taskList",
        "taskItem",
        "callout",
    ] {
        assert!(
            all.iter().all(|n| n["type"] != forbidden),
            "{path}: stored document still holds a {forbidden}: {doc}"
        );
    }
    // Lists: flat top-level listItems with listType/indent, text intact.
    let top = doc["content"].as_array().unwrap();
    let list_item = |label: &str| -> &Value {
        top.iter()
            .find(|n| n["type"] == "listItem" && node_text(n) == label)
            .unwrap_or_else(|| panic!("{path}: no top-level listItem {label:?} in {doc}"))
    };
    for (label, list_type, indent) in [
        ("BULLET-A", "bullet", 0),
        ("BULLET-A1", "bullet", 1),
        ("BULLET-B", "bullet", 0),
        ("ORDERED-A", "ordered", 0),
        ("ORDERED-B", "ordered", 0),
        ("TASK-A", "task", 0),
        ("TASK-B", "task", 0),
    ] {
        let li = list_item(label);
        assert_eq!(li["attrs"]["listType"], list_type, "{path}: {label}: {li}");
        assert_eq!(
            li["attrs"]["indent"].as_f64(),
            Some(indent as f64),
            "{path}: {label}: {li}"
        );
        assert!(
            li["attrs"]["data-block-id"]
                .as_str()
                .is_some_and(|id| !id.is_empty()),
            "{path}: flattened {label} has a block id: {li}"
        );
    }
    assert_eq!(list_item("TASK-A")["attrs"]["checked"], true, "{path}");
    assert_eq!(list_item("TASK-B")["attrs"]["checked"], false, "{path}");
    // The container's id stays addressable: it moves to the first item.
    assert_eq!(
        list_item("BULLET-A")["attrs"]["data-block-id"],
        "bl",
        "{path}"
    );
    assert_eq!(
        list_item("ORDERED-A")["attrs"]["data-block-id"],
        "ol",
        "{path}"
    );
    assert_eq!(
        list_item("TASK-A")["attrs"]["data-block-id"],
        "tl",
        "{path}"
    );

    // Block atoms never sit inside a paragraph or a listItem.
    for parent in &all {
        if parent["type"] == "paragraph" || parent["type"] == "listItem" {
            for child in parent["content"].as_array().into_iter().flatten() {
                assert_ne!(child["type"], "image", "{path}: image left inside {parent}");
            }
        }
    }
    let top_images = top.iter().filter(|n| n["type"] == "image").count();
    assert_eq!(
        top_images, 2,
        "{path}: both images hoisted to the top level: {doc}"
    );
    let flat = serde_json::to_string(doc).unwrap();
    for needle in [
        "IMG-BEFORE",
        "IMG-AFTER",
        "LI-TEXT",
        "Anchor paragraph stays.",
    ] {
        assert!(flat.contains(needle), "{path}: {needle} lost: {doc}");
    }
    // The hoisted image follows the text before it and precedes the text after.
    let pos = |pred: &dyn Fn(&Value) -> bool| top.iter().position(|n| pred(n)).unwrap();
    let before = pos(&|n: &Value| node_text(n).contains("IMG-BEFORE"));
    let image = pos(&|n: &Value| n["type"] == "image" && n["attrs"]["alt"] == "ALT-A");
    let after = pos(&|n: &Value| node_text(n).contains("IMG-AFTER"));
    assert!(
        before < image && image < after,
        "{path}: hoist keeps order: {doc}"
    );
    assert_eq!(
        top[before]["attrs"]["data-block-id"], "pimg",
        "{path}: first part keeps the id"
    );

    // Unknown block → opaqueBlock, byte-exact original, same block id.
    let opaque = top
        .iter()
        .find(|n| n["type"] == "opaqueBlock")
        .unwrap_or_else(|| panic!("{path}: no opaqueBlock in {doc}"));
    assert_eq!(opaque["attrs"]["originalType"], "callout", "{path}");
    assert_eq!(
        opaque["attrs"]["originalJson"].as_str().unwrap(),
        serde_json::to_string(&callout()).unwrap(),
        "{path}: originalJson is the verbatim node"
    );
    assert!(
        opaque["attrs"]["text"]
            .as_str()
            .unwrap()
            .contains("CALLOUT-TEXT"),
        "{path}"
    );
    assert_eq!(
        opaque["attrs"]["contractVersion"].as_f64(),
        Some(crate::crdt_engine::block_contract::CONTRACT_VERSION as f64),
        "{path}"
    );
    assert_eq!(opaque["attrs"]["data-block-id"], "co", "{path}");
    assert!(opaque.get("content").is_none(), "{path}: opaque is a leaf");

    // Unknown marks preserved verbatim, known ones untouched.
    let kbd = all.iter().find(|n| n["text"] == "KBD-TEXT").unwrap();
    assert_eq!(kbd["marks"], json!([{"type": "kbd"}]), "{path}");
    let sup = all.iter().find(|n| n["text"] == "SUP-TEXT").unwrap();
    // Written as [superscript, bold]. Y keeps a run's marks as an unordered
    // attribute map, so the store holds the set and every read returns the
    // contract's canonical order (`canonical_mark_cmp`): the contract's marks
    // in contract order, then unknown marks by name. Not a coin flip per read.
    assert_eq!(
        sup["marks"],
        json!([{"type": "bold"}, {"type": "superscript"}]),
        "{path}"
    );

    // Every rewrite is reported, with its node path.
    let warnings = warnings(result);
    let joined = warnings.join("\n");
    for needle in [
        "bulletList",
        "orderedList",
        "taskList",
        "callout",
        "opaqueBlock",
        "image",
        "kbd",
        "superscript",
        &format!("{carrier}[1]"),
        &format!("{carrier}[6]"),
    ] {
        assert!(
            joined.contains(needle),
            "{path}: warnings name {needle:?}:\n{joined}"
        );
    }
}

fn is_rewrite(warning: &str) -> bool {
    warning.starts_with("block-contract known-equivalent")
        || warning.starts_with("block-contract unknown")
}

#[test]
fn write_document_tiptap_json_is_normalised_with_receipts() {
    with_graph(|app| {
        crate::app_runtime::async_runtime::block_on(async {
            create(&app, "doc-write").await;
            let result = write_tiptap(&app, "doc-write", specimen()).await;
            let doc = stored(&app, "doc-write").await;
            assert_specimen_canonical(&doc, &result, "write_document.tiptapJson");

            // Idempotent: writing the stored canonical content back rewrites
            // nothing. (The normaliser's byte-for-byte law is proven on JSON in
            // block_contract_tests; a store read reorders Y attrs, so here
            // equality is semantic.)
            let again = write_tiptap(
                &app,
                "doc-write",
                doc["content"].as_array().unwrap().clone(),
            )
            .await;
            let rewrites: Vec<String> = warnings(&again)
                .into_iter()
                .filter(|w| is_rewrite(w))
                .collect();
            assert!(
                rewrites.is_empty(),
                "canonical content was rewritten: {rewrites:?}"
            );
            assert_eq!(
                semantic(&stored(&app, "doc-write").await),
                semantic(&doc),
                "re-normalising canonical content changed it"
            );

            // The markdown face never drops the opaque object.
            let md = markdown(&app, "doc-write").await;
            assert!(
                md.contains("```json"),
                "opaque renders as a fenced JSON block:\n{md}"
            );
            assert!(md.contains("CALLOUT-TEXT"), "{md}");
            for label in [
                "BULLET-A",
                "BULLET-A1",
                "ORDERED-B",
                "TASK-A",
                "KBD-TEXT",
                "SUP-TEXT",
            ] {
                assert!(md.contains(label), "markdown lost {label}:\n{md}");
            }
        });
    });
}

#[test]
fn write_document_blocks_array_of_tiptap_nodes_is_normalised() {
    with_graph(|app| {
        crate::app_runtime::async_runtime::block_on(async {
            create(&app, "doc-blocks").await;
            // MCP write_document takes content or tiptapJson; the blocks
            // array reaches document.write from the hosted/CRDT surface.
            let result = crate::crdt_queue::enqueue_crdt_operation(
                app.clone(),
                crate::crdt_operation_types::EnqueueCrdtOperationInput {
                    kind: "document.write".into(),
                    graph_id: GRAPH.into(),
                    document_id: Some("doc-blocks".into()),
                    payload: json!({"documentId": "doc-blocks", "blocks": specimen()}),
                },
            )
            .await
            .unwrap();
            // The TipTap-shaped entries (content is an array) go through the
            // contract instead of collapsing to empty paragraphs.
            let doc = stored(&app, "doc-blocks").await;
            assert_specimen_canonical_in(&doc, &result, "document.write.blocks", "blocks");
        });
    });
}

#[test]
fn insert_blocks_tiptap_json_is_normalised_with_receipts() {
    with_graph(|app| {
        crate::app_runtime::async_runtime::block_on(async {
            create(&app, "doc-insert").await;
            let result = crate::mcp_block_mutation_service::mcp_local_insert_blocks(
                app.clone(),
                &json!({"graph_id": GRAPH, "document_id": "doc-insert",
                        "tiptapJson": {"type": "doc", "content": specimen()}}),
            )
            .await
            .unwrap();
            let doc = stored(&app, "doc-insert").await;
            assert_specimen_canonical(&doc, &result, "insert_blocks.tiptapJson");
        });
    });
}

#[test]
fn insert_blocks_blocks_array_of_tiptap_nodes_is_normalised() {
    with_graph(|app| {
        crate::app_runtime::async_runtime::block_on(async {
            create(&app, "doc-insert-blocks").await;
            let result = crate::mcp_block_mutation_service::mcp_local_insert_blocks(
                app.clone(),
                &json!({"graph_id": GRAPH, "document_id": "doc-insert-blocks", "blocks": specimen()}),
            )
            .await
            .unwrap();
            let doc = stored(&app, "doc-insert-blocks").await;
            assert_specimen_canonical_in(&doc, &result, "insert_blocks.blocks", "blocks");
        });
    });
}

#[test]
fn create_document_once_is_normalised_with_receipts() {
    with_graph(|app| {
        crate::app_runtime::async_runtime::block_on(async {
            let inc = incarnation(&app);
            let result = crate::document_create_once_mcp::create_document_once(
                app.clone(),
                &json!({"graph_id": GRAPH, "graphIncarnation": inc, "document_id": "doc-once",
                        "title": "Once", "order": 1, "parentId": null, "awaitDurable": false,
                        "tiptapJson": {"type": "doc", "content": specimen()}}),
            )
            .await
            .unwrap();
            let doc = stored(&app, "doc-once").await;
            assert_specimen_canonical(&doc, &result, "create_document_once");
        });
    });
}

/// read_blocks from a block id starts at that block; an id the document does
/// not have is an error, as in get_block. (2026-10-21: a workflow agent guessed
/// a block id, was handed the book's title page instead, and asked again 15
/// times.)
#[test]
fn read_blocks_from_an_unknown_block_id_is_an_error() {
    with_graph(|app| {
        crate::app_runtime::async_runtime::block_on(async {
            create(&app, "doc-read-from").await;
            write_tiptap(
                &app,
                "doc-read-from",
                ["a", "b", "c"]
                    .iter()
                    .map(|id| json!({"type": "paragraph", "attrs": {"data-block-id": id}, "content": [text(id)]}))
                    .collect(),
            )
            .await;
            let from = |block_id: &str| {
                let args = json!({"graph_id": GRAPH, "document_id": "doc-read-from",
                                  "blockId": block_id, "limit": 1});
                let app = app.clone();
                async move { crate::document_mcp_blocks::mcp_local_read_blocks(app, &args).await }
            };

            let read = from("b").await.unwrap();
            assert_eq!(read["blocks"][0]["blockId"], "b", "{read}");
            assert_eq!(read["offset"], read["blocks"][0]["index"], "{read}");

            let err = from("block-c31fee14").await.unwrap_err();
            assert!(
                err.contains("block-c31fee14 not found in document doc-read-from"),
                "{err}"
            );
        });
    });
}

#[test]
fn canonical_content_is_stored_verbatim_without_receipts() {
    with_graph(|app| {
        crate::app_runtime::async_runtime::block_on(async {
            create(&app, "doc-canonical").await;
            // What the web editor itself writes: flat list items, a table, a
            // block image, math, a query block, a known-marked run. Every
            // paragraph carries an id, nested ones included (the editor's
            // BlockId extension ids every descendant of its block types); an
            // id-less paragraph is not canonical, and the write path mints one
            // (idless_blocks_tests).
            let canonical = vec![
                json!({"type": "heading", "attrs": {"data-block-id": "h", "level": 2}, "content": [text("Title")]}),
                json!({"type": "listItem", "attrs": {"data-block-id": "l1", "listType": "bullet", "indent": 0},
                       "content": [para_id("l1p", "one")]}),
                json!({"type": "listItem", "attrs": {"data-block-id": "l2", "listType": "task", "indent": 1, "checked": true},
                       "content": [para_id("l2p", "two")]}),
                json!({"type": "table", "content": [{"type": "tableRow", "content": [
                    {"type": "tableHeader", "attrs": {"data-block-id": "th"}, "content": [para_id("thp", "H")]},
                    {"type": "tableCell", "attrs": {"data-block-id": "tc"}, "content": [para_id("tcp", "C")]}]}]}),
                json!({"type": "image", "attrs": {"data-block-id": "img", "src": "https://example.org/c.png"}}),
                json!({"type": "mathBlock", "attrs": {"data-block-id": "m", "src": "x^2"}}),
                json!({"type": "queryBlock", "attrs": {"data-block-id": "q", "query": "SELECT * WHERE {}"}}),
                json!({"type": "paragraph", "attrs": {"data-block-id": "p"}, "content": [
                    {"type": "text", "text": "bold", "marks": [{"type": "bold"}]},
                    {"type": "hardBreak"},
                    {"type": "wikilink", "attrs": {"label": "L", "targetDocId": "d"}},
                    {"type": "mathInline", "attrs": {"src": "y"}}]}),
            ];
            let result = write_tiptap(&app, "doc-canonical", canonical.clone()).await;
            assert!(
                warnings(&result).is_empty(),
                "canonical content drew receipts: {result}"
            );
            assert_eq!(
                semantic(&stored(&app, "doc-canonical").await["content"]),
                semantic(&Value::Array(canonical)),
            );
        });
    });
}

#[test]
fn opaque_block_projects_as_rdf_with_its_original_type() {
    with_graph(|app| {
        crate::app_runtime::async_runtime::block_on(async {
            create(&app, "doc-rdf").await;
            write_tiptap(&app, "doc-rdf", vec![para("lead"), callout()]).await;
            await_projection(&app, Some("doc-rdf")).await;
            let rows = crate::rdf_service::mcp_local_sparql_query(
                app.clone(),
                &json!({"graphId": GRAPH, "query":
                    "PREFIX mdoc: <http://mnemosyne.dev/doc#> SELECT ?b ?t WHERE { GRAPH ?g { ?b a mdoc:OpaqueBlock ; mdoc:originalType ?t } }"}),
            )
            .await
            .unwrap();
            let flat = rows.to_string();
            assert!(
                flat.contains("callout") && flat.contains("block-co"),
                "OpaqueBlock not projected: {flat}"
            );
        });
    });
}

/// The 24-shape list-loss battery, every tiptapJson through `write_document`
/// and `create_document_once` (and `insert_blocks` where its top-level id
/// rule admits it): no text lost, nothing the editor schema rejects left in
/// the stored document, and re-normalising is a no-op.
#[test]
fn list_loss_battery_through_every_tiptap_json_path() {
    let battery: Vec<Value> = serde_json::from_str(include_str!(
        "../../../tests/fixtures/block_contract/list-loss-battery.json"
    ))
    .unwrap();
    with_graph(|app| {
        crate::app_runtime::async_runtime::block_on(async {
            let mut report = Vec::new();
            let mut failures = Vec::new();
            for (index, shape) in battery.iter().enumerate() {
                let Some(content) = shape["body"]["tiptapJson"]["content"].as_array() else {
                    continue;
                };
                let id = shape["id"].as_str().unwrap();
                let texts: Vec<String> = content
                    .iter()
                    .flat_map(|n| {
                        let mut v = Vec::new();
                        walk(n, &mut v);
                        v.into_iter()
                            .filter_map(|n| n["text"].as_str().map(str::to_string))
                            .collect::<Vec<_>>()
                    })
                    .filter(|t| !t.trim().is_empty())
                    .collect();
                for path in ["write_document", "create_document_once", "insert_blocks"] {
                    let doc_id = format!("{id}-{}", &path[..6]);
                    let outcome: Result<Value, String> = match path {
                        "write_document" => {
                            create(&app, &doc_id).await;
                            Ok(write_tiptap(&app, &doc_id, content.clone()).await)
                        }
                        "create_document_once" => {
                            crate::document_create_once_mcp::create_document_once(
                                app.clone(),
                                &json!({"graph_id": GRAPH, "graphIncarnation": incarnation(&app),
                                        "document_id": doc_id, "title": "Battery", "order": index,
                                        "parentId": null, "awaitDurable": false,
                                        "tiptapJson": {"type": "doc", "content": content}}),
                            )
                            .await
                        }
                        _ => {
                            create(&app, &doc_id).await;
                            crate::mcp_block_mutation_service::mcp_local_insert_blocks(
                                app.clone(),
                                &json!({"graph_id": GRAPH, "document_id": doc_id,
                                        "tiptapJson": {"type": "doc", "content": content}}),
                            )
                            .await
                        }
                    };
                    let result = match outcome {
                        Ok(result) => result,
                        Err(error) => {
                            report.push(format!(
                                "{id:<24} {path:<22} refused: {}",
                                error.chars().take(90).collect::<String>()
                            ));
                            continue;
                        }
                    };
                    let doc = stored(&app, &doc_id).await;
                    let flat = serde_json::to_string(&doc).unwrap();
                    let lost: Vec<&String> = texts
                        .iter()
                        .filter(|t| !flat.contains(t.as_str()))
                        .collect();
                    let bad: Vec<String> = nodes(&doc)
                        .iter()
                        .filter_map(|n| n["type"].as_str())
                        .filter(|t| !crate::crdt_engine::block_contract::is_known_node(t))
                        .map(str::to_string)
                        .collect();
                    let (renormalised, again) =
                        crate::crdt_engine::block_contract::normalise_doc_content(
                            doc["content"].as_array().unwrap(),
                            "idempotence",
                        );
                    let idempotent = again.iter().all(|w| !is_rewrite(w))
                        && serde_json::to_string(&renormalised).unwrap()
                            == serde_json::to_string(&doc["content"]).unwrap();
                    let receipts = warnings(&result).len();
                    report.push(format!(
                        "{id:<24} {path:<22} lost={} unknown={bad:?} idempotent={idempotent} receipts={receipts}",
                        lost.len()
                    ));
                    if !lost.is_empty() || !bad.is_empty() || !idempotent {
                        failures.push(format!("{id} via {path}: lost={lost:?} unknown={bad:?} idempotent={idempotent} doc={doc}"));
                    }
                }
            }
            println!("BLOCK_CONTRACT_BATTERY\n{}", report.join("\n"));
            assert!(
                failures.is_empty(),
                "battery failures:\n{}",
                failures.join("\n")
            );
        });
    });
}

// ---------------------------------------------------------------------------
// objectEmbed (block contract 2): a typed object embedded by IRI, through
// every JSON write path, read back through every read face, and found by
// SPARQL as a real `mdoc:embeds` edge.
// ---------------------------------------------------------------------------

const DREAM: &str = "urn:sophia:type:freud-dreams:workspace#DreamReport-meier";
const RAT_MAN: &str = "https://example.org/objects/rat-man";

/// The block exactly as an agent sends it (the MCP catalog's example), plus
/// an id when the carrier is one whose ids the caller owns.
fn embed(id: Option<&str>, iri: &str, label: &str) -> Value {
    let mut attrs =
        json!({"iri": iri, "slot": "card", "label": label, "classLabel": "Dream report"});
    if let Some(id) = id {
        attrs["data-block-id"] = json!(id);
    }
    json!({"type": "objectEmbed", "attrs": attrs})
}

async fn select(app: &crate::app_runtime::AppHandle, query: &str) -> Vec<Value> {
    await_projection(app, None).await;
    let result = crate::rdf_service::mcp_local_sparql_query(
        app.clone(),
        &json!({"graphId": GRAPH, "query": format!(
            "PREFIX mdoc: <http://mnemosyne.dev/doc#> PREFIX mnemo: <https://mnemosyne.local/ns#> {query}")}),
    )
    .await
    .unwrap();
    result["rows"]
        .as_array()
        .unwrap_or_else(|| panic!("SELECT answered no rows array: {result}"))
        .clone()
}

/// The blocks that embed `iri`, as `(block, documentId)`: the join the
/// object page's "where it is used" runs. Wrapped in `GRAPH ?g` (the cell's
/// store is partitioned into named graphs).
async fn embedders(app: &crate::app_runtime::AppHandle, iri: &str) -> Vec<(String, String)> {
    let mut rows: Vec<(String, String)> = select(
        app,
        &format!(
            "SELECT ?b ?d WHERE {{ GRAPH ?g {{ ?b a mdoc:ObjectEmbed ; mdoc:embeds <{iri}> ; mnemo:documentId ?d }} }}"
        ),
    )
    .await
    .iter()
    .map(|row| {
        // Rows carry N-Triples terms: `<iri>` and `"literal"`.
        let term = |key: &str| {
            row[key]
                .as_str()
                .unwrap()
                .trim_matches(|c| matches!(c, '<' | '>' | '"'))
                .to_string()
        };
        (term("b"), term("d"))
    })
    .collect();
    rows.sort();
    rows
}

fn embed_line(label: &str, iri: &str) -> String {
    format!("> ⧉ Dream report — {label} <{iri}>")
}

async fn read_blocks(app: &crate::app_runtime::AppHandle, document_id: &str) -> Vec<Value> {
    await_projection(app, Some(document_id)).await;
    crate::document_mcp_blocks::mcp_local_read_blocks(
        app.clone(),
        &json!({"graph_id": GRAPH, "document_id": document_id}),
    )
    .await
    .unwrap()["blocks"]
        .as_array()
        .unwrap()
        .clone()
}

async fn get_block(
    app: &crate::app_runtime::AppHandle,
    document_id: &str,
    block_id: &str,
) -> Value {
    await_projection(app, Some(document_id)).await;
    crate::document_mcp_blocks::mcp_local_get_block(
        app.clone(),
        &json!({"graph_id": GRAPH, "document_id": document_id, "blockId": block_id, "format": "markdown"}),
    )
    .await
    .unwrap()["block"]
        .clone()
}

/// Every read face of one stored embed: the stored node, the markdown line,
/// read_blocks, get_block, and the SPARQL join.
async fn assert_embed_reads(
    app: &crate::app_runtime::AppHandle,
    document_id: &str,
    block_id: &str,
    iri: &str,
    label: &str,
) {
    let doc = stored(app, document_id).await;
    let node = doc["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["type"] == "objectEmbed")
        .unwrap_or_else(|| panic!("{document_id}: no objectEmbed stored: {doc}"));
    assert_eq!(node["attrs"]["data-block-id"], block_id, "{document_id}");
    assert_eq!(node["attrs"]["iri"], iri, "{document_id}");
    assert_eq!(node["attrs"]["label"], label, "{document_id}");
    assert!(node.get("content").is_none(), "{document_id}: an atom");

    let md = markdown(app, document_id).await;
    assert!(
        md.lines().any(|line| line == embed_line(label, iri)),
        "{document_id}: read_document markdown must show the embed:\n{md}"
    );

    let listed = read_blocks(app, document_id).await;
    let row = listed
        .iter()
        .find(|b| b["blockId"] == block_id)
        .unwrap_or_else(|| {
            panic!("{document_id}: read_blocks does not list {block_id}: {listed:?}")
        });
    assert_eq!(row["blockType"], "object", "{document_id}: {row}");
    assert_eq!(row["content"], label, "{document_id}: {row}");

    let block = get_block(app, document_id, block_id).await;
    assert_eq!(block["type"], "object", "{document_id}: {block}");
    assert_eq!(block["content"], label, "{document_id}: {block}");

    let found = embedders(app, iri).await;
    assert!(
        found
            .iter()
            .any(|(b, d)| b.contains(&format!("#block-{block_id}")) && d == document_id),
        "{document_id}: SPARQL ?b a mdoc:ObjectEmbed ; mdoc:embeds <{iri}> missed it: {found:?}"
    );
}

#[test]
fn object_embed_through_write_document_is_stored_canonical_and_read_by_every_face() {
    with_graph(|app| {
        crate::app_runtime::async_runtime::block_on(async {
            create(&app, "doc-embed-write").await;
            let content = vec![
                json!({"type": "paragraph", "attrs": {"data-block-id": "lead"}, "content": [text("Meier's dream, below.")]}),
                embed(Some("emb"), DREAM, "Meier: straw between the toes"),
                json!({"type": "paragraph", "attrs": {"data-block-id": "after"}, "content": [text("After the embed.")]}),
            ];
            let result = write_tiptap(&app, "doc-embed-write", content.clone()).await;
            assert!(
                warnings(&result).is_empty(),
                "a canonical embed draws no receipt: {result}"
            );
            assert_eq!(
                semantic(&stored(&app, "doc-embed-write").await["content"]),
                semantic(&Value::Array(content.clone())),
                "stored verbatim"
            );
            assert_embed_reads(
                &app,
                "doc-embed-write",
                "emb",
                DREAM,
                "Meier: straw between the toes",
            )
            .await;
            // The markdown face keeps the prose around it, in order.
            let md = markdown(&app, "doc-embed-write").await;
            let (lead, line, after) = (
                md.find("Meier's dream, below.").unwrap(),
                md.find("> ⧉ Dream report").unwrap(),
                md.find("After the embed.").unwrap(),
            );
            assert!(lead < line && line < after, "{md}");
            // The literal attrs project beside the edge.
            let literals = select(
                &app,
                "SELECT ?i ?s ?l ?c WHERE { GRAPH ?g { ?b a mdoc:ObjectEmbed ; mdoc:iri ?i ; mdoc:slot ?s ; mdoc:label ?l ; mdoc:classLabel ?c } }",
            )
            .await;
            let flat = serde_json::to_string(&literals).unwrap();
            for needle in [
                DREAM,
                "card",
                "Meier: straw between the toes",
                "Dream report",
            ] {
                assert!(flat.contains(needle), "{needle} not projected: {flat}");
            }
            // Writing it back is a no-op (idempotent through the store).
            let again = write_tiptap(
                &app,
                "doc-embed-write",
                stored(&app, "doc-embed-write").await["content"]
                    .as_array()
                    .unwrap()
                    .clone(),
            )
            .await;
            assert!(warnings(&again).is_empty(), "{again}");
        });
    });
}

#[test]
fn object_embed_through_insert_blocks_takes_the_agents_exact_json() {
    with_graph(|app| {
        crate::app_runtime::async_runtime::block_on(async {
            create(&app, "doc-embed-insert").await;
            write_tiptap(&app, "doc-embed-insert", vec![
                json!({"type": "paragraph", "attrs": {"data-block-id": "p1"}, "content": [text("Notes.")]}),
            ])
            .await;
            // Exactly the catalog's example: no data-block-id, gardend mints it.
            let result = crate::mcp_block_mutation_service::mcp_local_insert_blocks(
                app.clone(),
                &json!({"graphId": GRAPH, "documentId": "doc-embed-insert", "blockId": "p1", "position": "after",
                        "tiptapJson": {"type": "doc", "content": [
                            {"type": "objectEmbed", "attrs": {"iri": DREAM, "slot": "card",
                                "label": "Meier: straw between the toes", "classLabel": "Dream report"}}]}}),
            )
            .await
            .unwrap();
            assert!(warnings(&result).is_empty(), "{result}");
            let id = result["block_ids"][0].as_str().unwrap().to_string();
            assert!(id.starts_with("block-"), "{result}");
            assert_embed_reads(
                &app,
                "doc-embed-insert",
                &id,
                DREAM,
                "Meier: straw between the toes",
            )
            .await;
            let top = stored(&app, "doc-embed-insert").await["content"]
                .as_array()
                .unwrap()
                .clone();
            assert_eq!(top[1]["type"], "objectEmbed", "inserted after p1: {top:?}");
        });
    });
}

#[test]
fn object_embed_through_create_document_once_is_stored_and_found() {
    with_graph(|app| {
        crate::app_runtime::async_runtime::block_on(async {
            let inc = incarnation(&app);
            let result = crate::document_create_once_mcp::create_document_once(
                app.clone(),
                &json!({"graph_id": GRAPH, "graphIncarnation": inc, "document_id": "doc-embed-once",
                        "title": "Embed once", "order": 1, "parentId": null, "awaitDurable": false,
                        "tiptapJson": {"type": "doc", "content": [
                            // create_document_once requires every block's id.
                            {"type": "paragraph", "attrs": {"data-block-id": "lead"},
                             "content": [text("Created with an embed.")]},
                            embed(Some("emb-once"), RAT_MAN, "The rat man")]}}),
            )
            .await
            .unwrap();
            assert!(warnings(&result).is_empty(), "{result}");
            assert_embed_reads(&app, "doc-embed-once", "emb-once", RAT_MAN, "The rat man").await;
        });
    });
}

#[test]
fn update_blocks_of_iri_and_label_moves_the_edge_and_the_markdown() {
    with_graph(|app| {
        crate::app_runtime::async_runtime::block_on(async {
            create(&app, "doc-embed-update").await;
            write_tiptap(
                &app,
                "doc-embed-update",
                vec![embed(Some("emb"), DREAM, "Meier")],
            )
            .await;
            assert_eq!(embedders(&app, DREAM).await.len(), 1);

            let result = crate::mcp_block_mutation_service::mcp_local_update_blocks(
                app.clone(),
                &json!({"graphId": GRAPH, "documentId": "doc-embed-update",
                        "edits": [{"blockId": "emb", "attrs": {"iri": RAT_MAN, "label": "The rat man"}}]}),
            )
            .await
            .unwrap();
            assert_eq!(result["updated"], json!(["emb"]), "{result}");
            assert!(warnings(&result).is_empty(), "{result}");
            assert_embed_reads(&app, "doc-embed-update", "emb", RAT_MAN, "The rat man").await;
            // The old edge is retracted, not left behind beside the new one.
            assert_eq!(
                embedders(&app, DREAM).await,
                Vec::<(String, String)>::new(),
                "the old mdoc:embeds edge survived the update"
            );

            // A relative IRI through update_blocks (no normaliser on an attr
            // edit) is stored as written with a receipt, and projects no edge.
            let result = crate::mcp_block_mutation_service::mcp_local_update_blocks(
                app.clone(),
                &json!({"graphId": GRAPH, "documentId": "doc-embed-update",
                        "edits": [{"blockId": "emb", "attrs": {"iri": "rat-man"}}]}),
            )
            .await
            .unwrap();
            assert_eq!(
                warnings(&result),
                vec!["block-contract preserved emb: objectEmbed has an iri that is not absolute (\"rat-man\"); stored verbatim, and it projects no mdoc:embeds edge".to_string()]
            );
            assert!(embedders(&app, RAT_MAN).await.is_empty());
            let edges = select(
                &app,
                "SELECT ?o WHERE { GRAPH ?g { ?b a mdoc:ObjectEmbed ; mdoc:embeds ?o } }",
            )
            .await;
            assert!(edges.is_empty(), "no edge for a relative iri: {edges:?}");
            let md = markdown(&app, "doc-embed-update").await;
            assert!(
                md.contains("> ⧉ Dream report — The rat man `rat-man`"),
                "still never dropped from markdown:\n{md}"
            );
        });
    });
}

#[test]
fn object_embed_without_an_absolute_iri_is_stored_opaque_with_a_receipt() {
    with_graph(|app| {
        crate::app_runtime::async_runtime::block_on(async {
            create(&app, "doc-embed-bad").await;
            let missing = json!({"type": "objectEmbed", "attrs": {"data-block-id": "no-iri", "label": "Orphan"}});
            let relative = embed(Some("rel"), "dream-report-7", "Meier");
            let result = write_tiptap(
                &app,
                "doc-embed-bad",
                vec![para("lead"), missing.clone(), relative.clone()],
            )
            .await;
            let receipts = warnings(&result);
            assert_eq!(receipts.len(), 2, "{receipts:?}");
            assert!(
                receipts[0]
                    .starts_with("block-contract unknown content[1]: objectEmbed has no iri"),
                "{receipts:?}"
            );
            assert!(
                receipts[1].starts_with("block-contract unknown content[2]: objectEmbed has an iri that is not absolute (\"dream-report-7\")"),
                "{receipts:?}"
            );
            let top = stored(&app, "doc-embed-bad").await["content"]
                .as_array()
                .unwrap()
                .clone();
            for (index, original, id) in [(1, &missing, "no-iri"), (2, &relative, "rel")] {
                assert_eq!(top[index]["type"], "opaqueBlock", "{top:?}");
                assert_eq!(top[index]["attrs"]["originalType"], "objectEmbed");
                assert_eq!(
                    top[index]["attrs"]["originalJson"].as_str().unwrap(),
                    serde_json::to_string(original).unwrap(),
                    "never deleted: kept byte-exact"
                );
                assert_eq!(top[index]["attrs"]["data-block-id"], id);
                assert_eq!(
                    top[index]["attrs"]["contractVersion"].as_f64(),
                    Some(crate::crdt_engine::block_contract::CONTRACT_VERSION as f64)
                );
            }
            assert!(markdown(&app, "doc-embed-bad")
                .await
                .contains("dream-report-7"));
            assert!(
                select(
                    &app,
                    "SELECT ?b WHERE { GRAPH ?g { ?b a mdoc:ObjectEmbed } }"
                )
                .await
                .is_empty(),
                "an opaque wrapper is not an embed"
            );
        });
    });
}

/// The store's own XML face: read_document(format: "xml") written back with
/// write_document(content, format: "xml") stores the same embed.
#[test]
fn object_embed_round_trips_through_the_stored_tiptap_xml() {
    with_graph(|app| {
        crate::app_runtime::async_runtime::block_on(async {
            create(&app, "doc-embed-xml").await;
            let content = vec![
                json!({"type": "paragraph", "attrs": {"data-block-id": "p"}, "content": [text("Lead.")]}),
                embed(Some("emb"), DREAM, "\"Straw\" <between> & the toes"),
            ];
            write_tiptap(&app, "doc-embed-xml", content.clone()).await;
            await_projection(&app, Some("doc-embed-xml")).await;
            let xml = crate::document_mcp_service::mcp_local_read_document(
                app.clone(),
                &json!({"graph_id": GRAPH, "document_id": "doc-embed-xml", "format": "xml", "maxChars": 1_000_000}),
            )
            .unwrap()["content"]
                .as_str()
                .unwrap()
                .to_string();
            assert!(xml.contains("<objectEmbed "), "{xml}");

            // A fresh document: the content-string path reuses an existing
            // fragment's ids positionally, and this trip must keep the XML's.
            let result = crate::document_mutation_service::mcp_local_write_document(
                app.clone(),
                &json!({"graph_id": GRAPH, "document_id": "doc-embed-xml-back", "content": xml, "format": "xml"}),
            )
            .await
            .unwrap();
            assert!(warnings(&result).iter().all(|w| !is_rewrite(w)), "{result}");
            assert_eq!(
                semantic(&stored(&app, "doc-embed-xml-back").await["content"]),
                semantic(&Value::Array(content)),
                "tiptapXml -> store keeps the embed exactly"
            );
            assert_eq!(
                embedders(&app, DREAM).await.len(),
                2,
                "both documents embed it"
            );
        });
    });
}

/// The browser's path: a Y-sync update writes the Y.Doc directly and never
/// reaches the normaliser (Shrubbery's live check on 2026-10-20 found a
/// browser-written embed projected with literal attrs and no edge). Here the
/// embed goes into the room the way an editor's update lands, with the
/// editor's attr defaults, and the room is persisted the way its projection
/// flush persists it: the projection alone gives it the `mdoc:embeds` edge.
#[test]
fn a_browser_written_object_embed_gets_its_edge_from_the_projection() {
    with_graph(|app| {
        crate::app_runtime::async_runtime::block_on(async {
            let document_id = "doc-embed-browser";
            create(&app, document_id).await;
            let graph_dir = crate::graph_paths::existing_graph_dir(&app, GRAPH).unwrap();
            let room = app
                .state::<crate::crdt_engine::rooms::RoomRegistry>()
                .get_or_create(
                    &format!("doc:{GRAPH}:{document_id}"),
                    crate::ydoc_paths::document_ydoc_state_path(&graph_dir, document_id),
                )
                .await
                .unwrap();
            // What y-prosemirror writes for the 319e0253 editor node: every
            // attr with a non-null value (the defaults included).
            let nodes = vec![
                json!({"type": "paragraph", "attrs": {"data-block-id": "lead"}, "content": [text("Typed in the browser.")]}),
                json!({"type": "objectEmbed", "attrs": {"data-block-id": "web-emb", "iri": DREAM,
                       "slot": "card", "label": "Meier: straw between the toes", "classLabel": "Dream report"}}),
                // A bare insert: the editor's defaults, no IRI yet.
                json!({"type": "objectEmbed", "attrs": {"data-block-id": "web-bare", "iri": "",
                       "slot": "card", "label": "", "classLabel": ""}}),
            ];
            room.update_doc(move |_doc, txn| {
                use yrs::{WriteTxn, XmlFragment};
                let fragment = txn.get_or_insert_xml_fragment("content");
                let len = fragment.len(txn);
                if len > 0 {
                    fragment.remove_range(txn, 0, len);
                }
                crate::crdt_engine::builder::append_nodes(txn, &fragment, &nodes);
                Ok(())
            })
            .await
            .unwrap();
            crate::crdt_engine::document_ops::persist_room_document(
                &app,
                GRAPH,
                document_id,
                document_id,
                &room,
                "browser-flush",
            )
            .await
            .unwrap();

            // Stored as the browser wrote it: no normaliser on this path.
            let top = stored(&app, document_id).await["content"]
                .as_array()
                .unwrap()
                .clone();
            assert_eq!(top[1]["type"], "objectEmbed");
            assert_eq!(
                top[2]["type"], "objectEmbed",
                "never wrapped on the Y-sync path"
            );
            assert_embed_reads(
                &app,
                document_id,
                "web-emb",
                DREAM,
                "Meier: straw between the toes",
            )
            .await;
            // The bare one projects as an ObjectEmbed with no edge, and reads
            // as an embed with no IRI rather than vanishing.
            let typed = select(
                &app,
                "SELECT ?b WHERE { GRAPH ?g { ?b a mdoc:ObjectEmbed } }",
            )
            .await;
            assert_eq!(typed.len(), 2, "{typed:?}");
            let edges = select(
                &app,
                "SELECT ?b ?o WHERE { GRAPH ?g { ?b mdoc:embeds ?o } }",
            )
            .await;
            assert_eq!(
                edges.len(),
                1,
                "only the embed with an IRI has an edge: {edges:?}"
            );
            assert!(markdown(&app, document_id).await.contains("> ⧉ (no iri)"));
        });
    });
}
