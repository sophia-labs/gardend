//! The cell's idle state machine over an injected clock (`cell_lifecycle` is its shell).
//!
//! Every method takes the time as `now: u64`, nanoseconds on a clock the caller owns (the shell
//! counts from the instant the lifecycle was made), so the machine has no `Instant`, no lock and
//! no async: it is a plain value that a model checker can drive through every sequence of
//! operations at arbitrary timings. The shell holds it in a `Mutex`, reads `Instant::now()` under
//! that lock and wakes waiters; nothing else.
//!
//! This file uses `std` only and names nothing in the crate, so the Kani proof crate
//! (`src-tauri/kani/cell-lifecycle`) compiles this exact file alone, and the harnesses at the end
//! (`#[cfg(kani)]`) prove properties of the code the engine runs.

use std::time::Duration;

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

/// `duration` in nanoseconds, the core's unit (saturating: 584 years).
pub fn nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

#[derive(Debug, Clone)]
struct SocketRecord {
    id: u64,
    opened: u64,
    last_edit: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct LifecycleCore {
    phase: CellPhase,
    /// Last external activity. Never written by background work: the only
    /// writer is `touch_external`.
    last_external_activity: u64,
    idle_ttl: Option<u64>,
    next_socket_id: u64,
    /// Open sockets by id (in no particular order).
    sockets: Vec<SocketRecord>,
    in_flight_requests: usize,
    open_websockets: usize,
    /// Durable local jobs registered (the shell keeps their ids, a set, and says
    /// when one is added or removed).
    background_jobs: usize,
    background_leases: usize,
}

impl LifecycleCore {
    /// A running cell whose idle window starts at `now`.
    pub fn new(now: u64) -> Self {
        Self {
            phase: CellPhase::Running,
            last_external_activity: now,
            idle_ttl: None,
            next_socket_id: 0,
            sockets: Vec::new(),
            in_flight_requests: 0,
            open_websockets: 0,
            background_jobs: 0,
            background_leases: 0,
        }
    }

    /// The one place the idle clock is written. Callers are the external-activity
    /// methods of this type only; there is deliberately no public "touch".
    fn touch_external(&mut self, now: u64) {
        self.last_external_activity = now;
    }

    pub fn set_idle_ttl(&mut self, idle_ttl: Option<u64>) {
        self.idle_ttl = idle_ttl;
    }

    /// The startup grace: the idle window begins when the cell finishes booting.
    pub fn mark_ready(&mut self, now: u64) {
        self.touch_external(now);
    }

    pub fn snapshot_at(&self, now: u64) -> CellActivitySnapshot {
        let idle_ttl = self.idle_ttl;
        let recent = |record: &SocketRecord| match (record.last_edit, idle_ttl) {
            (Some(edit), Some(ttl)) => now.saturating_sub(edit) < ttl,
            (Some(_), None) => true,
            (None, _) => false,
        };
        CellActivitySnapshot {
            phase: self.phase,
            idle_for: Duration::from_nanos(now.saturating_sub(self.last_external_activity)),
            in_flight_requests: self.in_flight_requests,
            open_websockets: self.open_websockets,
            background_jobs: self.background_jobs,
            background_leases: self.background_leases,
            idle_ttl: self.idle_ttl.map(Duration::from_nanos),
            sockets_with_recent_edits: self.sockets.iter().filter(|record| recent(record)).count(),
        }
    }

    /// How much longer socket `id` may stay quiet before the idle period ends;
    /// `None` when there is no idle time-to-live or the socket is gone.
    pub fn socket_quiet_wait(&self, id: u64, now: u64) -> Option<u64> {
        let ttl = self.idle_ttl?;
        let record = self.sockets.iter().find(|record| record.id == id)?;
        let since = record.last_edit.unwrap_or(record.opened);
        Some(ttl.saturating_sub(now.saturating_sub(since)))
    }

    pub fn is_draining(&self) -> bool {
        self.phase == CellPhase::Draining
    }

    /// Admit one non-probe HTTP request: refused once draining, else counted
    /// and external activity.
    pub fn admit_request(&mut self, now: u64) -> Result<(), AdmissionClosed> {
        if self.phase == CellPhase::Draining {
            return Err(AdmissionClosed);
        }
        self.in_flight_requests += 1;
        self.touch_external(now);
        Ok(())
    }

