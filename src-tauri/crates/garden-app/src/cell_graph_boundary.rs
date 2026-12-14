//! The tests of `cell_graph_boundary` that reach the app, hosted here: this module re-exports the engine's, and keeps the test modules
//! (and their paths) the engine had.

pub use garden_engine::cell_graph_boundary::*;

// The module's own imports, which its tests reach through `use super::*`.
#[allow(unused_imports)]
use crate::{
    local_job_types::local_job_graph_id,
    loopback_http::{
        bearer_token, loopback_error, loopback_master_token_presented, origin_allowed,
        require_loopback_scopes,
    },
    loopback_scopes::crdt_operation_scopes,
    loopback_state::LoopbackState,
};
#[allow(unused_imports)]
use axum::{
    extract::{FromRef, FromRequest, MatchedPath, Request, State},
    http::{Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
#[allow(unused_imports)]
use serde::de::DeserializeOwned;
#[allow(unused_imports)]
use sha2::{Digest, Sha256};
#[allow(unused_imports)]
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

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
#[path = "lease_refusal_cell_tests.rs"]
mod lease_refusal_cell_tests;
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
#[path = "read_document_paging_cell_tests.rs"]
mod read_document_paging_cell_tests;
#[cfg(all(test, feature = "headless"))]
#[path = "source_authority_direct_writes_tests.rs"]
mod source_authority_direct_writes_tests;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
#[path = "upload_artifact_bytes_cell_tests.rs"]
mod upload_artifact_bytes_cell_tests;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
#[path = "upload_ingest_refusal_cell_tests.rs"]
mod upload_ingest_refusal_cell_tests;
#[cfg(all(test, feature = "headless"))]
#[path = "viewer_rooms_cell_tests.rs"]
mod viewer_rooms_cell_tests;
