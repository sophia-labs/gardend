//! Cell-local activity and quiescence authority.
//!
//! A replicated gateway cannot infer graph-cell idleness from the requests one
//! replica happened to proxy. The cell can: every admitted request, upgraded
//! WebSocket, and registered background operation crosses this process. This
//! tracker makes admission and the `Running -> Draining` transition one atomic
//! decision under a single short-held lock.
//!
//! The state machine itself is `cell_lifecycle_core::LifecycleCore`, a plain
//! value over an injected clock (and the subject of the Kani proofs). This file
//! is its shell: the lock, the clock (`Instant`, read under the lock), and the
//! wakeups.
//!
//! # The idle clock
//!
//! The clock (`last_external_activity`) answers one question: when did someone
//! outside last use this cell? Only external activity moves it: an admitted
//! HTTP/MCP request (and the end of its response), a WebSocket upgrade, and a
//! document edit a peer sends over a socket (`SocketActivity::edit_received`).
//! A request its client marks `x-sophia-activity: background` (a poll, a
//! mirror's re-read) is served and counted in flight, but never moves it.
//! Everything the cell does for itself (flush timers, projection passes, the
//! ledger fold and its retries, imports, durable jobs, backups, housekeeping)
//! holds a lease that *blocks* a drain while it runs and never moves the clock,
//! so no loop of internal work can keep a cell awake. The only writer of the
//! clock is the core's `touch_external`, called from its external-activity
//! methods; there is deliberately no public "touch" method.

use std::{
    collections::BTreeSet,
    ops::{Deref, DerefMut},
    sync::{Arc, Mutex, MutexGuard, OnceLock, Weak},
    time::{Duration, Instant},
};
use tokio::sync::Notify;

use crate::cell_lifecycle_core::{nanos, LifecycleCore};
pub use crate::cell_lifecycle_core::{
    AdmissionClosed, CellActivitySnapshot, CellPhase, DrainCause, RequestActivity,
};

/// The request header a client marks machine traffic with (`background`), as the door passes it
/// on (`RequestActivity::from_mark` reads it as the door does).
pub(crate) const ACTIVITY_HEADER: &str = "x-sophia-activity";

pub struct CellLifecycle {
    /// Zero on the core's clock.
    origin: Instant,
    state: Mutex<State>,
    changed: Notify,
}

/// What the lock guards: the core, and the ids of the durable jobs it counts (a set, so
/// observing the same queued or running record again does not count it twice).
struct State {
    core: LifecycleCore,
    job_ids: BTreeSet<String>,
}

impl Deref for State {
    type Target = LifecycleCore;
    fn deref(&self) -> &LifecycleCore {
        &self.core
    }
}

impl DerefMut for State {
    fn deref_mut(&mut self) -> &mut LifecycleCore {
        &mut self.core
    }
}

impl Default for CellLifecycle {
    fn default() -> Self {
        Self::new()
    }
}

impl CellLifecycle {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
            state: Mutex::new(State {
                core: LifecycleCore::new(0),
                job_ids: BTreeSet::new(),
            }),
            changed: Notify::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// `instant` on the core's clock: nanoseconds since `origin` (an earlier
    /// instant reads as zero, as `saturating_duration_since` would).
    fn clock(&self, instant: Instant) -> u64 {
        nanos(instant.saturating_duration_since(self.origin))
    }

    /// The core's clock now. Read under the lock, so the clock's writes are
    /// ordered as the lock orders them.
    fn now(&self) -> u64 {
        self.clock(Instant::now())
    }

    /// Set the idle time-to-live (`None`: the cell never idles out and no quiet
    /// socket is closed). Called once at startup, before the API is exposed.
    pub fn set_idle_ttl(&self, idle_ttl: Option<Duration>) {
        self.lock().set_idle_ttl(idle_ttl.map(nanos));
        self.changed.notify_waiters();
    }

