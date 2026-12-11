//! The tests of `entity_index` that reach the app, hosted here: this module re-exports the engine's, and keeps the test modules
//! (and their paths) the engine had.

pub use garden_engine::entity_index::*;

// The module's own imports, which its tests reach through `use super::*`.
#[allow(unused_imports)]
use crate::entity_embedder::{entity_model_spec, with_entity_embedder, DEFAULT_ENTITY_MODEL};
#[allow(unused_imports)]
use crate::entity_verbalize::{Ctx, EntityRecord, VerbalizeCfg, VerbalizeStats};
#[allow(unused_imports)]
use oxigraph::model::{GraphNameRef, NamedNodeRef, Term};
#[allow(unused_imports)]
use oxigraph::store::Store;
#[allow(unused_imports)]
use serde::{Deserialize, Serialize};
#[allow(unused_imports)]
use serde_json::{json, Value};
#[allow(unused_imports)]
use sha2::{Digest, Sha256};
#[allow(unused_imports)]
use std::collections::{BTreeMap, HashMap};
#[allow(unused_imports)]
use std::io::Write;
#[allow(unused_imports)]
use std::path::{Path, PathBuf};
#[allow(unused_imports)]
use std::sync::{Arc, Mutex, OnceLock};
#[allow(unused_imports)]
use std::time::Instant;

#[cfg(test)]
#[path = "entity_index_tests.rs"]
mod tests;
