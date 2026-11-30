//! RDF store writes on the joined plane (storage change 9, `docs/rdf-journal.md`): a real gardend
//! (`GARDEN_STORAGE=object`, a local object store, pointer file and journal directory) confirms,
//! over its real HTTP surface, a `sparql_update`, a non-bulk `rdf_load`, a bulk `rdf_load` (larger
//! than the store batch limit, so a barrier stands for it and its reply waits for a checkpoint), a
//! memory write (`remember`), a semantic-index write (`POST /search/rematerialize`, which seeds the
//! graph's store) and a REST `POST /api/sparql/update`; it is killed with SIGKILL; a second gardend
//! on an empty disk hydrates the checkpoint and replays the journal; its store equals the first
//! one's, quad for quad, per named graph.
//!
//! The first boot keeps the primed profile (no checkpoint, no journal yet), so a barrier stands
//! for it and the first confirmed write waits for a checkpoint; the bulk load waits for another.
//! Everything confirmed after the second checkpoint is in the journal only.
//!
//! `cargo test --no-default-features --features headless --test rdf_journal_process_kill`

mod support;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::time::Duration;

use oxigraph::io::{RdfFormat, RdfParser};
use oxigraph::model::GraphName;
use reqwest::{Client, StatusCode};
use serde_json::{json, Value};
use support::gardend_process::{self as process, GardendConfig, LoopbackEndpoint, ScratchDir};

const GRAPH: &str = "rdf-journal-kill";
/// The store batch limit for both processes: a batch above it stands in a barrier.
const STORE_BATCH_LIMIT: usize = 256 * 1024;

fn object_env(cloud: &Path) -> HashMap<String, String> {
    [
        ("GARDEN_STORAGE", "object".to_string()),
        // The harness sets a durable dir for the snapshot plane; the object plane refuses one.
        ("GARDEN_DURABLE_DIR", String::new()),
        (
            "GARDEN_OBJECT_STORE",
            cloud.join("objects").display().to_string(),
        ),
        (
            "GARDEN_CHECKPOINT_POINTER",
            cloud.join("pointer.json").display().to_string(),
        ),
        (
            "GARDEN_JOURNAL_SINK",
            cloud.join("journal").display().to_string(),
        ),
        (
            "GARDEN_JOURNAL_STORE_BATCH_LIMIT",
            STORE_BATCH_LIMIT.to_string(),
        ),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_string(), value))
    .collect()
}

fn spawn(
    root: &ScratchDir,
    label: &str,
    profile: std::path::PathBuf,
    cloud: &Path,
) -> process::ChildGuard {
    process::spawn_gardend(GardendConfig {
        profile_dir: profile,
        durable_dir: root.child(&format!("unused-durable-{label}")),
        graph_id: GRAPH.into(),
        loopback_host: "127.0.0.1".into(),
        loopback_port: 0,
        extra_env: object_env(cloud),
        log_dir: root.child("logs"),
        log_label: label.into(),
    })
    .0
}

fn diagnostics(root: &ScratchDir) -> String {
    std::fs::read_dir(root.child("logs"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            std::fs::read_to_string(entry.path())
                .ok()
                .map(|body| format!("--- {} ---\n{body}", entry.path().display()))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn endpoint(root: &ScratchDir, profile: &Path) -> LoopbackEndpoint {
    LoopbackEndpoint::from_profile(profile, Duration::from_secs(60))
        .unwrap_or_else(|| panic!("gardend did not come up:\n{}", diagnostics(root)))
}

/// One MCP `tools/call` over `POST /mcp`: the tool's structured result, or its error message.
async fn mcp(
    client: &Client,
    api: &LoopbackEndpoint,
    name: &str,
    arguments: Value,
) -> Result<Value, String> {
    let response = client
        .post(format!("http://127.0.0.1:{}/mcp", api.port))
        .bearer_auth(&api.token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments },
        }))
        .timeout(Duration::from_secs(180))
        .send()
        .await
        .map_err(|error| format!("POST /mcp ({name}): {error}"))?;
    let status = response.status();
    let envelope: Value = response
        .json()
        .await
        .map_err(|error| format!("parse /mcp ({name}): {error}"))?;
    if !status.is_success() {
        return Err(format!("/mcp {name}: HTTP {status}: {envelope}"));
    }
    if let Some(error) = envelope.get("error") {
        return Err(format!("/mcp {name}: {error}"));
    }
    envelope
        .pointer("/result/structuredContent")
        .cloned()
        .ok_or_else(|| format!("/mcp {name}: no structured result in {envelope}"))
}

