//! The tests of `crdt_engine::create_once` that reach the app, hosted here: this module re-exports the engine's, and keeps the test modules
//! (and their paths) the engine had.

pub use garden_engine::crdt_engine::create_once::*;

// The module's own imports, which its tests reach through `use super::*`.
#[allow(unused_imports)]
use super::{
    executor::{ApplyOperationError, ApplyOperationResult},
    rooms::RoomRegistry,
};
#[allow(unused_imports)]
use crate::app_runtime::Manager;
#[allow(unused_imports)]
use crate::{app_runtime::AppHandle, crdt_queue::CrdtOperation};
#[allow(unused_imports)]
use serde_json::{json, Value};
#[allow(unused_imports)]
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};
#[allow(unused_imports)]
use yrs::{updates::decoder::Decode, Array, Doc, Map, ReadTxn, Transact, Update};

#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
#[path = "create_once_tests.rs"]
mod tests;
