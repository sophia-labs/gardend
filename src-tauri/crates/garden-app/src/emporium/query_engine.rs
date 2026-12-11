//! `emporium::query_engine` in the app: the engine's, plus the tests that reach the app, hosted here under the module path they had.

pub use garden_engine::emporium::query_engine::*;

// The module's own imports, which its tests reach through `use super::*`.
#[allow(unused_imports)]
use crate::app_runtime::AppHandle;
#[allow(unused_imports)]
use crate::emporium::class_dispatch::{self, DispatchRoute};
#[allow(unused_imports)]
use crate::emporium::contract::VocabularyContract;
#[allow(unused_imports)]
use crate::emporium::memory_applier::open_memory_store;
#[allow(unused_imports)]
use crate::emporium::objects::{class_rdf_type, ObjectError};
#[allow(unused_imports)]
use crate::emporium::query_emit::{self, QueryEmitError};
#[allow(unused_imports)]
use crate::emporium::{chamber_ontology::resolve_ingest_contract, sweep};
#[allow(unused_imports)]
use crate::rdf::graph_subject;
#[allow(unused_imports)]
use crate::rdf_authority::{
    memory_projection_graph_iri, memory_projection_graph_iri_for, user_rdf_graph_iri,
};
#[allow(unused_imports)]
use crate::rdf_query_service::execute_sparql_query;
#[allow(unused_imports)]
use oxigraph::store::Store;
#[allow(unused_imports)]
use serde_json::{json, Value};
#[allow(unused_imports)]
use std::collections::BTreeMap;

#[cfg(all(test, feature = "headless"))]
mod headless_tests {
    use super::*;
    use crate::emporium::planner::memory_record_subject;
    use crate::emporium::schemas::{MemoryRecordIn, SourceRefIn};
    use crate::geist_memory_service::ingest_memory_record;
    use crate::graph_service::{create_graph_service, CreateGraphInput};

    fn temp_profile(name: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir().join(format!("garden-query-engine-{name}-{nanos}"))
    }

    fn seed_graph(app: &crate::app_runtime::AppHandle, graph_id: &str, title: &str) {
        create_graph_service(
            app,
            CreateGraphInput {
                graph_id: Some(graph_id.to_string()),
                title: title.to_string(),
                description: None,
                operation_id: None,
            },
        )
        .expect("create graph");
        crate::app_runtime::async_runtime::block_on(
            crate::document_mutation_service::mcp_local_write_document(
                app.clone(),
                &serde_json::json!({
                    "graph_id": graph_id,
                    "document_id": "doc-shell",
                    "tiptapJson": {
                        "type": "doc",
                        "content": [{
                            "type": "paragraph",
                            "attrs": {"data-block-id": "abc"},
                            "content": [{"type": "text", "text": "A memory source."}]
                        }]
                    }
                }),
            ),
        )
        .expect("write memory source document");
    }

    fn record(client_ref: &str, content: &str, supersedes: Option<String>) -> MemoryRecordIn {
        MemoryRecordIn {
            client_ref: Some(client_ref.to_string()),
            scope: "agent".to_string(),
            kind: "ClaimMemory".to_string(),
            content_orientation: "knowledge".to_string(),
            visibility: "private".to_string(),
            status: "active".to_string(),
            content: content.to_string(),
            source_refs: vec![SourceRefIn {
                source_kind: "DocumentBlock".to_string(),
                source_label: None,
                block_id: Some("abc".to_string()),
                document_id: Some("doc-shell".to_string()),
                external_id: None,
                external_uri: None,
                observed_at: None,
                trust_tier: None,
            }],
            evidence: vec![],
            observed_at: Some(1_718_700_000_000),
            valid_from: Some(1_718_700_000_000),
            is_current: Some(true),
            confidence: None,
            valence: None,
            agent_id: Some("gamma".to_string()),
            observer_agent_id: None,
            tags: vec![],
            supersedes_ref: supersedes,
            contradicts_ref: None,
        }
    }

