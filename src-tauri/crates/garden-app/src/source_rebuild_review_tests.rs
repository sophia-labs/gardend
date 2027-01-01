//! What an independent review of the rebuild's rollback asked for: each of these
//! lost or invented something before the fix it names.
use super::super::*;
use super::*;
use crate::source_sync::loss_check::stop_a_rebuild_after_its_rewind;
use std::time::Duration;

fn body(state: &Arc<LoopbackState>, id: &str) -> String {
    crate::document_service::read_document(state.app.clone(), GRAPH.into(), id.into())
        .unwrap()
        .body
}

fn unrouted(state: &Arc<LoopbackState>, update: &str) {
    crate::rdf_service::run_sparql_update_service(
        state.app.clone(),
        crate::rdf_service::SparqlUpdateInput {
            graph_id: GRAPH.into(),
            update: update.into(),
        },
    )
    .unwrap();
}

async fn room(state: &Arc<LoopbackState>, id: &str) -> Arc<crate::crdt_engine::rooms::Room> {
    state
        .app
        .state::<crate::crdt_engine::rooms::RoomRegistry>()
        .get_or_create(
            &format!("doc:{GRAPH}:{id}"),
            crate::paths::document_ydoc_state_path(&graph_dir_of(state), id),
        )
        .await
        .unwrap()
}

/// The update that deletes every statement of a subject, graph by graph.
fn erasure(state: &Arc<LoopbackState>, subject: &str) -> String {
    let start = format!("<{subject}> ");
    let deletions = sorted_nquads(&graph_dir_of(state))
        .into_iter()
        .filter(|line| line.starts_with(&start))
        .map(|line| {
            let line = line.trim_end().trim_end_matches('.').trim_end();
            let (triple, graph) = line.rsplit_once(' ').unwrap();
            format!("DELETE DATA {{ GRAPH {graph} {{ {triple} }} }}")
        })
        .collect::<Vec<_>>();
    assert!(!deletions.is_empty());
    deletions.join("; ")
}

fn note_of(state: &Arc<LoopbackState>) -> std::path::PathBuf {
    graph_dir_of(state).join("source-sync/rebuild-running.json")
}

/// A call dropped while the rebuild is at the Song's open page.
#[test]
fn a_rebuild_dropped_at_the_open_song_page_keeps_the_song() {
    with_profile("pr-1", |profile| async move {
        let state = state_for(&profile);
        let incarnation = used_graph(&state).await;
        assert_eq!(run(&state, &incarnation, Writer::Rebuild).await["ok"], true);
        let room = room(&state, "geist-song").await;
        let text = body(&state, "geist-song");
        assert!(text.contains(SUNG));
        assert!(!room.needs_projection_flush());
        let first = room.lock_projection_flush().await;
        let mut call = Box::pin(run(&state, &incarnation, Writer::Push));
        assert!(tokio::time::timeout(Duration::from_secs(4), &mut call)
            .await
            .is_err());
        let mut again = Box::pin(room.lock_projection_flush());
        assert!(tokio::time::timeout(Duration::from_millis(20), &mut again)
            .await
            .is_err());
        drop(first);
        let second =
            tokio::select! { guard = &mut again => guard, _ = &mut call => panic!("finished") };
        if !room.needs_projection_flush() {
            assert!(tokio::time::timeout(Duration::from_secs(6), &mut call)
                .await
                .is_err());
        }
        drop(call);
        drop(second);
        assert_eq!(body(&state, "geist-song"), text, "right after the drop");
        let written = bookmark(&state, "bm-after").await;
        assert_eq!(
            body(&state, "geist-song"),
            text,
            "the next ledger write emptied the Song's page"
        );
    });
}

/// The Song's page is renamed while its room waits for a projection.
#[test]
fn renaming_the_open_song_page_keeps_the_song() {
    with_profile("rv-title", |profile| async move {
        let state = state_for(&profile);
        used_graph(&state).await;
        let room = room(&state, "geist-song").await;
        room.force_projection_rebuild();
        crate::crdt_engine::document_ops::sync_room_document_title(
            &state.app,
            GRAPH,
            "geist-song",
            "Renamed",
            &room,
            "rv-title",
        )
        .await
        .unwrap();
        let page = crate::document_service::read_document(
            state.app.clone(),
            GRAPH.into(),
            "geist-song".into(),
        )
        .unwrap();
        assert_eq!(page.title, "Renamed");
        assert!(
            page.body.contains(SUNG),
            "the rename emptied the Song's page"
        );
    });
}

