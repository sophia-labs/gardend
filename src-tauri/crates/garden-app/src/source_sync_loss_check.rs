//! Does a graph's store show what its source ledger recorded? A read-only
//! check, compiled for tests only.
//!
//! It reads files and opens the store read-only: no engine, no seed walk, no
//! repair. To run it on a folder, give it a COPY of a graph folder (`cp -cR`):
//!
//! ```text
//! SOURCE_LOSS_CHECK_DIR=/path/to/copy scripts/buildbox test -p garden-app \
//!     loss_check_of_a_folder -- --ignored
//! ```
//!
//! It cannot see a write nobody recorded, nor a recorded one whose record a
//! later rebuild erased.
use super::*;

pub(crate) fn inspect(graph_dir: &Path) -> AppResult<Value> {
    let path = ledger_path(graph_dir);
    if !path.is_file() {
        return Ok(json!({ "verdict": "no source ledger" }));
    }
    let ledger = read_json::<SourceLedger>(&path)?;
    let graph_id = ledger.graph_id.as_str();
    let store = oxigraph::store::Store::open_read_only(graph_dir.join("store.oxigraph"))
        .map_err(|error| AppError::rdf(error.to_string()))?;
    let shown = |triple: &Triple, graph: &str| -> AppResult<bool> {
        let line = format!(
            "<{}> <{}> {} <{graph}> .\n",
            triple.0,
            triple.1,
            triple.2.as_nt()
        );
        let quad = RdfParser::from_format(RdfFormat::NQuads)
            .for_slice(line.as_bytes())
            .next()
            .ok_or_else(|| AppError::rdf("empty statement"))?
            .map_err(|error| AppError::rdf(error.to_string()))?;
        store
            .contains(&quad)
            .map_err(|error| AppError::rdf(error.to_string()))
    };

    let (writes_missing, writes_undone, values_differing) =
        authored::recorded_not_shown(&store, graph_dir, &ledger)?;
    // Whole objects only: a statement that differs is a conflict or an edit.
    let (mut objects_missing, mut awaiting_replay) = (Vec::new(), Vec::new());
    for (id, record) in &ledger.operations {
        let (vocab, class, object_id, value) = match &record.operation {
            SourceOperation::CurrentState {
                vocab,
                class,
                object_id,
                record,
                ..
            } => (vocab, class, object_id, record),
            SourceOperation::EventLog {
                vocab,
                class,
                event_id,
                record,
                ..
            } => (vocab, class, event_id, record),
            _ => continue,
        };
        let (_, _, target, desired) = desired_for_record(graph_id, vocab, class, object_id, value)?;
        let mut any = false;
        for triple in &desired {
            any = any || shown(triple, &target)?;
        }
        if !any && record.status == ReceiptStatus::Applied {
            objects_missing.push(id.clone());
        } else if !any {
            awaiting_replay.push(id.clone());
        }
    }
    let mut memory_missing = 0usize;
    let batches = memory_event_batches(&ledger)?;
    for (graph, triples) in
        crate::emporium::memory_events::project_memory_events(graph_id, &batches)
            .map_err(AppError::rdf)?
    {
        for triple in &triples {
            memory_missing += usize::from(!shown(triple, &graph)?);
        }
    }
    let failed_replays = ledger
        .operations
        .iter()
        .filter(|(_, record)| {
            !record.operation.requires_individual_effect() && record.effect_error.is_some()
        })
        .map(|(id, record)| json!({ "operationId": id, "error": record.effect_error }))
        .collect::<Vec<_>>();
    // The Song's own file is no part of the ledger: it says that there is one.
    let song_graph = format!("{}:projection:song", graph_subject(graph_id));
    let song_missing = graph_dir.join("narrative/song.json").is_file()
        && !store
            .contains_named_graph(oxigraph::model::NamedNodeRef::new_unchecked(&song_graph))
            .map_err(|error| AppError::rdf(error.to_string()))?;
    let lost = writes_missing + writes_undone + values_differing + memory_missing > 0
        || !objects_missing.is_empty()
        || song_missing;
    Ok(json!({
        "verdict": if lost { "the store does not show what was recorded" } else { "whole" },
        "graphId": graph_id,
        "recordedStatementsMissing": writes_missing,
        "recordedDeletionsUndone": writes_undone,
        "recordedValueStoresDiffering": values_differing,
        "objectsMissing": objects_missing,
        "memoryStatementsMissing": memory_missing,
        "songMissing": song_missing,
        "objectsAwaitingReplay": awaiting_replay,
        "failedReplays": failed_replays,
        "rebuildInterrupted": authored::RunningRebuild::is_noted(graph_dir),
    }))
}

/// Leave the graph as a rebuild that stopped right after its rewind leaves it:
/// with the note (the process died), or without (an engine that had none).
pub(crate) fn stop_a_rebuild_after_its_rewind(graph_dir: &Path, noted: bool) {
    let mut ledger = read_json::<SourceLedger>(&ledger_path(graph_dir)).unwrap();
    if !noted {
        // Nor did it know the mark.
        ledger.replay_finished = false;
        write_ledger(graph_dir, &ledger).unwrap();
    }
    let store = open_graph_store(graph_dir).unwrap();
    if noted {
        authored::capture_live(&store, graph_dir, &ledger.graph_id)
            .unwrap()
            .only_live(&ledger, &floor_lines(graph_dir, &ledger).unwrap())
            .write(graph_dir)
            .unwrap();
    }
    let checkpoint = ledger.checkpoint.as_ref().unwrap();
    restore_checkpoint(&ledger.graph_id, graph_dir, &store, checkpoint).unwrap();
    clear_ydoc_projection_graphs(&store, &ledger.graph_id).unwrap();
}

#[test]
#[ignore = "reads the folder named by SOURCE_LOSS_CHECK_DIR"]
fn loss_check_of_a_folder() {
    let folder = std::env::var("SOURCE_LOSS_CHECK_DIR").expect("SOURCE_LOSS_CHECK_DIR");
    let report = inspect(Path::new(&folder)).unwrap();
    panic!("REPORT {report:#}"); // a failing test is the one whose output is shown
}