    /// The startup grace: the idle window begins when the cell finishes booting,
    /// not when the process started. Called once, when the bootstrap lease ends.
    pub fn mark_ready(&self) {
        let mut state = self.lock();
        let now = self.now();
        state.mark_ready(now);
        drop(state);
        self.changed.notify_waiters();
    }

    pub fn snapshot(&self) -> CellActivitySnapshot {
        let state = self.lock();
        state.snapshot_at(self.now())
    }

    /// How much longer socket `id` may stay quiet before the idle period ends;
    /// `None` when there is no idle time-to-live or the socket is gone.
    fn socket_quiet_wait(&self, id: u64) -> Option<Duration> {
        let state = self.lock();
        state
            .socket_quiet_wait(id, self.now())
            .map(Duration::from_nanos)
    }

    pub fn is_draining(&self) -> bool {
        self.lock().is_draining()
    }

    /// Why the cell is draining; `None` while it runs.
    pub fn drain_cause(&self) -> Option<DrainCause> {
        self.lock().drain_cause()
    }

    /// Admit one non-probe HTTP request (external activity). The check and
    /// increment share the same lock as `try_begin_idle_drain`, closing the
    /// accept-vs-drain race.
    pub fn admit_request(self: &Arc<Self>) -> Result<RequestLease, AdmissionClosed> {
        self.admit(RequestActivity::External)
    }

    /// Admit one non-probe HTTP request as `activity`: a background request is
    /// counted in flight like any other and never moves the idle clock.
    pub fn admit(
        self: &Arc<Self>,
        activity: RequestActivity,
    ) -> Result<RequestLease, AdmissionClosed> {
        let mut state = self.lock();
        let now = self.now();
        state.admit_request(now, activity)?;
        drop(state);
        self.changed.notify_waiters();
        Ok(RequestLease {
            lifecycle: Arc::clone(self),
            activity,
        })
    }

    /// Acquire the socket lease before returning a WebSocket upgrade response.
    /// The request lease is still held at that point, so there is no uncounted
    /// interval between HTTP admission and the upgraded connection.
    pub fn open_websocket(self: &Arc<Self>) -> Result<WebSocketLease, AdmissionClosed> {
        let mut state = self.lock();
        let now = self.now();
        let id = state.open_websocket(now)?;
        drop(state);
        self.changed.notify_waiters();
        Ok(WebSocketLease {
            lifecycle: Arc::clone(self),
            id,
        })
    }

    /// Hold an anonymous internal-work lease (imports, projection work, or a
    /// periodic durability flush). New work is refused after draining begins,
    /// except work an admitted request or socket still registers (see the core).
    pub fn begin_background(
        self: &Arc<Self>,
        _name: &'static str,
    ) -> Result<BackgroundLease, AdmissionClosed> {
        self.lock().begin_background()?;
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
        self.lock().begin_maintenance()?;
        self.changed.notify_waiters();
        Ok(BackgroundLease {
            lifecycle: Arc::clone(self),
        })
    }

    /// Register a durable local job by id. A set makes repeated observation of
    /// the same queued/running record idempotent instead of over-counting.
    pub fn job_started(&self, job_id: &str) -> Result<(), AdmissionClosed> {
        let mut state = self.lock();
        state.admit_job()?;
        if state.job_ids.insert(job_id.to_string()) {
            state.job_registered();
        }
        drop(state);
        self.changed.notify_waiters();
        Ok(())
    }

    pub fn job_finished(&self, job_id: &str) {
        let mut state = self.lock();
        if state.job_ids.remove(job_id) {
            state.job_finished();
        }
        drop(state);
        self.changed.notify_waiters();
    }

    /// Atomically enter `Draining` (cause `Idle`) iff the TTL has elapsed with no
    /// request, background lease or job in flight. A socket still open has been
    /// quiet for the whole period; the drain closes it (4408).
    pub fn try_begin_idle_drain(&self, now: Instant, idle_ttl: Duration) -> bool {
        let began = self
            .lock()
            .try_begin_idle_drain(self.clock(now), nanos(idle_ttl));
        if began {
            self.changed.notify_waiters();
        }
        began
    }

