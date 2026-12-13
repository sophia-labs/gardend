//! The tests of `emporium` that reach the app, hosted here: this module re-exports the engine's, and keeps the test modules
//! (and their paths) the engine had.

pub use garden_engine::emporium::*;

// The module's own imports, which its tests reach through `use super::*`.

pub mod ingest_routes;
pub mod ledger_fold_routes;
pub mod mcp;
pub mod vocab_routes;

pub mod object_query;
pub mod query_engine;

#[cfg(test)]
#[path = "../datasheet_identity_tests.rs"]
mod datasheet_identity_tests;
#[cfg(test)]
#[path = "../datasheet_import_tests.rs"]
mod datasheet_import_tests;
#[cfg(all(test, feature = "headless"))]
mod state_trace_tests;
