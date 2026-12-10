//! Emporium — re-homed into gardend (Phase 1).
//!
//! Emporium turns a Mnemosyne graph into a registry + provenance ledger for
//! multi-agent workflows. The gen-2 port re-homes it from the Python platform
//! into the gardend cell as an in-process Rust engine; the gateway stays a
//! blind proxy. Phase 1 ships only the **vocabulary registry**: the canonical
//! `wf:` contract, served as sha-pinned, cacheable bytes over HTTP and MCP.
//!
//! Later phases now landing here: the survey ([`survey`]), the pure planner
//! ([`planner`]), the read-only ingest spine ([`spine`]) that sequences the
//! reads and runs the planner, the CRDT applier ([`applier`]) — the loud-halt
//! write path that maps each plan verb to gardend's in-process CRDT surface and
//! folds RDF + emp: provenance into the user:rdf graph (read==write) — and the
//! pure assertion suite ([`asserts`]) that verifies a workflow's anatomy against
//! the contract after a post-apply re-survey.

pub mod applied_journal;
pub mod applier;
pub mod asserts;
pub mod chamber;
pub mod chamber_ontology;
pub mod class_dispatch;
pub mod content;
pub mod contract;
#[cfg(test)]
#[path = "../datasheet_identity_tests.rs"]
mod datasheet_identity_tests;
#[cfg(test)]
#[path = "../datasheet_import_tests.rs"]
mod datasheet_import_tests;
pub mod describe;
#[cfg(test)]
mod domain_kit_tests;
#[cfg(test)]
mod fixtures;
#[cfg(test)]
mod flow_projection_tests;
pub mod folder_views;
pub mod ingest_routes;
pub mod ledger_fold;
#[cfg(all(test, feature = "headless"))]
mod lex_scotus_core_tests;
#[cfg(test)]
mod machine_core_tests;
pub mod mcp;
pub mod memory_applier;
pub mod memory_events;
pub mod mint;
pub mod object_query;
pub mod objects;
pub mod openapi_emit;
pub mod planner;
pub mod query_emit;
pub mod query_engine;
pub mod reconcile;
pub mod schemas;
pub mod shacl_emit;
pub mod shacl_sparql;
pub mod shacl_validator;
#[cfg(test)]
mod site_projection_tests;
pub mod spine;
#[cfg(all(test, feature = "headless"))]
mod state_trace_tests;
pub mod subject_rule;
pub mod survey;
pub mod sweep;
pub mod terms;
pub mod type_catalog;
#[cfg(test)]
mod type_catalog_tests;
pub mod typed_values;
pub mod violation_ledger;
pub mod vocab_routes;
pub mod vocabs;
pub mod write;
pub mod write_gate;

pub use mcp::mcp_local_emporium_vocab;
pub use vocab_routes::loopback_emporium_router;
