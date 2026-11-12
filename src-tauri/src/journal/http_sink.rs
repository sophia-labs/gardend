//! A journal sink over HTTP: the client side of the protocol a graph's Durable Object
//! serves (`docs/journal.md`, "The HTTP sink protocol", is the specification; the
//! receiving end is written from it).
//!
//! In short, under a base URL `B`:
//!
//! * `POST B/batches`: append one batch. Headers carry the fence (`x-garden-epoch`,
//!   `x-garden-holder`), the range (`x-garden-first-seq`, `x-garden-last-seq`), the SHA-256
//!   of the body (`x-garden-sha256`) and the seal time; the body is the batch bytes.
//!   `200 {"status": "committed" | "duplicate" | "covered"}`; `409 {"error": "epoch"}` is
//!   terminal; `409 {"error": "conflict"}` is terminal; 408, 429 and 5xx are retried.
//! * A batch above the request size travels in parts first:
//!   `PUT B/batches/{first_seq}/parts/{index}`, then the `POST` with `x-garden-parts: n`
//!   and an empty body.
//! * `GET B/batches?after=N&max_bytes=M`: a page of whole batches, each framed as
//!   `[u32 LE meta length][meta JSON][batch bytes]`; head, floor and "more" in headers.
//! * `POST B/truncate` with `{"through": W}`: drop batches covered by checkpoint `W`.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::sink::{sha256_hex, AppendOutcome, Batch, Fence, JournalSink, ReadPage, SinkError};
use crate::durable_plane::JournalSeq;

/// The protocol version every request carries in [`H_PROTOCOL`].
pub(crate) const PROTOCOL_VERSION: &str = "1";
pub(crate) const H_PROTOCOL: &str = "x-garden-journal";
pub(crate) const H_EPOCH: &str = "x-garden-epoch";
pub(crate) const H_HOLDER: &str = "x-garden-holder";
pub(crate) const H_FIRST: &str = "x-garden-first-seq";
pub(crate) const H_LAST: &str = "x-garden-last-seq";
pub(crate) const H_SHA256: &str = "x-garden-sha256";
pub(crate) const H_SEALED_MS: &str = "x-garden-sealed-ms";
pub(crate) const H_PARTS: &str = "x-garden-parts";
pub(crate) const H_PART_SHA256: &str = "x-garden-part-sha256";
pub(crate) const H_HEAD: &str = "x-garden-head";
pub(crate) const H_FLOOR: &str = "x-garden-floor";
pub(crate) const H_MORE: &str = "x-garden-more";
pub(crate) const BATCH_CONTENT_TYPE: &str = "application/vnd.garden.journal-batch";
pub(crate) const PAGE_CONTENT_TYPE: &str = "application/vnd.garden.journal-page";
/// The largest request body the client sends; a bigger batch travels in parts. A Durable
/// Object holds 128 MB and a request may carry 100 MB; a row holds at most 2 MB, so the
/// receiver stores a batch as rows of at most 1 MiB either way.
pub(crate) const DEFAULT_MAX_REQUEST_BYTES: usize = 8 * 1024 * 1024;
/// The most a small answer (JSON) may be.
const ANSWER_LIMIT: u64 = 64 * 1024;

/// One batch's description in a read page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PageMeta {
    pub(crate) first_seq: u64,
    pub(crate) last_seq: u64,
    pub(crate) epoch: u64,
    pub(crate) sha256: String,
    pub(crate) sealed_ms: u64,
    pub(crate) len: u64,
}

/// Frame batches as a read page: per batch `[u32 LE meta length][meta JSON][bytes]`.
pub(crate) fn encode_page(batches: &[Batch]) -> Vec<u8> {
    let mut out = Vec::new();
    for batch in batches {
        let meta = PageMeta {
            first_seq: batch.first_seq.0,
            last_seq: batch.last_seq.0,
            epoch: batch.epoch,
            sha256: batch.digest(),
            sealed_ms: batch.sealed_ms,
            len: batch.bytes.len() as u64,
        };
        let meta = serde_json::to_vec(&meta).unwrap_or_default();
        out.extend_from_slice(&(meta.len() as u32).to_le_bytes());
        out.extend_from_slice(&meta);
        out.extend_from_slice(&batch.bytes);
    }
    out
}

