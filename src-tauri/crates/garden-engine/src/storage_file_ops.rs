use crate::{
    app_error::{AppError, AppResult},
    durable_plane::JournalRecord,
    storage_atomic::{
        atomic_temp_path, copy_file_atomic_inner, display_path, sync_parent_dir,
        sync_parent_dir_with, write_bytes_atomic, write_bytes_atomic_durable, Durability,
    },
};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
};

pub fn read_bytes(path: &Path) -> AppResult<Vec<u8>> {
    crate::durable_plane::cold::tripwire(path);
    fs::read(path).map_err(|error| {
        AppError::from(crate::app_error::PersistenceError::io(
            error,
            format!("read {}", display_path(path)),
        ))
    })
}

pub fn write_bytes(path: &Path, bytes: &[u8]) -> AppResult<()> {
    write_bytes_at(path, bytes, Durability::Full)
}

/// [`write_bytes`] for a projection or authority persist inside the durability window: the temp file, the rename
/// and the directory entry are each only ordered (a barrier on macOS), and a full flush follows within the window.
/// Never for a key, a migration, or a write that deletes or overwrites the only other copy.
pub fn write_bytes_ordered(path: &Path, bytes: &[u8]) -> AppResult<()> {
    write_bytes_at(path, bytes, Durability::Ordered)
}

fn write_bytes_at(path: &Path, bytes: &[u8], durability: Durability) -> AppResult<()> {
    if let Some(parent) = path.parent() {
        create_dir_all(parent)?;
    }

    let temp_path = atomic_temp_path(path);
    let result = write_bytes_atomic_durable(path, &temp_path, bytes, None, true, durability)
        .map_err(AppError::from);
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    } else {
        // Cloud-4 storage design section 5 row 7: journaled after the rename
        // (effect, then log), on a journaled plane only.
        crate::durable_plane::hooks::journal(JournalRecord::FilePut { path, bytes });
    }
    result
}

/// [`write_bytes`], skipped when `path` already holds exactly `bytes`.
///
/// The comparison is against the file itself (its length, then its content), not
/// against a remembered hash: a file edited from outside the process is rewritten,
/// and the check needs no state that could go stale. A skipped write leaves the
/// existing file, which an earlier atomic write already synced, untouched. Returns
/// whether the file was written.
#[cfg(any(test, feature = "test-support"))]
pub fn write_bytes_if_changed(path: &Path, bytes: &[u8]) -> AppResult<bool> {
    write_bytes_if_changed_at(path, bytes, Durability::Full)
}

/// [`write_bytes_if_changed`] at [`write_bytes_ordered`] strength.
pub fn write_bytes_if_changed_ordered(path: &Path, bytes: &[u8]) -> AppResult<bool> {
    write_bytes_if_changed_at(path, bytes, Durability::Ordered)
}

fn write_bytes_if_changed_at(path: &Path, bytes: &[u8], durability: Durability) -> AppResult<bool> {
    if file_holds_exactly(path, bytes) {
        tracing::info!(target: "gardend_otel", { sophia.files.skipped_unchanged = 1_u64, sophia.files.bytes = bytes.len() as u64 }, "file unchanged");
        return Ok(false);
    }
    write_bytes_at(path, bytes, durability)?;
    Ok(true)
}

fn file_holds_exactly(path: &Path, bytes: &[u8]) -> bool {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() && metadata.len() == bytes.len() as u64 => {}
        _ => return false,
    }
    fs::read(path).is_ok_and(|existing| existing == bytes)
}

/// `write_bytes` for a bundle writer that orders the directory itself, once, with `order_dir`: the parent must
/// already exist, the bytes are ordered (a barrier on macOS) and the rename atomic, but the directory entry is
/// not yet ordered. The bundle's writer owes one full flush when the bundle is declared complete.
pub fn write_bytes_deferred_dir_sync(path: &Path, bytes: &[u8]) -> AppResult<()> {
    let temp_path = atomic_temp_path(path);
    let result =
        write_bytes_atomic_durable(path, &temp_path, bytes, None, false, Durability::Ordered)
            .map_err(AppError::from);
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    } else {
        // Storage design section 5 row 7 (effect, then log).
        crate::durable_plane::hooks::journal(JournalRecord::FilePut { path, bytes });
    }
    result
}

