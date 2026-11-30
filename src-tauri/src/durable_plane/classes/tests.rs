//! The classification, path by path, for every file kind the source writes (the census of a
//! real profile is `durable_plane::engine_tests::files_census_*`).

use super::{classify, in_object_checkpoint, is_process_local, journaled, PathClass};

const G: &str = "graphs/g1";

fn class(rel: &str) -> Option<PathClass> {
    classify(rel)
}

#[test]
fn process_local_files_are_named_and_never_journaled_or_checkpointed() {
    for rel in [
        "loopback.json",
        "loopback-audit.jsonl",
        ".lock",
        "hosted-mode-config.json",
        "hosted-credentials.json",
        "window-settings.json",
        "selfhost-key.json",
        "worklog/.jsonl-locks/crdt-operations.jsonl/.lock",
        "models/semantic/model.onnx",
        ".graph-staging/notes-46ab88edb8bf4a5f81c97ae174d7767a/graph.json",
        ".graph-staging/locks/notes.lock",
        ".graph-trash/old/graph.json",
        "pending-uploads/upload-1.bin",
        "services/chat.supervisor.json",
        "services/matrix.needs-owner",
        ".folder-duplicates/0a1b2c/g1/graph.json",
        ".folder-duplicates/0a1b2c/g1/store.oxigraph/000010.sst",
        "graphs/g1/.graph-record-lock/.lock",
        "graphs/g1/.history-locks/doc-a/.lock",
        "graphs/g1/pending-uploads/upload-2.bin",
        "graphs/g1/images/img-1/original/access-token.json",
        "graphs/g1/documents/doc-a/.document.json.tmp-12-34",
        "graphs/g1/documents/doc-a/document.json.journal-tmp",
        "graphs/g1/documents/doc-a/document.json.journal-part",
        "worklog/crdt-operations.jsonl.tmp",
    ] {
        assert_eq!(class(rel), Some(PathClass::ProcessLocal), "{rel}");
        assert!(is_process_local(rel), "{rel}");
        assert!(!journaled(rel), "{rel}");
        assert!(!in_object_checkpoint(rel), "{rel}");
    }
}

#[test]
fn local_secrets_stay_off_the_journal_and_the_object_store() {
    for rel in ["provider-keys.json", "services.env", "services/chat.env"] {
        assert_eq!(class(rel), Some(PathClass::LocalSecret), "{rel}");
        assert!(!journaled(rel), "{rel}");
        assert!(!in_object_checkpoint(rel), "{rel}");
        assert!(!is_process_local(rel), "{rel}");
    }
}

#[test]
fn derived_files_are_checkpointed_but_not_journaled() {
    for rel in [
        format!("{G}/ydocs/documents/doc-a/tiptap.xml"),
        format!("{G}/ydocs/documents/doc-a/tiptap.json"),
        format!("{G}/ydocs/documents/doc-a/tree.json"),
        format!("{G}/ydocs/documents/doc-a/blocks.json"),
        format!("{G}/documents/doc-a/history/tail-commit.json"),
        format!("{G}/documents/doc-a/history/projection-stamp.json"),
        format!("{G}/indexes/semantic/blocks.json"),
        format!("{G}/indexes/entities/entities.jsonl"),
        "metadata.turso".to_string(),
        "metadata.turso-wal".to_string(),
        "metadata.oxigraph/000012.sst".to_string(),
    ] {
        assert_eq!(class(&rel), Some(PathClass::Derived), "{rel}");
        assert!(!journaled(&rel), "{rel}");
        assert!(in_object_checkpoint(&rel), "{rel}");
    }
}

#[test]
fn authority_is_journaled_and_checkpointed() {
    for rel in [
        format!("{G}/graph.json"),
        format!("{G}/store.oxigraph/000010.sst"),
        format!("{G}/ydocs/documents/doc-a/update-v1.bin"),
        format!("{G}/ydocs/workspace/update-v1.bin"),
        format!("{G}/ydocs/workspace/workspace.json"),
        format!("{G}/ydocs/document-tombstones/doc-z.json"),
        format!("{G}/documents/doc-a/document.json"),
        format!("{G}/documents/doc-a/.incarnation-id"),
        format!("{G}/documents/doc-a/trash.json"),
        format!("{G}/documents/doc-a/history/history.json"),
        format!("{G}/documents/doc-a/history/snapshots/snapshot-1-x.json"),
        format!("{G}/ledger/emporium.v1/journal.log"),
        format!("{G}/ledger/emporium.v1/origin"),
        format!("{G}/restore-points/index.json"),
        format!("{G}/restore-points/rp-1/manifest.json"),
        format!("{G}/.migration/preservation-v2/claim.json"),
        format!("{G}/artifacts/a-1/original/report.pdf"),
        format!("{G}/images/img-1/original/photo.png"),
        format!("{G}/source-sync/ledger.json"),
        format!("{G}/memory/memory-queue.json"),
        format!("{G}/emporium/events/memory-events.jsonl"),
        format!("{G}/emporium/applied/000000000000-1.json"),
        format!("{G}/values/block-values.json"),
        format!("{G}/narrative/song.json"),
        format!("{G}/swarm/0a1b/queries.json"),
        format!("{G}/.migration/archive-restore-v1.json"),
        "profile.json".to_string(),
        "identity.json".to_string(),
        "loopback-client-tokens.json".to_string(),
        "worklog/crdt-operations.jsonl".to_string(),
        "worklog/operation-completion.jsonl".to_string(),
        "jobs/jobs.turso".to_string(),
        "jobs/job-1/result.json".to_string(),
        "omphalos/CURRENT".to_string(),
        "chat/session-1.json".to_string(),
        "public/visitors.json".to_string(),
        "services/chat.autostart".to_string(),
        "services/chat/data.db".to_string(),
        "services/choreograph.grant.json".to_string(),
        "backups/g1/20261130T120000.000Z/g1/graph.json".to_string(),
        "backups/g1/20261130T120000.000Z/g1/store.oxigraph/000010.sst".to_string(),
    ] {
        assert_eq!(class(&rel), Some(PathClass::Authority), "{rel}");
        assert!(journaled(&rel), "{rel}");
        assert!(in_object_checkpoint(&rel), "{rel}");
    }
}

#[test]
fn a_path_no_rule_names_is_unknown_and_treated_as_authority() {
    for rel in [
        "surprise.json",
        "worklog/new-log.jsonl",
        "graphs/g1/new-area/x.json",
        "graphs/g1/ydocs/documents/doc-a/new-face.json",
        "graphs/g1/documents/doc-a/history/new-marker.json",
    ] {
        assert_eq!(class(rel), None, "{rel}");
        assert!(journaled(rel), "{rel}");
        assert!(in_object_checkpoint(rel), "{rel}");
        assert!(!is_process_local(rel), "{rel}");
    }
}
