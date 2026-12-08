//! What a supervisor can learn about a cell that comes and goes (cloud-4: the graph's Durable
//! Object starts a gardend on demand and stops it when idle).
//!
//! One process-wide record of the cell's life: the phase it is in (starting, hydrate, replay,
//! setup, ready, stopping), when it entered each, the progress of hydrate and replay while they
//! run, and the background re-projection of the documents a replay changed. `/health` reads it.
//!
//! **Process up is not ready.** On the object plane gardend binds its API port before hydrate
//! ([`serve_boot_status`]) and answers `GET /health` from that moment with `503` and
//! `{"status": "starting", "ready": false, "cell": {...}}` (every other route `503
//! cell_starting`), so a supervisor can tell a process that is up and working through a large
//! graph from one that is not up at all. The listening socket is then handed to the API server
//! itself ([`take_prebound_listener`]): connections that arrive in between wait in the kernel's
//! backlog, none is refused. `ready` becomes true only once hydrate and replay are done and the
//! engine serves ([`mark_ready`]).
//!
//! Nothing here runs unless gardend [`arm`]s it (the object plane): the desktop app, `gardend
//! serve` and a cell on the snapshot plane never bind early and their `/health` is unchanged.

use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Where a cell is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum CellPhase {
    /// The process is up; the plane is chosen; nothing is hydrated yet.
    Starting = 0,
    /// Fetching and verifying the newest checkpoint onto the empty disk.
    Hydrate = 1,
    /// Applying the journal above that checkpoint.
    Replay = 2,
    /// The engine is starting on the replayed profile (recovered work, the API, the scheduler).
    Setup = 3,
    /// Serving.
    Ready = 4,
    /// The stop sequence runs: no new work is admitted.
    Stopping = 5,
}

impl CellPhase {
    pub fn name(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Hydrate => "hydrate",
            Self::Replay => "replay",
            Self::Setup => "setup",
            Self::Ready => "ready",
            Self::Stopping => "stopping",
        }
    }

    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Hydrate,
            2 => Self::Replay,
            3 => Self::Setup,
            4 => Self::Ready,
            5 => Self::Stopping,
            _ => Self::Starting,
        }
    }
}

/// Replay's progress, as it reports it after each batch.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ReplayProgress {
    pub(crate) batches: u64,
    pub(crate) records: u64,
    pub(crate) bytes: u64,
    pub(crate) applied_through: u64,
    pub(crate) head: u64,
}

/// How long each boot phase took, in milliseconds (`None` for a phase not reached).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BootTimings {
    pub hydrate_ms: Option<u64>,
    pub replay_ms: Option<u64>,
    pub setup_ms: Option<u64>,
    /// From the process's first boot step to ready.
    pub ready_ms: Option<u64>,
}

struct Status {
    armed: AtomicBool,
    phase: AtomicU8,
    /// Wall-clock milliseconds at which each phase was entered (0: not yet), by phase.
    entered_ms: [AtomicU64; 6],
    hydrate_units: AtomicU64,
    hydrate_units_done: AtomicU64,
    hydrate_bytes: AtomicU64,
    hydrate_bytes_done: AtomicU64,
    replay_batches: AtomicU64,
    replay_records: AtomicU64,
    replay_bytes: AtomicU64,
    replay_applied_through: AtomicU64,
    replay_head: AtomicU64,
    projection_total: AtomicU64,
    projection_done: AtomicU64,
    stop_reason: Mutex<Option<String>>,
    /// The listening socket bound before hydrate, until the API server takes it.
    prebound: Mutex<Option<TcpListener>>,
    /// Stops the boot-status server; resolved when it has stopped accepting.
    #[cfg(not(feature = "desktop"))]
    boot_server: Mutex<Option<BootServer>>,
}

#[cfg(not(feature = "desktop"))]
struct BootServer {
    stop: tokio::sync::oneshot::Sender<()>,
    done: tokio::task::JoinHandle<()>,
}

#[allow(clippy::declare_interior_mutable_const)]
const ZERO: AtomicU64 = AtomicU64::new(0);

static STATUS: Status = Status {
    armed: AtomicBool::new(false),
    phase: AtomicU8::new(0),
    entered_ms: [ZERO; 6],
    hydrate_units: AtomicU64::new(0),
    hydrate_units_done: AtomicU64::new(0),
    hydrate_bytes: AtomicU64::new(0),
    hydrate_bytes_done: AtomicU64::new(0),
    replay_batches: AtomicU64::new(0),
    replay_records: AtomicU64::new(0),
    replay_bytes: AtomicU64::new(0),
    replay_applied_through: AtomicU64::new(0),
    replay_head: AtomicU64::new(0),
    projection_total: AtomicU64::new(0),
    projection_done: AtomicU64::new(0),
    stop_reason: Mutex::new(None),
    prebound: Mutex::new(None),
    #[cfg(not(feature = "desktop"))]
    boot_server: Mutex::new(None),
};