/// Hard-link `source` as `target` (a new name for the same durable bytes, no data written), falling back to a
/// byte copy where the filesystem refuses links. The target's directory entry is not durable until the caller
/// syncs the directory. `target` must not exist. Returns whether a link (true) or a copy (false) was made.
///
/// Sound only for files that are never rewritten in place: every writer in this crate replaces by
/// temp-file-plus-rename, which gives the replacement a new inode and leaves other links untouched.
pub fn link_or_copy_deferred_dir_sync(source: &Path, target: &Path) -> AppResult<bool> {
    match fs::hard_link(source, target) {
        Ok(()) => {
            // Storage design section 5 row 7: a new name for the same bytes,
            // journaled as a put of what the target holds (the copy fallback
            // below journals through `write_bytes_deferred_dir_sync`).
            crate::durable_plane::hooks::journal(JournalRecord::FileCopy {
                source,
                path: target,
            });
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err(AppError::from(crate::app_error::PersistenceError::io(
                error,
                format!("link {} to {}", display_path(source), display_path(target)),
            )))
        }
        Err(_) => {
            let bytes = read_bytes(source)?;
            write_bytes_deferred_dir_sync(target, &bytes)?;
            Ok(false)
        }
    }
}

/// A file under the profile was replaced whole outside these helpers (its writer built a temp
/// file and renamed it into place itself): journal it as a put of what it now holds (storage
/// design section 5 rows 7 and 8). Free without a journaled plane.
pub fn journal_replaced_file(path: &Path) {
    crate::durable_plane::hooks::journal(JournalRecord::FileCopy { source: path, path });
}

/// Order the directory's entries (new names, renames): a barrier on macOS, a full sync elsewhere.
pub fn order_dir(path: &Path) -> AppResult<()> {
    sync_parent_dir_with(path, Durability::Ordered).map_err(AppError::from)
}

pub fn copy_file_atomic(source: &Path, target: &Path) -> AppResult<u64> {
    if let Some(parent) = target.parent() {
        create_dir_all(parent)?;
    }

    let temp_path = atomic_temp_path(target);
    let result = copy_file_atomic_inner(source, target, &temp_path).map_err(AppError::from);
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    } else {
        // Storage design section 5 row 7 (effect, then log).
        crate::durable_plane::hooks::journal(JournalRecord::FileCopy {
            source,
            path: target,
        });
    }
    result
}

#[cfg(any(test, feature = "test-support"))]
pub fn remove_file(path: &Path) -> AppResult<()> {
    remove_file_inner(path, false).map(|_| ())
}

pub fn remove_file_if_exists(path: &Path) -> AppResult<bool> {
    remove_file_inner(path, true)
}

pub fn remove_dir_all(path: &Path) -> AppResult<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => {}
        // Nothing of it is on this disk, but cold files under it are in the checkpoint: the
        // directory exists for the durable plane, and removing it deletes them (storage design
        // section 2.2 row 5; the hook below records the delete).
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && crate::durable_plane::cold::any_absent_under(path) => {}
        Err(error) => {
            return Err(AppError::from(crate::app_error::PersistenceError::io(
                error,
                format!("remove directory {}", display_path(path)),
            )))
        }
    }
    if let Some(parent) = path.parent() {
        sync_parent_dir(parent).map_err(AppError::from)?;
    }
    // Storage design section 5 row 7 (effect, then log).
    crate::durable_plane::hooks::journal(JournalRecord::TreeRemove { path });
    Ok(())
}

