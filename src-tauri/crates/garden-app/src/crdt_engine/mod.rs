//! The tests of `crdt_engine` that reach the app, hosted here: this module re-exports the engine's, and keeps the test modules
//! (and their paths) the engine had.

pub use garden_engine::crdt_engine::*;

pub mod create_once;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod otel_tests;
pub mod preservation_v2;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
pub mod workspace_ops_poison_tests;