    /// Signal-driven shutdown does not wait for the idle TTL, but it uses the
    /// same admission fence before waiting for already-admitted work.
    pub fn begin_draining(&self) -> bool {
        let began = self.lock().begin_draining();
        if began {
            self.changed.notify_waiters();
        }
        began
    }

    fn next_idle_wait(&self, now: Instant, idle_ttl: Duration) -> Option<Duration> {
        self.lock()
            .next_idle_wait(self.clock(now), nanos(idle_ttl))
            .map(Duration::from_nanos)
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

    fn request_finished(&self, activity: RequestActivity) {
        let mut state = self.lock();
        let now = self.now();
        state.request_finished(now, activity);
        drop(state);
        self.changed.notify_waiters();
    }

    fn websocket_finished(&self, id: u64) {
        self.lock().websocket_finished(id);
        self.changed.notify_waiters();
    }

    fn background_finished(&self) {
        self.lock().background_finished();
        self.changed.notify_waiters();
    }
}

#[must_use = "the request remains active until this lease is dropped"]
pub struct RequestLease {
    lifecycle: Arc<CellLifecycle>,
    activity: RequestActivity,
}

impl Drop for RequestLease {
    fn drop(&mut self) {
        self.lifecycle.request_finished(self.activity);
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
        let now = self.lifecycle.now();
        state.edit_received(self.id, now);
    }

