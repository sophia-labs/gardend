//! The HTTP sink against a reference receiver on a real socket. The receiver is the
//! protocol of `docs/journal.md` in a few handlers over a real file sink, with switches to
//! refuse requests, lose replies and drop a batch from reads: the hop the Durable Object
//! will be, written from the same document.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path as UrlPath, Query, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::{post, put};
use axum::Router;
use serde_json::{json, Value};

use super::super::file_sink::FileSink;
use super::super::http_sink::{
    encode_page, HttpSink, HttpSinkConfig, H_EPOCH, H_FIRST, H_FLOOR, H_HEAD, H_HOLDER, H_LAST,
    H_MORE, H_PARTS, H_PART_SHA256, H_PROTOCOL, H_SEALED_MS, H_SHA256, PAGE_CONTENT_TYPE,
    PROTOCOL_VERSION,
};
use super::super::record::Record;
use super::super::replay::{replay, Appliers, ReplayError};
use super::super::sink::{sha256_hex, AppendOutcome, Batch, Fence, JournalSink, SinkError};
use super::super::{Admission, JournalConfig, WaitOutcome};
use super::{
    all_batches, all_records, fast_config, open_sink, resolve_within, start, temp_dir, wait_until,
};
use crate::durable_plane::{DurableAck, JournalSeq};

/// The reference receiver's state.
struct Receiver {
    sink: Arc<FileSink>,
    /// Staged parts by (epoch, first sequence), as the Durable Object keys them.
    parts: Mutex<HashMap<(u64, u64), BTreeMap<u32, Vec<u8>>>>,
    /// Answer every request with this status while it is not zero.
    refuse_with: AtomicU16,
    /// Answer this many more requests 503.
    refuse_next: AtomicUsize,
    /// Commit this many more appends, then answer 503 as if the reply were lost.
    lose_next_reply: AtomicUsize,
    /// Leave the batch starting at this sequence out of every read.
    omit_from_reads: Mutex<Option<u64>>,
    appends: AtomicUsize,
    parts_received: AtomicUsize,
    protocol_headers_seen: AtomicUsize,
}

impl Receiver {
    fn new(sink: Arc<FileSink>) -> Arc<Receiver> {
        Arc::new(Receiver {
            sink,
            parts: Mutex::new(HashMap::new()),
            refuse_with: AtomicU16::new(0),
            refuse_next: AtomicUsize::new(0),
            lose_next_reply: AtomicUsize::new(0),
            omit_from_reads: Mutex::new(None),
            appends: AtomicUsize::new(0),
            parts_received: AtomicUsize::new(0),
            protocol_headers_seen: AtomicUsize::new(0),
        })
    }

    fn refusal(&self, headers: &HeaderMap) -> Option<Response> {
        if header_text(headers, H_PROTOCOL).as_deref() == Some(PROTOCOL_VERSION) {
            self.protocol_headers_seen.fetch_add(1, Ordering::SeqCst);
        }
        let status = self.refuse_with.load(Ordering::SeqCst);
        if status != 0 {
            return Some(answer(status, json!({ "error": "refused" })));
        }
        if take_one(&self.refuse_next) {
            return Some(answer(503, json!({ "error": "unavailable" })));
        }
        None
    }
}

fn take_one(counter: &AtomicUsize) -> bool {
    counter
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
            left.checked_sub(1)
        })
        .is_ok()
}

fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)?
        .to_str()
        .ok()
        .map(|value| value.trim().to_string())
}

fn header_u64(headers: &HeaderMap, name: &str) -> Option<u64> {
    header_text(headers, name)?.parse().ok()
}

fn fence_of(headers: &HeaderMap) -> Option<Fence> {
    Some(Fence::new(
        header_u64(headers, H_EPOCH)?,
        header_text(headers, H_HOLDER).unwrap_or_default(),
    ))
}

fn answer(status: u16, body: Value) -> Response {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("a response")
}

