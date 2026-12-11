//! Tripwire 3 of the `test-support` design (docs/workspace-crates.md): the engine's test-only switches must be ON in this crate's
//! test binary, because `cfg(test)` does not cross a crate boundary and only the `test-support` feature carries them.
//!
//! `storage_atomic` forces files through `traced_sync`, which records each sync per thread only under
//! `any(test, feature = "test-support")` (and, in that mode, skips the expensive full flush). If the feature were not
//! reaching the engine from this crate's dev-dependency, the recorder would not exist and this file would not compile;
//! if it existed but were inert, the count below would stay zero.

use garden_engine::storage_atomic::{thread_sync_count, write_bytes_atomic};

#[test]
fn fast_fsync_reached_this_test_binary() {
    let dir = std::env::temp_dir().join(format!("garden-app-tripwire3-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("probe.bin");
    let temp = dir.join("probe.bin.tmp");
    let before = thread_sync_count("atomic.file");
    write_bytes_atomic(&path, &temp, b"probe", None).unwrap();
    assert!(
        thread_sync_count("atomic.file") > before,
        "storage_atomic did not record this thread's sync: the engine was built without test-support for this binary"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}
