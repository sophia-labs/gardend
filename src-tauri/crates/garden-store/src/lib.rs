//! Internal to the garden workspace: no API or stability promise; items are pub so sibling crates can reach them.
//!
//! The durable layer under the engine: the RDF store registries, storage and its file operations, the JSONL mutation
//! lock, the cell's durability (snapshots, boot, the write lease), the write journal and the durable plane (object
//! checkpoints, cold files, replay), and the Observatory capture writer. It depends on `garden-base` and
//! `garden-ledger` only; what it needs from the engine is passed in (the document finisher replay calls, the MCP tool
//! catalog `capture_event::ToolName` checks against).
#![recursion_limit = "512"]

// The base crate, module by module, so `crate::x::...` resolves here as it did in the engine.
#[doc(hidden)]
pub use garden_base::app_error;
#[doc(hidden)]
pub use garden_base::app_error_codes;
#[doc(hidden)]
pub use garden_base::app_runtime;
#[doc(hidden)]
pub use garden_base::cell_durability_trace;
#[doc(hidden)]
pub use garden_base::cell_lifecycle;
#[doc(hidden)]
pub use garden_base::clock;
#[doc(hidden)]
pub use garden_base::crdt_operation_types;
#[doc(hidden)]
pub use garden_base::duration_text;
#[doc(hidden)]
pub use garden_base::ids;
#[doc(hidden)]
pub use garden_base::json_utils;
#[doc(hidden)]
pub use garden_base::mcp_arg_utils;
#[doc(hidden)]
pub use garden_base::profile_paths;
#[doc(hidden)]
pub use garden_base::rdf;
#[doc(hidden)]
pub use garden_base::rdf_authority;
#[doc(hidden)]
pub use garden_base::runtime_config;
#[doc(hidden)]
pub use garden_base::storage_atomic;
#[doc(hidden)]
pub use garden_base::storage_format;
#[doc(hidden)]
pub use garden_base::telemetry;
#[doc(hidden)]
pub use garden_base::text_utils;
#[doc(hidden)]
pub use garden_base::ydoc_paths;

#[cfg(feature = "headless")]
pub mod capture_event;
pub mod cell_boot;
pub mod cell_durability;
pub mod cell_lease;
pub mod document_mcp_write_payloads;
pub mod durable_plane;
pub mod journal;
pub mod jsonl_mutation_lock;
pub mod profile_rdf_store_service;
pub mod rdf_store_service;
pub mod storage;
pub mod storage_file_ops;