    fn record_at(
        client_ref: &str,
        content: &str,
        supersedes: Option<String>,
        observed_at_ms: i64,
    ) -> MemoryRecordIn {
        let mut r = record(client_ref, content, supersedes);
        r.observed_at = Some(observed_at_ms);
        r.valid_from = Some(observed_at_ms);
        r
    }

    fn observed_record(client_ref: &str, content: &str, observer: &str) -> MemoryRecordIn {
        let mut r = record(client_ref, content, None);
        // I2 (voice containment): a record carrying BOTH a voice leaf
        // (`mem:agentId`) and a witness (`mem:observedBy`) must have the leaf
        // name an `agt:Voice` of THAT witness — `record()`'s default
        // `agent_id: Some("gamma")` has no such relation to a synthetic
        // observer, so clear it here (this fixture tests observer scoping,
        // not the voice-containment invariant).
        r.agent_id = None;
        r.observer_agent_id = Some(observer.to_string());
        r
    }

    fn run_isolated(name: &str, body: impl FnOnce() + std::panic::UnwindSafe) {
        let _serial = crate::test_support::profile_env_serial()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let profile = temp_profile(name);
        std::env::set_var("GARDEN_PROFILE_DIR", &profile);
        let result = std::panic::catch_unwind(body);
        std::env::remove_var("GARDEN_PROFILE_DIR");
        let _ = std::fs::remove_dir_all(&profile);
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
    }

    #[test]
    fn by_id_reads_the_seeded_bookmark_and_warns_on_a_missing_subject() {
        run_isolated("byid", || {
            let app = crate::test_support::build_mock_app_for_tests(true);
            let graph_id = "query-engine-byid";
            seed_graph(&app, graph_id, "Query Engine ByID");

            crate::app_runtime::async_runtime::block_on(crate::emporium::objects::create_objects(
                &app,
                graph_id,
                "emporium-bookmark",
                serde_json::json!([{
                    "kind": "Bookmark",
                    "localId": "qe-book",
                    "url": "https://example.test/qe",
                    "title": "QE Book",
                }]),
            ))
            .expect("seed bookmark");

            let subject_read = crate::emporium::objects::read_object(
                &app,
                graph_id,
                "emporium-bookmark",
                "Bookmark",
                "qe-book",
            )
            .expect("read seeded subject");
            let subject = subject_read["subject"].as_str().unwrap().to_string();

            let outcome = run_named_query(
                &app,
                graph_id,
                "emporium-bookmark",
                "Bookmark",
                "byId",
                None,
                &serde_json::json!({ "subject": subject }),
            )
            .expect("byId runs");
            assert!(
                !outcome.rows.is_empty(),
                "{outcome:?}",
                outcome = outcome.rows
            );
            assert!(
                outcome.warnings.is_empty(),
                "found subject ⇒ no warning: {:?}",
                outcome.warnings
            );

            let missing = run_named_query(
                &app,
                graph_id,
                "emporium-bookmark",
                "Bookmark",
                "byId",
                None,
                &serde_json::json!({ "subject": "urn:sophia:no-such-subject" }),
            )
            .expect("byId runs even on a miss");
            assert!(missing.rows.is_empty());
            assert_eq!(
                missing.warnings.len(),
                1,
                "the silent zero is flagged loudly"
            );
            assert!(
                missing.warnings[0].contains("no such subject")
                    || missing.warnings[0].contains("no triples found")
            );
        });
    }

