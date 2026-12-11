//! `document_history_service` in the app: the engine's, plus the tests that reach the app, hosted here under the module path they had.

pub use garden_engine::document_history_service::*;

// The module's own imports, which its tests reach through `use super::*`.
#[allow(unused_imports)]
use crate::app_runtime::AppHandle;
#[allow(unused_imports)]
use crate::{
    clock::timestamp,
    document_block_rendering::document_blocks_for_read,
    document_export_rendering::document_xml,
    document_history_persistence::{
        collapse_document_history, newest_snapshot_payload, read_document_history_store,
        read_document_snapshot_payload, remove_snapshot_payload, write_document_history_store,
    },
    document_history_projection::snapshot_diff_counts,
    document_history_store::{
        document_history_snapshots_dir, document_history_store_path,
        document_snapshot_payload_path, LocalDocumentHistoryStore, LocalDocumentSnapshotMeta,
        LocalDocumentSnapshotPayload, HISTORY_STORE_SCHEMA_VERSION,
    },
    document_service::DocumentRecord,
    ids::validate_local_id,
    paths::{existing_document_dir, existing_graph_dir},
    storage::{create_dir_all, read_json, write_json},
};
#[allow(unused_imports)]
use fs4::fs_std::FileExt;
#[cfg(any(test, feature = "test-support"))]
#[allow(unused_imports)]
use std::sync::{mpsc::Sender, Mutex, OnceLock};
#[allow(unused_imports)]
use std::{
    fs::{File, OpenOptions},
    path::{Path, PathBuf},
};
#[allow(unused_imports)]
use uuid::Uuid;

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "headless")]
    use crate::app_runtime::Manager;
    use crate::{
        document_history_file_store::fail_next_history_store_write,
        document_history_store::{
            document_history_store_path, LocalDocumentHistoryStore, HISTORY_STORE_SCHEMA_VERSION,
        },
        paths::documents_dir,
        rdf::document_subject,
        runtime_config::{DOCUMENT_SCHEMA_VERSION, LOCAL_GRAPH_ORIGIN, LOCAL_PROVIDER_ID},
        storage::{display_path, read_json},
    };
    #[cfg(feature = "headless")]
    use crate::{
        document_record_store::{read_document_record, write_document_record},
        document_service::{create_document, CreateDocumentInput},
        graph_service::{create_graph_service, CreateGraphInput},
    };
    use std::fs;
    #[cfg(feature = "headless")]
    use std::{collections::HashSet, sync::mpsc, time::Duration};

    fn temp_graph_dir(prefix: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()))
    }

    #[cfg(feature = "headless")]
    #[test]
    fn retained_history_rest_and_mcp_read_without_manifest_or_mutation_authority() {
        use crate::document_history_mcp::{
            mcp_local_get_document_history, mcp_local_read_document_at_snapshot,
        };
        use crate::document_tombstone_store::{
            document_tombstone_path, write_document_tombstone_for_operation,
        };
        let _serial = crate::test_support::profile_env_serial()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let profile = temp_graph_dir("garden-retained-history-surfaces");
        let old_profile = std::env::var_os("GARDEN_PROFILE_DIR");
        std::env::set_var("GARDEN_PROFILE_DIR", &profile);
        let result = std::panic::catch_unwind(|| {
            let app = crate::test_support::build_mock_app_for_tests(true);
            let graph_id = "graph-a";
            let doc_id = "doc-a";
            create_graph_service(
                &app,
                CreateGraphInput {
                    title: "Retained history".into(),
                    graph_id: Some(graph_id.into()),
                    description: None,
                    operation_id: None,
                },
            )
            .unwrap();
            create_document(
                app.clone(),
                CreateDocumentInput {
                    graph_id: graph_id.into(),
                    title: "Retained document".into(),
                    document_id: Some(doc_id.into()),
                },
            )
            .unwrap();
            let graph_dir = existing_graph_dir(&app, graph_id).unwrap();
            let snapshot =
                current_document_snapshot(&app, graph_id, doc_id, true, Some("keep".into()))
                    .unwrap();
            let snapshot_id = &snapshot.snapshot_id;
            let args = serde_json::json!({"graph_id": graph_id, "document_id": doc_id, "snapshot_id": snapshot_id});
            let live_list = serde_json::to_value(
                hosted_document_snapshot_list_response(&app, graph_id, doc_id, 200).unwrap(),
            )
            .unwrap();
            let live_mcp = mcp_local_read_document_at_snapshot(app.clone(), &args).unwrap();
            let expected_count = document_history_for_read(&graph_dir, graph_id, doc_id)
                .unwrap()
                .total_count;
            let manifest = documents_dir(&graph_dir).join(doc_id).join("document.json");
            write_document_tombstone_for_operation(&graph_dir, doc_id, None).unwrap();
            fs::remove_file(&manifest).unwrap();
            let paths = [
                document_history_store_path(&graph_dir, doc_id),
                document_snapshot_payload_path(&graph_dir, doc_id, snapshot_id),
                document_tombstone_path(&graph_dir, doc_id).unwrap(),
            ];
            let before: Vec<_> = paths.iter().map(|path| fs::read(path).unwrap()).collect();
            assert_eq!(
                serde_json::to_value(
                    hosted_document_snapshot_list_response(&app, graph_id, doc_id, 200).unwrap()
                )
                .unwrap(),
                live_list
            );
            assert_eq!(
                serde_json::to_value(
                    hosted_document_snapshot_count_response(&app, graph_id, doc_id).unwrap()
                )
                .unwrap()["count"],
                expected_count
            );
            for response in [
                hosted_document_snapshot_text_response(&app, graph_id, doc_id, snapshot_id)
                    .unwrap(),
                hosted_document_snapshot_html_response(&app, graph_id, doc_id, snapshot_id)
                    .unwrap(),
            ] {
                assert_eq!(response.status(), axum::http::StatusCode::OK);
            }
            assert_eq!(
                mcp_local_read_document_at_snapshot(app.clone(), &args).unwrap(),
                live_mcp
            );
            assert_eq!(
                mcp_local_get_document_history(app.clone(), &args).unwrap()["snapshots"]
                    .as_array()
                    .unwrap()
                    .len(),
                live_list["snapshots"].as_array().unwrap().len()
            );
            assert!(
                copy_document_snapshot_as_manual(&app, graph_id, doc_id, snapshot_id, None)
                    .is_err()
            );
            assert!(delete_manual_document_snapshot(&app, graph_id, doc_id, snapshot_id).is_err());
            assert!(current_document_snapshot(&app, graph_id, doc_id, true, None).is_err());
            assert!(!manifest.exists());
            for (path, bytes) in paths.iter().zip(before) {
                assert_eq!(fs::read(path).unwrap(), bytes);
            }
        });
        match old_profile {
            Some(value) => std::env::set_var("GARDEN_PROFILE_DIR", value),
            None => std::env::remove_var("GARDEN_PROFILE_DIR"),
        }
        let _ = fs::remove_dir_all(&profile);
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
    }
}