fn remove_file_inner(path: &Path, allow_missing: bool) -> AppResult<bool> {
    match fs::remove_file(path) {
        Ok(()) => {
            if let Some(parent) = path.parent() {
                sync_parent_dir(parent).map_err(AppError::from)?;
            }
            // Storage design section 5 row 7 (effect, then log).
            crate::durable_plane::hooks::journal(JournalRecord::FileRemove { path });
            Ok(true)
        }
        // An absent cold file (left remote by the object plane's hydrate) is removed by recording
        // its delete, so the next checkpoint drops it (storage design section 2.2 row 5).
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && crate::durable_plane::cold::is_absent(path) =>
        {
            crate::durable_plane::hooks::journal(JournalRecord::FileRemove { path });
            Ok(true)
        }
        Err(error) if allow_missing && error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(AppError::from(crate::app_error::PersistenceError::io(
            error,
            format!("remove {}", display_path(path)),
        ))),
    }
}

pub fn write_secret_bytes(path: &Path, bytes: &[u8]) -> AppResult<()> {
    if let Some(parent) = path.parent() {
        create_dir_all(parent)?;
    }

    let temp_path = atomic_temp_path(path);
    let result = write_bytes_atomic(path, &temp_path, bytes, Some(0o600)).map_err(AppError::from);
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    } else {
        // A secret under the profile is graph state like any other file
        // (storage design section 5 rows 7 and 8): journaled after the rename.
        // The journal sink is the graph's own authority, which holds the
        // profile's other bytes already.
        crate::durable_plane::hooks::journal(JournalRecord::FilePut { path, bytes });
    }
    result
}

/// Append one JSONL record and force it to disk.
pub fn append_secret_line(path: &Path, line: &str) -> AppResult<()> {
    append_line(path, line, AppendSync::Full)
}

/// Append one JSONL record and order it: a barrier on macOS (a full flush follows within the durability window),
/// a full sync elsewhere. For the CRDT operation journal, whose loss window Vera ratified at ~1 s.
pub fn append_secret_line_ordered(path: &Path, line: &str) -> AppResult<()> {
    append_line(path, line, AppendSync::Ordered)
}

/// Append one JSONL record WITHOUT forcing it: the bytes are in the page cache when
/// this returns, so a process crash loses nothing, and a power loss may lose the
/// last records. For logs that are telemetry, or whose loss a replay ledger covers.
pub fn append_secret_line_unsynced(path: &Path, line: &str) -> AppResult<()> {
    append_line(path, line, AppendSync::None)
}

#[derive(Clone, Copy)]
enum AppendSync {
    None,
    Full,
    Ordered,
}

fn append_line(path: &Path, line: &str, sync: AppendSync) -> AppResult<()> {
    if let Some(parent) = path.parent() {
        create_dir_all(parent)?;
    }

    // Read access too: the tail byte is checked below.
    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .mode(0o600)
            .open(path)
            .map_err(|error| {
                AppError::from(crate::app_error::PersistenceError::io(
                    error,
                    format!("open {}", display_path(path)),
                ))
            })?
    };

    #[cfg(not(unix))]
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|error| {
            AppError::from(crate::app_error::PersistenceError::io(
                error,
                format!("open {}", display_path(path)),
            ))
        })?;

    // Keep one logical JSONL record in one append buffer. In particular, do
    // not expose a newline-less JSON write that another O_APPEND writer can
    // interleave with before the terminator is written.
    let mut record = Vec::with_capacity(line.len().saturating_add(2));
    // A record torn by a crash leaves a tail without its newline; appending right
    // after it would fuse the new record into the torn one and lose both. Start the
    // new record on its own line instead.
    if tail_is_unterminated(&file) {
        record.push(b'\n');
    }
    record.extend_from_slice(line.as_bytes());
    record.push(b'\n');
    file.write_all(&record)
        .and_then(|_| match sync {
            AppendSync::None => Ok(()),
            AppendSync::Full => crate::storage_atomic::traced_sync(&file, "file"),
            AppendSync::Ordered => {
                crate::storage_atomic::traced_sync_with(&file, "file", Durability::Ordered)
            }
        })
        .map_err(|error| {
            AppError::from(crate::app_error::PersistenceError::io(
                error,
                format!("append {}", display_path(path)),
            ))
        })?;
    // Storage design section 5 row 7 (effect, then log). The offset the bytes
    // landed at is this descriptor's position after its own `O_APPEND` write,
    // whatever other appenders did; it is read only when a journal will hold
    // it, so a process without a journaled plane makes no extra call.
    let offset = if crate::durable_plane::hooks::active() {
        use std::io::Seek;
        file.stream_position()
            .or_else(|_| file.metadata().map(|metadata| metadata.len()))
            .map(|end| end.saturating_sub(record.len() as u64))
            .unwrap_or(0)
    } else {
        0
    };
    crate::durable_plane::hooks::journal(JournalRecord::FileAppend {
        path,
        offset,
        bytes: &record,
    });
    Ok(())
}