/// Left rewound by an older engine, with no emporium object and one direct
/// write since.
#[test]
fn a_rewound_graph_that_was_written_to_since_keeps_its_record() {
    with_profile("pr-2", |profile| async move {
        let state = state_for(&profile);
        activate_with_an_operation(&state).await;
        sparql_update(&state, &format!("INSERT DATA {{ {STATEMENT} }}")).await;
        mcp(
            &state,
            "sing",
            json!({"graphId": GRAPH, "verse": SUNG, "mode": "verse"}),
        )
        .await
        .unwrap();
        stop_a_rebuild_after_its_rewind(&graph_dir_of(&state), false);
        assert!(!ask(&state, &format!("ASK {{ GRAPH ?g {{ {STATEMENT} }} }}")).await);
        assert!(ledger_text(&state).contains("written by hand"));
        sparql_update(&state, "INSERT DATA { <urn:rb:late> <urn:rb:p> \"since\" }").await;
        let written = bookmark(&state, "bm-after").await;
        assert!(
            ledger_text(&state).contains("written by hand"),
            "erased from the ledger"
        );
        assert!(ask(&state, &format!("ASK {{ GRAPH ?g {{ {STATEMENT} }} }}")).await);
    });
}

/// Older engines recorded the Song page's statements in the overlay.
#[test]
fn an_old_overlay_does_not_bring_back_an_ejected_verse() {
    with_profile("pr-3", |profile| async move {
        let state = state_for(&profile);
        used_graph(&state).await;
        let page = format!("<urn:mnemosyne:local:graph:{GRAPH}:projection:document:geist-song>");
        let lines = |state: &Arc<LoopbackState>| {
            sorted_nquads(&graph_dir_of(state))
                .into_iter()
                .filter(|line| line.contains(&page))
                .collect::<BTreeSet<_>>()
        };
        let old = lines(&state);
        assert!(old.iter().any(|line| line.contains(SUNG)));
        let path = graph_dir_of(&state).join("source-sync/ledger.json");
        let mut ledger = ledger_json(&state);
        let added = ledger["authored"]["added"].as_array_mut().unwrap();
        added.extend(old.iter().map(|line| json!(line)));
        added.sort_by_key(|line| line.as_str().unwrap().to_string());
        std::fs::write(&path, serde_json::to_vec(&ledger).unwrap()).unwrap();
        for verse in ["two", "three", "four", "five"] {
            mcp(
                &state,
                "sing",
                json!({"graphId": GRAPH, "verse": verse, "mode": "verse"}),
            )
            .await
            .unwrap();
        }
        assert!(!body(&state, "geist-song").contains(SUNG));
        let current = lines(&state);
        assert!(!current.iter().any(|line| line.contains(SUNG)));
        assert_eq!(bookmark(&state, "bm-after").await["ok"], true);
        let after = lines(&state);
        assert_eq!(bookmark(&state, "bm-again").await["ok"], true);
        assert_eq!(
            after.difference(&current).collect::<Vec<_>>(),
            Vec::<&String>::new()
        );
    });
}

/// Retracting an object that no ledger write or recorded write holds yet.
#[test]
fn retracting_an_unrecorded_object_marks_it() {
    with_profile("pr-4", |profile| async move {
        let state = state_for(&profile);
        used_graph_without_a_song(&state).await;
        unrouted(
            &state,
            "INSERT DATA { GRAPH <urn:rb:unrouted> { <urn:rb:u> <urn:rb:p> \"unrecorded\" } }",
        );
        let answer = mcp(
            &state,
            "emporium_retract",
            json!({"graphId": GRAPH, "subject": "urn:rb:u", "rationale": "finished"}),
        )
        .await
        .unwrap();
        assert!(
            ask(
                &state,
                "ASK { GRAPH ?g { <urn:rb:u> <urn:rb:p> \"unrecorded\" } }"
            )
            .await,
            "retracting the object erased it"
        );
        let marked = "ASK { GRAPH ?g { <urn:rb:u> ?p \"finished\" } }";
        assert!(ask(&state, marked).await, "no mark on the object");
        assert_eq!(bookmark(&state, "bm-after").await["ok"], true);
        assert!(ask(&state, marked).await);
        assert!(
            ask(
                &state,
                "ASK { GRAPH ?g { <urn:rb:u> <urn:rb:p> \"unrecorded\" } }"
            )
            .await
        );
    });
}

