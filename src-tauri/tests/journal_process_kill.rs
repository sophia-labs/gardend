//! A real gardend on the joined plane (`GARDEN_STORAGE=object`, a local object store, pointer
//! file and journal directory), killed with SIGKILL after it confirmed writes over HTTP; a second
//! gardend on an empty disk hydrates and replays, and serves what the first one confirmed
//! (cloud-4 storage design section 6.1, the write-path lane).
//!
//! The first boot keeps the primed profile it finds (no checkpoint and no journal exist yet), so
//! the journal holds a barrier for it: the first confirmed write is strict, its reply waits for
//! the checkpoint the barrier owes. The second confirmed write is in the journal only.

mod support;

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use reqwest::StatusCode;
use support::gardend_process::{self as process, GardendConfig, LoopbackEndpoint, ScratchDir};

const GRAPH: &str = "journal-kill";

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

fn endpoint(root: &ScratchDir, profile: &Path) -> LoopbackEndpoint {
    LoopbackEndpoint::from_profile(profile, Duration::from_secs(60)).unwrap_or_else(|| {
        let logs = root.child("logs");
        let diagnostics = std::fs::read_dir(&logs)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                std::fs::read_to_string(entry.path())
                    .ok()
                    .map(|body| format!("--- {} ---\n{body}", entry.path().display()))
            })
            .collect::<Vec<_>>()
            .join("\n");
        panic!("gardend did not come up:\n{diagnostics}")
    })
}

fn content(document: &serde_json::Value) -> String {
    serde_json::to_string(&process::semantic_document(document)).unwrap()
}

#[test]
fn a_sigkilled_gardend_loses_no_confirmed_write() {
    let root = ScratchDir::new("journal-kill");
    let cloud = root.child("cloud");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let first_profile = root.child("disk-one").join("profile");
    std::fs::create_dir_all(&first_profile).unwrap();
    process::prime_graph(&first_profile, GRAPH);
    let mut first = spawn(&root, "one", first_profile.clone(), &cloud);
    let api = endpoint(&root, &first_profile);
    let (status, one) = runtime.block_on(api.put_document(
        GRAPH,
        "doc-one",
        "One",
        "confirmed behind the boot barrier",
    ));
    assert_eq!(status, StatusCode::OK, "{one}");
    let (status, two) = runtime.block_on(api.put_document(
        GRAPH,
        "doc-two",
        "Two",
        "confirmed in the journal only",
    ));
    assert_eq!(status, StatusCode::OK, "{two}");
    let (_, read_one) = runtime.block_on(api.get_document(GRAPH, "doc-one"));
    let (_, read_two) = runtime.block_on(api.get_document(GRAPH, "doc-two"));
    first.child.kill().expect("SIGKILL the first gardend");
    first.child.wait().expect("reap it");
    let pointer: serde_json::Value =
        serde_json::from_slice(&std::fs::read(cloud.join("pointer.json")).unwrap()).unwrap();
    assert!(
        pointer["pointer"]["journal_watermark"].is_u64(),
        "the strict first write waited for a checkpoint: {pointer}"
    );
    // The first disk is gone with its process: nothing of it can be read again.
    std::fs::remove_dir_all(first_profile.parent().unwrap()).expect("discard the first disk");

    let second_profile = root.child("disk-two").join("profile");
    let _second = spawn(&root, "two", second_profile.clone(), &cloud);
    let api = endpoint(&root, &second_profile);
    let (status, recovered_one) = runtime.block_on(api.get_document(GRAPH, "doc-one"));
    assert_eq!(status, StatusCode::OK, "{recovered_one}");
    assert_eq!(content(&recovered_one), content(&read_one));
    let (status, recovered_two) = runtime.block_on(api.get_document(GRAPH, "doc-two"));
    assert_eq!(status, StatusCode::OK, "{recovered_two}");
    assert_eq!(content(&recovered_two), content(&read_two));
}
