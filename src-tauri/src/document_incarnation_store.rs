use crate::{ids::validate_local_id, paths::document_dir};
use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};
use uuid::Uuid;

/// The identities creates have asked for and not yet published, keyed by
/// (graph directory name, document id): every reader builds its graph
/// directory its own way (`existing_graph_dir`, a room's, a pull's), but all
/// of them end in the graph's own folder.
///
/// A create (`source_sync::apply_lifecycle_operation`) makes its document
/// readable with its `document.write` before it publishes the identity the
/// client minted. Any reader in between (the blob route, a room open, a pull,
/// another push's validation) used to mint a random identity there, which
/// then fenced the create out for good. While a create holds a reservation,
/// such a reader publishes the reserved identity instead; with none (every
/// document created before incarnations existed, or not by a client-minted
/// create) it mints, as before.
type ReservationKey = (std::ffi::OsString, String);

fn reservations() -> &'static Mutex<HashMap<ReservationKey, String>> {
    static RESERVED: OnceLock<Mutex<HashMap<ReservationKey, String>>> = OnceLock::new();
    RESERVED.get_or_init(Default::default)
}

fn reservation_key(graph_dir: &Path, document_id: &str) -> ReservationKey {
    (
        graph_dir
            .file_name()
            .map(std::ffi::OsStr::to_os_string)
            .unwrap_or_else(|| graph_dir.as_os_str().to_os_string()),
        document_id.to_string(),
    )
}

/// Held by a create from before its document becomes readable until it has
/// published its identity. Dropping it ends the reservation (only its own: a
/// later reservation for the same document is left in place).
pub(crate) struct IncarnationReservation {
    key: ReservationKey,
    incarnation: String,
}

impl Drop for IncarnationReservation {
    fn drop(&mut self) {
        let mut reserved = reservations().lock().unwrap_or_else(|e| e.into_inner());
        if reserved.get(&self.key) == Some(&self.incarnation) {
            reserved.remove(&self.key);
        }
    }
}

pub(crate) fn reserve_document_incarnation(
    graph_dir: &Path,
    document_id: &str,
    requested: &str,
) -> Result<IncarnationReservation, String> {
    let path = incarnation_path(graph_dir, document_id)?;
    let incarnation = parse_incarnation(&path, requested)?;
    let key = reservation_key(graph_dir, document_id);
    reservations()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key.clone(), incarnation.clone());
    Ok(IncarnationReservation { key, incarnation })
}

fn reserved_incarnation(graph_dir: &Path, document_id: &str) -> Option<String> {
    reservations()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&reservation_key(graph_dir, document_id))
        .cloned()
}

pub(crate) const DOCUMENT_INCARNATION_HEADER: &str = "x-document-incarnation";
pub(crate) const DOCUMENT_INCARNATION_QUERY: &str = "document_incarnation";
pub(crate) const DOCUMENT_INCARNATION_FILE: &str = ".incarnation-id";

fn incarnation_path(graph_dir: &Path, document_id: &str) -> Result<PathBuf, String> {
    validate_local_id(document_id, "document_id")?;
    Ok(document_dir(graph_dir, document_id)?.join(DOCUMENT_INCARNATION_FILE))
}

fn parse_incarnation(path: &Path, value: &str) -> Result<String, String> {
    let normalized = value.trim();
    Uuid::parse_str(normalized).map_err(|error| {
        format!(
            "invalid document incarnation at {}: {error}",
            path.display()
        )
    })?;
    Ok(normalized.to_string())
}

/// The classified failure mode of [`ensure_document_incarnation_id_with_requested`]
/// (D21). `Mismatch` is the ONE case a caller should code
/// `stale_document_incarnation` — a genuine cross-writer identity race.
/// `Fault` is everything else (an invalid id, a corrupt on-disk sidecar UUID,
/// the document directory disappearing, read/write/sync I/O failure): a
/// local durability fault, never a remote lifecycle fact, and must never be
/// coded as a Law VI fence.
#[derive(Debug)]
pub(crate) enum DocumentIncarnationFault {
    Mismatch { expected: String, actual: String },
    Fault(String),
}

impl std::fmt::Display for DocumentIncarnationFault {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DocumentIncarnationFault::Mismatch { expected, actual } => write!(
                formatter,
                "document incarnation conflict: expected {expected}, actual {actual}"
            ),
            DocumentIncarnationFault::Fault(message) => formatter.write_str(message),
        }
    }
}

/// Return the durable identity of one document incarnation.
///
/// The sidecar lives inside the document directory, so the canonical deletion
/// tail removes it with the old document and a trusted same-ID recreation gets
/// a new UUID. `create_new` makes lazy migration of legacy documents safe under
/// concurrent snapshot/room reads: exactly one caller publishes the identity
/// and every loser rereads that winner.
pub(crate) fn ensure_document_incarnation_id(
    graph_dir: &Path,
    document_id: &str,
) -> Result<String, String> {
    ensure_document_incarnation_id_with_requested(graph_dir, document_id, None)
        .map_err(|fault| fault.to_string())
}

