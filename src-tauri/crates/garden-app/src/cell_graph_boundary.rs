//! The tests of `cell_graph_boundary` that reach the app, hosted here: this module re-exports the engine's, and keeps the test modules
//! (and their paths) the engine had.

pub use garden_engine::cell_graph_boundary::*;

#[cfg(all(test, feature = "headless"))]
#[path = "commit_routes_cell_tests.rs"]
mod commit_routes_cell_tests;
#[cfg(all(test, feature = "headless"))]
#[path = "create_document_refusal_cell_tests.rs"]
mod create_document_refusal_cell_tests;
#[cfg(all(test, feature = "headless"))]
#[path = "files_rudiments_tests.rs"]
mod files_rudiments_tests;
#[cfg(all(test, feature = "headless"))]
#[path = "idle_sleep_cell_tests.rs"]
mod idle_sleep_cell_tests;
#[cfg(all(test, feature = "headless"))]
#[path = "ledger_rooms_cell_tests.rs"]
mod ledger_rooms_cell_tests;
#[cfg(all(test, feature = "headless"))]
#[path = "loopback_manifest_secret_redaction_cell_tests.rs"]
mod loopback_manifest_secret_redaction_cell_tests;
#[cfg(all(test, feature = "headless"))]
#[path = "owned_restore_tests.rs"]
mod owned_restore_tests;
#[cfg(all(test, feature = "headless"))]
#[path = "source_authority_direct_writes_tests.rs"]
mod source_authority_direct_writes_tests;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
#[path = "upload_ingest_refusal_cell_tests.rs"]
mod upload_ingest_refusal_cell_tests;
#[cfg(all(test, feature = "headless"))]
#[path = "viewer_rooms_cell_tests.rs"]
mod viewer_rooms_cell_tests;
