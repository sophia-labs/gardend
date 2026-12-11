//! The tests of `artifact_text_service` that reach the app, hosted here: this module re-exports the engine's, and keeps the test modules
//! (and their paths) the engine had.

pub use garden_engine::artifact_text_service::*;

#[cfg(test)]
#[path = "artifact_text_tests.rs"]
mod tests;