    /// The BLOCKING scenario the review named, exercised through the FULL
    /// `run_named_query` call (not just the pure validator): a `subject`
    /// param carrying `>` plus SPARQL syntax must be a structured rejection,
    /// never silently spliced into `<{subject}> ?p ?o` where it could break
    /// out into a `UNION`/`GRAPH` clause reaching outside the resolved scope.
    #[test]
    fn by_id_rejects_a_subject_param_carrying_sparql_injection_syntax() {
        run_isolated("byid-injection", || {
            let app = crate::test_support::build_mock_app_for_tests(true);
            let graph_id = "query-engine-byid-injection";
            seed_graph(&app, graph_id, "Query Engine ByID Injection");

            let injected_subject =
                "urn:sophia:x> } UNION { GRAPH <urn:mnemosyne:local:graph:query-engine-byid-injection:projection:memory:agent:secret> { ?s ?p ?o";
            let err = run_named_query(
                &app,
                graph_id,
                "emporium-bookmark",
                "Bookmark",
                "byId",
                None,
                &serde_json::json!({ "subject": injected_subject }),
            )
            .unwrap_err();
            assert_eq!(err.status(), 400, "{}", err.message());

            let lineage_err = run_named_query(
                &app,
                graph_id,
                "sophia-memory-core",
                "MemoryRecord",
                "lineageOf",
                None,
                &serde_json::json!({ "subject": injected_subject }),
            )
            .unwrap_err();
            assert_eq!(lineage_err.status(), 400, "{}", lineage_err.message());
        });
    }

    #[test]
    fn count_by_rejects_an_undeclared_attr_and_counts_a_declared_one() {
        run_isolated("countby", || {
            let app = crate::test_support::build_mock_app_for_tests(true);
            let graph_id = "query-engine-countby";
            seed_graph(&app, graph_id, "Query Engine CountBy");

            for (id, title) in [("b1", "Alpha"), ("b2", "Beta")] {
                crate::app_runtime::async_runtime::block_on(
                    crate::emporium::objects::create_objects(
                        &app,
                        graph_id,
                        "emporium-bookmark",
                        serde_json::json!([{
                            "kind": "Bookmark",
                            "localId": id,
                            "url": format!("https://example.test/{id}"),
                            "title": title,
                        }]),
                    ),
                )
                .expect("seed bookmark");
            }

            let rejected = run_named_query(
                &app,
                graph_id,
                "emporium-bookmark",
                "Bookmark",
                "countBy",
                None,
                &serde_json::json!({ "attr": "notAField" }),
            )
            .unwrap_err();
            assert_eq!(rejected.status(), 400);
            assert!(rejected.message().contains("legal values"));

            let counted = run_named_query(
                &app,
                graph_id,
                "emporium-bookmark",
                "Bookmark",
                "countBy",
                None,
                &serde_json::json!({ "attr": "url" }),
            )
            .expect("countBy runs on a declared attr");
            assert_eq!(
                counted.rows.len(),
                2,
                "two distinct urls, one bookmark each: {:?}",
                counted.rows
            );
        });
    }

    #[test]
    fn current_heads_and_lineage_of_surface_a_real_contested_fork() {
        run_isolated("heads", || {
            let app = crate::test_support::build_mock_app_for_tests(true);
            let graph_id = "query-engine-heads";
            seed_graph(&app, graph_id, "Query Engine Heads");

            let h = record("qe-h", "vera prefers fish CLI", None);
            let h_subject = memory_record_subject(graph_id, &h);
            crate::app_runtime::async_runtime::block_on(ingest_memory_record(&app, graph_id, h))
                .expect("file H");
            let a = record("qe-a", "vera prefers zsh", Some(h_subject.clone()));
            let b = record("qe-b", "vera prefers nushell", Some(h_subject.clone()));
            crate::app_runtime::async_runtime::block_on(ingest_memory_record(&app, graph_id, a))
                .expect("file A (supersedes H)");
            crate::app_runtime::async_runtime::block_on(ingest_memory_record(&app, graph_id, b))
                .expect("file B (also supersedes H)");

            let heads = run_named_query(
                &app,
                graph_id,
                "sophia-memory-core",
                "MemoryRecord",
                "currentHeads",
                None,
                &serde_json::json!({}),
            )
            .expect("currentHeads runs");
            let contested_row = heads
                .rows
                .iter()
                .find(|row| row["contested"] == serde_json::json!(true))
                .expect("a contested lineage is present");
            assert_eq!(
                contested_row["heads"].as_array().map(Vec::len),
                Some(2),
                "{contested_row:?}"
            );

            let chain = run_named_query(
                &app,
                graph_id,
                "sophia-memory-core",
                "MemoryRecord",
                "lineageOf",
                None,
                &serde_json::json!({ "subject": h_subject }),
            )
            .expect("lineageOf runs");
            assert_eq!(
                chain.rows.len(),
                3,
                "H plus its two superseding siblings: {:?}",
                chain.rows
            );
        });
    }