/// Read a page, checking every batch against its SHA-256.
pub(crate) fn decode_page(bytes: &[u8]) -> Result<Vec<Batch>, SinkError> {
    let mut batches = Vec::new();
    let mut position = 0usize;
    while position < bytes.len() {
        let rest = &bytes[position..];
        if rest.len() < 4 {
            return Err(SinkError::Corrupt(format!(
                "page ends inside a length at byte {position}"
            )));
        }
        let meta_len = u32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
        let rest = &rest[4..];
        if rest.len() < meta_len {
            return Err(SinkError::Corrupt(format!(
                "page ends inside a description at byte {position}"
            )));
        }
        let meta: PageMeta = serde_json::from_slice(&rest[..meta_len]).map_err(|error| {
            SinkError::Corrupt(format!("page description at byte {position}: {error}"))
        })?;
        let rest = &rest[meta_len..];
        let len = usize::try_from(meta.len)
            .map_err(|_| SinkError::Corrupt(format!("batch of {} bytes", meta.len)))?;
        if rest.len() < len {
            return Err(SinkError::Corrupt(format!(
                "page ends inside batch {}..={}",
                meta.first_seq, meta.last_seq
            )));
        }
        let body = rest[..len].to_vec();
        if sha256_hex(&body) != meta.sha256 {
            return Err(SinkError::Corrupt(format!(
                "batch {}..={} fails its sha256",
                meta.first_seq, meta.last_seq
            )));
        }
        batches.push(Batch {
            first_seq: JournalSeq(meta.first_seq),
            last_seq: JournalSeq(meta.last_seq),
            epoch: meta.epoch,
            sealed_ms: meta.sealed_ms,
            bytes: body,
        });
        position += 4 + meta_len + len;
    }
    Ok(batches)
}

/// Where and how the HTTP sink talks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HttpSinkConfig {
    /// The base URL `B`, for example `http://authority.internal/journal`.
    pub(crate) base_url: String,
    /// Sent as `authorization: Bearer <capability>` when set.
    pub(crate) capability: Option<String>,
    /// The whole-request timeout. A timed-out append is retried; the retry is idempotent.
    pub(crate) timeout: Duration,
    /// Batches above this many bytes travel in parts.
    pub(crate) max_request_bytes: usize,
}

impl HttpSinkConfig {
    pub(crate) fn new(base_url: impl Into<String>) -> HttpSinkConfig {
        HttpSinkConfig {
            base_url: base_url.into(),
            capability: None,
            timeout: Duration::from_secs(10),
            max_request_bytes: DEFAULT_MAX_REQUEST_BYTES,
        }
    }
}

/// The client of the journal protocol.
pub(crate) struct HttpSink {
    config: HttpSinkConfig,
    agent: ureq::Agent,
}

/// What came back from one request.
struct Answer {
    status: u16,
    body: Vec<u8>,
    head: Option<u64>,
    floor: Option<u64>,
    more: bool,
}

impl Answer {
    fn json(&self) -> Option<Value> {
        serde_json::from_slice(&self.body).ok()
    }

    fn field(&self, key: &str) -> Option<String> {
        self.json()?.get(key)?.as_str().map(str::to_string)
    }

    fn detail(&self) -> String {
        let text = String::from_utf8_lossy(&self.body);
        let text = text.trim();
        if text.chars().count() > 300 {
            format!(
                "HTTP {}: {}…",
                self.status,
                text.chars().take(300).collect::<String>()
            )
        } else {
            format!("HTTP {}: {text}", self.status)
        }
    }

