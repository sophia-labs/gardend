//! Cold-projection flush for hosted Y.Doc rooms.

use crate::app_error::PersistenceError;
use crate::app_runtime::AppHandle;
use crate::app_runtime::Manager;
use crate::crdt_engine::executor::{ApplyOperationError, ApplyOperationResult};
use crate::crdt_engine::rooms::{Room, RoomRegistry};
use crate::crdt_queue::CrdtOperation;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use tracing::Instrument;

pub const HYDRATE_PERSISTED_SIDECARS_PAYLOAD_KEY: &str = "hydratePersistedSidecars";

/// Run the disposable document tail outside the CRDT FIFO and the hot-write
/// lease. The blocking task owns its lifecycle fence and projection gate even
/// if a bounded read stops observing it. Different rooms may project together.
pub async fn flush_document_background(
    app: AppHandle,
    graph_id: String,
    document_id: String,
    room: Arc<Room>,
    graph_generation: u64,
) -> Result<(), PersistenceError> {
    // Desktop's runtime facade hands back tauri's own JoinHandle type; the pass table wants
    // tokio's, and every caller is already inside a tokio context.
    #[cfg(feature = "desktop")]
    let spawn_blocking = tokio::task::spawn_blocking;
    #[cfg(not(feature = "desktop"))]
    let spawn_blocking = crate::app_runtime::async_runtime::spawn_blocking;
    spawn_blocking(crate::telemetry::blocking(move || {
        crate::app_runtime::async_runtime::block_on(async {
            let coordinator =
                app.state::<super::persistence_coordinator::GraphPersistenceCoordinator>();
            let _lifecycle = coordinator
                .acquire_lifecycle_shared(&graph_id)
                .await
                .map_err(PersistenceError::permanent)?;
            coordinator
                .require_generation(&graph_id, graph_generation)
                .map_err(PersistenceError::permanent)?;
            flush_document_under_lifecycle(&app, &graph_id, &document_id, &room).await
        })
    }))
    .await
    .map_err(|error| PersistenceError::transient(format!("document projection join: {error}")))?
}

async fn flush_document_under_lifecycle(
    app: &AppHandle,
    graph_id: &str,
    document_id: &str,
    room: &Room,
) -> Result<(), PersistenceError> {
    if room.is_evicted() {
        return Err(PersistenceError::permanent("room was evicted"));
    }
    let graph_dir = crate::graph_paths::existing_graph_dir(app, graph_id)
        .map_err(PersistenceError::permanent)?;
    crate::document_tombstone_store::require_document_not_tombstoned(&graph_dir, document_id)?;
    let registry = app.state::<RoomRegistry>();
    let title = live_workspace_title(&registry, graph_id, document_id)
        .await
        .or_else(|| stored_document_title(&graph_dir, document_id))
        .unwrap_or_else(|| "Untitled".to_string());
    let operation_id = format!("projection-{}", uuid::Uuid::new_v4());
    super::document_ops::flush_room_document_if_dirty(
        app,
        graph_id,
        document_id,
        &title,
        room,
        &operation_id,
    )
    .await?;
    Ok(())
}

/// What one read fence did, counted per call. Cheap plain integers: they are
/// always kept (the test hook reads them) and only copied onto the `read.fence`
/// span when telemetry is on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FenceCounts {
    /// Documents the fence considered (listed sidecars plus resident rooms).
    pub visited: u64,
    /// Cold documents proven current without opening a room.
    pub skipped_current: u64,
    /// Resident rooms whose projection already reached their epoch.
    pub resident_current: u64,
    /// Cold documents whose sidecar was decoded into a room.
    pub hydrated: u64,
    /// Documents whose cold projection was re-materialized.
    pub projected: u64,
}

/// Prefix of the structured, retryable error a read gets when the projection
/// pass behind its fence has not finished by the deadline. The pass keeps
/// running (it is owned by the graph, not by the request), so a retry joins it
/// and the progress only grows. Never a stale result: the read fails instead.
pub const PROJECTION_PENDING_PREFIX: &str = "projection_pending (retryable):";

/// True for the error a read gets when its fence is still catching up.
#[allow(dead_code)]
pub fn is_projection_pending(message: &str) -> bool {
    message.starts_with(PROJECTION_PENDING_PREFIX)
}

const FENCE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

/// One graph-wide projection pass in flight. Owned by the graph: a reader that
/// gives up at its deadline leaves it running.
struct Pass {
    /// Documents finished / documents to visit, for the pending error.
    done: std::sync::atomic::AtomicU64,
    total: std::sync::atomic::AtomicU64,
    finished: tokio::sync::watch::Sender<Option<Result<(), String>>>,
}

static PASSES: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, Arc<Pass>>>> =
    std::sync::OnceLock::new();

fn passes() -> std::sync::MutexGuard<'static, std::collections::HashMap<String, Arc<Pass>>> {
    PASSES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The fence's work for one call, on a blocking thread so its own runtime can
/// outlive the request that asked.
fn spawn_fence_task(
    app: AppHandle,
    graph_id: String,
    document_id: Option<String>,
    progress: Option<Arc<Pass>>,
) -> tokio::task::JoinHandle<Result<(), String>> {
    // Desktop's runtime facade hands back tauri's own JoinHandle type; the pass table wants
    // tokio's, and every caller is already inside a tokio context.
    #[cfg(feature = "desktop")]
    let spawn_blocking = tokio::task::spawn_blocking;
    #[cfg(not(feature = "desktop"))]
    let spawn_blocking = crate::app_runtime::async_runtime::spawn_blocking;
    spawn_blocking(crate::telemetry::blocking(move || {
        crate::app_runtime::async_runtime::block_on(async {
            // A panic must not leave a pass nobody finishes: every reader would
            // wait out its deadline on it.
            let _guard = progress.clone().map(|pass| PassGuard {
                graph_id: graph_id.clone(),
                pass,
            });
            #[cfg(any(test, feature = "test-support"))]
            hold_pass_for_test(&graph_id).await;
            let fence = tracing::info_span!(target: "gardend_otel", "read.fence",
                sophia.graph.id = graph_id.as_str(),
                sophia.fence.graph_wide = document_id.is_none(),
                sophia.fence.lease_wait_ms = tracing::field::Empty,
                sophia.fence.list_ms = tracing::field::Empty,
                sophia.fence.docs_visited = tracing::field::Empty,
                sophia.fence.docs_skipped_current = tracing::field::Empty,
                sophia.fence.docs_resident_current = tracing::field::Empty,
                sophia.fence.docs_hydrated = tracing::field::Empty,
                sophia.fence.docs_projected = tracing::field::Empty,
                sophia.fence.stat_ms = tracing::field::Empty,
                sophia.fence.lock_wait_ms = tracing::field::Empty,
                sophia.fence.hydrate_ms = tracing::field::Empty,
                sophia.fence.project_ms = tracing::field::Empty,
                sophia.fence.evict_ms = tracing::field::Empty);
            let mut counts = FenceCounts::default();
            let result = fence_projections(
                &app,
                &graph_id,
                document_id,
                &fence,
                &mut counts,
                progress.as_deref(),
            )
            .instrument(fence.clone())
            .await;
            fence.record("sophia.fence.docs_visited", counts.visited);
            fence.record("sophia.fence.docs_skipped_current", counts.skipped_current);
            fence.record(
                "sophia.fence.docs_resident_current",
                counts.resident_current,
            );
            fence.record("sophia.fence.docs_hydrated", counts.hydrated);
            fence.record("sophia.fence.docs_projected", counts.projected);
            #[cfg(any(test, feature = "test-support"))]
            record_fence_counts_for_test(&graph_id, counts);
            if let Some(pass) = progress {
                // Leave the map before announcing, so a reader that sees the
                // pass finished can never join it again.
                {
                    let mut map = passes();
                    if map.get(&graph_id).is_some_and(|p| Arc::ptr_eq(p, &pass)) {
                        map.remove(&graph_id);
                    }
                }
                pass.finished.send_replace(Some(result.clone()));
            }
            result
        })
    }))
}

/// Fails a pass that ended without reporting (a panic) and frees its slot.
struct PassGuard {
    graph_id: String,
    pass: Arc<Pass>,
}

impl Drop for PassGuard {
    fn drop(&mut self) {
        {
            let mut map = passes();
            if map
                .get(&self.graph_id)
                .is_some_and(|p| Arc::ptr_eq(p, &self.pass))
            {
                map.remove(&self.graph_id);
            }
        }
        self.pass.finished.send_if_modified(|value| {
            if value.is_some() {
                return false;
            }
            *value = Some(Err("document projection pass ended without a result".into()));
            true
        });
    }
}

/// Join the graph's pass in flight, or start one. The bool is true when this
/// call started it (so the pass began after the caller entered).
fn join_or_start_pass(app: &AppHandle, graph_id: &str) -> (Arc<Pass>, bool) {
    let mut map = passes();
    if let Some(pass) = map.get(graph_id) {
        return (pass.clone(), false);
    }
    let (finished, _) = tokio::sync::watch::channel(None);
    let pass = Arc::new(Pass {
        done: Default::default(),
        total: Default::default(),
        finished,
    });
    map.insert(graph_id.to_string(), pass.clone());
    drop(map);
    #[cfg(any(test, feature = "test-support"))]
    count_pass_start_for_test(graph_id);
    // Detached on purpose: the pass outlives any reader's deadline.
    drop(spawn_fence_task(
        app.clone(),
        graph_id.to_string(),
        None,
        Some(pass.clone()),
    ));
    (pass, true)
}

/// Start the graph's catch-up pass without waiting for it (single-flight: a
/// pass already in flight is joined, not duplicated). Meant for a graph that
/// opens with unstamped documents, so no reader pays for it.
#[allow(dead_code)]
pub fn start_background_projection_pass(app: &AppHandle, graph_id: &str) {
    let _ = join_or_start_pass(app, graph_id);
}

/// MCP consistency boundary. Capture the committed room epoch at read entry
/// and bring the entire projection tail through it, with a bounded observer
/// and no hot-write lease. A cold reopen hydrates the authority and starts
/// dirty, so a completed write needs no pending journal entry to be repaired.
/// A graph-wide read fences every document (SPARQL cannot infer a doc scope).
///
/// A graph-wide fence is single-flight per graph and its pass is detached from
/// the request. A reader that arrives while a pass is in flight waits for it
/// and then takes a pass of its own: the one it joined may have passed a
/// document before the reader's write landed, but with every cold document
/// stamped the second pass is a few stats. Past the deadline the reader gets
/// [`PROJECTION_PENDING_PREFIX`] with the pass's progress and may retry.
pub async fn await_document_projections(
    app: AppHandle,
    graph_id: String,
    document_id: Option<String>,
) -> Result<(), String> {
    await_document_projections_within(app, graph_id, document_id, FENCE_DEADLINE).await
}

pub async fn await_document_projections_within(
    app: AppHandle,
    graph_id: String,
    document_id: Option<String>,
    deadline: std::time::Duration,
) -> Result<(), String> {
    // A document the boot's replay changed is being re-projected in the background: the
    // read answers "pending" promptly instead of starting the same work again and waiting.
    boot_reprojection::settled_or_pending(&graph_id, document_id.as_deref()).await?;
    let until = tokio::time::Instant::now() + deadline;
    if let Some(document) = document_id {
        // One document is a handful of stats; no pass to share.
        let task = spawn_fence_task(app, graph_id.clone(), Some(document.clone()), None);
        return match tokio::time::timeout_at(until, task).await {
            Err(_) => Err(format!(
                "{PROJECTION_PENDING_PREFIX} the projection of {graph_id}/{document} did not finish in {}s",
                deadline.as_secs()
            )),
            Ok(joined) => joined
                .map_err(|error| format!("document projection read join: {error}"))?,
        };
    }
    let mut stale_pass_possible = true;
    loop {
        let (pass, started) = join_or_start_pass(&app, &graph_id);
        let mut finished = pass.finished.subscribe();
        let wait = async {
            loop {
                let current = finished.borrow_and_update().clone();
                if let Some(result) = current {
                    return result;
                }
                if finished.changed().await.is_err() {
                    return Err("document projection pass was dropped".to_string());
                }
            }
        };
        let result = match tokio::time::timeout_at(until, wait).await {
            Ok(result) => result,
            Err(_) => {
                use std::sync::atomic::Ordering::Relaxed;
                return Err(format!(
                    "{PROJECTION_PENDING_PREFIX} the projection pass for {graph_id} is at {} of {} documents after {}s; retry, it keeps running",
                    pass.done.load(Relaxed),
                    pass.total.load(Relaxed),
                    deadline.as_secs()
                ));
            }
        };
        if started || !stale_pass_possible {
            return result;
        }
        // We joined a pass that began before we entered: it proves nothing about
        // writes acknowledged since. Any pass we see from here on began after
        // it finished, so after we entered.
        stale_pass_possible = false;
    }
}

/// The background re-projection, at boot, of the documents the journal's replay changed
/// (cloud-4: a cell that wakes on an empty disk). Replay rebuilds a replayed document's record
/// and removes its tail marker and projection stamp, so its RDF faces lag until it is projected
/// again; for a large document that projection takes a while (32 s at 9.5 MiB and 139 s at
/// 40 MiB in a debug build), and the first reader used to pay it. Instead the cell re-projects
/// those documents one by one in the background from boot, and a read that reaches one of them
/// still pending answers [`PROJECTION_PENDING_PREFIX`] within [`PENDING_JOIN_WAIT`] (it waits
/// that long in case the document is about to finish) rather than hanging. A graph-wide read
/// (SPARQL, listings) does the same while any document of its graph is pending: its answer
/// would otherwise miss that document's faces. Never a stale result.
pub mod boot_reprojection {
    #![cfg_attr(feature = "desktop", allow(dead_code))]
    use super::{spawn_fence_task, PROJECTION_PENDING_PREFIX};
    use crate::app_runtime::AppHandle;
    use std::collections::BTreeSet;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// How long a read waits for a pending document before it answers "pending".
    pub const PENDING_JOIN_WAIT: Duration = Duration::from_secs(2);