/// A page whose faces are behind (as a boot replay leaves it) and a failed
/// rebuild.
#[test]
fn a_failed_rebuild_does_not_vouch_for_faces_it_took_back() {
    with_profile("pr-5", |profile| async move {
        let state = state_for(&profile);
        used_graph_without_a_song(&state).await;
        let graph_dir = graph_dir_of(&state);
        let behind = |id: &str| {
            let history = graph_dir.join("documents").join(id).join("history");
            for file in ["projection-stamp.json", "tail-commit.json"] {
                let _ = std::fs::remove_file(history.join(file));
            }
            state
                .app
                .state::<crate::crdt_engine::rooms::RoomRegistry>()
                .evict_room(&format!("doc:{GRAPH}:{id}"));
            let store = crate::rdf_service::open_graph_store(&graph_dir).unwrap();
            let graph = oxigraph::model::NamedNode::new(format!(
                "urn:mnemosyne:local:graph:{GRAPH}:projection:document:{id}"
            ))
            .unwrap();
            store.clear_graph(graph.as_ref()).unwrap();
        };
        let shown = |id: &str| {
            format!(
            "ASK {{ GRAPH <urn:mnemosyne:local:graph:{GRAPH}:projection:document:{id}> {{ ?s ?p ?o }} }}")
        };
        behind("doc-i");
        assert!(
            ask(&state, &shown("doc-i")).await,
            "control: a read brings a page that is behind up"
        );
        let open = room(&state, "doc-i").await;
        crate::crdt_engine::flush_ops::complete_live_document_projections(&state.app, GRAPH).await;
        assert!(!open.needs_projection_flush());
        behind("doc-u");
        let mend = break_a_page(&graph_dir);
        assert_eq!(bookmark(&state, "bm-fails").await["ok"], false);
        assert!(
            open.needs_projection_flush(),
            "an open page is still taken for projected"
        );
        mend();
        assert!(
            ask(&state, &shown("doc-u")).await,
            "the page's faces stay missing after the failed rebuild"
        );
    });
}

/// A rebuild that failed and was undone; then a writer nobody records replaces a
/// statement.
#[test]
fn a_rolled_back_failure_is_not_a_rewound_store() {
    with_profile("pr-6", |profile| async move {
        let state = state_for(&profile);
        used_graph_without_a_song(&state).await;
        unrouted(
            &state,
            "INSERT DATA { GRAPH <urn:rb:runs> { <urn:rb:run> <urn:rb:status> \"running\" } }",
        );
        assert_eq!(bookmark(&state, "bm-adopts").await["ok"], true);
        let mend = break_a_page(&graph_dir_of(&state));
        assert_eq!(bookmark(&state, "bm-fails").await["ok"], false);
        mend();
        unrouted(
            &state,
            "DELETE DATA { GRAPH <urn:rb:runs> { <urn:rb:run> <urn:rb:status> \"running\" } }; \
            INSERT DATA { GRAPH <urn:rb:runs> { <urn:rb:run> <urn:rb:status> \"done\" } }",
        );
        assert_eq!(bookmark(&state, "bm-after").await["ok"], true);
        assert!(
            ask(
                &state,
                "ASK { GRAPH ?g { <urn:rb:run> <urn:rb:status> \"done\" } }"
            )
            .await
        );
        assert!(
            !ask(
                &state,
                "ASK { GRAPH ?g { <urn:rb:run> <urn:rb:status> \"running\" } }"
            )
            .await,
            "the replaced statement came back beside the new one"
        );
    });
}

/// A note that cannot be read.
#[test]
fn a_torn_note_does_not_stop_every_ledger_write() {
    with_profile("pr-8", |profile| async move {
        let state = state_for(&profile);
        used_graph_without_a_song(&state).await;
        let note = graph_dir_of(&state).join("source-sync/rebuild-running.json");
        std::fs::write(&note, "{\"rdf\": [").unwrap();
        let one = bookmark(&state, "bm-a").await;
        let two = bookmark(&state, "bm-b").await;
        assert_eq!(two["ok"], true);
    });
}

