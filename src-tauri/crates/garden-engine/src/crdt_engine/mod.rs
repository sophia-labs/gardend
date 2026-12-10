//! In-process CRDT engine (platform-next Phase 2).
//!
//! Target architecture (decided 2026-06-11): the Rust core is the Y.Doc
//! authority everywhere — it hosts y-websocket rooms, applies API/MCP
//! operations as in-process transactions, and owns all materialization.
//! The desktop webview and web frontend are sync clients.
//!
//! Ports of the frontend reference implementations:
//! - `projection`: frontend/src/native/document-schema.ts +
//!   frontend/src/crdt/document-roundtrip.ts (Y.Doc/TipTap JSON → tree,
//!   blocks, plain text). Verified against captured fixtures in
//!   tests/fixtures/yrs_wire_compat/.

pub mod awareness;
#[doc(hidden)]
pub mod block_ops;
pub mod content_parity;
pub use content_parse::block_contract;
pub use garden_docmodel::crdt_engine::{builder, projection};
pub use garden_docmodel::crdt_engine::{content_parse, markdown_export, minimal_edit};
#[cfg(test)]
mod block_contract_tests;
pub mod convergent;
pub mod create_once;
#[doc(hidden)]
pub mod document_ops;
pub mod executor;
pub mod flow_ops;
pub mod flush_ops;
pub mod forward_restore;
#[cfg(test)]
mod forward_restore_tests;
#[doc(hidden)]
pub mod import_archive_ops;
pub mod import_vault_ops;
pub mod ledger_room;
pub mod persistence_coordinator;
pub mod projection_stamp;
pub mod rooms;
pub mod upload_ingest_ops;
#[doc(hidden)]
pub mod web_clip_ops;
#[doc(hidden)]
pub mod workspace_ops;

#[cfg(test)]
mod comment_anchoring_tests;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod document_write_tests;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod flow_board_flush_tests;
#[cfg(test)]
mod flow_board_seed_tests;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod persistence_tests;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
pub mod workspace_ops_poison_tests;

#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod otel_tests;