    struct Registry {
        pending: Mutex<BTreeSet<(String, String)>>,
        changed: tokio::sync::watch::Sender<u64>,
        total: std::sync::atomic::AtomicU64,
    }

    fn registry() -> &'static Registry {
        static REGISTRY: std::sync::OnceLock<Registry> = std::sync::OnceLock::new();
        REGISTRY.get_or_init(|| Registry {
            pending: Mutex::new(BTreeSet::new()),
            changed: tokio::sync::watch::channel(0).0,
            total: std::sync::atomic::AtomicU64::new(0),
        })
    }

    fn pending() -> std::sync::MutexGuard<'static, BTreeSet<(String, String)>> {
        registry()
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn blocks(graph_id: &str, document_id: Option<&str>) -> usize {
        let pending = pending();
        match document_id {
            Some(document) => {
                usize::from(pending.contains(&(graph_id.to_string(), document.to_string())))
            }
            None => pending
                .iter()
                .filter(|(graph, _)| graph == graph_id)
                .count(),
        }
    }

    /// How many documents are still waiting for their boot re-projection.
    pub fn pending_count() -> usize {
        pending().len()
    }

    fn finish(document: &(String, String)) {
        pending().remove(document);
        registry().changed.send_modify(|count| *count += 1);
    }

    /// `Ok` once nothing the read needs is pending (at once, nearly always); an error starting
    /// with [`PROJECTION_PENDING_PREFIX`] when something still is after [`PENDING_JOIN_WAIT`].
    pub async fn settled_or_pending(
        graph_id: &str,
        document_id: Option<&str>,
    ) -> Result<(), String> {
        if blocks(graph_id, document_id) == 0 {
            return Ok(());
        }
        let mut changed = registry().changed.subscribe();
        let wait = async {
            loop {
                if blocks(graph_id, document_id) == 0 {
                    return;
                }
                if changed.changed().await.is_err() {
                    return;
                }
            }
        };
        if tokio::time::timeout(PENDING_JOIN_WAIT, wait).await.is_ok() {
            return Ok(());
        }
        let left = blocks(graph_id, document_id);
        if left == 0 {
            return Ok(());
        }
        let total = registry().total.load(std::sync::atomic::Ordering::Acquire);
        Err(match document_id {
            Some(document) => format!(
                "{PROJECTION_PENDING_PREFIX} {graph_id}/{document} is being re-projected after \
                 the cell woke ({} of {total} documents still pending); retry shortly",
                pending_count()
            ),
            None => format!(
                "{PROJECTION_PENDING_PREFIX} {left} documents of {graph_id} are being \
                 re-projected after the cell woke ({} of {total} pending in all); retry shortly",
                pending_count()
            ),
        })
    }

    /// Mark `documents` pending and re-project them one by one on the runtime. Each one holds
    /// a maintenance lease of `lifecycle` while it projects (so the cell does not stop under it;
    /// the lease never moves the idle clock); once the cell drains, the documents left are
    /// released as they are, and a read of one then takes the ordinary fence. Each projection
    /// runs on its own blocking task (`spawn_fence_task`), as a document read's fence does.
    /// `on_done` runs after each document.
    #[cfg(not(feature = "desktop"))]
    pub fn start(
        app: AppHandle,
        documents: Vec<(String, String)>,
        lifecycle: Arc<crate::cell_lifecycle::CellLifecycle>,
        on_done: Arc<dyn Fn(&(String, String), Result<(), String>) + Send + Sync>,
    ) -> tokio::task::JoinHandle<()> {
        {
            let mut pending = pending();
            pending.extend(documents.iter().cloned());
        }
        registry()
            .total
            .store(documents.len() as u64, std::sync::atomic::Ordering::Release);
        crate::app_runtime::async_runtime::spawn(async move {
            let mut documents = documents.into_iter();
            while let Some(document) = documents.next() {
                // The guard keeps the cell from draining while one document projects (it
                // never moves the idle clock); `None`: the cell is stopping.
                let Ok(guard) = lifecycle.begin_maintenance("boot-reprojection") else {
                    finish(&document);
                    for left in documents.by_ref() {
                        finish(&left);
                    }
                    break;
                };
                let (graph_id, document_id) = document.clone();
                let result =
                    match spawn_fence_task(app.clone(), graph_id, Some(document_id), None).await {
                        Ok(result) => result,
                        Err(error) => Err(format!("document re-projection join: {error}")),
                    };
                drop(guard);
                finish(&document);
                on_done(&document, result);
            }
        })
    }
}

/// Phase totals across the documents of one fence, in milliseconds. `None`
/// timers (telemetry off) add nothing, so this costs a branch per phase.
#[derive(Default)]
struct FencePhases {
    stat: f64,
    lock_wait: f64,
    hydrate: f64,
    project: f64,
    evict: f64,
}

async fn fence_projections(
    app: &AppHandle,
    graph_id: &str,
    document_id: Option<String>,
    fence: &tracing::Span,
    counts: &mut FenceCounts,
    progress: Option<&Pass>,
) -> Result<(), String> {
    let mut phases = FencePhases::default();
    let result = fence_projections_inner(
        app,
        graph_id,
        document_id,
        fence,
        counts,
        &mut phases,
        progress,
    )
    .await;
    fence.record("sophia.fence.stat_ms", phases.stat);
    fence.record("sophia.fence.lock_wait_ms", phases.lock_wait);
    fence.record("sophia.fence.hydrate_ms", phases.hydrate);
    fence.record("sophia.fence.project_ms", phases.project);
    fence.record("sophia.fence.evict_ms", phases.evict);
    result
}

async fn fence_projections_inner(
    app: &AppHandle,
    graph_id: &str,
    document_id: Option<String>,
    fence: &tracing::Span,
    counts: &mut FenceCounts,
    phases: &mut FencePhases,
    progress: Option<&Pass>,
) -> Result<(), String> {
    let coordinator = app.state::<super::persistence_coordinator::GraphPersistenceCoordinator>();
    let lease_timer = crate::telemetry::timer();
    let _lifecycle = coordinator.acquire_lifecycle_shared(graph_id).await?;
    fence.record(
        "sophia.fence.lease_wait_ms",
        crate::telemetry::elapsed_ms(lease_timer),
    );
    let list_timer = crate::telemetry::timer();
    let graph_dir = crate::graph_paths::existing_graph_dir(app, graph_id)?;
    let registry = app.state::<RoomRegistry>();
    let documents = match document_id {
        Some(id) => vec![id],
        None => {
            let mut ids: std::collections::BTreeSet<String> =
                persisted_document_sidecars(graph_id, &graph_dir)?
                    .into_iter()
                    .map(|(id, _)| id)
                    .collect();
            ids.extend(
                document_rooms(&registry, &format!("doc:{graph_id}:"), None)
                    .await
                    .into_iter()
                    .map(|(id, _)| id),
            );
            ids.into_iter().collect()
        }
    };
    fence.record(
        "sophia.fence.list_ms",
        crate::telemetry::elapsed_ms(list_timer),
    );
    if let Some(pass) = progress {
        pass.total
            .store(documents.len() as u64, std::sync::atomic::Ordering::Relaxed);
    }
    for id in documents {
        if let Some(pass) = progress {
            pass.done
                .store(counts.visited, std::sync::atomic::Ordering::Relaxed);
        }
        counts.visited += 1;
        let stat_timer = crate::telemetry::timer();
        if crate::document_tombstone_store::document_is_tombstoned(&graph_dir, &id)? {
            phases.stat += crate::telemetry::elapsed_ms(stat_timer);
            continue;
        }
        let key = format!("doc:{graph_id}:{id}");
        let (room, hydrated) = match registry.peek(&key).await {
            Some(room) => {
                phases.stat += crate::telemetry::elapsed_ms(stat_timer);
                // A resident room is judged by its committed epoch alone. Every
                // acknowledged write bumped it before the acknowledgement, so
                // reading it without the room's locks cannot miss one, and it
                // no longer queues behind a writer's persist (the authority
                // lock is held across the writer's fsync).
                let epoch = room.committed_projection_epoch();
                if room.projection_reaches(epoch) {
                    counts.resident_current += 1;
                    continue;
                }
                (room, false)
            }
            None => {
                // A cold document whose record is stamped as the projection of
                // its current sidecar is current: no room, no decode.
                if super::projection_stamp::cold_projection_is_current(&graph_dir, &id) {
                    phases.stat += crate::telemetry::elapsed_ms(stat_timer);
                    counts.skipped_current += 1;
                    continue;
                }
                let path = crate::ydoc_paths::checked_document_ydoc_state_path(&graph_dir, &id)?;
                let present = path.is_file();
                phases.stat += crate::telemetry::elapsed_ms(stat_timer);
                if !present {
                    continue;
                }
                let hydrate_timer = crate::telemetry::timer();
                let room = registry
                    .get_or_create(&key, path)
                    .instrument(
                        tracing::info_span!(target: "gardend_otel", "read.fence.hydrate",
                        sophia.graph.id = graph_id, sophia.document.id = id.as_str()),
                    )
                    .await?;
                phases.hydrate += crate::telemetry::elapsed_ms(hydrate_timer);
                counts.hydrated += 1;
                (room, true)
            }
        };
        let lock_timer = crate::telemetry::timer();
        let (epoch, witness) = room
            .with_doc_version(|_| {
                if hydrated {
                    room.witness_sidecar()
                } else {
                    None
                }
            })
            .instrument(
                tracing::info_span!(target: "gardend_otel", "read.fence.lock_wait",
                sophia.graph.id = graph_id, sophia.document.id = id.as_str()),
            )
            .await;
        phases.lock_wait += crate::telemetry::elapsed_ms(lock_timer);
        if hydrated && room.projection_reaches(epoch) {
            // Opened only to be told there is nothing to project (an empty
            // Y.Doc, or one already persisted): record that, so the next fence
            // does not open it again while neither file moves.
            if let Some(witness) = witness.as_ref() {
                super::projection_stamp::write_stamp(&graph_dir, &id, witness);
            }
        }
        if !room.projection_reaches(epoch) {
            let project_timer = crate::telemetry::timer();
            flush_document_under_lifecycle(app, graph_id, &id, &room)
                .instrument(
                    tracing::info_span!(target: "gardend_otel", "read.fence.project",
                    sophia.graph.id = graph_id, sophia.document.id = id.as_str()),
                )
                .await
                .map_err(String::from)?;
            phases.project += crate::telemetry::elapsed_ms(project_timer);
            counts.projected += 1;
        }
        if hydrated {
            let evict_timer = crate::telemetry::timer();
            registry.evict_repaired_idle_room(&key, &room);
            phases.evict += crate::telemetry::elapsed_ms(evict_timer);
        }
        if !room.projection_reaches(epoch) {
            return Err(format!(
                "document projection behind authority: {graph_id}/{id}"
            ));
        }
    }
    if let Some(pass) = progress {
        pass.done
            .store(counts.visited, std::sync::atomic::Ordering::Relaxed);
    }
    Ok::<(), String>(())
}

/// Test hooks: hold a graph's next passes at their start, and count the passes
/// that were started (not joined).
#[cfg(any(test, feature = "test-support"))]
static PASS_HOLD_FOR_TEST: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
#[cfg(any(test, feature = "test-support"))]
static PASS_STARTS_FOR_TEST: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

#[cfg(any(test, feature = "test-support"))]
pub fn hold_passes_for_test(graph_id: Option<&str>) {
    *PASS_HOLD_FOR_TEST
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = graph_id.map(str::to_string);
}

