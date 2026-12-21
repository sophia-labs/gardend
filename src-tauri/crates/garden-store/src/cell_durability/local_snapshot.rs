//! [`LocalSnapshotPlane`]: today's durable plane for hosted cells.
//!
//! A `CURRENT` pointer names one immutable `snap-NNNNNN` directory under
//! `GARDEN_DURABLE_DIR` (see the parent module's docs for the layout and the
//! consistency model). This file holds the plane's half of a checkpoint and
//! its hydrate, moved here unchanged from `cell_durability.rs` when the
//! `DurablePlane` seam was cut (cloud-4 storage design, section 5 rows 1 and
//! 2); the snapshot-directory primitives they call (`publish_current`,
//! `prune_snapshots`, `copy_tree`, the ship walk and the rest) stay in the
//! parent, beside `boot_repair`, which uses them too. The U8 write lease's
//! Gates A, B and C are this plane's: the object plane fences per journal
//! batch instead (design section 4.5). `// U1: delete with the snapshot
//! flush path`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use super::{
    begin_profile_hydration, copy_snapshot_tree, display, finish_profile_hydration,
    is_valid_snap_name, link_tree_missing, max_existing_snap_seq, parse_seq, profile_has_content,
    prune_snapshots, publish_current, read_current, ship_staging_tree,
    trees_equal_ignoring_clean_stores, verify_snapshot_complete, Capture, FlushOutcome,
    HydrateMode, HydrateOutcome, BUILDING_PREFIX, CURRENT_FILE, SNAP_PREFIX,
};
use crate::cell_durability_trace::{FailedPhase, FlushTrace, TimingPhase};
use crate::durable_plane::{
    CheckpointBase, CheckpointOutcome, CheckpointStart, ColdFetch, Commit, DurableAck,
    DurablePlane, DurableWait, JournalRecord, JournalSeq, PlaneKind,
};

/// The `CURRENT` and `snap-*` directory plane under one durable dir.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalSnapshotPlane {
    durable_dir: PathBuf,
}

impl LocalSnapshotPlane {
    pub fn new(durable_dir: impl Into<PathBuf>) -> Self {
        Self {
            durable_dir: durable_dir.into(),
        }
    }
}

impl DurablePlane for LocalSnapshotPlane {
    fn kind(&self) -> PlaneKind {
        PlaneKind::LocalSnapshot
    }

    /// Restore the latest durable snapshot into `profile_dir` if the profile
    /// is empty or absent; see `cell_durability::hydrate_detailed`.
    fn hydrate(&self, profile_dir: &Path) -> Result<HydrateOutcome, String> {
        let durable_dir = self.durable_dir.as_path();
        // First-call proof only. Warm/fresh/failed hydrate outcomes deliberately
        // leave no seed, so the first observed store remains dirty by default.
        let hydrate_epoch_before_copy = begin_profile_hydration(profile_dir);
        if profile_has_content(profile_dir) {
            log::info!(
                "durable hydrate skipped: profile dir {} is non-empty (same-pod restart)",
                display(profile_dir)
            );
            return Ok(HydrateOutcome {
                mode: HydrateMode::WarmProfile,
                snapshot_id: None,
                hydrated_bytes: None,
            });
        }

        let current_path = durable_dir.join(CURRENT_FILE);
        let snap_name = match fs::read_to_string(&current_path) {
            Ok(raw) => raw.trim().to_string(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                log::info!(
                    "durable hydrate: no {} under {} — fresh profile (first boot)",
                    CURRENT_FILE,
                    display(durable_dir)
                );
                return Ok(HydrateOutcome {
                    mode: HydrateMode::Fresh,
                    snapshot_id: None,
                    hydrated_bytes: None,
                });
            }
            Err(error) => return Err(format!("read durable {}: {error}", display(&current_path))),
        };

        if !is_valid_snap_name(&snap_name) {
            return Err(format!(
                "durable {} names an invalid snapshot {snap_name:?}",
                CURRENT_FILE
            ));
        }
        let mut snap_name = snap_name;
        let mut snap_dir = durable_dir.join(&snap_name);
        if !snap_dir.is_dir() {
            // Self-heal a dangling CURRENT (e.g. a prune raced a briefly
            // overlapping writer): every snap-* dir is complete by construction
            // (claimed via atomic rename), so the newest one present is safe.
            let fallback_seq = max_existing_snap_seq(durable_dir)?;
            if fallback_seq == 0 {
                return Err(format!(
                    "durable {} points at missing snapshot {} and no other snapshots exist",
                    CURRENT_FILE,
                    display(&snap_dir)
                ));
            }
            let fallback = format!("{SNAP_PREFIX}{fallback_seq:06}");
            log::warn!(
                "durable {} points at missing snapshot {snap_name}; falling back to newest complete snapshot {fallback}",
                CURRENT_FILE
            );
            snap_name = fallback;
            snap_dir = durable_dir.join(&snap_name);
        }

        let started = Instant::now();
        fs::create_dir_all(profile_dir)
            .map_err(|error| format!("create profile dir {}: {error}", display(profile_dir)))?;
        let bytes = copy_snapshot_tree(&snap_dir, profile_dir)?;
        finish_profile_hydration(profile_dir, &snap_dir, hydrate_epoch_before_copy);
        log::info!(
            "durable hydrate: restored {snap_name} ({} bytes) into {} in {:?}",
            bytes,
            display(profile_dir),
            started.elapsed()
        );
        Ok(HydrateOutcome {
            mode: HydrateMode::Restored,
            snapshot_id: Some(snap_name),
            hydrated_bytes: Some(bytes),
        })
    }