    /// A refusal of the fence.
    fn fenced(&self) -> SinkError {
        SinkError::Fenced {
            current: self
                .json()
                .and_then(|value| value.get("epoch").and_then(Value::as_u64)),
            detail: self.detail(),
        }
    }
}

fn header_u64(headers: &ureq::http::HeaderMap, name: &str) -> Option<u64> {
    headers.get(name)?.to_str().ok()?.trim().parse().ok()
}

fn retryable_status(status: u16) -> bool {
    matches!(status, 408 | 425 | 429 | 500..=599)
}

impl HttpSink {
    pub(crate) fn new(config: HttpSinkConfig) -> HttpSink {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(config.timeout))
            .proxy(None)
            .build()
            .into();
        let base_url = config.base_url.trim_end_matches('/').to_string();
        HttpSink {
            config: HttpSinkConfig { base_url, ..config },
            agent,
        }
    }

    /// The headers every request carries.
    fn common<B>(&self, request: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        let request = request.header(H_PROTOCOL, PROTOCOL_VERSION);
        match &self.config.capability {
            Some(capability) => request.header("authorization", format!("Bearer {capability}")),
            None => request,
        }
    }

    fn fenced<B>(
        &self,
        request: ureq::RequestBuilder<B>,
        fence: &Fence,
    ) -> ureq::RequestBuilder<B> {
        self.common(request)
            .header(H_EPOCH, fence.epoch.to_string())
            .header(H_HOLDER, fence.holder.as_str())
    }

    fn answer(
        &self,
        result: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
        what: &str,
        limit: u64,
    ) -> Result<Answer, SinkError> {
        let mut response =
            result.map_err(|error| SinkError::Unavailable(format!("{what}: {error}")))?;
        let status = response.status().as_u16();
        let head = header_u64(response.headers(), H_HEAD);
        let floor = header_u64(response.headers(), H_FLOOR);
        let more = header_u64(response.headers(), H_MORE) == Some(1);
        let body = response
            .body_mut()
            .with_config()
            .limit(limit)
            .read_to_vec()
            .map_err(|error| {
                SinkError::Unavailable(format!("{what}: reading the answer: {error}"))
            })?;
        Ok(Answer {
            status,
            body,
            head,
            floor,
            more,
        })
    }

    /// Stage the parts of a batch above the request size.
    fn put_parts(&self, fence: &Fence, batch: &Batch, digest: &str) -> Result<usize, SinkError> {
        let size = self.config.max_request_bytes.max(1);
        let mut count = 0usize;
        for (index, part) in batch.bytes.chunks(size).enumerate() {
            let url = format!(
                "{}/batches/{}/parts/{index}",
                self.config.base_url, batch.first_seq.0
            );
            let request = self
                .fenced(self.agent.put(url.as_str()), fence)
                .header(H_SHA256, digest)
                .header(H_PART_SHA256, sha256_hex(part))
                .content_type(BATCH_CONTENT_TYPE);
            let answer = self.answer(request.send(part), &format!("PUT {url}"), ANSWER_LIMIT)?;
            match answer.status {
                200 => {}
                409 if answer.field("error").as_deref() == Some("epoch") => {
                    return Err(answer.fenced())
                }
                413 => {
                    return Err(SinkError::TooLarge(format!(
                        "PUT {url}: {}",
                        answer.detail()
                    )))
                }
                status if retryable_status(status) => {
                    return Err(SinkError::Unavailable(answer.detail()))
                }
                _ => {
                    return Err(SinkError::Conflict(format!(
                        "PUT {url}: {}",
                        answer.detail()
                    )))
                }
            }
            count += 1;
        }
        Ok(count)
    }
}