#[cfg(any(test, feature = "test-support"))]
async fn hold_pass_for_test(graph_id: &str) {
    loop {
        let held = PASS_HOLD_FOR_TEST
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_deref()
            == Some(graph_id);
        if !held {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

#[cfg(any(test, feature = "test-support"))]
fn count_pass_start_for_test(graph_id: &str) {
    PASS_STARTS_FOR_TEST
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(graph_id.to_string());
}

#[cfg(any(test, feature = "test-support"))]
pub fn pass_starts_for_test(graph_id: &str) -> usize {
    PASS_STARTS_FOR_TEST
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .filter(|id| id.as_str() == graph_id)
        .count()
}

#[cfg(any(test, feature = "test-support"))]
static FENCE_COUNTS_FOR_TEST: std::sync::OnceLock<
    std::sync::Mutex<std::collections::BTreeMap<String, FenceCounts>>,
> = std::sync::OnceLock::new();

/// Test counter hook: the counts of the most recent fence for `graph_id`.
#[cfg(any(test, feature = "test-support"))]
fn record_fence_counts_for_test(graph_id: &str, counts: FenceCounts) {
    FENCE_COUNTS_FOR_TEST
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(graph_id.to_string(), counts);
}

#[cfg(any(test, feature = "test-support"))]
pub fn last_fence_counts_for_test(graph_id: &str) -> FenceCounts {
    FENCE_COUNTS_FOR_TEST
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(graph_id)
        .copied()
        .unwrap_or_default()
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
struct FlushFailureInjection {
    graph_id: String,
    remaining: usize,
    attempts: usize,
}

#[cfg(any(test, feature = "test-support"))]
static FLUSH_FAILURE_INJECTION: std::sync::OnceLock<std::sync::Mutex<FlushFailureInjection>> =
    std::sync::OnceLock::new();

#[cfg(any(test, feature = "test-support"))]
pub fn fail_next_flush_attempts_for_test(graph_id: &str, attempts: usize) {
    *FLUSH_FAILURE_INJECTION
        .get_or_init(|| std::sync::Mutex::new(FlushFailureInjection::default()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = FlushFailureInjection {
        graph_id: graph_id.to_string(),
        remaining: attempts,
        attempts: 0,
    };
}

#[cfg(any(test, feature = "test-support"))]
pub fn flush_attempts_for_test(graph_id: &str) -> usize {
    let state = FLUSH_FAILURE_INJECTION
        .get_or_init(|| std::sync::Mutex::new(FlushFailureInjection::default()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    (state.graph_id == graph_id)
        .then_some(state.attempts)
        .unwrap_or(0)
}

#[cfg(any(test, feature = "test-support"))]
fn maybe_fail_flush_for_test(graph_id: &str) -> Result<(), String> {
    let mut state = FLUSH_FAILURE_INJECTION
        .get_or_init(|| std::sync::Mutex::new(FlushFailureInjection::default()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if state.graph_id != graph_id {
        return Ok(());
    }
    state.attempts = state.attempts.saturating_add(1);
    if state.remaining > 0 {
        state.remaining -= 1;
        return Err(format!("injected cold-tail storage failure for {graph_id}"));
    }
    Ok(())
}

pub async fn apply(app: &AppHandle, operation: &CrdtOperation) -> Result<Value, String> {
    apply_classified(app, operation)
        .await
        .map_err(ApplyOperationError::into_message)
}

/// A flush failure that arrives as a bare `String` from an untyped helper (path lookups, tombstone reads, the room
/// registry). It is sorted by the keyword list in `classify_flush_error`: the terminal markers there are permanent,
/// everything else is a cold-tail fault that may clear, so Transient. This is the one place a message is inspected on
/// purpose; no `String` becomes a retry class anywhere else.
pub(super) fn classify_flush_text(message: String) -> ApplyOperationError {
    classify_flush_error(PersistenceError::transient(message))
}

/// What the `String` errors of the graph lookup, the local-id validators, the document-delete boundary and the
/// pending-upload path check say when they are a deterministic refusal (the same input fails the same way on every
/// retry), as opposed to an I/O fault that may clear. Every text is one of those helpers' own fixed messages
/// (`existing_graph_dir`, `validate_local_id`, `require_available`, `delete_document_locked`,
/// `validate_pending_upload_path`).
const REFUSAL_MARKERS: [&str; 7] = [
    "graph not found:",
    "cannot be empty",
    "contains invalid characters",
    "source_body_unavailable:",
    "deletion boundary changed",
    "document tombstoned:",
    "outside the graph pending upload directory",
];

/// Whether `message` is one of the refusals in [`REFUSAL_MARKERS`].
pub(super) fn is_refusal_text(message: &str) -> bool {
    REFUSAL_MARKERS
        .iter()
        .any(|marker| message.contains(marker))
}

/// Class a `String` error from the helpers behind [`REFUSAL_MARKERS`]: a refusal is `Permanent`, anything else (the
/// I/O the same helpers do) stays `Transient`. Like [`classify_flush_text`] this inspects a message on purpose, and
/// only a fixed list of the helpers' own refusals.
pub(super) fn classify_helper_text(message: String) -> PersistenceError {
    if is_refusal_text(&message) {
        PersistenceError::permanent(message)
    } else {
        PersistenceError::transient(message)
    }
}

pub(super) fn classify_flush_error(error: impl Into<PersistenceError>) -> ApplyOperationError {
    let error = match error.into() {
        PersistenceError::Permanent(error) => return ApplyOperationError::terminal(error),
        PersistenceError::Transient(error) => error,
    };
    let terminal = [
        "graph not found:",
        "stale graph generation",
        "stale graph incarnation",
        "room was evicted",
        "revision conflict",
        "precondition",
        "folder parent cycle",
        "document tombstoned:",
        "invalid document",
        "invalid graph",
        "outside the",
        "decode ",
        // The desired graph is computed from the graph's state, so if it
        // cannot be parsed for validation a retry fails the same way.
        // Validator engine faults (for example a shape compile failure) are
        // also reported as SHACL errors but can be transient, so they stay
        // retryable.
        "failed to parse desired graph for validation",
    ]
    .iter()
    .any(|marker| error.contains(marker));
    if terminal {
        ApplyOperationError::terminal(error)
    } else {
        // Filesystem, RDF, history, and other cold-tail failures retain the
        // exact journal operation until the scheduled retry repairs them.
        ApplyOperationError::RetryableAfterHotCommit(error)
    }
}

pub async fn apply_classified(
    app: &AppHandle,
    operation: &CrdtOperation,
) -> ApplyOperationResult<Value> {
    let graph_id = &operation.graph_id;
    if let Some(expected_generation) = operation
        .payload
        .get("graphGeneration")
        .and_then(Value::as_u64)
    {
        if let Some(coordinator) =
            app.try_state::<super::persistence_coordinator::GraphPersistenceCoordinator>()
        {
            coordinator
                .require_generation(graph_id, expected_generation)
                .map_err(ApplyOperationError::terminal)?;
        }
    }
    let graph_dir =
        crate::graph_paths::existing_graph_dir(app, graph_id).map_err(classify_flush_text)?;
    let registry = app.state::<RoomRegistry>();
    let recovered = operation
        .payload
        .get(crate::crdt_queue::RECOVERED_OPERATION_PAYLOAD_KEY)
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let explicit_sidecar_hydration = operation
        .payload
        .get(HYDRATE_PERSISTED_SIDECARS_PAYLOAD_KEY)
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let hydrate_rooms = recovered || explicit_sidecar_hydration;
    // Whether the recovered/explicit hydration covers the WHOLE graph. The
    // graph-wide sweep is handled below one room at a time — the old shape
    // (pre-hydrate EVERY persisted sidecar into the registry, then walk the
    // registry) decoded every document's full rewrite history at ~10x its
    // durable size and RETAINED all of it (the registry never evicts on its
    // own), which OOM'd 8Gi cells the moment startup recovery replayed one
    // graph-wide flush left pending by a previous crash — and each such OOM
    // left the same journal op pending for the NEXT pod: a death loop.
    let enumerate_graph_documents = hydrate_rooms
        && operation
            .document_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .is_none()
        && (explicit_sidecar_hydration
            || operation
                .payload
                .get("graphGeneration")
                .and_then(Value::as_u64)
                .is_none());
    let workspace_key = format!("workspace:{graph_id}");
    let workspace_was_live = registry.peek(&workspace_key).await.is_some();
    let named_document_key = operation
        .document_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .map(|id| format!("doc:{graph_id}:{id}"));
    let named_document_was_live = match &named_document_key {
        Some(key) => registry.peek(key).await.is_some(),
        None => false,
    };
    if hydrate_rooms {
        hydrate_workspace_and_named_document_room(
            &registry,
            graph_id,
            &graph_dir,
            operation.document_id.as_deref(),
        )
        .await
        .map_err(classify_flush_error)?;
    }
    // The workspace room hydrated above deliberately STAYS live: one
    // workspace room is O(1) residency (not the O(all-docs) disease), and
    // leaving it live after a recovered flush is the pre-existing contract
    // (pinned by persistence_tests::
    // recovered_automatic_workspace_flush_does_not_hydrate_unrelated_documents).
    let _ = workspace_was_live;

    // DOCUMENT rooms this op hydrates must not outlive it — on ANY exit
    // path. The fallible body runs as an inner future so a workspace-persist
    // or doc-flush error cannot return before the named-room eviction at the
    // bottom: a decoded room leaked through an early return would read as
    // "pre-live" to every retry of the same journal op and never be evicted
    // again, rebuilding the recovered-flush leak one error at a time. (The
    // sweep's own rooms are already evicted inline on success AND error.)
    let named_document_hydrated = hydrate_rooms && !named_document_was_live;
    let outcome: ApplyOperationResult<Value> = async {
        #[cfg(any(test, feature = "test-support"))]
        maybe_fail_flush_for_test(graph_id).map_err(classify_flush_text)?;

        // Desktop flushes the filesystem/workspace channel before document
        // channels. Preserve that ordering so a just-created browser document
        // has a durable workspace entry (and title) before its document
        // record lands.
        let mut workspace_flushed = false;
        if let Some(room) = registry.peek(&workspace_key).await {
            workspace_flushed = super::workspace_ops::persist_workspace(
                app,
                graph_id,
                &graph_dir,
                &room,
                &operation.operation_id,
            )
            .await
            .map_err(|error| {
                classify_flush_error(error.with_context(format!("crdt.flush workspace {graph_id}")))
            })?;
        }

        let prefix = format!("doc:{graph_id}:");
        let rooms = document_rooms(&registry, &prefix, operation.document_id.as_deref()).await;
        let mut documents_flushed = Vec::new();
        let mut processed_live_ids = std::collections::BTreeSet::new();
        for (document_id, room) in rooms {
            processed_live_ids.insert(document_id.clone());
            if crate::document_tombstone_store::document_is_tombstoned(&graph_dir, &document_id)
                .map_err(classify_flush_text)?
            {
                registry.evict_room(&format!("doc:{graph_id}:{document_id}"));
                continue;
            }
            if !room.needs_projection_flush() {
                continue;
            }
            let title = live_workspace_title(&registry, graph_id, &document_id)
                .await
                .or_else(|| stored_document_title(&graph_dir, &document_id))
                .unwrap_or_else(|| "Untitled".to_string());
            let persisted = super::document_ops::flush_room_document_if_dirty(
                app,
                graph_id,
                &document_id,
                &title,
                &room,
                &operation.operation_id,
            )
            .await
            .map_err(|error| {
                classify_flush_error(
                    error.with_context(format!("crdt.flush document {graph_id}/{document_id}")),
                )
            })?;
            if persisted.is_some() {
                documents_flushed.push(document_id);
            }
        }

        // Recovered/explicit GRAPH-WIDE sweep over the cold persisted
        // sidecars, ONE room at a time: hydrate → flush → evict, so peak
        // registry residency is O(1 room) instead of O(all rooms). Rooms
        // that were already live took the ordinary loop above and are never
        // evicted here; a room this sweep creates is evicted whether its
        // flush succeeded or failed (an error path that retained the freshly
        // decoded room would rebuild the leak one retry at a time).
        if enumerate_graph_documents {
            for (document_id, state_path) in
                persisted_document_sidecars(graph_id, &graph_dir).map_err(classify_flush_text)?
            {
                if processed_live_ids.contains(&document_id) {
                    continue;
                }
                let room_key = format!("doc:{graph_id}:{document_id}");
                let room = registry
                    .get_or_create(&room_key, state_path)
                    .await
                    .map_err(classify_flush_text)?;
                let title = live_workspace_title(&registry, graph_id, &document_id)
                    .await
                    .or_else(|| stored_document_title(&graph_dir, &document_id))
                    .unwrap_or_else(|| "Untitled".to_string());
                let flush_result = super::document_ops::flush_room_document_if_dirty(
                    app,
                    graph_id,
                    &document_id,
                    &title,
                    &room,
                    &operation.operation_id,
                )
                .await;
                drop(room);
                registry.evict_room(&room_key);
                let persisted = flush_result.map_err(|error| {
                    classify_flush_error(
                        error.with_context(format!("crdt.flush document {graph_id}/{document_id}")),
                    )
                })?;
                if persisted.is_some() {
                    documents_flushed.push(document_id);
                }
            }
        }

        Ok(json!({
            "flushed": true,
            "workspaceFlushed": workspace_flushed,
            "documentsFlushed": documents_flushed,
        }))
    }
    .await;

    // The named document room a doc-scoped recovery hydrated is evicted on
    // success AND error alike; rooms live before the op are untouched.
    if named_document_hydrated {
        if let Some(key) = &named_document_key {
            registry.evict_room(key);
        }
    }

    outcome
}

/// Startup recovery drains before the loopback server is exposed, so its room
/// registry is intentionally empty. Rehydrate the workspace room (one Y.Doc)
/// and, for a document-scoped recovered flush, that ONE document's hot
/// authority sidecar. Graph-wide document coverage deliberately does NOT
/// hydrate here anymore: `apply_classified` sweeps the cold sidecars from
/// [`persisted_document_sidecars`] one room at a time (hydrate → flush →
/// evict), because pre-hydrating every sidecar retained every document's
/// decoded rewrite history in the registry at once — the recovered-flush OOM.
async fn hydrate_workspace_and_named_document_room(
    registry: &RoomRegistry,
    graph_id: &str,
    graph_dir: &Path,
    document_id: Option<&str>,
) -> Result<(), PersistenceError> {
    let workspace_path = crate::ydoc_paths::workspace_ydoc_state_path(graph_dir);
    if workspace_path.is_file() {
        registry
            .get_or_create_classified(&format!("workspace:{graph_id}"), workspace_path)
            .await?;
    }

    if let Some(document_id) = document_id.filter(|id| !id.is_empty()) {
        // An explicit recovery/hydration request must fail closed. A stale
        // sidecar can survive an interrupted cleanup, but the durable delete
        // marker is authoritative and may not be replayed into a room.
        crate::document_tombstone_store::require_document_not_tombstoned(graph_dir, document_id)?;
        let state_path =
            crate::ydoc_paths::checked_document_ydoc_state_path(graph_dir, document_id)
                .map_err(PersistenceError::permanent)?;
        if state_path.is_file() {
            registry
                .get_or_create_classified(&format!("doc:{graph_id}:{document_id}"), state_path)
                .await?;
        }
    }
    Ok(())
}

/// Enumerate the graph's persisted document sidecars for the graph-wide
/// recovered/explicit sweep: sorted for determinism, invalid/non-UTF8 ids
/// logged and skipped, tombstoned documents skipped (the durable delete
/// marker is authoritative and may not be replayed into a room). Pure
/// filesystem listing — decoding happens one room at a time in the caller.
fn persisted_document_sidecars(
    graph_id: &str,
    graph_dir: &Path,
) -> Result<Vec<(String, std::path::PathBuf)>, String> {
    let documents_root = graph_dir.join("ydocs/documents");
    if !documents_root.is_dir() {
        return Ok(Vec::new());
    }
    let entries = std::fs::read_dir(&documents_root)
        .map_err(|error| format!("read {}: {error}", documents_root.display()))?;
    let mut document_ids = Vec::new();
    for entry in entries {
        let entry =
            entry.map_err(|error| format!("read {} entry: {error}", documents_root.display()))?;
        if !entry
            .file_type()
            .map_err(|error| format!("read {} type: {error}", entry.path().display()))?
            .is_dir()
        {
            continue;
        }
        let Some(document_id) = entry.file_name().to_str().map(str::to_string) else {
            log::warn!(
                "ignoring non-UTF8 document sidecar directory under {}",
                documents_root.display()
            );
            continue;
        };
        if let Err(error) = crate::ids::validate_local_id(&document_id, "document_id") {
            log::warn!(
                "ignoring invalid document sidecar directory {}: {error}",
                entry.path().display()
            );
            continue;
        }
        if crate::document_tombstone_store::document_is_tombstoned(graph_dir, &document_id)? {
            log::warn!(
                "skipping tombstoned document sidecar during graph hydration: {graph_id}/{document_id}"
            );
            continue;
        }
        let state_path =
            crate::ydoc_paths::checked_document_ydoc_state_path(graph_dir, &document_id)?;
        if state_path.is_file() {
            document_ids.push((document_id, state_path));
        }
    }
    document_ids.sort_by(|(left, _), (right, _)| left.cmp(right));
    Ok(document_ids)
}

async fn document_rooms(
    registry: &RoomRegistry,
    prefix: &str,
    document_id: Option<&str>,
) -> Vec<(String, Arc<Room>)> {
    if let Some(document_id) = document_id.filter(|id| !id.is_empty()) {
        return registry
            .peek(&format!("{prefix}{document_id}"))
            .await
            .map(|room| vec![(document_id.to_string(), room)])
            .unwrap_or_default();
    }
    registry
        .rooms_with_prefix(prefix)
        .await
        .into_iter()
        .filter_map(|(key, room)| {
            key.strip_prefix(prefix)
                .filter(|document_id| !document_id.is_empty())
                .map(|document_id| (document_id.to_string(), room))
        })
        .collect()
}

/// Rebuild every workspace/document cold face from the persisted Y.Doc
/// authorities, even when no CRDT update is currently dirty.
///
/// Normal flushes quite correctly skip a room whose projection epoch was
/// already persisted. A source-sync projection wipe is different: it removes
/// the disposable face while leaving the Y.Doc untouched. Advancing only the
/// projection epoch makes the ordinary, heavily-tested persistence path do
/// the rebuild without fabricating a Yjs mutation.
pub async fn rebuild_all_ydoc_projections(
    app: &AppHandle,
    graph_id: &str,
    graph_dir: &Path,
    operation_id: &str,
) -> Result<Value, String> {
    let registry = app.state::<RoomRegistry>();
    // Hydrate the workspace room only. Graph-wide document hydration happens
    // ONE ROOM AT A TIME below — the same recovered-flush OOM fix
    // `apply_classified` applies (see `hydrate_workspace_and_named_document_room`'s
    // doc comment): pre-hydrating every persisted sidecar into the registry
    // at once retained every document's decoded rewrite history
    // simultaneously.
    hydrate_workspace_and_named_document_room(&registry, graph_id, graph_dir, None).await?;

    let mut workspace_rebuilt = false;
    if let Some(room) = registry.peek(&format!("workspace:{graph_id}")).await {
        room.force_projection_rebuild();
        workspace_rebuilt =
            super::workspace_ops::rebuild_workspace_projection(graph_id, graph_dir, &room).await?;
    }

    let prefix = format!("doc:{graph_id}:");
    let mut documents_rebuilt = Vec::new();
    let mut processed_live_ids = std::collections::BTreeSet::new();

    // Rooms already live in the registry before this call: rebuild in place,
    // never evicted here (mirrors `apply_classified`'s ordinary-loop /
    // graph-wide-sweep split below).
    for (document_id, room) in document_rooms(&registry, &prefix, None).await {
        processed_live_ids.insert(document_id.clone());
        if crate::document_tombstone_store::document_is_tombstoned(graph_dir, &document_id)? {
            registry.evict_room(&format!("{prefix}{document_id}"));
            continue;
        }
        room.force_projection_rebuild();
        let title = live_workspace_title(&registry, graph_id, &document_id)
            .await
            .or_else(|| stored_document_title(graph_dir, &document_id))
            .unwrap_or_else(|| "Untitled".to_string());
        if super::document_ops::rebuild_room_document_projection(
            app,
            graph_id,
            &document_id,
            &title,
            &room,
            operation_id,
        )
        .await?
        {
            documents_rebuilt.push(document_id);
        }
    }

    // GRAPH-WIDE sweep over the cold persisted sidecars this call didn't
    // already find live, ONE room at a time: hydrate -> rebuild -> evict, so
    // peak registry residency stays O(1 room) — the same discipline
    // `apply_classified`'s recovered/explicit sweep uses.
    // `persisted_document_sidecars` already excludes tombstoned documents.
    for (document_id, state_path) in persisted_document_sidecars(graph_id, graph_dir)? {
        if processed_live_ids.contains(&document_id) {
            continue;
        }
        let room_key = format!("{prefix}{document_id}");
        let room = registry.get_or_create(&room_key, state_path).await?;
        room.force_projection_rebuild();
        let title = live_workspace_title(&registry, graph_id, &document_id)
            .await
            .or_else(|| stored_document_title(graph_dir, &document_id))
            .unwrap_or_else(|| "Untitled".to_string());
        let rebuild_result = super::document_ops::rebuild_room_document_projection(
            app,
            graph_id,
            &document_id,
            &title,
            &room,
            operation_id,
        )
        .await;
        drop(room);
        registry.evict_room(&room_key);
        if rebuild_result? {
            documents_rebuilt.push(document_id);
        }
    }

    Ok(json!({
        "workspaceRebuilt": workspace_rebuilt,
        "documentsRebuilt": documents_rebuilt,
    }))
}

async fn live_workspace_title(
    registry: &RoomRegistry,
    graph_id: &str,
    document_id: &str,
) -> Option<String> {
    let room = registry.peek(&format!("workspace:{graph_id}")).await?;
    let document_id = document_id.to_string();
    room.with_doc(move |doc| super::workspace_ops::document_title_in_workspace(doc, &document_id))
        .await
}

fn stored_document_title(graph_dir: &Path, document_id: &str) -> Option<String> {
    super::workspace_ops::document_record_json(graph_dir, document_id)
        .and_then(|record| {
            record
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .filter(|title| !title.is_empty())
}

#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod tests {
    use super::{
        apply, fail_next_flush_attempts_for_test, flush_attempts_for_test,
        hydrate_workspace_and_named_document_room, persisted_document_sidecars,
    };
    use crate::app_runtime::Manager;
    use crate::crdt_engine::rooms::RoomRegistry;
    use crate::crdt_queue::{CrdtOperation, CrdtOperationQueue};
    use crate::graph_service::{create_graph_service, CreateGraphInput};
    use oxigraph::sparql::{QueryResults, SparqlEvaluator};
    use serde_json::{json, Value};
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};
    use yrs::updates::decoder::Decode;
    use yrs::{Any, Doc, Map, MapPrelim, Out, ReadTxn, StateVector, Transact, Update, WriteTxn};

    fn temp_profile() -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir().join(format!("garden-fid004-flush-{nanos}"))
    }

    fn full_update(doc: &Doc) -> Vec<u8> {
        doc.transact()
            .encode_state_as_update_v1(&StateVector::default())
    }

    fn workspace_update(document_id: &str, title: &str) -> Vec<u8> {
        let doc = Doc::new();
        {
            let mut txn = doc.transact_mut();
            let documents = txn.get_or_insert_map("documents");
            let entry = documents.insert(&mut txn, document_id, MapPrelim::default());
            entry.insert(&mut txn, "title", title);
            entry.insert(&mut txn, "parentId", Any::Null);
            entry.insert(&mut txn, "section", "documents");
            entry.insert(&mut txn, "order", 1.0);
            entry.insert(&mut txn, "createdAt", 1.0);
            entry.insert(&mut txn, "updatedAt", 1.0);
            entry.insert(&mut txn, "readOnly", false);
        }
        full_update(&doc)
    }

    fn document_update(block_id: &str, text: &str) -> Vec<u8> {
        let doc = crate::crdt_engine::builder::ydoc_from_tiptap_json(&json!({
            "type": "doc",
            "content": [{
                "type": "paragraph",
                "attrs": { "data-block-id": block_id },
                "content": [{ "type": "text", "text": text }],
            }],
        }));
        full_update(&doc)
    }

    #[test]
    fn automatic_flush_repairs_after_more_than_eight_failures_without_new_mutation() {
        let _serial = crate::test_support::profile_env_serial()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let profile = temp_profile();
        std::env::set_var("GARDEN_PROFILE_DIR", &profile);

        let result = std::panic::catch_unwind(|| {
            crate::app_runtime::async_runtime::block_on(async {
                let app = crate::test_support::build_mock_app_for_tests(true);
                let graph_id = "flush-beyond-eight";
                create_graph_service(
                    &app,
                    CreateGraphInput {
                        title: "Flush Beyond Eight".to_string(),
                        graph_id: Some(graph_id.to_string()),
                        description: None,
                        operation_id: None,
                    },
                )
                .expect("create graph");
                let graph_dir = crate::graph_paths::existing_graph_dir(&app, graph_id)
                    .expect("graph directory");
                let room = app
                    .state::<RoomRegistry>()
                    .get_or_create(
                        &format!("workspace:{graph_id}"),
                        crate::ydoc_paths::workspace_ydoc_state_path(&graph_dir),
                    )
                    .await
                    .expect("workspace room");
                room.configure_projection_flush(graph_id.to_string(), None)
                    .expect("configure automatic flush");
                room.update_doc(|_doc, txn| {
                    let folders = txn.get_or_insert_map("folders");
                    let folder = folders.insert(txn, "folder-retry", MapPrelim::default());
                    folder.insert(txn, "name", "Eventually Durable");
                    folder.insert(txn, "section", "documents");
                    folder.insert(txn, "parentId", Any::Null);
                    folder.insert(txn, "order", 1.0);
                    Ok(())
                })
                .await
                .expect("one hot mutation");
                assert!(room.needs_projection_flush());

                fail_next_flush_attempts_for_test(graph_id, 9);
                room.schedule_projection_flush(app.clone());
                tokio::time::timeout(std::time::Duration::from_secs(20), async {
                    loop {
                        if flush_attempts_for_test(graph_id) >= 10 && !room.needs_projection_flush()
                        {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    }
                })
                .await
                .expect("durable scheduled retry eventually repairs projection");

                assert_eq!(flush_attempts_for_test(graph_id), 10);
                let snapshot: Value = crate::storage::read_json(
                    &crate::ydoc_paths::workspace_snapshot_path(&graph_dir),
                )
                .expect("workspace projection");
                assert_eq!(snapshot["counts"]["folders"], 1);
                assert!(
                    !room.needs_projection_flush(),
                    "scheduled repair clears the original dirty epoch without another mutation"
                );
            });
        });

        std::env::remove_var("GARDEN_PROFILE_DIR");
        let _ = std::fs::remove_dir_all(&profile);
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
    }

    #[test]
    fn explicit_hydration_rejects_tombstoned_sidecar_and_graph_scan_skips_it() {
        let _serial = crate::test_support::profile_env_serial()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let profile = temp_profile();
        std::env::set_var("GARDEN_PROFILE_DIR", &profile);

        let result = std::panic::catch_unwind(|| {
            crate::app_runtime::async_runtime::block_on(async {
                let app = crate::test_support::build_mock_app_for_tests(true);
                let graph_id = "flush-tombstoned-sidecar";
                let document_id = "deleted-sidecar";
                create_graph_service(
                    &app,
                    CreateGraphInput {
                        title: "Flush Tombstone".to_string(),
                        graph_id: Some(graph_id.to_string()),
                        description: None,
                        operation_id: None,
                    },
                )
                .expect("create graph");
                let graph_dir = crate::graph_paths::existing_graph_dir(&app, graph_id)
                    .expect("graph directory");
                let state_path =
                    crate::ydoc_paths::document_ydoc_state_path(&graph_dir, document_id);
                let stale_registry = RoomRegistry::default();
                let stale_room = stale_registry
                    .get_or_create(&format!("doc:{graph_id}:{document_id}"), state_path.clone())
                    .await
                    .expect("create stale sidecar room");
                stale_room
                    .update_doc(|_doc, txn| {
                        txn.get_or_insert_map("metadata")
                            .insert(txn, "deleted-sentinel", true);
                        Ok(())
                    })
                    .await
                    .expect("persist stale sidecar");
                stale_registry.evict_room(&format!("doc:{graph_id}:{document_id}"));
                crate::document_tombstone_store::write_document_tombstone_for_operation(
                    &graph_dir,
                    document_id,
                    Some("delete-before-explicit-hydration"),
                )
                .expect("write tombstone");

                let recovered_registry = RoomRegistry::default();
                let error = hydrate_workspace_and_named_document_room(
                    &recovered_registry,
                    graph_id,
                    &graph_dir,
                    Some(document_id),
                )
                .await
                .expect_err("explicit tombstoned sidecar hydration must fail closed");
                assert!(error.contains("document tombstoned"), "{error}");
                assert!(recovered_registry
                    .peek(&format!("doc:{graph_id}:{document_id}"))
                    .await
                    .is_none());

                // The graph-wide sweep listing (pure filesystem, no rooms)
                // must skip the tombstoned sidecar so the one-at-a-time
                // recovery sweep can never replay it into a room.
                let sidecars = persisted_document_sidecars(graph_id, &graph_dir)
                    .expect("graph-wide recovery listing skips tombstoned sidecar");
                assert!(
                    !sidecars.iter().any(|(id, _)| id == document_id),
                    "tombstoned sidecar must not be listed for the recovery sweep"
                );
                assert!(recovered_registry
                    .peek(&format!("doc:{graph_id}:{document_id}"))
                    .await
                    .is_none());
            });
        });

        std::env::remove_var("GARDEN_PROFILE_DIR");
        let _ = std::fs::remove_dir_all(&profile);
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
    }

    #[test]
    fn flush_materializes_live_sync_rooms_for_stored_reads_search_and_rdf() {
        let _serial = crate::test_support::profile_env_serial()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let profile = temp_profile();
        std::env::set_var("GARDEN_PROFILE_DIR", &profile);

        let result = std::panic::catch_unwind(|| {
            crate::app_runtime::async_runtime::block_on(async {
                let app = crate::test_support::build_mock_app_for_tests(true);
                let graph_id = "fid004-live-projection";
                let document_id = "daily-note-2026-07-11";
                let title = "Daily Note — 2026-07-11";
                let sentinel = "A live websocket sentence for projection convergence.";
                create_graph_service(
                    &app,
                    CreateGraphInput {
                        title: "FID-004 Projection".to_string(),
                        graph_id: Some(graph_id.to_string()),
                        description: None,
                        operation_id: None,
                    },
                )
                .expect("create graph");
                let graph_dir = crate::graph_paths::existing_graph_dir(&app, graph_id)
                    .expect("existing graph dir");
                let registry = app.state::<RoomRegistry>();

                // Model the browser's workspace Y.Doc update arriving over
                // y-websocket, not an API mutation that cold-persists eagerly.
                let remote_workspace = Doc::new();
                {
                    let mut txn = remote_workspace.transact_mut();
                    let documents = txn.get_or_insert_map("documents");
                    let entry = documents.insert(&mut txn, document_id, MapPrelim::default());
                    entry.insert(&mut txn, "title", title);
                    entry.insert(&mut txn, "parentId", Any::Null);
                    entry.insert(&mut txn, "section", "documents");
                    entry.insert(&mut txn, "order", 1.0);
                    entry.insert(&mut txn, "createdAt", 1.0);
                    entry.insert(&mut txn, "updatedAt", 1.0);
                    entry.insert(&mut txn, "readOnly", false);
                }
                let workspace_room = registry
                    .get_or_create(
                        &format!("workspace:{graph_id}"),
                        crate::ydoc_paths::workspace_ydoc_state_path(&graph_dir),
                    )
                    .await
                    .expect("workspace room");
                assert!(workspace_room
                    .apply_client_update(&full_update(&remote_workspace))
                    .await
                    .expect("apply workspace sync update"));

                let remote_document = crate::crdt_engine::builder::ydoc_from_tiptap_json(&json!({
                    "type": "doc",
                    "content": [{
                        "type": "paragraph",
                        "attrs": { "data-block-id": "block-live-sync" },
                        "content": [{ "type": "text", "text": sentinel }],
                    }],
                }));
                let document_room = registry
                    .get_or_create(
                        &format!("doc:{graph_id}:{document_id}"),
                        crate::ydoc_paths::document_ydoc_state_path(&graph_dir, document_id),
                    )
                    .await
                    .expect("document room");
                assert!(document_room
                    .apply_client_update(&full_update(&remote_document))
                    .await
                    .expect("apply document sync update"));

                // The live room has the edit, while cold readers reproduce
                // FID-004 before crdt.flush.
                assert!(crate::document_service::read_document(
                    app.clone(),
                    graph_id.to_string(),
                    document_id.to_string(),
                )
                .is_err());
                let before_search = crate::mcp_search_service::mcp_local_search_documents(
                    app.clone(),
                    &json!({ "graphId": graph_id, "query": "Daily Note" }),
                )
                .expect("search before flush");
                assert_eq!(before_search["total"], 0);

                let outcome = apply(
                    &app,
                    &CrdtOperation {
                        operation_id: "fid004-flush-1".to_string(),
                        kind: "crdt.flush".to_string(),
                        graph_id: graph_id.to_string(),
                        document_id: None,
                        payload: json!({ "includeMaterialization": true }),
                        enqueue_timestamp: "1".to_string(),
                        trace_context: Default::default(),
                    },
                )
                .await
                .expect("flush live rooms");
                assert_eq!(outcome["flushed"], true);
                assert_eq!(outcome["workspaceFlushed"], true);
                assert_eq!(outcome["documentsFlushed"], json!([document_id]));

                let record = crate::document_service::read_document(
                    app.clone(),
                    graph_id.to_string(),
                    document_id.to_string(),
                )
                .expect("stored document after flush");
                assert_eq!(record.title, title);
                assert!(record.body.contains(sentinel), "body: {:?}", record.body);
                assert_eq!(record.blocks.len(), 1);
                assert_eq!(record.blocks[0].id, "block-live-sync");
                assert!(record.rdf_triple_count > 0);
                let projection_iri =
                    crate::rdf_authority::document_projection_graph_iri(graph_id, document_id);
                let workspace_projection_iri =
                    crate::rdf_authority::workspace_projection_graph_iri(graph_id);
                let rdf_store = crate::rdf_service::open_graph_store(&graph_dir)
                    .expect("open graph RDF after flush");
                let projected = SparqlEvaluator::new()
                    .parse_query(&format!(
                        "ASK WHERE {{ GRAPH <{projection_iri}> {{ ?s ?p ?o }} \
                         GRAPH <{workspace_projection_iri}> {{ ?ws ?wp ?wo }} }}"
                    ))
                    .expect("parse projection ASK")
                    .on_store(&rdf_store)
                    .execute()
                    .expect("query document projection");
                assert!(matches!(projected, QueryResults::Boolean(true)));
                drop(rdf_store);

                let document_search = crate::mcp_search_service::mcp_local_search_documents(
                    app.clone(),
                    &json!({ "graphId": graph_id, "query": "Daily Note" }),
                )
                .expect("document search after flush");
                assert_eq!(document_search["total"], 1);
                let block_search = crate::mcp_search_service::mcp_local_search_blocks(
                    app.clone(),
                    &json!({
                        "graphId": graph_id,
                        "query": "projection convergence",
                        "mode": "lexical",
                        "caseSensitive": false,
                    }),
                )
                .expect("block search after flush");
                assert_eq!(block_search["total"], 1);

                let workspace: Value = crate::storage::read_json(
                    &crate::ydoc_paths::workspace_snapshot_path(&graph_dir),
                )
                .expect("workspace snapshot after flush");
                assert_eq!(workspace["counts"]["documents"], 1);
                assert_eq!(workspace["documents"][0]["id"], document_id);

                // Flush is dirty-aware: an unchanged second call performs no
                // cold save and therefore cannot manufacture a revision.
                let revision = record.revision;
                let second = apply(
                    &app,
                    &CrdtOperation {
                        operation_id: "fid004-flush-2".to_string(),
                        kind: "crdt.flush".to_string(),
                        graph_id: graph_id.to_string(),
                        document_id: None,
                        payload: json!({}),
                        enqueue_timestamp: "2".to_string(),
                        trace_context: Default::default(),
                    },
                )
                .await
                .expect("idempotent second flush");
                assert_eq!(second["workspaceFlushed"], false);
                assert_eq!(second["documentsFlushed"], json!([]));
                let unchanged = crate::document_service::read_document(
                    app.clone(),
                    graph_id.to_string(),
                    document_id.to_string(),
                )
                .expect("stored document after second flush");
                assert_eq!(unchanged.revision, revision);

                // A document-scoped flush must not drain sibling rooms. This
                // mirrors ManagedCrdtChannel.flush(documentId) on desktop.
                for (id, text) in [
                    ("scoped-document", "Only this room should flush now."),
                    ("sibling-document", "This room should remain live-only."),
                ] {
                    let remote = crate::crdt_engine::builder::ydoc_from_tiptap_json(&json!({
                        "type": "doc",
                        "content": [{
                            "type": "paragraph",
                            "attrs": { "data-block-id": format!("block-{id}") },
                            "content": [{ "type": "text", "text": text }],
                        }],
                    }));
                    let room = registry
                        .get_or_create(
                            &format!("doc:{graph_id}:{id}"),
                            crate::ydoc_paths::document_ydoc_state_path(&graph_dir, id),
                        )
                        .await
                        .expect("scoped test room");
                    assert!(room
                        .apply_client_update(&full_update(&remote))
                        .await
                        .expect("apply scoped test update"));
                }
                let scoped = apply(
                    &app,
                    &CrdtOperation {
                        operation_id: "fid004-flush-scoped".to_string(),
                        kind: "crdt.flush".to_string(),
                        graph_id: graph_id.to_string(),
                        document_id: Some("scoped-document".to_string()),
                        payload: json!({}),
                        enqueue_timestamp: "3".to_string(),
                        trace_context: Default::default(),
                    },
                )
                .await
                .expect("document-scoped flush");
                assert_eq!(scoped["documentsFlushed"], json!(["scoped-document"]));
                assert!(crate::document_service::read_document(
                    app.clone(),
                    graph_id.to_string(),
                    "scoped-document".to_string(),
                )
                .is_ok());
                assert!(crate::document_service::read_document(
                    app.clone(),
                    graph_id.to_string(),
                    "sibling-document".to_string(),
                )
                .is_err());

                let remainder = apply(
                    &app,
                    &CrdtOperation {
                        operation_id: "fid004-flush-remainder".to_string(),
                        kind: "crdt.flush".to_string(),
                        graph_id: graph_id.to_string(),
                        document_id: None,
                        payload: json!({}),
                        enqueue_timestamp: "4".to_string(),
                        trace_context: Default::default(),
                    },
                )
                .await
                .expect("graph flush drains remaining room");
                assert_eq!(remainder["documentsFlushed"], json!(["sibling-document"]));
            });
        });

        std::env::remove_var("GARDEN_PROFILE_DIR");
        let _ = std::fs::remove_dir_all(&profile);
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
    }

    #[test]
    fn automatic_flush_coalesces_client_burst_and_explicit_flush_stays_idempotent() {
        use tracing::instrument::WithSubscriber;

        let _serial = crate::test_support::profile_env_serial()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let profile = temp_profile();
        std::env::set_var("GARDEN_PROFILE_DIR", &profile);

        let (provider, exporter, dispatch) = crate::telemetry::test_support::capture(true);
        let projection_count = || {
            provider.force_flush().unwrap();
            exporter
                .get_finished_spans()
                .unwrap()
                .iter()
                .filter(|span| span.name == "document.materialize")
                .count()
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let work = async {
                let app = crate::test_support::build_mock_app_for_tests(true);
                let graph_id = "fid004-auto-debounce";
                let document_id = "daily-note-auto";
                let title = "Automatically Flushed Daily Note";
                create_graph_service(
                    &app,
                    CreateGraphInput {
                        title: "FID-004 Auto Debounce".to_string(),
                        graph_id: Some(graph_id.to_string()),
                        description: None,
                        operation_id: None,
                    },
                )
                .expect("create graph");
                let graph_dir = crate::graph_paths::existing_graph_dir(&app, graph_id)
                    .expect("existing graph dir");
                let registry = app.state::<RoomRegistry>();

                let workspace_room = registry
                    .get_or_create(
                        &format!("workspace:{graph_id}"),
                        crate::ydoc_paths::workspace_ydoc_state_path(&graph_dir),
                    )
                    .await
                    .expect("workspace room");
                workspace_room
                    .configure_projection_flush(graph_id.to_string(), None)
                    .expect("configure workspace auto flush");
                assert!(workspace_room
                    .apply_client_update(&workspace_update(document_id, title))
                    .await
                    .expect("workspace websocket update"));
                workspace_room.schedule_projection_flush(app.clone());

                let document_room = registry
                    .get_or_create(
                        &format!("doc:{graph_id}:{document_id}"),
                        crate::ydoc_paths::document_ydoc_state_path(&graph_dir, document_id),
                    )
                    .await
                    .expect("document room");
                document_room
                    .configure_projection_flush(graph_id.to_string(), Some(document_id.to_string()))
                    .expect("configure document auto flush");

                // Three independent sync clients land inside one 600ms window.
                // Their Yjs structs merge, but only the last debounce generation
                // may project the document.
                for index in 1..=3 {
                    assert!(document_room
                        .apply_client_update(&document_update(
                            &format!("auto-block-{index}"),
                            &format!("automatic websocket burst sentinel {index}"),
                        ))
                        .await
                        .expect("document websocket burst update"));
                    document_room.schedule_projection_flush(app.clone());
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                assert!(
                    crate::document_service::read_document(
                        app.clone(),
                        graph_id.to_string(),
                        document_id.to_string(),
                    )
                    .is_err(),
                    "document cold projection ran before the 600ms debounce"
                );

                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(4);
                let record = loop {
                    if !document_room.needs_projection_flush() {
                        if let Ok(record) = crate::document_service::read_document(
                            app.clone(),
                            graph_id.to_string(),
                            document_id.to_string(),
                        ) {
                            break record;
                        }
                    }
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "automatic document projection flush timed out"
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                };
                assert_eq!(record.revision, 1, "burst must make one cold save");
                assert_eq!(record.title, title);
                assert_eq!(record.blocks.len(), 3);
                assert!(record.rdf_triple_count > 0);

                let workspace: Value = crate::storage::read_json(
                    &crate::ydoc_paths::workspace_snapshot_path(&graph_dir),
                )
                .expect("workspace auto projection");
                assert_eq!(workspace["documents"][0]["id"], document_id);
                let search = crate::mcp_search_service::mcp_local_search_blocks(
                    app.clone(),
                    &json!({
                        "graphId": graph_id,
                        "query": "websocket burst sentinel",
                        "mode": "lexical",
                        "caseSensitive": false,
                    }),
                )
                .expect("search automatic projection");
                assert_eq!(search["total"], 3);

                assert_eq!(
                    projection_count(),
                    1,
                    "burst must coalesce into one projection"
                );
                assert!(
                    !document_room.needs_projection_flush(),
                    "projection tail completed"
                );

                // Stay past a second full debounce window: no trailing task
                // may project again or bump the cold revision.
                tokio::time::sleep(std::time::Duration::from_millis(750)).await;
                assert_eq!(
                    projection_count(),
                    1,
                    "burst left a redundant projection task"
                );
                let settled = crate::document_service::read_document(
                    app.clone(),
                    graph_id.to_string(),
                    document_id.to_string(),
                )
                .expect("settled automatic projection");
                assert_eq!(settled.revision, 1, "no trailing redundant save");

                crate::crdt_projection_flush::flush_document_projection(
                    app.clone(),
                    graph_id,
                    document_id,
                )
                .await
                .expect("explicit flush after automatic flush");
                let explicit = crate::document_service::read_document(
                    app.clone(),
                    graph_id.to_string(),
                    document_id.to_string(),
                )
                .expect("projection after explicit flush");
                assert_eq!(explicit.revision, 1, "explicit clean flush is idempotent");
                assert_eq!(
                    projection_count(),
                    1,
                    "explicit clean flush must not project again"
                );
            };
            crate::app_runtime::async_runtime::block_on(work.with_subscriber(dispatch.clone()));
        }));

        std::env::remove_var("GARDEN_PROFILE_DIR");
        let _ = std::fs::remove_dir_all(&profile);
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
    }

    #[test]
    fn automatic_flush_stops_on_not_found_and_new_update_can_reschedule() {
        let _serial = crate::test_support::profile_env_serial()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let profile = temp_profile();
        std::env::set_var("GARDEN_PROFILE_DIR", &profile);

        let result = std::panic::catch_unwind(|| {
            crate::app_runtime::async_runtime::block_on(async {
                let app = crate::test_support::build_mock_app_for_tests(true);
                let graph_id = "fid004-auto-retry";
                let document_id = "retry-document";
                let graph_dir = profile.join("graphs").join(graph_id);
                let registry = app.state::<RoomRegistry>();
                let room = registry
                    .get_or_create(
                        &format!("workspace:{graph_id}"),
                        crate::ydoc_paths::workspace_ydoc_state_path(&graph_dir),
                    )
                    .await
                    .expect("pre-graph workspace room");
                room.configure_projection_flush(graph_id.to_string(), None)
                    .expect("configure retrying flush");
                assert!(room
                    .apply_client_update(&workspace_update(document_id, "Retry Document"))
                    .await
                    .expect("pre-graph websocket update"));
                room.schedule_projection_flush(app.clone());

                let queue = app.state::<CrdtOperationQueue>();
                tokio::time::sleep(std::time::Duration::from_millis(600)).await;
                let stopped = queue
                    .recent_traces(Some(20), false, Some("crdt.flush"), None, None)
                    .expect("stopped not-found traces")
                    .into_iter()
                    .filter(|trace| trace.get("graphId").and_then(Value::as_str) == Some(graph_id))
                    .collect::<Vec<_>>();
                assert!(
                    stopped.is_empty(),
                    "pre-enqueue not-found must not create a queue trace"
                );
                assert_eq!(
                    queue.counts_for_test().expect("not-found queue counts"),
                    (0, 0)
                );
                assert!(
                    crate::crdt_operation_journal::recover_pending_crdt_operations(&app)
                        .expect("not-found journal")
                        .is_empty(),
                    "pre-enqueue not-found must not journal an operation"
                );
                assert!(room.needs_projection_flush());

                create_graph_service(
                    &app,
                    CreateGraphInput {
                        title: "FID-004 Retry".to_string(),
                        graph_id: Some(graph_id.to_string()),
                        description: None,
                        operation_id: None,
                    },
                )
                .expect("create graph after terminal automatic flush failure");
                assert!(room
                    .apply_client_update(&workspace_update("retry-document-2", "Retry Document 2",))
                    .await
                    .expect("post-create websocket update"));
                room.schedule_projection_flush(app.clone());

                let snapshot_path = crate::ydoc_paths::workspace_snapshot_path(&graph_dir);
                let success_deadline =
                    tokio::time::Instant::now() + std::time::Duration::from_secs(4);
                while !snapshot_path.is_file() {
                    assert!(
                        tokio::time::Instant::now() < success_deadline,
                        "new post-create update never scheduled a fresh flush"
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
                let snapshot: Value =
                    crate::storage::read_json(&snapshot_path).expect("retried workspace snapshot");
                assert!(snapshot["documents"]
                    .as_array()
                    .expect("workspace documents")
                    .iter()
                    .any(|document| document["id"] == "retry-document-2"));
                let trace_deadline =
                    tokio::time::Instant::now() + std::time::Duration::from_secs(2);
                loop {
                    let succeeded = queue
                        .recent_traces(Some(20), false, Some("crdt.flush"), None, None)
                        .expect("completed retry traces")
                        .iter()
                        .any(|trace| {
                            trace.get("graphId").and_then(Value::as_str) == Some(graph_id)
                                && trace.get("ok").and_then(Value::as_bool) == Some(true)
                        });
                    if succeeded {
                        break;
                    }
                    assert!(
                        tokio::time::Instant::now() < trace_deadline,
                        "retried projection landed without a successful completion trace"
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
            });
        });

        std::env::remove_var("GARDEN_PROFILE_DIR");
        let _ = std::fs::remove_dir_all(&profile);
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
    }

    #[test]
    fn graph_deletion_evicts_room_and_cancels_pending_automatic_flush() {
        let _serial = crate::test_support::profile_env_serial()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let profile = temp_profile();
        std::env::set_var("GARDEN_PROFILE_DIR", &profile);

        let result = std::panic::catch_unwind(|| {
            crate::app_runtime::async_runtime::block_on(async {
                let app = crate::test_support::build_mock_app_for_tests(true);
                let graph_id = "fid004-auto-teardown";
                create_graph_service(
                    &app,
                    CreateGraphInput {
                        title: "FID-004 Teardown".to_string(),
                        graph_id: Some(graph_id.to_string()),
                        description: None,
                        operation_id: None,
                    },
                )
                .expect("create graph");
                let graph_dir = crate::graph_paths::existing_graph_dir(&app, graph_id)
                    .expect("existing graph dir");

                // Exercise the production topology: AppHandle owns this
                // registry, and eviction (not dropping a standalone registry)
                // must cancel the pending generation without an AppHandle cycle.
                let registry = app.state::<RoomRegistry>();
                let room = registry
                    .get_or_create(
                        &format!("workspace:{graph_id}"),
                        crate::ydoc_paths::workspace_ydoc_state_path(&graph_dir),
                    )
                    .await
                    .expect("temporary room");
                room.configure_projection_flush(graph_id.to_string(), None)
                    .expect("configure temporary room");
                assert!(room
                    .apply_client_update(&workspace_update("torn-down", "Torn Down"))
                    .await
                    .expect("temporary websocket update"));
                room.schedule_projection_flush(app.clone());
                crate::graph_service::soft_delete_graph_service(&app, graph_id.to_string(), false)
                    .expect("delete graph");
                assert!(registry
                    .peek(&format!("workspace:{graph_id}"))
                    .await
                    .is_none());
                assert_eq!(
                    room.apply_client_update(&workspace_update("late", "Late update"))
                        .await
                        .expect_err("evicted websocket room rejects updates"),
                    "room was evicted"
                );
                drop(room);

                tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                let queue = app.state::<CrdtOperationQueue>();
                let traces = queue
                    .recent_traces(Some(20), false, Some("crdt.flush"), None, None)
                    .expect("teardown traces");
                assert!(
                    traces.iter().all(|trace| {
                        trace.get("graphId").and_then(Value::as_str) != Some(graph_id)
                    }),
                    "a torn-down room left a zombie automatic flush"
                );
            });
        });

        std::env::remove_var("GARDEN_PROFILE_DIR");
        let _ = std::fs::remove_dir_all(&profile);
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
    }

    #[test]
    fn stale_automatic_flush_generation_is_rejected_after_graph_id_recreation() {
        let _serial = crate::test_support::profile_env_serial()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let profile = temp_profile();
        std::env::set_var("GARDEN_PROFILE_DIR", &profile);

        let result = std::panic::catch_unwind(|| {
            crate::app_runtime::async_runtime::block_on(async {
                let app = crate::test_support::build_mock_app_for_tests(true);
                let graph_id = "fid004-generation-recreate";
                create_graph_service(
                    &app,
                    CreateGraphInput {
                        title: "Generation One".to_string(),
                        graph_id: Some(graph_id.to_string()),
                        description: None,
                        operation_id: None,
                    },
                )
                .expect("create first graph generation");
                let coordinator = app.state::<
                    crate::crdt_engine::persistence_coordinator::GraphPersistenceCoordinator,
                >();
                let old_generation = coordinator.generation(graph_id).expect("old generation");
                crate::graph_service::soft_delete_graph_service(&app, graph_id.to_string(), false)
                    .expect("delete first graph generation");
                let old_dir = profile.join("graphs").join(graph_id);
                std::fs::remove_dir_all(&old_dir).expect("remove deleted graph generation");
                create_graph_service(
                    &app,
                    CreateGraphInput {
                        title: "Generation Two".to_string(),
                        graph_id: Some(graph_id.to_string()),
                        description: None,
                        operation_id: None,
                    },
                )
                .expect("recreate graph id");

                let error = apply(
                    &app,
                    &CrdtOperation {
                        operation_id: "stale-generation-flush".to_string(),
                        kind: "crdt.flush".to_string(),
                        graph_id: graph_id.to_string(),
                        document_id: None,
                        payload: json!({
                            "includeMaterialization": true,
                            "graphGeneration": old_generation,
                        }),
                        enqueue_timestamp: "1".to_string(),
                        trace_context: Default::default(),
                    },
                )
                .await
                .expect_err("stale generation must be rejected");
                assert!(error.contains("stale graph generation"), "{error}");
                assert_eq!(
                    crate::graph_service::read_graph_record(&app, graph_id)
                        .expect("recreated graph record")
                        .1
                        .title,
                    "Generation Two"
                );
            });
        });

        std::env::remove_var("GARDEN_PROFILE_DIR");
        let _ = std::fs::remove_dir_all(&profile);
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
    }

    /// Regression for the fresh-cell OOM: a hydrated workspace room is seeded
    /// conservatively dirty, so the first client attach triggers a workspace
    /// projection flush whose title sweep used to `get_or_create` (fully
    /// decode and retain) EVERY document whose cold-manifest title trailed the
    /// workspace snapshot. The sweep must reconcile cold manifests without
    /// hydrating a single document room; only already-live rooms may take the
    /// room projection path.
    #[test]
    fn first_flush_title_sweep_reconciles_cold_manifests_without_hydrating_rooms() {
        let _serial = crate::test_support::profile_env_serial()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let profile = temp_profile();
        std::env::set_var("GARDEN_PROFILE_DIR", &profile);

        let result = std::panic::catch_unwind(|| {
            crate::app_runtime::async_runtime::block_on(async {
                let app = crate::test_support::build_mock_app_for_tests(true);
                let graph_id = "title-sweep-oom";
                const DOC_COUNT: usize = 40;
                let doc_id = |index: usize| format!("sweep-doc-{index:03}");
                let first_title = |index: usize| format!("First Title {index:03}");
                let renamed_title = |index: usize| format!("Renamed Title {index:03}");
                let doc_prefix = format!("doc:{graph_id}:");
                create_graph_service(
                    &app,
                    CreateGraphInput {
                        title: "Title Sweep OOM".to_string(),
                        graph_id: Some(graph_id.to_string()),
                        description: None,
                        operation_id: None,
                    },
                )
                .expect("create graph");
                let graph_dir = crate::graph_paths::existing_graph_dir(&app, graph_id)
                    .expect("existing graph dir");
                let registry = app.state::<RoomRegistry>();

                // A browser-shaped workspace update declaring every document.
                let remote_workspace = Doc::new();
                {
                    let mut txn = remote_workspace.transact_mut();
                    let documents = txn.get_or_insert_map("documents");
                    for index in 0..DOC_COUNT {
                        let entry = documents.insert(&mut txn, doc_id(index), MapPrelim::default());
                        entry.insert(&mut txn, "title", first_title(index));
                        entry.insert(&mut txn, "parentId", Any::Null);
                        entry.insert(&mut txn, "section", "documents");
                        entry.insert(&mut txn, "order", (index + 1) as f64);
                        entry.insert(&mut txn, "createdAt", 1.0);
                        entry.insert(&mut txn, "updatedAt", 1.0);
                        entry.insert(&mut txn, "readOnly", false);
                    }
                }
                let workspace_room = registry
                    .get_or_create(
                        &format!("workspace:{graph_id}"),
                        crate::ydoc_paths::workspace_ydoc_state_path(&graph_dir),
                    )
                    .await
                    .expect("workspace room");
                assert!(workspace_room
                    .apply_client_update(&full_update(&remote_workspace))
                    .await
                    .expect("apply workspace update"));

                // Give every document a non-trivial rewrite history through
                // the real y-websocket write path: three full-state client
                // updates whose merged tombstones a hydration must decode.
                for index in 0..DOC_COUNT {
                    let id = doc_id(index);
                    let room = registry
                        .get_or_create(
                            &format!("doc:{graph_id}:{id}"),
                            crate::ydoc_paths::document_ydoc_state_path(&graph_dir, &id),
                        )
                        .await
                        .expect("document room");
                    for rewrite in 0..3 {
                        assert!(room
                            .apply_client_update(&document_update(
                                &format!("block-{id}-{rewrite}"),
                                &format!(
                                    "Rewrite {rewrite} of {id}: a full sentence so the \
                                     merged update history carries real weight."
                                ),
                            ))
                            .await
                            .expect("apply document rewrite"));
                    }
                }

                // First flush persists cold records/projections for everything
                // under the first titles.
                let outcome = apply(
                    &app,
                    &CrdtOperation {
                        operation_id: "sweep-flush-initial".to_string(),
                        kind: "crdt.flush".to_string(),
                        graph_id: graph_id.to_string(),
                        document_id: None,
                        payload: json!({ "includeMaterialization": true }),
                        enqueue_timestamp: "1".to_string(),
                        trace_context: Default::default(),
                    },
                )
                .await
                .expect("initial graph flush");
                assert_eq!(outcome["workspaceFlushed"], true);
                assert_eq!(
                    outcome["documentsFlushed"]
                        .as_array()
                        .expect("documents flushed")
                        .len(),
                    DOC_COUNT
                );
                for index in 0..DOC_COUNT {
                    assert_eq!(
                        super::stored_document_title(&graph_dir, &doc_id(index)).as_deref(),
                        Some(first_title(index).as_str())
                    );
                }

                // Rename every document through the workspace channel. The hot
                // authority sidecar persists synchronously, but no projection
                // flush runs: cold snapshot + records keep the first titles.
                let rename_remote = Doc::new();
                {
                    let state = workspace_room.encode_state_for_test().await;
                    let mut txn = rename_remote.transact_mut();
                    txn.apply_update(Update::decode_v1(&state).expect("decode workspace state"))
                        .expect("sync rename replica");
                    let documents = txn.get_or_insert_map("documents");
                    for index in 0..DOC_COUNT {
                        let Some(Out::YMap(entry)) = documents.get(&txn, &doc_id(index)) else {
                            panic!("workspace entry missing for {}", doc_id(index));
                        };
                        entry.insert(&mut txn, "title", renamed_title(index));
                    }
                }
                assert!(workspace_room
                    .apply_client_update(&full_update(&rename_remote))
                    .await
                    .expect("apply rename update"));

                // Cell restart: every room evicted, durable sidecars remain.
                registry.evict_graph(graph_id);
                assert!(registry.rooms_with_prefix(&doc_prefix).await.is_empty());

                // Fresh attach re-hydrates the workspace room conservatively
                // dirty (projection_epoch seeded from `hydrated`) — the exact
                // precondition of the OOM.
                let workspace_room = registry
                    .get_or_create(
                        &format!("workspace:{graph_id}"),
                        crate::ydoc_paths::workspace_ydoc_state_path(&graph_dir),
                    )
                    .await
                    .expect("rehydrated workspace room");
                assert!(
                    workspace_room.needs_projection_flush(),
                    "hydrated workspace room must be conservatively dirty"
                );

                // Exactly one document room is genuinely live across the
                // flush; every other room stays cold.
                let live_id = doc_id(0);
                let live_room = registry
                    .get_or_create(
                        &format!("doc:{graph_id}:{live_id}"),
                        crate::ydoc_paths::document_ydoc_state_path(&graph_dir, &live_id),
                    )
                    .await
                    .expect("live document room");
                assert_eq!(registry.rooms_with_prefix(&doc_prefix).await.len(), 1);

                let cold_probe_id = doc_id(25);
                let cold_sidecar_path =
                    crate::ydoc_paths::document_ydoc_state_path(&graph_dir, &cold_probe_id);
                let cold_sidecar_before =
                    std::fs::read(&cold_sidecar_path).expect("cold sidecar before sweep");

                // The first post-attach workspace projection flush runs the
                // title sweep over all 40 stale manifests.
                let outcome = apply(
                    &app,
                    &CrdtOperation {
                        operation_id: "sweep-flush-hydrated".to_string(),
                        kind: "crdt.flush".to_string(),
                        graph_id: graph_id.to_string(),
                        document_id: None,
                        payload: json!({ "includeMaterialization": true }),
                        enqueue_timestamp: "2".to_string(),
                        trace_context: Default::default(),
                    },
                )
                .await
                .expect("hydrated-dirty graph flush");
                assert_eq!(outcome["workspaceFlushed"], true);
                // The sweep syncs the live room under its own projection gate,
                // so the subsequent document loop finds it clean.
                assert_eq!(outcome["documentsFlushed"], json!([]));

                // (b) The sweep must not mass-hydrate: registry holds exactly
                // the rooms that were live before the flush.
                let live_after: Vec<String> = registry
                    .rooms_with_prefix(&doc_prefix)
                    .await
                    .into_iter()
                    .map(|(key, _)| key)
                    .collect();
                assert_eq!(
                    live_after,
                    vec![format!("doc:{graph_id}:{live_id}")],
                    "title sweep must not hydrate cold document rooms"
                );

                // (a) Titles reconciled: workspace snapshot and every cold
                // manifest agree on the renamed titles; the live room's record
                // reconciled through the room projection path as before.
                let snapshot: Value = crate::storage::read_json(
                    &crate::ydoc_paths::workspace_snapshot_path(&graph_dir),
                )
                .expect("workspace snapshot after sweep");
                let snapshot_documents = snapshot["documents"]
                    .as_array()
                    .expect("snapshot documents");
                let snapshot_titles: std::collections::BTreeMap<String, String> =
                    snapshot_documents
                        .iter()
                        .map(|document| {
                            (
                                document["id"].as_str().expect("snapshot id").to_string(),
                                document["title"]
                                    .as_str()
                                    .expect("snapshot title")
                                    .to_string(),
                            )
                        })
                        .collect();
                for index in 0..DOC_COUNT {
                    let id = doc_id(index);
                    assert_eq!(
                        snapshot_titles.get(&id).map(String::as_str),
                        Some(renamed_title(index).as_str()),
                        "snapshot title for {id}"
                    );
                    assert_eq!(
                        super::stored_document_title(&graph_dir, &id).as_deref(),
                        Some(renamed_title(index).as_str()),
                        "cold manifest title for {id}"
                    );
                }
                assert!(
                    !live_room.needs_projection_flush(),
                    "live room reconciles through its projection gate as before"
                );
                let live_record = crate::document_service::read_document(
                    app.clone(),
                    graph_id.to_string(),
                    live_id.clone(),
                )
                .expect("live document record after sweep");
                assert_eq!(live_record.title, renamed_title(0));
                assert!(
                    live_record.body.contains("Rewrite 2"),
                    "{}",
                    live_record.body
                );

                // The cold path must round-trip the authoritative sidecar
                // byte-identically — reconciling a title never rewrites CRDT
                // history.
                let cold_sidecar_after =
                    std::fs::read(&cold_sidecar_path).expect("cold sidecar after sweep");
                assert_eq!(
                    cold_sidecar_before, cold_sidecar_after,
                    "cold title sync must not alter the document sidecar"
                );

                // Lazy convergence: a previously-cold room opened after the
                // sweep flushes under the reconciled title (the document Y.Doc
                // holds no title; its flush pulls the live workspace title).
                let lazy_id = doc_id(17);
                let lazy_room = registry
                    .get_or_create(
                        &format!("doc:{graph_id}:{lazy_id}"),
                        crate::ydoc_paths::document_ydoc_state_path(&graph_dir, &lazy_id),
                    )
                    .await
                    .expect("lazily opened document room");
                assert!(lazy_room
                    .apply_client_update(&document_update(
                        "block-lazy-edit",
                        "Post-sweep lazy edit sentinel.",
                    ))
                    .await
                    .expect("lazy room edit"));
                let outcome = apply(
                    &app,
                    &CrdtOperation {
                        operation_id: "sweep-flush-lazy".to_string(),
                        kind: "crdt.flush".to_string(),
                        graph_id: graph_id.to_string(),
                        document_id: Some(lazy_id.clone()),
                        payload: json!({ "includeMaterialization": true }),
                        enqueue_timestamp: "3".to_string(),
                        trace_context: Default::default(),
                    },
                )
                .await
                .expect("lazy document flush");
                assert_eq!(outcome["documentsFlushed"], json!([lazy_id.clone()]));
                let lazy_record = crate::document_service::read_document(
                    app.clone(),
                    graph_id.to_string(),
                    lazy_id.clone(),
                )
                .expect("lazy document record");
                assert_eq!(lazy_record.title, renamed_title(17));
                assert!(
                    lazy_record.body.contains("Post-sweep lazy edit sentinel."),
                    "{}",
                    lazy_record.body
                );
            });
        });

        std::env::remove_var("GARDEN_PROFILE_DIR");
        let _ = std::fs::remove_dir_all(&profile);
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
    }

    /// Regression for the recovered-flush OOM (the fresh-pod death loop): a
    /// graph-wide `crdt.flush` replayed by startup recovery used to
    /// pre-hydrate EVERY persisted document sidecar into the registry — fully
    /// decoding every document's rewrite history at once and retaining all of
    /// it forever. The sweep must now (a) still converge every cold
    /// projection, including a sidecar whose hot state ran ahead of its cold
    /// record before the "crash", while (b) retaining ONLY the DOCUMENT rooms
    /// that were live before the flush — freshly hydrated document rooms are
    /// evicted when their flush completes. The ONE workspace room the op
    /// hydrates deliberately STAYS live (O(1) residency, the pre-existing
    /// recovered-flush contract also pinned by persistence_tests::
    /// recovered_automatic_workspace_flush_does_not_hydrate_unrelated_documents).
    /// A document-scoped recovered flush follows the same discipline for its
    /// named room. Real engine, real rooms, real rewrite histories, real
    /// registry residency via `rooms_with_prefix` — no mocks.
    #[test]
    fn recovered_graph_flush_sweeps_cold_rooms_one_at_a_time_and_retains_only_prior_live() {
        let _serial = crate::test_support::profile_env_serial()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let profile = temp_profile();
        std::env::set_var("GARDEN_PROFILE_DIR", &profile);

        let result = std::panic::catch_unwind(|| {
            crate::app_runtime::async_runtime::block_on(async {
                let app = crate::test_support::build_mock_app_for_tests(true);
                let graph_id = "recovered-sweep-oom";
                const DOC_COUNT: usize = 12;
                let doc_id = |index: usize| format!("sweep-doc-{index:03}");
                let doc_title = |index: usize| format!("Recovered Title {index:03}");
                let doc_prefix = format!("doc:{graph_id}:");
                let workspace_key = format!("workspace:{graph_id}");
                create_graph_service(
                    &app,
                    CreateGraphInput {
                        title: "Recovered Sweep OOM".to_string(),
                        graph_id: Some(graph_id.to_string()),
                        description: None,
                        operation_id: None,
                    },
                )
                .expect("create graph");
                let graph_dir = crate::graph_paths::existing_graph_dir(&app, graph_id)
                    .expect("existing graph dir");
                let registry = app.state::<RoomRegistry>();

                // Workspace entries + per-document rooms with real rewrite
                // histories through the real y-websocket write path.
                let remote_workspace = Doc::new();
                {
                    let mut txn = remote_workspace.transact_mut();
                    let documents = txn.get_or_insert_map("documents");
                    for index in 0..DOC_COUNT {
                        let entry = documents.insert(&mut txn, doc_id(index), MapPrelim::default());
                        entry.insert(&mut txn, "title", doc_title(index));
                        entry.insert(&mut txn, "parentId", Any::Null);
                        entry.insert(&mut txn, "section", "documents");
                        entry.insert(&mut txn, "order", (index + 1) as f64);
                        entry.insert(&mut txn, "createdAt", 1.0);
                        entry.insert(&mut txn, "updatedAt", 1.0);
                        entry.insert(&mut txn, "readOnly", false);
                    }
                }
                let workspace_room = registry
                    .get_or_create(
                        &workspace_key,
                        crate::ydoc_paths::workspace_ydoc_state_path(&graph_dir),
                    )
                    .await
                    .expect("workspace room");
                assert!(workspace_room
                    .apply_client_update(&full_update(&remote_workspace))
                    .await
                    .expect("apply workspace update"));
                for index in 0..DOC_COUNT {
                    let id = doc_id(index);
                    let room = registry
                        .get_or_create(
                            &format!("doc:{graph_id}:{id}"),
                            crate::ydoc_paths::document_ydoc_state_path(&graph_dir, &id),
                        )
                        .await
                        .expect("document room");
                    for rewrite in 0..3 {
                        assert!(room
                            .apply_client_update(&document_update(
                                &format!("block-{id}-{rewrite}"),
                                &format!("Rewrite {rewrite} of {id} with real history weight."),
                            ))
                            .await
                            .expect("apply document rewrite"));
                    }
                }

                // First flush cold-persists everything.
                let outcome = apply(
                    &app,
                    &CrdtOperation {
                        operation_id: "recovered-sweep-initial".to_string(),
                        kind: "crdt.flush".to_string(),
                        graph_id: graph_id.to_string(),
                        document_id: None,
                        payload: json!({ "includeMaterialization": true }),
                        enqueue_timestamp: "1".to_string(),
                        trace_context: Default::default(),
                    },
                )
                .await
                .expect("initial graph flush");
                assert_eq!(
                    outcome["documentsFlushed"]
                        .as_array()
                        .expect("documents flushed")
                        .len(),
                    DOC_COUNT
                );

                // One document's HOT sidecar runs ahead of its cold record
                // (the room persists client updates synchronously), then the
                // "crash": every room evicted, sidecars durable.
                let ahead_id = doc_id(7);
                let ahead_room = registry
                    .get_or_create(
                        &format!("doc:{graph_id}:{ahead_id}"),
                        crate::ydoc_paths::document_ydoc_state_path(&graph_dir, &ahead_id),
                    )
                    .await
                    .expect("hot-ahead room");
                assert!(ahead_room
                    .apply_client_update(&document_update(
                        "block-hot-ahead",
                        "Pre-crash hot-ahead sentinel.",
                    ))
                    .await
                    .expect("apply hot-ahead edit"));
                registry.evict_graph(graph_id);
                assert!(registry.rooms_with_prefix(&doc_prefix).await.is_empty());
                assert!(registry.peek(&workspace_key).await.is_none());

                // Exactly one document room is genuinely live (and dirty)
                // across the recovered flush; the workspace room is NOT.
                let live_id = doc_id(0);
                let live_key = format!("doc:{graph_id}:{live_id}");
                let live_room = registry
                    .get_or_create(
                        &live_key,
                        crate::ydoc_paths::document_ydoc_state_path(&graph_dir, &live_id),
                    )
                    .await
                    .expect("live document room");

                // Startup recovery replays the graph-wide flush: recovered
                // provenance, no graphGeneration → the graph-wide sweep.
                let outcome = apply(
                    &app,
                    &CrdtOperation {
                        operation_id: "recovered-sweep-replay".to_string(),
                        kind: "crdt.flush".to_string(),
                        graph_id: graph_id.to_string(),
                        document_id: None,
                        payload: json!({
                            "includeMaterialization": true,
                            (crate::crdt_queue::RECOVERED_OPERATION_PAYLOAD_KEY): true,
                        }),
                        enqueue_timestamp: "2".to_string(),
                        trace_context: Default::default(),
                    },
                )
                .await
                .expect("recovered graph-wide flush");
                assert_eq!(outcome["flushed"], true);
                assert_eq!(
                    outcome["workspaceFlushed"], true,
                    "the hydrated workspace room is conservatively dirty and flushes"
                );
                let flushed: std::collections::BTreeSet<String> = outcome["documentsFlushed"]
                    .as_array()
                    .expect("documents flushed")
                    .iter()
                    .map(|value| value.as_str().expect("document id").to_string())
                    .collect();
                let expected: std::collections::BTreeSet<String> =
                    (0..DOC_COUNT).map(doc_id).collect();
                assert_eq!(
                    flushed, expected,
                    "the sweep converges every persisted document (live + cold)"
                );

                // (b) THE RESIDENCY INVARIANT: only the pre-live room remains.
                let live_after: Vec<String> = registry
                    .rooms_with_prefix(&doc_prefix)
                    .await
                    .into_iter()
                    .map(|(key, _)| key)
                    .collect();
                assert_eq!(
                    live_after,
                    vec![live_key.clone()],
                    "the recovered sweep must retain ONLY rooms that were live before it"
                );
                assert!(
                    registry.peek(&workspace_key).await.is_some(),
                    "the ONE workspace room stays live after a recovered flush — \
                     O(1) residency, the pre-existing contract"
                );
                live_room
                    .update_doc(|_doc, _txn| Ok(()))
                    .await
                    .expect("the pre-live room is untouched by the sweep's evictions");

                // (a) The sweep genuinely flushed the hot-ahead sidecar into
                // its cold record — recovery converged real content, not just
                // bookkeeping.
                let ahead_record = crate::document_service::read_document(
                    app.clone(),
                    graph_id.to_string(),
                    ahead_id.clone(),
                )
                .expect("hot-ahead document record after sweep");
                assert!(
                    ahead_record.body.contains("Pre-crash hot-ahead sentinel."),
                    "{}",
                    ahead_record.body
                );

                // A document-scoped recovered flush follows the same
                // discipline: its named room is hydrated, flushed, and NOT
                // left behind.
                let scoped_id = doc_id(3);
                let scoped_key = format!("doc:{graph_id}:{scoped_id}");
                let outcome = apply(
                    &app,
                    &CrdtOperation {
                        operation_id: "recovered-doc-scoped".to_string(),
                        kind: "crdt.flush".to_string(),
                        graph_id: graph_id.to_string(),
                        document_id: Some(scoped_id.clone()),
                        payload: json!({
                            "includeMaterialization": true,
                            (crate::crdt_queue::RECOVERED_OPERATION_PAYLOAD_KEY): true,
                        }),
                        enqueue_timestamp: "3".to_string(),
                        trace_context: Default::default(),
                    },
                )
                .await
                .expect("recovered document-scoped flush");
                assert_eq!(outcome["documentsFlushed"], json!([scoped_id.clone()]));
                assert!(
                    registry.peek(&scoped_key).await.is_none(),
                    "a document-scoped recovery must not retain the room it hydrated"
                );
            });
        });

        std::env::remove_var("GARDEN_PROFILE_DIR");
        let _ = std::fs::remove_dir_all(&profile);
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
    }

    #[test]
    fn flush_that_keeps_failing_stops_at_the_retry_ceiling_and_next_write_repairs_it() {
        let _serial = crate::test_support::profile_env_serial()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let profile = temp_profile();
        std::env::set_var("GARDEN_PROFILE_DIR", &profile);
        std::env::set_var("GARDEN_CRDT_MAX_RETRIES", "2");

        let result = std::panic::catch_unwind(|| {
            crate::app_runtime::async_runtime::block_on(async {
                let app = crate::test_support::build_mock_app_for_tests(true);
                let graph_id = "flush-retry-ceiling";
                create_graph_service(
                    &app,
                    CreateGraphInput {
                        title: "Flush Retry Ceiling".to_string(),
                        graph_id: Some(graph_id.to_string()),
                        description: None,
                        operation_id: None,
                    },
                )
                .expect("create graph");
                let graph_dir = crate::graph_paths::existing_graph_dir(&app, graph_id)
                    .expect("graph directory");
                let room = app
                    .state::<RoomRegistry>()
                    .get_or_create(
                        &format!("workspace:{graph_id}"),
                        crate::ydoc_paths::workspace_ydoc_state_path(&graph_dir),
                    )
                    .await
                    .expect("workspace room");
                room.configure_projection_flush(graph_id.to_string(), None)
                    .expect("configure automatic flush");
                let add_folder = |id: &'static str| {
                    let room = room.clone();
                    async move {
                        room.update_doc(|_doc, txn| {
                            let folders = txn.get_or_insert_map("folders");
                            let folder = folders.insert(txn, id, MapPrelim::default());
                            folder.insert(txn, "name", id);
                            folder.insert(txn, "section", "documents");
                            folder.insert(txn, "parentId", Any::Null);
                            folder.insert(txn, "order", 1.0);
                            Ok(())
                        })
                        .await
                        .expect("hot mutation");
                    }
                };
                add_folder("folder-first").await;

                // Every attempt fails: the first try plus two retries.
                fail_next_flush_attempts_for_test(graph_id, usize::MAX);
                room.schedule_projection_flush(app.clone());
                let journal_path = crate::crdt_operation_journal::crdt_operation_journal_path(&app)
                    .expect("journal path");
                let failed = tokio::time::timeout(std::time::Duration::from_secs(20), async {
                    loop {
                        let failed = std::fs::read_to_string(&journal_path)
                            .unwrap_or_default()
                            .lines()
                            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                            .find(|event| event["status"] == "failed");
                        if let Some(event) = failed {
                            break event;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    }
                })
                .await
                .expect("the flush reaches the retry ceiling");

                assert_eq!(flush_attempts_for_test(graph_id), 3);
                let error = failed["error"].as_str().expect("journaled error");
                assert!(error.contains("failed after 3 attempts"), "{error}");
                assert!(
                    error.contains("injected cold-tail storage failure"),
                    "the real error reaches the journal: {error}"
                );
                let operation_id = failed["operationId"].as_str().expect("operation id");
                let queue = app.state::<CrdtOperationQueue>();
                assert_eq!(queue.retry_attempt_count(operation_id), 0);
                assert_eq!(queue.retry_wait_count_for_test().unwrap(), 0);
                assert_eq!(queue.counts_for_test().unwrap(), (0, 0));
                assert!(
                    crate::crdt_operation_journal::recover_pending_crdt_operations(&app)
                        .expect("read journal")
                        .is_empty()
                );
                assert!(
                    room.needs_projection_flush(),
                    "the room stays dirty after the flush gives up"
                );

                // The next write to the room flushes it again.
                fail_next_flush_attempts_for_test(graph_id, 0);
                add_folder("folder-second").await;
                room.schedule_projection_flush(app.clone());
                tokio::time::timeout(std::time::Duration::from_secs(20), async {
                    while room.needs_projection_flush() {
                        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    }
                })
                .await
                .expect("the next write repairs the projection");
                let snapshot: Value = crate::storage::read_json(
                    &crate::ydoc_paths::workspace_snapshot_path(&graph_dir),
                )
                .expect("workspace projection");
                assert_eq!(snapshot["counts"]["folders"], 2);
            });
        });

        std::env::remove_var("GARDEN_CRDT_MAX_RETRIES");
        std::env::remove_var("GARDEN_PROFILE_DIR");
        let _ = std::fs::remove_dir_all(&profile);
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
    }

    #[test]
    fn an_unparseable_projection_is_terminal_and_engine_or_storage_faults_still_retry() {
        use crate::crdt_engine::executor::ApplyOperationError;
        let shacl = super::classify_flush_text(
            "crdt.flush workspace g: SHACL: 1 violation(s) in desired graph for vocab 'w': w: SHACL: \
             failed to parse desired graph for validation: N-Triples error"
                .to_string(),
        );
        assert!(matches!(shacl, ApplyOperationError::Terminal(_)));
        let engine = super::classify_flush_text(
            "crdt.flush workspace g: SHACL: 1 violation(s) in desired graph for vocab 'w': w: SHACL: \
             failed to compile vocab-derived shapes: busy"
                .to_string(),
        );
        assert!(matches!(
            engine,
            ApplyOperationError::RetryableAfterHotCommit(_)
        ));
        let storage = super::classify_flush_text("write store: disk I/O error".to_string());
        assert!(matches!(
            storage,
            ApplyOperationError::RetryableAfterHotCommit(_)
        ));
    }
}

/// M5: the refusals of the delete-document and pending-upload helpers are permanent, their I/O is not.
#[cfg(test)]
mod helper_text_classification_tests {
    use super::{classify_helper_text, is_refusal_text};
    use crate::app_error::PersistenceError;

    fn permanent(message: &str) -> bool {
        matches!(
            classify_helper_text(message.to_string()),
            PersistenceError::Permanent(_)
        )
    }

    #[test]
    fn deterministic_refusals_are_permanent() {
        // Produced by the validators themselves.
        assert!(permanent(
            &crate::ids::validate_local_id("a/b", "document_id").unwrap_err()
        ));
        assert!(permanent(
            &crate::ids::validate_local_id("", "document_id").unwrap_err()
        ));
        // Fixed texts of `existing_graph_dir` (graph_paths.rs), `require_available`
        // (document_body_availability.rs), `delete_document_locked` (document_delete_service.rs).
        assert!(permanent("graph not found: g1"));
        assert!(permanent(
            "source_body_unavailable: d1; retained source metadata is not an empty body"
        ));
        assert!(permanent(
            "document deletion boundary changed during delete repair: d1"
        ));
        assert!(permanent("document tombstoned: d1"));
        assert!(permanent(
            "pending upload path is outside the graph pending upload directory"
        ));
    }

    #[test]
    fn io_stays_transient() {
        for message in [
            format!("read /x/y: {}", std::io::Error::from_raw_os_error(5)),
            "remove document directory: Directory not empty (os error 66)".to_string(),
            "write store: disk I/O error".to_string(),
        ] {
            assert!(!is_refusal_text(&message), "{message}");
            assert!(
                matches!(
                    classify_helper_text(message.clone()),
                    PersistenceError::Transient(_)
                ),
                "{message}"
            );
        }
    }
}

/// M5, the `import.vault` pending-archive read (`import_vault_ops::classify_pending_read_error`; its test lives
/// here because `tests/import_vault_ops.rs` compiles that file alone, without the rest of the crate).
#[cfg(test)]
mod pending_read_classification_tests {
    use crate::crdt_engine::executor::ApplyOperationError;
    use crate::crdt_engine::import_vault_ops::classify_pending_read_error;

    #[test]
    fn a_missing_pending_file_or_an_outside_path_is_terminal_and_other_io_is_not() {
        let dir = std::env::temp_dir().join(format!("vault-pending-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let present = dir.join("archive.zip");
        std::fs::write(&present, b"zip").unwrap();
        let gone = dir.join("gone.zip");

        // The real message validate_pending_upload_path gives for a path that is not there.
        let not_found = crate::pending_upload_paths::validate_pending_upload_path(
            &dir,
            &gone.display().to_string(),
        )
        .unwrap_err();
        assert!(matches!(
            classify_pending_read_error(not_found, &gone.display().to_string()),
            ApplyOperationError::Terminal(_)
        ));
        // A file that is there, outside the graph's pending directory: the real refusal text.
        let graph = dir.join("graph");
        std::fs::create_dir_all(graph.join("pending-uploads")).unwrap();
        let outside = crate::pending_upload_paths::validate_pending_upload_path(
            &graph,
            &present.display().to_string(),
        )
        .unwrap_err();
        assert!(
            matches!(
                classify_pending_read_error(outside.clone(), &present.display().to_string()),
                ApplyOperationError::Terminal(_)
            ),
            "{outside}"
        );
        // A read that failed on I/O while the file is there may clear: retried.
        let io = format!(
            "read {}: {}",
            present.display(),
            std::io::Error::from_raw_os_error(5)
        );
        assert!(matches!(
            classify_pending_read_error(io, &present.display().to_string()),
            ApplyOperationError::RetryableAfterHotCommit(_)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