    #[test]
    fn as_of_reconstructs_a_prior_head_after_a_later_supersession() {
        run_isolated("asof", || {
            let app = crate::test_support::build_mock_app_for_tests(true);
            let graph_id = "query-engine-asof";
            seed_graph(&app, graph_id, "Query Engine AsOf");

            let t0 = 1_718_700_000_000i64;
            let t1 = t0 + 3_600_000; // an hour later

            let h = record_at("qe-asof-h", "vera prefers fish CLI", None, t0);
            let h_subject = memory_record_subject(graph_id, &h);
            crate::app_runtime::async_runtime::block_on(ingest_memory_record(&app, graph_id, h))
                .expect("file H at t0");

            let a = record_at(
                "qe-asof-a",
                "vera prefers zsh now",
                Some(h_subject.clone()),
                t1,
            );
            crate::app_runtime::async_runtime::block_on(ingest_memory_record(&app, graph_id, a))
                .expect("file A (supersedes H) at t1");

            // Live: H is superseded, A is the sole current head.
            let live = run_named_query(
                &app,
                graph_id,
                "sophia-memory-core",
                "MemoryRecord",
                "currentHeads",
                None,
                &serde_json::json!({}),
            )
            .expect("live currentHeads runs");
            let live_row = live
                .rows
                .iter()
                .find(|row| row["lineage"] == serde_json::json!(h_subject))
                .expect("lineage present live");
            assert_eq!(live_row["heads"].as_array().map(Vec::len), Some(1));
            assert_ne!(
                live_row["heads"][0],
                serde_json::json!(h_subject),
                "{live_row:?}"
            );

            // asOf a moment BEFORE A existed: H is (still) the head.
            let historical = run_named_query(
                &app,
                graph_id,
                "sophia-memory-core",
                "MemoryRecord",
                "currentHeads",
                None,
                &serde_json::json!({ "asOf": t0 + 60_000 }),
            )
            .expect("asOf currentHeads runs");
            let historical_row = historical
                .rows
                .iter()
                .find(|row| row["lineage"] == serde_json::json!(h_subject))
                .expect("lineage present historically");
            assert_eq!(
                historical_row["heads"],
                serde_json::json!([h_subject]),
                "{historical_row:?}"
            );
        });
    }