fn sink_error(error: SinkError) -> Response {
    match error {
        SinkError::Fenced { current, .. } => {
            answer(409, json!({ "error": "epoch", "epoch": current }))
        }
        SinkError::Conflict(detail) => {
            answer(409, json!({ "error": "conflict", "detail": detail }))
        }
        other => answer(
            503,
            json!({ "error": "unavailable", "detail": other.to_string() }),
        ),
    }
}

async fn append(
    State(receiver): State<Arc<Receiver>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(refused) = receiver.refusal(&headers) {
        return refused;
    }
    receiver.appends.fetch_add(1, Ordering::SeqCst);
    let (Some(fence), Some(first), Some(last), Some(sha256)) = (
        fence_of(&headers),
        header_u64(&headers, H_FIRST),
        header_u64(&headers, H_LAST),
        header_text(&headers, H_SHA256),
    ) else {
        return answer(400, json!({ "error": "headers" }));
    };
    let sealed_ms = header_u64(&headers, H_SEALED_MS).unwrap_or(0);
    let bytes = match header_u64(&headers, H_PARTS) {
        None => body.to_vec(),
        Some(count) => {
            let staged = receiver
                .parts
                .lock()
                .unwrap()
                .remove(&(fence.epoch, first))
                .unwrap_or_default();
            if staged.len() as u64 != count || !staged.keys().copied().eq(0..count as u32) {
                return answer(400, json!({ "error": "parts" }));
            }
            staged.into_values().flatten().collect()
        }
    };
    if sha256_hex(&bytes) != sha256 {
        return answer(400, json!({ "error": "digest" }));
    }
    let batch = Batch {
        first_seq: JournalSeq(first),
        last_seq: JournalSeq(last),
        epoch: fence.epoch,
        sealed_ms,
        bytes,
    };
    let outcome = receiver.sink.append(&fence, &batch);
    if outcome.is_ok() && take_one(&receiver.lose_next_reply) {
        return answer(503, json!({ "error": "the reply was lost" }));
    }
    let head = receiver.sink.head().0;
    match outcome {
        Ok(AppendOutcome::Committed) => answer(200, json!({ "status": "committed", "head": head })),
        Ok(AppendOutcome::Duplicate) => answer(200, json!({ "status": "duplicate", "head": head })),
        Ok(AppendOutcome::Covered) => answer(200, json!({ "status": "covered", "head": head })),
        Err(error) => sink_error(error),
    }
}

async fn put_part(
    State(receiver): State<Arc<Receiver>>,
    UrlPath((first, index)): UrlPath<(u64, u32)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(refused) = receiver.refusal(&headers) {
        return refused;
    }
    let Some(fence) = fence_of(&headers) else {
        return answer(400, json!({ "error": "headers" }));
    };
    let epoch = receiver.sink.epoch();
    if fence.epoch != epoch {
        return answer(409, json!({ "error": "epoch", "epoch": epoch }));
    }
    if header_text(&headers, H_PART_SHA256).as_deref() != Some(sha256_hex(&body).as_str()) {
        return answer(400, json!({ "error": "digest" }));
    }
    receiver
        .parts
        .lock()
        .unwrap()
        .entry((fence.epoch, first))
        .or_default()
        .insert(index, body.to_vec());
    receiver.parts_received.fetch_add(1, Ordering::SeqCst);
    answer(200, json!({ "status": "staged" }))
}

async fn read(
    State(receiver): State<Arc<Receiver>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if let Some(refused) = receiver.refusal(&headers) {
        return refused;
    }
    let after = query
        .get("after")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    let max_bytes = query
        .get("max_bytes")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(8 * 1024 * 1024);
    let mut page = match receiver.sink.read_after(JournalSeq(after), max_bytes) {
        Ok(page) => page,
        Err(error) => return sink_error(error),
    };
    let omit = *receiver.omit_from_reads.lock().unwrap();
    if let Some(omit) = omit {
        page.batches.retain(|batch| batch.first_seq.0 != omit);
    }
    Response::builder()
        .status(200)
        .header("content-type", PAGE_CONTENT_TYPE)
        .header(H_HEAD, page.head.0.to_string())
        .header(H_FLOOR, page.floor.0.to_string())
        .header(H_MORE, if page.more { "1" } else { "0" })
        .body(Body::from(encode_page(&page.batches)))
        .expect("a page")
}

