//! Internal to the garden workspace: no API or stability promise; items are pub so sibling crates can reach them.
//!
//! The bottom of the workspace: errors and their codes, ids, clocks and durations, paths, runtime configuration, RDF
//! names and authority, the atomic storage primitives and the storage format, telemetry, the durability trace, the
//! cell's lifecycle, and the app-runtime seam (Tauri on desktop, a small native facade in gardend). No other garden
//! crate.
#![recursion_limit = "512"]

// Tripwire 1 (docs/workspace-crates.md, scripts/check-test-support.sh): the lowest crate that declares `test-support`
// refuses to build it in a release build, unless the build says it means to: Dockerfile.gardend runs the preservation
// tests with `cargo test --release`, and sets GARDEN_RELEASE_TESTS=1 in those two RUN steps only.
#[cfg(all(feature = "test-support", not(debug_assertions)))]
const _: () = assert!(
    option_env!("GARDEN_RELEASE_TESTS").is_some(),
    "test-support in a release build (only Dockerfile.gardend's release test steps set GARDEN_RELEASE_TESTS=1)"
);

pub mod app_error;
pub mod app_error_codes;
pub mod app_runtime;
pub mod cell_durability_trace;
pub mod cell_lifecycle;
pub mod clock;
pub mod crdt_operation_types;
pub mod duration_text;
pub mod ids;
pub mod json_utils;
pub mod mcp_arg_utils;
pub mod profile_paths;
pub mod rdf;
pub mod rdf_authority;
pub mod runtime_config;
pub mod storage_atomic;
pub mod storage_format;
pub mod telemetry;
pub mod text_utils;
pub mod ydoc_paths;
