//! `emporium::object_query` in the app: the engine's, plus the tests that reach the app, hosted here under the module path they had.

pub use garden_engine::emporium::object_query::*;

// The module's own imports, which its tests reach through `use super::*`.
#[allow(unused_imports)]
use crate::app_runtime::AppHandle;
#[allow(unused_imports)]
use crate::emporium::chamber_ontology::resolve_ingest_contract;
#[allow(unused_imports)]
use crate::emporium::contract::{ClassSpec, Datatype, PredicateSpec, VocabularyContract};
#[allow(unused_imports)]
use crate::emporium::memory_applier::open_memory_store;
#[allow(unused_imports)]
use crate::emporium::objects::{class_rdf_type, ObjectError};
#[allow(unused_imports)]
use crate::emporium::query_emit::{self, QueryEmitError};
#[allow(unused_imports)]
use crate::emporium::query_engine::{self, resolve_class_scope};
#[allow(unused_imports)]
use crate::emporium::sweep;
#[allow(unused_imports)]
use crate::rdf_authority::memory_projection_graph_iri;
#[allow(unused_imports)]
use crate::rdf_query_service::execute_sparql_query;
#[allow(unused_imports)]
use oxigraph::store::Store;
#[allow(unused_imports)]
use serde_json::Value;
#[allow(unused_imports)]
use std::collections::{BTreeMap, BTreeSet};

/// End-to-end tests over REAL ingested fixtures (real oxigraph store, real
/// spine ingestion — no mocks), proving `run_object_query` itself, not just
/// its pure helpers. Mirrors `query_engine.rs`'s `headless_tests` harness
/// (`build_mock_app_for_tests` + `GARDEN_PROFILE_DIR` isolation).
#[cfg(all(test, feature = "headless"))]
mod headless_tests {
    use super::*;
    use crate::emporium::planner::memory_record_subject;
    use crate::emporium::schemas::{MemoryRecordIn, SourceRefIn};
    use crate::emporium::vocab_routes::render_object_query_markdown;
    use crate::geist_memory_service::ingest_memory_record;
    use crate::graph_service::{create_graph_service, CreateGraphInput};
    use serde_json::json;

