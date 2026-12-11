//! The tests of `visitor_fence` that reach the app, hosted here: this module re-exports the engine's, and keeps the test modules
//! (and their paths) the engine had.

pub use garden_engine::visitor_fence::*;

#[cfg(all(test, feature = "headless"))]
#[path = "visitor_fence_tests.rs"]
mod loopback_self_host_visitor_fence_tests;
