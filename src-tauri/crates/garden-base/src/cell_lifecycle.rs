//! Cell-local activity and quiescence authority.
//!
//! A replicated gateway cannot infer graph-cell idleness from the requests one
//! replica happened to proxy. The cell can: every admitted request, upgraded
//! WebSocket, and registered background operation crosses this process. This
//! tracker makes admission and the `Running -> Draining` transition one atomic
//! decision under a single short-held lock.
//!
//! # The idle clock
//!
//! The clock (`last_external_activity`) answers one question: when did someone
//! outside last use this cell? Only external activity moves it: an admitted
//! HTTP/MCP request (and the end of its response), a WebSocket upgrade, and a
//! document edit a peer sends over a socket (`SocketActivity::edit_received`).
//! Everything the cell does for itself (flush timers, projection passes, the
//! ledger fold and its retries, imports, durable jobs, backups, housekeeping)
//! holds a lease that *blocks* a drain while it runs and never moves the clock,
//! so no loop of internal work can keep a cell awake. The only writers of the
//! clock are `touch_external` callers inside this file; there is deliberately no
//! public "touch" method.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard, OnceLock, Weak,
    },
    time::{Duration, Instant},
};
use tokio::sync::Notify;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellPhase {
    Running,
    Draining,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CellActivitySnapshot {
    pub phase: CellPhase,
    pub idle_for: Duration,
    pub in_flight_requests: usize,
    pub open_websockets: usize,
    pub background_jobs: usize,
    pub background_leases: usize,
    /// The configured idle time-to-live; `None` when the cell never idles out.
    pub idle_ttl: Option<Duration>,
    /// Open sockets whose last document edit is inside the idle window (all
    /// sockets that have ever edited when no idle time-to-live is set).
    pub sockets_with_recent_edits: usize,
}

impl CellActivitySnapshot {
    /// Whether the cell considers itself idle: running, an idle time-to-live is
    /// set, nothing in flight or in the background, and no external activity for
    /// at least the idle period. A socket that has carried no edit for that long
    /// does not prevent it (the cell closes such sockets itself).
    pub fn is_idle(&self) -> bool {
        match self.idle_ttl {
            Some(ttl) => {
                self.phase == CellPhase::Running
                    && self.in_flight_requests == 0
                    && self.background_jobs == 0
                    && self.background_leases == 0
                    && self.idle_for >= ttl
            }
            None => false,
        }
    }

    pub fn is_quiescent(&self) -> bool {
        self.in_flight_requests == 0
            && self.open_websockets == 0
            && self.background_jobs == 0
            && self.background_leases == 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmissionClosed;

impl std::fmt::Display for AdmissionClosed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cell is draining")
    }
}

impl std::error::Error for AdmissionClosed {}

struct SocketRecord {
    opened: Instant,
    last_edit: Option<Instant>,
}

struct LifecycleState {
    phase: CellPhase,
    /// Last external activity. Never written by background work.
    last_external_activity: Instant,
    idle_ttl: Option<Duration>,
    next_socket_id: u64,
    sockets: BTreeMap<u64, SocketRecord>,
    in_flight_requests: usize,
    open_websockets: usize,
    background_jobs: BTreeSet<String>,
    background_leases: usize,
}

pub struct CellLifecycle {
    state: Mutex<LifecycleState>,
    changed: Notify,
}

impl Default for CellLifecycle {
    fn default() -> Self {
        Self::new()
    }
}

impl CellLifecycle {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(LifecycleState {
                phase: CellPhase::Running,
                last_external_activity: Instant::now(),
                idle_ttl: None,
                next_socket_id: 0,
                sockets: BTreeMap::new(),
                in_flight_requests: 0,
                open_websockets: 0,
                background_jobs: BTreeSet::new(),
                background_leases: 0,
            }),
            changed: Notify::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, LifecycleState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Set the idle time-to-live (`None`: the cell never idles out and no quiet
    /// socket is closed). Called once at startup, before the API is exposed.
    pub fn set_idle_ttl(&self, idle_ttl: Option<Duration>) {
        self.lock().idle_ttl = idle_ttl;
        self.changed.notify_waiters();
    }

    /// The startup grace: the idle window begins when the cell finishes booting,
    /// not when the process started. Called once, when the bootstrap lease ends.
    pub fn mark_ready(&self) {
        let mut state = self.lock();
        touch_external(&mut state);
        drop(state);
        self.changed.notify_waiters();
    }

    pub fn snapshot(&self) -> CellActivitySnapshot {
        self.snapshot_at(Instant::now())
    }

    fn snapshot_at(&self, now: Instant) -> CellActivitySnapshot {
        let state = self.lock();
        let recent = |record: &SocketRecord| match (record.last_edit, state.idle_ttl) {
            (Some(edit), Some(ttl)) => now.saturating_duration_since(edit) < ttl,
            (Some(_), None) => true,
            (None, _) => false,
        };
        CellActivitySnapshot {
            phase: state.phase,
            idle_for: now.saturating_duration_since(state.last_external_activity),
            in_flight_requests: state.in_flight_requests,
            open_websockets: state.open_websockets,
            background_jobs: state.background_jobs.len(),
            background_leases: state.background_leases,
            idle_ttl: state.idle_ttl,
            sockets_with_recent_edits: state
                .sockets
                .values()
                .filter(|record| recent(*record))
                .count(),
        }
    }

    /// How much longer socket `id` may stay quiet before the idle period ends;
    /// `None` when there is no idle time-to-live or the socket is gone.
    fn socket_quiet_wait(&self, id: u64) -> Option<Duration> {
        let state = self.lock();
        let ttl = state.idle_ttl?;
        let record = state.sockets.get(&id)?;
        let since = record.last_edit.unwrap_or(record.opened);
        Some(ttl.saturating_sub(Instant::now().saturating_duration_since(since)))
    }

    pub fn is_draining(&self) -> bool {
        self.lock().phase == CellPhase::Draining
    }

    /// Admit one non-probe HTTP request. The check and increment share the same
    /// lock as `try_begin_idle_drain`, closing the accept-vs-drain race.
    pub fn admit_request(self: &Arc<Self>) -> Result<RequestLease, AdmissionClosed> {
        let mut state = self.lock();
        if state.phase == CellPhase::Draining {
            return Err(AdmissionClosed);
        }
        state.in_flight_requests += 1;
        touch_external(&mut state);
        drop(state);
        self.changed.notify_waiters();
        Ok(RequestLease {
            lifecycle: Arc::clone(self),
            touch_on_finish: None,
        })
    }

    /// Admit one non-probe HTTP request without moving the idle clock. A bound cell's activity layer uses this, and the
    /// lease layer calls [`CellLifecycle::note_external_request`] once the lease has verified: a request whose lease is
    /// refused is not activity, or retries against a refusing engine would keep it awake for ever.
    pub fn admit_request_deferred(self: &Arc<Self>) -> Result<RequestLease, AdmissionClosed> {
        let mut state = self.lock();
        if state.phase == CellPhase::Draining {
            return Err(AdmissionClosed);
        }
        state.in_flight_requests += 1;
        drop(state);
        self.changed.notify_waiters();
        Ok(RequestLease {
            lifecycle: Arc::clone(self),
            touch_on_finish: Some(Arc::new(AtomicBool::new(false))),
        })
    }

    /// The idle clock moves: an admitted request has passed the lease check (or needs none).
    pub fn note_external_request(&self) {
        let mut state = self.lock();
        touch_external(&mut state);
        drop(state);
        self.changed.notify_waiters();
    }

    /// Acquire the socket lease before returning a WebSocket upgrade response.
    /// The request lease is still held at that point, so there is no uncounted
    /// interval between HTTP admission and the upgraded connection.
    pub fn open_websocket(self: &Arc<Self>) -> Result<WebSocketLease, AdmissionClosed> {
        let mut state = self.lock();
        if state.phase == CellPhase::Draining {
            return Err(AdmissionClosed);
        }
        state.open_websockets += 1;
        touch_external(&mut state);
        let id = state.next_socket_id;
        state.next_socket_id += 1;
        state.sockets.insert(
            id,
            SocketRecord {
                opened: Instant::now(),
                last_edit: None,
            },
        );
        drop(state);
        self.changed.notify_waiters();
        Ok(WebSocketLease {
            lifecycle: Arc::clone(self),
            id,
        })
    }

    /// Hold an anonymous internal-work lease (imports, projection work, or a
    /// periodic durability flush). New work is refused after draining begins.
    pub fn begin_background(
        self: &Arc<Self>,
        _name: &'static str,
    ) -> Result<BackgroundLease, AdmissionClosed> {
        let mut state = self.lock();
        // A signal can fence admission while an already-admitted request or
        // socket is still registering the durable work it owns. Let that
        // child work become visible to quiescence; idle-driven draining cannot
        // reach this branch because it requires both counters to be zero.
        if state.phase == CellPhase::Draining
            && state.in_flight_requests == 0
            && state.open_websockets == 0
        {
            return Err(AdmissionClosed);
        }
        // Internal work: it blocks a drain while it runs and never moves the
        // idle clock, at start or at drop.
        state.background_leases += 1;
        drop(state);
        self.changed.notify_waiters();
        Ok(BackgroundLease {
            lifecycle: Arc::clone(self),
        })
    }

    /// Hold internal housekeeping across the drain boundary without treating
    /// a periodic tick as user activity. Otherwise a 30-second durability
    /// flush would refresh a 15-minute idle TTL forever. Once the lease drops,
    /// an already-expired idle watcher can transition immediately.
    pub fn begin_maintenance(
        self: &Arc<Self>,
        _name: &'static str,
    ) -> Result<BackgroundLease, AdmissionClosed> {
        let mut state = self.lock();
        if state.phase == CellPhase::Draining {
            return Err(AdmissionClosed);
        }
        state.background_leases += 1;
        drop(state);
        self.changed.notify_waiters();
        Ok(BackgroundLease {
            lifecycle: Arc::clone(self),
        })
    }

    /// Register a durable local job by id. A set makes repeated observation of
    /// the same queued/running record idempotent instead of over-counting.
    pub fn job_started(&self, job_id: &str) -> Result<(), AdmissionClosed> {
        let mut state = self.lock();
        if state.phase == CellPhase::Draining
            && state.in_flight_requests == 0
            && state.open_websockets == 0
        {
            return Err(AdmissionClosed);
        }
        // A durable job is internal work: it blocks a drain, never moves the clock.
        state.background_jobs.insert(job_id.to_string());
        drop(state);
        self.changed.notify_waiters();
        Ok(())
    }

    pub fn job_finished(&self, job_id: &str) {
        let mut state = self.lock();
        state.background_jobs.remove(job_id);
        drop(state);
        self.changed.notify_waiters();
    }

    /// Atomically enter `Draining` iff the TTL has elapsed and every counted
    /// activity class is empty.
    pub fn try_begin_idle_drain(&self, now: Instant, idle_ttl: Duration) -> bool {
        let mut state = self.lock();
        if state.phase == CellPhase::Draining
            || state.in_flight_requests != 0
            || state.open_websockets != 0
            || !state.background_jobs.is_empty()
            || state.background_leases != 0
            || now.saturating_duration_since(state.last_external_activity) < idle_ttl
        {
            return false;
        }
        state.phase = CellPhase::Draining;
        drop(state);
        self.changed.notify_waiters();
        true
    }

    /// Signal-driven shutdown does not wait for the idle TTL, but it uses the
    /// same admission fence before waiting for already-admitted work.
    pub fn begin_draining(&self) -> bool {
        let mut state = self.lock();
        if state.phase == CellPhase::Draining {
            return false;
        }
        state.phase = CellPhase::Draining;
        drop(state);
        self.changed.notify_waiters();
        true
    }

    fn next_idle_wait(&self, now: Instant, idle_ttl: Duration) -> Option<Duration> {
        let state = self.lock();
        if state.phase == CellPhase::Draining {
            return Some(Duration::ZERO);
        }
        if state.in_flight_requests != 0
            || state.open_websockets != 0
            || !state.background_jobs.is_empty()
            || state.background_leases != 0
        {
            return None;
        }
        Some(idle_ttl.saturating_sub(now.saturating_duration_since(state.last_external_activity)))
    }

    pub async fn wait_until_idle(self: &Arc<Self>, idle_ttl: Duration) {
        loop {
            // Register before reading state so a change between the snapshot and
            // the await cannot become a lost wakeup. `notified()` alone is lazy;
            // enable the pinned waiter before taking the state snapshot.
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let now = Instant::now();
            match self.next_idle_wait(now, idle_ttl) {
                Some(wait) if wait.is_zero() => {
                    if self.try_begin_idle_drain(now, idle_ttl) || self.is_draining() {
                        return;
                    }
                }
                Some(wait) => {
                    tokio::select! {
                        _ = &mut changed => {}
                        _ = tokio::time::sleep(wait) => {}
                    }
                }
                None => changed.await,
            }
        }
    }

    /// Wait for admitted work to finish after a signal-driven admission fence.
    /// Returns false on timeout so the caller can proceed to a forced final
    /// flush within Kubernetes' termination grace period.
    pub async fn wait_for_quiescence(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.snapshot().is_quiescent() {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            tokio::select! {
                _ = &mut changed => {}
                _ = tokio::time::sleep_until(deadline.into()) => return self.snapshot().is_quiescent(),
            }
        }
    }

    fn request_finished(&self, touch: bool) {
        let mut state = self.lock();
        state.in_flight_requests = state.in_flight_requests.saturating_sub(1);
        if touch {
            touch_external(&mut state);
        }
        drop(state);
        self.changed.notify_waiters();
    }

    fn websocket_finished(&self, id: u64) {
        let mut state = self.lock();
        state.open_websockets = state.open_websockets.saturating_sub(1);
        // Closing is not activity: the socket's own opening and edits already
        // moved the clock, and a quiet socket the cell closes must not postpone
        // the idle exit by a whole period.
        state.sockets.remove(&id);
        drop(state);
        self.changed.notify_waiters();
    }

    fn background_finished(&self) {
        let mut state = self.lock();
        state.background_leases = state.background_leases.saturating_sub(1);
        drop(state);
        self.changed.notify_waiters();
    }
}

#[must_use = "the request remains active until this lease is dropped"]
pub struct RequestLease {
    lifecycle: Arc<CellLifecycle>,
    /// `None`: an ordinary admission, whose end is activity. `Some`: a deferred admission, whose end is activity only
    /// once its lease verified (the flag): a refused request leaves no trace on the idle clock.
    touch_on_finish: Option<Arc<AtomicBool>>,
}

/// Carried in a deferred request's extensions: setting it makes the request's end activity too.
#[derive(Clone)]
pub struct RequestVerified(pub Arc<AtomicBool>);

impl RequestVerified {
    pub fn set(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl RequestLease {
    /// The flag a deferred admission's lease layer sets (through [`CellLifecycle::note_external_request`]'s caller)
    /// when the lease verified; `None` for an ordinary admission.
    pub fn verified_flag(&self) -> Option<Arc<AtomicBool>> {
        self.touch_on_finish.clone()
    }
}

impl Drop for RequestLease {
    fn drop(&mut self) {
        let touch = self
            .touch_on_finish
            .as_ref()
            .is_none_or(|flag| flag.load(Ordering::SeqCst));
        self.lifecycle.request_finished(touch);
    }
}

#[must_use = "the WebSocket remains active until this lease is dropped"]
pub struct WebSocketLease {
    lifecycle: Arc<CellLifecycle>,
    id: u64,
}

impl WebSocketLease {
    /// The handle the socket's serving loop uses to report document edits and to
    /// learn it has been quiet past the idle period.
    pub fn activity(&self) -> SocketActivity {
        SocketActivity {
            lifecycle: Arc::clone(&self.lifecycle),
            id: self.id,
        }
    }
}

impl Drop for WebSocketLease {
    fn drop(&mut self) {
        self.lifecycle.websocket_finished(self.id);
    }
}

/// One socket's view of the idle clock. Only a document edit received from the
/// peer counts; awareness and protocol traffic never do.
#[derive(Clone)]
pub struct SocketActivity {
    lifecycle: Arc<CellLifecycle>,
    id: u64,
}

impl SocketActivity {
    /// The peer sent a document edit. External activity: moves the idle clock and
    /// this socket's own quiet timer.
    pub fn edit_received(&self) {
        let mut state = self.lifecycle.lock();
        touch_external(&mut state);
        if let Some(record) = state.sockets.get_mut(&self.id) {
            record.last_edit = Some(Instant::now());
        }
    }

    /// Resolves once the cell has begun draining (a stop): the socket loop of a cell that
    /// comes and goes then closes the socket so the client reconnects to the graph's next cell.
    pub async fn cell_stopping(&self) {
        loop {
            let changed = self.lifecycle.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.lifecycle.is_draining() {
                return;
            }
            changed.await;
        }
    }

    /// Resolves when this socket has carried no document edit for the idle period
    /// (counted from its opening when it never edited). Pends forever when no idle
    /// time-to-live is set. Cancel-safe: every call recomputes from the state.
    pub async fn quiet_past_idle_period(&self) {
        loop {
            match self.lifecycle.socket_quiet_wait(self.id) {
                None => return std::future::pending::<()>().await,
                Some(wait) if wait.is_zero() => return,
                Some(wait) => tokio::time::sleep(wait).await,
            }
        }
    }
}

/// The one place the idle clock is written. Callers are the external-activity
/// paths in this file only.
fn touch_external(state: &mut LifecycleState) {
    state.last_external_activity = Instant::now();
}

#[must_use = "background work remains active until this lease is dropped"]
pub struct BackgroundLease {
    lifecycle: Arc<CellLifecycle>,
}

impl Drop for BackgroundLease {
    fn drop(&mut self) {
        self.lifecycle.background_finished();
    }
}

fn process_slot() -> &'static Mutex<Weak<CellLifecycle>> {
    static PROCESS: OnceLock<Mutex<Weak<CellLifecycle>>> = OnceLock::new();
    PROCESS.get_or_init(|| Mutex::new(Weak::new()))
}

pub fn install_process_lifecycle(lifecycle: &Arc<CellLifecycle>) {
    *process_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::downgrade(lifecycle);
}

pub fn process_lifecycle() -> Option<Arc<CellLifecycle>> {
    process_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .upgrade()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_admission_and_idle_drain_are_atomic() {
        let lifecycle = Arc::new(CellLifecycle::new());
        let request = lifecycle.admit_request().expect("running accepts request");
        assert!(!lifecycle.try_begin_idle_drain(
            Instant::now() + Duration::from_secs(60),
            Duration::from_secs(30)
        ));
        drop(request);
        assert!(lifecycle.try_begin_idle_drain(
            Instant::now() + Duration::from_secs(31),
            Duration::from_secs(30)
        ));
        assert_eq!(lifecycle.snapshot().phase, CellPhase::Draining);
        assert!(lifecycle.admit_request().is_err());
    }

    #[test]
    fn websocket_holds_activity_through_an_otherwise_idle_window() {
        let lifecycle = Arc::new(CellLifecycle::new());
        let socket = lifecycle.open_websocket().expect("socket opens");
        assert!(!lifecycle.try_begin_idle_drain(
            Instant::now() + Duration::from_secs(600),
            Duration::from_secs(30)
        ));
        drop(socket);
        assert_eq!(lifecycle.snapshot().open_websockets, 0);
        assert!(lifecycle.try_begin_idle_drain(
            Instant::now() + Duration::from_secs(31),
            Duration::from_secs(30)
        ));
    }

    #[test]
    fn job_ids_are_idempotent_and_block_drain_until_finished() {
        let lifecycle = CellLifecycle::new();
        lifecycle.job_started("job-1").unwrap();
        lifecycle.job_started("job-1").unwrap();
        assert_eq!(lifecycle.snapshot().background_jobs, 1);
        assert!(!lifecycle.try_begin_idle_drain(
            Instant::now() + Duration::from_secs(600),
            Duration::from_secs(30)
        ));
        lifecycle.job_finished("job-1");
        assert_eq!(lifecycle.snapshot().background_jobs, 0);
    }

    #[tokio::test]
    async fn signal_drain_waits_for_existing_work_and_refuses_new_work() {
        let lifecycle = Arc::new(CellLifecycle::new());
        let background = lifecycle.begin_background("test").unwrap();
        assert!(lifecycle.begin_draining());
        assert!(lifecycle.admit_request().is_err());
        assert!(
            !lifecycle
                .wait_for_quiescence(Duration::from_millis(5))
                .await
        );
        drop(background);
        assert!(
            lifecycle
                .wait_for_quiescence(Duration::from_millis(50))
                .await
        );
    }

    #[test]
    fn signal_drain_allows_socket_owned_work_to_register_before_close() {
        let lifecycle = Arc::new(CellLifecycle::new());
        let socket = lifecycle.open_websocket().unwrap();
        assert!(lifecycle.begin_draining());

        let projection = lifecycle
            .begin_background("projection-flush")
            .expect("an admitted socket may publish its child work");
        lifecycle
            .job_started("socket-job")
            .expect("an admitted socket may publish its child job");

        drop(socket);
        assert!(lifecycle.begin_background("late-work").is_err());
        assert!(lifecycle.job_started("late-job").is_err());
        drop(projection);
        lifecycle.job_finished("socket-job");
        assert!(lifecycle.snapshot().is_quiescent());
    }

    #[test]
    fn maintenance_blocks_a_drain_but_does_not_extend_the_idle_window() {
        let lifecycle = Arc::new(CellLifecycle::new());
        let maintenance = lifecycle.begin_maintenance("test-maintenance").unwrap();
        assert!(!lifecycle.try_begin_idle_drain(
            Instant::now() + Duration::from_secs(60),
            Duration::from_secs(30)
        ));
        drop(maintenance);
        assert!(lifecycle.try_begin_idle_drain(
            Instant::now() + Duration::from_secs(60),
            Duration::from_secs(30)
        ));
    }

    const WINDOW: Duration = Duration::from_millis(200);
    const HALF: Duration = Duration::from_millis(120);

    #[test]
    fn background_leases_and_jobs_never_move_the_idle_clock() {
        let lifecycle = Arc::new(CellLifecycle::new());
        std::thread::sleep(HALF);
        // Each of these used to restart the window when it started or ended.
        drop(lifecycle.begin_background("projection-flush").unwrap());
        drop(lifecycle.begin_maintenance("durable-flush").unwrap());
        lifecycle.job_started("job-1").unwrap();
        lifecycle.job_finished("job-1");
        std::thread::sleep(HALF);
        assert!(
            lifecycle.try_begin_idle_drain(Instant::now(), WINDOW),
            "internal work restarted the idle window: {:?}",
            lifecycle.snapshot()
        );
    }

    #[test]
    fn external_requests_move_the_idle_clock() {
        let lifecycle = Arc::new(CellLifecycle::new());
        std::thread::sleep(HALF);
        drop(lifecycle.admit_request().unwrap());
        std::thread::sleep(HALF);
        assert!(!lifecycle.try_begin_idle_drain(Instant::now(), WINDOW));
        std::thread::sleep(HALF);
        assert!(lifecycle.try_begin_idle_drain(Instant::now(), WINDOW));
    }

    #[test]
    fn a_deferred_admission_does_not_move_the_idle_clock_until_it_is_noted() {
        // a lease-refused request is admitted (it counts as in flight) but is not activity
        let lifecycle = Arc::new(CellLifecycle::new());
        std::thread::sleep(HALF);
        drop(lifecycle.admit_request_deferred().unwrap());
        std::thread::sleep(HALF);
        assert!(
            lifecycle.try_begin_idle_drain(Instant::now(), WINDOW),
            "a refused request moved the idle clock: {:?}",
            lifecycle.snapshot()
        );
        // once the lease has verified, it is activity
        let lifecycle = Arc::new(CellLifecycle::new());
        std::thread::sleep(HALF);
        let request = lifecycle.admit_request_deferred().unwrap();
        lifecycle.note_external_request();
        drop(request);
        std::thread::sleep(HALF);
        assert!(!lifecycle.try_begin_idle_drain(Instant::now(), WINDOW));
    }

    #[test]
    fn mark_ready_starts_the_window_at_the_end_of_boot() {
        let lifecycle = Arc::new(CellLifecycle::new());
        let boot = lifecycle.begin_background("headless-bootstrap").unwrap();
        std::thread::sleep(WINDOW + HALF);
        lifecycle.mark_ready();
        drop(boot);
        assert!(!lifecycle.try_begin_idle_drain(Instant::now(), WINDOW));
        std::thread::sleep(WINDOW);
        assert!(lifecycle.try_begin_idle_drain(Instant::now(), WINDOW));
    }

    #[test]
    fn closing_a_socket_is_not_activity_but_its_edits_are() {
        let lifecycle = Arc::new(CellLifecycle::new());
        lifecycle.set_idle_ttl(Some(WINDOW));
        let socket = lifecycle.open_websocket().unwrap();
        let activity = socket.activity();
        std::thread::sleep(HALF);
        activity.edit_received();
        assert_eq!(lifecycle.snapshot().sockets_with_recent_edits, 1);
        std::thread::sleep(HALF);
        // 240 ms after opening, 120 ms after the edit (the edit moved the clock).
        drop(socket);
        assert_eq!(lifecycle.snapshot().open_websockets, 0);
        assert_eq!(lifecycle.snapshot().sockets_with_recent_edits, 0);
        assert!(!lifecycle.try_begin_idle_drain(Instant::now(), WINDOW));
        std::thread::sleep(HALF);
        // 240 ms after the edit: closing the socket did not restart the window.
        assert!(lifecycle.try_begin_idle_drain(Instant::now(), WINDOW));
    }

    #[test]
    fn the_snapshot_says_when_the_cell_considers_itself_idle() {
        let lifecycle = Arc::new(CellLifecycle::new());
        assert!(!lifecycle.snapshot().is_idle(), "no idle TTL: never idle");
        lifecycle.set_idle_ttl(Some(WINDOW));
        assert!(!lifecycle.snapshot().is_idle(), "inside the window");
        std::thread::sleep(WINDOW + HALF);
        assert!(lifecycle.snapshot().is_idle());
        let lease = lifecycle.begin_maintenance("flush").unwrap();
        assert!(!lifecycle.snapshot().is_idle(), "background work in flight");
        drop(lease);
        assert!(
            lifecycle.snapshot().is_idle(),
            "the lease did not restart it"
        );
        let request = lifecycle.admit_request().unwrap();
        assert!(!lifecycle.snapshot().is_idle(), "a request in flight");
        drop(request);
        assert!(
            !lifecycle.snapshot().is_idle(),
            "the request moved the clock"
        );
    }

    #[tokio::test]
    async fn a_socket_quiet_for_the_idle_period_is_reported_and_edits_extend_it() {
        let lifecycle = Arc::new(CellLifecycle::new());
        lifecycle.set_idle_ttl(Some(WINDOW));
        let socket = lifecycle.open_websocket().unwrap();
        let activity = socket.activity();
        let started = Instant::now();
        tokio::time::sleep(HALF).await;
        activity.edit_received();
        tokio::time::timeout(Duration::from_secs(5), activity.quiet_past_idle_period())
            .await
            .expect("a quiet socket resolves");
        assert!(
            started.elapsed() >= HALF + WINDOW - Duration::from_millis(20),
            "the edit did not extend the quiet period: {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn a_socket_never_goes_quiet_without_an_idle_ttl() {
        let lifecycle = Arc::new(CellLifecycle::new());
        let socket = lifecycle.open_websocket().unwrap();
        let activity = socket.activity();
        let quiet = tokio::time::timeout(WINDOW * 3, activity.quiet_past_idle_period()).await;
        assert!(quiet.is_err(), "with no idle TTL nothing is ever quiet");
    }

    #[tokio::test]
    async fn background_churn_does_not_postpone_the_idle_exit() {
        let lifecycle = Arc::new(CellLifecycle::new());
        let churn = {
            let lifecycle = Arc::clone(&lifecycle);
            tokio::spawn(async move {
                // A retrying loop: a short lease every 40 ms, for as long as the cell lets it.
                loop {
                    if let Ok(lease) = lifecycle.begin_background("ledger-fold-retry") {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        drop(lease);
                    }
                    tokio::time::sleep(Duration::from_millis(30)).await;
                }
            })
        };
        let started = Instant::now();
        tokio::time::timeout(Duration::from_secs(5), lifecycle.wait_until_idle(WINDOW))
            .await
            .expect("the cell idles out despite the churn");
        churn.abort();
        assert!(
            started.elapsed() < WINDOW * 3,
            "the churn postponed the exit: {:?}",
            started.elapsed()
        );
        assert!(lifecycle.is_draining());
    }
}