impl JournalSink for HttpSink {
    fn append(&self, fence: &Fence, batch: &Batch) -> Result<AppendOutcome, SinkError> {
        let digest = batch.digest();
        let parts = if batch.bytes.len() > self.config.max_request_bytes {
            Some(self.put_parts(fence, batch, &digest)?)
        } else {
            None
        };
        let url = format!("{}/batches", self.config.base_url);
        let request = self
            .fenced(self.agent.post(url.as_str()), fence)
            .header(H_FIRST, batch.first_seq.0.to_string())
            .header(H_LAST, batch.last_seq.0.to_string())
            .header(H_SHA256, digest.as_str())
            .header(H_SEALED_MS, batch.sealed_ms.to_string())
            .content_type(BATCH_CONTENT_TYPE);
        let sent = match parts {
            Some(count) => request.header(H_PARTS, count.to_string()).send(&b""[..]),
            None => request.send(&batch.bytes[..]),
        };
        let answer = self.answer(sent, &format!("POST {url}"), ANSWER_LIMIT)?;
        let error = answer.field("error");
        match answer.status {
            200 => match answer.field("status").as_deref() {
                Some("committed") => Ok(AppendOutcome::Committed),
                Some("duplicate") => Ok(AppendOutcome::Duplicate),
                Some("covered") => Ok(AppendOutcome::Covered),
                _ => Err(SinkError::Conflict(format!(
                    "POST {url} answered 200 without a status this gardend knows: {}",
                    answer.detail()
                ))),
            },
            409 if error.as_deref() == Some("epoch") => Err(answer.fenced()),
            409 => Err(SinkError::Conflict(answer.detail())),
            413 => Err(SinkError::TooLarge(format!(
                "POST {url}: {}",
                answer.detail()
            ))),
            // The body was damaged on the way, or parts went missing: send it again.
            400 if matches!(error.as_deref(), Some("digest") | Some("parts")) => {
                Err(SinkError::Unavailable(answer.detail()))
            }
            status if retryable_status(status) => Err(SinkError::Unavailable(answer.detail())),
            _ => Err(SinkError::Conflict(format!(
                "POST {url}: {}",
                answer.detail()
            ))),
        }
    }

    fn read_after(&self, after: JournalSeq, max_bytes: usize) -> Result<ReadPage, SinkError> {
        let url = format!("{}/batches", self.config.base_url);
        let request = self
            .common(self.agent.get(url.as_str()))
            .query("after", after.0.to_string())
            .query("max_bytes", max_bytes.to_string());
        // A page holds at least one whole batch, which may be larger than `max_bytes`.
        let limit = (max_bytes as u64).saturating_mul(2).max(512 * 1024 * 1024);
        let answer = self.answer(request.call(), &format!("GET {url}"), limit)?;
        match answer.status {
            200 => {}
            status if retryable_status(status) => {
                return Err(SinkError::Unavailable(answer.detail()))
            }
            _ => {
                return Err(SinkError::Conflict(format!(
                    "GET {url}: {}",
                    answer.detail()
                )))
            }
        }
        let (Some(head), Some(floor)) = (answer.head, answer.floor) else {
            return Err(SinkError::Conflict(format!(
                "GET {url} answered without {H_HEAD} and {H_FLOOR}"
            )));
        };
        Ok(ReadPage {
            batches: decode_page(&answer.body)?,
            head: JournalSeq(head),
            floor: JournalSeq(floor),
            more: answer.more,
        })
    }

    fn truncate(&self, fence: &Fence, through: JournalSeq) -> Result<(), SinkError> {
        let url = format!("{}/truncate", self.config.base_url);
        let request = self
            .fenced(self.agent.post(url.as_str()), fence)
            .content_type("application/json");
        let body = serde_json::json!({ "through": through.0 }).to_string();
        let answer = self.answer(request.send(body), &format!("POST {url}"), ANSWER_LIMIT)?;
        match answer.status {
            200 => Ok(()),
            409 if answer.field("error").as_deref() == Some("epoch") => Err(answer.fenced()),
            status if retryable_status(status) => Err(SinkError::Unavailable(answer.detail())),
            _ => Err(SinkError::Conflict(format!(
                "POST {url}: {}",
                answer.detail()
            ))),
        }
    }
}
