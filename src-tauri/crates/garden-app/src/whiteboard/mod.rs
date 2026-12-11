//! The tests of `whiteboard` that reach the app, hosted here: this module re-exports the engine's, and keeps the test modules
//! (and their paths) the engine had.

pub use garden_engine::whiteboard::*;

#[cfg(test)]
mod tests;