/// One REST `POST` with a JSON body: its status and body.
async fn post(
    client: &Client,
    api: &LoopbackEndpoint,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let response = client
        .post(format!("http://127.0.0.1:{}{path}", api.port))
        .bearer_auth(&api.token)
        .json(&body)
        .timeout(Duration::from_secs(180))
        .send()
        .await
        .unwrap_or_else(|error| panic!("POST {path}: {error}"));
    let status = response.status();
    let bytes = response.bytes().await.expect("read the response");
    let value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({"raw": String::from_utf8_lossy(&bytes).into_owned()}));
    (status, value)
}

/// The graph's whole store, through `rdf_dump` as N-Quads, by named graph.
async fn store_by_graph(
    client: &Client,
    api: &LoopbackEndpoint,
) -> BTreeMap<String, BTreeSet<String>> {
    // A cell that has just booted may still answer that it is not ready: ask again, for a while.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let dump = loop {
        match mcp(
            client,
            api,
            "rdf_dump",
            json!({"graphId": GRAPH, "format": "nquads"}),
        )
        .await
        {
            Ok(dump) => break dump,
            Err(error) if tokio::time::Instant::now() < deadline => {
                eprintln!("rdf_dump not answered yet: {error}");
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            Err(error) => panic!("rdf_dump: {error}"),
        }
    };
    let data = dump["data"].as_str().expect("the dump's data");
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for quad in RdfParser::from_format(RdfFormat::NQuads).for_slice(data.as_bytes()) {
        let quad = quad.expect("a dumped quad parses");
        let graph = match &quad.graph_name {
            GraphName::DefaultGraph => "DEFAULT".to_string(),
            other => other.to_string(),
        };
        out.entry(graph).or_default().insert(format!(
            "{} {} {}",
            quad.subject, quad.predicate, quad.object
        ));
    }
    out
}

fn turtle(prefix: &str, count: usize) -> String {
    (0..count)
        .map(|index| {
            format!("<urn:example:{prefix}/{index}> <urn:example:value> \"{prefix} {index}\" .\n")
        })
        .collect()
}

fn journal_watermark(cloud: &Path) -> Option<u64> {
    let pointer: Value =
        serde_json::from_slice(&std::fs::read(cloud.join("pointer.json")).ok()?).ok()?;
    pointer["pointer"]["journal_watermark"].as_u64()
}

/// The graphs that differ between two stores, for a readable failure.
fn differing(
    left: &BTreeMap<String, BTreeSet<String>>,
    right: &BTreeMap<String, BTreeSet<String>>,
) -> Vec<String> {
    left.keys()
        .chain(right.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|graph| left.get(*graph) != right.get(*graph))
        .map(|graph| {
            let (l, r) = (left.get(graph), right.get(graph));
            format!(
                "{graph}: {} quads before, {} after",
                l.map_or(0, BTreeSet::len),
                r.map_or(0, BTreeSet::len)
            )
        })
        .collect()
}