async fn truncate(
    State(receiver): State<Arc<Receiver>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(refused) = receiver.refusal(&headers) {
        return refused;
    }
    let Some(fence) = fence_of(&headers) else {
        return answer(400, json!({ "error": "headers" }));
    };
    let Some(through) = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|value| value.get("through").and_then(Value::as_u64))
    else {
        return answer(400, json!({ "error": "body" }));
    };
    match receiver.sink.truncate(&fence, JournalSeq(through)) {
        Ok(()) => answer(
            200,
            json!({ "floor": receiver.sink.floor().0, "head": receiver.sink.head().0 }),
        ),
        Err(error) => sink_error(error),
    }
}

fn router(receiver: Arc<Receiver>) -> Router {
    Router::new()
        .route("/journal/batches", post(append).get(read))
        .route("/journal/batches/{first}/parts/{index}", put(put_part))
        .route("/journal/truncate", post(truncate))
        .layer(DefaultBodyLimit::max(128 * 1024 * 1024))
        .with_state(receiver)
}

/// A receiver serving on `addr` (port 0 picks one) from its own thread and runtime.
struct Served {
    addr: SocketAddr,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Served {
    fn url(&self) -> String {
        format!("http://{}/journal", self.addr)
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

fn serve_on(addr: SocketAddr, receiver: Arc<Receiver>) -> Served {
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("the receiver's runtime");
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::bind(addr)
                .await
                .expect("bind the receiver");
            let _ = ready_tx.send(listener.local_addr().expect("the receiver's address"));
            let _ = axum::serve(listener, router(receiver))
                .with_graceful_shutdown(async move {
                    let _ = stop_rx.await;
                })
                .await;
        });
    });
    let addr = ready_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the receiver started");
    Served {
        addr,
        stop: Some(stop_tx),
    }
}

fn serve(receiver: Arc<Receiver>) -> Served {
    serve_on("127.0.0.1:0".parse().unwrap(), receiver)
}

fn http_sink(url: String) -> Arc<HttpSink> {
    Arc::new(HttpSink::new(HttpSinkConfig {
        timeout: Duration::from_secs(2),
        ..HttpSinkConfig::new(url)
    }))
}

fn put_record(path: &str, bytes: &[u8]) -> Vec<Record<'static>> {
    Record::put(path.to_string(), bytes)
        .into_iter()
        .map(Record::into_owned)
        .collect()
}

