//! The engine's own `cell_lifecycle_core.rs`, compiled alone so Kani can check its proofs.
#![allow(dead_code)]

#[path = "../../../src/cell_lifecycle_core.rs"]
pub mod cell_lifecycle_core;
