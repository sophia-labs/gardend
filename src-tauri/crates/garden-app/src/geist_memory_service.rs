//! `geist_memory_service` in the app: the engine's, plus the tests that reach the app, hosted here under the module path they had.

pub use garden_engine::geist_memory_service::*;

// The module's own imports, which its tests reach through `use super::*`.
#[allow(unused_imports)]
use crate::app_runtime::AppHandle;
#[allow(unused_imports)]
use crate::{
    clock::{epoch_millis, timestamp},
    emporium::planner::{memory_record_subject, record_observer},
    emporium::schemas::{IngestPayload, IngestRequest, MemoryRecordIn, SourceRefIn},
    emporium::spine::{apply_and_assert, gather_and_plan},
    geist_memory_archive::write_memory_archive_document,
    geist_memory_rdf::materialize_memory_store,
    geist_memory_store::{
        memory_sort_key, read_memory_store, write_memory_archive_file, write_memory_store,
        LocalMemoryArchiveRecord, LocalMemoryRecord,
    },
    graph_service::touch_graph_updated_at,
    loopback_agent_memory::OBSERVER_ARGUMENT_KEYS,
    mcp_utils::{
        mcp_arg_string, mcp_arg_string_vec, mcp_arg_u64, mcp_arg_u64_vec, mcp_arg_usize,
        mcp_graph_id_or_default,
    },
    paths::existing_graph_dir,
    profile_service::touch_profile_updated_at,
};

