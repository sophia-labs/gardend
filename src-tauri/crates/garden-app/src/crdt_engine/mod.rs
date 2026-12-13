//! The tests of `crdt_engine` that reach the app, hosted here: this module re-exports the engine's, and keeps the test modules
//! (and their paths) the engine had.

pub use garden_engine::crdt_engine::*;

// The module's own imports, which its tests reach through `use super::*`.

pub mod create_once;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod document_write_tests;
pub mod flush_ops;
pub mod import_archive_ops;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod otel_tests;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
pub mod workspace_ops_poison_tests;
