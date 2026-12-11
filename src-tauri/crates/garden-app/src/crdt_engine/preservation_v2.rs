//! The tests of `crdt_engine::import_archive_ops::preservation_v2` that reach the app, hosted here: this module re-exports the engine's, and keeps the test modules
//! (and their paths) the engine had.

pub use garden_engine::crdt_engine::import_archive_ops::preservation_v2::*;

#[cfg(test)]
#[path = "preservation_v2_tests.rs"]
mod tests;
