//! Graph archive export (2026-12-24), against the real engine: a throwaway
//! profile, the real router, the real MCP handlers, the real import job.
//!
//! Settings had Export graph (TriG, "for other tools") beside Import graph (a
//! graph archive), and the page said the one could not read the other. The
//! export route now also writes the archive. What must hold, and where it is
//! checked:
//!
//! 1. Round trip: `an_exported_graph_imports_as_the_same_graph_under_a_new_id`.
//! 2. The importer judges the format: every archive here goes through
//!    `POST /graphs/import` unchanged; nothing in the importer was changed.
//! 3. Attached files: the same test, and `includes_artifacts` is `false`.
//! 4. Bounds: `an_export_past_the_importers_bounds_is_refused_and_says_so`.
//! 5. Consistency: `an_edit_during_an_export_waits_and_is_not_in_the_archive`.
//! 6. Who may: `archive_export_asks_the_rights_of_the_trig_export`.
//! 7. Existing behaviour: `the_trig_export_is_what_it_was`.
use crate::cell_graph_boundary::CellGraphBoundary;
use crate::graph_archive_export::{test_hooks, ArchiveLimits};
use crate::local_jobs::LocalJobStatus;
use crate::loopback_client_token_service::create_client_token;
use crate::loopback_client_token_types::CreateLoopbackClientTokenInput;
use crate::loopback_state::{LoopbackManifest, LoopbackState};
use axum::{
    body::Body,
    http::{HeaderMap, StatusCode},
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;
use yrs::types::ToJson;
use yrs::updates::decoder::Decode;
use yrs::{ReadTxn, Transact, Update};

const MASTER: &str = "archive-export-test-master-key";
const SOURCE: &str = "orchard-1224";
const COPY: &str = "grove-1224";
const ARTIFACTS_REFUSED: &str =
    "Graph export with artifacts is not yet supported. Retry with include_artifacts=false.";

fn state(app: crate::app_runtime::AppHandle, dir: &Path) -> Arc<LoopbackState> {
    let grant = crate::loopback_token_grants::session_all_token_grant();
    Arc::new(LoopbackState {
        app,
        token: MASTER.into(),
        manifest: LoopbackManifest {
            runtime_profile: "test",
            bind_host: "127.0.0.1",
            port: 0,
            api_url: "http://127.0.0.1:0".into(),
            mcp_url: "http://127.0.0.1:0/mcp".into(),
            openapi_url: "http://127.0.0.1:0/openapi.json".into(),
            token: MASTER.into(),
            pid: 0,
            started_at: String::new(),
            manifest_path: String::new(),
            auth_header: "Authorization: Bearer <token>",
            token_audience: "test",
            token_storage: "memory",
            security_warning: "synthetic test manifest",
            cell_graph_id: None,
            cell_owner: None,
            cell_generation: None,
            cell_registry_revision: None,
            capabilities: grant.scopes.clone(),
            token_scope_mode: grant.scope_mode,
            token_scopes: grant.scopes,
            scope_details: grant.scope_details,
            grant_profiles: grant.grant_profiles,
        },
        jobs: Arc::new(crate::local_jobs::LocalJobRegistry::new(dir.join("jobs")).unwrap()),
        services: Arc::new(crate::local_service_host::LocalServiceHost::default()),
        lifecycle: Arc::new(crate::cell_lifecycle::CellLifecycle::new()),
        cell_graph: Arc::new(CellGraphBoundary::for_test(None)),
        self_host: Arc::new(Default::default()),
    })
}

/// A throwaway profile with the source graph, served by the real router. The
/// second argument is the profile's own scratch directory.
fn with_gardend(name: &str, test: impl FnOnce(Arc<LoopbackState>, PathBuf)) {
    let _serial = crate::test_support::profile_env_serial()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let root = std::env::temp_dir().join(format!(
        "garden-archive-export-{name}-{}",
        uuid::Uuid::new_v4()
    ));
    let profile = root.join("profile");
    std::fs::create_dir_all(&profile).unwrap();
    let previous = std::env::var_os("GARDEN_PROFILE_DIR");
    std::env::set_var("GARDEN_PROFILE_DIR", &profile);
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let app = crate::test_support::build_mock_app_for_tests(true);
        crate::graph_service::create_graph_service(
            &app,
            crate::graph_service::CreateGraphInput {
                graph_id: Some(SOURCE.into()),
                title: "The Orchard".into(),
                description: Some("Trees, and what is said about them".into()),
                operation_id: None,
            },
        )
        .unwrap();
        test(state(app, &root), root.clone());
    }));
    test_hooks::limit_exports_of(SOURCE, None);
    match previous {
        Some(previous) => std::env::set_var("GARDEN_PROFILE_DIR", previous),
        None => std::env::remove_var("GARDEN_PROFILE_DIR"),
    }
    let _ = std::fs::remove_dir_all(&root);
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body[..self.body.len().min(600)]).into_owned()
    }
}

async fn request(
    state: &Arc<LoopbackState>,
    method: &str,
    path: &str,
    token: Option<&str>,
    content_type: &str,
    body: Vec<u8>,
) -> Reply {
    let mut builder = axum::http::Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", content_type);
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    let response = crate::loopback_router::loopback_router(state.clone())
        .oneshot(builder.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), 256 * 1024 * 1024)
        .await
        .unwrap()
        .to_vec();
    Reply {
        status,
        headers,
        body,
    }
}

async fn post(state: &Arc<LoopbackState>, path: &str, token: Option<&str>, body: Value) -> Reply {
    request(
        state,
        "POST",
        path,
        token,
        "application/json",
        serde_json::to_vec(&body).unwrap(),
    )
    .await
}

/// One MCP `tools/call` as the owner; a tool error fails the test.
async fn tool(state: &Arc<LoopbackState>, name: &str, arguments: Value) -> Value {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": name, "arguments": arguments } });
    let reply = post(state, "/mcp", Some(MASTER), body).await;
    assert_eq!(reply.status, StatusCode::OK, "{name}: {}", reply.text());
    let reply = reply.json();
    if let Some(message) = reply["error"]["message"].as_str() {
        panic!("{name}: {message}");
    }
    reply["result"]["structuredContent"].clone()
}