    /// The end of an admitted request's response: external activity.
    pub fn request_finished(&mut self, now: u64) {
        release(&mut self.in_flight_requests);
        self.touch_external(now);
    }

    /// Open a socket (refused once draining): external activity. Returns its id.
    pub fn open_websocket(&mut self, now: u64) -> Result<u64, AdmissionClosed> {
        if self.phase == CellPhase::Draining {
            return Err(AdmissionClosed);
        }
        self.open_websockets += 1;
        self.touch_external(now);
        let id = self.next_socket_id;
        self.next_socket_id += 1;
        self.sockets.push(SocketRecord {
            id,
            opened: now,
            last_edit: None,
        });
        Ok(id)
    }

    /// Closing is not activity: the socket's own opening and edits already
    /// moved the clock, and a quiet socket the cell closes must not postpone
    /// the idle exit by a whole period.
    pub fn websocket_finished(&mut self, id: u64) {
        release(&mut self.open_websockets);
        if let Some(index) = self.sockets.iter().position(|record| record.id == id) {
            self.sockets.swap_remove(index);
        }
    }

    /// The peer of socket `id` sent a document edit: external activity, and
    /// the socket's own quiet timer starts again.
    pub fn edit_received(&mut self, id: u64, now: u64) {
        self.touch_external(now);
        if let Some(record) = self.sockets.iter_mut().find(|record| record.id == id) {
            record.last_edit = Some(now);
        }
    }

    /// An anonymous internal-work lease. A signal can fence admission while an
    /// already-admitted request or socket is still registering the durable work
    /// it owns: that child work may still become visible to quiescence. Idle-driven
    /// draining cannot reach this branch because it requires both counters to be zero.
    /// Internal work blocks a drain while it runs and never moves the clock.
    pub fn begin_background(&mut self) -> Result<(), AdmissionClosed> {
        if self.phase == CellPhase::Draining
            && self.in_flight_requests == 0
            && self.open_websockets == 0
        {
            return Err(AdmissionClosed);
        }
        self.background_leases += 1;
        Ok(())
    }

    /// Housekeeping held across the drain boundary: refused once draining, and
    /// never activity (a periodic flush must not refresh the idle window).
    pub fn begin_maintenance(&mut self) -> Result<(), AdmissionClosed> {
        if self.phase == CellPhase::Draining {
            return Err(AdmissionClosed);
        }
        self.background_leases += 1;
        Ok(())
    }

    pub fn background_finished(&mut self) {
        release(&mut self.background_leases);
    }

    /// Whether a durable local job may be registered now (the same fence as
    /// `begin_background`). Internal work: it blocks a drain, never moves the clock.
    pub fn admit_job(&self) -> Result<(), AdmissionClosed> {
        if self.phase == CellPhase::Draining
            && self.in_flight_requests == 0
            && self.open_websockets == 0
        {
            return Err(AdmissionClosed);
        }
        Ok(())
    }

    /// A job id not registered before was admitted (`admit_job`) and registered.
    pub fn job_registered(&mut self) {
        self.background_jobs += 1;
    }

    /// A registered job id was removed.
    pub fn job_finished(&mut self) {
        release(&mut self.background_jobs);
    }

    /// Enter `Draining` iff the idle period has elapsed and every counted
    /// activity class is empty.
    pub fn try_begin_idle_drain(&mut self, now: u64, idle_ttl: u64) -> bool {
        if self.phase == CellPhase::Draining
            || self.in_flight_requests != 0
            || self.open_websockets != 0
            || self.background_jobs != 0
            || self.background_leases != 0
            || now.saturating_sub(self.last_external_activity) < idle_ttl
        {
            return false;
        }
        self.phase = CellPhase::Draining;
        true
    }

    /// Signal-driven shutdown: the same admission fence, without the idle period.
    pub fn begin_draining(&mut self) -> bool {
        if self.phase == CellPhase::Draining {
            return false;
        }
        self.phase = CellPhase::Draining;
        true
    }