    /// The exact scenario the sweep.rs review finding named: H lives in the
    /// shared COMMONS; a witness later supersedes it with A filed in THAT
    /// witness's own membrane graph, a DIFFERENT graph than H. An
    /// observer-scoped `asOf` after A must see the supersession — H must NOT
    /// resurrect as a second "current" head just because the commons branch
    /// of the scoped union can't see into the membrane branch.
    #[test]
    fn as_of_sees_a_cross_graph_supersession_when_observer_is_supplied() {
        run_isolated("asof-cross-graph", || {
            let app = crate::test_support::build_mock_app_for_tests(true);
            let graph_id = "query-engine-asof-cross-graph";
            seed_graph(&app, graph_id, "Query Engine AsOf Cross Graph");

            let t0 = 1_718_700_000_000i64;
            let t1 = t0 + 3_600_000; // an hour later

            // H is filed in the shared COMMONS (no observer).
            let h = record_at("qe-xg-h", "vera prefers fish CLI", None, t0);
            let h_subject = memory_record_subject(graph_id, &h);
            crate::app_runtime::async_runtime::block_on(ingest_memory_record(&app, graph_id, h))
                .expect("file H in commons at t0");

            // A supersedes H but is filed in a WITNESS's OWN membrane, not
            // commons (I2 voice containment: clear the default agent_id when
            // setting observer_agent_id, same discipline `observed_record`
            // uses elsewhere in this module).
            let mut a = record_at(
                "qe-xg-a",
                "vera prefers zsh now",
                Some(h_subject.clone()),
                t1,
            );
            a.agent_id = None;
            a.observer_agent_id = Some("agent-xg-witness".to_string());
            crate::app_runtime::async_runtime::block_on(ingest_memory_record(&app, graph_id, a))
                .expect("file A (supersedes H, in the witness membrane) at t1");

            // asOf AFTER A, WITH the observer supplied (commons ∪ that
            // membrane): A must be the SOLE head.
            let after = run_named_query(
                &app,
                graph_id,
                "sophia-memory-core",
                "MemoryRecord",
                "currentHeads",
                Some("agent-xg-witness"),
                &serde_json::json!({ "asOf": t1 + 60_000 }),
            )
            .expect("asOf with observer runs");
            let row = after
                .rows
                .iter()
                .find(|row| row["lineage"] == serde_json::json!(h_subject))
                .expect("lineage present");
            assert_eq!(
                row["heads"].as_array().map(Vec::len),
                Some(1),
                "H must be recognized as superseded even though A lives in a DIFFERENT \
                 (membrane) graph than H (commons) — {row:?}"
            );
            assert_ne!(row["heads"][0], serde_json::json!(h_subject), "{row:?}");
        });
    }

    /// The sweep.rs review finding: `heads_as_of` used to exclude ANY
    /// candidate carrying a retraction predicate, with no comparison against
    /// `asOf` — so a record retracted "now" (real wall-clock time) would
    /// vanish even from a historical read of a moment LONG BEFORE that
    /// retraction happened. A retraction is a timestamped event like any
    /// other; an `asOf` query strictly before it must still see the head.
    #[test]
    fn as_of_before_a_later_retraction_still_sees_the_head() {
        run_isolated("asof-retract", || {
            let app = crate::test_support::build_mock_app_for_tests(true);
            let graph_id = "query-engine-asof-retract";
            seed_graph(&app, graph_id, "Query Engine AsOf Retract");

            // Filed long in the past — "now" (the retraction's real
            // wall-clock timestamp, below) is guaranteed to be later.
            let t0 = 1_718_700_000_000i64;
            let h = record_at("qe-asof-retract-h", "vera prefers fish CLI", None, t0);
            let h_subject = memory_record_subject(graph_id, &h);
            crate::app_runtime::async_runtime::block_on(ingest_memory_record(&app, graph_id, h))
                .expect("file H at t0");

            // Live, pre-retraction: H is the sole current head.
            let live_before = run_named_query(
                &app,
                graph_id,
                "sophia-memory-core",
                "MemoryRecord",
                "currentHeads",
                None,
                &serde_json::json!({}),
            )
            .expect("live currentHeads runs");
            let row_before = live_before
                .rows
                .iter()
                .find(|row| row["lineage"] == serde_json::json!(h_subject))
                .expect("lineage present before retraction");
            assert_eq!(row_before["heads"], serde_json::json!([h_subject]));

            // Retract H now (real wall-clock `retractedAt`, long after t0).
            crate::app_runtime::async_runtime::block_on(crate::emporium::write::emporium_retract(
                &app,
                graph_id,
                &h_subject,
                "test: superseded by nothing, just retiring the note",
                "retract",
                None,
            ))
            .expect("retract H");

            // Live, post-retraction: H is excluded — the lineage produces no
            // row at all (a retracted-only lineage has zero current heads).
            let live_after = run_named_query(
                &app,
                graph_id,
                "sophia-memory-core",
                "MemoryRecord",
                "currentHeads",
                None,
                &serde_json::json!({}),
            )
            .expect("live currentHeads (post-retraction) runs");
            assert!(
                !live_after
                    .rows
                    .iter()
                    .any(|row| row["lineage"] == serde_json::json!(h_subject)),
                "H must be excluded live, post-retraction: {live_after:?}"
            );

            // asOf shortly after t0 — LONG BEFORE the retraction above ran —
            // must still see H as the head: the retraction postdates this
            // instant, so it must not hide a head from before it happened.
            let historical = run_named_query(
                &app,
                graph_id,
                "sophia-memory-core",
                "MemoryRecord",
                "currentHeads",
                None,
                &serde_json::json!({ "asOf": t0 + 60_000 }),
            )
            .expect("asOf currentHeads runs");
            let historical_row = historical
                .rows
                .iter()
                .find(|row| row["lineage"] == serde_json::json!(h_subject))
                .expect(
                    "lineage present historically — a later retraction must not hide a head \
                     from before it happened",
                );
            assert_eq!(
                historical_row["heads"],
                serde_json::json!([h_subject]),
                "{historical_row:?}"
            );
        });
    }

