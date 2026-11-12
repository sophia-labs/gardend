//! The hook sites later cloud-4 lanes fill, as documented no-ops.
//!
//! Each write path calls [`journal`] after its local effect ("effect, then
//! log", storage design section 3.1); each reply that reports durability goes
//! through [`reply_durability`]; each bulk load calls [`ingest_barrier`] after
//! it commits. Boot and stop go through `durable_plane::boot_sequence` and
//! `stop_sequence`. None of these dispatches anywhere yet: outside tests every
//! body here compiles to nothing (or, for `reply_durability`, to exactly the
//! verdict the reply computed before), so no write path's timing changes.
//!
//! | Hook | Called from | Filled by (storage.md section 5) |
//! |---|---|---|
//! | `journal(Ydoc)` | `Room::update_doc_classified`, `Room::apply_client_update_inner` | row 5 |
//! | `journal(Ledger)` | `LedgerRoom::append`, `LedgerRoom::apply` | row 6 |
//! | `journal(File*)` | `storage_file_ops` write, copy, link, append and remove helpers | row 7 (row 8 audits the writers that bypass them) |
//! | `reply_durability` | `document_mutation_service`, `document_create_once_mcp` | row 10 |
//! | `ingest_barrier` | `datasheet_import::import_into_store`, `ledger_fold::tail` rebuild | rows 4 and 9 (`oxigraph-wal.md` section 3.3) |
//! | boot: hydrate, replay | `PlaneSelection::hydrate_and_replay` (gardend boot) | rows 4 and 13 |
//! | stop: seal and ship | `PlaneSelection::final_checkpoint` (gardend stop) | rows 4 and 13 |
//!
//! Under `cfg(test)` every hook also reports a [`HookEvent`] to a recorder
//! armed on the current thread (see [`recorder`]), which is how the tests pin
//! the order of these calls against the real writes around them.

use std::path::Path;

use super::JournalRecord;
use crate::document_mcp_write_payloads::{write_durability_verdict, WriteDurability};

/// A write's record, handed over after the write's local effect. A no-op
/// until the journal (row 4) routes it to `DurablePlane::journal` on the
/// process's plane.
#[inline(always)]
pub(crate) fn journal(record: JournalRecord<'_>) {
    witness(|| HookEvent::journal(&record));
    let _ = record;
}

/// The durability a reply reports (row 10 fills this: await
/// `DurablePlane::durable` for the journal sequence the write's records got,
/// and answer `journaled`). Today it is exactly the verdict the reply sites
/// computed before the seam, read after the hook: the plane semantics, then
/// the three watermarks.
pub(crate) fn reply_durability(requested: bool, write_epoch: u64) -> WriteDurability {
    witness(|| HookEvent::ReplyDurable { write_epoch });
    write_durability_verdict(
        requested,
        crate::cell_durability::durable_plane_semantics(),
        crate::cell_durability::durability_watermarks(),
        write_epoch,
    )
}

/// A bulk load into `store` has committed. Bulk loads ingest SST files and
/// bypass RocksDB's write-ahead log, so the journal (rows 4 and 9) must hold
/// this store's later batches until a checkpoint covering the load commits
/// (`oxigraph-wal.md` section 3.3). A no-op today; call it after the load's
/// commit and before the next write to the store.
#[inline(always)]
pub(crate) fn ingest_barrier(store: &oxigraph::store::Store) {
    witness(|| HookEvent::IngestBarrier);
    let _ = store;
}

/// Report a seam point to the test recorder. Compiles to nothing outside
/// tests.
#[inline(always)]
pub(crate) fn witness(event: impl FnOnce() -> HookEvent) {
    #[cfg(test)]
    recorder::record(event);
    #[cfg(not(test))]
    let _ = event;
}

/// A seam point, as the test recorder sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))] // read only by the recorder's tests
pub(crate) enum HookEvent {
    Hydrate,
    Replay,
    SealJournal,
    /// A checkpoint attempt reached its plane.
    Checkpoint,
    Journal {
        kind: JournalKind,
        path: Option<std::path::PathBuf>,
    },
    ReplyDurable {
        write_epoch: u64,
    },
    IngestBarrier,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))] // read only by the recorder's tests
