mod graph_set;
mod load_options;
pub use load_options::{RdfLoadOptions, RdfLoadReceipt};

use crate::app_runtime::AppHandle;
#[cfg(any(test, feature = "test-support"))]
use crate::document_service::{
    DocumentRecord, DocumentTreeSnapshot, TreeNodeAttributes, TreeNodeSnapshot,
};
#[cfg(any(test, feature = "test-support"))]
use crate::rdf::{document_subject, format_rdf_triple};
use crate::{
    app_error::{AppError, AppResult},
    graph_service::touch_graph_updated_at,
    paths::existing_graph_dir,
    rdf_authority::{user_rdf_graph_iri, user_rdf_target_graph_iri},
    rdf_mcp_inputs::{
        external_sparql_options_from_mcp_args, rdf_dump_input_from_mcp_args,
        rdf_load_input_from_mcp_args, sparql_input_from_mcp_args,
    },
    rdf_query_service::{
        classify_rdf_dataset_graph_targets, dump_rdf_from_store, execute_prepared_update,
        execute_sparql_query_capped, execute_sparql_query_capped_with_control,
        load_rdf_dataset_into_store, load_rdf_into_store, RdfDatasetTargetRefusal,
    },
    sparql_admission::run_external_sparql_query,
};
use oxigraph::{sparql::CancellationToken, store::Store};
use serde::Deserialize;