/// The published identity of one document incarnation, `None` while none has
/// been published. Never writes: a hosted Viewer's room open reads it.
pub(crate) fn read_document_incarnation_id(
    graph_dir: &Path,
    document_id: &str,
) -> Result<Option<String>, String> {
    let path = incarnation_path(graph_dir, document_id)?;
    match fs::read_to_string(&path) {
        Ok(value) => parse_incarnation(&path, &value).map(Some),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!(
            "read document incarnation {}: {error}",
            path.display()
        )),
    }
}

/// Replace a published identity `from` with `to`, only while `from` is still
/// the published one: the repair of a create or recreate stuck behind an
/// identity a reader minted in its window (`source_sync::try_adopt_identity`).
/// Atomic: the old or the new identity is on disk, never neither.
pub(crate) fn adopt_document_incarnation(
    graph_dir: &Path,
    document_id: &str,
    from: &str,
    to: &str,
) -> Result<(), String> {
    let path = incarnation_path(graph_dir, document_id)?;
    let to = parse_incarnation(&path, to)?;
    match read_document_incarnation_id(graph_dir, document_id)? {
        Some(current) if current == from.trim() => {}
        Some(current) => {
            return Err(format!(
                "document incarnation changed under the adoption: expected {from}, found {current}"
            ))
        }
        None => return Err("document has no published incarnation to adopt from".to_string()),
    }
    crate::storage_atomic::write_bytes_atomic(
        &path,
        &crate::storage_atomic::atomic_temp_path(&path),
        to.as_bytes(),
        None,
    )
    .map_err(|error| format!("adopt document incarnation {}: {error}", path.display()))?;
    // Written outside the file helpers (temp file and rename): journaled here, as the create's
    // publish is below (storage design section 5 row 8). Without it a replay brings back the
    // identity the repair replaced, and the create it repaired is fenced out again.
    crate::durable_plane::hooks::journal(crate::durable_plane::JournalRecord::FilePut {
        path: &path,
        bytes: to.as_bytes(),
    });
    Ok(())
}