    /// The snapshot is the whole state: nothing is held above it.
    fn replay(&self, _profile_dir: &Path) -> Result<(), String> {
        Ok(())
    }

    /// Gate A, then the base: the newest published snapshot and the next
    /// sequence, which is never reused.
    fn begin_checkpoint(
        &self,
        _profile_dir: &Path,
        trace: &FlushTrace,
    ) -> Result<CheckpointStart, String> {
        let durable_dir = self.durable_dir.as_path();
        // Gate A (U8 spec §3.4) — the cross-process write lease's zero-I/O
        // check, evaluated for every flush attempt regardless of force. A no-op
        // whenever no lease is active: `cell_lease::handle()` is `None` on
        // desktop and on legacy-unfenced boots (no `GARDEN_DURABLE_EPOCH`), which
        // preserves today's behavior byte for byte on both paths. `false` here
        // covers "never yet renewed" (still inside the boot-time effective
        // wait), "margin exhausted", and a latched publish fence. A successful
        // renew clears a recoverable publish fence; until then Gate A must not
        // allow another intent to overwrite the unresolved pending snapshot.
        if let Some(lease) = crate::cell_lease::handle() {
            // TEST-ONLY escape hatch (U8 spec section 6.2, Z1 bypass-injection) —
            // never set by production pod specs; exists solely so the integration
            // suite can prove Gate B/C are an independent fencing layer, not
            // merely downstream of Gate A's own check.
            let bypass_gate_a = std::env::var("GARDEN_LEASE_TEST_BYPASS_GATE_A").is_ok();
            if bypass_gate_a {
                log::warn!(
                    "TEST ONLY: bypassing lease Gate A for U8 bypass-injection proof; Gates B/C remain active"
                );
            } else if lease.terminal_reason().is_some()
                || lease.is_fenced()
                || !lease.valid_with_margin()
            {
                match lease.mode() {
                    crate::cell_lease::LeaseMode::Enforce => {
                        log::warn!(
                            "durable flush FENCED at Gate A: lease for {} epoch {} is terminal, \
                             latched fenced, or has no margin remaining",
                            lease.graph_id(),
                            lease.epoch()
                        );
                        return Ok(CheckpointStart::Fenced);
                    }
                    crate::cell_lease::LeaseMode::Observe => {
                        lease.testify_observe_degraded(
                            crate::cell_lease::ObserveLeaseDegradation::GateAMargin,
                        );
                        log::warn!(
                            "durable flush WOULD HAVE been fenced at Gate A (observe mode): lease for \
                             {} epoch {} is terminal, latched fenced, or has no margin remaining — \
                             proceeding unfenced, full protocol still exercised at Gates B/C below",
                            lease.graph_id(),
                            lease.epoch()
                        );
                    }
                }
            }
        }

        let started = Instant::now();
        fs::create_dir_all(durable_dir)
            .map_err(|error| format!("create durable dir {}: {error}", display(durable_dir)))?;

        let previous = read_current(durable_dir)?;
        let previous_dir = previous.as_ref().map(|name| durable_dir.join(name));
        // Never reuse a sequence number, even one held by a complete-but-unreferenced
        // dir from an earlier crash — claiming an existing name would mean deleting a
        // tree someone else may still be writing.
        let current_seq = previous.as_ref().and_then(|name| parse_seq(name));
        trace.set_previous_sequence(current_seq);
        let next_seq = current_seq
            .unwrap_or(0)
            .max(max_existing_snap_seq(durable_dir)?)
            + 1;

        // Build under a unique temp name, then claim the final name atomically.
        // The epoch stamp (0 when no lease is active — desktop, or a
        // legacy-unfenced boot) kills the verified cross-container PID collision
        // (`std::process::id()` alone: two gateway-managed containers can share
        // PID 1 in their own namespaces on the same EFS mount) for free, and lets
        // an operator eyeball which incarnation built a stale `.building-*` dir
        // without touching the `snap-NNNNNN` namespace at all (spec §3.4).
        static BUILD_COUNTER: AtomicU64 = AtomicU64::new(0);
        let build_epoch = crate::cell_lease::handle()
            .map(|lease| lease.epoch())
            .unwrap_or(0);
        let build_name = format!(
            "{BUILDING_PREFIX}{next_seq:06}-e{build_epoch:010}-{}-{}",
            std::process::id(),
            BUILD_COUNTER.fetch_add(1, Ordering::Relaxed)
        );

        Ok(CheckpointStart::Ready(CheckpointBase {
            sequence: next_seq,
            staging_label: build_name,
            previous: previous_dir,
            started,
        }))
    }

