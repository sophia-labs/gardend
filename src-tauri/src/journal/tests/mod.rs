//! The journal's tests. Real files in real temporary directories, a real HTTP receiver on a
//! real socket, real yrs documents; nothing is mocked. Failures are injected by
//! [`FaultySink`], a real file sink behind a hop that can stall, refuse or lose replies
//! (the house's "fault-injecting hop in front of the real store").
//!
//! Filters for the validator (`cargo test --lib journal::tests::<group>`):
//! `records`, `file_sink`, `shipper`, `barrier`, `replay`, `http`, `plane`, `store` (the RDF
//! stores' batches), and `pilot_lost_edit` for the October pilot's regression.

mod barrier;
mod file_sink;
mod http;
mod plane;
mod records;
mod replay;
mod shipper;
mod store;

use std::collections::BTreeMap;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::file_sink::FileSink;
use super::record::{FileOp, Record};
use super::replay::ReplayObserver;
use super::sink::{AppendOutcome, Batch, Fence, JournalSink, ReadPage, SinkError};
use super::{Journal, JournalConfig};
use crate::durable_plane::JournalSeq;

pub(super) fn temp_dir(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("garden-journal-{name}-{}", uuid::Uuid::new_v4()))
}

/// Quick timers so tests do not wait on the production cadence; the lag bound is far away
/// unless a test brings it close.
pub(super) fn fast_config() -> JournalConfig {
    JournalConfig {
        waiter_delay: Duration::from_millis(1),
        frame_delay: Duration::from_millis(20),
        lag_bound: Duration::from_secs(30),
        retry_initial: Duration::from_millis(5),
        retry_max: Duration::from_millis(50),
        ..JournalConfig::default()
    }
}

pub(super) fn open_sink(dir: &Path) -> Arc<FileSink> {
    Arc::new(FileSink::open(dir).expect("open the file sink"))
}

pub(super) fn start(sink: Arc<dyn JournalSink>, epoch: u64, config: JournalConfig) -> Arc<Journal> {
    Journal::start(sink, Fence::new(epoch, "test-holder"), config).expect("start the journal")
}

/// Run `future` to completion on a fresh current-thread runtime.
pub(super) fn block_on<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("a test runtime")
        .block_on(future)
}

/// `future`'s output if it resolves within `timeout`. Pass `&mut` a boxed future to poll it
/// again later.
pub(super) fn resolve_within<F: Future>(future: F, timeout: Duration) -> Option<F::Output> {
    block_on(async move { tokio::time::timeout(timeout, future).await.ok() })
}

/// Poll `condition` every 2 ms until it holds or `timeout` passes.
pub(super) fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Every batch the sink holds above `after`.
pub(super) fn all_batches(sink: &dyn JournalSink, after: u64) -> Vec<Batch> {
    sink.read_after(JournalSeq(after), usize::MAX)
        .expect("read the sink")
        .batches
}

/// Every record the sink holds above `after`, with its sequence.
pub(super) fn all_records(sink: &dyn JournalSink, after: u64) -> Vec<(u64, Record<'static>)> {
    all_batches(sink, after)
        .iter()
        .flat_map(|batch| batch.records().expect("decode a batch"))
        .map(|decoded| (decoded.seq, decoded.record))
        .collect()
}