/// A frame that lands while the rebuild is at that very page.
#[test]
fn typing_during_a_rebuild_does_not_fail_it() {
    with_profile("pr-11", |profile| async move {
        let state = state_for(&profile);
        let incarnation = used_graph_without_a_song(&state).await;
        let room = room(&state, "doc-u").await;
        crate::crdt_engine::flush_ops::complete_live_document_projections(&state.app, GRAPH).await;
        let before = content(&state);
        let first = room.lock_projection_flush().await;
        let mut call = Box::pin(run(&state, &incarnation, Writer::Push));
        assert!(tokio::time::timeout(Duration::from_secs(4), &mut call)
            .await
            .is_err());
        let mut again = Box::pin(room.lock_projection_flush());
        assert!(tokio::time::timeout(Duration::from_millis(20), &mut again)
            .await
            .is_err());
        drop(first);
        let second =
            tokio::select! { guard = &mut again => guard, _ = &mut call => panic!("finished") };
        if !room.needs_projection_flush() {
            assert!(tokio::time::timeout(Duration::from_secs(6), &mut call)
                .await
                .is_err());
        }
        let update = {
            use yrs::updates::decoder::Decode;
            use yrs::{ReadTxn, Text, Transact, WriteTxn, XmlFragment, XmlTextPrelim};
            let bytes = std::fs::read(crate::paths::document_ydoc_state_path(
                &graph_dir_of(&state),
                "doc-u",
            ))
            .unwrap();
            let doc = yrs::Doc::new();
            let mut txn = doc.transact_mut();
            txn.apply_update(yrs::Update::decode_v1(&bytes).unwrap())
                .unwrap();
            let seen = txn.state_vector();
            let fragment = txn.get_or_insert_xml_fragment("content");
            let paragraph = fragment.push_back(&mut txn, yrs::XmlElementPrelim::empty("paragraph"));
            let text = paragraph.push_back(&mut txn, XmlTextPrelim::new(""));
            text.push(&mut txn, "typed meanwhile");
            txn.encode_state_as_update_v1(&seen)
        };
        room.apply_client_update(&update).await.unwrap();
        drop(second);
        let answer = call.await;
        let mut kept = before.clone();
        kept.retain(|line| {
            !line.contains(":projection:document:doc-u>") && !line.contains(":projection:salience>")
        });
        assert_used_graph_is_whole(&state, &kept).await;
        assert_eq!(bookmark(&state, "bm-after").await["ok"], true);
        assert!(content(&state)
            .iter()
            .any(|line| line.contains("typed meanwhile")));
        assert_eq!(
            answer["ok"], true,
            "typing during the rebuild failed the ledger write"
        );
    });
}

/// Retracting an object made by a recorded direct write.
#[test]
fn a_retracted_direct_write_is_marked() {
    with_profile("pr-15", |profile| async move {
        let state = state_for(&profile);
        used_graph_without_a_song(&state).await;
        let answer = mcp(
            &state,
            "emporium_retract",
            json!({"graphId": GRAPH, "subject": "urn:rb:hand", "rationale": "finished"}),
        )
        .await
        .unwrap();
        assert_eq!(
            answer["sourceSync"]["projection"]["retractions"]["withoutTarget"],
            json!([]),
            "{answer}"
        );
        assert!(
            ask(&state, "ASK { GRAPH ?g { <urn:rb:hand> ?p \"finished\" } }").await,
            "no mark on the object"
        );
        assert_eq!(bookmark(&state, "bm-after").await["ok"], true);
        let authored = ledger_json(&state)["authored"].to_string();
        assert!(
            !authored.contains("finished"),
            "the mark is the ledger's, not a direct write"
        );
    });
}

/// The rebuild that takes up an interrupted one fails too.
#[test]
fn a_resumed_rebuild_that_fails_keeps_the_note() {
    with_profile("pr-20", |profile| async move {
        let state = state_for(&profile);
        used_graph_without_a_song(&state).await;
        unrouted(
            &state,
            "INSERT DATA { GRAPH <urn:rb:unrouted> { <urn:rb:u> <urn:rb:p> \"unrecorded\" } }",
        );
        let before = content(&state);
        stop_a_rebuild_after_its_rewind(&graph_dir_of(&state), true);
        let mend = break_a_page(&graph_dir_of(&state));
        assert_eq!(bookmark(&state, "bm-fails").await["ok"], false);
        assert!(
            note_of(&state).is_file(),
            "the interrupted rebuild was forgotten"
        );
        mend();
        assert_eq!(bookmark(&state, "bm-after").await["ok"], true);
        assert_used_graph_is_whole(&state, &before).await;
        assert!(!note_of(&state).is_file());
    });
}