    fn temp_profile(name: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir().join(format!("garden-object-query-{name}-{nanos}"))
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

    fn base_record(
        client_ref: &str,
        kind: &str,
        content: &str,
        observed_at_ms: i64,
    ) -> MemoryRecordIn {
        MemoryRecordIn {
            client_ref: Some(client_ref.to_string()),
            scope: "agent".to_string(),
            kind: kind.to_string(),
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
            observed_at: Some(observed_at_ms),
            valid_from: Some(observed_at_ms),
            is_current: Some(true),
            confidence: None,
            valence: None,
            agent_id: Some("gamma".to_string()),
            observer_agent_id: None,
            tags: vec![],
            supersedes_ref: None,
            contradicts_ref: None,
        }
    }

    fn record_with_confidence(
        client_ref: &str,
        kind: &str,
        content: &str,
        observed_at_ms: i64,
        confidence: f64,
    ) -> MemoryRecordIn {
        let mut r = base_record(client_ref, kind, content, observed_at_ms);
        r.confidence = Some(confidence);
        r
    }

    fn observed_record(
        client_ref: &str,
        content: &str,
        observed_at_ms: i64,
        observer: &str,
    ) -> MemoryRecordIn {
        let mut r = base_record(client_ref, "ClaimMemory", content, observed_at_ms);
        // I2 (voice containment): a record carrying BOTH a voice leaf
        // (`mem:agentId`) and a witness (`mem:observedBy`) must have the leaf
        // name an `agt:Voice` of THAT witness — clear the default agent_id so
        // this fixture (testing observer scoping only) never trips I2.
        r.agent_id = None;
        r.observer_agent_id = Some(observer.to_string());
        r
    }

    fn ingest(app: &crate::app_runtime::AppHandle, graph_id: &str, r: MemoryRecordIn) {
        let outcome =
            crate::app_runtime::async_runtime::block_on(ingest_memory_record(app, graph_id, r))
                .expect("ingest");
        assert_eq!(outcome["ok"], json!(true), "{outcome}");
    }

    fn new_graph(app: &crate::app_runtime::AppHandle, graph_id: &str) {
        create_graph_service(
            app,
            CreateGraphInput {
                graph_id: Some(graph_id.to_string()),
                title: graph_id.to_string(),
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

    #[test]
    fn criteria_cover_every_operator_family_over_real_ingested_memory_records() {
        run_isolated("operators", || {
            let app = crate::test_support::build_mock_app_for_tests(true);
            let graph_id = "oq-operators";
            new_graph(&app, graph_id);

            let t0 = 1_718_700_000_000i64;
            let t1 = t0 + 3_600_000; // an hour later
            let tea = record_with_confidence("oq-tea", "ClaimMemory", "vera likes tea", t0, 0.9);
            let coffee = record_with_confidence(
                "oq-coffee",
                "ProfileMemory",
                "vera dislikes coffee",
                t1,
                0.4,
            );
            ingest(&app, graph_id, tea);
            ingest(&app, graph_id, coffee);

            let run = |criteria: Value| {
                run_object_query(
                    &app,
                    graph_id,
                    "sophia-memory-core",
                    "MemoryRecord",
                    &criteria,
                    &ObjectQueryOptions::default(),
                )
                .expect("query runs")
            };
            let content_contains = |outcome: &ObjectQueryOutcome, needle: &str| -> bool {
                outcome.objects.iter().any(|o| {
                    o.predicates
                        .get("http://mnemosyne.dev/memory#content")
                        .map(|values| values.iter().any(|v| v.contains(needle)))
                        .unwrap_or(false)
                })
            };

            // string eq
            let out = run(json!({ "mem:kind": "ClaimMemory" }));
            assert_eq!(out.objects.len(), 1, "{out:?}");
            assert!(content_contains(&out, "tea"), "{out:?}");

            // string contains
            let out = run(json!({ "mem:content": { "contains": "coffee" } }));
            assert_eq!(out.objects.len(), 1, "{out:?}");
            assert!(content_contains(&out, "coffee"), "{out:?}");

            // dateTime after
            let out = run(json!({ "mem:observedAt": { "after": t0 + 1_000 } }));
            assert_eq!(out.objects.len(), 1, "{out:?}");
            assert!(content_contains(&out, "coffee"), "{out:?}");

            // dateTime before
            let out = run(json!({ "mem:observedAt": { "before": t0 + 1_000 } }));
            assert_eq!(out.objects.len(), 1, "{out:?}");
            assert!(content_contains(&out, "tea"), "{out:?}");

            // numeric eq
            let out = run(json!({ "mem:confidence": 0.9 }));
            assert_eq!(out.objects.len(), 1, "{out:?}");
            assert!(content_contains(&out, "tea"), "{out:?}");

            // boolean eq — both records are isCurrent=true
            let out = run(json!({ "mem:isCurrent": true }));
            assert_eq!(out.objects.len(), 2, "{out:?}");

            // uri eq — mem:observedBy over a witnessed record (needs its own
            // observer supplied, proven separately below alongside the
            // commons/observer scoping tests; here just prove the criteria
            // key/operator resolve and run without error against a class
            // that has the predicate declared.
            let out = run_object_query(
                &app,
                graph_id,
                "sophia-memory-core",
                "MemoryRecord",
                &json!({ "mem:observedBy": "urn:sophia:agent:nobody-here" }),
                &ObjectQueryOptions::default(),
            )
            .expect("uri-eq criteria runs (even with zero matches)");
            assert!(out.objects.is_empty());
            assert!(
                !out.warnings.is_empty(),
                "zero match must warn, not be silent"
            );
        });
    }

    #[test]
    fn unknown_criteria_key_is_a_loud_rejection_naming_legal_keys() {
        run_isolated("loud-rejection", || {
            let app = crate::test_support::build_mock_app_for_tests(true);
            let graph_id = "oq-loud-rejection";
            new_graph(&app, graph_id);

            let err = run_object_query(
                &app,
                graph_id,
                "sophia-memory-core",
                "MemoryRecord",
                &json!({ "notAField": "x" }),
                &ObjectQueryOptions::default(),
            )
            .unwrap_err();
            assert_eq!(err.status(), 400);
            assert!(err.message().contains("notAField"));
            assert!(err.message().contains("legal keys"));
            assert!(err.message().contains("mem:kind"), "{}", err.message());
        });
    }

    #[test]
    fn illegal_operator_for_datatype_is_a_loud_rejection_naming_legal_operators() {
        run_isolated("loud-operator-rejection", || {
            let app = crate::test_support::build_mock_app_for_tests(true);
            let graph_id = "oq-loud-operator-rejection";
            new_graph(&app, graph_id);

            // mem:kind is a string; "after" is a dateTime-only operator.
            let err = run_object_query(
                &app,
                graph_id,
                "sophia-memory-core",
                "MemoryRecord",
                &json!({ "mem:kind": { "after": 1_718_700_000_000i64 } }),
                &ObjectQueryOptions::default(),
            )
            .unwrap_err();
            assert_eq!(err.status(), 400);
            assert!(err.message().contains("after"));
            assert!(err.message().contains("legal operators"));
        });
    }

    #[test]
    fn commons_only_default_hides_a_membrane_record_until_observer_supplied() {
        run_isolated("commons-only", || {
            let app = crate::test_support::build_mock_app_for_tests(true);
            let graph_id = "oq-commons-only";
            new_graph(&app, graph_id);

            let t0 = 1_718_700_000_000i64;
            let commons = base_record("oq-commons", "ClaimMemory", "commons: vera likes tea", t0);
            let witnessed_subject = memory_record_subject(
                graph_id,
                &observed_record(
                    "oq-witnessed",
                    "witness-only: a secret",
                    t0,
                    "agent-witness-y",
                ),
            );
            ingest(&app, graph_id, commons);
            ingest(
                &app,
                graph_id,
                observed_record(
                    "oq-witnessed",
                    "witness-only: a secret",
                    t0,
                    "agent-witness-y",
                ),
            );

            // No observer: commons only — the witnessed record must NOT appear.
            let no_observer = run_object_query(
                &app,
                graph_id,
                "sophia-memory-core",
                "MemoryRecord",
                &json!({}),
                &ObjectQueryOptions::default(),
            )
            .expect("commons-only query runs");
            assert_eq!(no_observer.scope.perspectives, "commons");
            assert_eq!(no_observer.objects.len(), 1, "{no_observer:?}");
            assert!(no_observer
                .objects
                .iter()
                .all(|o| o.subject != witnessed_subject));

            // With the observer supplied: commons ∪ that witness's membrane —
            // an OBSERVER UNION, the witnessed record is now reachable too.
            let with_observer = run_object_query(
                &app,
                graph_id,
                "sophia-memory-core",
                "MemoryRecord",
                &json!({}),
                &ObjectQueryOptions {
                    observer: Some("agent-witness-y".to_string()),
                    ..Default::default()
                },
            )
            .expect("observer-scoped query runs");
            assert_eq!(with_observer.scope.perspectives, "observer");
            assert_eq!(with_observer.objects.len(), 2, "{with_observer:?}");
            assert!(with_observer
                .objects
                .iter()
                .any(|o| o.subject == witnessed_subject));
        });
    }

    #[test]
    fn perspectives_all_merges_every_membrane_with_witness_attribution() {
        run_isolated("perspectives-all", || {
            let app = crate::test_support::build_mock_app_for_tests(true);
            let graph_id = "oq-perspectives-all";
            new_graph(&app, graph_id);

            let t0 = 1_718_700_000_000i64;
            ingest(
                &app,
                graph_id,
                base_record("oq-pa-commons", "ClaimMemory", "commons memory", t0),
            );
            ingest(
                &app,
                graph_id,
                observed_record("oq-pa-a", "witness A memory", t0, "agent-pa-a"),
            );
            ingest(
                &app,
                graph_id,
                observed_record("oq-pa-b", "witness B memory", t0, "agent-pa-b"),
            );

            // Neither observer alone sees the other's testimony.
            let a_only = run_object_query(
                &app,
                graph_id,
                "sophia-memory-core",
                "MemoryRecord",
                &json!({}),
                &ObjectQueryOptions {
                    observer: Some("agent-pa-a".to_string()),
                    ..Default::default()
                },
            )
            .expect("a-only query runs");
            assert_eq!(a_only.objects.len(), 2, "{a_only:?}"); // commons + A

            // perspectives="all": every discovered membrane merged.
            let all = run_object_query(
                &app,
                graph_id,
                "sophia-memory-core",
                "MemoryRecord",
                &json!({}),
                &ObjectQueryOptions {
                    perspectives: Some("all".to_string()),
                    ..Default::default()
                },
            )
            .expect("perspectives=all query runs");
            assert_eq!(all.scope.perspectives, "all");
            assert_eq!(all.objects.len(), 3, "{all:?}");
            // Merged testimony is never anonymous: every result names its
            // witnessGraph, and they are NOT all the same graph.
            assert!(all.objects.iter().all(|o| o.witness_graph.is_some()));
            let distinct_graphs: std::collections::BTreeSet<&str> = all
                .objects
                .iter()
                .map(|o| o.witness_graph.as_deref().unwrap())
                .collect();
            assert_eq!(distinct_graphs.len(), 3, "{distinct_graphs:?}");
        });
    }

    #[test]
    fn contested_lineage_is_flagged_with_sibling_head_refs() {
        run_isolated("contested", || {
            let app = crate::test_support::build_mock_app_for_tests(true);
            let graph_id = "oq-contested";
            new_graph(&app, graph_id);

            let t0 = 1_718_700_000_000i64;
            let h = base_record("oq-h", "ClaimMemory", "vera prefers fish CLI", t0);
            let h_subject = memory_record_subject(graph_id, &h);
            ingest(&app, graph_id, h);
            let mut a = base_record("oq-a", "ClaimMemory", "vera prefers zsh", t0 + 1_000);
            a.supersedes_ref = Some(h_subject.clone());
            let mut b = base_record("oq-b", "ClaimMemory", "vera prefers nushell", t0 + 1_000);
            b.supersedes_ref = Some(h_subject.clone());
            let (ra, rb) = crate::app_runtime::async_runtime::block_on(async {
                tokio::join!(
                    ingest_memory_record(&app, graph_id, a),
                    ingest_memory_record(&app, graph_id, b),
                )
            });
            assert_eq!(ra.expect("A ingest ran")["ok"], json!(true));
            assert_eq!(rb.expect("B ingest ran")["ok"], json!(true));

            let out = run_object_query(
                &app,
                graph_id,
                "sophia-memory-core",
                "MemoryRecord",
                &json!({}),
                &ObjectQueryOptions::default(),
            )
            .expect("contested query runs");
            // H is superseded — excluded by default (current heads only).
            assert!(out.objects.iter().all(|o| o.subject != h_subject));
            let contested_objects: Vec<&HydratedObject> = out
                .objects
                .iter()
                .filter(|o| o.contested == Some(true))
                .collect();
            assert_eq!(contested_objects.len(), 2, "{out:?}");
            for obj in &contested_objects {
                assert_eq!(obj.sibling_heads.len(), 1, "{obj:?}");
                assert_ne!(obj.sibling_heads[0], obj.subject);
                assert!(contested_objects
                    .iter()
                    .any(|other| &other.subject == &obj.sibling_heads[0]));
            }
        });
    }

    #[test]
    fn as_of_reconstructs_a_historical_head_for_a_contested_class() {
        run_isolated("contested-asof", || {
            let app = crate::test_support::build_mock_app_for_tests(true);
            let graph_id = "oq-contested-asof";
            new_graph(&app, graph_id);

            let t0 = 1_718_700_000_000i64;
            let t1 = t0 + 3_600_000;
            let h = base_record("oq-asof-h", "ClaimMemory", "vera prefers fish CLI", t0);
            let h_subject = memory_record_subject(graph_id, &h);
            ingest(&app, graph_id, h);
            let mut a = base_record("oq-asof-a", "ClaimMemory", "vera prefers zsh now", t1);
            a.supersedes_ref = Some(h_subject.clone());
            ingest(&app, graph_id, a);

            // Live: H is superseded, excluded by default.
            let live = run_object_query(
                &app,
                graph_id,
                "sophia-memory-core",
                "MemoryRecord",
                &json!({}),
                &ObjectQueryOptions::default(),
            )
            .expect("live query runs");
            assert!(live.objects.iter().all(|o| o.subject != h_subject));

            // asOf a moment before A existed: H is (still) the head.
            let historical = run_object_query(
                &app,
                graph_id,
                "sophia-memory-core",
                "MemoryRecord",
                &json!({}),
                &ObjectQueryOptions {
                    as_of: Some(json!(t0 + 60_000)),
                    ..Default::default()
                },
            )
            .expect("as_of query runs");
            assert!(historical.objects.iter().any(|o| o.subject == h_subject));
        });
    }

    #[test]
    fn pagination_pages_through_stable_order_with_next_cursor() {
        run_isolated("pagination", || {
            let app = crate::test_support::build_mock_app_for_tests(true);
            let graph_id = "oq-pagination";
            new_graph(&app, graph_id);

            for i in 1..=5 {
                crate::app_runtime::async_runtime::block_on(
                    crate::emporium::objects::create_objects(
                        &app,
                        graph_id,
                        "emporium-bookmark",
                        json!([{
                            "kind": "Bookmark",
                            "localId": format!("pg-{i}"),
                            "url": format!("https://example.test/pg-{i}"),
                            "title": format!("Page {i}"),
                        }]),
                    ),
                )
                .expect("seed bookmark");
            }

            let page1 = run_object_query(
                &app,
                graph_id,
                "emporium-bookmark",
                "Bookmark",
                &json!({}),
                &ObjectQueryOptions {
                    limit: Some(2),
                    ..Default::default()
                },
            )
            .expect("page 1 runs");
            assert_eq!(page1.total_matched, 5);
            assert_eq!(page1.objects.len(), 2);
            assert_eq!(page1.next_cursor, Some(2));

            let page2 = run_object_query(
                &app,
                graph_id,
                "emporium-bookmark",
                "Bookmark",
                &json!({}),
                &ObjectQueryOptions {
                    limit: Some(2),
                    cursor: Some(2),
                    ..Default::default()
                },
            )
            .expect("page 2 runs");
            assert_eq!(page2.objects.len(), 2);
            assert_eq!(page2.next_cursor, Some(4));
            // No overlap between pages.
            let page1_subjects: std::collections::BTreeSet<&str> =
                page1.objects.iter().map(|o| o.subject.as_str()).collect();
            assert!(page2
                .objects
                .iter()
                .all(|o| !page1_subjects.contains(o.subject.as_str())));

            let page3 = run_object_query(
                &app,
                graph_id,
                "emporium-bookmark",
                "Bookmark",
                &json!({}),
                &ObjectQueryOptions {
                    limit: Some(2),
                    cursor: Some(4),
                    ..Default::default()
                },
            )
            .expect("page 3 (last, partial) runs");
            assert_eq!(page3.objects.len(), 1);
            assert_eq!(page3.next_cursor, None);

            let beyond = run_object_query(
                &app,
                graph_id,
                "emporium-bookmark",
                "Bookmark",
                &json!({}),
                &ObjectQueryOptions {
                    limit: Some(2),
                    cursor: Some(10),
                    ..Default::default()
                },
            )
            .expect("beyond-range query runs (not an error)");
            assert!(beyond.objects.is_empty());
            assert!(
                beyond.warnings.iter().any(|w| w.contains("beyond")),
                "{beyond:?}"
            );
        });
    }

    #[test]
    fn markdown_face_escapes_backticks_in_real_field_values() {
        run_isolated("markdown-face", || {
            let app = crate::test_support::build_mock_app_for_tests(true);
            let graph_id = "oq-markdown-face";
            new_graph(&app, graph_id);

            let t0 = 1_718_700_000_000i64;
            let content_with_backticks = "run `ls -la` to list files";
            ingest(
                &app,
                graph_id,
                base_record("oq-md", "ClaimMemory", content_with_backticks, t0),
            );

            let outcome = run_object_query(
                &app,
                graph_id,
                "sophia-memory-core",
                "MemoryRecord",
                &json!({}),
                &ObjectQueryOptions::default(),
            )
            .expect("query runs");
            assert_eq!(outcome.objects.len(), 1);

            let markdown = render_object_query_markdown(&outcome);
            // The backtick must be ESCAPED (backslash + backtick), never left
            // as a bare code-span-breaking character.
            assert!(markdown.contains(r"\`ls -la\`"), "{markdown}");
            // The RAW, unescaped run must not survive (would indicate a
            // broken/naive code-span wrap around arbitrary field content).
            assert!(!markdown.contains("`ls -la`"), "{markdown}");
            assert!(markdown.contains("# sophia-memory-core / MemoryRecord"));
            assert!(markdown.contains("totalMatched:** 1"));
        });
    }
}