fn wall_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// This process is a cell that comes and goes (the object plane): report its life on
/// `/health`. Called once, by gardend, before hydrate.
pub fn arm() {
    STATUS.armed.store(true, Ordering::Release);
    enter(CellPhase::Starting);
}

/// Whether [`arm`] was called.
pub fn armed() -> bool {
    STATUS.armed.load(Ordering::Acquire)
}

/// The phase the cell is in now.
pub fn phase() -> CellPhase {
    CellPhase::from_u8(STATUS.phase.load(Ordering::Acquire))
}

/// Enter `phase` (never goes back: a later phase wins).
pub fn enter(phase: CellPhase) {
    let index = phase as usize;
    STATUS.entered_ms[index]
        .compare_exchange(0, wall_ms().max(1), Ordering::AcqRel, Ordering::Acquire)
        .ok();
    STATUS.phase.fetch_max(phase as u8, Ordering::AcqRel);
}

/// The engine serves: hydrate and replay are done and the API answers.
pub fn mark_ready() {
    enter(CellPhase::Ready);
}

/// Whether the cell is ready (and not yet stopping).
pub fn is_ready() -> bool {
    phase() == CellPhase::Ready
}

/// The stop sequence has begun, for `reason` (`signal`, `idle`, ...).
pub fn mark_stopping(reason: &str) {
    lock(&STATUS.stop_reason).get_or_insert_with(|| reason.to_string());
    enter(CellPhase::Stopping);
}

pub(crate) fn hydrate_total(units: u64, bytes: u64) {
    STATUS.hydrate_units.store(units, Ordering::Release);
    STATUS.hydrate_bytes.store(bytes, Ordering::Release);
    STATUS.hydrate_units_done.store(0, Ordering::Release);
    STATUS.hydrate_bytes_done.store(0, Ordering::Release);
}

pub(crate) fn hydrate_unit_done(bytes: u64) {
    STATUS.hydrate_units_done.fetch_add(1, Ordering::AcqRel);
    STATUS.hydrate_bytes_done.fetch_add(bytes, Ordering::AcqRel);
}

pub(crate) fn replay_progress(progress: ReplayProgress) {
    STATUS
        .replay_batches
        .store(progress.batches, Ordering::Release);
    STATUS
        .replay_records
        .store(progress.records, Ordering::Release);
    STATUS.replay_bytes.store(progress.bytes, Ordering::Release);
    STATUS
        .replay_applied_through
        .store(progress.applied_through, Ordering::Release);
    STATUS.replay_head.store(progress.head, Ordering::Release);
}

/// The background re-projection of replayed documents: `total` to do.
pub(crate) fn projection_total(total: u64) {
    STATUS.projection_total.store(total, Ordering::Release);
    STATUS.projection_done.store(0, Ordering::Release);
}

pub(crate) fn projection_one_done() {
    STATUS.projection_done.fetch_add(1, Ordering::AcqRel);
}

fn entered(phase: CellPhase) -> Option<u64> {
    match STATUS.entered_ms[phase as usize].load(Ordering::Acquire) {
        0 => None,
        ms => Some(ms),
    }
}

/// How long each boot phase took, from the phase entry times.
pub fn timings() -> BootTimings {
    let start = entered(CellPhase::Starting);
    let hydrate = entered(CellPhase::Hydrate);
    let replay = entered(CellPhase::Replay);
    let setup = entered(CellPhase::Setup);
    let ready = entered(CellPhase::Ready);
    let span = |from: Option<u64>, to: Option<u64>| match (from, to) {
        (Some(from), Some(to)) => Some(to.saturating_sub(from)),
        _ => None,
    };
    BootTimings {
        hydrate_ms: span(hydrate, replay),
        replay_ms: span(replay, setup),
        setup_ms: span(setup, ready),
        ready_ms: span(start, ready),
    }
}

