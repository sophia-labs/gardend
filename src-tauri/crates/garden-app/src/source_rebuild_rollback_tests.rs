//! A rebuild finishes, or the graph is as it was.
//!
//! Every ledger write replays the projections over the activation checkpoint
//! (`source_sync::rebuild_source_projections`). These cases drive the real MCP
//! table on a disposable profile, as the file they are nested in does, with no
//! mocks: documents whose text is only in their record (a Song, a list of
//! archived memories), a rebuild that cannot finish, one that is dropped
//! part-way, and one that a process death interrupted.
use super::*;
use crate::app_runtime::Manager;
use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

const SUNG: &str = "a verse sung after the checkpoint";
const STATEMENT: &str = "<urn:rb:hand> <urn:rb:p> \"written by hand\"";

/// The graph's own record (its clocks move with every write) and the seed
/// marker are left out: neither is something anyone wrote.
fn content(state: &Arc<LoopbackState>) -> BTreeSet<String> {
    let root = format!("<urn:mnemosyne:local:graph:{GRAPH}:projection");
    sorted_nquads(&graph_dir_of(state))
        .into_iter()
        .filter(|line| {
            !line.contains(&format!("{root}:graph>")) && !line.contains(&format!("{root}:seed>"))
        })
        .collect()
}

fn ledger_json(state: &Arc<LoopbackState>) -> Value {
    serde_json::from_str(&ledger_text(state)).unwrap()
}

async fn remember(state: &Arc<LoopbackState>, content: &str) {
    let remembered = mcp(
        state,
        "remember",
        json!({"graphId": GRAPH, "content": content, "block_ids": ["block-u"]}),
    )
    .await
    .unwrap();
    assert_ne!(remembered["ok"], false, "{remembered}");
}

async fn bookmark(state: &Arc<LoopbackState>, id: &str) -> Value {
    mcp(
        state,
        "emporium_write",
        json!({"graphId": GRAPH, "vocab": "emporium-bookmark", "records": [{
            "kind": "Bookmark", "localId": id,
            "url": format!("https://example.test/{id}"), "title": format!("bookmark {id}")
        }]}),
    )
    .await
    .unwrap()
}

/// A graph used before and after its first `source_pull`, then sung in.
async fn used_graph(state: &Arc<LoopbackState>) -> String {
    let incarnation = used_graph_without_a_song(state).await;
    mcp(
        state,
        "sing",
        json!({"graphId": GRAPH, "verse": SUNG, "mode": "verse"}),
    )
    .await
    .unwrap();
    incarnation
}

async fn used_graph_without_a_song(state: &Arc<LoopbackState>) -> String {
    remember(state, "the first memory").await;
    assert_eq!(bookmark(state, "bm-one").await["ok"], true);
    let incarnation = activate(state).await;
    remember(state, "the second memory").await;
    assert_eq!(bookmark(state, "bm-two").await["ok"], true);
    sparql_update(state, &format!("INSERT DATA {{ {STATEMENT} }}")).await;
    incarnation
}

/// What the graph shows, by kind, so that a loss names what was lost.
async fn assert_used_graph_is_whole(state: &Arc<LoopbackState>, before: &BTreeSet<String>) {
    let now = content(state);
    let song = |line: &&String| line.contains("geist-song") || line.contains(":projection:song");
    let lost = before.difference(&now).cloned().collect::<Vec<_>>();
    assert!(
        lost.is_empty(),
        "{} statements are gone, {} of them the song's: {lost:#?}",
        lost.len(),
        lost.iter().filter(song).count()
    );
    assert!(ask(state, &format!("ASK {{ GRAPH ?g {{ {STATEMENT} }} }}")).await);
    for expected in [
        "bookmark bm-one",
        "bookmark bm-two",
        "the first memory",
        "the second memory",
    ] {
        assert!(
            now.iter()
                .any(|line| line.contains(&format!("\"{expected}\""))),
            "{expected} is gone"
        );
    }
}

#[derive(Debug, Clone, Copy)]
enum Writer {
    Push,
    Rebuild,
    Emporium,
}

async fn run(state: &Arc<LoopbackState>, incarnation: &str, writer: Writer) -> Value {
    match writer {
        Writer::Push => mcp(
            state,
            "source_push",
            json!({"graphId": GRAPH, "graphIncarnation": incarnation, "operations": [{
                "kind": "valuation", "operationId": "rb-valuation", "valuationEventId": "rb-valuation",
                "documentId": "doc-u", "blockId": "block-u", "importance": 3, "atMs": 1_790_000_000_000_i64
            }]}),
        )
        .await
        .unwrap(),
        Writer::Rebuild => mcp(
            state,
            "source_rebuild",
            json!({"graphId": GRAPH, "graphIncarnation": incarnation}),
        )
        .await
        .unwrap_or_else(|error| json!({"ok": false, "error": error.to_string()})),
        Writer::Emporium => bookmark(state, "bm-three").await,
    }
}