#[test]
fn a_sigkilled_gardend_loses_no_confirmed_rdf_write() {
    let root = ScratchDir::new("rdf-journal-kill");
    let cloud = root.child("cloud");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let client = Client::new();

    let first_profile = root.child("disk-one").join("profile");
    std::fs::create_dir_all(&first_profile).unwrap();
    process::prime_graph(&first_profile, GRAPH);
    let mut first = spawn(&root, "one", first_profile.clone(), &cloud);
    let api = endpoint(&root, &first_profile);

    let before = runtime.block_on(async {
        // A semantic-index write (REST): seeds the graph's store. The boot barrier makes it
        // strict: its reply waits for the first checkpoint.
        let (status, body) = post(
            &client,
            &api,
            "/search/rematerialize",
            json!({"graphId": GRAPH}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "rematerialize: {body}");

        // sparql_update: blank nodes and a value only this execution makes.
        mcp(
            &client,
            &api,
            "sparql_update",
            json!({"graphId": GRAPH, "update":
                "INSERT DATA { GRAPH <urn:example:rdfj:update> { \
                 <urn:example:alpha> <urn:example:knows> _:friend . \
                 _:friend <urn:example:name> \"a friend\" } } ; \
                 INSERT { GRAPH <urn:example:rdfj:update> { <urn:example:alpha> <urn:example:id> ?id } } \
                 WHERE { BIND(STRUUID() AS ?id) }"}),
        )
        .await
        .expect("sparql_update");

        // A non-bulk rdf_load: one batch, journaled as a record.
        mcp(
            &client,
            &api,
            "rdf_load",
            json!({"graphId": GRAPH, "format": "turtle",
                   "targetGraphIri": "urn:example:rdfj:small", "data": turtle("small", 50)}),
        )
        .await
        .expect("a small rdf_load");

        // A bulk rdf_load: one batch above the store batch limit. A barrier stands for it, and
        // its reply waits for the checkpoint that covers it.
        let watermark_before = journal_watermark(&cloud);
        mcp(
            &client,
            &api,
            "rdf_load",
            json!({"graphId": GRAPH, "format": "turtle",
                   "targetGraphIri": "urn:example:rdfj:bulk", "data": turtle("bulk", 3_000)}),
        )
        .await
        .expect("a bulk rdf_load");
        assert!(
            journal_watermark(&cloud) > watermark_before,
            "the bulk load's reply waited for a checkpoint"
        );

        // A memory write.
        let remembered = mcp(
            &client,
            &api,
            "remember",
            json!({"graphId": GRAPH, "content": "the journal holds the store's batches",
                   "block_ids": ["b1"]}),
        )
        .await
        .expect("remember");
        assert_eq!(remembered["ok"], true, "{remembered}");

        // After the checkpoints: writes the journal alone holds. A DELETE/INSERT ... WHERE that
        // moves part of the small load, a DELETE DATA, and a REST update.
        mcp(
            &client,
            &api,
            "sparql_update",
            json!({"graphId": GRAPH, "update":
                "DELETE { GRAPH <urn:example:rdfj:small> { ?s ?p ?o } } \
                 INSERT { GRAPH <urn:example:rdfj:moved> { ?s ?p ?o } } \
                 WHERE { GRAPH <urn:example:rdfj:small> { ?s ?p ?o \
                 FILTER(STRSTARTS(STR(?s), \"urn:example:small/1\")) } } ; \
                 DELETE DATA { GRAPH <urn:example:rdfj:bulk> { \
                 <urn:example:bulk/7> <urn:example:value> \"bulk 7\" } }"}),
        )
        .await
        .expect("sparql_update after the checkpoints");
        let (status, body) = post(
            &client,
            &api,
            "/api/sparql/update",
            json!({"graphId": GRAPH, "update":
                "INSERT DATA { GRAPH <urn:example:rdfj:rest> { <urn:example:beta> <urn:example:p> \"rest\" } }"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "REST sparql update: {body}");

        store_by_graph(&client, &api).await
    });
    for graph in [
        "<urn:example:rdfj:update>",
        "<urn:example:rdfj:small>",
        "<urn:example:rdfj:moved>",
        "<urn:example:rdfj:bulk>",
        "<urn:example:rdfj:rest>",
    ] {
        assert!(
            before.contains_key(graph),
            "{graph} was written: {before:?}"
        );
    }
    assert_eq!(before["<urn:example:rdfj:bulk>"].len(), 2_999);

    first.child.kill().expect("SIGKILL the first gardend");
    first.child.wait().expect("reap it");
    // The first disk is gone with its process: nothing of it can be read again.
    std::fs::remove_dir_all(first_profile.parent().unwrap()).expect("discard the first disk");

    let second_profile = root.child("disk-two").join("profile");
    let _second = spawn(&root, "two", second_profile.clone(), &cloud);
    let api = endpoint(&root, &second_profile);
    let after = runtime.block_on(store_by_graph(&client, &api));
    assert!(
        after == before,
        "the recovered store differs: {:?}\n{}",
        differing(&before, &after),
        diagnostics(&root)
    );
}