/// Publish or verify a caller-minted document-lifetime identity.
///
/// Offline document creation must be able to bind the provisional local
/// Y.Doc to the exact lifetime the cell will later create. `create_new` keeps
/// concurrent first writers safe; an already-published different identity is
/// a hard fence rather than a last-writer-wins replacement.
pub(crate) fn ensure_document_incarnation_id_with_requested(
    graph_dir: &Path,
    document_id: &str,
    requested: Option<&str>,
) -> Result<String, DocumentIncarnationFault> {
    let path = incarnation_path(graph_dir, document_id).map_err(DocumentIncarnationFault::Fault)?;
    let requested = requested
        .map(|value| parse_incarnation(&path, value))
        .transpose()
        .map_err(DocumentIncarnationFault::Fault)?;
    loop {
        match fs::read_to_string(&path) {
            Ok(value) => {
                let actual =
                    parse_incarnation(&path, &value).map_err(DocumentIncarnationFault::Fault)?;
                if requested
                    .as_deref()
                    .is_some_and(|expected| expected != actual)
                {
                    return Err(DocumentIncarnationFault::Mismatch {
                        expected: requested.as_deref().unwrap_or_default().to_string(),
                        actual,
                    });
                }
                return Ok(actual);
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return Err(DocumentIncarnationFault::Fault(format!(
                    "read document incarnation {}: {error}",
                    path.display()
                )))
            }
        }

        let parent = path.parent().ok_or_else(|| {
            DocumentIncarnationFault::Fault(format!(
                "document incarnation has no parent: {}",
                path.display()
            ))
        })?;
        // Never create the document directory here. The caller has already
        // established authoritative document existence. If deletion removes
        // the directory between that check and this write, fail closed instead
        // of recreating an empty directory whose token could later be inherited
        // by a same-ID replacement.
        if !parent.is_dir() {
            return Err(DocumentIncarnationFault::Fault(format!(
                "document directory disappeared before incarnation write: {}",
                parent.display()
            )));
        }
        // A create in flight for this document: publish the identity it was
        // given, never a fresh one (see `reservations`).
        let incarnation = requested
            .clone()
            .or_else(|| reserved_incarnation(graph_dir, document_id))
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                file.write_all(incarnation.as_bytes()).map_err(|error| {
                    DocumentIncarnationFault::Fault(format!(
                        "write document incarnation {}: {error}",
                        path.display()
                    ))
                })?;
                crate::storage_atomic::traced_sync(&file, "incarnation").map_err(|error| {
                    DocumentIncarnationFault::Fault(format!(
                        "sync document incarnation {}: {error}",
                        path.display()
                    ))
                })?;
                // Written outside the file helpers (create-new): journaled here
                // (storage design section 5 row 8).
                crate::durable_plane::hooks::journal(
                    crate::durable_plane::JournalRecord::FilePut {
                        path: &path,
                        bytes: incarnation.as_bytes(),
                    },
                );
                return Ok(incarnation);
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(DocumentIncarnationFault::Fault(format!(
                    "create document incarnation {}: {error}",
                    path.display()
                )))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_is_stable_until_the_document_directory_is_replaced() {
        let root =
            std::env::temp_dir().join(format!("sophia-document-incarnation-{}", Uuid::new_v4()));
        let graph_dir = root.join("graph-a");
        let document_id = "doc-a";

        fs::create_dir_all(document_dir(&graph_dir, document_id).unwrap()).unwrap();
        let first = ensure_document_incarnation_id(&graph_dir, document_id).unwrap();
        let again = ensure_document_incarnation_id(&graph_dir, document_id).unwrap();
        assert_eq!(first, again);

        fs::remove_dir_all(document_dir(&graph_dir, document_id).unwrap()).unwrap();
        fs::create_dir_all(document_dir(&graph_dir, document_id).unwrap()).unwrap();
        let replacement = ensure_document_incarnation_id(&graph_dir, document_id).unwrap();
        assert_ne!(first, replacement);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn missing_document_directory_is_not_recreated() {
        let root =
            std::env::temp_dir().join(format!("sophia-document-incarnation-{}", Uuid::new_v4()));
        let graph_dir = root.join("graph-a");
        let document_id = "deleted-doc";
        let document_path = document_dir(&graph_dir, document_id).unwrap();

        let error = ensure_document_incarnation_id(&graph_dir, document_id).unwrap_err();

        assert!(error.contains("document directory disappeared"));
        assert!(!document_path.exists());
    }

    /// Before the reservation existed this failed: the unrequested read
    /// minted a random identity and the create's own publish was a Mismatch.
    #[test]
    fn a_read_inside_a_create_window_publishes_the_create_identity() {
        let root =
            std::env::temp_dir().join(format!("sophia-document-incarnation-{}", Uuid::new_v4()));
        let graph_dir = root.join("graph-a");
        let document_id = "doc-new";
        let requested = Uuid::new_v4().to_string();
        let reservation =
            reserve_document_incarnation(&graph_dir, document_id, &requested).unwrap();
        // The create's document.write has landed: the document is readable.
        fs::create_dir_all(document_dir(&graph_dir, document_id).unwrap()).unwrap();
        // A reader that built the graph directory another way (`root/./graph-a`).
        let other_spelling = root.join(".").join("graph-a");
        let read = ensure_document_incarnation_id(&other_spelling, document_id).unwrap();
        assert_eq!(read, requested);
        // The create's own publish agrees instead of failing as Mismatch.
        let published = ensure_document_incarnation_id_with_requested(
            &graph_dir,
            document_id,
            Some(&requested),
        )
        .unwrap();
        assert_eq!(published, requested);
        drop(reservation);
        fs::remove_dir_all(root).unwrap();
    }

    /// A document no create is reserving (one made before incarnations
    /// existed) still gets an identity minted on its first read.
    #[test]
    fn an_unreserved_document_is_minted_on_first_read_and_a_reservation_ends() {
        let root =
            std::env::temp_dir().join(format!("sophia-document-incarnation-{}", Uuid::new_v4()));
        let graph_dir = root.join("graph-b");
        fs::create_dir_all(document_dir(&graph_dir, "legacy").unwrap()).unwrap();
        let minted = ensure_document_incarnation_id(&graph_dir, "legacy").unwrap();
        assert!(Uuid::parse_str(&minted).is_ok());

        let requested = Uuid::new_v4().to_string();
        let first = reserve_document_incarnation(&graph_dir, "later", &requested).unwrap();
        let second_id = Uuid::new_v4().to_string();
        let second = reserve_document_incarnation(&graph_dir, "later", &second_id).unwrap();
        drop(first);
        assert_eq!(
            reserved_incarnation(&graph_dir, "later").as_deref(),
            Some(second_id.as_str()),
            "an earlier reservation's drop leaves a later one"
        );
        drop(second);
        assert_eq!(reserved_incarnation(&graph_dir, "later"), None);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn adoption_replaces_only_the_identity_it_names() {
        let root =
            std::env::temp_dir().join(format!("sophia-document-incarnation-{}", Uuid::new_v4()));
        let graph_dir = root.join("graph-c");
        fs::create_dir_all(document_dir(&graph_dir, "d").unwrap()).unwrap();
        let foreign = ensure_document_incarnation_id(&graph_dir, "d").unwrap();
        let client = Uuid::new_v4().to_string();
        let other = Uuid::new_v4().to_string();
        assert!(adopt_document_incarnation(&graph_dir, "d", &other, &client).is_err());
        assert_eq!(
            read_document_incarnation_id(&graph_dir, "d")
                .unwrap()
                .as_deref(),
            Some(foreign.as_str())
        );
        adopt_document_incarnation(&graph_dir, "d", &foreign, &client).unwrap();
        assert_eq!(
            ensure_document_incarnation_id_with_requested(&graph_dir, "d", Some(&client)).unwrap(),
            client
        );
        fs::remove_dir_all(root).unwrap();
    }
}