fn a_song_survives(name: &str, writer: Writer) {
    with_profile(name, |profile| async move {
        let state = state_for(&profile);
        let incarnation = used_graph(&state).await;
        let before = content(&state);
        let answer = run(&state, &incarnation, writer).await;
        assert_used_graph_is_whole(&state, &before).await;
        assert_eq!(answer["ok"], true, "{answer}");
    });
}

#[test]
fn a_song_survives_source_push() {
    a_song_survives("rb-song-push", Writer::Push);
}

#[test]
fn a_song_survives_source_rebuild() {
    a_song_survives("rb-song-rebuild", Writer::Rebuild);
}

#[test]
fn a_song_survives_emporium_write() {
    a_song_survives("rb-song-emporium", Writer::Emporium);
}

/// Every kind of document kept only in its record: a Song, a witness's Song, a
/// Songs Archive (a fourth verse ejects the first) and a list of archived
/// memories; with the Song's page open in a room, too.
#[test]
fn every_document_kept_only_in_its_record_is_rebuilt() {
    with_profile("rb-record-only", |profile| async move {
        let state = state_for(&profile);
        let incarnation = used_graph(&state).await;
        for verse in ["two", "three", "four", "five"] {
            mcp(
                &state,
                "sing",
                json!({"graphId": GRAPH, "verse": verse, "mode": "verse"}),
            )
            .await
            .unwrap();
        }
        mcp(
            &state,
            "sing",
            json!({"graphId": GRAPH, "verse": "a witness sings", "mode": "verse",
                "observer_agent_id": "agent-w"}),
        )
        .await
        .unwrap();
        remember(&state, "the third memory").await;
        let archived = mcp(
            &state,
            "archive_memories",
            json!({"graphId": GRAPH, "keep": 1}),
        )
        .await
        .unwrap();
        let archive = archived["archiveDocId"].as_str().unwrap().to_string();
        let graph_dir = graph_dir_of(&state);
        let text = |id: &str| {
            crate::document_service::read_document(state.app.clone(), GRAPH.into(), id.into())
                .unwrap()
                .body
        };
        let documents = [
            "geist-song".to_string(),
            "geist-song-agent-agent-w".to_string(),
            "geist-past-songs".to_string(),
            archive,
        ];
        let texts = documents.iter().map(|id| text(id)).collect::<Vec<_>>();
        assert!(texts.iter().all(|text| !text.is_empty()), "{texts:?}");
        let _open = state
            .app
            .state::<crate::crdt_engine::rooms::RoomRegistry>()
            .get_or_create(
                &format!("doc:{GRAPH}:geist-song"),
                crate::paths::document_ydoc_state_path(&graph_dir, "geist-song"),
            )
            .await
            .unwrap();
        let rebuilt = run(&state, &incarnation, Writer::Rebuild).await;
        assert_eq!(rebuilt["ok"], true, "{rebuilt}");
        // The replay changed nothing, documents included; and a write after it works.
        let before = content(&state);
        let written = run(&state, &incarnation, Writer::Emporium).await;
        assert_eq!(written["ok"], true, "{written}");
        let now = content(&state);
        assert_eq!(
            before.difference(&now).collect::<Vec<_>>(),
            Vec::<&String>::new()
        );
        assert_eq!(
            documents.iter().map(|id| text(id)).collect::<Vec<_>>(),
            texts
        );
    });
}

/// Make the rebuild fail with a real fault: a page's record no longer
/// describes its Y.Doc. The last document in id order, so that most of the
/// replay's Y.Doc half has already run.
fn break_a_page(graph_dir: &std::path::Path) -> impl Fn() {
    let path = graph_dir.join("documents/doc-zero/document.json");
    let whole = std::fs::read(&path).unwrap();
    let mut record: Value = serde_json::from_slice(&whole).unwrap();
    record["body"] = json!("not what the Y.Doc says");
    std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
    move || std::fs::write(&path, &whole).unwrap()
}

