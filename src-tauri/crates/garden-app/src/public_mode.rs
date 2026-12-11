//! The tests of `public_mode` that reach the app, hosted here: this module re-exports the engine's, and keeps the test modules
//! (and their paths) the engine had.

pub use garden_engine::public_mode::*;

#[cfg(all(test, feature = "headless"))]
#[path = "public_mode_tests.rs"]
mod loopback_self_host_public_mode_tests;