pub use crate::rdf_document_tree::document_tree_triples;
pub use crate::rdf_query_service::{MutationResult, RdfDumpResult, SparqlQueryResult};
pub use crate::rdf_record_materializer::{
    materialize_document_record, materialize_document_record_with_triples,
    materialize_graph_record, reconcile_graph_record,
};
pub use crate::rdf_seed_service::{
    ensure_graph_store_seeded, ensure_graph_store_seeded_with_cancellation,
    ensure_graph_store_seeded_without_walk,
};
pub use crate::rdf_store_service::open_graph_store;
pub use crate::rdf_workspace_store_materializer::{
    reconcile_workspace_snapshot, reconcile_workspace_snapshot_remembering,
};
pub use crate::rdf_workspace_terms::{snapshot_array, wire_predicate_uri};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SparqlInput {
    pub graph_id: String,
    pub query: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SparqlUpdateInput {
    pub graph_id: String,
    pub update: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdfLoadInput {
    pub graph_id: String,
    pub data: String,
    pub format: String,
    pub base_iri: Option<String>,
    pub target_graph_iri: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdfDumpInput {
    pub graph_id: String,
    pub format: String,
    pub source_graph_iri: Option<String>,
}

pub async fn mcp_local_sparql_query(
    app: AppHandle,
    arguments: &serde_json::Value,
) -> AppResult<serde_json::Value> {
    let result = run_external_sparql_query(
        app,
        sparql_input_from_mcp_args(arguments),
        external_sparql_options_from_mcp_args(arguments),
    )
    .await?;
    serde_json::to_value(result)
        .map_err(|error| AppError::serialization(format!("serialize sparql result: {error}")))
}

/// The `rdf_load` tool: the load, under the graph lifecycle lease
/// (`sparql_admission::run_external_rdf_load`).
pub async fn mcp_local_rdf_load_leased(
    app: AppHandle,
    arguments: &serde_json::Value,
) -> AppResult<serde_json::Value> {
    let options = RdfLoadOptions::deserialize(arguments)
        .map_err(|e| AppError::validation(format!("invalid RDF load options: {e}")))?;
    let result = crate::sparql_admission::run_external_rdf_load(
        app,
        options,
        rdf_load_input_from_mcp_args(arguments),
    )
    .await?;
    serde_json::to_value(result)
        .map_err(|error| AppError::serialization(format!("serialize rdf load result: {error}")))
}

/// The load itself, taking no lease: for a caller that already holds the
/// graph's lease. The `rdf_load` tool goes through
/// [`mcp_local_rdf_load_leased`].
pub fn mcp_local_rdf_load(
    app: AppHandle,
    arguments: &serde_json::Value,
) -> AppResult<serde_json::Value> {
    let options = RdfLoadOptions::deserialize(arguments)
        .map_err(|e| AppError::validation(format!("invalid RDF load options: {e}")))?;
    let result = options.load(app, rdf_load_input_from_mcp_args(arguments))?;
    serde_json::to_value(result)
        .map_err(|error| AppError::serialization(format!("serialize rdf load result: {error}")))
}

pub fn mcp_local_rdf_dump(
    app: AppHandle,
    arguments: &serde_json::Value,
) -> AppResult<serde_json::Value> {
    let input = rdf_dump_input_from_mcp_args(arguments);
    if arguments.get("alsoGraphIris").is_some() || arguments.get("ifGraphSetTag").is_some() {
        return graph_set::dump(app, &input, arguments);
    }
    let result = dump_rdf_service(app, input)?;
    serde_json::to_value(result)
        .map_err(|error| AppError::serialization(format!("serialize rdf dump result: {error}")))
}

#[cfg_attr(feature = "desktop", tauri::command)]
pub fn run_sparql_query(app: AppHandle, input: SparqlInput) -> Result<SparqlQueryResult, String> {
    run_sparql_query_service(app, input).map_err(AppError::message)
}

pub fn run_sparql_query_service(
    app: AppHandle,
    input: SparqlInput,
) -> AppResult<SparqlQueryResult> {
    let graph_dir = existing_graph_dir(&app, &input.graph_id).map_err(AppError::storage)?;
    ensure_graph_store_seeded(&graph_dir).map_err(AppError::rdf)?;
    let store = open_graph_store(&graph_dir).map_err(AppError::rdf)?;
    // EXTERNAL boundary: this is the user/agent-submitted `sparql_query`
    // (Tauri IPC, MCP tool, loopback route). Apply the row/triple ceiling here
    // — internal consumers call the uncapped `execute_sparql_query` directly.
    execute_sparql_query_capped(&store, &input.query).map_err(AppError::rdf)
}

/// The hot-write path can walk the seed. The caller owns admission, the
/// deadline, the blocking worker and the graph lifecycle lease.
pub(super) fn run_sparql_query_service_controlled<T>(
    app: AppHandle,
    graph_id: &str,
    cancellation: CancellationToken,
    read: impl FnOnce(&Store, CancellationToken) -> AppResult<T>,
) -> AppResult<T> {
    let graph_dir = existing_graph_dir(&app, graph_id).map_err(AppError::storage)?;
    ensure_graph_store_seeded_with_cancellation(&graph_dir, &cancellation)
        .map_err(AppError::rdf)?;
    let store = open_graph_store(&graph_dir).map_err(AppError::rdf)?;
    read(&store, cancellation)
}

/// A shared lease never walks the seed. Return None before calling the
/// reader if the caller must retry with the hot-write lease.
pub(super) fn run_sparql_query_service_shared<T>(
    app: AppHandle,
    graph_id: &str,
    cancellation: CancellationToken,
    read: impl FnOnce(&Store, CancellationToken) -> AppResult<T>,
) -> AppResult<Option<T>> {
    let graph_dir = existing_graph_dir(&app, graph_id).map_err(AppError::storage)?;
    if !ensure_graph_store_seeded_without_walk(&graph_dir, &cancellation).map_err(AppError::rdf)? {
        return Ok(None);
    }
    let store = open_graph_store(&graph_dir).map_err(AppError::rdf)?;
    read(&store, cancellation).map(Some)
}

/// The native API uses a stable page order, a visibility-specific revision
/// and signed cursors. Its worker checks the revision again on continuation.
pub(super) fn evaluate_seeded_query(
    store: &Store,
    input: &SparqlInput,
    max_rows: usize,
    page: Option<&crate::sparql_cursor::PageStart>,
    cancellation: CancellationToken,
    visitor_mask: Option<&[String]>,
) -> AppResult<(SparqlQueryResult, Option<String>)> {
    // The fingerprint binds the exact hidden list. Equal visibility
    // uses the same continuation order and revision under either role.
    let masked = visitor_mask.is_some_and(|names| !names.is_empty());
    let revision = crate::rdf_pages::revision(store, masked);
    if let Some(page) = page {
        crate::sparql_cursor::require_revision(page, revision.as_deref())?;
    }
    let offset = page.map_or(0, |page| page.offset);
    let fallback = || {
        execute_sparql_query_capped_with_control(
            store,
            &input.query,
            max_rows,
            offset,
            cancellation.clone(),
            visitor_mask.unwrap_or_default(),
        )
    };
    let result = match &revision {
        Some(revision) => crate::rdf_pages::Request {
            store,
            revision,
            graph_id: &input.graph_id,
            query: &input.query,
            offset,
            limit: max_rows.max(1),
            cancel: &cancellation,
        }
        .run(visitor_mask, fallback),
        None => fallback(),
    }
    .map_err(AppError::rdf)?;
    // The shared lease permits unrelated writes. If a commit raced the
    // second snapshot, a cursor cannot safely use that page.
    if let Some(page) = page {
        let current = crate::rdf_pages::revision(store, masked);
        crate::sparql_cursor::require_revision(page, current.as_deref())?;
    }
    Ok((result, revision))
}

#[cfg_attr(feature = "desktop", tauri::command)]
pub fn run_sparql_update(
    app: AppHandle,
    input: SparqlUpdateInput,
) -> Result<MutationResult, String> {
    run_sparql_update_service(app, input).map_err(AppError::message)
}

pub fn run_sparql_update_service(
    app: AppHandle,
    input: SparqlUpdateInput,
) -> AppResult<MutationResult> {
    let graph_dir = existing_graph_dir(&app, &input.graph_id).map_err(AppError::storage)?;
    let update = crate::rdf_update_targets::prepare(&input.graph_id, &input.update)?;
    ensure_graph_store_seeded(&graph_dir).map_err(AppError::rdf)?;
    let store = open_graph_store(&graph_dir).map_err(AppError::rdf)?;
    let result = execute_prepared_update(&store, update).map_err(AppError::rdf)?;
    touch_graph_updated_at(&graph_dir).map_err(AppError::storage)?;
    Ok(result)
}

pub use crate::rdf_update_targets::default_data_into_user_rdf_graph;

#[cfg_attr(feature = "desktop", tauri::command)]
pub fn load_rdf(app: AppHandle, input: RdfLoadInput) -> Result<MutationResult, String> {
    load_rdf_service(app, input).map_err(AppError::message)
}

pub fn load_rdf_service(app: AppHandle, input: RdfLoadInput) -> AppResult<MutationResult> {
    let graph_dir = existing_graph_dir(&app, &input.graph_id).map_err(AppError::storage)?;
    ensure_graph_store_seeded(&graph_dir).map_err(AppError::rdf)?;
    let store = open_graph_store(&graph_dir).map_err(AppError::rdf)?;
    let target_graph_iri =
        user_rdf_target_graph_iri(&input.graph_id, input.target_graph_iri.as_deref())
            .map_err(AppError::validation)?;
    let result = load_rdf_into_store(
        &store,
        &input.data,
        &input.format,
        input.base_iri.as_deref(),
        Some(target_graph_iri.as_str()),
    )
    .map_err(AppError::rdf)?;
    touch_graph_updated_at(&graph_dir).map_err(AppError::storage)?;
    Ok(result)
}

#[cfg_attr(feature = "desktop", tauri::command)]
pub fn load_rdf_dataset(app: AppHandle, input: RdfLoadInput) -> Result<MutationResult, String> {
    load_rdf_dataset_service(app, input).map_err(AppError::message)
}

pub(super) fn load_rdf_dataset_service(
    app: AppHandle,
    input: RdfLoadInput,
) -> AppResult<MutationResult> {
    let graph_dir = existing_graph_dir(&app, &input.graph_id).map_err(AppError::storage)?;
    // A9 (§A.6/A.9): dataset formats (TriG/N-Quads/JSON-LD) carry their OWN
    // named-graph IRIs INLINE in `input.data`, unlike `load_rdf` whose single
    // target is an explicit argument — so, unlike `load_rdf_service`, there is
    // nothing to check until the payload is parsed. Pre-check EVERY named
    // graph the payload carries BEFORE `ensure_graph_store_seeded` — not just
    // before `open_graph_store`/`load_rdf_dataset_into_store` — so a request
    // that is ultimately refused never triggers `ensure_graph_store_seeded`'s
    // own store-materialization writes (graph record / workspace / document
    // re-seeding) as an unrelated side effect (review r1 finding). A
    // `Reserved` refusal maps to `AppError::validation` (HTTP 400) — the SAME
    // kind the SPARQL-update gate and `load_rdf`'s `user_rdf_target_graph_iri`
    // refusal already use; a `ParseFailure` (bad format/base IRI/syntax) maps
    // to `AppError::rdf` (HTTP 500), consistent with `load_rdf_into_store`'s
    // own parse-failure mapping.
    classify_rdf_dataset_graph_targets(
        &input.graph_id,
        &input.data,
        &input.format,
        input.base_iri.as_deref(),
    )
    .map_err(|refusal| match refusal {
        RdfDatasetTargetRefusal::Reserved(message) => AppError::validation(message),
        RdfDatasetTargetRefusal::ParseFailure(message) => AppError::rdf(message),
    })?;
    ensure_graph_store_seeded(&graph_dir).map_err(AppError::rdf)?;
    let store = open_graph_store(&graph_dir).map_err(AppError::rdf)?;
    let result = load_rdf_dataset_into_store(
        &store,
        &input.graph_id,
        &input.data,
        &input.format,
        input.base_iri.as_deref(),
    )
    .map_err(AppError::rdf)?;
    touch_graph_updated_at(&graph_dir).map_err(AppError::storage)?;
    Ok(result)
}

#[cfg_attr(feature = "desktop", tauri::command)]
pub fn dump_rdf(app: AppHandle, input: RdfDumpInput) -> Result<RdfDumpResult, String> {
    dump_rdf_service(app, input).map_err(AppError::message)
}

pub fn dump_rdf_service(app: AppHandle, input: RdfDumpInput) -> AppResult<RdfDumpResult> {
    let graph_dir = existing_graph_dir(&app, &input.graph_id).map_err(AppError::storage)?;
    ensure_graph_store_seeded(&graph_dir).map_err(AppError::rdf)?;
    let store = open_graph_store(&graph_dir).map_err(AppError::rdf)?;
    let default_graph_iri = user_rdf_graph_iri(&input.graph_id);
    dump_rdf_from_store(
        &store,
        &input.format,
        input.source_graph_iri.as_deref(),
        Some(default_graph_iri.as_str()),
    )
    .map_err(AppError::rdf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rdf_authority::validate_sparql_update_authority;
    use crate::runtime_config::{DOCUMENT_SCHEMA_VERSION, LOCAL_GRAPH_ORIGIN, LOCAL_PROVIDER_ID};

    #[test]
    fn document_tree_triples_capture_block_text_and_atom_content() {
        let document = DocumentRecord {
            document_id: "doc-a".to_string(),
            graph_id: "graph-a".to_string(),
            title: "Document A".to_string(),
            revision: 1,
            body: String::new(),
            origin: LOCAL_GRAPH_ORIGIN.to_string(),
            provider_id: LOCAL_PROVIDER_ID.to_string(),
            local_path: "/tmp/doc-a".to_string(),
            rdf_subject: document_subject("doc-a"),
            created_at: "1".to_string(),
            updated_at: "2".to_string(),
            capabilities: Vec::new(),
            schema_version: DOCUMENT_SCHEMA_VERSION,
            tiptap_xml: String::new(),
            tiptap_json: None,
            ydoc_update_base64: String::new(),
            ydoc_state_path: String::new(),
            tree: Some(DocumentTreeSnapshot {
                doc_id: "doc-a".to_string(),
                root: TreeNodeSnapshot {
                    kind: "element".to_string(),
                    tag_name: Some("doc".to_string()),
                    text_content: None,
                    attributes: TreeNodeAttributes::default(),
                    children: vec![
                        TreeNodeSnapshot {
                            kind: "element".to_string(),
                            tag_name: Some("paragraph".to_string()),
                            text_content: None,
                            attributes: TreeNodeAttributes {
                                block_id: Some("block-a".to_string()),
                                ..TreeNodeAttributes::default()
                            },
                            children: vec![TreeNodeSnapshot {
                                kind: "text".to_string(),
                                tag_name: None,
                                text_content: Some("Hello RDF".to_string()),
                                attributes: TreeNodeAttributes::default(),
                                children: Vec::new(),
                            }],
                        },
                        TreeNodeSnapshot {
                            kind: "element".to_string(),
                            tag_name: Some("image".to_string()),
                            text_content: None,
                            attributes: TreeNodeAttributes {
                                block_id: Some("image-a".to_string()),
                                src: Some("/image.png".to_string()),
                                alt: Some("An image".to_string()),
                                ..TreeNodeAttributes::default()
                            },
                            children: Vec::new(),
                        },
                    ],
                },
            }),
            blocks: Vec::new(),
            rdf_triple_count: 0,
            document_kind: None,
        };

        let rendered = document_tree_triples(&document)
            .iter()
            .map(format_rdf_triple)
            .collect::<Vec<_>>()
            .join("\n");

        assert!(rendered.contains("<urn:mnemosyne:local:document:doc-a#block-block-a>"));
        assert!(rendered.contains("<http://mnemosyne.dev/doc#textContent> \"Hello RDF\""));
        assert!(rendered.contains("<http://mnemosyne.dev/doc#imageSrc> \"/image.png\""));
        assert!(rendered.contains("<http://mnemosyne.dev/doc#altText> \"An image\""));
    }

    /// SERVICE-level (not primitive-level) proof: drives the real
    /// `#[cfg_attr(feature = "desktop", tauri::command)]`-backing `load_rdf_dataset_service` — the exact
    /// function the `load_rdf_dataset` command invokes — against a REAL
    /// on-disk graph (created via `create_graph_service`, opened via the
    /// real `existing_graph_dir`), with a REAL `RdfLoadInput`. Review r1
    /// findings this pins:
    ///   - a reserved-target `load_rdf_dataset` call is refused as
    ///     `AppError::validation` (HTTP 400), matching the SPARQL-update and
    ///     `load_rdf` refusal kind;
    ///   - the pre-check runs BEFORE `ensure_graph_store_seeded` — observed
    ///     directly via `rdf_seed_service`'s own reseed-storm test counter,
    ///     not inferred from source order: a refused request must leave the
    ///     seed's reseed count at 0, while an accepted request bumps it to 1;
    ///   - a non-reserved import is still accepted end-to-end and the quad
    ///     is genuinely queryable back out of the real store afterward.
    #[test]
    fn load_rdf_dataset_service_precheck_runs_before_seeding_and_refuses_reserved_targets() {
        let _serial = crate::test_support::profile_env_serial()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let profile = std::env::temp_dir().join(format!(
            "garden-load-rdf-dataset-service-{}",
            uuid::Uuid::new_v4()
        ));
        std::env::set_var("GARDEN_PROFILE_DIR", &profile);

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let app = crate::test_support::build_mock_app_for_tests(true);
            let graph_id = "load-rdf-dataset-service-graph";
            crate::graph_service::create_graph_service(
                &app,
                crate::graph_service::CreateGraphInput {
                    title: "Load RDF Dataset Service Test".to_string(),
                    graph_id: Some(graph_id.to_string()),
                    description: None,
                    operation_id: None,
                },
            )
            .expect("create graph");

            let graph_dir = existing_graph_dir(&app, graph_id).expect("graph dir");
            let store_path = graph_dir.join("store.oxigraph");

            assert_eq!(
                crate::rdf_seed_service::reseed_count(&store_path),
                0,
                "no RDF request has run against this store yet"
            );

            for (field, target) in [
                ("rejectNormalizedLiterals", serde_json::Value::Null),
                ("preserveGraphs", serde_json::json!("urn:other")),
            ] {
                let result = mcp_local_rdf_load(
                    app.clone(),
                    &serde_json::json!({
                        "graphId": graph_id, "format": "nq",
                        "preserveGraphs": true, "rejectNormalizedLiterals": true,
                        "targetGraphIri": target,
                        "data": r#"<urn:a> <urn:p> "001"^^<http://www.w3.org/2001/XMLSchema#integer> <urn:g> ."#,
                    }),
                );
                let error = result.unwrap_err();
                assert_eq!(error.kind(), crate::app_error::AppErrorKind::Validation);
                assert!(error.message_ref().contains(field));
                assert_eq!(crate::rdf_seed_service::reseed_count(&store_path), 0);
            }

            let reserved_input = RdfLoadInput {
                graph_id: graph_id.to_string(),
                data: format!(
                    r#"<urn:s> <urn:p> "value" <urn:mnemosyne:local:graph:{graph_id}:projection:obs:raw> ."#
                ),
                format: "application/n-quads".to_string(),
                base_iri: None,
                target_graph_iri: None,
            };
            let error = load_rdf_dataset_service(app.clone(), reserved_input)
                .expect_err("reserved-target dataset import must be refused");
            assert_eq!(
                error.kind(),
                crate::app_error::AppErrorKind::Validation,
                "a reserved-target refusal must be AppError::validation (HTTP 400): {error}"
            );
            assert_eq!(
                crate::rdf_seed_service::reseed_count(&store_path),
                0,
                "a refused request must NEVER trigger ensure_graph_store_seeded's own writes"
            );

            // Positive control: the identical shape, retargeted at the
            // non-reserved :user:rdf graph, is accepted end-to-end — proving
            // the refusal above is reserved-ness-specific, AND that seeding
            // DOES run (exactly once) for a request that is actually let
            // through.
            let accepted_input = RdfLoadInput {
                graph_id: graph_id.to_string(),
                data: format!(
                    r#"<urn:s> <urn:p> "value" <urn:mnemosyne:local:graph:{graph_id}:user:rdf> ."#
                ),
                format: "application/n-quads".to_string(),
                base_iri: None,
                target_graph_iri: None,
            };
            let mutation = load_rdf_dataset_service(app.clone(), accepted_input)
                .expect("non-reserved dataset import must succeed");
            assert!(mutation.ok);
            // `quad_count` is the STORE TOTAL (`mutation_result`), not just
            // this call's delta — `ensure_graph_store_seeded` materializes
            // the graph record itself as RDF before our one quad lands, so
            // assert ">= 1" here and confirm the SPECIFIC quad landed via
            // the ASK read-back below, rather than an exact count that would
            // be coupled to how many triples graph-record materialization
            // happens to emit.
            assert!(mutation.quad_count >= 1);
            assert_eq!(
                crate::rdf_seed_service::reseed_count(&store_path),
                1,
                "an accepted request DOES run ensure_graph_store_seeded exactly once"
            );

            let query_result = run_sparql_query_service(
                app.clone(),
                SparqlInput {
                    graph_id: graph_id.to_string(),
                    query: format!(
                        "ASK {{ GRAPH <urn:mnemosyne:local:graph:{graph_id}:user:rdf> {{ <urn:s> <urn:p> ?o }} }}"
                    ),
                },
            )
            .expect("query the real store");
            assert_eq!(
                query_result.boolean,
                Some(true),
                "the accepted quad must genuinely be queryable back out of the real store"
            );
        }));

        std::env::remove_var("GARDEN_PROFILE_DIR");
        let _ = std::fs::remove_dir_all(&profile);
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
    }

    #[test]
    fn graph_less_data_updates_default_into_user_rdf_graph() {
        // Bare INSERT/DELETE DATA → wrapped into the graph's user:rdf graph.
        let inserted =
            default_data_into_user_rdf_graph("graph-a", "INSERT DATA { <urn:s> <urn:p> <urn:o> }");
        assert!(inserted.contains("GRAPH <urn:mnemosyne:local:graph:graph-a:user:rdf>"));
        assert!(inserted.trim_start().starts_with("INSERT DATA"));
        assert!(inserted.contains("<urn:s> <urn:p> <urn:o>"));

        let deleted =
            default_data_into_user_rdf_graph("graph-a", "DELETE DATA { <urn:s> <urn:p> <urn:o> }");
        assert!(deleted.trim_start().starts_with("DELETE DATA"));
        assert!(deleted.contains("GRAPH <urn:mnemosyne:local:graph:graph-a:user:rdf>"));

        // The wrapped form still passes the authority gate (user:rdf is not reserved).
        assert!(validate_sparql_update_authority("graph-a", &inserted).is_ok());
    }

    #[test]
    fn updates_with_explicit_graph_or_where_pass_through_verbatim() {
        // Already names a GRAPH → untouched (no double wrap).
        let explicit = "INSERT DATA { GRAPH <urn:custom:g> { <urn:s> <urn:p> <urn:o> } }";
        assert_eq!(
            default_data_into_user_rdf_graph("graph-a", explicit),
            explicit
        );

        // DELETE/INSERT … WHERE is not a DATA block → untouched.
        let where_form = "DELETE { ?s ?p ?o } WHERE { ?s ?p ?o }";
        assert_eq!(
            default_data_into_user_rdf_graph("graph-a", where_form),
            where_form
        );

        // WITH-targeted update → untouched.
        let with_form = "WITH <urn:custom:g> DELETE { ?s ?p ?o } WHERE { ?s ?p ?o }";
        assert_eq!(
            default_data_into_user_rdf_graph("graph-a", with_form),
            with_form
        );
    }

    #[test]
    fn prefix_led_insert_data_is_wrapped_into_user_rdf() {
        // Workflow provenance emits `PREFIX … INSERT DATA { … }`. The prelude must
        // be preserved and the body wrapped into user:rdf — the earlier
        // `^INSERT DATA` anchor missed this and orphaned provenance in the DEFAULT
        // graph (verified live on the canary cell).
        let prov = "PREFIX wf: <http://mnemosyne.dev/workflow#>\nPREFIX prov: <http://www.w3.org/ns/prov#>\nINSERT DATA {\n<urn:run:1> a wf:Run ; wf:status \"completed\" .\n}";
        let wrapped = default_data_into_user_rdf_graph("graph-a", prov);
        assert!(
            wrapped.contains("PREFIX wf: <http://mnemosyne.dev/workflow#>"),
            "prelude preserved: {wrapped}"
        );
        assert!(
            wrapped.contains("GRAPH <urn:mnemosyne:local:graph:graph-a:user:rdf>"),
            "body wrapped into user:rdf: {wrapped}"
        );
        assert!(
            wrapped.contains("<urn:run:1> a wf:Run"),
            "triples preserved: {wrapped}"
        );
        assert!(validate_sparql_update_authority("graph-a", &wrapped).is_ok());

        // A literal containing the substring "graph" must NOT suppress the wrap.
        let literal = "INSERT DATA { <urn:s> <urn:p> \"a graph database\" }";
        let w2 = default_data_into_user_rdf_graph("graph-a", literal);
        assert!(
            w2.contains("GRAPH <urn:mnemosyne:local:graph:graph-a:user:rdf>"),
            "literal 'graph' must not block the wrap: {w2}"
        );
    }
}