/// Every file under `root` as (relative path with `/`, bytes).
pub(super) fn tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries {
            let path = entry.expect("a directory entry").path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                let relative = path
                    .strip_prefix(root)
                    .expect("under the root")
                    .components()
                    .map(|component| component.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                out.insert(relative, fs::read(&path).expect("read a file"));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

/// An independent model of what file records do: the oracle replayed trees are checked
/// against.
pub(super) fn model_apply(
    model: &mut BTreeMap<String, Vec<u8>>,
    parts: &mut BTreeMap<String, Vec<u8>>,
    record: &Record<'_>,
) {
    let Record::File(op) = record else {
        return;
    };
    match op {
        FileOp::Put { path, bytes } => {
            model.insert(path.to_string(), bytes.to_vec());
        }
        FileOp::PutPart {
            path,
            offset,
            total,
            bytes,
        } => {
            let buffer = parts.entry(path.to_string()).or_default();
            if *offset == 0 {
                buffer.clear();
            }
            let end = *offset as usize + bytes.len();
            if buffer.len() < end {
                buffer.resize(end, 0);
            }
            buffer[*offset as usize..end].copy_from_slice(bytes);
            if end as u64 >= *total {
                let mut done = parts.remove(&path.to_string()).unwrap_or_default();
                done.truncate(*total as usize);
                model.insert(path.to_string(), done);
            }
        }
        FileOp::WriteAt {
            path,
            offset,
            bytes,
        } => {
            let file = model.entry(path.to_string()).or_default();
            let end = *offset as usize + bytes.len();
            if file.len() < end {
                file.resize(end, 0);
            }
            file[*offset as usize..end].copy_from_slice(bytes);
        }
        FileOp::Remove { path } => {
            model.remove(&path.to_string());
        }
        FileOp::RemoveTree { path } => {
            let prefix = format!("{path}/");
            model.retain(|key, _| key != &path.to_string() && !key.starts_with(&prefix));
        }
    }
}

/// Records every record replay hands on.
#[derive(Default)]
pub(super) struct Witness(Mutex<Vec<(u64, Record<'static>)>>);

impl Witness {
    pub(super) fn seen(&self) -> Vec<(u64, Record<'static>)> {
        self.0.lock().unwrap().clone()
    }
}

impl ReplayObserver for Witness {
    fn applied(&self, seq: JournalSeq, record: &Record<'_>) {
        self.0
            .lock()
            .unwrap()
            .push((seq.0, record.clone().into_owned()));
    }
}

/// A real file sink behind a hop that can stall (a request that hangs), be unreachable,
/// refuse a number of requests, or commit and then lose the reply.
pub(crate) struct FaultySink {
    pub(crate) inner: Arc<FileSink>,
    stalled: Mutex<bool>,
    released: Condvar,
    unreachable: AtomicBool,
    fail_next: AtomicUsize,
    lose_next_reply: AtomicUsize,
    attempts: AtomicUsize,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
    outcomes: Mutex<Vec<Result<AppendOutcome, SinkError>>>,
}

/// How long a stalled request hangs at most, so no test leaves a thread behind.
const STALL_LIMIT: Duration = Duration::from_secs(20);

fn take_one(counter: &AtomicUsize) -> bool {
    counter
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
            left.checked_sub(1)
        })
        .is_ok()
}

impl FaultySink {
    pub(crate) fn new(inner: Arc<FileSink>) -> Arc<FaultySink> {
        Arc::new(FaultySink {
            inner,
            stalled: Mutex::new(false),
            released: Condvar::new(),
            unreachable: AtomicBool::new(false),
            fail_next: AtomicUsize::new(0),
            lose_next_reply: AtomicUsize::new(0),
            attempts: AtomicUsize::new(0),
            in_flight: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
            outcomes: Mutex::new(Vec::new()),
        })
    }

    /// Hang every append until released.
    pub(crate) fn stall(&self, stalled: bool) {
        *self.stalled.lock().unwrap() = stalled;
        self.released.notify_all();
    }

    pub(crate) fn set_unreachable(&self, unreachable: bool) {
        self.unreachable.store(unreachable, Ordering::SeqCst);
    }

    pub(crate) fn fail_next(&self, count: usize) {
        self.fail_next.store(count, Ordering::SeqCst);
    }

    pub(crate) fn lose_next_reply(&self, count: usize) {
        self.lose_next_reply.store(count, Ordering::SeqCst);
    }

    pub(crate) fn attempts(&self) -> usize {
        self.attempts.load(Ordering::SeqCst)
    }

    pub(crate) fn max_in_flight(&self) -> usize {
        self.max_in_flight.load(Ordering::SeqCst)
    }

    /// What the real sink answered, in order.
    pub(crate) fn outcomes(&self) -> Vec<Result<AppendOutcome, SinkError>> {
        self.outcomes.lock().unwrap().clone()
    }

    fn wait_released(&self) -> bool {
        let deadline = Instant::now() + STALL_LIMIT;
        let mut stalled = self.stalled.lock().unwrap();
        while *stalled {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            stalled = self
                .released
                .wait_timeout(stalled, deadline - now)
                .unwrap()
                .0;
        }
        true
    }
}

impl JournalSink for FaultySink {
    fn append(&self, fence: &Fence, batch: &Batch) -> Result<AppendOutcome, SinkError> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(now, Ordering::SeqCst);
        let result = (|| {
            if !self.wait_released() {
                return Err(SinkError::Unavailable("the request hung".to_string()));
            }
            if self.unreachable.load(Ordering::SeqCst) {
                return Err(SinkError::Unavailable("connection refused".to_string()));
            }
            if take_one(&self.fail_next) {
                return Err(SinkError::Unavailable("503 from the authority".to_string()));
            }
            let outcome = self.inner.append(fence, batch);
            self.outcomes.lock().unwrap().push(outcome.clone());
            if outcome.is_ok() && take_one(&self.lose_next_reply) {
                return Err(SinkError::Unavailable("the reply was lost".to_string()));
            }
            outcome
        })();
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        result
    }

    fn read_after(&self, after: JournalSeq, max_bytes: usize) -> Result<ReadPage, SinkError> {
        self.inner.read_after(after, max_bytes)
    }

    fn truncate(&self, fence: &Fence, through: JournalSeq) -> Result<(), SinkError> {
        if self.unreachable.load(Ordering::SeqCst) {
            return Err(SinkError::Unavailable("connection refused".to_string()));
        }
        self.inner.truncate(fence, through)
    }
}
