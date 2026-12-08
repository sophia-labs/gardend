//! `gardend import-object` against what a real gardend wrote (cloud-4 move; `docs/object-plane.md`,
//! "Importing a profile"). A real gardend on the snapshot plane (Sirin's shape: `GARDEN_DURABLE_DIR`,
//! `CURRENT` naming one `snap-*` directory) makes a graph and stops; its newest snapshot, staged the way
//! Sirin's backup staged it (the profile plus `manifest.json`), is imported by the real binary into a
//! directory object store and a pointer file; a real gardend then boots on the object plane from it on
//! an empty disk and must serve the same documents and the same RDF, write on top, and checkpoint as
//! sequence 2. Re-running the import is a no-op; importing other content onto that pointer is refused.
//!
//! `cargo test --test import_object` runs this file alone. Nothing is mocked; every profile is made
//! here by a real gardend from made-up text.

mod support;

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use reqwest::StatusCode;
use support::gardend_process::{
    self as process, ChildGuard, GardendConfig, LoopbackEndpoint, ScratchDir,
};

const GRAPH: &str = "import-object";
const OWNER: &str = "user:made-up-owner";
const GENERATION: &str = "2";
const EXTRA_GRAPH: &str = "urn:made-up:import-object:extra";

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn all_logs(root: &ScratchDir) -> String {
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

fn spawn(
    root: &ScratchDir,
    label: &str,
    profile: &Path,
    durable: &Path,
    env: HashMap<String, String>,
) -> ChildGuard {
    process::spawn_gardend(GardendConfig {
        profile_dir: profile.to_path_buf(),
        durable_dir: durable.to_path_buf(),
        graph_id: GRAPH.into(),
        loopback_host: "127.0.0.1".into(),
        loopback_port: 0,
        extra_env: env,
        log_dir: root.child("logs"),
        log_label: label.into(),
    })
    .0
}

fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

/// The API once `/health` says ready.
fn ready(root: &ScratchDir, profile: &Path, runtime: &tokio::runtime::Runtime) -> LoopbackEndpoint {
    let api = LoopbackEndpoint::from_profile(profile, Duration::from_secs(120))
        .unwrap_or_else(|| panic!("gardend did not come up:\n{}", all_logs(root)));
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let (status, body) = runtime.block_on(api.health());
        if status == StatusCode::OK && body["ready"] != false {
            return api;
        }
        assert!(
            Instant::now() < deadline,
            "never ready: {status} {body}\n{}",
            all_logs(root)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn stop(guard: &mut ChildGuard, root: &ScratchDir) {
    process::send_sigterm(&guard.child);
    let status = process::wait_with_timeout(&mut guard.child, Duration::from_secs(180))
        .unwrap_or_else(|| panic!("gardend did not stop:\n{}", all_logs(root)));
    assert_eq!(status.code(), Some(0), "{}", all_logs(root));
}

async fn sparql(
    api: &LoopbackEndpoint,
    route: &str,
    text: &str,
) -> (StatusCode, serde_json::Value) {
    let response = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{}{route}", api.port))
        .bearer_auth(&api.token)
        .json(&serde_json::json!({
            "graphId": GRAPH, "sparql": text, "timeoutMs": 60000, "maxRows": 10
        }))
        .send()
        .await
        .expect("SPARQL request");
    let status = response.status();
    let body = response
        .json::<serde_json::Value>()
        .await
        .unwrap_or(serde_json::Value::Null);
    (status, body)
}

/// The first variable of the first row, as a number: the restore drill's reading of a cell's answer
/// (`deploy/two-box/scripts/restore-drill.sh` `first_number`), never "the first number in the JSON".
fn first_number(body: &serde_json::Value) -> u64 {
    let rows = body
        .get("rows")
        .or_else(|| {
            body.get("results")
                .and_then(|results| results.get("bindings"))
        })
        .and_then(|rows| rows.as_array())
        .unwrap_or_else(|| panic!("no solution rows in {body}"));
    let row = rows.first().unwrap_or_else(|| panic!("no rows in {body}"));
    let name = body
        .get("variables")
        .or_else(|| body.get("head").and_then(|head| head.get("vars")))
        .and_then(|vars| vars.as_array())
        .and_then(|vars| vars.first())
        .and_then(|var| var.as_str())
        .map(|name| name.trim_start_matches('?').to_string())
        .unwrap_or_else(|| row.as_object().unwrap().keys().next().unwrap().clone());
    let term = &row[name.as_str()];
    let text = match term {
        serde_json::Value::Number(number) => return number.as_u64().unwrap(),
        serde_json::Value::Object(binding) => binding["value"].as_str().unwrap().to_string(),
        serde_json::Value::String(text) => text.clone(),
        other => panic!("not a count: {other}"),
    };
    let text = text.trim();
    let text = text
        .strip_prefix('"')
        .and_then(|rest| rest.split('"').next())
        .unwrap_or(text);
    text.parse()
        .unwrap_or_else(|_| panic!("not a count: {text} in {body}"))
}

const QUERIES: [(&str, &str); 5] = [
    (
        "documents",
        "PREFIX doc: <http://mnemosyne.dev/doc#> SELECT (COUNT(DISTINCT ?d) AS ?n) WHERE { GRAPH ?g { ?d a doc:TipTapDocument } }",
    ),
    ("quads", "SELECT (COUNT(*) AS ?n) WHERE { GRAPH ?g { ?s ?p ?o } }"),
    ("subjects", "SELECT (COUNT(DISTINCT ?s) AS ?n) WHERE { GRAPH ?g { ?s ?p ?o } }"),
    ("predicates", "SELECT (COUNT(DISTINCT ?p) AS ?n) WHERE { GRAPH ?g { ?s ?p ?o } }"),
    ("graphs", "SELECT (COUNT(DISTINCT ?g) AS ?n) WHERE { GRAPH ?g { ?s ?p ?o } }"),
];

/// The restore drill's five numbers, once two readings in a row agree (a projection may still land).
fn drill(runtime: &tokio::runtime::Runtime, api: &LoopbackEndpoint) -> Vec<(String, u64)> {
    let read = || -> Vec<(String, u64)> {
        QUERIES
            .iter()
            .map(|(name, text)| {
                let (status, body) = runtime.block_on(sparql(api, "/api/sparql/query", text));
                assert_eq!(status, StatusCode::OK, "{name}: {body}");
                (name.to_string(), first_number(&body))
            })
            .collect()
    };
    let mut last = read();
    for _ in 0..40 {
        std::thread::sleep(Duration::from_millis(250));
        let next = read();
        if next == last {
            return next;
        }
        last = next;
    }
    last
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let target = to.join(entry.file_name());
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            copy_tree(&entry.path(), &target);
        } else if kind.is_file() {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

fn import(args: &[&str]) -> (Option<i32>, serde_json::Value, String) {
    let output = Command::new(process::gardend_binary())
        .arg("import-object")
        .args(args)
        .env_remove("GARDEN_OBJECT_TOKEN")
        .env_remove("GARDEN_CHECKPOINT_TOKEN")
        .output()
        .expect("run gardend import-object");
    let report = serde_json::from_slice(&output.stdout).unwrap_or(serde_json::Value::Null);
    (
        output.status.code(),
        report,
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn pointer(cloud: &Path) -> serde_json::Value {
    std::fs::read(cloud.join("pointer.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(serde_json::Value::Null)
}

#[test]
fn import_object_a_sirin_snapshot_wakes_on_the_object_plane_as_the_same_graph() {
    let root = ScratchDir::new("import-object");
    let runtime = runtime();

    // ---- Sirin: a real gardend on the snapshot plane makes a graph and stops (final flush).
    let sirin_profile = root.child("sirin-profile");
    let durable = root.child("sirin-durable");
    process::prime_graph(&sirin_profile, GRAPH);
    let mut sirin = spawn(
        &root,
        "sirin",
        &sirin_profile,
        &durable,
        env(&[
            ("GARDEN_FLUSH_DEBOUNCE_SECONDS", "1"),
            ("GARDEN_FLUSH_INTERVAL_SECONDS", "1"),
            ("GARDEN_NO_UPDATE_CHECK", "1"),
            ("RUST_LOG", "info"),
        ]),
    );
    let api = ready(&root, &sirin_profile, &runtime);
    let mut documents = Vec::new();
    for index in 0..4 {
        let id = format!("made-up-{index}");
        let (status, reply) = runtime.block_on(api.put_document(
            GRAPH,
            &id,
            &format!("Made-up page {index}"),
            &format!("made-up text {index} ").repeat(40 + index * 10),
        ));
        assert_eq!(status, StatusCode::OK, "{reply}");
        documents.push(id);
    }
    // RDF of its own, in a named graph no document owns.
    let insert = format!(
        "INSERT DATA {{ GRAPH <{EXTRA_GRAPH}> {{ <urn:made-up:a> <urn:made-up:b> \"c\" . <urn:made-up:a> <urn:made-up:d> <urn:made-up:e> }} }}"
    );
    let (status, body) = runtime.block_on(sparql(&api, "/api/sparql/update", &insert));
    if status != StatusCode::OK {
        // The comparisons below hold either way; this only widens what they cover.
        eprintln!("note: the SPARQL update was refused ({status}): {body}");
    }
    let source_reads: Vec<(String, serde_json::Value)> = documents
        .iter()
        .map(|id| {
            let (status, read) = runtime.block_on(api.get_document(GRAPH, id));
            assert_eq!(status, StatusCode::OK, "{read}");
            (id.clone(), process::semantic_document(&read))
        })
        .collect();
    let source_drill = drill(&runtime, &api);
    stop(&mut sirin, &root);
    let current = process::durable_current_snapshot_id(&durable)
        .unwrap_or_else(|| panic!("no CURRENT after the final flush:\n{}", all_logs(&root)));

    // ---- Sirin's backup: the snapshot staged with its manifest, as restic restores it.
    let restore = root.child("restore").join("staging");
    copy_tree(&durable.join(&current), &restore);
    std::fs::write(
        restore.join("manifest.json"),
        br#"{"manifestVersion":1,"made":"up"}"#,
    )
    .unwrap();
    std::fs::write(restore.join("manifest.json.sha256"), b"00\n").unwrap();
    // What Sirin's engine also put in its snapshots: its capture skipped only lock and temp files,
    // so a real snapshot carries the loopback manifest (with the dead process's master token) and
    // the audit log. This engine's capture leaves them out (`durable_plane::classes`), so they are
    // planted here, made up, as Sirin's snapshots hold them.
    const SIRIN_TOKEN: &str = "made-up-sirin-master-token-5e1f";
    const SIRIN_AUDIT: &str = "{\"made\":\"up-sirin-audit\"}";
    std::fs::write(
        restore.join("loopback.json"),
        format!(r#"{{"pid":1,"port":1,"token":"{SIRIN_TOKEN}"}}"#),
    )
    .unwrap();
    std::fs::write(
        restore.join("loopback-audit.jsonl"),
        format!("{SIRIN_AUDIT}\n"),
    )
    .unwrap();

    // ---- the import, by the real binary.
    let cloud = root.child("cloud");
    let work = root.child("work");
    let report_path = root.child("reports").join("import.json");
    let (objects, pointer_file) = (cloud.join("objects"), cloud.join("pointer.json"));
    let args: Vec<String> = [
        "--profile",
        restore.to_str().unwrap(),
        "--objects",
        objects.to_str().unwrap(),
        "--pointer",
        pointer_file.to_str().unwrap(),
        "--graph-id",
        GRAPH,
        "--owner",
        OWNER,
        "--generation",
        GENERATION,
        "--epoch",
        "1",
        "--holder",
        "move-import",
        "--work",
        work.to_str().unwrap(),
        "--report",
        report_path.to_str().unwrap(),
        "--exclude-root",
        "manifest.json",
        "--exclude-root",
        "manifest.json.sha256",
    ]
    .iter()
    .map(|arg| arg.to_string())
    .collect();
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, report, stderr) = import(&arg_refs);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(report["outcome"], "imported", "{report}");
    assert_eq!(report["verified"], true, "{report}");
    assert_eq!(report["source"], report["hydrated"], "{report}");
    assert_eq!(report["pointer"]["seq"], 1);
    assert_eq!(report["pointer"]["journal_watermark"], 0);
    // The two Sirin-era files above, and nothing else: this engine's snapshot holds none.
    assert_eq!(
        report["leftOut"]["processLocalFiles"].as_u64(),
        Some(2),
        "{report}"
    );
    assert_eq!(
        report["source"]["documentRecords"],
        documents.len() as u64,
        "{report}"
    );
    // The importer's own count of the graph's store agrees with what the running cell answered.
    let store = report["source"]["stores"]
        .as_array()
        .unwrap()
        .iter()
        .find(|store| store["path"] == format!("graphs/{GRAPH}/store.oxigraph"))
        .unwrap_or_else(|| panic!("the graph's store is not counted: {report}"))
        .clone();
    let reported = vec![
        (
            "documents".to_string(),
            store["documents"].as_u64().unwrap(),
        ),
        (
            "quads".to_string(),
            store["namedGraphQuads"].as_u64().unwrap(),
        ),
        (
            "subjects".to_string(),
            store["distinctSubjects"].as_u64().unwrap(),
        ),
        (
            "predicates".to_string(),
            store["distinctPredicates"].as_u64().unwrap(),
        ),
        ("graphs".to_string(), store["namedGraphs"].as_u64().unwrap()),
    ];
    assert_eq!(
        reported, source_drill,
        "importer vs the source cell's SPARQL"
    );

    // ---- the move's wake: a real gardend on the object plane, an empty disk.
    let disk = root.child("cloud4-disk").join("profile");
    std::fs::create_dir_all(&disk).unwrap();
    let object_env = env(&[
        ("GARDEN_STORAGE", "object"),
        ("GARDEN_DURABLE_DIR", ""),
        ("GARDEN_OBJECT_STORE", objects.to_str().unwrap()),
        ("GARDEN_CHECKPOINT_POINTER", pointer_file.to_str().unwrap()),
        (
            "GARDEN_JOURNAL_SINK",
            cloud.join("journal").to_str().unwrap(),
        ),
        ("GARDEN_CELL_OWNER", OWNER),
        ("GARDEN_CELL_GRAPH_GENERATION", GENERATION),
        ("GARDEN_NO_UPDATE_CHECK", "1"),
        ("RUST_LOG", "info"),
    ]);
    let mut cell = spawn(
        &root,
        "cloud4",
        &disk,
        &root.child("unused-durable"),
        object_env,
    );
    let api = ready(&root, &disk, &runtime);
    // The dead process's manifest and audit log stayed behind: the woken cell wrote its own.
    let manifest = std::fs::read_to_string(disk.join("loopback.json")).unwrap_or_default();
    assert!(
        !manifest.contains(SIRIN_TOKEN),
        "Sirin's master token reached the woken cell"
    );
    let audit = std::fs::read_to_string(disk.join("loopback-audit.jsonl")).unwrap_or_default();
    assert!(
        !audit.contains(SIRIN_AUDIT),
        "Sirin's audit log reached the woken cell"
    );
    let (_, health) = runtime.block_on(api.health());
    assert_eq!(health["cell"]["checkpoint"]["lastSeq"], 1, "{health}");
    for (id, read) in &source_reads {
        let (status, woken) = runtime.block_on(api.get_document(GRAPH, id));
        assert_eq!(status, StatusCode::OK, "{id}: {woken}");
        assert_eq!(&process::semantic_document(&woken), read, "{id}");
    }
    assert_eq!(drill(&runtime, &api), source_drill, "the woken cell's RDF");

    // It writes on top and its stop checkpoints as sequence 2.
    let (status, reply) =
        runtime.block_on(api.put_document(GRAPH, "made-up-new", "New", "after the move"));
    assert_eq!(status, StatusCode::OK, "{reply}");
    stop(&mut cell, &root);
    let after = pointer(&cloud);
    assert_eq!(after["pointer"]["seq"], 2, "{after}");

    // ---- again: a no-op (the history holds the import); other content: refused.
    let (code, again, stderr) = import(&arg_refs);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(again["outcome"], "already-imported", "{again}");
    assert_eq!(again["pointer"], report["pointer"]);
    std::fs::write(
        restore.join(format!("graphs/{GRAPH}/made-up-extra.json")),
        br#"{"made":"up"}"#,
    )
    .unwrap();
    let (code, _, stderr) = import(&arg_refs);
    assert_eq!(code, Some(10), "{stderr}");
    assert_eq!(pointer(&cloud)["pointer"]["seq"], 2);
}