    /// How long until an idle drain could happen: `Some(0)` when draining,
    /// `None` while anything counted is in flight (wait for a change).
    pub fn next_idle_wait(&self, now: u64, idle_ttl: u64) -> Option<u64> {
        if self.phase == CellPhase::Draining {
            return Some(0);
        }
        if self.in_flight_requests != 0
            || self.open_websockets != 0
            || self.background_jobs != 0
            || self.background_leases != 0
        {
            return None;
        }
        Some(idle_ttl.saturating_sub(now.saturating_sub(self.last_external_activity)))
    }
}

/// Release one unit of a lease counter. Every lease is released exactly once (by
/// its guard's `Drop`), so this never saturates in practice; under Kani it is a
/// checked subtraction, so a proof fails if any path releases more than it took.
fn release(counter: &mut usize) {
    #[cfg(kani)]
    {
        assert!(
            *counter > 0,
            "a counter is released more often than it was acquired"
        );
        *counter -= 1;
    }
    #[cfg(not(kani))]
    {
        *counter = counter.saturating_sub(1);
    }
}

/// Kani proofs (`cd src-tauri/kani/cell-lifecycle && cargo kani`): every sequence of
/// `STEPS` operations, each at an arbitrary time after the last, from a cell with an
/// arbitrary idle period. The harness holds the leases a caller would hold (its ghost
/// counts), and releases only what it holds, as the lease guards' `Drop` does.
#[cfg(kani)]
mod proofs {
    use super::*;

    const STEPS: usize = 8;

    struct World {
        core: LifecycleCore,
        now: u64,
        ttl: u64,
        requests: usize,
        sockets: Vec<u64>,
        leases: usize,
        jobs: usize,
    }

    impl World {
        fn new() -> Self {
            let ttl: u64 = kani::any();
            kani::assume(ttl > 0 && ttl < 1 << 40);
            // Room for every socket a run can open, so no push reallocates (a reallocation
            // is a new heap object on every path, which CBMC then has to track).
            let mut core = LifecycleCore {
                sockets: Vec::with_capacity(STEPS),
                ..LifecycleCore::new(0)
            };
            core.set_idle_ttl(Some(ttl));
            World {
                core,
                now: 0,
                ttl,
                requests: 0,
                sockets: Vec::with_capacity(STEPS),
                leases: 0,
                jobs: 0,
            }
        }

        fn held_socket(&self) -> Option<usize> {
            if self.sockets.is_empty() {
                return None;
            }
            let index: usize = kani::any();
            kani::assume(index < self.sockets.len());
            Some(index)
        }