/// Whether the file is non-empty and its last byte is not a newline.
#[cfg(unix)]
fn tail_is_unterminated(file: &fs::File) -> bool {
    use std::os::unix::fs::FileExt;
    let Ok(length) = file.metadata().map(|metadata| metadata.len()) else {
        return false;
    };
    if length == 0 {
        return false;
    }
    let mut last = [0u8; 1];
    match file.read_exact_at(&mut last, length - 1) {
        Ok(()) => last[0] != b'\n',
        Err(_) => false,
    }
}

#[cfg(not(unix))]
fn tail_is_unterminated(_file: &fs::File) -> bool {
    false
}

/// Persist newly created directory entries, including missing ancestors.
/// Graph lookups call this to heal their layout on reads; an existing directory
/// changes nothing and must not force a full-drive flush on macOS.
pub fn create_dir_all(path: &Path) -> AppResult<()> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    let result = match fs::create_dir(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                create_dir_all(parent)?;
            }
            fs::create_dir(path)
        }
        result => result,
    };
    match result {
        Ok(()) => {
            if let Some(parent) = path.parent() {
                // A single-component relative path has an empty parent: its
                // new entry belongs to the current directory.
                let parent = if parent.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    parent
                };
                sync_parent_dir(parent).map_err(AppError::from)?;
            }
            Ok(())
        }
        // Also accepts a directory made by a concurrent creator, which owns
        // the sync of its new entry, just as we own the successful mkdir above.
        Err(_) if path.is_dir() => Ok(()),
        Err(error) => Err(AppError::from(crate::app_error::PersistenceError::io(
            error,
            format!("create {}", display_path(path)),
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_test_path(name: &str) -> std::path::PathBuf {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir().join(format!("mnemosyne-storage-{name}-{suffix}.json"))
    }

    /// W3: the unsynced append writes the same bytes without forcing the file; the
    /// forced one still forces it exactly once. (Syncs are counted per thread.)
    #[test]
    fn unsynced_append_writes_the_record_without_a_sync() {
        let root = temp_test_path("append").with_extension("");
        let path = root.join("log.jsonl");
        let before = crate::storage_atomic::thread_sync_count("file");
        append_secret_line_unsynced(&path, r#"{"n":1}"#).expect("unsynced append");
        append_secret_line_unsynced(&path, r#"{"n":2}"#).expect("unsynced append");
        assert_eq!(
            crate::storage_atomic::thread_sync_count("file"),
            before,
            "no sync for an unsynced append"
        );
        append_secret_line(&path, r#"{"n":3}"#).expect("forced append");
        assert_eq!(
            crate::storage_atomic::thread_sync_count("file"),
            before + 1,
            "the forced append syncs once"
        );
        assert_eq!(
            fs::read_to_string(&path).expect("read log"),
            "{\"n\":1}\n{\"n\":2}\n{\"n\":3}\n"
        );
        let _ = fs::remove_dir_all(root);
    }

    /// A record torn by a crash leaves a tail with no newline. The next append
    /// starts its own line, so the torn fragment costs one unreadable line and
    /// not the record after it.
    #[test]
    fn append_after_a_torn_tail_starts_a_fresh_line() {
        let root = temp_test_path("torn").with_extension("");
        let path = root.join("log.jsonl");
        create_dir_all(&root).expect("root");
        fs::write(&path, "{\"n\":1}\n{\"n\":2,\"tor").expect("torn tail");
        append_secret_line_unsynced(&path, r#"{"n":3}"#).expect("append after tear");
        let raw = fs::read_to_string(&path).expect("read log");
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(serde_json::from_str::<serde_json::Value>(lines[1]).is_err());
        assert_eq!(
            lines[2], r#"{"n":3}"#,
            "the new record is intact on its own line"
        );
        // A clean tail gets no blank line.
        append_secret_line(&path, r#"{"n":4}"#).expect("append after a clean tail");
        assert_eq!(
            fs::read_to_string(&path).expect("read log").lines().count(),
            4
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn write_bytes_creates_parent_and_overwrites() {
        let root = temp_test_path("bytes").with_extension("");
        let path = root.join("nested").join("blob.bin");
        write_bytes(&path, b"first").expect("write first bytes");
        write_bytes(&path, b"second").expect("write second bytes");
        let bytes = read_bytes(&path).expect("read bytes");
        assert_eq!(bytes, b"second");
        let leftovers = fs::read_dir(path.parent().expect("parent"))
            .expect("read parent")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
            .count();
        assert_eq!(leftovers, 0);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn create_dir_all_creates_nested_directory() {
        let root = temp_test_path("mkdir").with_extension("");
        let path = root.join("nested").join("jobs");

        create_dir_all(&path).expect("create directory");

        assert!(path.is_dir());
        create_dir_all(&path).expect("create existing directory");
        assert!(path.is_dir());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn create_dir_all_refuses_file_at_target_or_ancestor() {
        let root = temp_test_path("mkdir-file").with_extension("");
        let path = root.join("file");
        write_bytes(&path, b"keep").expect("write blocking file");

        assert!(create_dir_all(&path).is_err());
        assert!(create_dir_all(&path.join("child")).is_err());
        assert_eq!(read_bytes(&path).expect("read blocking file"), b"keep");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn copy_file_atomic_creates_parent_and_overwrites() {
        let root = temp_test_path("copy").with_extension("");
        let source = root.join("source.bin");
        let target = root.join("nested").join("target.bin");
        write_bytes(&source, b"first").expect("write source bytes");
        write_bytes(&target, b"stale").expect("write stale target bytes");

        let bytes_copied = copy_file_atomic(&source, &target).expect("copy file");

        assert_eq!(bytes_copied, 5);
        let bytes = read_bytes(&target).expect("read target bytes");
        assert_eq!(bytes, b"first");
        let leftovers = fs::read_dir(target.parent().expect("parent"))
            .expect("read parent")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
            .count();
        assert_eq!(leftovers, 0);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn remove_file_helpers_remove_and_tolerate_missing() {
        let root = temp_test_path("remove").with_extension("");
        let path = root.join("nested").join("stale.bin");
        write_bytes(&path, b"stale").expect("write stale bytes");

        assert!(remove_file_if_exists(&path).expect("remove existing file"));
        assert!(!path.exists());
        assert!(!remove_file_if_exists(&path).expect("ignore missing file"));

        let missing = root.join("missing.bin");
        let error = remove_file(&missing).expect_err("missing remove should error");
        assert!(error.to_string().contains("remove "));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn remove_dir_all_removes_nested_directory() {
        let root = temp_test_path("remove-dir").with_extension("");
        let path = root.join("nested").join("stale.bin");
        write_bytes(&path, b"stale").expect("write stale bytes");

        remove_dir_all(&root).expect("remove directory tree");

        assert!(!root.exists());
        let error = remove_dir_all(&root).expect_err("missing directory should error");
        assert!(error.to_string().contains("remove directory "));
    }

    #[test]
    fn append_secret_line_creates_and_appends_lines() {
        let root = temp_test_path("append-secret").with_extension("");
        let path = root.join("nested").join("audit.jsonl");

        append_secret_line(&path, "{\"a\":1}").expect("append first line");
        append_secret_line(&path, "{\"b\":2}").expect("append second line");

        let raw = fs::read_to_string(&path).expect("read audit lines");
        assert_eq!(raw, "{\"a\":1}\n{\"b\":2}\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = fs::remove_dir_all(root);
    }
}
