//! The tests of `durable_plane` that reach the app, hosted here: this module re-exports the engine's, and keeps the test modules
//! (and their paths) the engine had.

pub use garden_engine::durable_plane::*;

// The module's own imports, which its tests reach through `use super::*`.
#[allow(unused_imports)]
use crate::cell_durability::{
    Capture, FlushAttemptOutcome, FlushOutcome, HydrateMode, HydrateOutcome,
};
#[allow(unused_imports)]
use crate::cell_durability_trace::{FlushTrace, FlushTrigger};
#[allow(unused_imports)]
use std::future::Future;
#[allow(unused_imports)]
use std::path::{Path, PathBuf};
#[allow(unused_imports)]
use std::pin::Pin;
#[allow(unused_imports)]
use std::time::Instant;

#[cfg(test)]
mod cold_tests;
#[cfg(test)]
mod engine_tests;
#[cfg(test)]
mod tests;