#[test]
fn appends_reads_and_truncation_round_trip_through_the_protocol() {
    let dir = temp_dir("http-round-trip");
    let file_sink = open_sink(&dir);
    file_sink.claim_epoch(5).unwrap();
    let receiver = Receiver::new(file_sink.clone());
    let served = serve(receiver.clone());
    let sink = http_sink(served.url());
    let journal = start(sink.clone(), 5, fast_config());
    let mut last = JournalSeq(0);
    for index in 0..12 {
        last = journal
            .append(&put_record(
                &format!("http/{index}.json"),
                b"{\"via\":\"http\"}",
            ))
            .unwrap();
        if index % 4 == 3 {
            assert_eq!(
                journal.wait_durable(last, Duration::from_secs(10)),
                WaitOutcome::Durable
            );
        }
    }
    journal.seal_and_ship(Duration::from_secs(10)).unwrap();
    // What the receiver stored is what the client reads back through the protocol.
    assert_eq!(all_batches(&*sink, 0), all_batches(&*file_sink, 0));
    assert_eq!(all_records(&*sink, 0).len() as u64, last.0);
    let page = sink.read_after(JournalSeq(0), 1).unwrap();
    assert_eq!(page.batches.len(), 1);
    assert!(page.more || all_batches(&*file_sink, 0).len() == 1);
    assert_eq!(page.head, last);
    // Truncation through the protocol.
    let fence = Fence::new(5, "test-holder");
    let first_batch_end = all_batches(&*file_sink, 0)[0].last_seq;
    sink.truncate(&fence, first_batch_end).unwrap();
    assert_eq!(file_sink.floor(), first_batch_end);
    assert_eq!(
        sink.read_after(JournalSeq(0), usize::MAX).unwrap().floor,
        first_batch_end
    );
    assert!(receiver.protocol_headers_seen.load(Ordering::SeqCst) > 0);
    journal.shutdown();
    drop(served);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_batch_above_the_request_size_travels_in_parts() {
    let dir = temp_dir("http-parts");
    let file_sink = open_sink(&dir);
    let receiver = Receiver::new(file_sink.clone());
    let served = serve(receiver.clone());
    let sink = Arc::new(HttpSink::new(HttpSinkConfig {
        timeout: Duration::from_secs(5),
        max_request_bytes: 64 * 1024,
        ..HttpSinkConfig::new(served.url())
    }));
    let journal = start(sink, 0, fast_config());
    let big: Vec<u8> = (0..300 * 1024).map(|index| (index % 251) as u8).collect();
    let seq = journal
        .append(&Record::put("artifacts/a/original/scan.pdf", &big))
        .unwrap();
    assert_eq!(
        journal.wait_durable(seq, Duration::from_secs(20)),
        WaitOutcome::Durable
    );
    assert!(receiver.parts_received.load(Ordering::SeqCst) >= 5);
    let records = all_records(&*file_sink, 0);
    assert_eq!(records.len(), 1);
    assert_eq!(
        records[0].1,
        put_record("artifacts/a/original/scan.pdf", &big)[0]
    );
    journal.shutdown();
    drop(served);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_stale_epoch_is_answered_409_and_is_terminal() {
    let dir = temp_dir("http-epoch");
    let file_sink = open_sink(&dir);
    file_sink.claim_epoch(2).unwrap();
    let served = serve(Receiver::new(file_sink.clone()));
    let sink = http_sink(served.url());
    // A process started under epoch 1 after the authority moved on to 2.
    assert!(matches!(
        sink.append(
            &Fence::new(1, "old"),
            &Batch {
                first_seq: JournalSeq(1),
                last_seq: JournalSeq(1),
                epoch: 1,
                sealed_ms: 0,
                bytes: super::super::record::encode_records(
                    &garden_ledger::OriginId("journal".to_string()),
                    1,
                    0,
                    &[Record::remove("x")],
                )
                .unwrap(),
            }
        ),
        Err(SinkError::Fenced {
            current: Some(2),
            ..
        })
    ));
    let journal = start(sink, 1, fast_config());
    let seq = journal.append(&put_record("stale.json", b"1")).unwrap();
    assert!(matches!(
        journal.wait_durable(seq, Duration::from_secs(10)),
        WaitOutcome::Failed(_)
    ));
    assert!(matches!(journal.admission(), Admission::Failed(_)));
    assert_eq!(file_sink.head(), JournalSeq(0));
    journal.shutdown();
    drop(served);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn appends_retry_through_503s_and_a_lost_reply_is_a_duplicate() {
    let dir = temp_dir("http-retry");
    let file_sink = open_sink(&dir);
    let receiver = Receiver::new(file_sink.clone());
    let served = serve(receiver.clone());
    let journal = start(http_sink(served.url()), 0, fast_config());
    receiver.refuse_next.store(3, Ordering::SeqCst);
    let first = journal.append(&put_record("a.json", b"1")).unwrap();
    assert_eq!(
        journal.wait_durable(first, Duration::from_secs(10)),
        WaitOutcome::Durable
    );
    receiver.lose_next_reply.store(1, Ordering::SeqCst);
    let second = journal.append(&put_record("b.json", b"2")).unwrap();
    assert_eq!(
        journal.wait_durable(second, Duration::from_secs(10)),
        WaitOutcome::Durable
    );
    // One copy of each batch, although the second was sent twice.
    assert_eq!(all_batches(&*file_sink, 0).len(), 2);
    assert!(receiver.appends.load(Ordering::SeqCst) >= 3);
    journal.shutdown();
    drop(served);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn replay_through_the_protocol_refuses_a_batch_the_sink_lost() {
    let dir = temp_dir("http-gap");
    let file_sink = open_sink(&dir);
    let receiver = Receiver::new(file_sink.clone());
    let served = serve(receiver.clone());
    let sink = http_sink(served.url());
    let journal = start(sink.clone(), 0, fast_config());
    for index in 0..3 {
        let seq = journal
            .append(&put_record(&format!("g{index}"), b"x"))
            .unwrap();
        assert_eq!(
            journal.wait_durable(seq, Duration::from_secs(10)),
            WaitOutcome::Durable
        );
    }
    journal.shutdown();
    let batches = all_batches(&*file_sink, 0);
    assert_eq!(batches.len(), 3);
    let root = temp_dir("http-gap-root");
    // Whole, replay through the protocol applies everything.
    let report = replay(&*sink, JournalSeq(0), &Appliers::for_profile(&root), 1).unwrap();
    assert_eq!(report.applied_through, batches[2].last_seq);
    // A sink that lost the middle batch: refused, not skipped.
    *receiver.omit_from_reads.lock().unwrap() = Some(batches[1].first_seq.0);
    assert_eq!(
        replay(
            &*sink,
            JournalSeq(0),
            &Appliers::for_profile(&root),
            usize::MAX
        ),
        Err(ReplayError::Gap {
            expected: batches[1].first_seq.0,
            found: batches[2].first_seq.0
        })
    );
    // A sink that lost its last batch: its head says so.
    *receiver.omit_from_reads.lock().unwrap() = Some(batches[2].first_seq.0);
    assert!(matches!(
        replay(
            &*sink,
            JournalSeq(0),
            &Appliers::for_profile(&root),
            usize::MAX
        ),
        Err(ReplayError::HeadBeyondBatches { .. })
    ));
    drop(served);
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&root);
}

/// The October pilot's lost edit over the real wire: nothing listens at the authority's
/// address for well past the lag bound, so the write must never be reported durable; when
/// the authority comes up on that address, the same write becomes durable.
#[test]
fn pilot_lost_edit_over_http_a_write_is_never_durable_while_the_authority_is_unreachable() {
    let addr = {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        probe.local_addr().unwrap()
    };
    let dir = temp_dir("http-pilot");
    let file_sink = open_sink(&dir);
    let sink = Arc::new(HttpSink::new(HttpSinkConfig {
        timeout: Duration::from_millis(500),
        ..HttpSinkConfig::new(format!("http://{addr}/journal"))
    }));
    let journal = start(
        sink,
        0,
        JournalConfig {
            lag_bound: Duration::from_millis(300),
            retry_max: Duration::from_millis(100),
            ..fast_config()
        },
    );
    let seq = journal
        .append(&put_record(
            "graphs/g/documents/d/document.json",
            b"{\"edit\":\"keep me\"}",
        ))
        .unwrap();
    let mut wait = journal.durable(seq);
    assert!(resolve_within(&mut wait, Duration::from_millis(1500)).is_none());
    assert!(journal.durable_seq() < seq);
    assert!(wait_until(Duration::from_secs(2), || journal
        .status()
        .lagging));
    assert!(matches!(journal.admission(), Admission::Lagging { .. }));
    assert_eq!(file_sink.head(), JournalSeq(0));
    let served = serve_on(addr, Receiver::new(file_sink.clone()));
    assert_eq!(
        resolve_within(&mut wait, Duration::from_secs(10)),
        Some(DurableAck::Committed)
    );
    assert!(file_sink.head() >= seq);
    journal.shutdown();
    drop(served);
    let _ = fs::remove_dir_all(&dir);
}