// `remember_outcome_survives_a_real_shacl_halt` drives a GENUINE SHACL Halt
// through the real gate (`gather_and_plan` + `apply_and_assert`), so it needs a
// real per-graph oxigraph store — headless harness, mirrors
// `emporium/state_trace_tests.rs`'s `trace_memory_shacl_halt_is_journaled`.
// NO MOCKS: real store, real SHACL validator, real halted `ApplyReport`.
//
// WHY the injected desired-insert (not a malformed `remember` call): the memory
// shape gate's Rust-level `validate_memory` (I1 + enum membership, run BEFORE
// any plan/apply) already guarantees every SHACL-required predicate
// (`mem:sourceKind`) is present and valid on any request that reaches the
// planner — so a genuine SHACL Violation is structurally unreachable from a
// well-formed `remember` call through the fully public path (the same honest
// gap `state_trace_tests.rs` documents). The desired_inserts seam is the exact
// triple set the gate validates, so injecting there drives the REAL gate
// without a mock.
#[cfg(all(test, feature = "headless"))]
mod headless_tests {
    use super::*;
    use crate::emporium::contract::memory_core_vocabulary;
    use crate::emporium::terms::Term;
    use crate::graph_service::{create_graph_service, CreateGraphInput};
    use oxigraph::model::NamedNode;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn env_serial() -> &'static Mutex<()> {
        crate::test_support::profile_env_serial()
    }

    fn temp_profile(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir().join(format!("garden-remember-violations-{name}-{nanos}"))
    }

    fn mock_app() -> AppHandle {
        crate::test_support::build_mock_app_for_tests(true)
    }

    fn seed_graph(app: &AppHandle, graph_id: &str) {
        create_graph_service(
            app,
            CreateGraphInput {
                graph_id: Some(graph_id.to_string()),
                title: "Remember Violations Lab".to_string(),
                description: None,
                operation_id: None,
            },
        )
        .expect("create graph");
    }

    #[test]
    fn remember_outcome_survives_a_real_shacl_halt() {
        let _serial = env_serial().lock().unwrap_or_else(|p| p.into_inner());
        let profile = temp_profile("halt");
        std::env::set_var("GARDEN_PROFILE_DIR", &profile);
        let result = std::panic::catch_unwind(run_remember_violations_trace);
        std::env::remove_var("GARDEN_PROFILE_DIR");
        let _ = std::fs::remove_dir_all(&profile);
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
    }

    /// A fresh profile with one graph, for the witness tests below.
    fn with_lab(name: &str, graph_id: &str, check: impl FnOnce(AppHandle)) {
        let _serial = env_serial().lock().unwrap_or_else(|p| p.into_inner());
        let profile = temp_profile(name);
        std::env::set_var("GARDEN_PROFILE_DIR", &profile);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let app = mock_app();
            seed_graph(&app, graph_id);
            check(app);
        }));
        std::env::remove_var("GARDEN_PROFILE_DIR");
        let _ = std::fs::remove_dir_all(&profile);
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
    }

    const WITNESS: &str = "agent-0123456789abcdef";
    const OTHER_WITNESS: &str = "agent-fedcba9876543210";

    fn remember(app: &AppHandle, arguments: serde_json::Value) -> serde_json::Value {
        crate::app_runtime::async_runtime::block_on(mcp_local_remember(app.clone(), &arguments))
            .expect("remember")
    }

    fn recall(app: &AppHandle, arguments: serde_json::Value) -> Vec<String> {
        crate::geist_memory_recall_service::mcp_local_recall_memories(app.clone(), &arguments)
            .expect("recall")["memories"]
            .as_array()
            .expect("memories")
            .iter()
            .map(|memory| memory["content"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    /// A memory filed under an observer lives in that witness's graph only: a
    /// recall with no observer (the commons) never shows it, unattributed or
    /// otherwise, and another witness never sees it. A memory filed with no
    /// observer is the commons', and no witness's.
    #[test]
    fn a_witnessed_memory_never_reaches_the_commons() {
        let graph = "witness-lab";
        with_lab("witnessed", graph, |app| {
            crate::app_runtime::async_runtime::block_on(
                crate::document_mutation_service::mcp_local_write_document(
                    app.clone(),
                    &serde_json::json!({"graph_id": graph, "document_id": "d1", "tiptapJson": {
                        "type": "doc", "content": (["b1", "b2"].iter().map(|id| serde_json::json!({
                            "type": "paragraph", "attrs": {"data-block-id": id},
                            "content": [{"type": "text", "text": "A witnessed source."}]
                        })).collect::<Vec<_>>())
                    }}),
                ),
            )
            .expect("write memory targets");
            let stored = remember(
                &app,
                serde_json::json!({
                    "graphId": graph,
                    "observer_agent_id": WITNESS,
                    "content": "only the witness keeps this",
                    "block_ids": ["b1"],
                    "document_id": "d1",
                }),
            );
            assert_eq!(stored["ok"], true, "{stored}");
            assert_eq!(
                recall(&app, serde_json::json!({"graphId": graph, "limit": 100})),
                Vec::<String>::new(),
                "a recall with no observer reads the commons, and a witness's memory is not in it"
            );
            assert_eq!(
                recall(
                    &app,
                    serde_json::json!({"graphId": graph, "observer_agent_id": WITNESS})
                ),
                vec!["only the witness keeps this".to_string()]
            );
            assert_eq!(
                recall(
                    &app,
                    serde_json::json!({"graphId": graph, "observerAgentId": OTHER_WITNESS})
                ),
                Vec::<String>::new()
            );
            let queue = read_memory_store(&existing_graph_dir(&app, graph).unwrap(), graph)
                .expect("read the queue");
            assert!(queue.memories.is_empty(), "{:?}", queue.memories);

            remember(
                &app,
                serde_json::json!({
                    "graphId": graph,
                    "content": "the commons keeps this",
                    "block_ids": ["b2"],
                    "document_id": "d1",
                }),
            );
            assert_eq!(
                recall(&app, serde_json::json!({"graphId": graph, "limit": 100})),
                vec!["the commons keeps this".to_string()]
            );
            assert_eq!(
                recall(
                    &app,
                    serde_json::json!({"graphId": graph, "observer_agent_id": WITNESS})
                ),
                vec!["only the witness keeps this".to_string()]
            );
        });
    }

    /// `remember_batch`'s own observer is every record's: the records land in
    /// that witness's graph, none in the commons; a record naming another
    /// witness is refused, and nothing is filed.
    #[test]
    fn a_batch_is_filed_for_its_observer() {
        let graph = "witness-batch-lab";
        with_lab("batch", graph, |app| {
            let batch = |records: serde_json::Value| {
                crate::app_runtime::async_runtime::block_on(mcp_local_remember_batch(
                    app.clone(),
                    &serde_json::json!({
                        "graphId": graph,
                        "observer_agent_id": WITNESS,
                        "records": records,
                    }),
                ))
            };
            let refused = batch(serde_json::json!([
                {"content": "mine", "block_ids": ["b1"]},
                {"content": "forged", "block_ids": ["b2"], "observer_agent_id": OTHER_WITNESS},
            ]));
            assert!(
                refused
                    .as_ref()
                    .is_err_and(|error| error.contains(OTHER_WITNESS)),
                "{refused:?}"
            );
            let filed = batch(serde_json::json!([
                {"content": "first of mine", "block_ids": ["b1"]},
                {"content": "second of mine", "block_ids": ["b2"], "observerAgentId": WITNESS},
            ]))
            .expect("a batch for its own observer");
            assert_eq!(filed["ok"], true, "{filed}");
            assert_eq!(
                recall(&app, serde_json::json!({"graphId": graph, "limit": 100})),
                Vec::<String>::new()
            );
            let mut own = recall(
                &app,
                serde_json::json!({"graphId": graph, "observer_agent_id": WITNESS}),
            );
            own.sort();
            assert_eq!(own, vec!["first of mine", "second of mine"]);
            assert_eq!(
                recall(
                    &app,
                    serde_json::json!({"graphId": graph, "observer_agent_id": OTHER_WITNESS})
                ),
                Vec::<String>::new()
            );
        });
    }

    /// `care` and `archive_memories` work on the commons queue by number. Under
    /// an observer they would edit the commons for a witness, so they refuse.
    #[test]
    fn care_and_archive_refuse_an_observer() {
        let graph = "witness-care-lab";
        with_lab("care", graph, |app| {
            remember(
                &app,
                serde_json::json!({
                    "graphId": graph,
                    "content": "a commons memory",
                    "block_ids": ["b1"],
                }),
            );
            let queue_path = existing_graph_dir(&app, graph)
                .unwrap()
                .join("memory/memory-queue.json");
            let before = std::fs::read(&queue_path).expect("the commons queue");
            let cared = mcp_local_care_memories(
                app.clone(),
                &serde_json::json!({"graphId": graph, "numbers": [1], "observer_agent_id": WITNESS}),
            );
            assert!(
                cared.as_ref().is_err_and(|error| error.contains("commons")),
                "{cared:?}"
            );
            let archived = mcp_local_archive_memories(
                app.clone(),
                &serde_json::json!({"graphId": graph, "keep": 1, "observerAgentId": WITNESS}),
            );
            assert!(
                archived
                    .as_ref()
                    .is_err_and(|error| error.contains("commons")),
                "{archived:?}"
            );
            assert_eq!(std::fs::read(&queue_path).unwrap(), before);
            let cared = mcp_local_care_memories(
                app.clone(),
                &serde_json::json!({"graphId": graph, "numbers": [1]}),
            )
            .expect("care in the commons");
            assert_eq!(cared["cared"], serde_json::json!([1]));
        });
    }

    fn run_remember_violations_trace() {
        let app = mock_app();
        let graph_id = "remember-violations-lab";
        seed_graph(&app, graph_id); // freshly-seeded graph defaults to ValidationPolicy::Halt

        // A record built through the SAME `remember`-argument parsing `mcp_local_remember`
        // uses — a genuinely well-formed, provenance-anchored request.
        let record = build_remember_record(&serde_json::json!({
            "content": "vera prefers fish CLI",
            "block_ids": ["abc"],
            "document_id": "doc-shell",
        }))
        .expect("well-formed remember record");
        let request = IngestRequest {
            vocab: "memory".to_string(),
            dry_run: false,
            replace_class: false,
            payload: IngestPayload::Memory {
                records: vec![record],
            },
        };
        request.validate().expect("well-formed request validates");

        let mut planned = gather_and_plan(&app, graph_id, &request).expect("gather_and_plan");
        assert_eq!(planned.plan.mode, "memory");

        // Inject a SHACL-VIOLATING desired-insert: a mem:SourceReference subject
        // MISSING its required mem:sourceKind (sh:minCount 1) — the ONE seam a
        // well-formed record can never reach (see module doc above).
        let mem = memory_core_vocabulary().primary_namespace();
        let rdf_type = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type".to_string();
        let bad =
            format!("urn:mnemosyne:local:graph:{graph_id}:projection:memory:src:remember-halt-bad");
        let uri = |s: &str| Term::Uri(NamedNode::new(s).expect("valid IRI"));
        planned.plan.desired_inserts.push((
            bad.clone(),
            rdf_type.clone(),
            uri(&format!("{mem}SourceReference")),
        ));
        planned
            .plan
            .desired_inserts
            .push((bad, rdf_type, uri("http://www.w3.org/ns/prov#Entity")));
        // deliberately NO mem:sourceKind → sh:minCount 1 violation (severity Violation).

        let report = crate::app_runtime::async_runtime::block_on(apply_and_assert(
            &app,
            graph_id,
            &planned.plan,
            planned.contract,
            &request,
        ));
        assert!(!report.ok, "the SHACL Halt rejects the write");
        assert!(
            report.steps.iter().any(|s| s.op == "memory_validate"),
            "the report carries the validation halt: {report:#?}"
        );

        // Exactly what `ingest_memory_batch`'s halt branch does: extract the
        // structured violations, build the RememberOutcome, and serialize it —
        // the "failing remember" survives to the tool result.
        let violations = violations_from_report(&report);
        assert!(
            violations.as_ref().is_some_and(|v| !v.is_empty()),
            "structured violations present: {report:#?}"
        );
        let outcome = RememberOutcome {
            ok: false,
            subjects: vec![],
            superseded: vec![],
            halted_at: report.halted_at,
            error: Some("memory apply halted".to_string()),
            violations: violations.clone(),
        };
        let json = outcome.into_json();
        assert_eq!(json["ok"], serde_json::json!(false));
        assert_eq!(
            json["violations"].as_array().map(Vec::len),
            violations.as_ref().map(Vec::len),
            "the tool result's violations array matches the gate's structured report: {json}"
        );
        assert!(
            json["violations"][0]["focus_node"]
                .as_str()
                .is_some_and(|s| s.ends_with("remember-halt-bad")),
            "{json}"
        );
    }
}