/// The `cell` object `/health` carries on an armed cell, without the plane's own part (the
/// journal and the checkpoints: `durable_plane::cell::health_json` adds them).
pub(crate) fn boot_json() -> serde_json::Value {
    let load = |atomic: &AtomicU64| atomic.load(Ordering::Acquire);
    let phase = phase();
    let timings = timings();
    let pending = load(&STATUS.projection_total).saturating_sub(load(&STATUS.projection_done));
    serde_json::json!({
        "phase": phase.name(),
        "ready": phase == CellPhase::Ready,
        "stopping": phase == CellPhase::Stopping,
        "stopReason": lock(&STATUS.stop_reason).clone(),
        "boot": {
            "startedAtMs": entered(CellPhase::Starting),
            "readyAtMs": entered(CellPhase::Ready),
            "hydrateMs": timings.hydrate_ms,
            "replayMs": timings.replay_ms,
            "setupMs": timings.setup_ms,
            "readyMs": timings.ready_ms,
            "hydrate": {
                "units": load(&STATUS.hydrate_units),
                "unitsDone": load(&STATUS.hydrate_units_done),
                "bytes": load(&STATUS.hydrate_bytes),
                "bytesDone": load(&STATUS.hydrate_bytes_done),
            },
            "replay": {
                "batches": load(&STATUS.replay_batches),
                "records": load(&STATUS.replay_records),
                "bytes": load(&STATUS.replay_bytes),
                "appliedThrough": load(&STATUS.replay_applied_through),
                "head": load(&STATUS.replay_head),
            },
        },
        "projection": {
            "total": load(&STATUS.projection_total),
            "done": load(&STATUS.projection_done),
            "pending": pending,
        },
    })
}

// ------------------------------------------------------------ the early listener

/// Bind the API's address now (`GARDEN_LOOPBACK_HOST`, `GARDEN_LOOPBACK_PORT`, as the API server
/// reads them) and answer `/health` on it with the boot status until the API server takes the
/// socket over. Needs the tokio runtime. Returns the bound address.
#[cfg(not(feature = "desktop"))]
pub fn serve_boot_status() -> Result<SocketAddr, String> {
    let host: std::net::IpAddr = match std::env::var("GARDEN_LOOPBACK_HOST") {
        Ok(host) if !host.trim().is_empty() => host
            .trim()
            .parse()
            .map_err(|error| format!("parse GARDEN_LOOPBACK_HOST: {error}"))?,
        _ => std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
    };
    let port: u16 = match std::env::var("GARDEN_LOOPBACK_PORT") {
        Ok(port) if !port.trim().is_empty() => port
            .trim()
            .parse()
            .map_err(|error| format!("parse GARDEN_LOOPBACK_PORT: {error}"))?,
        _ => 0,
    };
    let listener = TcpListener::bind(SocketAddr::new(host, port))
        .map_err(|error| format!("bind the API address before boot: {error}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|error| format!("configure the API socket: {error}"))?;
    let address = listener
        .local_addr()
        .map_err(|error| format!("read the API address: {error}"))?;
    let accepting = listener
        .try_clone()
        .map_err(|error| format!("share the API socket with the boot server: {error}"))?;
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let done = crate::app_runtime::async_runtime::spawn(async move {
        let listener = match tokio::net::TcpListener::from_std(accepting) {
            Ok(listener) => listener,
            Err(error) => {
                log::error!("boot status server: {error}");
                return;
            }
        };
        let router = axum::Router::new()
            .route("/health", axum::routing::get(boot_health))
            .fallback(boot_refuse);
        let served = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = stopped.await;
            })
            .await;
        if let Err(error) = served {
            log::warn!("boot status server stopped: {error}");
        }
    });
    *lock(&STATUS.prebound) = Some(listener);
    *lock(&STATUS.boot_server) = Some(BootServer { stop, done });
    Ok(address)
}

#[cfg(not(feature = "desktop"))]
async fn boot_health() -> axum::response::Response {
    use axum::response::IntoResponse;
    let mut cell = boot_json();
    crate::durable_plane::cell::add_plane_json(&mut cell, None);
    (
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        axum::Json(serde_json::json!({
            "status": "starting",
            "ready": false,
            "cell": cell,
        })),
    )
        .into_response()
}

#[cfg(not(feature = "desktop"))]
async fn boot_refuse() -> axum::response::Response {
    use axum::response::IntoResponse;
    let mut response = (
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        axum::Json(serde_json::json!({
            "error": "cell_starting",
            "detail": format!(
                "the graph cell is starting ({}); retry shortly",
                phase().name()
            ),
        })),
    )
        .into_response();
    response.headers_mut().insert(
        axum::http::header::RETRY_AFTER,
        axum::http::HeaderValue::from_static("1"),
    );
    response
}

/// The socket [`serve_boot_status`] bound, for the API server to serve on (once).
pub(crate) fn take_prebound_listener() -> Option<TcpListener> {
    lock(&STATUS.prebound).take()
}

/// Stop the boot-status server and wait (at most two seconds) until it has stopped accepting,
/// so every connection from then on reaches the API server. Its in-flight answers finish.
#[cfg(not(feature = "desktop"))]
pub(crate) async fn stop_boot_server() {
    let server = lock(&STATUS.boot_server).take();
    if let Some(server) = server {
        let _ = server.stop.send(());
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), server.done).await;
    }
}

#[cfg(feature = "desktop")]
pub(crate) async fn stop_boot_server() {}