/// The retracted object was deleted since: there is nothing to mark, and the
/// ledger goes on.
#[test]
fn a_retraction_whose_object_is_gone_does_not_stop_the_rebuild() {
    with_profile("rv-gone", |profile| async move {
        let state = state_for(&profile);
        used_graph_without_a_song(&state).await;
        mcp(
            &state,
            "emporium_retract",
            json!({"graphId": GRAPH, "subject": "urn:rb:hand", "rationale": "finished"}),
        )
        .await
        .unwrap();
        sparql_update(&state, &erasure(&state, "urn:rb:hand")).await;
        assert!(!ask(&state, "ASK { GRAPH ?g { <urn:rb:hand> ?p ?o } }").await);
        let written = bookmark(&state, "bm-after").await;
        assert_eq!(written["ok"], true, "{written}");
        assert_eq!(
            written["sourceSync"]["projection"]["retractions"]["withoutTarget"]
                .as_array()
                .unwrap()
                .len(),
            1,
            "{written}"
        );
    });
}

/// A rebuild that fails after it has adopted a live difference: the ledger does
/// not keep the adoption.
#[test]
fn a_rebuild_that_fails_after_adoption_leaves_the_ledger() {
    with_profile("rv-adopted", |profile| async move {
        let state = state_for(&profile);
        used_graph_without_a_song(&state).await;
        unrouted(
            &state,
            "INSERT DATA { GRAPH <urn:rb:unrouted> { <urn:rb:u> <urn:rb:p> \"unrecorded\" } }",
        );
        let (authored, store) = (ledger_json(&state)["authored"].clone(), content(&state));
        let asked = &crate::source_sync::FAIL_AFTER_ADOPTION;
        *asked.lock().unwrap() = Some(graph_dir_of(&state));
        let failed = bookmark(&state, "bm-fails").await;
        *asked.lock().unwrap() = None;
        assert_eq!(failed["ok"], false, "{failed}");
        assert_eq!(ledger_json(&state)["authored"], authored);
        assert!(content(&state) == store);
        assert_eq!(bookmark(&state, "bm-after").await["ok"], true);
        assert!(ledger_text(&state).contains("unrecorded"));
    });
}

/// A healthy graph on the day of the upgrade: no mark yet, and writers nobody
/// recorded have been at it. What they added or deleted stands, except the
/// deletion of a recorded statement, which looks like a loss: that rebuild
/// brings it back, and says so. It stays until deleted again, and then it stays
/// deleted.
#[test]
fn a_healthy_graph_without_the_mark() {
    with_profile("rv-unmarked", |profile| async move {
        let state = state_for(&profile);
        unrouted(
            &state,
            "INSERT DATA { GRAPH <urn:rb:g> { <urn:rb:floor> <urn:rb:p> \"before activation\" } }",
        );
        used_graph_without_a_song(&state).await;
        let ledger_file = graph_dir_of(&state).join("source-sync/ledger.json");
        let mut ledger = ledger_json(&state);
        assert_eq!(ledger["replayFinished"], true, "premise: the mark is set");
        ledger.as_object_mut().unwrap().remove("replayFinished");
        std::fs::write(&ledger_file, serde_json::to_vec(&ledger).unwrap()).unwrap();
        let hand = format!("ASK {{ GRAPH ?g {{ {STATEMENT} }} }}");
        let floor = "ASK { GRAPH ?g { <urn:rb:floor> ?p ?o } }";
        assert!(ask(&state, &hand).await && ask(&state, floor).await);
        unrouted(&state, &erasure(&state, "urn:rb:hand"));
        unrouted(&state, &erasure(&state, "urn:rb:floor"));
        unrouted(
            &state,
            "INSERT DATA { GRAPH <urn:rb:g> { <urn:rb:new> <urn:rb:p> \"added\" } }",
        );

        let first = bookmark(&state, "bm-first").await;
        let report = &first["sourceSync"]["projection"]["authored"];
        assert_eq!(first["ok"], true, "{first}");
        assert!(
            !ask(&state, floor).await,
            "an unrecorded deletion was undone"
        );
        assert!(ask(&state, "ASK { GRAPH ?g { <urn:rb:new> ?p ?o } }").await);
        assert!(
            ask(&state, &hand).await,
            "a recorded statement was dropped from the record"
        );
        assert_eq!(report["broughtBack"], 1, "{report}");
        assert!(report["broughtBackLines"][0]
            .as_str()
            .unwrap()
            .contains("written by hand"));

        unrouted(&state, &erasure(&state, "urn:rb:hand"));
        let second = bookmark(&state, "bm-second").await;
        assert_eq!(
            second["sourceSync"]["projection"]["authored"]["broughtBack"], 0,
            "{second}"
        );
        assert!(!ask(&state, &hand).await, "deleted twice, and back again");
    });
}