    #[test]
    fn observer_split_no_observer_sees_commons_only() {
        run_isolated("observer", || {
            let app = crate::test_support::build_mock_app_for_tests(true);
            let graph_id = "query-engine-observer";
            seed_graph(&app, graph_id, "Query Engine Observer");

            let commons = record("qe-obs-commons", "commons memory: vera likes tea", None);
            let commons_outcome = crate::app_runtime::async_runtime::block_on(
                ingest_memory_record(&app, graph_id, commons),
            )
            .expect("file commons memory");
            assert_eq!(
                commons_outcome["ok"],
                serde_json::json!(true),
                "{commons_outcome}"
            );
            let witnessed = observed_record(
                "qe-obs-witness",
                "witness-only memory: a secret",
                "agent-witness-x",
            );
            let witnessed_subject = memory_record_subject(graph_id, &witnessed);
            let witnessed_outcome = crate::app_runtime::async_runtime::block_on(
                ingest_memory_record(&app, graph_id, witnessed),
            )
            .expect("file witnessed memory");
            assert_eq!(
                witnessed_outcome["ok"],
                serde_json::json!(true),
                "{witnessed_outcome}"
            );

            // No observer: byId sees the commons record …
            let commons_read = run_named_query(
                &app,
                graph_id,
                "sophia-memory-core",
                "MemoryRecord",
                "currentHeads",
                None,
                &serde_json::json!({}),
            )
            .expect("commons currentHeads runs");
            assert!(
                commons_read.rows.len() == 1,
                "commons-only read must NOT see the witnessed lineage: {:?}",
                commons_read.rows
            );

            // …but NOT the witness-only one — byId on it warns "not found" (commons ∪ nothing).
            let miss = run_named_query(
                &app,
                graph_id,
                "sophia-memory-core",
                "MemoryRecord",
                "byId",
                None,
                &serde_json::json!({ "subject": witnessed_subject.clone() }),
            )
            .expect("byId runs even on a commons miss");
            assert!(
                miss.rows.is_empty(),
                "commons-only scope must miss the witness-only record"
            );
            assert_eq!(miss.warnings.len(), 1);

            // With the observer supplied: commons ∪ that observer's membrane — the
            // witnessed record is now reachable.
            let hit = run_named_query(
                &app,
                graph_id,
                "sophia-memory-core",
                "MemoryRecord",
                "byId",
                Some("agent-witness-x"),
                &serde_json::json!({ "subject": witnessed_subject }),
            )
            .expect("byId runs with the observer supplied");
            assert!(
                !hit.rows.is_empty(),
                "commons ∪ observer membrane must reach the witnessed record"
            );
        });
    }
}
