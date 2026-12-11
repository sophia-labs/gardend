//! The tests of `custom_css` that reach the app, hosted here: this module re-exports the engine's, and keeps the test modules
//! (and their paths) the engine had.

pub use garden_engine::custom_css::*;

// The module's own imports, which its tests reach through `use super::*`.
#[allow(unused_imports)]
use crate::app_runtime::Manager;
#[allow(unused_imports)]
use crate::{
    app_error::{AppError, AppResult},
    app_runtime::AppHandle,
    crdt_engine::{persistence_coordinator::GraphPersistenceCoordinator, workspace_ops},
    crdt_queue::EnqueueCrdtOperationInput,
};
#[allow(unused_imports)]
use serde::{Deserialize, Serialize};
#[allow(unused_imports)]
use serde_json::{json, Value};
#[allow(unused_imports)]
use yrs::{Any, Map, Out, ReadTxn, Transact, TransactionMut, WriteTxn};

#[cfg(test)]
#[path = "custom_css_tests.rs"]
mod tests;