/// As an engine that did not know the mark leaves the ledger.
fn unmark(state: &Arc<LoopbackState>) {
    let mut ledger = ledger_json(state);
    ledger.as_object_mut().unwrap().remove("replayFinished");
    std::fs::write(
        graph_dir_of(state).join("source-sync/ledger.json"),
        serde_json::to_vec(&ledger).unwrap(),
    )
    .unwrap();
}

fn set_user_importance(state: &Arc<LoopbackState>, to: f64) {
    let path = graph_dir_of(state).join("values/block-values.json");
    let mut values = commons_values(state);
    values["blocks"]["doc-u:block-u"]["userImportance"] = json!(to);
    std::fs::write(path, serde_json::to_vec(&values).unwrap()).unwrap();
}

async fn put_user_importance(state: &Arc<LoopbackState>, to: u8) {
    let (status, body) = send_json(
        state,
        "PUT",
        &format!("/salience/{GRAPH}/blocks/user-value"),
        json!({"documentId": "doc-u", "blockId": "block-u", "importance": to}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

const FLOOR_LINE: &str = "GRAPH <urn:rb:g> { <urn:rb:x> <urn:rb:p> \"floor line\" }";

/// A statement whose deletion was recorded, added again by a writer nobody
/// recorded: the live store wins with the mark, the record without it.
#[test]
fn an_unrecorded_re_add_of_a_recorded_deletion() {
    with_profile("rv-readd", |profile| async move {
        let state = state_for(&profile);
        unrouted(&state, &format!("INSERT DATA {{ {FLOOR_LINE} }}"));
        used_graph_without_a_song(&state).await;
        let shown = format!("ASK {{ {FLOOR_LINE} }}");
        sparql_update(&state, &format!("DELETE DATA {{ {FLOOR_LINE} }}")).await;
        unrouted(&state, &format!("INSERT DATA {{ {FLOOR_LINE} }}"));
        assert_eq!(bookmark(&state, "a").await["ok"], true);
        assert!(ask(&state, &shown).await, "with the mark the re-add stands");
        sparql_update(&state, &format!("DELETE DATA {{ {FLOOR_LINE} }}")).await;
        unmark(&state);
        unrouted(&state, &format!("INSERT DATA {{ {FLOOR_LINE} }}"));
        assert_eq!(bookmark(&state, "b").await["ok"], true);
        assert!(
            !ask(&state, &shown).await,
            "without the mark the recorded deletion wins"
        );
        unrouted(&state, &format!("INSERT DATA {{ {FLOOR_LINE} }}"));
        assert_eq!(bookmark(&state, "c").await["ok"], true);
        assert!(ask(&state, &shown).await, "once only");
    });
}

/// A recorded value setting, changed by a writer nobody recorded.
#[test]
fn recorded_values_win_without_the_mark() {
    with_profile("rv-values", |profile| async move {
        let state = state_for(&profile);
        used_graph_without_a_song(&state).await;
        put_user_importance(&state, 5).await;
        let now = |state: &Arc<LoopbackState>| {
            commons_values(state)["blocks"]["doc-u:block-u"]["userImportance"].as_f64()
        };
        assert_eq!(now(&state), Some(5.0));
        unmark(&state);
        set_user_importance(&state, 2.0);
        assert_eq!(bookmark(&state, "a").await["ok"], true);
        assert_eq!(
            now(&state),
            Some(5.0),
            "without the mark the recorded setting wins"
        );
        set_user_importance(&state, 2.0);
        assert_eq!(bookmark(&state, "b").await["ok"], true);
        assert_eq!(
            now(&state),
            Some(2.0),
            "with the mark the live one is adopted"
        );
    });
}

/// The process dies in the second of `source_rebuild`'s two passes.
#[test]
fn a_death_in_the_second_pass_keeps_what_the_first_adopted() {
    with_profile("rv-pass2", |profile| async move {
        let state = state_for(&profile);
        let incarnation = used_graph_without_a_song(&state).await;
        unrouted(
            &state,
            "INSERT DATA { GRAPH <urn:rb:unrouted> { <urn:rb:u> <urn:rb:p> \"unrecorded\" } }",
        );
        let dir = graph_dir_of(&state).join("source-sync");
        std::fs::write(dir.join("probe"), b"").unwrap();
        run(&state, &incarnation, Writer::Rebuild).await;
        std::fs::remove_file(dir.join("probe")).unwrap();
        std::fs::copy(dir.join("ledger.pass2"), dir.join("ledger.json")).unwrap();
        stop_a_rebuild_after_its_rewind(&graph_dir_of(&state), true);
        std::fs::copy(dir.join("note.pass2"), dir.join("rebuild-running.json")).unwrap();
        assert_eq!(bookmark(&state, "after").await["ok"], true);
        assert!(
            ask(&state, "ASK { GRAPH ?g { <urn:rb:u> ?p ?o } }").await,
            "lost with the process"
        );
    });
}

/// A ledger without an operation, and a death between clearing and writing the
/// value files.
#[test]
fn the_floor_is_not_retaken_from_a_half_rewound_graph() {
    with_profile("rv-floor", |profile| async move {
        let state = state_for(&profile);
        put_user_importance(&state, 5).await;
        let path = graph_dir_of(&state).join("values/block-values.json");
        let mut values = commons_values(&state);
        let block = &mut values["blocks"]["doc-u:block-u"];
        block["rawImportanceSum"] = json!(3.0);
        block["importanceCount"] = json!(1);
        std::fs::write(&path, serde_json::to_vec(&values).unwrap()).unwrap();
        let incarnation = activate(&state).await;
        let first = run(&state, &incarnation, Writer::Rebuild).await;
        let raw = |state: &Arc<LoopbackState>| {
            graph_dir_of(state)
                .join("values/block-values.json")
                .is_file()
                .then(|| {
                    commons_values(state)["blocks"]["doc-u:block-u"]["rawImportanceSum"].as_f64()
                })
                .flatten()
        };
        assert_eq!(raw(&state), Some(3.0), "premise {first}");
        assert_eq!(
            ledger_json(&state)["operations"]
                .as_object()
                .map_or(0, |o| o.len()),
            0,
            "premise"
        );
        stop_a_rebuild_after_its_rewind(&graph_dir_of(&state), true);
        std::fs::remove_dir_all(graph_dir_of(&state).join("values")).unwrap();
        run(&state, &incarnation, Writer::Rebuild).await;
        assert_eq!(
            raw(&state),
            Some(3.0),
            "the values are gone from the floor, too"
        );
    });
}

/// An unrecorded replacement of a recorded value, without the mark: both are
/// shown, and stay, until someone deletes the old one.
#[test]
fn a_replaced_value_and_its_replacement_both_stay_without_the_mark() {
    with_profile("rv-both", |profile| async move {
        let state = state_for(&profile);
        used_graph_without_a_song(&state).await;
        let is = |v: &str| format!("GRAPH <urn:rb:g> {{ <urn:rb:run> <urn:rb:status> \"{v}\" }}");
        sparql_update(&state, &format!("INSERT DATA {{ {} }}", is("running"))).await;
        unmark(&state);
        unrouted(
            &state,
            &format!(
                "DELETE DATA {{ {} }}; INSERT DATA {{ {} }}",
                is("running"),
                is("succeeded")
            ),
        );
        for id in ["a", "b"] {
            assert_eq!(bookmark(&state, id).await["ok"], true);
            assert!(
                ask(&state, &format!("ASK {{ {} }}", is("running"))).await,
                "{id}: running"
            );
            assert!(
                ask(&state, &format!("ASK {{ {} }}", is("succeeded"))).await,
                "{id}: succeeded"
            );
        }
    });
}

/// Left rewound by an older engine; the first rebuild here fails.
#[test]
fn a_failed_first_rebuild_does_not_set_the_mark() {
    with_profile("rv-first", |profile| async move {
        let state = state_for(&profile);
        used_graph_without_a_song(&state).await;
        let dir = graph_dir_of(&state);
        stop_a_rebuild_after_its_rewind(&dir, false);
        let mend = break_a_page(&dir);
        assert_eq!(bookmark(&state, "a").await["ok"], false);
        assert!(
            ledger_json(&state)["replayFinished"].is_null(),
            "marked by a failure"
        );
        mend();
        assert_eq!(bookmark(&state, "b").await["ok"], true);
        assert!(
            ask(&state, &format!("ASK {{ GRAPH ?g {{ {STATEMENT} }} }}")).await,
            "the record was erased"
        );
        assert_eq!(ledger_json(&state)["replayFinished"], true);
    });
}

/// A workspace change whose index pass is still owed, as a stopping cell leaves
/// it for the next start, and a rebuild that fails first: the workspace is not
/// taken for indexed, and the pass still runs.
#[test]
fn a_failed_rebuild_leaves_an_owed_workspace_pass_owed() {
    with_profile("rv-workspace", |profile| async move {
        let state = state_for(&profile);
        used_graph_without_a_song(&state).await;
        let graph_dir = graph_dir_of(&state);
        let key = format!("workspace:{GRAPH}");
        let sidecar = crate::ydoc_paths::workspace_ydoc_state_path(&graph_dir);
        let registry = state.app.state::<crate::crdt_engine::rooms::RoomRegistry>();
        let open = || registry.get_or_create(&key, sidecar.clone());
        let shown = "ASK { GRAPH ?g { ?s ?p \"Owed shelf\" } }";
        let update = {
            use yrs::{Any, Map, MapPrelim, ReadTxn, StateVector, Transact, WriteTxn};
            let doc = yrs::Doc::new();
            let mut txn = doc.transact_mut();
            let folders = txn.get_or_insert_map("folders");
            let row = folders.insert(&mut txn, "owed-shelf", MapPrelim::default());
            row.insert(&mut txn, "name", "Owed shelf");
            row.insert(&mut txn, "parentId", Any::Null);
            row.insert(&mut txn, "section", "documents");
            row.insert(&mut txn, "order", 1.0);
            txn.encode_state_as_update_v1(&StateVector::default())
        };
        // In the room that the process leaves behind, and in no index. The
        // first room has no flush target, so nothing is scheduled for it.
        registry.evict_room(&key);
        let left = open().await.unwrap();
        left.apply_client_update(&update).await.unwrap();
        left.flush_state_if_dirty(true).await.unwrap();
        drop(left);
        registry.evict_room(&key);
        assert!(!ask(&state, shown).await, "premise: the pass is owed");

        // The next start: a ledger write opens the workspace, and fails.
        let mend = break_a_page(&graph_dir);
        assert_eq!(bookmark(&state, "bm-fails").await["ok"], false);
        mend();
        let room = registry.peek(&key).await.expect("the rebuild opened it");
        assert!(!ask(&state, shown).await, "premise: its RDF was taken back");
        assert!(
            room.needs_projection_flush(),
            "the workspace is taken for indexed"
        );
        // What opening the workspace's socket does.
        room.configure_projection_flush(GRAPH.into(), None).unwrap();
        room.schedule_projection_flush(state.app.clone());
        tokio::time::timeout(Duration::from_secs(10), async {
            while !ask(&state, shown).await {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the owed pass never ran");
    });
}

/// A push made only of document operations needs no replay of its own, but it
/// finishes an interrupted one.
#[test]
fn a_document_push_finishes_an_interrupted_rebuild() {
    with_profile("rv-doc-push", |profile| async move {
        let state = state_for(&profile);
        let incarnation = used_graph_without_a_song(&state).await;
        let before = content(&state);
        stop_a_rebuild_after_its_rewind(&graph_dir_of(&state), true);
        assert!(!before.is_subset(&content(&state)), "premise");
        let pushed = mcp(
            &state,
            "source_push",
            json!({"graphId": GRAPH, "graphIncarnation": incarnation, "operations": [
                {"kind": "documentLifecycle", "operationId": "rv-create", "action": "create",
                 "documentId": "doc-pushed", "title": "Pushed",
                 "newDocumentIncarnation": uuid::Uuid::new_v4().to_string()}
            ]}),
        )
        .await
        .unwrap();
        assert_eq!(pushed["ok"], true, "{pushed}");
        assert!(!note_of(&state).is_file(), "still interrupted: {pushed}");
        assert_used_graph_is_whole(&state, &before).await;
    });
}
