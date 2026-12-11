//! The tests of `durable_plane` that reach the app, hosted here: this module re-exports the engine's, and keeps the test modules
//! (and their paths) the engine had.

pub use garden_engine::durable_plane::*;

#[cfg(test)]
mod engine_tests;
#[cfg(test)]
mod tests;
