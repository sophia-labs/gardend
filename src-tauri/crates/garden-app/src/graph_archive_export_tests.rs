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
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;
use yrs::types::ToJson;
use yrs::updates::decoder::Decode;
use yrs::{ReadTxn, Transact, Update};

pub(crate) const MASTER: &str = "archive-export-test-master-key";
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
pub(crate) fn with_gardend(name: &str, test: impl FnOnce(Arc<LoopbackState>, PathBuf)) {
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

pub(crate) struct Reply {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Vec<u8>,
}

impl Reply {
    pub(crate) fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
    }

    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.body[..self.body.len().min(600)]).into_owned()
    }
}

pub(crate) async fn request(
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

pub(crate) async fn post(
    state: &Arc<LoopbackState>,
    path: &str,
    token: Option<&str>,
    body: Value,
) -> Reply {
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
pub(crate) async fn tool(state: &Arc<LoopbackState>, name: &str, arguments: Value) -> Value {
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
    let job = tokio::time::timeout(Duration::from_secs(900), async {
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

/// Whether `term` is an IRI that is graph `graph`'s own identity: its IRI
/// (`urn:mnemosyne:local:graph:{id}`), or that IRI continued by `:`, `#` or
/// `/`. A literal is never one, whatever its text; nor is another IRI that
/// has the graph's id somewhere in it.
fn own_identity_rest<'a>(term: &'a str, graph: &str) -> Option<&'a str> {
    let iri = term.strip_prefix('<')?.strip_suffix('>')?;
    let rest = iri.strip_prefix(crate::rdf::graph_subject(graph).as_str())?;
    (rest.is_empty() || rest.starts_with([':', '#', '/'])).then_some(rest)
}

/// The statements as the copy must hold them: every IRI that is the source
/// graph's own identity names the copy, and nothing else is changed. Computed
/// term by term, here, not with the importer's code.
fn statements_renamed(set: &BTreeSet<Statement>, from: &str, to: &str) -> BTreeSet<Statement> {
    let to_root = crate::rdf::graph_subject(to);
    set.iter()
        .map(|statement| {
            statement
                .clone()
                .map(|term| match own_identity_rest(&term, from) {
                    Some(rest) => format!("<{to_root}{rest}>"),
                    None => term,
                })
        })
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

/// A literal that reads like one of the graph's storage paths.
const PATH_LITERAL: &str = "see graphs/orchard-1224/readme";
/// Somebody else's IRI with the graph's id in its path.
const UNRELATED_IRI: &str = "https://example.org/graphs/orchard-1224/x";
/// Literals whose text is the graph's own IRI: as an archive spells it, and
/// as this machine does.
const HOSTED_NAME_LITERAL: &str = "urn:mnemosyne:user:default:graph:orchard-1224:tree:apple";
const LOCAL_NAME_LITERAL: &str = "urn:mnemosyne:local:graph:orchard-1224:tree:apple";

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
    // What an author wrote that happens to spell the graph's id, a storage
    // path, or the graph's own IRI as text. None of it is the graph's
    // identity: all of it must come back as written.
    tool(
        state,
        "sparql_update",
        json!({ "graphId": SOURCE, "update": format!(
            "INSERT DATA {{ <urn:orchard:notes> \
             <urn:orchard:path> \"{PATH_LITERAL}\" ; \
             <urn:orchard:elsewhere> <{UNRELATED_IRI}> ; \
             <urn:orchard:hosted> \"{HOSTED_NAME_LITERAL}\" ; \
             <urn:orchard:local> \"{LOCAL_NAME_LITERAL}\" . }}") }),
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
            let local_root = crate::rdf::graph_subject(SOURCE);
            assert!(
                !n_quads.contains(&format!("<{local_root}>"))
                    && !n_quads.contains(&format!("<{local_root}:")),
                "{n_quads}"
            );
            // What the author wrote as text is in the archive as written.
            for written in [
                format!("\"{PATH_LITERAL}\""),
                format!("<{UNRELATED_IRI}>"),
                format!("\"{HOSTED_NAME_LITERAL}\""),
                format!("\"{LOCAL_NAME_LITERAL}\""),
            ] {
                assert!(n_quads.contains(&written), "{written}\n{n_quads}");
            }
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
            assert_eq!(source_authored.len(), 11, "{source_authored:#?}");
            assert_eq!(
                statements_renamed(&source_authored, SOURCE, COPY),
                copy_authored
            );
            // Authored text that spells the source's id, a path or its IRI
            // is in the copy as it was written: the import rewrites the
            // source graph's identity IRIs and nothing else.
            for (predicate, object) in [
                ("<urn:orchard:path>", format!("\"{PATH_LITERAL}\"")),
                ("<urn:orchard:elsewhere>", format!("<{UNRELATED_IRI}>")),
                ("<urn:orchard:hosted>", format!("\"{HOSTED_NAME_LITERAL}\"")),
                ("<urn:orchard:local>", format!("\"{LOCAL_NAME_LITERAL}\"")),
            ] {
                assert!(
                    copy_authored
                        .iter()
                        .any(|statement| statement[1] == "<urn:orchard:notes>"
                            && statement[2] == predicate
                            && statement[3] == object),
                    "{predicate} {object} is in the copy as written: {copy_authored:#?}"
                );
            }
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
                    .any(|statement| statement.iter().any(|term| {
                        own_identity_rest(term, SOURCE).is_some()
                            || term
                                .starts_with(&format!("<urn:mnemosyne:user:default:graph:{SOURCE}"))
                    })),
                "no IRI in the copy's store is the source graph's"
            );
            assert!(
                !copy_derived
                    .iter()
                    .any(|statement| statement.iter().any(|term| term.contains(SOURCE))),
                "nothing the engine derived for the copy names the source"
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

/// The export's reply once it reached its snapshot and is held there.
async fn paused_export(
    state: &Arc<LoopbackState>,
) -> (tokio::task::JoinHandle<Reply>, test_hooks::ExportPause) {
    let pause = test_hooks::pause_next_export(SOURCE);
    let exporting = {
        let state = state.clone();
        tokio::spawn(async move { export_archive(&state, SOURCE).await })
    };
    let (reached, pause) =
        tokio::task::spawn_blocking(move || (pause.reached_within(Duration::from_secs(30)), pause))
            .await
            .unwrap();
    assert!(reached, "the export reached its snapshot");
    (exporting, pause)
}

/// 1(b). A statement load is a write: the MCP tool `rdf_load` and the route
/// `POST /api/rdf/load` (one graph, and a dataset into several) wait for the
/// export's lease as a SPARQL update does, land afterwards, and are not in
/// the archive.
#[test]
fn a_load_during_an_export_waits_and_is_not_in_the_archive() {
    with_gardend("loads-wait", |state, _scratch| {
        crate::app_runtime::async_runtime::block_on(async {
            tool(
                &state,
                "sparql_update",
                json!({ "graphId": SOURCE, "update":
                    "INSERT DATA { <urn:orchard:before> <urn:orchard:p> \"before the export\" }" }),
            )
            .await;
            let (exporting, pause) = paused_export(&state).await;

            let by_tool = {
                let state = state.clone();
                tokio::spawn(async move {
                    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                        "params": { "name": "rdf_load", "arguments": { "graphId": SOURCE,
                            "format": "turtle",
                            "data": "<urn:late:tool> <urn:late:p> \"by the tool\" ." } } });
                    post(&state, "/mcp", Some(MASTER), body).await
                })
            };
            let by_route = {
                let state = state.clone();
                tokio::spawn(async move {
                    post(
                        &state,
                        "/api/rdf/load",
                        Some(MASTER),
                        json!({ "graphId": SOURCE, "format": "turtle",
                            "data": "<urn:late:route> <urn:late:p> \"by the route\" ." }),
                    )
                    .await
                })
            };
            let by_dataset = {
                let state = state.clone();
                tokio::spawn(async move {
                    post(
                        &state,
                        "/api/rdf/load",
                        Some(MASTER),
                        json!({ "graphId": SOURCE, "format": "application/n-quads",
                            "preserveGraphs": true,
                            "data": "<urn:late:one> <urn:late:p> \"a dataset\" <urn:late:first> .\n\
                                     <urn:late:two> <urn:late:p> \"a dataset\" <urn:late:second> .\n" }),
                    )
                    .await
                })
            };
            tokio::time::sleep(Duration::from_millis(600)).await;
            let finished = [
                ("rdf_load", by_tool.is_finished()),
                ("POST /api/rdf/load", by_route.is_finished()),
                ("POST /api/rdf/load, a dataset", by_dataset.is_finished()),
            ];
            let waited = !exporting.is_finished();

            pause.release();
            let exported = exporting.await.unwrap();
            assert_eq!(exported.status, StatusCode::OK, "{}", exported.text());
            let by_tool = by_tool.await.unwrap();
            assert_eq!(by_tool.status, StatusCode::OK, "{}", by_tool.text());
            assert!(by_tool.json()["error"].is_null(), "{}", by_tool.text());
            for load in [by_route, by_dataset] {
                let load = load.await.unwrap();
                assert_eq!(load.status, StatusCode::OK, "{}", load.text());
            }
            let archive = members(&exported.body);
            let n_quads =
                String::from_utf8(member(&archive, "graph.nq").unwrap().to_vec()).unwrap();
            assert!(n_quads.contains("urn:orchard:before"), "{n_quads}");
            assert_eq!(
                (finished, waited, n_quads.contains("urn:late:")),
                (
                    [
                        ("rdf_load", false),
                        ("POST /api/rdf/load", false),
                        ("POST /api/rdf/load, a dataset", false),
                    ],
                    true,
                    false
                ),
                "(which loads finished while the export held its lease, whether the export \
                 was still held, whether a late statement is in the archive)\n{n_quads}"
            );

            // The loads landed in the source, whole, and the next export has
            // them.
            for subject in ["tool", "route", "one", "two"] {
                assert!(
                    ask(
                        &state,
                        SOURCE,
                        &format!("<urn:late:{subject}> <urn:late:p> ?o")
                    )
                    .await,
                    "{subject}"
                );
            }
            let next = export_archive(&state, SOURCE).await;
            let next = members(&next.body);
            let n_quads = String::from_utf8(member(&next, "graph.nq").unwrap().to_vec()).unwrap();
            assert_eq!(n_quads.matches("urn:late:p").count(), 4, "{n_quads}");
        });
    });
}

/// The content of a stored document Y.Doc, as TipTap XML.
fn ydoc_text(bytes: &[u8]) -> String {
    crate::crdt_engine::projection::ydoc_to_tiptap_xml(&loaded_ydoc(bytes))
}

fn manifest_of(archive: &[(String, Vec<u8>)]) -> Value {
    serde_json::from_slice(member(archive, "manifest.json").unwrap()).unwrap()
}

fn sorted_keys(value: &Value) -> Vec<&str> {
    let mut keys: Vec<&str> = value
        .as_object()
        .unwrap_or_else(|| panic!("an object: {value}"))
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort();
    keys
}

fn holds(bytes: &[u8], text: &str) -> bool {
    bytes
        .windows(text.len())
        .any(|window| window == text.as_bytes())
}

const MNEMO: &str = "https://mnemosyne.local/ns#";

/// The flat memory rows of `graph`: every subject of its default graph that
/// is a `mnemo:Memory`, with what each predicate says of it.
fn memory_rows(
    state: &Arc<LoopbackState>,
    graph: &str,
) -> BTreeMap<String, BTreeMap<String, BTreeSet<String>>> {
    let (authored, _) = statements(state, graph);
    let is_memory = |subject: &str| {
        authored.iter().any(|statement| {
            statement[0] == "DEFAULT"
                && statement[1] == subject
                && statement[2] == "<http://www.w3.org/1999/02/22-rdf-syntax-ns#type>"
                && statement[3] == format!("<{MNEMO}Memory>")
        })
    };
    let mut rows: BTreeMap<String, BTreeMap<String, BTreeSet<String>>> = BTreeMap::new();
    for statement in &authored {
        if statement[0] == "DEFAULT" && is_memory(&statement[1]) {
            rows.entry(statement[1].clone())
                .or_default()
                .entry(statement[2].clone())
                .or_default()
                .insert(statement[3].clone());
        }
    }
    rows
}

/// Every memory row of `graph` is one memory of that graph: one content, one
/// number, and the graph's own id.
fn assert_memory_rows_are_whole(state: &Arc<LoopbackState>, graph: &str, expected: &[u64]) {
    let rows = memory_rows(state, graph);
    let subjects: Vec<String> = expected
        .iter()
        .map(|number| format!("<{}:memory:{number}>", crate::rdf::graph_subject(graph)))
        .collect();
    assert_eq!(
        rows.keys().cloned().collect::<Vec<_>>(),
        {
            let mut sorted = subjects.clone();
            sorted.sort();
            sorted
        },
        "the memory rows of {graph}: {rows:#?}"
    );
    for (subject, row) in &rows {
        for predicate in [
            "content",
            "memoryNumber",
            "blockId",
            "lastActiveAt",
            "graphId",
        ] {
            let values = row.get(&format!("<{MNEMO}{predicate}>"));
            assert_eq!(
                values.map_or(0, BTreeSet::len),
                1,
                "{subject} has one {predicate} in {graph}: {rows:#?}"
            );
        }
        assert_eq!(
            row[&format!("<{MNEMO}graphId>")],
            BTreeSet::from([format!("\"{graph}\"")]),
            "{subject} is a memory of {graph}: {rows:#?}"
        );
    }
}

async fn remember(state: &Arc<LoopbackState>, graph: &str, content: &str) -> Value {
    let remembered = tool(
        state,
        "remember",
        json!({ "graphId": graph, "content": content, "block_ids": ["b-row-three"] }),
    )
    .await;
    assert_eq!(remembered["ok"], true, "{remembered}");
    remembered
}

/// What `recall` answers for `graph`, newest first, up to a hundred.
async fn recalled(state: &Arc<LoopbackState>, graph: &str) -> Value {
    let recall = tool(state, "recall", json!({ "graphId": graph, "limit": 100 })).await;
    assert_eq!(recall["source"], "local-memory-store", "{recall}");
    recall["memories"].clone()
}

fn contents(memories: &Value) -> BTreeSet<String> {
    memories
        .as_array()
        .unwrap_or_else(|| panic!("memories: {memories}"))
        .iter()
        .map(|memory| memory["content"].as_str().unwrap().to_string())
        .collect()
}

/// `graph`'s statements are what they were, and where they are not, which.
fn assert_statements_unchanged(
    state: &Arc<LoopbackState>,
    graph: &str,
    before: &(BTreeSet<Statement>, BTreeSet<Statement>),
) {
    let now = statements(state, graph);
    for (what, was, is) in [
        ("authored", &before.0, &now.0),
        ("derived", &before.1, &now.1),
    ] {
        let gone: Vec<&Statement> = was.difference(is).collect();
        let new: Vec<&Statement> = is.difference(was).collect();
        assert!(
            gone.is_empty() && new.is_empty(),
            "{graph}'s {what} statements changed.\ngone: {gone:#?}\nnew: {new:#?}"
        );
    }
}

fn memory_queue_file(state: &Arc<LoopbackState>, graph: &str) -> Option<Vec<u8>> {
    std::fs::read(graph_dir(state, graph).join("memory/memory-queue.json")).ok()
}

/// 2A. A memory made on a copy is a memory of its own. `remember` numbers a
/// graph's memories from its queue and names each row
/// `<graph>:memory:{number}`; an imported row has that same name under the
/// copy. So the copy must know the memories it was given before it makes
/// one: otherwise its first memory takes the subject of the first imported
/// one, and that subject says two things.
#[test]
fn a_memory_made_on_the_copy_gets_a_subject_of_its_own() {
    const OLD: &str = "The Bramley stands in row three.";
    const NEW: &str = "The copy has a quince by the gate.";
    with_gardend("memory-collision", |state, _scratch| {
        crate::app_runtime::async_runtime::block_on(async {
            remember(&state, SOURCE, OLD).await;
            let exported = export_archive(&state, SOURCE).await;
            assert_eq!(exported.status, StatusCode::OK, "{}", exported.text());
            let (status, imported) = import_archive(&state, &exported.body, COPY, None).await;
            assert!(matches!(status, LocalJobStatus::Succeeded), "{imported}");

            let made = remember(&state, COPY, NEW).await;
            let rows = memory_rows(&state, COPY);
            let recall = recalled(&state, COPY).await;
            eprintln!(
                "after remember on the copy ({made}):\nmemory rows of the copy: {rows:#?}\n\
                 recall on the copy: {recall:#}"
            );
            assert_memory_rows_are_whole(&state, COPY, &[1, 2]);
            assert_eq!(
                contents(&recall),
                BTreeSet::from([OLD.to_string(), NEW.to_string()]),
                "the copy recalls the memory it was given and the one it made: {recall:#}"
            );
        });
    });
}

/// 2. A graph's memories are part of the graph, and work on a copy of it.
///
/// `remember` keeps a memory in three places: the memory queue (a file of
/// the graph's folder, which `recall`, `care` and the backfill read), the
/// flat rows made from the queue (`mnemo:Memory` statements in the default
/// graph), and the memory projection (a reserved graph). An archive carries
/// the rows. The import makes the copy's queue from them and gives the rows
/// the copy's id, so on the copy `recall` answers what the source's does,
/// `backfill_memory_projection` files them into the copy's projection, and a
/// new memory is numbered after them. The same holds for a copy of the copy.
/// The source is not touched by any of it.
#[test]
fn memories_are_recalled_on_the_copy_and_on_its_copy() {
    const COPY_OF_COPY: &str = "copse-1224";
    const FIRST: &str = "The Bramley stands in row three.";
    const SECOND: &str = "The Egremont Russet keeps until March.";
    const THIRD: &str = "The copy has a quince by the gate.";
    const FOURTH: &str = "The copy's copy lost its medlar to the frost.";
    with_gardend("memory", |state, _scratch| {
        crate::app_runtime::async_runtime::block_on(async {
            tool(
                &state,
                "write_document",
                json!({ "graphId": SOURCE, "documentId": "apple", "title": "Apple",
                    "content": "Rows and trees." }),
            )
            .await;
            remember(&state, SOURCE, FIRST).await;
            tokio::time::sleep(Duration::from_millis(5)).await;
            remember(&state, SOURCE, SECOND).await;
            tokio::time::sleep(Duration::from_millis(5)).await;
            // The first is cared for, so its last activity is later than its
            // making: the two dates of a memory are both carried.
            let cared = tool(&state, "care", json!({ "graphId": SOURCE, "numbers": [1] })).await;
            assert_eq!(cared["cared"], json!([1]), "{cared}");
            let source_recall = recalled(&state, SOURCE).await;
            assert_eq!(
                source_recall.as_array().unwrap().len(),
                2,
                "{source_recall}"
            );
            assert_ne!(
                source_recall[0]["createdAt"], source_recall[0]["lastActive"],
                "{source_recall:#}"
            );
            let source_statements = statements(&state, SOURCE);
            let source_queue = memory_queue_file(&state, SOURCE).expect("the source's queue");
            let exported = export_archive(&state, SOURCE).await;
            assert_eq!(exported.status, StatusCode::OK, "{}", exported.text());
            let archive = members(&exported.body);
            let n_quads =
                String::from_utf8(member(&archive, "graph.nq").unwrap().to_vec()).unwrap();
            assert!(
                n_quads.contains(FIRST) && n_quads.contains(&format!("{MNEMO}Memory")),
                "the memories are statements of the graph, and travel:\n{n_quads}"
            );
            let manifest = manifest_of(&archive);
            assert!(
                manifest["left_out"]["reserved_graphs"]["projection:memory"]["statements"]
                    .as_u64()
                    .is_some_and(|count| count > 0),
                "the memory projection is left out, counted: {manifest:#}"
            );

            // ── The copy ────────────────────────────────────────────────
            let (status, imported) = import_archive(&state, &exported.body, COPY, None).await;
            assert!(matches!(status, LocalJobStatus::Succeeded), "{imported}");

            // 1. `recall` on the copy answers what it answers on the source:
            // every field of every memory (number, text, block, both dates).
            let copy_recall = recalled(&state, COPY).await;
            assert_eq!(copy_recall, source_recall);
            assert_eq!(imported["memories_restored"], 2, "{imported:#}");
            assert_eq!(manifest["carried"]["memories"], 2, "{manifest:#}");
            let second = tool(&state, "recall", json!({ "graphId": COPY, "number": 2 })).await;
            assert_eq!(second["memories"][0]["content"], SECOND, "{second}");
            assert_memory_rows_are_whole(&state, COPY, &[1, 2]);

            // 2. The backfill files them into the copy's memory projection,
            // which the archive did not carry.
            let projection = |graph: &str| {
                let name = format!("<{}:projection:memory>", crate::rdf::graph_subject(graph));
                statements(&state, graph)
                    .1
                    .iter()
                    .filter(|statement| statement[0] == name)
                    .count()
            };
            assert_eq!(projection(COPY), 0, "the projection is not carried");
            let backfill = tool(
                &state,
                "backfill_memory_projection",
                json!({ "graphId": COPY }),
            )
            .await;
            assert_eq!(
                (&backfill["ok"], &backfill["scanned"], &backfill["ingested"]),
                (&json!(true), &json!(2), &json!(2)),
                "{backfill}"
            );
            assert!(projection(COPY) > 0, "the backfill built the projection");
            let again = tool(
                &state,
                "backfill_memory_projection",
                json!({ "graphId": COPY }),
            )
            .await;
            assert_eq!(
                (&again["ingested"], &again["skippedExisting"]),
                (&json!(0), &json!(2)),
                "{again}"
            );

            // 3. A new memory on the copy is numbered after the ones it was
            // given, has a subject of its own, and all three are recalled.
            remember(&state, COPY, THIRD).await;
            let copy_recall = recalled(&state, COPY).await;
            assert_eq!(
                contents(&copy_recall),
                BTreeSet::from([FIRST.to_string(), SECOND.to_string(), THIRD.to_string()]),
                "{copy_recall:#}"
            );
            assert_eq!(copy_recall[0]["content"], THIRD, "{copy_recall:#}");
            assert_eq!(copy_recall[0]["number"], 3, "{copy_recall:#}");
            assert_memory_rows_are_whole(&state, COPY, &[1, 2, 3]);
            // And one it was given can be cared for there: it comes first.
            tokio::time::sleep(Duration::from_millis(5)).await;
            let cared = tool(&state, "care", json!({ "graphId": COPY, "numbers": [2] })).await;
            assert_eq!(cared["cared"], json!([2]), "{cared}");
            let copy_recall = recalled(&state, COPY).await;
            assert_eq!(copy_recall[0]["content"], SECOND, "{copy_recall:#}");
            assert_memory_rows_are_whole(&state, COPY, &[1, 2, 3]);

            // 4. The source is untouched: its statements, its queue, its
            // recall.
            assert_statements_unchanged(&state, SOURCE, &source_statements);
            assert_eq!(memory_queue_file(&state, SOURCE).unwrap(), source_queue);
            assert_eq!(recalled(&state, SOURCE).await, source_recall);

            // ── The copy of the copy ────────────────────────────────────
            let copy_queue = memory_queue_file(&state, COPY).expect("the copy's queue");
            let exported = export_archive(&state, COPY).await;
            assert_eq!(exported.status, StatusCode::OK, "{}", exported.text());
            // Taken after the export. An export flushes what the graph has
            // pending, as a duplicate does; on this graph, made by an import,
            // that moved the graph record's date, and with it the two
            // statements the store derives from that date. (The source's
            // statements are compared from before its export, above.)
            let copy_statements = statements(&state, COPY);
            let (status, imported) =
                import_archive(&state, &exported.body, COPY_OF_COPY, None).await;
            assert!(matches!(status, LocalJobStatus::Succeeded), "{imported}");
            assert_eq!(recalled(&state, COPY_OF_COPY).await, copy_recall);
            assert_eq!(
                manifest_of(&members(&exported.body))["carried"]["memories"],
                3
            );
            assert_memory_rows_are_whole(&state, COPY_OF_COPY, &[1, 2, 3]);

            // Here the new memory is made before the backfill is run.
            remember(&state, COPY_OF_COPY, FOURTH).await;
            let backfill = tool(
                &state,
                "backfill_memory_projection",
                json!({ "graphId": COPY_OF_COPY }),
            )
            .await;
            // A known limit of the backfill, on any graph: the memory made
            // by `remember` is in the projection already, under a subject
            // made from its sources, and the backfill files the queue's
            // record of it under another. So run after a `remember` it files
            // that memory twice. `recall` reads the queue and has it once
            // (below). The manifest says to run the backfill first.
            assert_eq!(
                (
                    &backfill["ok"],
                    &backfill["scanned"],
                    &backfill["ingested"],
                    &backfill["skippedExisting"]
                ),
                (&json!(true), &json!(4), &json!(4), &json!(0)),
                "{backfill}"
            );
            let last_recall = recalled(&state, COPY_OF_COPY).await;
            assert_eq!(
                contents(&last_recall),
                BTreeSet::from([
                    FIRST.to_string(),
                    SECOND.to_string(),
                    THIRD.to_string(),
                    FOURTH.to_string()
                ]),
                "{last_recall:#}"
            );
            assert_eq!(last_recall[0]["number"], 4, "{last_recall:#}");
            assert_memory_rows_are_whole(&state, COPY_OF_COPY, &[1, 2, 3, 4]);
            // The copy and the source are untouched by the second round.
            assert_statements_unchanged(&state, COPY, &copy_statements);
            assert_eq!(memory_queue_file(&state, COPY).unwrap(), copy_queue);
            assert_eq!(recalled(&state, COPY).await, copy_recall);
            assert_statements_unchanged(&state, SOURCE, &source_statements);
            assert_eq!(recalled(&state, SOURCE).await, source_recall);
        });
    });
}

/// 2B. What of a graph's memories does not travel, and is counted.
///
/// Archived memories (`archive_memories`) are not rows: they leave the
/// queue's live records for its `archives` list, a file under
/// `memory/archives/`, and a document that lists them. That document's
/// content is in its record only (its stored Y.Doc is empty), so an archive
/// has nothing to carry it in: it stays behind too, named with the documents
/// that have no Y.Doc. The manifest counts the archives and their memories.
/// The copy recalls the memories that were live, and numbers its next one
/// after the highest of those.
///
/// The memory of a witness (filed under an observer) is in no queue and no
/// row, only in that witness's projection graph, which is reserved: the
/// manifest counts that graph, and the copy has nothing for the witness to
/// recall.
#[test]
fn archived_and_witnessed_memories_stay_behind_and_are_counted() {
    const WITNESS: &str = "agent-0123456789abcdef";
    const WITNESSED: &str = "Only the keeper saw the hornets in the Bramley.";
    const KEPT: &str = "The Bramley stands in row three.";
    const ARCHIVED: [&str; 2] = [
        "The Egremont Russet keeps until March.",
        "The Worcester Pearmain is first to ripen.",
    ];
    with_gardend("memory-archives", |state, _scratch| {
        crate::app_runtime::async_runtime::block_on(async {
            remember(&state, SOURCE, KEPT).await;
            for memory in ARCHIVED {
                tokio::time::sleep(Duration::from_millis(5)).await;
                remember(&state, SOURCE, memory).await;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
            // The oldest is the most recently active, so it is the one kept.
            tool(&state, "care", json!({ "graphId": SOURCE, "numbers": [1] })).await;
            let archived = tool(
                &state,
                "archive_memories",
                json!({ "graphId": SOURCE, "keep": 1 }),
            )
            .await;
            assert_eq!(archived["archived"], 2, "{archived}");
            let archive_document = archived["archiveDocId"].as_str().unwrap().to_string();
            let witnessed = tool(
                &state,
                "remember",
                json!({ "graphId": SOURCE, "content": WITNESSED, "block_ids": ["b-hornets"],
                    "observer_agent_id": WITNESS }),
            )
            .await;
            assert_eq!(witnessed["ok"], true, "{witnessed}");
            let witness_recall = |graph: &'static str| {
                let state = state.clone();
                async move {
                    tool(
                        &state,
                        "recall",
                        json!({ "graphId": graph, "observer_agent_id": WITNESS }),
                    )
                    .await
                }
            };
            assert!(
                witness_recall(SOURCE).await.to_string().contains(WITNESSED),
                "the witness recalls it on the source"
            );

            let exported = export_archive(&state, SOURCE).await;
            assert_eq!(exported.status, StatusCode::OK, "{}", exported.text());
            let archive = members(&exported.body);
            let manifest = manifest_of(&archive);
            eprintln!(
                "members: {:?}\nmanifest: {manifest:#}",
                member_names(&archive)
            );
            let n_quads =
                String::from_utf8(member(&archive, "graph.nq").unwrap().to_vec()).unwrap();
            for memory in ARCHIVED {
                assert!(
                    !n_quads.contains(&format!("{MNEMO}content> \"{memory}\"")),
                    "an archived memory is not a memory row:\n{n_quads}"
                );
            }

            let (status, imported) = import_archive(&state, &exported.body, COPY, None).await;
            assert!(matches!(status, LocalJobStatus::Succeeded), "{imported}");
            let copy_recall = recalled(&state, COPY).await;
            assert_eq!(contents(&copy_recall), BTreeSet::from([KEPT.to_string()]));
            assert_eq!(copy_recall, recalled(&state, SOURCE).await);
            assert_eq!(manifest["carried"]["memories"], 1, "{manifest:#}");
            assert_eq!(
                manifest["left_out"]["memory_archives"],
                json!({ "archives": 1, "memories": 2 }),
                "{manifest:#}"
            );
            assert_eq!(
                manifest["left_out"]["documents_without_ydoc"],
                json!({ "count": 1, "ids": [archive_document] }),
                "{manifest:#}"
            );
            assert_eq!(manifest["carried"]["documents"], 0, "{manifest:#}");
            assert_eq!(
                member_names(&archive),
                ["manifest.json", "graph.nq", "crdt/workspace.yjs"]
            );
            assert_eq!(manifest["left_out"]["memories_without_statements"], 0);
            let witness_graphs =
                &manifest["left_out"]["reserved_graphs"]["projection:memory:agent"];
            assert_eq!(witness_graphs["graphs"], 1, "{manifest:#}");
            assert!(
                witness_graphs["statements"].as_u64().unwrap() > 0,
                "{manifest:#}"
            );
            assert!(!n_quads.contains(WITNESSED), "{n_quads}");
            let copy_witness = witness_recall(COPY).await;
            assert_eq!(copy_witness["count"], 0, "{copy_witness}");
            // The document that lists the archived memories reads on the
            // source, from its record, and is not in the copy: not as an
            // empty document either.
            let listed = document_text(&state, SOURCE, &archive_document).await;
            for memory in ARCHIVED {
                assert!(listed.to_string().contains(memory), "{listed}");
            }
            assert!(
                !graph_dir(&state, COPY)
                    .join("documents")
                    .join(&archive_document)
                    .exists(),
                "the archive document stays behind"
            );

            // The source would number its next memory 4. The copy was given
            // one memory, number 1, and numbers its next one 2.
            remember(&state, COPY, "The copy has a quince by the gate.").await;
            let copy_recall = recalled(&state, COPY).await;
            assert_eq!(copy_recall[0]["number"], 2, "{copy_recall:#}");
            assert_memory_rows_are_whole(&state, COPY, &[1, 2]);
        });
    });
}

/// A document whose content is in its record and in no Y.Doc is left out of
/// the archive and named in the manifest. An archive carries a document as
/// its Y.Doc, so it would carry this one empty, and the copy would have an
/// empty document where the source reads a full one. The stored Y.Doc of
/// such a document is missing, or is the one nothing was ever written to.
/// The memory archive writes its documents so (a record with the content, an
/// empty stored Y.Doc), and it is that writer that makes the document here.
/// It is left out and not refused because a refusal would leave the caller
/// nothing to do: the document is in no workspace, so it cannot be put in
/// the Trash (the route answers that there is no such document).
#[test]
fn a_document_whose_content_is_in_no_ydoc_is_left_out_and_named() {
    const LEDGER: &str = "ledger-of-windfalls";
    const LINE: &str = "Forty pounds of Bramleys under the east wall.";
    with_gardend("no-ydoc", |state, _scratch| {
        crate::app_runtime::async_runtime::block_on(async {
            tool(
                &state,
                "write_document",
                json!({ "graphId": SOURCE, "documentId": "apple", "title": "Apple",
                    "content": "Rows and trees." }),
            )
            .await;
            crate::geist_memory_archive::write_memory_archive_document(
                &graph_dir(&state, SOURCE),
                SOURCE,
                LEDGER,
                "1798217611084",
                0,
                &[crate::geist_memory_store::LocalMemoryRecord {
                    number: 1,
                    block_id: "memory-1".into(),
                    content: LINE.into(),
                    created_at: "1798217611084".into(),
                    last_active: "1798217611084".into(),
                }],
            )
            .unwrap();
            let read = document_text(&state, SOURCE, LEDGER).await;
            assert!(read.to_string().contains(LINE), "{read}");
            let trashed = request(
                &state,
                "DELETE",
                &format!("/navigation/{SOURCE}/documents/{LEDGER}"),
                Some(MASTER),
                "application/json",
                Vec::new(),
            )
            .await;
            assert_eq!(trashed.status, StatusCode::NOT_FOUND, "{}", trashed.text());

            let exported = export_archive(&state, SOURCE).await;
            assert_eq!(exported.status, StatusCode::OK, "{}", exported.text());
            let archive = members(&exported.body);
            assert_eq!(
                member_names(&archive),
                [
                    "manifest.json",
                    "graph.nq",
                    "crdt/workspace.yjs",
                    "crdt/documents/apple.yjs"
                ],
                "the document is not carried empty"
            );
            let manifest = manifest_of(&archive);
            assert_eq!(
                manifest["left_out"]["documents_without_ydoc"],
                json!({ "count": 1, "ids": [LEDGER] }),
                "{manifest:#}"
            );
            assert_eq!(manifest["document_count"], 1, "{manifest:#}");
            assert_eq!(manifest["carried"]["documents"], 1, "{manifest:#}");
            assert_eq!(exported.header("x-sophia-archive-documents-left-out"), "1");

            let (status, imported) = import_archive(&state, &exported.body, COPY, None).await;
            assert!(matches!(status, LocalJobStatus::Succeeded), "{imported}");
            assert!(
                !graph_dir(&state, COPY)
                    .join("documents")
                    .join(LEDGER)
                    .exists(),
                "the copy has no empty document in its place"
            );
            // The import says which document the archive was made without.
            let warning = format!(
                "The archive was made without 1 document of its graph: {LEDGER}. Their content \
                 was in no Y.Doc there, and an archive carries a document as its Y.Doc. The new \
                 graph does not have them; if its workspace lists one, that page has no document \
                 behind it."
            );
            assert!(
                imported["warnings"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(warning)),
                "{imported:#}"
            );
        });
    });
}

/// `archive` packed again as the exporter packs it (ustar, gzip), each
/// member under the name and with the bytes `edit` gives for it.
fn repacked(
    archive: &[(String, Vec<u8>)],
    edit: impl Fn(&str, &[u8]) -> (String, Vec<u8>),
) -> Vec<u8> {
    let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::default(),
    ));
    for (path, bytes) in archive {
        let (path, bytes) = edit(path, bytes);
        let mut header = tar::Header::new_ustar();
        header.set_path(&path).unwrap();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append(&header, bytes.as_slice()).unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

/// `archive` with its statements replaced.
fn with_statements(archive: &[(String, Vec<u8>)], n_quads: &str) -> Vec<u8> {
    repacked(archive, |path, bytes| {
        let bytes = if path == "graph.nq" {
            n_quads.as_bytes()
        } else {
            bytes
        };
        (path.to_string(), bytes.to_vec())
    })
}

/// The graphs of the profile, by id.
fn graph_ids(state: &Arc<LoopbackState>) -> Vec<String> {
    crate::graph_service::list_graphs(state.app.clone())
        .unwrap()
        .into_iter()
        .map(|graph| graph.graph_id)
        .collect()
}

/// A `graph.importArchive` operation as the import route queues it, under an
/// id the test knows, so that one attempt of it can be made to fail and the
/// next be made by hand.
fn import_operation(
    operation_id: &str,
    new_graph_id: &str,
    archive: &[u8],
) -> crate::crdt_queue::CrdtOperation {
    use base64::Engine;
    crate::crdt_queue::CrdtOperation {
        operation_id: operation_id.to_string(),
        kind: "graph.importArchive".to_string(),
        graph_id: new_graph_id.to_string(),
        document_id: None,
        payload: json!({
            "newGraphId": new_graph_id,
            "tarGzBase64": base64::engine::general_purpose::STANDARD.encode(archive),
        }),
        enqueue_timestamp: crate::clock::epoch_millis().to_string(),
        trace_context: Default::default(),
    }
}

/// One attempt at an operation, as the queue's drainer makes it: under the
/// graph's lease, through the executor.
async fn attempt(
    state: &Arc<LoopbackState>,
    operation: &crate::crdt_queue::CrdtOperation,
) -> Result<Value, crate::crdt_engine::executor::ApplyOperationError> {
    crate::crdt_engine::executor::apply_operation_classified(&state.app, operation).await
}

/// An attempt at an import that fails after the new graph is made, as a
/// step to try again: before its first document is written.
async fn attempt_that_stops_before_the_documents(
    state: &Arc<LoopbackState>,
    operation: &crate::crdt_queue::CrdtOperation,
) {
    use crate::crdt_engine::executor::ApplyOperationError;
    use crate::crdt_engine::import_archive_ops::{
        fail_next_archive_step_for_test, ArchiveFailurePoint,
    };
    fail_next_archive_step_for_test(
        operation.operation_id.clone(),
        ArchiveFailurePoint::BeforeDocument,
    );
    match attempt(state, operation).await {
        Err(ApplyOperationError::RetryableAfterHotCommit(error)) => {
            assert!(error.contains("injected"), "{error}")
        }
        other => panic!("the first attempt was to fail as a step to try again: {other:?}"),
    }
    assert!(
        graph_ids(state).contains(&operation.graph_id),
        "the first attempt made the graph"
    );
}

/// M2. A second attempt at an import keeps what the new graph was told in
/// between. The graph can be seen from the moment it is made, and no lease
/// is held between two attempts: `remember` and `care` reach it. The queue
/// is made as soon as the graph is, so a memory remembered there is numbered
/// after the archive's; and a row is loaded only while the queue holds its
/// record as the archive gave it, so the memory cared for in between keeps
/// its one date of last activity.
#[test]
fn a_second_attempt_at_an_import_keeps_what_the_new_graph_remembered_since() {
    const MEMORIES: [&str; 3] = [
        "The Bramley stands in row three.",
        "The Egremont Russet keeps until March.",
        "The Worcester Pearmain is first to ripen.",
    ];
    const NEW: &str = "The copy has a quince by the gate.";
    with_gardend("memory-retry", |state, _scratch| {
        crate::app_runtime::async_runtime::block_on(async {
            tool(
                &state,
                "write_document",
                json!({ "graphId": SOURCE, "documentId": "apple", "title": "Apple",
                    "content": "Rows and trees." }),
            )
            .await;
            for memory in MEMORIES {
                remember(&state, SOURCE, memory).await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let source_recall = recalled(&state, SOURCE).await;
            let exported = export_archive(&state, SOURCE).await;
            assert_eq!(exported.status, StatusCode::OK, "{}", exported.text());

            let operation = import_operation("archive-import-retry-1224", COPY, &exported.body);
            attempt_that_stops_before_the_documents(&state, &operation).await;

            // Between the attempts, in the new graph: one of the archive's
            // memories is cared for, and a new one is made.
            tokio::time::sleep(Duration::from_millis(5)).await;
            let cared = tool(&state, "care", json!({ "graphId": COPY, "numbers": [2] })).await;
            let made = remember(&state, COPY, NEW).await;
            eprintln!(
                "between the attempts: care {cared}; remember {made}; the copy's queue: {}",
                memory_queue_file(&state, COPY)
                    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                    .unwrap_or_else(|| "none".into())
            );

            let imported = attempt(&state, &operation)
                .await
                .unwrap_or_else(|error| panic!("the second attempt: {error:?}"));
            let recall = recalled(&state, COPY).await;
            eprintln!(
                "the second attempt: memories_restored {}, warnings {}
recall on the copy:                  {recall:#}
memory rows of the copy: {:#?}",
                imported["memories_restored"],
                imported["warnings"],
                memory_rows(&state, COPY)
            );
            assert_eq!(
                contents(&recall),
                MEMORIES
                    .iter()
                    .chain([&NEW])
                    .map(|memory| memory.to_string())
                    .collect::<BTreeSet<_>>(),
                "the copy recalls the archive's memories and the one made in between"
            );
            assert_eq!(imported["memories_restored"], 3, "{imported:#}");
            assert_eq!(cared["cared"], json!([2]), "{cared}");
            assert_memory_rows_are_whole(&state, COPY, &[1, 2, 3, 4]);
            let by_number = |memories: &Value, number: u64| {
                memories
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|memory| memory["number"] == number)
                    .unwrap_or_else(|| panic!("memory {number}: {memories:#}"))
                    .clone()
            };
            assert_eq!(by_number(&recall, 4)["content"], NEW, "{recall:#}");
            // The care made in between stands: the second attempt did not
            // put the archive's date back, nor a second date beside it.
            assert_ne!(
                by_number(&recall, 2)["lastActive"],
                by_number(&source_recall, 2)["lastActive"],
                "{recall:#}"
            );
            for number in [1, 3] {
                assert_eq!(
                    by_number(&recall, number),
                    by_number(&source_recall, number)
                );
            }
            assert!(
                !imported["warnings"].to_string().contains("not restored"),
                "{imported:#}"
            );

            // A third attempt is a replay of the finished import: nothing
            // is written again.
            let queue = memory_queue_file(&state, COPY);
            let replayed = attempt(&state, &operation).await.unwrap();
            assert_eq!(replayed["replayed"], true, "{replayed:#}");
            assert_eq!(replayed["memories_restored"], 3, "{replayed:#}");
            assert_eq!(memory_queue_file(&state, COPY), queue);
            assert_eq!(recalled(&state, COPY).await, recall);
        });
    });
}

/// M2. The import says how many of the archive's memories the new graph's
/// queue really holds, and names the rest. Here two of three are archived in
/// the new graph between two attempts (`archive_memories` moves them out of
/// the queue). The second attempt does not bring them back, does not load
/// their rows, and does not report them restored.
#[test]
fn memories_the_new_graphs_queue_no_longer_holds_are_named_and_not_loaded() {
    const MEMORIES: [&str; 3] = [
        "The Bramley stands in row three.",
        "The Egremont Russet keeps until March.",
        "The Worcester Pearmain is first to ripen.",
    ];
    const NEW: &str = "The copy has a quince by the gate.";
    with_gardend("memory-queue-changed", |state, _scratch| {
        crate::app_runtime::async_runtime::block_on(async {
            tool(
                &state,
                "write_document",
                json!({ "graphId": SOURCE, "documentId": "apple", "title": "Apple",
                    "content": "Rows and trees." }),
            )
            .await;
            for memory in MEMORIES {
                remember(&state, SOURCE, memory).await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            // The oldest is the most recently active: the one a keep of one
            // keeps.
            tool(&state, "care", json!({ "graphId": SOURCE, "numbers": [1] })).await;
            let exported = export_archive(&state, SOURCE).await;
            assert_eq!(exported.status, StatusCode::OK, "{}", exported.text());

            let operation = import_operation("archive-import-changed-1224", COPY, &exported.body);
            attempt_that_stops_before_the_documents(&state, &operation).await;

            let archived = tool(
                &state,
                "archive_memories",
                json!({ "graphId": COPY, "keep": 1 }),
            )
            .await;
            tokio::time::sleep(Duration::from_millis(5)).await;
            let made = remember(&state, COPY, NEW).await;
            eprintln!("between the attempts: archive_memories {archived}; remember {made}");

            let imported = attempt(&state, &operation)
                .await
                .unwrap_or_else(|error| panic!("the second attempt: {error:?}"));
            let recall = recalled(&state, COPY).await;
            eprintln!(
                "the second attempt: memories_restored {}, warnings {:#}
recall on the copy:                  {recall:#}
memory rows of the copy: {:#?}",
                imported["memories_restored"],
                imported["warnings"],
                memory_rows(&state, COPY)
            );
            assert_eq!(
                contents(&recall),
                BTreeSet::from([MEMORIES[0].to_string(), NEW.to_string()]),
                "{recall:#}"
            );
            assert_eq!(archived["archived"], 2, "{archived}");
            assert_eq!(imported["memories_restored"], 1, "{imported:#}");
            let warnings = imported["warnings"].as_array().unwrap();
            assert!(
                warnings.iter().any(|warning| {
                    let warning = warning.as_str().unwrap();
                    warning.starts_with("2 of the archive's 3 memories were not restored")
                        && warning.contains("number 2, 3.")
                }),
                "the two the queue no longer holds are named: {warnings:#?}"
            );
            assert_memory_rows_are_whole(&state, COPY, &[1, 4]);
        });
    });
}

/// M2. A queue that is there when the import reaches it is left as it is,
/// and the import says so. The new graph can be seen as soon as it is made;
/// here a memory is remembered in it before the import has made its queue
/// (the attempt is stopped between the two, where the gap is). The import
/// then finds a queue that holds another memory under number 1: it does not
/// write over it, loads none of the archive's memory rows beside it, reports
/// none restored, and names the three.
#[test]
fn a_queue_made_before_the_imports_is_left_as_it_is_and_the_archives_memories_are_named() {
    use crate::crdt_engine::executor::ApplyOperationError;
    use crate::crdt_engine::import_archive_ops::{
        fail_next_archive_step_for_test, ArchiveFailurePoint,
    };
    const NEW: &str = "The copy has a quince by the gate.";
    with_gardend("memory-queue-first", |state, _scratch| {
        crate::app_runtime::async_runtime::block_on(async {
            for memory in [
                "The Bramley stands in row three.",
                "The Egremont Russet keeps until March.",
                "The Worcester Pearmain is first to ripen.",
            ] {
                remember(&state, SOURCE, memory).await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let exported = export_archive(&state, SOURCE).await;
            assert_eq!(exported.status, StatusCode::OK, "{}", exported.text());

            let operation = import_operation("archive-import-queue-1224", COPY, &exported.body);
            fail_next_archive_step_for_test(
                operation.operation_id.clone(),
                ArchiveFailurePoint::BeforeMemoryQueue,
            );
            let stopped = attempt(&state, &operation).await;
            assert!(
                matches!(&stopped, Err(ApplyOperationError::RetryableAfterHotCommit(error)) if error.contains("injected")),
                "{stopped:?}"
            );
            assert!(graph_ids(&state).contains(&COPY.to_string()));
            assert_eq!(memory_queue_file(&state, COPY), None, "no queue yet");
            remember(&state, COPY, NEW).await;
            let queue = memory_queue_file(&state, COPY).expect("the queue remember made");

            let imported = attempt(&state, &operation)
                .await
                .unwrap_or_else(|error| panic!("the second attempt: {error:?}"));
            assert_eq!(imported["memories_restored"], 0, "{imported:#}");
            assert_eq!(imported["memories_note"], Value::Null, "{imported:#}");
            let warnings = imported["warnings"].as_array().unwrap();
            assert!(
                warnings
                    .iter()
                    .any(|warning| warning.as_str().unwrap().starts_with(
                        "3 of the archive's 3 memories were not restored: number 1, 2, 3."
                    )),
                "{warnings:#?}"
            );
            assert_eq!(memory_queue_file(&state, COPY).unwrap(), queue);
            let recall = recalled(&state, COPY).await;
            assert_eq!(contents(&recall), BTreeSet::from([NEW.to_string()]));
            assert_eq!(recall[0]["number"], 1, "{recall:#}");
            assert_memory_rows_are_whole(&state, COPY, &[1]);
        });
    });
}

/// M3 and S6. A memory row numbered past the bound gives no memory, beside
/// memory 1, which is restored and stays what it was. The row's statements
/// are loaded, saying the new graph's id, and the import says they will not
/// last: the next `remember` on the copy deletes them. The new memory there
/// is number 2.
#[test]
fn a_memory_row_numbered_past_the_bound_is_not_a_memory_and_does_not_last() {
    const FIRST: &str = "The Bramley stands in row three.";
    const NEW: &str = "The copy has a quince by the gate.";
    const TOP: &str = "18446744073709551615";
    with_gardend("memory-number-bound", |state, _scratch| {
        crate::app_runtime::async_runtime::block_on(async {
            remember(&state, SOURCE, FIRST).await;
            let exported = export_archive(&state, SOURCE).await;
            assert_eq!(exported.status, StatusCode::OK, "{}", exported.text());
            let archive = members(&exported.body);
            let n_quads =
                String::from_utf8(member(&archive, "graph.nq").unwrap().to_vec()).unwrap();
            let subject = format!("urn:mnemosyne:user:default:graph:{SOURCE}:memory:{TOP}");
            let row = format!(
                "<{subject}> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <{MNEMO}Memory> .\n\
                 <{subject}> <{MNEMO}graphId> \"{SOURCE}\" .\n\
                 <{subject}> <{MNEMO}memoryNumber> \"{TOP}\"^^<http://www.w3.org/2001/XMLSchema#integer> .\n\
                 <{subject}> <{MNEMO}blockId> \"memory-{TOP}\" .\n\
                 <{subject}> <{MNEMO}content> \"At the top of the count.\" .\n\
                 <{subject}> <http://purl.org/dc/terms/created> \"1798217611084\" .\n\
                 <{subject}> <{MNEMO}lastActiveAt> \"1798217611084\" .\n"
            );
            let (status, imported) = import_archive(
                &state,
                &with_statements(&archive, &format!("{n_quads}{row}")),
                COPY,
                None,
            )
            .await;
            assert!(matches!(status, LocalJobStatus::Succeeded), "{imported}");
            assert_eq!(imported["memories_restored"], 1, "{imported:#}");
            assert_eq!(
                imported["memories_note"],
                "1 memory of this graph came from the imported file: recall returns what the \
                 file's author wrote, as the graph's own.",
                "{imported:#}"
            );
            let copy_subject = format!("<{}:memory:{TOP}>", crate::rdf::graph_subject(COPY));
            let warnings: Vec<&str> = imported["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_str)
                .filter(|warning| warning.contains("gave no memory"))
                .collect();
            assert_eq!(
                warnings,
                [
                    format!(
                        "memory row <{subject}> gave no memory: its mnemo:memoryNumber \"{TOP}\" \
                         is not a number from 1 to 9007199254740991"
                    )
                    .as_str(),
                    "1 memory row of the archive gave no memory. Their statements are in the new \
                     graph and say its id, so they will not last: the next remember, care or \
                     archive_memories there deletes them, as it deletes every memory row its \
                     queue does not hold.",
                ]
            );
            // As the warning says: the row is in the copy, saying its id.
            let rows = memory_rows(&state, COPY);
            assert_eq!(
                rows[&copy_subject][&format!("<{MNEMO}graphId>")],
                BTreeSet::from([format!("\"{COPY}\"")]),
                "{rows:#?}"
            );
            let before = recalled(&state, COPY).await;
            assert_eq!(contents(&before), BTreeSet::from([FIRST.to_string()]));

            remember(&state, COPY, NEW).await;
            let recall = recalled(&state, COPY).await;
            assert_eq!(recall[0]["number"], 2, "{recall:#}");
            assert_eq!(recall[0]["content"], NEW, "{recall:#}");
            assert_eq!(recall[1], before[0], "memory 1 is what it was: {recall:#}");
            // And as it says: the row did not last.
            assert_memory_rows_are_whole(&state, COPY, &[1, 2]);
        });
    });
}

/// N1. A second attempt at an import does not wait for the memory write
/// gate when the new graph's queue is there: it has nothing to write to it.
/// Here the gate is held for the whole of the second attempt, as a
/// `remember` holds it while its folder operation waits in the queue behind
/// the import. The attempt finishes with the gate still held.
#[test]
fn a_second_attempt_at_an_import_does_not_wait_for_the_memory_write_gate() {
    with_gardend("memory-gate-held", |state, _scratch| {
        crate::app_runtime::async_runtime::block_on(async {
            for memory in [
                "The Bramley stands in row three.",
                "The Egremont Russet keeps until March.",
            ] {
                remember(&state, SOURCE, memory).await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let exported = export_archive(&state, SOURCE).await;
            assert_eq!(exported.status, StatusCode::OK, "{}", exported.text());

            // The first attempt makes the graph and its queue, and fails as
            // a step to try again before it writes the workspace.
            let operation = import_operation("archive-import-gate-1224", COPY, &exported.body);
            crate::crdt_engine::import_archive_ops::fail_next_archive_step_for_test(
                operation.operation_id.clone(),
                crate::crdt_engine::import_archive_ops::ArchiveFailurePoint::BeforeWorkspace,
            );
            let stopped = attempt(&state, &operation).await;
            assert!(
                matches!(
                    &stopped,
                    Err(crate::crdt_engine::executor::ApplyOperationError::RetryableAfterHotCommit(error))
                        if error.contains("injected")
                ),
                "{stopped:?}"
            );
            let queue = memory_queue_file(&state, COPY).expect("the first attempt made the queue");

            let held = crate::emporium::write_gate::acquire_write_gate(COPY).await;
            let started = std::time::Instant::now();
            let imported =
                tokio::time::timeout(Duration::from_secs(20), attempt(&state, &operation))
                    .await
                    .expect("the second attempt waited for the memory write gate")
                    .unwrap_or_else(|error| panic!("the second attempt: {error:?}"));
            eprintln!(
                "the second attempt, with the gate held, took {:?}",
                started.elapsed()
            );
            drop(held);

            assert_eq!(imported["memories_restored"], 2, "{imported:#}");
            assert_eq!(memory_queue_file(&state, COPY).unwrap(), queue);
            assert_eq!(recalled(&state, COPY).await, recalled(&state, SOURCE).await);
            assert_memory_rows_are_whole(&state, COPY, &[1, 2]);
        });
    });
}

/// Wait, a little at a time, until `holds`; panic after fifteen seconds.
async fn wait_until(what: &str, mut holds: impl FnMut() -> bool) {
    let started = std::time::Instant::now();
    while !holds() {
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "waited fifteen seconds for {what}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// N1, as it happens: an import that is being tried again, and a `remember`
/// in its new graph, do not wait for each other. Through the engine's own
/// queue and drainer (the import is queued as the import route queues it).
///
/// The import's attempts fail after the graph and its queue are made and
/// before its workspace is written, and are tried again. A `remember` in
/// the new graph then holds the memory write gate and, finding no `memory`
/// folder, queues the making of one: that operation is behind the import
/// in the queue and waits there, with the gate held. When the import's
/// next attempt can go on, it must not want the gate.
#[test]
fn an_import_being_tried_again_and_a_remember_in_its_graph_do_not_wait_for_each_other() {
    use crate::crdt_engine::import_archive_ops::{
        clear_archive_step_failure_for_test, fail_archive_step_until_cleared_for_test,
        ArchiveFailurePoint,
    };
    use base64::Engine;
    const NEW: &str = "The copy has a quince by the gate.";
    const OPERATION: &str = "archive-import-interleaved-1224";
    with_gardend("memory-gate-interleaved", |state, _scratch| {
        crate::app_runtime::async_runtime::block_on(async {
            for memory in [
                "The Bramley stands in row three.",
                "The Egremont Russet keeps until March.",
                "The Worcester Pearmain is first to ripen.",
            ] {
                remember(&state, SOURCE, memory).await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let exported = export_archive(&state, SOURCE).await;
            assert_eq!(exported.status, StatusCode::OK, "{}", exported.text());

            fail_archive_step_until_cleared_for_test(
                OPERATION,
                ArchiveFailurePoint::BeforeWorkspace,
            );
            let seen = std::cell::RefCell::new(Vec::<String>::new());
            let folder_is_queued = || {
                let pending =
                    crate::crdt_operation_journal::recover_pending_crdt_operations(&state.app)
                        .unwrap();
                let kinds: Vec<String> = pending
                    .iter()
                    .map(|operation| format!("{} in {}", operation.kind, operation.graph_id))
                    .collect();
                if *seen.borrow() != kinds {
                    eprintln!("pending operations: {kinds:?}");
                    *seen.borrow_mut() = kinds;
                }
                pending.iter().any(|operation| {
                    operation.graph_id == COPY && operation.kind == "workspace.createFolder"
                })
            };
            let started = std::time::Instant::now();
            let import = async {
                let imported = tokio::time::timeout(
                    Duration::from_secs(25),
                    crate::crdt_queue::enqueue_crdt_operation(
                        state.app.clone(),
                        crate::crdt_operation_types::EnqueueCrdtOperationInput {
                            kind: "graph.importArchive".to_string(),
                            graph_id: COPY.to_string(),
                            document_id: None,
                            payload: json!({
                                "operationId": OPERATION,
                                "newGraphId": COPY,
                                "tarGzBase64": base64::engine::general_purpose::STANDARD
                                    .encode(&exported.body),
                            }),
                        },
                    ),
                )
                .await;
                (imported, started.elapsed())
            };
            let remembering = async {
                wait_until("the import to make the new graph's queue", || {
                    crate::graph_paths::existing_graph_dir(&state.app, COPY)
                        .is_ok_and(|dir| dir.join("memory/memory-queue.json").is_file())
                })
                .await;
                eprintln!("the queue is there at {:?}; remember", started.elapsed());
                let remembered = tokio::time::timeout(
                    Duration::from_secs(25),
                    tool(
                        &state,
                        "remember",
                        json!({ "graphId": COPY, "content": NEW, "block_ids": ["b-row-three"] }),
                    ),
                )
                .await;
                (remembered, started.elapsed())
            };
            let release = async {
                // If it never is, the remember has not been given the
                // graph's lease: an attempt of the import holds it while it
                // waits for the gate the remember holds.
                wait_until(
                    "the remember's folder to be queued behind the import (the remember holds \
                     the gate and has not been given the graph's lease)",
                    || folder_is_queued(),
                )
                .await;
                // The remember holds the gate while its folder waits.
                assert!(
                    tokio::time::timeout(
                        Duration::from_millis(50),
                        crate::emporium::write_gate::acquire_write_gate(COPY),
                    )
                    .await
                    .is_err(),
                    "the remember holds the memory write gate"
                );
                clear_archive_step_failure_for_test();
                started.elapsed()
            };
            let ((imported, import_done), (remembered, remember_done), released) =
                tokio::join!(import, remembering, release);
            clear_archive_step_failure_for_test();
            eprintln!(
                "the import could go on at {released:?}; it ended at {import_done:?}, the \
                 remember at {remember_done:?}\nimport: {imported:?}\nremember: {remembered:?}"
            );
            let imported = imported
                .expect("the import waited for the remember")
                .unwrap_or_else(|error| panic!("the import: {error}"));
            let remembered = remembered.expect("the remember waited for the import");
            assert_eq!(remembered["ok"], true, "{remembered}");
            assert_eq!(imported["memories_restored"], 3, "{imported:#}");
            assert!(
                import_done < remember_done,
                "the folder was behind the import"
            );

            let recall = recalled(&state, COPY).await;
            assert_eq!(recall.as_array().unwrap().len(), 4, "{recall:#}");
            assert_eq!(recall[0]["number"], 4, "{recall:#}");
            assert_eq!(recall[0]["content"], NEW, "{recall:#}");
            assert_memory_rows_are_whole(&state, COPY, &[1, 2, 3, 4]);
        });
    });
}

/// N1, what the fix rests on: on a first attempt the import takes the gate
/// before it makes the graph, so whoever holds the gate then holds it for a
/// graph that is not there. A `remember` there fails in its survey, with
/// the gate held, before it queues anything: it cannot be waiting for the
/// import.
#[test]
fn a_remember_in_a_graph_that_is_not_there_fails_before_it_queues_anything() {
    const NOWHERE: &str = "no-such-graph-1224";
    with_gardend("memory-gate-no-graph", |state, _scratch| {
        crate::app_runtime::async_runtime::block_on(async {
            let record = crate::geist_memory_service::build_remember_record(&json!({
                "content": "The copy has a quince by the gate.",
                "block_ids": ["b-row-three"],
            }))
            .expect("a memory record");
            let started = std::time::Instant::now();
            let refused =
                crate::geist_memory_service::ingest_memory_record(&state.app, NOWHERE, record)
                    .await;
            eprintln!(
                "remember in {NOWHERE}, after {:?}: {refused:?}",
                started.elapsed()
            );
            assert!(refused.is_err(), "{refused:?}");
            assert!(
                !crate::crdt_operation_journal::recover_pending_crdt_operations(&state.app)
                    .unwrap()
                    .iter()
                    .any(|operation| operation.graph_id == NOWHERE),
                "nothing was queued for the graph"
            );
            assert!(!graph_ids(&state).contains(&NOWHERE.to_string()));
            assert!(
                tokio::time::timeout(
                    Duration::from_secs(1),
                    crate::emporium::write_gate::acquire_write_gate(NOWHERE),
                )
                .await
                .is_ok(),
                "the gate is free again"
            );
        });
    });
}

/// S7. A refusal that comes from the archive alone is terminal on a second
/// attempt too. The graph is there from a first attempt that failed as a
/// step to try again; the archive's statements are then ones the new graph
/// cannot hold. Tried again the refusal would be the same, every time.
#[test]
fn a_refusal_known_from_the_archive_is_terminal_when_the_graph_is_already_there() {
    use crate::crdt_engine::executor::ApplyOperationError;
    with_gardend("refusal-terminal", |state, scratch| {
        crate::app_runtime::async_runtime::block_on(async {
            plant(&state, &scratch).await;
            let exported = export_archive(&state, SOURCE).await;
            assert_eq!(exported.status, StatusCode::OK, "{}", exported.text());
            let archive = members(&exported.body);
            let n_quads =
                String::from_utf8(member(&archive, "graph.nq").unwrap().to_vec()).unwrap();
            const OPERATION: &str = "archive-import-refused-1224";
            attempt_that_stops_before_the_documents(
                &state,
                &import_operation(OPERATION, COPY, &exported.body),
            )
            .await;

            let reserved = format!(
                "{n_quads}<urn:example:s> <urn:example:p> \"o\" \
                 <urn:mnemosyne:user:default:graph:{SOURCE}:projection:memory> .\n"
            );
            let refused = attempt(
                &state,
                &import_operation(OPERATION, COPY, &with_statements(&archive, &reserved)),
            )
            .await;
            assert!(
                matches!(&refused, Err(ApplyOperationError::Terminal(error)) if error.contains("reserved")),
                "{refused:?}"
            );
            let bad_id = repacked(&archive, |path, bytes| {
                (
                    path.replace("crdt/documents/apple.yjs", "crdt/documents/a b.yjs"),
                    bytes.to_vec(),
                )
            });
            let refused = attempt(&state, &import_operation(OPERATION, COPY, &bad_id)).await;
            assert!(
                matches!(&refused, Err(ApplyOperationError::Terminal(error)) if error.contains("a b")),
                "{refused:?}"
            );
        });
    });
}

/// S1. An archive whose documents cannot be loaded is refused before the new
/// graph is made, like one whose statements cannot: a member that names a
/// document by something that is not a document id, a document that is not
/// a Y.Doc, a workspace that is not one. Each is known from the archive
/// alone. Nothing is left under the id that was asked for.
#[test]
fn an_archive_whose_documents_cannot_be_loaded_leaves_no_graph_behind() {
    with_gardend("refused-documents", |state, scratch| {
        crate::app_runtime::async_runtime::block_on(async {
            plant(&state, &scratch).await;
            let exported = export_archive(&state, SOURCE).await;
            assert_eq!(exported.status, StatusCode::OK, "{}", exported.text());
            let archive = members(&exported.body);
            assert!(member(&archive, "crdt/documents/apple.yjs").is_some());
            let graphs_dir = graph_dir(&state, SOURCE).parent().unwrap().to_path_buf();

            let bad_id = repacked(&archive, |path, bytes| {
                (
                    path.replace("crdt/documents/apple.yjs", "crdt/documents/a b.yjs"),
                    bytes.to_vec(),
                )
            });
            let with_bytes = |name: &'static str, new: &'static [u8]| {
                repacked(&archive, |path, bytes| {
                    let bytes = if path == name { new } else { bytes };
                    (path.to_string(), bytes.to_vec())
                })
            };
            for (what, altered, says) in [
                ("a document id that is not one", bad_id, "\"a b\""),
                (
                    "a document that is not a Y.Doc",
                    with_bytes("crdt/documents/quince.yjs", b"not a y.doc at all"),
                    "document quince",
                ),
                (
                    "a workspace that is not a Y.Doc",
                    with_bytes("crdt/workspace.yjs", b"\xff\xff\xff\xff"),
                    "workspace",
                ),
            ] {
                let started = std::time::Instant::now();
                let (status, result) = import_archive(&state, &altered, COPY, None).await;
                eprintln!(
                    "{what}: {status:?} after {:?}: {}",
                    started.elapsed(),
                    result["error"]
                );
                assert!(matches!(status, LocalJobStatus::Failed), "{what}: {result}");
                assert_eq!(graph_ids(&state), [SOURCE], "{what}: no graph was made");
                assert!(
                    !graphs_dir.join(COPY).exists(),
                    "{what}: nothing is left under the id"
                );
                let error = result["error"].as_str().unwrap_or_default();
                assert!(
                    error.contains(says) && error.ends_with("Nothing was imported."),
                    "{what}: the refusal says why: {result}"
                );
            }

            // The id is free: the archive as it was exported imports under it.
            let (status, imported) = import_archive(&state, &exported.body, COPY, None).await;
            assert!(matches!(status, LocalJobStatus::Succeeded), "{imported}");
            assert_eq!(graph_ids(&state), [COPY, SOURCE]);
        });
    });
}

/// A document saved as a file: a record with its text, and no Y.Doc written.
/// The seed of the duplicate tests makes one the same way. `listed` makes it
/// through the workspace first (the `create_document` tool), so that the
/// workspace lists it and it can be renamed there.
async fn save_file_only_document(
    state: &Arc<LoopbackState>,
    document_id: &str,
    body: &str,
    listed: bool,
) {
    const TITLE: &str = "Windfall ledger";
    if listed {
        tool(
            state,
            "create_document",
            json!({ "graphId": SOURCE, "documentId": document_id, "title": TITLE }),
        )
        .await;
    }
    let app = state.app.clone();
    let (document_id, body) = (document_id.to_string(), body.to_string());
    crate::app_runtime::async_runtime::spawn_blocking(move || {
        if !listed {
            crate::document_service::create_document(
                app.clone(),
                serde_json::from_value(json!({ "graphId": SOURCE, "title": TITLE,
                    "documentId": document_id }))
                .unwrap(),
            )
            .expect("create the document");
        }
        if !body.is_empty() {
            crate::document_persistence_service::save_document(
                app,
                serde_json::from_value(json!({ "graphId": SOURCE, "documentId": document_id,
                    "title": TITLE, "body": body }))
                .unwrap(),
            )
            .expect("save the document as a file");
        }
    })
    .await
    .unwrap();
}

/// What a document's record and stored Y.Doc say of where its content is.
fn where_the_content_is(state: &Arc<LoopbackState>, graph: &str, document_id: &str) -> String {
    let dir = graph_dir(state, graph);
    let stored = std::fs::read(crate::ydoc_paths::document_ydoc_state_path(
        &dir,
        document_id,
    ));
    let record: Value = serde_json::from_slice(
        &std::fs::read(
            dir.join("documents")
                .join(document_id)
                .join("document.json"),
        )
        .unwrap(),
    )
    .unwrap();
    format!(
        "{graph}/{document_id}: stored Y.Doc {:?}; record inline Y.Doc {:?}, body {:?}, \
         tiptapXml {:?}, blocks {}, tree {}",
        stored.as_ref().map(Vec::len).map_err(|error| error.kind()),
        record["ydocUpdateBase64"],
        record["body"],
        record["tiptapXml"],
        record["blocks"].as_array().map_or(0, Vec::len),
        record["tree"]
    )
}

/// M1. A document saved as a file and then renamed is left out and named,
/// like one that was never renamed. Its content is in its record and in no
/// Y.Doc. The rename saves the record back with the Y.Doc a read gave it,
/// the empty one, so its inline Y.Doc field is no longer the empty string:
/// asked of that string, the export took the document for one with a Y.Doc
/// and wrote it into the archive empty, unnamed.
#[test]
fn a_document_saved_as_a_file_and_renamed_is_left_out_and_named() {
    const LEDGER: &str = "windfalls";
    const LINE: &str = "Forty pounds of Bramleys under the east wall.";
    with_gardend("file-only-renamed", |state, _scratch| {
        crate::app_runtime::async_runtime::block_on(async {
            tool(
                &state,
                "write_document",
                json!({ "graphId": SOURCE, "documentId": "apple", "title": "Apple",
                    "content": "Rows and trees." }),
            )
            .await;
            save_file_only_document(&state, LEDGER, LINE, true).await;
            eprintln!("saved: {}", where_the_content_is(&state, SOURCE, LEDGER));
            let renamed = tool(
                &state,
                "rename",
                json!({ "graphId": SOURCE, "entity_type": "document", "entity_id": LEDGER,
                    "new_name": "Windfalls, counted" }),
            )
            .await;
            assert_eq!(renamed["success"], true, "{renamed}");
            eprintln!("renamed: {}", where_the_content_is(&state, SOURCE, LEDGER));
            let read = document_text(&state, SOURCE, LEDGER).await;
            assert!(read.to_string().contains(LINE), "{read}");
            assert!(read.to_string().contains("Windfalls, counted"), "{read}");

            let exported = export_archive(&state, SOURCE).await;
            assert_eq!(exported.status, StatusCode::OK, "{}", exported.text());
            let archive = members(&exported.body);
            if let Some(carried) = member(&archive, &format!("crdt/documents/{LEDGER}.yjs")) {
                panic!(
                    "the document is in the archive, as {} bytes that read {:?}; the source \
                     reads {LINE:?}",
                    carried.len(),
                    ydoc_text(carried)
                );
            }
            let manifest = manifest_of(&archive);
            assert_eq!(
                manifest["left_out"]["documents_without_ydoc"],
                json!({ "count": 1, "ids": [LEDGER] }),
                "{manifest:#}"
            );
            assert_eq!(manifest["document_count"], 1, "{manifest:#}");
            assert_eq!(
                exported.header("x-sophia-archive-documents-left-out"),
                "1",
                "the response says a document was left out"
            );

            // S2. The person who imports is told, by name.
            let (status, imported) = import_archive(&state, &exported.body, COPY, None).await;
            assert!(matches!(status, LocalJobStatus::Succeeded), "{imported}");
            let warnings = imported["warnings"].as_array().unwrap();
            assert!(
                warnings.iter().any(|warning| {
                    let warning = warning.as_str().unwrap();
                    warning.starts_with("The archive was made without 1 document of its graph: ")
                        && warning.contains(LEDGER)
                }),
                "{warnings:#?}"
            );
            // The source reads it as before.
            let read = document_text(&state, SOURCE, LEDGER).await;
            assert!(read.to_string().contains(LINE), "{read}");
        });
    });
}

/// M1, the other side. An empty page is carried, through two rounds. A page
/// nobody wrote in has an empty stored Y.Doc too, and on a copy its record
/// has an inline Y.Doc (the empty one) and a tree (an empty root). It has no
/// content anywhere, so it is not a document whose content is in no Y.Doc:
/// it travels as the empty page it is, and is not named as left out.
#[test]
fn an_empty_page_is_carried_through_two_rounds() {
    const BLANK: &str = "blank-page";
    const COPY_OF_COPY: &str = "copse-1224";
    with_gardend("empty-page", |state, _scratch| {
        crate::app_runtime::async_runtime::block_on(async {
            save_file_only_document(&state, BLANK, "", false).await;
            let mut graph = SOURCE;
            for copy in [COPY, COPY_OF_COPY] {
                eprintln!("{}", where_the_content_is(&state, graph, BLANK));
                let exported = export_archive(&state, graph).await;
                assert_eq!(exported.status, StatusCode::OK, "{}", exported.text());
                let archive = members(&exported.body);
                let manifest = manifest_of(&archive);
                assert_eq!(
                    manifest["left_out"]["documents_without_ydoc"],
                    json!({ "count": 0, "ids": [] }),
                    "{graph}: {manifest:#}"
                );
                let carried = member(&archive, &format!("crdt/documents/{BLANK}.yjs"))
                    .unwrap_or_else(|| panic!("{graph}: the empty page is carried"));
                eprintln!(
                    "{graph}: carried as {} bytes that read {:?}",
                    carried.len(),
                    ydoc_text(carried)
                );
                assert!(
                    Update::decode_v1(carried).unwrap().is_empty(),
                    "{graph}: the page is carried as the empty Y.Doc it is"
                );
                let (status, imported) = import_archive(&state, &exported.body, copy, None).await;
                assert!(matches!(status, LocalJobStatus::Succeeded), "{imported}");
                assert_eq!(imported["document_ids"], json!([BLANK]), "{imported:#}");
                assert!(
                    graph_dir(&state, copy)
                        .join("documents")
                        .join(BLANK)
                        .join("document.json")
                        .is_file(),
                    "{copy} has the page"
                );
                graph = copy;
            }
        });
    });
}

/// S3. A stored Y.Doc that is there and cannot be read stops the export: it
/// is not taken for a document with no Y.Doc and left out with a 200. In the
/// place of the stored Y.Doc there is a directory, which nobody can read as
/// a file. (Here the export's flush is the first to read it and to fail;
/// the exporter's own read of a stored Y.Doc makes the same distinction,
/// and has its own test beside it, `graph_archive_export::tests`.)
#[test]
fn a_stored_ydoc_that_cannot_be_read_stops_the_export() {
    const LEDGER: &str = "ledger-of-windfalls";
    with_gardend("unreadable-ydoc", |state, _scratch| {
        crate::app_runtime::async_runtime::block_on(async {
            save_file_only_document(&state, LEDGER, "Forty pounds of Bramleys.", false).await;
            let stored =
                crate::ydoc_paths::document_ydoc_state_path(&graph_dir(&state, SOURCE), LEDGER);
            let bytes = std::fs::read(&stored).unwrap();
            std::fs::remove_file(&stored).unwrap();
            std::fs::create_dir(&stored).unwrap();
            let exported = export_archive(&state, SOURCE).await;
            std::fs::remove_dir(&stored).unwrap();
            std::fs::write(&stored, bytes).unwrap();
            assert_eq!(
                exported.status,
                StatusCode::INTERNAL_SERVER_ERROR,
                "{}",
                exported.text()
            );
            assert!(exported.text().contains(LEDGER), "{}", exported.text());
            // Readable again, it is what it was: left out, and named.
            let exported = export_archive(&state, SOURCE).await;
            assert_eq!(exported.status, StatusCode::OK, "{}", exported.text());
            assert_eq!(
                manifest_of(&members(&exported.body))["left_out"]["documents_without_ydoc"],
                json!({ "count": 1, "ids": [LEDGER] }),
            );
        });
    });
}

/// 3. The manifest names every class of thing the graph holds that the
/// archive does not: with a count where counting is cheap, by name where it
/// is not. And it says what travels inside the Y.Docs without being a
/// statement: the titles of the documents in the Trash (the workspace is
/// carried whole) and the comments (each in its document's Y.Doc).
#[test]
fn the_manifest_names_what_is_left_out_and_what_travels_unseen() {
    const BINNED_TITLE: &str = "Windfalls nobody gathered";
    const COMMENT: &str = "Is this the Bramley?";
    with_gardend("manifest", |state, scratch| {
        crate::app_runtime::async_runtime::block_on(async {
            plant(&state, &scratch).await;
            tool(
                &state,
                "write_document",
                json!({ "graphId": SOURCE, "documentId": "binned", "title": BINNED_TITLE,
                    "content": "Left under the tree." }),
            )
            .await;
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
            tool(
                &state,
                "remember",
                json!({ "graphId": SOURCE, "content": "Frost came late.", "block_ids": ["b-frost"] }),
            )
            .await;
            tool(
                &state,
                "create_restore_point",
                json!({ "graphId": SOURCE, "label": "before the harvest" }),
            )
            .await;

            let exported = export_archive(&state, SOURCE).await;
            assert_eq!(exported.status, StatusCode::OK, "{}", exported.text());
            let archive = members(&exported.body);
            let manifest = manifest_of(&archive);

            let left_out = &manifest["left_out"];
            assert_eq!(
                sorted_keys(left_out),
                [
                    "attached_files",
                    "document_history",
                    "documents_without_ydoc",
                    "images",
                    "memories_without_statements",
                    "memory_archives",
                    "other_graph_files",
                    "reserved_graphs",
                    "restore_points",
                    "trashed_documents",
                ],
                "{manifest:#}"
            );
            assert_eq!(left_out["attached_files"], 1);
            assert_eq!(left_out["images"], 0);
            assert_eq!(left_out["trashed_documents"], 1);
            assert_eq!(left_out["restore_points"], 1, "{left_out:#}");
            assert_eq!(
                sorted_keys(&left_out["document_history"]),
                ["documents", "snapshots"]
            );
            assert_eq!(
                left_out["memory_archives"],
                json!({ "archives": 0, "memories": 0 })
            );
            assert_eq!(left_out["memories_without_statements"], 0);
            assert_eq!(
                left_out["documents_without_ydoc"],
                json!({ "count": 0, "ids": [] })
            );

            // Every reserved graph of the store is accounted for, by name;
            // the ones an agent's work fills are named even when empty.
            let reserved = &left_out["reserved_graphs"];
            for name in [
                "main",
                "projection:memory",
                "projection:memory:agent",
                "projection:salience",
                "projection:song",
                "projection:session",
                "projection:agent-world",
            ] {
                assert_eq!(
                    sorted_keys(&reserved[name]),
                    ["graphs", "statements"],
                    "{name}: {reserved:#}"
                );
            }
            let store =
                crate::rdf_store_service::open_graph_store(&graph_dir(&state, SOURCE)).unwrap();
            let (mut reserved_in_store, mut carried_in_store) = (0u64, 0u64);
            for quad in store.quads_for_pattern(None, None, None, None) {
                let name = quad.unwrap().graph_name.to_string();
                if crate::rdf_authority::is_reserved_rdf_graph_iri(
                    SOURCE,
                    name.trim_start_matches('<').trim_end_matches('>'),
                ) {
                    reserved_in_store += 1;
                } else {
                    carried_in_store += 1;
                }
            }
            let counted: u64 = reserved
                .as_object()
                .unwrap()
                .values()
                .map(|group| group["statements"].as_u64().unwrap())
                .sum();
            assert!(reserved_in_store > 0);
            assert_eq!(counted, reserved_in_store, "{reserved:#}");
            assert_eq!(manifest["rdf_triple_count"], carried_in_store);
            assert!(
                reserved["projection:memory"]["statements"]
                    .as_u64()
                    .unwrap()
                    > 0
            );

            // The folder's other entries, by name: nothing in the graph's
            // folder is left out without the manifest saying so.
            let read_from = ["graph.json", "documents", "ydocs", "store.oxigraph"];
            let counted_elsewhere = ["artifacts", "images", "restore-points", "memory"];
            let other: BTreeSet<String> = std::fs::read_dir(graph_dir(&state, SOURCE))
                .unwrap()
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| {
                    !read_from.contains(&name.as_str())
                        && !counted_elsewhere.contains(&name.as_str())
                })
                .collect();
            let named: BTreeSet<String> = left_out["other_graph_files"]
                .as_array()
                .unwrap()
                .iter()
                .map(|name| name.as_str().unwrap().to_string())
                .collect();
            assert_eq!(named, other);

            // What is carried, and what travels without being a statement.
            let carried = &manifest["carried"];
            assert_eq!(
                sorted_keys(carried),
                ["documents", "memories", "notes", "statements"],
                "{manifest:#}"
            );
            assert_eq!(carried["documents"], 3);
            assert_eq!(carried["statements"], manifest["rdf_triple_count"]);
            assert_eq!(carried["memories"], 1);
            assert_eq!(
                sorted_keys(&carried["notes"]),
                ["comments", "import", "memory", "trash"]
            );
            let workspace_member = member(&archive, "crdt/workspace.yjs").unwrap();
            let apple_member = member(&archive, "crdt/documents/apple.yjs").unwrap();
            assert!(member(&archive, "crdt/documents/binned.yjs").is_none());
            assert!(
                holds(workspace_member, BINNED_TITLE),
                "the title of a document in the Trash travels in the workspace"
            );
            assert!(
                holds(apple_member, COMMENT) && !holds(workspace_member, COMMENT),
                "a comment travels in its document's Y.Doc"
            );
            let trig = post(
                &state,
                &format!("/graphs/{SOURCE}/export"),
                Some(MASTER),
                json!({}),
            )
            .await;
            let job_id = trig.json()["job_id"].as_str().unwrap().to_string();
            let trig = request(
                &state,
                "GET",
                &format!("/graphs/jobs/{job_id}/result"),
                Some(MASTER),
                "application/json",
                Vec::new(),
            )
            .await
            .json()["data"]
                .as_str()
                .unwrap()
                .to_string();
            assert!(
                !trig.contains(BINNED_TITLE) && !trig.contains(COMMENT),
                "neither is in the TriG export"
            );
            for (note, word) in [
                ("trash", "Trash"),
                ("comments", "comments"),
                ("memory", "recall"),
                ("memory", "backfill_memory_projection"),
                ("memory", "witness"),
                // When to run the backfill, and what the archive is for.
                (
                    "memory",
                    "Run backfill_memory_projection once after the import, before the first \
                     remember in the new graph",
                ),
                ("import", "made for Import graph"),
                ("import", "not an input for graph.restoreArchive"),
            ] {
                assert!(
                    carried["notes"][note]
                        .as_str()
                        .is_some_and(|text| text.contains(word)),
                    "{note}: {carried:#}"
                );
            }
        });
    });
}

/// 5. An archive Import graph would refuse is not made. A named graph whose
/// name, once the importer has rewritten it for the new graph, is one of the
/// names the importer refuses (the new graph's own main graph, its
/// `:projection:*` and `:ledger:*`) stops the export with a 422 that names
/// it: its statements are an author's, and an archive without them would
/// import cleanly and pass for the graph.
#[test]
fn a_graph_name_the_importer_refuses_stops_the_export_and_is_named() {
    with_gardend("refused-names", |state, _scratch| {
        crate::app_runtime::async_runtime::block_on(async {
            tool(
                &state,
                "write_document",
                json!({ "graphId": SOURCE, "documentId": "note", "title": "Note", "content": "Kept." }),
            )
            .await;
            let hosted = format!("urn:mnemosyne:user:default:graph:{SOURCE}");
            for refused_name in [
                format!("{hosted}:projection:x"),
                format!("{hosted}:ledger:x"),
                hosted.clone(),
            ] {
                tool(
                    &state,
                    "sparql_update",
                    json!({ "graphId": SOURCE, "update": format!(
                        "INSERT DATA {{ GRAPH <{refused_name}> {{ <urn:orchard:s> <urn:orchard:p> \"kept by an author\" }} }}") }),
                )
                .await;
                let refused = export_archive(&state, SOURCE).await;
                assert_eq!(
                    refused.status,
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "{refused_name}: {}",
                    refused.text()
                );
                assert_eq!(refused.header("content-type"), "application/json");
                let message = refused.json()["error"].as_str().unwrap().to_string();
                assert!(
                    message.contains(&format!("<{refused_name}>"))
                        && message.contains("Import graph refuses")
                        && message.contains("Nothing was exported"),
                    "{message}"
                );
                // Moved to a name the importer takes, the statements travel.
                tool(
                    &state,
                    "sparql_update",
                    json!({ "graphId": SOURCE, "update": format!(
                        "MOVE GRAPH <{refused_name}> TO GRAPH <urn:orchard:moved>") }),
                )
                .await;
                let exported = export_archive(&state, SOURCE).await;
                assert_eq!(exported.status, StatusCode::OK, "{}", exported.text());
                let archive = members(&exported.body);
                let n_quads =
                    String::from_utf8(member(&archive, "graph.nq").unwrap().to_vec()).unwrap();
                assert!(
                    n_quads.contains("\"kept by an author\" <urn:orchard:moved>"),
                    "{n_quads}"
                );
            }
            let exported = export_archive(&state, SOURCE).await;
            let (status, imported) = import_archive(&state, &exported.body, COPY, None).await;
            assert!(matches!(status, LocalJobStatus::Succeeded), "{imported}");
        });
    });
}

/// 6. A live document whose id is too long for the member name the importer
/// reads (over 96 characters) stops the export with a 422 that names it, not
/// a 500: an archive without it would import cleanly with the document
/// missing. In the Trash it is left out like any trashed document, and the
/// graph exports.
#[test]
fn a_document_id_the_importer_cannot_read_stops_the_export_and_is_named() {
    with_gardend("long-id", |state, _scratch| {
        crate::app_runtime::async_runtime::block_on(async {
            let fits = "f".repeat(96);
            let too_long = "t".repeat(97);
            for id in [&fits, &too_long] {
                tool(
                    &state,
                    "write_document",
                    json!({ "graphId": SOURCE, "documentId": id, "title": "Long", "content": "Words." }),
                )
                .await;
            }
            let refused = export_archive(&state, SOURCE).await;
            assert_eq!(
                refused.status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{}",
                refused.text()
            );
            let message = refused.json()["error"].as_str().unwrap().to_string();
            assert!(
                message.contains(&too_long)
                    && !message.contains(&fits)
                    && message.contains("96 characters")
                    && message.contains("Nothing was exported"),
                "{message}"
            );
            let trashed = request(
                &state,
                "DELETE",
                &format!("/navigation/{SOURCE}/documents/{too_long}"),
                Some(MASTER),
                "application/json",
                Vec::new(),
            )
            .await;
            assert!(trashed.status.is_success(), "{}", trashed.text());
            let exported = export_archive(&state, SOURCE).await;
            assert_eq!(exported.status, StatusCode::OK, "{}", exported.text());
            let (status, imported) = import_archive(&state, &exported.body, COPY, None).await;
            assert!(matches!(status, LocalJobStatus::Succeeded), "{imported}");
            assert_eq!(imported["document_ids"], json!([fits]));
        });
    });
}

/// 7. The export flushes before it reads. A document a client made in open
/// rooms (its entry in the workspace Y.Doc, its content in its own room) has
/// no record on disk until a flush writes one, and the archive's list of
/// documents is read from the records: without the flush the document would
/// not be in the archive. It is.
#[test]
fn a_document_not_yet_flushed_is_in_the_archive() {
    use yrs::{Any, Map, MapPrelim, WriteTxn};
    const LATE: &str = "Grafted this morning, not yet saved.";
    with_gardend("flush", |state, _scratch| {
        crate::app_runtime::async_runtime::block_on(async {
            tool(
                &state,
                "write_document",
                json!({ "graphId": SOURCE, "documentId": "note", "title": "Note",
                    "content": "On disk already." }),
            )
            .await;
            tool(&state, "flush_crdt", json!({ "graphId": SOURCE })).await;

            // A client's frames, as the websocket applies them: into the
            // workspace's room and the new document's room.
            use crate::app_runtime::Manager;
            let dir = graph_dir(&state, SOURCE);
            let rooms = state.app.state::<crate::crdt_engine::rooms::RoomRegistry>();
            let full = |doc: &yrs::Doc| {
                doc.transact()
                    .encode_state_as_update_v1(&yrs::StateVector::default())
            };
            let listed = yrs::Doc::new();
            {
                let mut txn = listed.transact_mut();
                let documents = txn.get_or_insert_map("documents");
                let entry = documents.insert(&mut txn, "graft", MapPrelim::default());
                entry.insert(&mut txn, "title", "Graft");
                entry.insert(&mut txn, "parentId", Any::Null);
                entry.insert(&mut txn, "section", "documents");
                entry.insert(&mut txn, "order", 9.0);
                entry.insert(&mut txn, "createdAt", 1.0);
                entry.insert(&mut txn, "updatedAt", 1.0);
                entry.insert(&mut txn, "readOnly", false);
            }
            rooms
                .get_or_create(
                    &format!("workspace:{SOURCE}"),
                    crate::ydoc_paths::workspace_ydoc_state_path(&dir),
                )
                .await
                .expect("the workspace's room")
                .apply_client_update(&full(&listed))
                .await
                .expect("the workspace room takes the client's update");
            let written = crate::crdt_engine::builder::ydoc_from_tiptap_json(&json!({
                "type": "doc",
                "content": [{
                    "type": "paragraph",
                    "attrs": { "data-block-id": "late-graft" },
                    "content": [{ "type": "text", "text": LATE }],
                }],
            }));
            rooms
                .get_or_create(
                    &format!("doc:{SOURCE}:graft"),
                    crate::ydoc_paths::document_ydoc_state_path(&dir, "graft"),
                )
                .await
                .expect("the document's room")
                .apply_client_update(&full(&written))
                .await
                .expect("the document room takes the client's update");
            assert!(
                !crate::graph_paths::documents_dir(&dir)
                    .join("graft")
                    .join("document.json")
                    .exists(),
                "the document is in the rooms and has no record on disk yet"
            );

            let exported = export_archive(&state, SOURCE).await;
            assert_eq!(exported.status, StatusCode::OK, "{}", exported.text());
            let archive = members(&exported.body);
            assert_eq!(
                member_names(&archive),
                [
                    "manifest.json",
                    "graph.nq",
                    "crdt/workspace.yjs",
                    "crdt/documents/graft.yjs",
                    "crdt/documents/note.yjs",
                ],
                "the archive holds the document that was not yet flushed"
            );
            let archived = ydoc_text(member(&archive, "crdt/documents/graft.yjs").unwrap());
            assert!(archived.contains(LATE), "{archived}");
            assert_eq!(exported.header("x-sophia-archive-documents"), "2");
            let (status, imported) = import_archive(&state, &exported.body, COPY, None).await;
            assert!(matches!(status, LocalJobStatus::Succeeded), "{imported}");
            let copy = document_text(&state, COPY, "graft").await.to_string();
            assert!(copy.contains(LATE), "{copy}");
        });
    });
}

/// 9. One archive export of a graph at a time. A second request while the
/// first is being built answers 409 at once and takes no lease, so a caller
/// cannot queue exclusive leases on a graph; when the first is built, the
/// next request is served.
#[test]
fn a_second_export_of_a_graph_being_exported_is_refused() {
    with_gardend("one-at-a-time", |state, _scratch| {
        crate::app_runtime::async_runtime::block_on(async {
            tool(
                &state,
                "write_document",
                json!({ "graphId": SOURCE, "documentId": "note", "title": "Note", "content": "Kept." }),
            )
            .await;
            let (exporting, pause) = paused_export(&state).await;
            let second =
                tokio::time::timeout(Duration::from_secs(5), export_archive(&state, SOURCE)).await;
            let trig = tokio::time::timeout(
                Duration::from_secs(5),
                post(
                    &state,
                    &format!("/graphs/{SOURCE}/export"),
                    Some(MASTER),
                    json!({}),
                ),
            )
            .await;
            pause.release();
            let first = exporting.await.unwrap();
            assert_eq!(first.status, StatusCode::OK, "{}", first.text());
            let second = second.expect("the second export answers without waiting for the first");
            assert_eq!(second.status, StatusCode::CONFLICT, "{}", second.text());
            assert_eq!(
                second.json()["error"],
                format!(
                    "An archive of graph {SOURCE} is being exported. Wait for it to finish, then \
                     export again."
                )
            );
            // The TriG export takes no lease and is not held up by it.
            assert_eq!(
                trig.expect("the TriG export answers").status,
                StatusCode::ACCEPTED
            );
            let third = export_archive(&state, SOURCE).await;
            assert_eq!(third.status, StatusCode::OK, "{}", third.text());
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
            // The text itself, byte for byte: the engine's dump re-serialized
            // without the machine paths, written out here and not through
            // the route's code.
            let expected_data = {
                let mut writer = oxigraph::io::RdfSerializer::from_format(RdfFormat::TriG)
                    .for_writer(Vec::new());
                for quad in
                    RdfParser::from_format(RdfFormat::TriG).for_slice(engine.data.as_bytes())
                {
                    let quad = quad.unwrap();
                    let predicate = quad.predicate.as_str();
                    let local = predicate.rsplit(['#', '/']).next().unwrap_or(predicate);
                    if local != "localPath" && local != "ydocStatePath" {
                        writer.serialize_quad(&quad).unwrap();
                    }
                }
                String::from_utf8(writer.finish().unwrap()).unwrap()
            };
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
                // The headers the reply had before the archive format
                // existed, and no other.
                let mut header_names: Vec<&str> =
                    accepted.headers.keys().map(|name| name.as_str()).collect();
                header_names.sort();
                assert_eq!(
                    header_names,
                    [
                        "access-control-allow-credentials",
                        "access-control-expose-headers",
                        "content-type",
                        "vary",
                    ],
                    "{body}"
                );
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
                assert_eq!(data, expected_data, "{body}: the text, byte for byte");
                let expected_result = json!({ "data": expected_data, "format": "TriG",
                    "mediaType": "application/trig", "quadCount": expected.len() });
                assert_eq!(result, expected_result, "{body}: the whole result");
                // The whole envelope, as it was: only the job's id differs
                // from one call to the next.
                let links = json!({
                    "status": format!("/graphs/jobs/{job_id}"),
                    "result": format!("/graphs/jobs/{job_id}/result"),
                    "websocket": {
                        "description":
                            "Send this payload after connecting to /ws to stream job updates.",
                        "payload": { "type": "subscribe", "job_id": job_id },
                    },
                });
                assert_eq!(
                    envelope,
                    json!({
                        "job_id": job_id,
                        "status": "succeeded",
                        "detail": {
                            "type": "export_graph",
                            "result_ready": true,
                            "result_mime_type": "application/json",
                            "result_bytes": serde_json::to_vec(&expected_result).unwrap().len(),
                            "links": links,
                            "result_inline": expected_result,
                            "graph_id": SOURCE,
                        },
                        "progress": null,
                        "trace_id": job_id,
                        "links": links,
                    }),
                    "{body}: the whole envelope"
                );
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

/// Not a check: a measurement, run on demand (`-- --ignored`), of the
/// export's time and resident memory on a large graph, sized by
/// `GARDEN_ARCHIVE_EXPORT_SCALE="documents,KiB per document,statements"`,
/// e.g. `2000,16,200000`. The archive is read back as a stream and counted,
/// never held, so the peak is the server side's.
#[test]
#[ignore = "a benchmark: set GARDEN_ARCHIVE_EXPORT_SCALE and run with -- --ignored"]
fn scale_probe_measures_a_large_export() {
    use futures_util::StreamExt;
    let spec = std::env::var("GARDEN_ARCHIVE_EXPORT_SCALE")
        .expect("GARDEN_ARCHIVE_EXPORT_SCALE=documents,KiB per document,statements");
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