        /// Time passes, then one operation. Checks what the operation may do to the
        /// clock, the phase and the counters.
        fn step(&mut self) {
            let dt: u64 = kani::any();
            kani::assume(dt < 1 << 40);
            self.now += dt;
            let now = self.now;
            let clock = self.core.last_external_activity;
            let phase = self.core.phase;
            let op: u8 = kani::any();
            kani::assume(op < 13);
            // Whether this operation is external activity (it must move the clock to now).
            let mut external = false;
            match op {
                0 => match self.core.admit_request(now) {
                    Ok(()) => {
                        self.requests += 1;
                        external = true;
                    }
                    Err(AdmissionClosed) => assert!(phase == CellPhase::Draining),
                },
                1 => {
                    if self.requests > 0 {
                        self.core.request_finished(now);
                        self.requests -= 1;
                        external = true;
                    }
                }
                2 => match self.core.open_websocket(now) {
                    Ok(id) => {
                        self.sockets.push(id);
                        external = true;
                    }
                    Err(AdmissionClosed) => assert!(phase == CellPhase::Draining),
                },
                3 => {
                    if let Some(index) = self.held_socket() {
                        let id = self.sockets.swap_remove(index);
                        self.core.websocket_finished(id);
                    }
                }
                4 => {
                    if let Some(index) = self.held_socket() {
                        self.core.edit_received(self.sockets[index], now);
                        external = true;
                    }
                }
                5 => match self.core.begin_background() {
                    Ok(()) => self.leases += 1,
                    Err(AdmissionClosed) => assert!(
                        phase == CellPhase::Draining
                            && self.requests == 0
                            && self.sockets.is_empty()
                    ),
                },
                6 => match self.core.begin_maintenance() {
                    Ok(()) => self.leases += 1,
                    Err(AdmissionClosed) => assert!(phase == CellPhase::Draining),
                },
                7 => {
                    if self.leases > 0 {
                        self.core.background_finished();
                        self.leases -= 1;
                    }
                }
                8 => match self.core.admit_job() {
                    // A new id is registered; a known one changes nothing (the shell's set).
                    Ok(()) => {
                        if kani::any() {
                            self.core.job_registered();
                            self.jobs += 1;
                        }
                    }
                    Err(AdmissionClosed) => assert!(
                        phase == CellPhase::Draining
                            && self.requests == 0
                            && self.sockets.is_empty()
                    ),
                },
                9 => {
                    if self.jobs > 0 {
                        self.core.job_finished();
                        self.jobs -= 1;
                    }
                }
                10 => {
                    if self.core.try_begin_idle_drain(now, self.ttl) {
                        // A drain implies the idle period passed with nothing in flight.
                        assert!(phase == CellPhase::Running);
                        assert!(now - clock >= self.ttl);
                        assert!(self.requests == 0 && self.leases == 0);
                        assert!(self.jobs == 0);
                        assert!(self.sockets.is_empty());
                    }
                }
                11 => {
                    let began = self.core.begin_draining();
                    assert!(began == (phase == CellPhase::Running));
                }
                _ => {
                    self.core.mark_ready(now);
                    external = true;
                }
            }
            // Only external activity (and the end of boot) moves the clock, to now; every
            // other operation (internal work, closing a socket, a drain) leaves it alone.
            if external {
                assert!(self.core.last_external_activity == now);
            } else {
                assert!(self.core.last_external_activity == clock);
            }
            assert!(self.core.last_external_activity <= now);
            // Draining is absorbing.
            if phase == CellPhase::Draining {
                assert!(self.core.phase == CellPhase::Draining);
            }
            // No counter is released more often than acquired (`release` is checked under
            // Kani), and each counts exactly what the caller holds.
            assert!(self.core.in_flight_requests == self.requests);
            assert!(self.core.open_websockets == self.sockets.len());
            assert!(self.core.sockets.len() == self.sockets.len());
            assert!(self.core.background_leases == self.leases);
            assert!(self.core.background_jobs == self.jobs);
        }
    }

    /// Only external activity moves the idle clock; a drain implies the idle period passed
    /// with nothing in flight; `Draining` is absorbing and refuses admission; no counter is
    /// released twice.
    #[kani::proof]
    #[kani::unwind(10)]
    fn the_idle_clock_moves_only_on_external_activity() {
        let mut world = World::new();
        for _ in 0..STEPS {
            world.step();
        }
    }

    /// What the cell reports as idle (`/health`'s `activity.idle`) is what its own idle exit
    /// does: after any run of up to `STEPS` operations, if the snapshot says idle, an idle
    /// drain with the same period begins.
    #[kani::proof]
    #[kani::unwind(10)]
    fn the_idle_report_implies_an_idle_drain() {
        let mut world = World::new();
        let steps: usize = kani::any();
        kani::assume(steps <= STEPS);
        for step in 0..STEPS {
            if step < steps {
                world.step();
            }
        }
        if world.core.snapshot_at(world.now).is_idle() {
            assert!(world.core.try_begin_idle_drain(world.now, world.ttl));
        }
    }

    /// The README's form, which states the difference rather than hiding it: with no socket
    /// open, the idle report implies an idle drain.
    #[kani::proof]
    #[kani::unwind(10)]
    fn the_idle_report_with_no_socket_open_implies_an_idle_drain() {
        let mut world = World::new();
        let steps: usize = kani::any();
        kani::assume(steps <= STEPS);
        for step in 0..STEPS {
            if step < steps {
                world.step();
            }
        }
        let snapshot = world.core.snapshot_at(world.now);
        if snapshot.is_idle() && snapshot.open_websockets == 0 {
            assert!(world.core.try_begin_idle_drain(world.now, world.ttl));
        }
    }
}
