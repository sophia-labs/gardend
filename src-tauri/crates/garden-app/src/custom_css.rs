//! The tests of `custom_css` that reach the app, hosted here: this module re-exports the engine's, and keeps the test modules
//! (and their paths) the engine had.

pub use garden_engine::custom_css::*;

#[cfg(test)]
#[path = "custom_css_tests.rs"]
mod tests;
