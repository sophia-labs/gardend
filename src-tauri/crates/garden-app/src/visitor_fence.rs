//! The tests of `visitor_fence` that reach the app, hosted here: this module re-exports the engine's, and keeps the test modules
//! (and their paths) the engine had.

pub use garden_engine::visitor_fence::*;

// The module's own imports, which its tests reach through `use super::*`.
#[allow(unused_imports)]
use crate::app_runtime::AppHandle;
#[allow(unused_imports)]
use crate::app_runtime::Manager;
#[allow(unused_imports)]
use serde::{Deserialize, Serialize};
#[allow(unused_imports)]
use serde_json::{json, Map, Value};
#[allow(unused_imports)]
use sha2::{Digest, Sha256};
#[allow(unused_imports)]
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
    time::{Duration, Instant, SystemTime},
};
#[allow(unused_imports)]
use yrs::{types::ToJson, Any, Map as _, MapRef, Out, ReadTxn};

#[cfg(all(test, feature = "headless"))]
#[path = "visitor_fence_tests.rs"]
mod loopback_self_host_visitor_fence_tests;