    /// Resolves once the cell has begun draining, with why. An idle drain: the socket
    /// has been quiet for the idle period, and its loop closes it with 4408 (do not
    /// reconnect until the person acts). A stop: the socket loop of a cell that comes and
    /// goes closes it so the client reconnects to the graph's next cell.
    pub async fn cell_stopping(&self) -> DrainCause {
        loop {
            let changed = self.lifecycle.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(cause) = self.lifecycle.drain_cause() {
                return cause;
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

pub(crate) fn install_process_lifecycle(lifecycle: &Arc<CellLifecycle>) {
    *process_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::downgrade(lifecycle);
}

pub(crate) fn process_lifecycle() -> Option<Arc<CellLifecycle>> {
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

    /// A socket's opening is activity: no idle drain for a whole period after it. Once it
    /// has been quiet for the period it does not hold the cell (see
    /// `a_quiet_open_socket_does_not_hold_the_idle_drain`).
    #[test]
    fn a_socket_opening_is_activity_for_a_whole_idle_period() {
        let lifecycle = Arc::new(CellLifecycle::new());
        let socket = lifecycle.open_websocket().expect("socket opens");
        assert!(!lifecycle.try_begin_idle_drain(
            Instant::now() + Duration::from_secs(29),
            Duration::from_secs(30)
        ));
        assert_eq!(lifecycle.snapshot().open_websockets, 1);
        assert!(lifecycle.try_begin_idle_drain(
            Instant::now() + Duration::from_secs(31),
            Duration::from_secs(30)
        ));
        assert_eq!(lifecycle.drain_cause(), Some(DrainCause::Idle));
        drop(socket);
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

    /// What the cell reports as idle is what its own idle exit does (the Kani harness
    /// `the_idle_report_implies_an_idle_drain` found where they differed): a socket open that has
    /// carried no edit for the idle period does not hold the cell, as the door's idle sleep does not
    /// wait for it either.
    #[test]
    fn a_quiet_open_socket_does_not_hold_the_idle_drain() {
        let lifecycle = Arc::new(CellLifecycle::new());
        lifecycle.set_idle_ttl(Some(WINDOW));
        let socket = lifecycle.open_websocket().unwrap();
        std::thread::sleep(WINDOW + HALF);
        let snapshot = lifecycle.snapshot();
        assert!(snapshot.is_idle(), "{snapshot:?}");
        assert!(
            lifecycle.try_begin_idle_drain(Instant::now(), WINDOW),
            "the cell reports itself idle and refuses its idle drain: {snapshot:?}"
        );
        // The socket learns why, and its loop closes it with 4408 (rooms.rs).
        let cause = futures_util::FutureExt::now_or_never(socket.activity().cell_stopping());
        assert_eq!(cause, Some(DrainCause::Idle));
        drop(socket);
    }

    /// The engine's own idle exit (`wait_until_idle`) does not wait for a quiet socket.
    #[tokio::test]
    async fn the_idle_exit_comes_with_a_quiet_socket_open() {
        let lifecycle = Arc::new(CellLifecycle::new());
        lifecycle.set_idle_ttl(Some(WINDOW));
        let socket = lifecycle.open_websocket().unwrap();
        let started = Instant::now();
        tokio::time::timeout(Duration::from_secs(5), lifecycle.wait_until_idle(WINDOW))
            .await
            .expect("the idle exit comes with a quiet socket open");
        assert!(started.elapsed() >= WINDOW - Duration::from_millis(20));
        assert_eq!(lifecycle.drain_cause(), Some(DrainCause::Idle));
        assert_eq!(socket.activity().cell_stopping().await, DrainCause::Idle);
        drop(socket);
    }

    /// A stop says so: the socket's loop closes it for a reconnect, not as idle.
    #[tokio::test]
    async fn a_stop_tells_the_socket_it_is_a_stop() {
        let lifecycle = Arc::new(CellLifecycle::new());
        let socket = lifecycle.open_websocket().unwrap();
        assert!(lifecycle.begin_draining());
        assert!(!lifecycle.try_begin_idle_drain(
            Instant::now() + Duration::from_secs(600),
            Duration::from_secs(1)
        ));
        assert_eq!(socket.activity().cell_stopping().await, DrainCause::Stop);
        drop(socket);
    }

    /// A request marked background is counted in flight (a drain waits for it) and never moves
    /// the idle clock, at admission or when its response ends; a person's request does both.
    #[test]
    fn a_background_request_is_in_flight_but_never_moves_the_idle_clock() {
        let lifecycle = Arc::new(CellLifecycle::new());
        std::thread::sleep(HALF);
        let machine = lifecycle.admit(RequestActivity::Background).unwrap();
        let snapshot = lifecycle.snapshot();
        assert_eq!(snapshot.in_flight_requests, 1);
        assert_eq!(snapshot.background_requests, 1);
        assert!(!lifecycle.try_begin_idle_drain(Instant::now() + WINDOW, WINDOW));
        std::thread::sleep(HALF);
        drop(machine);
        assert_eq!(lifecycle.snapshot().background_requests, 0);
        // 240 ms since the lifecycle began, nothing external since: idle.
        assert!(
            lifecycle.try_begin_idle_drain(Instant::now(), WINDOW),
            "a background request moved the idle clock: {:?}",
            lifecycle.snapshot()
        );

        let lifecycle = Arc::new(CellLifecycle::new());
        std::thread::sleep(HALF);
        drop(lifecycle.admit(RequestActivity::External).unwrap());
        std::thread::sleep(HALF);
        assert!(!lifecycle.try_begin_idle_drain(Instant::now(), WINDOW));
    }

    #[test]
    fn the_background_mark_is_read_as_the_door_writes_it() {
        for mark in ["background", "Background", " BACKGROUND\t"] {
            assert_eq!(
                RequestActivity::from_mark(Some(mark.as_bytes())),
                RequestActivity::Background,
                "{mark:?}"
            );
        }
        for mark in ["", "foreground", "backgrounds", "back ground"] {
            assert_eq!(
                RequestActivity::from_mark(Some(mark.as_bytes())),
                RequestActivity::External,
                "{mark:?}"
            );
        }
        assert_eq!(RequestActivity::from_mark(None), RequestActivity::External);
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
