//! The tests of `crdt_engine::create_once` that reach the app, hosted here: this module re-exports the engine's, and keeps the test modules
//! (and their paths) the engine had.

pub use garden_engine::crdt_engine::create_once::*;

#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
#[path = "create_once_tests.rs"]
mod tests;
