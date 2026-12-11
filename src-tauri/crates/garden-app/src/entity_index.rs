//! The tests of `entity_index` that reach the app, hosted here: this module re-exports the engine's, and keeps the test modules
//! (and their paths) the engine had.

pub use garden_engine::entity_index::*;

#[cfg(test)]
#[path = "entity_index_tests.rs"]
mod tests;