    /// The build dir may not exist at all on the contended-skip path (no open
    /// stores backed up before the walk was skipped).
    fn abandon_checkpoint(&self, base: CheckpointBase) -> Result<(), String> {
        let build_dir = self.durable_dir.join(&base.staging_label);
        if let Err(error) = fs::remove_dir_all(&build_dir) {
            if error.kind() != std::io::ErrorKind::NotFound {
                return Err(format!(
                    "remove unchanged snapshot {}: {error}",
                    display(&build_dir)
                ));
            }
        }
        Ok(())
    }

    /// Publication: the ship walk, the dirty-skip decision, the completeness
    /// check, Gate B, the rename and `CURRENT`, Gate C, the acknowledgements
    /// and the prune.
    fn checkpoint(
        &self,
        base: CheckpointBase,
        mut capture: Capture,
        trace: &FlushTrace,
    ) -> Result<CheckpointOutcome, String> {
        let durable_dir = self.durable_dir.as_path();
        let next_seq = base.sequence;
        let next_name = format!("{SNAP_PREFIX}{next_seq:06}");
        let next_dir = durable_dir.join(&next_name);
        let build_dir = durable_dir.join(&base.staging_label);
        let previous_dir = base.previous.as_deref();
        let previous = previous_dir
            .and_then(Path::file_name)
            .map(|name| name.to_string_lossy().into_owned());
        let started = base.started;
        let lifecycle_hold = capture.take_lifecycle_hold();
        let clean_store_rels = capture.clean_store_rels();
        let mut outcome = capture.outcome();

        let result = (|| -> Result<bool, String> {
            let _lifecycle_hold = lifecycle_hold;
            // Ordinary writes have resumed. Both the publication and the
            // unchanged path must use the requirements fixed at capture.
            let required = capture
                .snapshot_roots
                .as_deref()
                .ok_or_else(|| "missing snapshot root inventory".to_string())?;
            //
            // Ship the frozen staging tree to EFS using today's
            // link-against-the-previous-generation logic. This is still O(inodes)
            // of EFS namespace work for a dirty flush, and that cost is disclosed
            // rather than hidden: it simply no longer blocks a document open, a
            // write, or a health check, because the gate was released above. v2's
            // log removes this tail entirely; P5 only de-fangs it.
            trace.set_phase(FailedPhase::Walk);
            {
                fs::create_dir_all(&build_dir)
                    .map_err(|error| format!("create {}: {error}", display(&build_dir)))?;
                ship_staging_tree(
                    capture.staging_dir(),
                    &build_dir,
                    previous_dir,
                    &mut outcome,
                )?;
            }
            trace.observe_io(
                outcome.files_copied,
                outcome.files_linked,
                outcome.stores_backed_up,
                outcome.bytes_copied,
            );

            // 3. Dirty-skip. Clean open stores are deliberately absent from the
            //    candidate tree, so compare the rest of the tree while ignoring
            //    their RocksDB files (but not authored sidecars).
            trace.set_phase(FailedPhase::Decision);
            let decision = trace.timer(TimingPhase::Decision);
            if let Some(prev_dir) = previous_dir {
                if outcome.files_copied == 0
                    && outcome.stores_backed_up == 0
                    && trees_equal_ignoring_clean_stores(&build_dir, prev_dir, clean_store_rels)
                {
                    verify_snapshot_complete(required, prev_dir)?;
                    log::debug!(
                        "durable flush no-op: nothing changed since {} ({:?})",
                        previous.as_deref().unwrap_or("?"),
                        started.elapsed()
                    );
                    return Ok(false);
                }

                // Another file changed, so a snapshot really will publish. Reuse
                // each clean store from the immutable previous snapshot without
                // touching live RocksDB or manufacturing a fresh checkpoint.
                for rel in clean_store_rels {
                    link_tree_missing(&prev_dir.join(rel), &build_dir.join(rel), &mut outcome)?;
                }
                trace.observe_io(
                    outcome.files_copied,
                    outcome.files_linked,
                    outcome.stores_backed_up,
                    outcome.bytes_copied,
                );
            }

            // 4. Refuse to publish a snapshot missing top-level profile entries —
            //    cheap insurance against any walk/skip regression silently losing
            //    a whole subtree (graphs/, metadata.oxigraph, ...).
            verify_snapshot_complete(required, &build_dir)?;
            trace.observe_io(
                outcome.files_copied,
                outcome.files_linked,
                outcome.stores_backed_up,
                outcome.bytes_copied,
            );
            drop(decision);
            Ok(true)
        })();

        let publish = match result {
            Ok(publish) => publish,
            Err(error) => {
                // Preserve partial work testimony (for example, a long hard-link
                // walk that failed near its end) before discarding the candidate.
                trace.observe_io(
                    outcome.files_copied,
                    outcome.files_linked,
                    outcome.stores_backed_up,
                    outcome.bytes_copied,
                );
                let _ = fs::remove_dir_all(&build_dir);
                return Err(error);
            }
        };
        if !publish {
            trace.set_phase(FailedPhase::Cleanup);
            self.abandon_checkpoint(base)?;
            return Ok(CheckpointOutcome::Unchanged);
        }

        // 5. Publish under the cross-process lease fence.
        trace.set_phase(FailedPhase::Publish);
        //    Gate B (U8 spec §3.4) — the real fence: a conditional publish-intent
        //    write to the lease authority, immediately before the rename that
        //    would make this build visible to `hydrate`/a racing reader. Gate A
        //    above is a cached, zero-I/O check; the window between it and here is
        //    unbounded by construction (the EFS walk above has no timeout, and
        //    84s stalls have been observed in production — spec §1.6), so a
        //    cached check alone cannot be the fence: this CAS is.
        //    `// U1: delete with the snapshot flush path`.
        if let Some(lease) = crate::cell_lease::handle() {
            if let Err(error) = lease.publish(next_seq, crate::cell_lease::PublishPhase::Intent) {
                match lease.mode() {
                    crate::cell_lease::LeaseMode::Enforce => {
                        log::warn!(
                            "durable flush FENCED at Gate B: publish_intent(seq={next_seq}) refused \
                             for lease {} epoch {} ({error:?}) — discarding the build dir, CURRENT \
                             untouched (lost work, never corruption)",
                            lease.graph_id(),
                            lease.epoch()
                        );
                        lease.mark_fenced_by_publish_error(error);
                        let _ = fs::remove_dir_all(&build_dir);
                        return Ok(CheckpointOutcome::Fenced(FlushOutcome {
                            sequence: 0,
                            ..FlushOutcome::default()
                        }));
                    }
                    crate::cell_lease::LeaseMode::Observe => {
                        lease.testify_observe_degraded(
                            crate::cell_lease::ObserveLeaseDegradation::GateBPublishIntent,
                        );
                        log::warn!(
                            "durable flush WOULD HAVE been fenced at Gate B (observe mode): \
                             publish_intent(seq={next_seq}) refused for lease {} epoch {} ({error:?}) \
                             — proceeding unfenced",
                            lease.graph_id(),
                            lease.epoch()
                        );
                    }
                }
            }
        }

        // Claim the snapshot name (atomic; the name is fresh by construction),
        // publish CURRENT, then prune old snapshots and stale build dirs. Keep the
        // existing publish timer scoped to local durable-plane publication; the
        // Gate B authority round trip above is not part of that established metric.
        let publish = trace.timer(TimingPhase::Publish);
        fs::rename(&build_dir, &next_dir).map_err(|error| {
            format!(
                "claim snapshot {} -> {}: {error}",
                display(&build_dir),
                display(&next_dir)
            )
        })?;
        publish_current(durable_dir, &next_name)?;
        outcome.published = true;
        trace.set_snapshot_sequence(next_seq);
        drop(publish);

        // The build is now VISIBLE on the durable plane (renamed and named by
        // CURRENT), whatever Gate C decides below. If the commit is refused the
        // standing snapshot becomes the successor's repair carrier (boot repair
        // `S == P` → `AcceptPending`), so the epochs it captures must never be
        // reported "revoked" by a later fence stroke — record their plane
        // visibility BEFORE Gate C can latch that stroke. Same epoch discipline
        // as the resolved watermark: only what was captured before the dirty
        // computation is claimed. On the ordinary Published path the resolved
        // watermark catches up to this same value in the outer funnel.
        capture.mark_visible();

        // Gate C (U8 spec §3.4) — `publish_commit` after `CURRENT` is rewritten.
        // Unlike Gate B, a failure here cannot be undone: the tree has already
        // advanced locally. It must nevertheless NOT acknowledge captured dirty
        // epochs or report Published. Any HTTP 409 here is positive authority
        // inconsistency and becomes terminal immediately (platform-next's current
        // `lease_contended` body does not include an epoch); an unavailable
        // authority remains a recoverable fence. The successor's boot repair
        // reconciles the local pointer. `// U1: delete with the snapshot flush
        // path`.
        if let Some(lease) = crate::cell_lease::handle() {
            if let Err(error) = lease.publish(next_seq, crate::cell_lease::PublishPhase::Commit) {
                match lease.mode() {
                    crate::cell_lease::LeaseMode::Enforce => {
                        log::error!(
                            "durable flush Gate C publish_commit(seq={next_seq}) failed for lease {} \
                             epoch {} ({error:?}) — CURRENT already advanced to {next_name}; fencing \
                             this incarnation, the successor's boot repair reconciles via S==P",
                            lease.graph_id(),
                            lease.epoch()
                        );
                        lease.mark_terminal_by_commit_refusal(error);
                        outcome.published = false;
                        return Ok(CheckpointOutcome::Fenced(outcome));
                    }
                    crate::cell_lease::LeaseMode::Observe => {
                        lease.testify_observe_degraded(
                            crate::cell_lease::ObserveLeaseDegradation::GateCPublishCommit,
                        );
                        log::warn!(
                            "durable flush Gate C WOULD HAVE fenced (observe mode): \
                             publish_commit(seq={next_seq}) failed for lease {} epoch {} ({error:?})",
                            lease.graph_id(),
                            lease.epoch()
                        );
                    }
                }
            }
        }

        // Acknowledge only the epochs captured before their checkpoints. Any write
        // that completed during backup has a greater epoch and remains dirty.
        capture.acknowledge_committed(trace);

        trace.set_phase(FailedPhase::Prune);
        let prune = trace.timer(TimingPhase::Prune);
        let authority_snapshot = crate::cell_lease::handle()
            .and_then(|lease| lease.authority_last_snap())
            .filter(|seq| *seq > 0)
            .map(|seq| format!("{SNAP_PREFIX}{seq:06}"));
        prune_snapshots(
            durable_dir,
            &next_name,
            previous.as_deref(),
            authority_snapshot.as_deref(),
        )?;
        drop(prune);

        log::info!(
            "durable flush published {next_name}: {} files copied, {} hard-linked, {} stores backed up, {} bytes, in {:?}",
            outcome.files_copied,
            outcome.files_linked,
            outcome.stores_backed_up,
            outcome.bytes_copied,
            started.elapsed()
        );
        Ok(CheckpointOutcome::Published(Commit {
            outcome,
            covers: capture.coverage(),
        }))
    }

    fn journal(&self, _records: &[JournalRecord<'_>]) -> Result<Option<JournalSeq>, String> {
        Ok(None)
    }

    fn durable(&self, _seq: JournalSeq) -> DurableWait {
        Box::pin(std::future::ready(DurableAck::NoJournal))
    }

    fn seal_and_ship(&self) -> Result<(), String> {
        Ok(())
    }

    /// A bulk load is captured by the next snapshot like any other write.
    fn ingest_barrier(
        &self,
        _store: Option<&Path>,
        _ingest_epoch: Option<u64>,
    ) -> Result<Option<JournalSeq>, String> {
        Ok(None)
    }

    /// Every file of a directory snapshot is hydrated, so every file is local.
    fn fetch_cold(&self, _path: &Path) -> Result<ColdFetch, String> {
        Ok(ColdFetch::Resident)
    }

    /// A deleted file is absent from the next snapshot.
    fn cold_delete(&self, _path: &Path) -> Result<(), String> {
        Ok(())
    }

    fn materialize(&self, _prefix: &Path) -> Result<(), String> {
        Ok(())
    }
}
