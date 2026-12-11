//! The tests of `artifact_text_service` that reach the app, hosted here: this module re-exports the engine's, and keeps the test modules
//! (and their paths) the engine had.

pub use garden_engine::artifact_text_service::*;

// The module's own imports, which its tests reach through `use super::*`.
#[allow(unused_imports)]
use crate::app_runtime::Manager;
#[allow(unused_imports)]
use crate::{
    app_error::{AppError, AppResult},
    app_runtime::AppHandle,
    crdt_engine::{
        executor::{ApplyOperationError, ApplyOperationResult},
        persistence_coordinator::GraphPersistenceCoordinator,
        workspace_ops,
    },
    crdt_queue::{CrdtOperation, EnqueueCrdtOperationInput},
    original_file_types::OriginalFileManifest,
};
#[allow(unused_imports)]
use serde::{Deserialize, Serialize};
#[allow(unused_imports)]
use serde_json::{json, Value};
#[allow(unused_imports)]
use sha2::{Digest, Sha256};
#[allow(unused_imports)]
use std::{
    fs,
    path::{Path, PathBuf},
};
#[allow(unused_imports)]
use yrs::{Any, Map, Out, ReadTxn, Transact, WriteTxn};

#[cfg(test)]
#[path = "artifact_text_tests.rs"]
mod tests;
