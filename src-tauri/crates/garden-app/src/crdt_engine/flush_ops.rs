//! `crdt_engine::flush_ops` in the app: the engine's, plus the tests that reach the app, hosted here under the module path they had.

pub use garden_engine::crdt_engine::flush_ops::*;

// The module's own imports, which its tests reach through `use super::*`.
#[allow(unused_imports)]
use crate::app_error::PersistenceError;
#[allow(unused_imports)]
use crate::app_runtime::AppHandle;
#[allow(unused_imports)]
use crate::app_runtime::Manager;
#[allow(unused_imports)]
use crate::crdt_engine::executor::{ApplyOperationError, ApplyOperationResult};
#[allow(unused_imports)]
use crate::crdt_engine::rooms::{Room, RoomRegistry};
#[allow(unused_imports)]
use crate::crdt_queue::CrdtOperation;
#[allow(unused_imports)]
use serde_json::{json, Value};
#[allow(unused_imports)]
use std::path::Path;
#[allow(unused_imports)]
use std::sync::Arc;
#[allow(unused_imports)]
use tracing::Instrument;

#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod tests {
    use super::{
        apply, fail_next_flush_attempts_for_test, flush_attempts_for_test,
        hydrate_workspace_and_named_document_room, persisted_document_sidecars,
    };
    use crate::app_runtime::Manager;
    use crate::crdt_engine::rooms::RoomRegistry;
    use crate::crdt_queue::{CrdtOperation, CrdtOperationQueue};
    use crate::graph_service::{create_graph_service, CreateGraphInput};
    use oxigraph::sparql::{QueryResults, SparqlEvaluator};
    use serde_json::{json, Value};
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};
    use yrs::updates::decoder::Decode;
    use yrs::{Any, Doc, Map, MapPrelim, Out, ReadTxn, StateVector, Transact, Update, WriteTxn};

    fn temp_profile() -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir().join(format!("garden-fid004-flush-{nanos}"))
    }

    fn full_update(doc: &Doc) -> Vec<u8> {
        doc.transact()
            .encode_state_as_update_v1(&StateVector::default())
    }

    fn workspace_update(document_id: &str, title: &str) -> Vec<u8> {
        let doc = Doc::new();
        {
            let mut txn = doc.transact_mut();
            let documents = txn.get_or_insert_map("documents");
            let entry = documents.insert(&mut txn, document_id, MapPrelim::default());
            entry.insert(&mut txn, "title", title);
            entry.insert(&mut txn, "parentId", Any::Null);
            entry.insert(&mut txn, "section", "documents");
            entry.insert(&mut txn, "order", 1.0);
            entry.insert(&mut txn, "createdAt", 1.0);
            entry.insert(&mut txn, "updatedAt", 1.0);
            entry.insert(&mut txn, "readOnly", false);
        }
        full_update(&doc)
    }

    fn document_update(block_id: &str, text: &str) -> Vec<u8> {
        let doc = crate::crdt_engine::builder::ydoc_from_tiptap_json(&json!({
            "type": "doc",
            "content": [{
                "type": "paragraph",
                "attrs": { "data-block-id": block_id },
                "content": [{ "type": "text", "text": text }],
            }],
        }));
        full_update(&doc)
    }

    #[test]
    fn flush_materializes_live_sync_rooms_for_stored_reads_search_and_rdf() {
        let _serial = crate::test_support::profile_env_serial()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let profile = temp_profile();
        std::env::set_var("GARDEN_PROFILE_DIR", &profile);

        let result = std::panic::catch_unwind(|| {
            crate::app_runtime::async_runtime::block_on(async {
                let app = crate::test_support::build_mock_app_for_tests(true);
                let graph_id = "fid004-live-projection";
                let document_id = "daily-note-2026-07-11";
                let title = "Daily Note — 2026-07-11";
                let sentinel = "A live websocket sentence for projection convergence.";
                create_graph_service(
                    &app,
                    CreateGraphInput {
                        title: "FID-004 Projection".to_string(),
                        graph_id: Some(graph_id.to_string()),
                        description: None,
                        operation_id: None,
                    },
                )
                .expect("create graph");
                let graph_dir = crate::graph_paths::existing_graph_dir(&app, graph_id)
                    .expect("existing graph dir");
                let registry = app.state::<RoomRegistry>();

                // Model the browser's workspace Y.Doc update arriving over
                // y-websocket, not an API mutation that cold-persists eagerly.
                let remote_workspace = Doc::new();
                {
                    let mut txn = remote_workspace.transact_mut();
                    let documents = txn.get_or_insert_map("documents");
                    let entry = documents.insert(&mut txn, document_id, MapPrelim::default());
                    entry.insert(&mut txn, "title", title);
                    entry.insert(&mut txn, "parentId", Any::Null);
                    entry.insert(&mut txn, "section", "documents");
                    entry.insert(&mut txn, "order", 1.0);
                    entry.insert(&mut txn, "createdAt", 1.0);
                    entry.insert(&mut txn, "updatedAt", 1.0);
                    entry.insert(&mut txn, "readOnly", false);
                }
                let workspace_room = registry
                    .get_or_create(
                        &format!("workspace:{graph_id}"),
                        crate::ydoc_paths::workspace_ydoc_state_path(&graph_dir),
                    )
                    .await
                    .expect("workspace room");
                assert!(workspace_room
                    .apply_client_update(&full_update(&remote_workspace))
                    .await
                    .expect("apply workspace sync update"));

                let remote_document = crate::crdt_engine::builder::ydoc_from_tiptap_json(&json!({
                    "type": "doc",
                    "content": [{
                        "type": "paragraph",
                        "attrs": { "data-block-id": "block-live-sync" },
                        "content": [{ "type": "text", "text": sentinel }],
                    }],
                }));
                let document_room = registry
                    .get_or_create(
                        &format!("doc:{graph_id}:{document_id}"),
                        crate::ydoc_paths::document_ydoc_state_path(&graph_dir, document_id),
                    )
                    .await
                    .expect("document room");
                assert!(document_room
                    .apply_client_update(&full_update(&remote_document))
                    .await
                    .expect("apply document sync update"));

                // The live room has the edit, while cold readers reproduce
                // FID-004 before crdt.flush.
                assert!(crate::document_service::read_document(
                    app.clone(),
                    graph_id.to_string(),
                    document_id.to_string(),
                )
                .is_err());
                let before_search = crate::mcp_search_service::mcp_local_search_documents(
                    app.clone(),
                    &json!({ "graphId": graph_id, "query": "Daily Note" }),
                )
                .expect("search before flush");
                assert_eq!(before_search["total"], 0);

                let outcome = apply(
                    &app,
                    &CrdtOperation {
                        operation_id: "fid004-flush-1".to_string(),
                        kind: "crdt.flush".to_string(),
                        graph_id: graph_id.to_string(),
                        document_id: None,
                        payload: json!({ "includeMaterialization": true }),
                        enqueue_timestamp: "1".to_string(),
                        trace_context: Default::default(),
                    },
                )
                .await
                .expect("flush live rooms");
                assert_eq!(outcome["flushed"], true);
                assert_eq!(outcome["workspaceFlushed"], true);
                assert_eq!(outcome["documentsFlushed"], json!([document_id]));

                let record = crate::document_service::read_document(
                    app.clone(),
                    graph_id.to_string(),
                    document_id.to_string(),
                )
                .expect("stored document after flush");
                assert_eq!(record.title, title);
                assert!(record.body.contains(sentinel), "body: {:?}", record.body);
                assert_eq!(record.blocks.len(), 1);
                assert_eq!(record.blocks[0].id, "block-live-sync");
                assert!(record.rdf_triple_count > 0);
                let projection_iri =
                    crate::rdf_authority::document_projection_graph_iri(graph_id, document_id);
                let workspace_projection_iri =
                    crate::rdf_authority::workspace_projection_graph_iri(graph_id);
                let rdf_store = crate::rdf_service::open_graph_store(&graph_dir)
                    .expect("open graph RDF after flush");
                let projected = SparqlEvaluator::new()
                    .parse_query(&format!(
                        "ASK WHERE {{ GRAPH <{projection_iri}> {{ ?s ?p ?o }} \
                         GRAPH <{workspace_projection_iri}> {{ ?ws ?wp ?wo }} }}"
                    ))
                    .expect("parse projection ASK")
                    .on_store(&rdf_store)
                    .execute()
                    .expect("query document projection");
                assert!(matches!(projected, QueryResults::Boolean(true)));
                drop(rdf_store);

                let document_search = crate::mcp_search_service::mcp_local_search_documents(
                    app.clone(),
                    &json!({ "graphId": graph_id, "query": "Daily Note" }),
                )
                .expect("document search after flush");
                assert_eq!(document_search["total"], 1);
                let block_search = crate::mcp_search_service::mcp_local_search_blocks(
                    app.clone(),
                    &json!({
                        "graphId": graph_id,
                        "query": "projection convergence",
                        "mode": "lexical",
                        "caseSensitive": false,
                    }),
                )
                .expect("block search after flush");
                assert_eq!(block_search["total"], 1);

                let workspace: Value = crate::storage::read_json(
                    &crate::ydoc_paths::workspace_snapshot_path(&graph_dir),
                )
                .expect("workspace snapshot after flush");
                assert_eq!(workspace["counts"]["documents"], 1);
                assert_eq!(workspace["documents"][0]["id"], document_id);

                // Flush is dirty-aware: an unchanged second call performs no
                // cold save and therefore cannot manufacture a revision.
                let revision = record.revision;
                let second = apply(
                    &app,
                    &CrdtOperation {
                        operation_id: "fid004-flush-2".to_string(),
                        kind: "crdt.flush".to_string(),
                        graph_id: graph_id.to_string(),
                        document_id: None,
                        payload: json!({}),
                        enqueue_timestamp: "2".to_string(),
                        trace_context: Default::default(),
                    },
                )
                .await
                .expect("idempotent second flush");
                assert_eq!(second["workspaceFlushed"], false);
                assert_eq!(second["documentsFlushed"], json!([]));
                let unchanged = crate::document_service::read_document(
                    app.clone(),
                    graph_id.to_string(),
                    document_id.to_string(),
                )
                .expect("stored document after second flush");
                assert_eq!(unchanged.revision, revision);

                // A document-scoped flush must not drain sibling rooms. This
                // mirrors ManagedCrdtChannel.flush(documentId) on desktop.
                for (id, text) in [
                    ("scoped-document", "Only this room should flush now."),
                    ("sibling-document", "This room should remain live-only."),
                ] {
                    let remote = crate::crdt_engine::builder::ydoc_from_tiptap_json(&json!({
                        "type": "doc",
                        "content": [{
                            "type": "paragraph",
                            "attrs": { "data-block-id": format!("block-{id}") },
                            "content": [{ "type": "text", "text": text }],
                        }],
                    }));
                    let room = registry
                        .get_or_create(
                            &format!("doc:{graph_id}:{id}"),
                            crate::ydoc_paths::document_ydoc_state_path(&graph_dir, id),
                        )
                        .await
                        .expect("scoped test room");
                    assert!(room
                        .apply_client_update(&full_update(&remote))
                        .await
                        .expect("apply scoped test update"));
                }
                let scoped = apply(
                    &app,
                    &CrdtOperation {
                        operation_id: "fid004-flush-scoped".to_string(),
                        kind: "crdt.flush".to_string(),
                        graph_id: graph_id.to_string(),
                        document_id: Some("scoped-document".to_string()),
                        payload: json!({}),
                        enqueue_timestamp: "3".to_string(),
                        trace_context: Default::default(),
                    },
                )
                .await
                .expect("document-scoped flush");
                assert_eq!(scoped["documentsFlushed"], json!(["scoped-document"]));
                assert!(crate::document_service::read_document(
                    app.clone(),
                    graph_id.to_string(),
                    "scoped-document".to_string(),
                )
                .is_ok());
                assert!(crate::document_service::read_document(
                    app.clone(),
                    graph_id.to_string(),
                    "sibling-document".to_string(),
                )
                .is_err());

                let remainder = apply(
                    &app,
                    &CrdtOperation {
                        operation_id: "fid004-flush-remainder".to_string(),
                        kind: "crdt.flush".to_string(),
                        graph_id: graph_id.to_string(),
                        document_id: None,
                        payload: json!({}),
                        enqueue_timestamp: "4".to_string(),
                        trace_context: Default::default(),
                    },
                )
                .await
                .expect("graph flush drains remaining room");
                assert_eq!(remainder["documentsFlushed"], json!(["sibling-document"]));
            });
        });

        std::env::remove_var("GARDEN_PROFILE_DIR");
        let _ = std::fs::remove_dir_all(&profile);
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
    }

    #[test]
    fn automatic_flush_coalesces_client_burst_and_explicit_flush_stays_idempotent() {
        use tracing::instrument::WithSubscriber;

        let _serial = crate::test_support::profile_env_serial()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let profile = temp_profile();
        std::env::set_var("GARDEN_PROFILE_DIR", &profile);

        let (provider, exporter, dispatch) = crate::telemetry::test_support::capture(true);
        let projection_count = || {
            provider.force_flush().unwrap();
            exporter
                .get_finished_spans()
                .unwrap()
                .iter()
                .filter(|span| span.name == "document.materialize")
                .count()
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let work = async {
                let app = crate::test_support::build_mock_app_for_tests(true);
                let graph_id = "fid004-auto-debounce";
                let document_id = "daily-note-auto";
                let title = "Automatically Flushed Daily Note";
                create_graph_service(
                    &app,
                    CreateGraphInput {
                        title: "FID-004 Auto Debounce".to_string(),
                        graph_id: Some(graph_id.to_string()),
                        description: None,
                        operation_id: None,
                    },
                )
                .expect("create graph");
                let graph_dir = crate::graph_paths::existing_graph_dir(&app, graph_id)
                    .expect("existing graph dir");
                let registry = app.state::<RoomRegistry>();

                let workspace_room = registry
                    .get_or_create(
                        &format!("workspace:{graph_id}"),
                        crate::ydoc_paths::workspace_ydoc_state_path(&graph_dir),
                    )
                    .await
                    .expect("workspace room");
                workspace_room
                    .configure_projection_flush(graph_id.to_string(), None)
                    .expect("configure workspace auto flush");
                assert!(workspace_room
                    .apply_client_update(&workspace_update(document_id, title))
                    .await
                    .expect("workspace websocket update"));
                workspace_room.schedule_projection_flush(app.clone());

                let document_room = registry
                    .get_or_create(
                        &format!("doc:{graph_id}:{document_id}"),
                        crate::ydoc_paths::document_ydoc_state_path(&graph_dir, document_id),
                    )
                    .await
                    .expect("document room");
                document_room
                    .configure_projection_flush(graph_id.to_string(), Some(document_id.to_string()))
                    .expect("configure document auto flush");

                // Three independent sync clients land inside one 600ms window.
                // Their Yjs structs merge, but only the last debounce generation
                // may project the document.
                for index in 1..=3 {
                    assert!(document_room
                        .apply_client_update(&document_update(
                            &format!("auto-block-{index}"),
                            &format!("automatic websocket burst sentinel {index}"),
                        ))
                        .await
                        .expect("document websocket burst update"));
                    document_room.schedule_projection_flush(app.clone());
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                assert!(
                    crate::document_service::read_document(
                        app.clone(),
                        graph_id.to_string(),
                        document_id.to_string(),
                    )
                    .is_err(),
                    "document cold projection ran before the 600ms debounce"
                );

                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(4);
                let record = loop {
                    if !document_room.needs_projection_flush() {
                        if let Ok(record) = crate::document_service::read_document(
                            app.clone(),
                            graph_id.to_string(),
                            document_id.to_string(),
                        ) {
                            break record;
                        }
                    }
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "automatic document projection flush timed out"
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                };
                assert_eq!(record.revision, 1, "burst must make one cold save");
                assert_eq!(record.title, title);
                assert_eq!(record.blocks.len(), 3);
                assert!(record.rdf_triple_count > 0);

                let workspace: Value = crate::storage::read_json(
                    &crate::ydoc_paths::workspace_snapshot_path(&graph_dir),
                )
                .expect("workspace auto projection");
                assert_eq!(workspace["documents"][0]["id"], document_id);
                let search = crate::mcp_search_service::mcp_local_search_blocks(
                    app.clone(),
                    &json!({
                        "graphId": graph_id,
                        "query": "websocket burst sentinel",
                        "mode": "lexical",
                        "caseSensitive": false,
                    }),
                )
                .expect("search automatic projection");
                assert_eq!(search["total"], 3);

                assert_eq!(
                    projection_count(),
                    1,
                    "burst must coalesce into one projection"
                );
                assert!(
                    !document_room.needs_projection_flush(),
                    "projection tail completed"
                );

                // Stay past a second full debounce window: no trailing task
                // may project again or bump the cold revision.
                tokio::time::sleep(std::time::Duration::from_millis(750)).await;
                assert_eq!(
                    projection_count(),
                    1,
                    "burst left a redundant projection task"
                );
                let settled = crate::document_service::read_document(
                    app.clone(),
                    graph_id.to_string(),
                    document_id.to_string(),
                )
                .expect("settled automatic projection");
                assert_eq!(settled.revision, 1, "no trailing redundant save");

                crate::crdt_projection_flush::flush_document_projection(
                    app.clone(),
                    graph_id,
                    document_id,
                )
                .await
                .expect("explicit flush after automatic flush");
                let explicit = crate::document_service::read_document(
                    app.clone(),
                    graph_id.to_string(),
                    document_id.to_string(),
                )
                .expect("projection after explicit flush");
                assert_eq!(explicit.revision, 1, "explicit clean flush is idempotent");
                assert_eq!(
                    projection_count(),
                    1,
                    "explicit clean flush must not project again"
                );
            };
            crate::app_runtime::async_runtime::block_on(work.with_subscriber(dispatch.clone()));
        }));

        std::env::remove_var("GARDEN_PROFILE_DIR");
        let _ = std::fs::remove_dir_all(&profile);
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
    }
}
