//! A rebuild the process did not live to finish, and the check that sees one.
use super::super::*;
use super::*;
use crate::source_sync::loss_check::{inspect, stop_a_rebuild_after_its_rewind};

/// Every file under a folder, with its bytes.
fn files(root: &std::path::Path) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
    let (mut found, mut pending) = (std::collections::BTreeMap::new(), vec![root.to_path_buf()]);
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                found.insert(path.clone(), std::fs::read(&path).unwrap());
            }
        }
    }
    found
}

/// The next pull finishes it, unrecorded direct writes included.
#[test]
fn an_interrupted_rebuild_is_finished_by_the_next_pull() {
    with_profile("rb-interrupted", |profile| async move {
        let state = state_for(&profile);
        let incarnation = used_graph(&state).await;
        crate::rdf_service::run_sparql_update_service(
            state.app.clone(),
            crate::rdf_service::SparqlUpdateInput {
                graph_id: GRAPH.into(),
                update: "INSERT DATA { GRAPH <urn:rb:unrouted> { <urn:rb:u> <urn:rb:p> \"unrecorded\" } }".into(),
            },
        )
        .unwrap();
        let before = content(&state);
        stop_a_rebuild_after_its_rewind(&graph_dir_of(&state), true);
        assert!(!before.is_subset(&content(&state)));
        // A write between the death and the pull is kept, too.
        sparql_update(
            &state,
            "INSERT DATA { <urn:rb:late> <urn:rb:p> \"after the death\" }",
        )
        .await;
        let pulled = mcp(&state, "source_pull", json!({"graphId": GRAPH}))
            .await
            .unwrap();
        assert!(pulled["repair"].is_object() && pulled["repair"]["error"].is_null());
        assert_used_graph_is_whole(&state, &before).await;
        assert!(ask(&state, "ASK { GRAPH ?g { <urn:rb:late> ?p ?o } }").await);
        assert_eq!(
            inspect(&graph_dir_of(&state)).unwrap()["rebuildInterrupted"],
            false
        );
        let rebuilt = run(&state, &incarnation, Writer::Rebuild).await;
        assert_eq!(rebuilt["ok"], true, "{rebuilt}");
        assert_used_graph_is_whole(&state, &before).await;
    });
}

/// A graph an older engine left rewound: the check says so and touches nothing,
/// and the next ledger write replays the record instead of erasing it.
#[test]
fn a_graph_left_rewound_is_seen_and_its_record_is_not_erased() {
    with_profile("rb-damaged", |profile| async move {
        let state = state_for(&profile);
        used_graph(&state).await;
        let graph_dir = graph_dir_of(&state);
        let before = content(&state);
        let checked = |what: &str| {
            let on_disk = files(&graph_dir);
            let report = inspect(&graph_dir).unwrap();
            assert!(files(&graph_dir) == on_disk, "the check changed a file");
            eprintln!("DETECTOR {what}: {report}");
            report
        };
        assert_eq!(checked("healthy")["verdict"], "whole");
        stop_a_rebuild_after_its_rewind(&graph_dir, false);
        let damaged = checked("damaged");
        assert_ne!(damaged["verdict"], "whole");
        assert_eq!(damaged["objectsMissing"].as_array().unwrap().len(), 1);
        assert_eq!(damaged["songMissing"], true);
        assert_eq!(bookmark(&state, "bm-after").await["ok"], true);
        assert_used_graph_is_whole(&state, &before).await;
        assert_eq!(checked("after the next ledger write")["verdict"], "whole");
    });
}