#[test]
fn a_rebuild_that_cannot_finish_changes_nothing() {
    with_profile("rb-forced", |profile| async move {
        let state = state_for(&profile);
        let incarnation = used_graph(&state).await;
        mcp(
            &state,
            "value",
            json!({"graphId": GRAPH, "document_id": "doc-u", "block_id": "block-u", "importance": 4}),
        )
        .await
        .unwrap();
        let graph_dir = graph_dir_of(&state);
        let mend = break_a_page(&graph_dir);
        for writer in [Writer::Rebuild, Writer::Push, Writer::Emporium] {
            let store = sorted_nquads(&graph_dir);
            let values = value_files(&graph_dir);
            let ledger = ledger_json(&state);
            let answer = run(&state, &incarnation, writer).await;
            assert_eq!(answer["ok"], false, "{writer:?}: {answer}");
            assert!(
                answer.to_string().contains("source mismatch"),
                "{writer:?} does not say what failed: {answer}"
            );
            assert_eq!(
                sorted_nquads(&graph_dir),
                store,
                "{writer:?}: the store moved"
            );
            assert_eq!(
                value_files(&graph_dir),
                values,
                "{writer:?}: the values moved"
            );
            let after = ledger_json(&state);
            for field in ["checkpoint", "authored", "workflowFoldTriples"] {
                assert_eq!(
                    after[field], ledger[field],
                    "{writer:?}: ledger {field} moved"
                );
            }
            for (id, operation) in ledger["operations"].as_object().unwrap() {
                assert_eq!(
                    &after["operations"][id], operation,
                    "{writer:?}: operation {id}"
                );
            }
        }
        // Once the cause is gone the accepted operations are projected.
        // (The push that failed carried a valuation, so the scores move.)
        let mut before = content(&state);
        before.retain(|line| !line.contains(":projection:salience>"));
        mend();
        let answer = run(&state, &incarnation, Writer::Push).await;
        assert_eq!(answer["ok"], true, "{answer}");
        assert_used_graph_is_whole(&state, &before).await;
        assert!(content(&state)
            .iter()
            .any(|line| line.contains("\"bookmark bm-three\"")));
    });
}

/// The first rebuild that succeeds after one that failed keeps what was
/// recorded in between: no Song here, so only the page's fault is at work.
#[test]
fn recorded_writes_outlive_a_failed_rebuild() {
    with_profile("rb-outlive", |profile| async move {
        let state = state_for(&profile);
        used_graph_without_a_song(&state).await;
        let before = content(&state);
        let mend = break_a_page(&graph_dir_of(&state));
        assert_eq!(bookmark(&state, "bm-failed").await["ok"], false);
        mend();
        assert_eq!(bookmark(&state, "bm-after").await["ok"], true);
        assert_used_graph_is_whole(&state, &before).await;
        assert!(
            ledger_text(&state).contains("written by hand"),
            "erased from the ledger"
        );
    });
}

/// A push whose own operation needs no replay still answers for the replay.
#[test]
fn a_push_says_that_its_rebuild_failed() {
    with_profile("rb-push-says", |profile| async move {
        let state = state_for(&profile);
        let incarnation = used_graph(&state).await;
        let _mend = break_a_page(&graph_dir_of(&state));
        let pushed = mcp(
            &state,
            "source_push",
            json!({"graphId": GRAPH, "graphIncarnation": incarnation, "operations": [
                {"kind": "graphMetadata", "operationId": "rb-meta", "title": "Renamed"}
            ]}),
        )
        .await
        .unwrap();
        assert_eq!(pushed["ok"], false, "{pushed}");
        assert_eq!(pushed["receipts"][0]["status"], "applied", "{pushed}");
        assert!(pushed["projectionError"]
            .as_str()
            .unwrap()
            .contains("source mismatch"));
    });
}

/// One poll of `inner` with only part of tokio's cooperative budget left, so
/// that it suspends at whichever lock spends the last of it; then it is
/// dropped, as when a client goes away in the middle of a call.
struct DroppedWhereTheBudgetEnds<F> {
    inner: Pin<Box<F>>,
    spent: usize,
}

impl<F: Future> Future for DroppedWhereTheBudgetEnds<F> {
    type Output = Option<F::Output>;
    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        for _ in 0..self.spent {
            let _ = std::pin::pin!(tokio::task::consume_budget()).poll(context);
        }
        match self.inner.as_mut().poll(context) {
            Poll::Ready(output) => Poll::Ready(Some(output)),
            Poll::Pending => Poll::Ready(None),
        }
    }
}

/// Wherever a rebuild is dropped, nothing written is gone.
#[test]
fn a_dropped_rebuild_changes_nothing() {
    with_profile("rb-dropped", |profile| async move {
        let state = state_for(&profile);
        let incarnation = used_graph(&state).await;
        // Once, so that every later one reproduces this store exactly.
        assert_eq!(run(&state, &incarnation, Writer::Rebuild).await["ok"], true);
        let graph_dir = graph_dir_of(&state);
        let written = content(&state);
        let before = sorted_nquads(&graph_dir);
        let values = value_files(&graph_dir);
        let note = graph_dir.join("source-sync/rebuild-running.json");
        let mut dropped_inside = 0;
        for spent in 0..128 {
            let mut call = DroppedWhereTheBudgetEnds {
                inner: Box::pin(run(&state, &incarnation, Writer::Rebuild)),
                spent,
            };
            let finished = (&mut call).await.is_some();
            let inside = !finished && note.is_file();
            drop(call);
            dropped_inside += usize::from(inside);
            assert!(!note.is_file(), "the note outlived the call");
            assert!(
                sorted_nquads(&graph_dir) == before,
                "the store moved ({spent} spent)"
            );
            assert!(
                value_files(&graph_dir) == values,
                "the values moved ({spent} spent)"
            );
        }
        eprintln!("DROPPED_INSIDE_A_REBUILD={dropped_inside}");
        assert!(dropped_inside > 0, "no call was dropped inside a rebuild");
        assert_used_graph_is_whole(&state, &written).await;
    });
}