pub(crate) enum JournalKind {
    Ydoc,
    LedgerAppended,
    LedgerApplied,
    FilePut,
    FileCopy,
    FileAppend,
    FileRemove,
    TreeRemove,
}

impl HookEvent {
    fn journal(record: &JournalRecord<'_>) -> Self {
        use super::LedgerChange;
        let (kind, path): (JournalKind, Option<&Path>) = match record {
            JournalRecord::Ydoc { room, .. } => (JournalKind::Ydoc, Some(*room)),
            JournalRecord::Ledger {
                change: LedgerChange::Appended { .. },
                ..
            } => (JournalKind::LedgerAppended, None),
            JournalRecord::Ledger {
                change: LedgerChange::Applied { .. },
                ..
            } => (JournalKind::LedgerApplied, None),
            JournalRecord::FilePut { path, .. } => (JournalKind::FilePut, Some(*path)),
            JournalRecord::FileCopy { path, .. } => (JournalKind::FileCopy, Some(*path)),
            JournalRecord::FileAppend { path, .. } => (JournalKind::FileAppend, Some(*path)),
            JournalRecord::FileRemove { path } => (JournalKind::FileRemove, Some(*path)),
            JournalRecord::TreeRemove { path } => (JournalKind::TreeRemove, Some(*path)),
        };
        Self::Journal {
            kind,
            path: path.map(Path::to_path_buf),
        }
    }
}

/// The per-thread hook recorder (tests only). Arm it with [`Recorder::start`]
/// or [`Recorder::with_probe`]; it sees only hooks that run on the arming
/// thread, so tests running in parallel never see each other's writes.
#[cfg(test)]
pub(crate) mod recorder {
    use super::HookEvent;
    use std::cell::RefCell;
    use std::marker::PhantomData;
    use std::rc::Rc;

    type Probe = Box<dyn FnMut(&HookEvent)>;

    struct Recording {
        events: Vec<HookEvent>,
        probe: Option<Probe>,
    }

    thread_local! {
        static RECORDING: RefCell<Option<Recording>> = const { RefCell::new(None) };
    }

    pub(crate) fn record(event: impl FnOnce() -> HookEvent) {
        let armed = RECORDING.with(|slot| {
            let mut slot = slot.borrow_mut();
            let recording = slot.as_mut()?;
            let event = event();
            recording.events.push(event.clone());
            Some((recording.probe.take(), event))
        });
        // The probe runs outside the borrow: it may write, and so reach more
        // hooks, which are recorded without re-entering the probe.
        if let Some((Some(mut probe), event)) = armed {
            probe(&event);
            RECORDING.with(|slot| {
                if let Some(recording) = slot.borrow_mut().as_mut() {
                    recording.probe.get_or_insert(probe);
                }
            });
        }
    }

    /// Records the hooks that run on this thread while it lives.
    pub(crate) struct Recorder {
        _not_send: PhantomData<Rc<()>>,
    }

    impl Recorder {
        pub(crate) fn start() -> Self {
            Self::arm(None)
        }

        /// Also run `probe` at every hook, at the moment the hook is called:
        /// the probe sees the disk exactly as the hook's caller left it.
        pub(crate) fn with_probe(probe: impl FnMut(&HookEvent) + 'static) -> Self {
            Self::arm(Some(Box::new(probe)))
        }

        fn arm(probe: Option<Probe>) -> Self {
            RECORDING.with(|slot| {
                *slot.borrow_mut() = Some(Recording {
                    events: Vec::new(),
                    probe,
                })
            });
            Self {
                _not_send: PhantomData,
            }
        }

        pub(crate) fn events(&self) -> Vec<HookEvent> {
            RECORDING.with(|slot| {
                slot.borrow()
                    .as_ref()
                    .map(|recording| recording.events.clone())
                    .unwrap_or_default()
            })
        }
    }

    impl Drop for Recorder {
        fn drop(&mut self) {
            RECORDING.with(|slot| *slot.borrow_mut() = None);
        }
    }
}