/// `POST /graphs/{graph}/export` with `format: "archive"`, as the owner.
async fn export_archive(state: &Arc<LoopbackState>, graph: &str) -> Reply {
    post(
        state,
        &format!("/graphs/{graph}/export"),
        Some(MASTER),
        json!({ "format": "archive" }),
    )
    .await
}

/// The members of a `.tar.gz`, in archive order, read with the `tar` crate
/// (not the importer's reader and not the exporter's writer).
fn members(archive: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(archive));
    tar.entries()
        .unwrap()
        .map(|entry| {
            let mut entry = entry.unwrap();
            let path = entry.path().unwrap().to_string_lossy().into_owned();
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).unwrap();
            (path, bytes)
        })
        .collect()
}

fn member<'a>(members: &'a [(String, Vec<u8>)], name: &str) -> Option<&'a [u8]> {
    members
        .iter()
        .find(|(path, _)| path == name)
        .map(|(_, bytes)| bytes.as_slice())
}

fn member_names(members: &[(String, Vec<u8>)]) -> Vec<&str> {
    members.iter().map(|(path, _)| path.as_str()).collect()
}

/// Upload `archive` to `POST /graphs/import` as Settings does, and wait for
/// the import job. Answers the job's status and its result (or its error).
async fn import_archive(
    state: &Arc<LoopbackState>,
    archive: &[u8],
    new_graph_id: &str,
    new_title: Option<&str>,
) -> (LocalJobStatus, Value) {
    const BOUNDARY: &str = "archive-export-test-boundary";
    let mut body = Vec::new();
    let mut field = |name: &str, value: &str| {
        body.extend_from_slice(
            format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    };
    field("new_graph_id", new_graph_id);
    if let Some(title) = new_title {
        field("new_title", title);
    }
    body.extend_from_slice(
        format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; \
             filename=\"export.tar.gz\"\r\nContent-Type: application/gzip\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(archive);
    body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    let accepted = request(
        state,
        "POST",
        "/graphs/import",
        Some(MASTER),
        &format!("multipart/form-data; boundary={BOUNDARY}"),
        body,
    )
    .await;
    assert_eq!(
        accepted.status,
        StatusCode::ACCEPTED,
        "import: {}",
        accepted.text()
    );
    let job_id = accepted.json()["job_id"].as_str().unwrap().to_string();
    let job = tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            let job = state.jobs.get(&job_id).unwrap().unwrap();
            if matches!(
                job.status,
                LocalJobStatus::Succeeded | LocalJobStatus::Failed | LocalJobStatus::Cancelled
            ) {
                return job;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the import job ends");
    let result = request(
        state,
        "GET",
        &format!("/graphs/jobs/{job_id}/result"),
        Some(MASTER),
        "application/json",
        Vec::new(),
    )
    .await
    .json();
    let result = if matches!(job.status, LocalJobStatus::Succeeded) {
        result
    } else {
        json!({ "error": job.error, "detail": job.detail, "result": result })
    };
    (job.status, result)
}

fn graph_dir(state: &Arc<LoopbackState>, graph: &str) -> PathBuf {
    crate::graph_paths::existing_graph_dir(&state.app, graph).unwrap()
}

fn loaded_ydoc(bytes: &[u8]) -> yrs::Doc {
    let doc = yrs::Doc::new();
    doc.transact_mut()
        .apply_update(Update::decode_v1(bytes).expect("a v1 update"))
        .expect("the update applies");
    doc
}

/// What Y.Doc `a` holds that Y.Doc `b` lacks, readable; empty when nothing.
fn ydoc_has_beyond(a: &yrs::Doc, b: &yrs::Doc) -> String {
    let known = b.transact().state_vector();
    let beyond = a.transact().encode_state_as_update_v1(&known);
    let update = Update::decode_v1(&beyond).unwrap();
    if update.is_empty() {
        return String::new();
    }
    let mut text = format!("{update:?}");
    text.truncate(1500);
    text
}

/// What a document's Y.Doc says: its content as TipTap XML (text, structure,
/// marks, block ids) and its maps (comments, metadata, the operation log).
fn ydoc_reading(doc: &yrs::Doc) -> Value {
    let content = crate::crdt_engine::projection::ydoc_to_tiptap_xml(doc);
    let txn = doc.transact();
    let map = |name: &str| {
        txn.get_map(name)
            .map(|map| serde_json::to_value(map.to_json(&txn)).unwrap())
            .unwrap_or(Value::Null)
    };
    json!({ "content": content, "comments": map("comments"), "metadata": map("metadata"),
        "operationLog": map("_operationLog") })
}

/// Two stored document Y.Docs are one Y.Doc: the same operations and the
/// same deletions (equal snapshots: state vector and delete set), neither
/// holding an operation the other lacks, and the same reading. Their bytes
/// are not compared: yrs does not encode one state to one byte string (the
/// importer re-encodes what it loads, and the blocks come out merged
/// differently).
fn assert_same_ydoc(source: &[u8], copy: &[u8], what: &str) {
    let (source, copy) = (loaded_ydoc(source), loaded_ydoc(copy));
    assert_eq!(
        (
            ydoc_has_beyond(&source, &copy),
            ydoc_has_beyond(&copy, &source)
        ),
        (String::new(), String::new()),
        "{what}: (what the source holds beyond the copy, what the copy holds beyond the source)"
    );
    assert_eq!(
        source.transact().snapshot(),
        copy.transact().snapshot(),
        "{what}: operations and deletions"
    );
    let reading = ydoc_reading(&source);
    assert!(
        reading["content"]
            .as_str()
            .is_some_and(|xml| xml.len() > 20),
        "{what}: the source has content to compare: {reading}"
    );
    assert_eq!(reading, ydoc_reading(&copy), "{what}: the reading");
}

fn document_ydoc(state: &Arc<LoopbackState>, graph: &str, document_id: &str) -> Vec<u8> {
    std::fs::read(crate::ydoc_paths::document_ydoc_state_path(
        &graph_dir(state, graph),
        document_id,
    ))
    .unwrap_or_else(|error| panic!("read the Y.Doc of {graph}/{document_id}: {error}"))
}

/// The materialized workspace of `graph`: folders, documents, wires, attached
/// files, the tree and the counts, as the navigation reads them.
fn workspace(state: &Arc<LoopbackState>, graph: &str) -> Value {
    let mut snapshot = crate::files_service::workspace_snapshot(&state.app, graph)
        .unwrap_or_else(|error| panic!("workspace of {graph}: {error:?}"))
        .unwrap_or(Value::Null);
    // When this snapshot was last written from the Y.Doc: a fact about the
    // file, not about the graph.
    if let Some(object) = snapshot.as_object_mut() {
        assert!(object.remove("materializedAt").is_some());
    }
    snapshot
}

/// `value` as it reads when every mention of graph `from` is of graph `to`:
/// the graph's IRIs, its storage keys, its id.
fn renamed(value: &Value, from: &str, to: &str) -> Value {
    serde_json::from_str(&serde_json::to_string(value).unwrap().replace(from, to)).unwrap()
}

type Statement = [String; 4];

/// Every statement of `graph`'s store, split in two: the graphs a caller may
/// write (`:user:rdf`, other named graphs, the default graph), and the
/// reserved projections the engine derives. Blank node labels are local to a
/// store, so each reads `_:b`.
fn statements(
    state: &Arc<LoopbackState>,
    graph: &str,
) -> (BTreeSet<Statement>, BTreeSet<Statement>) {
    let store =
        crate::rdf_store_service::open_graph_store(&graph_dir(state, graph)).expect("the store");
    let term = |text: String| {
        if text.starts_with("_:") {
            "_:b".to_string()
        } else {
            text
        }
    };
    let (mut authored, mut derived) = (BTreeSet::new(), BTreeSet::new());
    for quad in store.quads_for_pattern(None, None, None, None) {
        let quad = quad.unwrap();
        let graph_name = quad.graph_name.to_string();
        let reserved = crate::rdf_authority::is_reserved_rdf_graph_iri(
            graph,
            graph_name.trim_start_matches('<').trim_end_matches('>'),
        );
        let statement = [
            term(graph_name),
            term(quad.subject.to_string()),
            quad.predicate.to_string(),
            term(quad.object.to_string()),
        ];
        if reserved {
            derived.insert(statement);
        } else {
            authored.insert(statement);
        }
    }
    (authored, derived)
}

fn statements_renamed(set: &BTreeSet<Statement>, from: &str, to: &str) -> BTreeSet<Statement> {
    let (from, to) = (
        crate::rdf::graph_subject(from),
        crate::rdf::graph_subject(to),
    );
    set.iter()
        .map(|statement| statement.clone().map(|term| term.replace(&from, &to)))
        .collect()
}

async fn ask(state: &Arc<LoopbackState>, graph: &str, pattern: &str) -> bool {
    let result = tool(
        state,
        "sparql_query",
        json!({ "graphId": graph, "query": format!("ASK {{ GRAPH ?g {{ {pattern} }} }}") }),
    )
    .await;
    result["boolean"]
        .as_bool()
        .unwrap_or_else(|| panic!("ASK returned no boolean: {result}"))
}

async fn document_text(state: &Arc<LoopbackState>, graph: &str, document_id: &str) -> Value {
    tool(
        state,
        "read_document",
        json!({ "graphId": graph, "documentId": document_id }),
    )
    .await
}

/// `read_document` without the three facts of the document's record on this
/// machine (when the record was made, when last saved, how many saves). The
/// importer makes a new record for each document, so these restart at the
/// import; the dates the workspace tree shows are in the workspace Y.Doc and
/// are carried.
async fn document_reading(state: &Arc<LoopbackState>, graph: &str, document_id: &str) -> Value {
    let mut reading = document_text(state, graph, document_id).await;
    let object = reading
        .as_object_mut()
        .expect("read_document answers an object");
    for record_fact in ["createdAt", "updatedAt", "revision"] {
        assert!(object.remove(record_fact).is_some(), "{record_fact}");
    }
    reading
}

const DOCUMENTS: [(&str, &str, Option<&str>, &str); 3] = [
    (
        "apple",
        "Apple",
        Some("trees"),
        "# Apple\n\nA **bold** claim and an *italic* aside.\n\n- one\n- two\n",
    ),
    (
        "quince",
        "Quince",
        Some("trees-old"),
        "# Quince\n\nMembrillo, slowly.\n",
    ),
    ("ledger", "Ledger", None, "Plain text at the root.\n"),
];

/// A graph with what a graph has: nested folders, documents with content and
/// marks, a comment, a wire, statements of the caller's own (some about the
/// graph's own IRIs, some in a named graph, one with a blank node), and an
/// attached file.
async fn plant(state: &Arc<LoopbackState>, scratch: &Path) {
    tool(
        state,
        "create_folder",
        json!({ "graphId": SOURCE, "folderId": "trees", "name": "Trees" }),
    )
    .await;
    tool(
        state,
        "create_folder",
        json!({ "graphId": SOURCE, "folderId": "trees-old", "name": "Old trees", "parentId": "trees" }),
    )
    .await;
    for (id, title, parent, content) in DOCUMENTS {
        tool(
            state,
            "create_document",
            json!({ "graphId": SOURCE, "documentId": id, "title": title, "parentId": parent }),
        )
        .await;
        tool(
            state,
            "write_document",
            json!({ "graphId": SOURCE, "documentId": id, "content": content, "format": "markdown" }),
        )
        .await;
    }
    tool(
        state,
        "edit_comment",
        json!({ "graphId": SOURCE, "documentId": "apple", "commentId": "c-bramley",
            "action": "set", "text": "Is this the Bramley?" }),
    )
    .await;
    tool(
        state,
        "create_wires",
        json!({ "graphId": SOURCE, "wires": [{ "wireId": "w-graft", "sourceDocumentId": "apple",
            "targetDocumentId": "quince", "predicate": "relatedTo" }] }),
    )
    .await;
    let root = crate::rdf::graph_subject(SOURCE);
    tool(
        state,
        "sparql_update",
        json!({ "graphId": SOURCE, "update": format!(
            "INSERT DATA {{ <{root}:tree:apple> <https://example.org/orchard#rootstock> \"M26\" ; \
             <https://example.org/orchard#describedBy> <urn:mnemosyne:local:document:apple> ; \
             <https://example.org/orchard#standsIn> <{root}> . }}") }),
    )
    .await;
    tool(
        state,
        "sparql_update",
        json!({ "graphId": SOURCE, "update":
            "INSERT DATA { GRAPH <urn:orchard:almanac> { <urn:orchard:frost> <urn:orchard:falls> \"in May\" } }" }),
    )
    .await;
    tool(
        state,
        "rdf_load",
        json!({ "graphId": SOURCE, "format": "turtle", "data":
            "@prefix o: <https://example.org/orchard#> .\no:quince o:ripens \"October\" ; o:note [ o:text \"inner\" ] .\n" }),
    )
    .await;
    let label = scratch.join("orchard-label.txt");
    std::fs::write(&label, "Bramley, row 3\n").unwrap();
    let uploaded = tool(
        state,
        "upload_artifact",
        json!({ "graphId": SOURCE, "file_path": label, "label": "Orchard label" }),
    )
    .await;
    assert!(uploaded["artifactId"].is_string(), "{uploaded}");
}

fn directory_entries(dir: PathBuf) -> usize {
    std::fs::read_dir(dir)
        .map(|entries| entries.flatten().count())
        .unwrap_or(0)
}

/// 1, 2, 3. Export, then import through `POST /graphs/import` under a new id:
/// the same tree, the same documents with equal Y.Docs, the same statements
/// after the importer's own identity rewrite, and a manifest that names the
/// source. Attached files are not in the archive, and it says so.
#[test]
fn an_exported_graph_imports_as_the_same_graph_under_a_new_id() {
    with_gardend("round-trip", |state, scratch| {
        crate::app_runtime::async_runtime::block_on(async {
            plant(&state, &scratch).await;

            let exported = export_archive(&state, SOURCE).await;
            assert_eq!(exported.status, StatusCode::OK, "{}", exported.text());
            assert_eq!(exported.header("content-type"), "application/gzip");
            assert_eq!(
                exported.header("content-disposition"),
                format!("attachment; filename=\"{SOURCE}.tar.gz\"")
            );
            assert_eq!(
                exported.header("content-length"),
                exported.body.len().to_string()
            );
            assert_eq!(
                exported.header("x-sophia-archive-sha256"),
                format!("{:x}", Sha256::digest(&exported.body))
            );
            assert_eq!(exported.header("x-sophia-archive-documents"), "3");
            assert_eq!(exported.header("x-sophia-archive-files-left-out"), "1");
            assert_eq!(&exported.body[..2], &[0x1f, 0x8b], "gzip");

            // The archive as written.
            let archive = members(&exported.body);
            assert_eq!(
                member_names(&archive),
                [
                    "manifest.json",
                    "graph.nq",
                    "crdt/workspace.yjs",
                    "crdt/documents/apple.yjs",
                    "crdt/documents/ledger.yjs",
                    "crdt/documents/quince.yjs",
                ]
            );
            let manifest: Value =
                serde_json::from_slice(member(&archive, "manifest.json").unwrap()).unwrap();
            assert_eq!(manifest["version"], 1, "{manifest}");
            assert_eq!(manifest["format"], "mnemosyne-graph-export");
            assert_eq!(manifest["source_graph_id"], SOURCE);
            assert_eq!(manifest["source_user_id"], "default");
            assert_eq!(manifest["source_graph_title"], "The Orchard");
            assert_eq!(
                manifest["source_graph_description"],
                "Trees, and what is said about them"
            );
            assert_eq!(manifest["includes_artifacts"], false);
            assert_eq!(manifest["document_count"], 3);
            assert_eq!(manifest["left_out"]["attached_files"], 1, "{manifest}");
            assert_eq!(
                manifest["files"],
                json!({ "rdf": "graph.nq", "workspace": "crdt/workspace.yjs",
                    "documents_dir": "crdt/documents/" })
            );
            // The Y.Docs are the source's stored bytes, not a re-encoding.
            for (id, ..) in DOCUMENTS {
                assert_eq!(
                    member(&archive, &format!("crdt/documents/{id}.yjs")).unwrap(),
                    document_ydoc(&state, SOURCE, id).as_slice(),
                    "{id}"
                );
            }
            // The statements are in the importer's source identity: nothing
            // in the archive names a local graph IRI.
            let n_quads =
                String::from_utf8(member(&archive, "graph.nq").unwrap().to_vec()).unwrap();
            assert!(!n_quads.contains("urn:mnemosyne:local:graph:"), "{n_quads}");
            assert!(
                n_quads.contains(&format!(
                    "<urn:mnemosyne:user:default:graph:{SOURCE}:tree:apple>"
                )),
                "{n_quads}"
            );
            assert_eq!(
                exported.header("x-sophia-archive-statements"),
                n_quads.lines().count().to_string()
            );
            // The importer's own reader takes it, without a warning.
            let parsed =
                crate::crdt_engine::import_archive_ops::parse_graph_archive(&exported.body)
                    .expect("the importer parses the archive");
            assert_eq!(parsed.documents.len(), 3);
            assert!(parsed.workspace_bytes.is_some());
            assert_eq!(parsed.warnings, Vec::<String>::new());

            // Import it, as Settings does.
            let (status, imported) = import_archive(&state, &exported.body, COPY, None).await;
            assert!(matches!(status, LocalJobStatus::Succeeded), "{imported}");
            assert_eq!(imported["graph_id"], COPY, "{imported}");
            assert_eq!(imported["source_graph_id"], SOURCE);
            assert_eq!(imported["title"], "The Orchard");
            assert_eq!(imported["document_count"], 3);
            assert_eq!(imported["workspace_imported"], true);
            assert_eq!(imported["includes_artifacts"], false);
            assert_eq!(imported["warnings"], json!([]));
            tool(&state, "flush_crdt", json!({ "graphId": COPY })).await;
            let (_, copy_record) =
                crate::graph_record_store::read_graph_record(&state.app, COPY).unwrap();
            assert_eq!(copy_record.title, "The Orchard");
            assert_eq!(
                copy_record.description.as_deref(),
                Some("Trees, and what is said about them")
            );

            // The same workspace tree.
            let source_tree = workspace(&state, SOURCE);
            let copy_tree = workspace(&state, COPY);
            for (list, count) in [
                ("folders", 2),
                ("documents", 3),
                ("wires", 1),
                ("artifacts", 1),
            ] {
                assert_eq!(
                    source_tree[list].as_array().map(Vec::len),
                    Some(count),
                    "source {list}: {source_tree:#}"
                );
            }
            assert_eq!(
                renamed(&source_tree, SOURCE, COPY),
                copy_tree,
                "the copy's workspace is the source's under the new id"
            );

            // The same documents, with equal Y.Docs and the same reading.
            for (id, ..) in DOCUMENTS {
                assert_same_ydoc(
                    &document_ydoc(&state, SOURCE, id),
                    &document_ydoc(&state, COPY, id),
                    &format!("the Y.Doc of {id}"),
                );
                let source_reading = document_reading(&state, SOURCE, id).await;
                let copy_reading = document_reading(&state, COPY, id).await;
                assert_eq!(
                    renamed(&source_reading, SOURCE, COPY),
                    copy_reading,
                    "the reading of {id}"
                );
            }
            let apple = document_text(&state, COPY, "apple").await.to_string();
            assert!(
                apple.contains("bold") && apple.contains("Is this the Bramley?"),
                "{apple}"
            );

            // The same statements, after the importer's own identity rewrite.
            let (source_authored, _) = statements(&state, SOURCE);
            let (copy_authored, copy_derived) = statements(&state, COPY);
            assert_eq!(source_authored.len(), 7, "{source_authored:#?}");
            assert_eq!(
                statements_renamed(&source_authored, SOURCE, COPY),
                copy_authored
            );
            let copy_root = crate::rdf::graph_subject(COPY);
            assert!(
                ask(&state, COPY, &format!(
                    "<{copy_root}:tree:apple> <https://example.org/orchard#rootstock> \"M26\" ; \
                     <https://example.org/orchard#describedBy> <urn:mnemosyne:local:document:apple> ; \
                     <https://example.org/orchard#standsIn> <{copy_root}>"
                ))
                .await
            );
            assert!(
                ask(
                    &state,
                    COPY,
                    "<urn:orchard:frost> <urn:orchard:falls> \"in May\""
                )
                .await
            );
            assert!(
                !copy_authored
                    .iter()
                    .chain(&copy_derived)
                    .any(|statement| statement.iter().any(|term| term.contains(SOURCE))),
                "nothing in the copy's store names the source"
            );

            // 3. Attached files. The source has the bytes; the archive does
            // not carry them and says so; the copy's workspace still lists
            // the file (the workspace is carried whole) with no bytes behind
            // it. This is the next gap, pinned here so it cannot be mistaken
            // for done.
            assert_eq!(
                directory_entries(crate::graph_paths::artifacts_dir(&graph_dir(
                    &state, SOURCE
                ))),
                1
            );
            assert_eq!(
                directory_entries(crate::graph_paths::artifacts_dir(&graph_dir(&state, COPY))),
                0,
                "the importer restores no attached file"
            );
            assert_eq!(copy_tree["artifacts"].as_array().map(Vec::len), Some(1));

            // An imported graph exports again, and that archive imports as
            // the same graph a third time.
            let again = export_archive(&state, COPY).await;
            assert_eq!(again.status, StatusCode::OK, "{}", again.text());
            let (status, third) = import_archive(&state, &again.body, "third-1224", None).await;
            assert!(matches!(status, LocalJobStatus::Succeeded), "{third}");
            assert_eq!(third["source_graph_id"], COPY);
            tool(&state, "flush_crdt", json!({ "graphId": "third-1224" })).await;
            assert_eq!(
                renamed(&workspace(&state, COPY), COPY, "third-1224"),
                workspace(&state, "third-1224")
            );
            assert_eq!(
                statements_renamed(&statements(&state, COPY).0, COPY, "third-1224"),
                statements(&state, "third-1224").0
            );
            for (id, ..) in DOCUMENTS {
                assert_same_ydoc(
                    &document_ydoc(&state, COPY, id),
                    &document_ydoc(&state, "third-1224", id),
                    &format!("the Y.Doc of {id}, third generation"),
                );
            }
        });
    });
}

/// A graph with nothing in it, and a graph with a document in the Trash.
#[test]
fn an_empty_graph_and_a_trashed_document_export_as_what_they_are() {
    with_gardend("edges", |state, _scratch| {
        crate::app_runtime::async_runtime::block_on(async {
            let empty = export_archive(&state, SOURCE).await;
            assert_eq!(empty.status, StatusCode::OK, "{}", empty.text());
            assert_eq!(empty.header("x-sophia-archive-documents"), "0");
            let (status, imported) = import_archive(&state, &empty.body, COPY, Some("Empty")).await;
            assert!(matches!(status, LocalJobStatus::Succeeded), "{imported}");
            assert_eq!(imported["title"], "Empty");
            assert_eq!(imported["document_count"], 0);

            for id in ["kept", "binned"] {
                tool(
                    &state,
                    "write_document",
                    json!({ "graphId": SOURCE, "documentId": id, "title": id,
                        "content": format!("The {id} one.") }),
                )
                .await;
            }
            let trashed = request(
                &state,
                "DELETE",
                &format!("/navigation/{SOURCE}/documents/binned"),
                Some(MASTER),
                "application/json",
                Vec::new(),
            )
            .await;
            assert!(trashed.status.is_success(), "{}", trashed.text());

            let exported = export_archive(&state, SOURCE).await;
            assert_eq!(exported.status, StatusCode::OK, "{}", exported.text());
            let archive = members(&exported.body);
            assert_eq!(
                member_names(&archive),
                [
                    "manifest.json",
                    "graph.nq",
                    "crdt/workspace.yjs",
                    "crdt/documents/kept.yjs"
                ],
                "a document in the Trash is not exported"
            );
            let manifest: Value =
                serde_json::from_slice(member(&archive, "manifest.json").unwrap()).unwrap();
            assert_eq!(manifest["left_out"]["trashed_documents"], 1, "{manifest}");
            let (status, imported) =
                import_archive(&state, &exported.body, "with-trash-1224", None).await;
            assert!(matches!(status, LocalJobStatus::Succeeded), "{imported}");
            assert_eq!(imported["document_ids"], json!(["kept"]));
            let listed = tool(
                &state,
                "list_documents",
                json!({ "graphId": "with-trash-1224" }),
            )
            .await
            .to_string();
            assert!(
                listed.contains("kept") && !listed.contains("binned"),
                "{listed}"
            );
        });
    });
}

/// 4. A graph that does not fit what the importer accepts is refused, with a
/// message that says so, and no archive comes back. The bounds are the
/// importer's own constants (`ArchiveLimits::importer`); here one graph is
/// bound more tightly, so the refusal is seen through the route.
#[test]
fn an_export_past_the_importers_bounds_is_refused_and_says_so() {
    with_gardend("bounds", |state, _scratch| {
        crate::app_runtime::async_runtime::block_on(async {
            for id in ["one", "two", "three"] {
                tool(
                    &state,
                    "write_document",
                    json!({ "graphId": SOURCE, "documentId": id, "title": id,
                        "content": "Some words, enough to be counted.".repeat(20) }),
                )
                .await;
            }
            let importer = ArchiveLimits::importer();
            let fits = export_archive(&state, SOURCE).await;
            assert_eq!(fits.status, StatusCode::OK, "{}", fits.text());
            let unpacked: u64 = members(&fits.body)
                .iter()
                .map(|(_, bytes)| bytes.len() as u64)
                .sum();

            // Too many files: three documents and the three fixed members
            // make six; five are allowed.
            test_hooks::limit_exports_of(
                SOURCE,
                Some(ArchiveLimits {
                    max_files: 5,
                    ..importer
                }),
            );
            let refused = export_archive(&state, SOURCE).await;
            assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
            let message = refused.json()["error"].as_str().unwrap().to_string();
            assert!(
                message.contains("3 documents")
                    && message.contains("at most 5 files")
                    && message.contains("Import graph refuses")
                    && message.contains("Nothing was exported"),
                "{message}"
            );
            assert_eq!(refused.header("content-type"), "application/json");

            // Exactly the allowed number still exports.
            test_hooks::limit_exports_of(
                SOURCE,
                Some(ArchiveLimits {
                    max_files: 6,
                    ..importer
                }),
            );
            assert_eq!(export_archive(&state, SOURCE).await.status, StatusCode::OK);

            // Unpacks to too much: one byte under what this graph needs.
            test_hooks::limit_exports_of(
                SOURCE,
                Some(ArchiveLimits {
                    max_extracted_bytes: unpacked - 1,
                    ..importer
                }),
            );
            let refused = export_archive(&state, SOURCE).await;
            assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
            let message = refused.json()["error"].as_str().unwrap().to_string();
            assert!(
                message.contains("would unpack to more than")
                    && message.contains("Import graph refuses")
                    && message.contains("Nothing was exported"),
                "{message}"
            );
            test_hooks::limit_exports_of(
                SOURCE,
                Some(ArchiveLimits {
                    max_extracted_bytes: unpacked,
                    ..importer
                }),
            );
            assert_eq!(export_archive(&state, SOURCE).await.status, StatusCode::OK);

            // The compressed archive itself too large. (Half: the compressed
            // size moves by a byte or two with the manifest's time.)
            test_hooks::limit_exports_of(
                SOURCE,
                Some(ArchiveLimits {
                    max_archive_bytes: fits.body.len() as u64 / 2,
                    ..importer
                }),
            );
            let refused = export_archive(&state, SOURCE).await;
            assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
            let message = refused.json()["error"].as_str().unwrap().to_string();
            assert!(
                message.contains("Import graph refuses an archive over"),
                "{message}"
            );

            // Unbound again: the importer's bounds, and it exports.
            test_hooks::limit_exports_of(SOURCE, None);
            assert_eq!(export_archive(&state, SOURCE).await.status, StatusCode::OK);
        });
    });
}

/// 5. The export holds the graph's lifecycle-exclusive lease from its flush
/// to its last read. A write that arrives meanwhile waits, lands afterwards,
/// and is not in the archive; the next export has it.
#[test]
fn an_edit_during_an_export_waits_and_is_not_in_the_archive() {
    with_gardend("consistency", |state, _scratch| {
        crate::app_runtime::async_runtime::block_on(async {
            tool(
                &state,
                "write_document",
                json!({ "graphId": SOURCE, "documentId": "note", "title": "Note",
                    "content": "Before the export." }),
            )
            .await;

            let pause = test_hooks::pause_next_export(SOURCE);
            let exporting = {
                let state = state.clone();
                tokio::spawn(async move { export_archive(&state, SOURCE).await })
            };
            let (reached, pause) = tokio::task::spawn_blocking(move || {
                (pause.reached_within(Duration::from_secs(30)), pause)
            })
            .await
            .unwrap();
            assert!(reached, "the export reached its snapshot");

            // The export now holds its snapshot. An edit arrives.
            let editing = {
                let state = state.clone();
                tokio::spawn(async move {
                    tool(
                        &state,
                        "write_document",
                        json!({ "graphId": SOURCE, "documentId": "note",
                            "content": "Written while the export ran." }),
                    )
                    .await
                })
            };
            tokio::time::sleep(Duration::from_millis(400)).await;
            assert!(
                !editing.is_finished(),
                "the edit waits for the export's lease"
            );
            assert!(!exporting.is_finished());

            pause.release();
            let exported = exporting.await.unwrap();
            assert_eq!(exported.status, StatusCode::OK, "{}", exported.text());
            editing.await.unwrap();

            // The archive is the graph as it was at the snapshot.
            let (status, imported) = import_archive(&state, &exported.body, COPY, None).await;
            assert!(matches!(status, LocalJobStatus::Succeeded), "{imported}");
            let copy = document_text(&state, COPY, "note").await.to_string();
            assert!(copy.contains("Before the export."), "{copy}");
            assert!(!copy.contains("Written while"), "{copy}");
            // The edit landed in the source, and the next export has it.
            let source = document_text(&state, SOURCE, "note").await.to_string();
            assert!(source.contains("Written while the export ran."), "{source}");
            let next = export_archive(&state, SOURCE).await;
            let (status, imported) = import_archive(&state, &next.body, "later-1224", None).await;
            assert!(matches!(status, LocalJobStatus::Succeeded), "{imported}");
            let later = document_text(&state, "later-1224", "note")
                .await
                .to_string();
            assert!(later.contains("Written while the export ran."), "{later}");
        });
    });
}

/// 6. The archive asks what the TriG export asks: `graphs.export` and
/// `rdf.dump`, both. A caller without them is refused, and a caller with
/// exactly them gets the archive.
#[test]
fn archive_export_asks_the_rights_of_the_trig_export() {
    with_gardend("rights", |state, _scratch| {
        let token = |label: &str, scopes: &[&str]| {
            create_client_token(
                &state.app,
                CreateLoopbackClientTokenInput {
                    label: Some(label.into()),
                    grant_profile_id: None,
                    scopes: Some(scopes.iter().map(|scope| scope.to_string()).collect()),
                    expires_in_days: None,
                },
            )
            .unwrap()
            .token
        };
        let exporter = token("exporter", &["graphs.export", "rdf.dump"]);
        let no_dump = token("no dump", &["graphs.export", "graphs.read"]);
        let no_export = token("no export", &["rdf.dump", "graphs.read", "rdf.query"]);
        let writer = token(
            "writer",
            &[
                "graphs.read",
                "documents.write.crdt",
                "workspace.write.crdt",
                "rdf.update",
            ],
        );
        crate::app_runtime::async_runtime::block_on(async {
            tool(
                &state,
                "write_document",
                json!({ "graphId": SOURCE, "documentId": "note", "title": "Note", "content": "Kept." }),
            )
            .await;
            let path = format!("/graphs/{SOURCE}/export");
            for format in ["archive", "trig"] {
                let body = json!({ "format": format });
                let anonymous = post(&state, &path, None, body.clone()).await;
                assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED, "{format}");
                let forged = post(&state, &path, Some("not-a-token"), body.clone()).await;
                assert_eq!(forged.status, StatusCode::UNAUTHORIZED, "{format}");
                for (who, missing) in [
                    (&no_dump, "rdf.dump"),
                    (&no_export, "graphs.export"),
                    (&writer, "graphs.export"),
                ] {
                    let refused = post(&state, &path, Some(who), body.clone()).await;
                    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{format} {missing}");
                    let message = refused.json()["error"].as_str().unwrap_or("").to_string();
                    assert!(message.contains(missing), "{format}: {message}");
                    assert!(
                        !refused.body.starts_with(&[0x1f, 0x8b]),
                        "a refusal carries no archive"
                    );
                }
            }
            let allowed = post(
                &state,
                &path,
                Some(&exporter),
                json!({ "format": "archive" }),
            )
            .await;
            assert_eq!(allowed.status, StatusCode::OK, "{}", allowed.text());
            assert_eq!(
                member_names(&members(&allowed.body)),
                [
                    "manifest.json",
                    "graph.nq",
                    "crdt/workspace.yjs",
                    "crdt/documents/note.yjs"
                ]
            );

            // What the route refuses whoever asks.
            let unknown_graph = post(
                &state,
                "/graphs/no-such-graph/export",
                Some(MASTER),
                json!({ "format": "archive" }),
            )
            .await;
            assert_eq!(unknown_graph.status, StatusCode::NOT_FOUND);
            let unknown_format =
                post(&state, &path, Some(MASTER), json!({ "format": "zip" })).await;
            assert_eq!(unknown_format.status, StatusCode::BAD_REQUEST);
            assert_eq!(
                unknown_format.json()["error"],
                "Unknown graph export format 'zip'. Must be one of: archive, trig"
            );
            let with_files = post(
                &state,
                &path,
                Some(MASTER),
                json!({ "format": "archive", "include_artifacts": true }),
            )
            .await;
            assert_eq!(with_files.status, StatusCode::BAD_REQUEST);
            assert!(
                with_files.json()["error"]
                    .as_str()
                    .unwrap()
                    .contains("Import graph does not restore them"),
                "{}",
                with_files.text()
            );
        });
    });
}

/// 7. The export without a format is the TriG export it was: a finished job
/// (202, the job envelope), whose result is the graph's statements as TriG
/// without the machine-path predicates. `format: "trig"` is the same thing by
/// name. Recomputed here from the engine's own dump, not through the route's
/// code.
#[test]
fn the_trig_export_is_what_it_was() {
    use oxigraph::io::{RdfFormat, RdfParser};
    with_gardend("trig", |state, scratch| {
        crate::app_runtime::async_runtime::block_on(async {
            plant(&state, &scratch).await;
            tool(&state, "flush_crdt", json!({ "graphId": SOURCE })).await;
            let quads = |trig: &str| -> BTreeSet<String> {
                RdfParser::from_format(RdfFormat::TriG)
                    .for_slice(trig.as_bytes())
                    .map(|quad| quad.unwrap())
                    .filter(|quad| {
                        let predicate = quad.predicate.as_str();
                        let local = predicate.rsplit(['#', '/']).next().unwrap_or(predicate);
                        local != "localPath" && local != "ydocStatePath"
                    })
                    .map(|quad| quad.to_string())
                    .collect()
            };
            let engine = crate::rdf_service::dump_rdf(
                state.app.clone(),
                crate::rdf_service::RdfDumpInput {
                    graph_id: SOURCE.into(),
                    format: "trig".into(),
                    source_graph_iri: None,
                },
            )
            .unwrap();
            let expected = quads(&engine.data);
            assert!(expected.len() > 20, "a planted graph has statements");
            assert!(
                engine.data.contains("localPath") || engine.data.contains("ydocStatePath"),
                "the engine's dump has the machine paths the export leaves out"
            );

            let path = format!("/graphs/{SOURCE}/export");
            let mut seen = Vec::new();
            for body in [
                json!({}),
                json!({ "include_artifacts": false }),
                json!({ "includeArtifacts": false }),
                json!({ "format": "trig" }),
            ] {
                let accepted = post(&state, &path, Some(MASTER), body.clone()).await;
                assert_eq!(accepted.status, StatusCode::ACCEPTED, "{body}");
                assert_eq!(accepted.header("content-type"), "application/json");
                assert_eq!(accepted.header("content-disposition"), "", "not a download");
                let envelope = accepted.json();
                let mut keys: Vec<&str> = envelope
                    .as_object()
                    .unwrap()
                    .keys()
                    .map(String::as_str)
                    .collect();
                keys.sort();
                assert_eq!(
                    keys,
                    ["detail", "job_id", "links", "progress", "status", "trace_id"],
                    "{envelope}"
                );
                assert_eq!(envelope["status"], "succeeded", "{envelope}");
                let job_id = envelope["job_id"].as_str().unwrap();
                let job = state.jobs.get(job_id).unwrap().unwrap();
                assert_eq!(job.detail["type"], "export_graph", "{}", job.detail);
                let result = request(
                    &state,
                    "GET",
                    &format!("/graphs/jobs/{job_id}/result"),
                    Some(MASTER),
                    "application/json",
                    Vec::new(),
                )
                .await;
                assert_eq!(result.status, StatusCode::OK, "{}", result.text());
                let result = result.json();
                let mut keys: Vec<&str> = result
                    .as_object()
                    .unwrap()
                    .keys()
                    .map(String::as_str)
                    .collect();
                keys.sort();
                assert_eq!(
                    keys,
                    ["data", "format", "mediaType", "quadCount"],
                    "{result}"
                );
                assert_eq!(result["format"], "TriG");
                assert_eq!(result["mediaType"], "application/trig");
                let data = result["data"].as_str().unwrap();
                assert!(!data.contains("localPath") && !data.contains("ydocStatePath"));
                assert_eq!(quads(data), expected, "{body}");
                assert_eq!(result["quadCount"], expected.len());
                seen.push(data.to_string());
            }
            assert!(seen.windows(2).all(|pair| pair[0] == pair[1]));

            for body in [
                json!({ "include_artifacts": true }),
                json!({ "format": "trig", "includeArtifacts": true }),
            ] {
                let refused = post(&state, &path, Some(MASTER), body).await;
                assert_eq!(refused.status, StatusCode::BAD_REQUEST);
                assert_eq!(refused.json()["error"], ARTIFACTS_REFUSED);
            }
        });
    });
}

fn resident_kib() -> u64 {
    let output = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .expect("ps");
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .expect("ps prints the resident size")
}

/// Not a check: a measurement, run on demand, of the export's time and
/// resident memory on a large graph. Does nothing unless
/// `GARDEN_ARCHIVE_EXPORT_SCALE="documents,KiB per document,statements"` is
/// set, e.g. `2000,16,200000`. The archive is read back as a stream and
/// counted, never held, so the peak is the server side's.
#[test]
fn scale_probe_measures_a_large_export() {
    use futures_util::StreamExt;
    let Ok(spec) = std::env::var("GARDEN_ARCHIVE_EXPORT_SCALE") else {
        return;
    };
    let sizes: Vec<usize> = spec
        .split(',')
        .map(|part| part.trim().parse().expect("a number"))
        .collect();
    let [documents, kib_per_document, statement_count] = sizes[..] else {
        panic!("GARDEN_ARCHIVE_EXPORT_SCALE is documents,KiB per document,statements");
    };
    with_gardend("scale", |state, _scratch| {
        crate::app_runtime::async_runtime::block_on(async {
            let started = std::time::Instant::now();
            let paragraph = "The orchard keeps its own counsel, and the quince ripens late. ";
            let content = paragraph.repeat(16).repeat(kib_per_document.max(1));
            for index in 0..documents {
                tool(
                    &state,
                    "write_document",
                    json!({ "graphId": SOURCE, "documentId": format!("doc-{index:05}"),
                        "title": format!("Document {index}"),
                        "content": format!("# Document {index}\n\n{content}") }),
                )
                .await;
            }
            for chunk in (0..statement_count).collect::<Vec<_>>().chunks(5_000) {
                let data: String = chunk
                    .iter()
                    .map(|index| {
                        format!("<urn:scale:s{index}> <urn:scale:p> \"value number {index}\" .\n")
                    })
                    .collect();
                tool(
                    &state,
                    "rdf_load",
                    json!({ "graphId": SOURCE, "format": "turtle", "data": data }),
                )
                .await;
            }
            tool(&state, "flush_crdt", json!({ "graphId": SOURCE })).await;
            let built = started.elapsed();

            let before = resident_kib();
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let sampler = {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    let mut peak = 0;
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        peak = peak.max(resident_kib());
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    peak
                })
            };
            let export_started = std::time::Instant::now();
            let response = crate::loopback_router::loopback_router(state.clone())
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri(format!("/graphs/{SOURCE}/export"))
                        .header("authorization", format!("Bearer {MASTER}"))
                        .header("content-type", "application/json")
                        .body(Body::from(r#"{"format":"archive"}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let to_first_byte = export_started.elapsed();
            let headers = response.headers().clone();
            let mut stream = response.into_body().into_data_stream();
            let (mut archive_bytes, mut hasher) = (0u64, Sha256::new());
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.unwrap();
                archive_bytes += chunk.len() as u64;
                hasher.update(&chunk);
            }
            let exported = export_started.elapsed();
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            let peak = sampler.join().unwrap();
            let header = |name: &str| {
                headers
                    .get(name)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or("")
                    .to_string()
            };
            assert_eq!(header("content-length"), archive_bytes.to_string());
            assert_eq!(
                header("x-sophia-archive-sha256"),
                format!("{:x}", hasher.finalize())
            );

            // What it unpacks to, from the engine's own count, and that the
            // importer takes an archive of this size.
            let direct = crate::graph_archive_export::export_graph_archive(
                state.app.clone(),
                SOURCE.to_string(),
            )
            .await
            .unwrap();
            let mut archive = Vec::new();
            let mut file = direct.file;
            file.read_to_end(&mut archive).unwrap();
            let import_started = std::time::Instant::now();
            let (status, imported) = import_archive(&state, &archive, COPY, None).await;
            assert!(matches!(status, LocalJobStatus::Succeeded), "{imported}");
            assert_eq!(imported["document_count"], documents);
            eprintln!(
                "SCALE documents={documents} kib_per_document={kib_per_document} \
                 statements={} members={} unpacked_mib={:.1} archive_mib={:.1} \
                 build_s={:.1} export_to_first_byte_s={:.2} export_s={:.2} import_s={:.1} \
                 resident_before_mib={:.1} resident_peak_mib={:.1} resident_rise_mib={:.1}",
                direct.rdf_statement_count,
                direct.member_count,
                direct.extracted_bytes as f64 / 1048576.0,
                archive_bytes as f64 / 1048576.0,
                built.as_secs_f64(),
                to_first_byte.as_secs_f64(),
                exported.as_secs_f64(),
                import_started.elapsed().as_secs_f64(),
                before as f64 / 1024.0,
                peak as f64 / 1024.0,
                peak.saturating_sub(before) as f64 / 1024.0,
            );
        });
    });
}