/// A page ahead of its record when a ledger write arrives.
#[test]
fn a_page_being_typed_in_does_not_fail_a_ledger_write() {
    with_profile("rb-typing", |profile| async move {
        let state = state_for(&profile);
        used_graph_without_a_song(&state).await;
        let graph_dir = graph_dir_of(&state);
        let room = state
            .app
            .state::<crate::crdt_engine::rooms::RoomRegistry>()
            .get_or_create(
                &format!("doc:{GRAPH}:doc-u"),
                crate::paths::document_ydoc_state_path(&graph_dir, "doc-u"),
            )
            .await
            .unwrap();
        room.configure_projection_flush(GRAPH.into(), Some("doc-u".into()))
            .unwrap();
        let update = {
            use yrs::updates::decoder::Decode;
            use yrs::{ReadTxn, Text, Transact, WriteTxn, XmlFragment, XmlTextPrelim};
            let state_bytes =
                std::fs::read(crate::paths::document_ydoc_state_path(&graph_dir, "doc-u")).unwrap();
            let doc = yrs::Doc::new();
            let mut txn = doc.transact_mut();
            txn.apply_update(yrs::Update::decode_v1(&state_bytes).unwrap())
                .unwrap();
            let seen = txn.state_vector();
            let fragment = txn.get_or_insert_xml_fragment("content");
            let paragraph = fragment.push_back(&mut txn, yrs::XmlElementPrelim::empty("paragraph"));
            let text = paragraph.push_back(&mut txn, XmlTextPrelim::new(""));
            text.push(&mut txn, "typed just now");
            txn.encode_state_as_update_v1(&seen)
        };
        // The page itself changes: that is the typing.
        let page = ":projection:document:doc-u>";
        let mut before = content(&state);
        before.retain(|line| !line.contains(page));
        room.apply_client_update(&update).await.unwrap();
        let written = bookmark(&state, "bm-typing").await;
        assert_used_graph_is_whole(&state, &before).await;
        assert_eq!(written["ok"], true, "{written}");
        assert!(content(&state)
            .iter()
            .any(|line| line.contains("typed just now")));
    });
}

/// A page made and renamed, and never written in.
#[test]
fn a_renamed_empty_page_does_not_fail_a_ledger_write() {
    with_profile("rb-renamed", |profile| async move {
        let state = state_for(&profile);
        used_graph_without_a_song(&state).await;
        for (tool, arguments) in [
            (
                "create_document",
                json!({"graphId": GRAPH, "documentId": "doc-empty", "title": "Untitled"}),
            ),
            (
                "rename",
                json!({"graphId": GRAPH, "entity_type": "document", "entity_id": "doc-empty",
                       "new_name": "To be written"}),
            ),
            ("flush_crdt", json!({"graphId": GRAPH})),
        ] {
            mcp(&state, tool, arguments).await.unwrap();
        }
        let before = content(&state);
        let written = bookmark(&state, "bm-after").await;
        assert_used_graph_is_whole(&state, &before).await;
        assert_eq!(written["ok"], true, "{written}");
    });
}

/// Retracting an object that only the direct writes hold.
#[test]
fn retracting_a_direct_write_does_not_fail_every_later_ledger_write() {
    with_profile("rb-retract", |profile| async move {
        let state = state_for(&profile);
        used_graph_without_a_song(&state).await;
        let before = content(&state);
        let retracted = mcp(
            &state,
            "emporium_retract",
            json!({"graphId": GRAPH, "subject": "urn:rb:hand", "rationale": "finished"}),
        )
        .await
        .unwrap();
        assert_used_graph_is_whole(&state, &before).await;
        assert_eq!(retracted["sourceSync"]["ok"], true, "{retracted}");
        assert_eq!(bookmark(&state, "bm-later").await["ok"], true);
    });
}

#[path = "source_rebuild_interrupted_tests.rs"]
mod source_rebuild_interrupted_tests;

#[path = "source_rebuild_review_tests.rs"]
mod source_rebuild_review_tests;
