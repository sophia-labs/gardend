use crate::app_runtime::AppHandle;
use crate::{
    profile_paths::profile_dir,
    storage::{create_dir_all, display_path},
};
use oxigraph::store::Store;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
};

static PROFILE_METADATA_STORES: OnceLock<Mutex<BTreeMap<PathBuf, Arc<Store>>>> = OnceLock::new();

/// The open omphalos stores, keyed by path. `omphalos::open_omphalos` opens and caches them
/// (the engine); they are kept here, beside the profile metadata stores, so the durable
/// plane's checkpoint pass can list them ([`open_omphalos_stores`]) without naming `omphalos`.
pub static OMPHALOS_STORES: OnceLock<Mutex<BTreeMap<PathBuf, Arc<Store>>>> = OnceLock::new();

pub fn open_profile_metadata_store(app: &AppHandle) -> Result<Arc<Store>, String> {
    let profile_dir = profile_dir(app)?;
    let store_path = profile_dir.join("metadata.oxigraph");

    // Cache hits cannot change the set of physical store incarnations. Avoid
    // stalling every metadata request behind a long durable snapshot walk.
    if let Some(stores) = PROFILE_METADATA_STORES.get() {
        let stores = stores
            .lock()
            .map_err(|_| "profile metadata Oxigraph store cache lock poisoned".to_string())?;
        if store_path.is_dir() {
            if let Some(store) = stores.get(&store_path) {
                return Ok(Arc::clone(store));
            }
        }
    }

    let _lifecycle_guard = crate::rdf_store_service::rdf_store_lifecycle_read_guard()?;
    create_dir_all(&profile_dir)?;
    let mut stores = PROFILE_METADATA_STORES
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .map_err(|_| "profile metadata Oxigraph store cache lock poisoned".to_string())?;

    if store_path.is_dir() {
        if let Some(store) = stores.get(&store_path) {
            return Ok(Arc::clone(store));
        }
    } else {
        stores.remove(&store_path);
    }

    let store = Arc::new(Store::open(&store_path).map_err(|error| {
        format!(
            "open profile metadata Oxigraph store {}: {error}",
            display_path(&store_path)
        )
    })?);
    // The write tap (`durable_plane::store_tap`); the catalogue is derived, so the journal only
    // marks it dirty.
    crate::durable_plane::store_tap::register(&store, &store_path)?;
    stores.insert(store_path, Arc::clone(&store));
    Ok(store)
}

/// Snapshot the currently-open profile-level metadata stores as
/// `(store_path, store)` pairs. The durable-plane flusher backs these up via a
/// RocksDB checkpoint instead of plain-copying their files while live.
#[cfg_attr(feature = "desktop", allow(dead_code))]
pub fn open_profile_metadata_stores() -> Vec<(PathBuf, Arc<Store>)> {
    let Some(stores) = PROFILE_METADATA_STORES.get() else {
        return Vec::new();
    };
    match stores.lock() {
        Ok(stores) => stores
            .iter()
            .map(|(path, store)| (path.clone(), Arc::clone(store)))
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// Snapshot the currently-open Omphalos stores for the durable-plane
/// checkpoint pass. Omphalos uses the profile's `omphalos/` directory itself
/// as its RocksDB root (rather than a `*.oxigraph` name), so it must be listed
/// explicitly and skipped by exact path during the plain-file walk.
///
/// The caller must hold the RDF-store lifecycle gate exclusively; this helper
/// intentionally does not re-enter it.
#[cfg_attr(feature = "desktop", allow(dead_code))]
pub fn open_omphalos_stores() -> Vec<(PathBuf, Arc<Store>)> {
    let Some(stores) = OMPHALOS_STORES.get() else {
        return Vec::new();
    };
    match stores.lock() {
        Ok(stores) => stores
            .iter()
            .map(|(path, store)| (path.clone(), Arc::clone(store)))
            .collect(),
        Err(_) => Vec::new(),
    }
}
