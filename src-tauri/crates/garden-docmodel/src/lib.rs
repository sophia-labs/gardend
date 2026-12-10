//! Internal to the garden workspace: no API or stability promise; items are pub so sibling crates can reach them.
//!
//! The pure document model: no store, no runtime, no other garden crate.
#![recursion_limit = "512"]

pub mod crdt_engine;
