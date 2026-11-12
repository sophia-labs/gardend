//! The checkpoint pointer: which manifest is a graph's current checkpoint.
//! It lives outside the object store (the graph's Durable Object in
//! production, design section 4.1 `pointer` and `checkpoints`), and a
//! checkpoint exists only once a compare-and-set on it commits
//! (`docs/object-plane.md`, "The pointer protocol").
//!
//! A commit names the epoch and holder it writes for, the sequence of the
//! checkpoint it was taken against (`parent_seq`, 0 for none) and the new
//! manifest. It applies only if the epoch is the one admitted and the pointer
//! still names the parent; a repeat of the commit that is already current
//! answers with it (a retry after a lost reply). Nothing else moves the
//! pointer.

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

use fs4::fs_std::FileExt;
use serde::{Deserialize, Serialize};

use super::store::{http_agent, read_body, send_with_retries};

const POINTER_FILE_FORMAT: u32 = 1;
/// Committed checkpoints a file pointer remembers (newest first): the roots
/// garbage collection may keep.
const FILE_POINTER_HISTORY: usize = 64;
const POINTER_BODY_MAX: u64 = 1024 * 1024;

/// The current checkpoint, as the pointer holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PointerRecord {
    pub(crate) seq: u64,
    pub(crate) epoch: u64,
    pub(crate) manifest_key: String,
    pub(crate) manifest_b3: String,
    pub(crate) manifest_size: u64,
    pub(crate) journal_watermark: Option<u64>,
    pub(crate) committed_ms: u64,
}

/// One commit, as the cell sends it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CommitRequest {
    pub(crate) epoch: u64,
    pub(crate) holder: String,
    /// The sequence the pointer must hold for the commit to apply (0: none).
    pub(crate) parent_seq: u64,
    pub(crate) seq: u64,
    pub(crate) manifest_key: String,
    pub(crate) manifest_b3: String,
    pub(crate) manifest_size: u64,
    pub(crate) journal_watermark: Option<u64>,
}

impl CommitRequest {
    fn record(&self, committed_ms: u64) -> PointerRecord {
        PointerRecord {
            seq: self.seq,
            epoch: self.epoch,
            manifest_key: self.manifest_key.clone(),
            manifest_b3: self.manifest_b3.clone(),
            manifest_size: self.manifest_size,
            journal_watermark: self.journal_watermark,
            committed_ms,
        }
    }

    /// The commit is the one `record` already holds.
    fn is_current(&self, record: &PointerRecord) -> bool {
        record.seq == self.seq
            && record.epoch == self.epoch
            && record.manifest_key == self.manifest_key
            && record.manifest_b3 == self.manifest_b3
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Refusal {
    /// The epoch (or holder) is not the one admitted: this cell is fenced.
    Epoch,
    /// The pointer no longer names the parent.
    Stale,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CommitError {
    /// The pointer answered and said no; `current` is what it holds.
    Refused {
        reason: Refusal,
        current: Option<PointerRecord>,
    },
    /// No answer (or no usable one): nothing is known to have changed.
    Unavailable(String),
}

impl std::fmt::Display for CommitError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused { reason, current } => write!(
                formatter,
                "checkpoint commit refused ({reason:?}); the pointer holds {:?}",
                current.as_ref().map(|record| record.seq)
            ),
            Self::Unavailable(message) => {
                write!(formatter, "checkpoint pointer unavailable: {message}")
            }
        }
    }
}

pub(crate) trait CheckpointPointer: Send + Sync {
    /// The current checkpoint, or `None` before the first commit.
    fn read(&self) -> Result<Option<PointerRecord>, String>;

    /// The compare-and-set (see the module docs).
    fn commit(&self, request: &CommitRequest) -> Result<PointerRecord, CommitError>;

    /// Up to `limit` committed checkpoints, newest first: the roots garbage
    /// collection keeps.
    fn recent(&self, limit: usize) -> Result<Vec<PointerRecord>, String>;

    /// Where the pointer is, for log lines (never a credential).
    fn describe(&self) -> String;
}

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

// ----------------------------------------------------------------------- file

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PointerFile {
    format: u32,
    /// The newest epoch admitted; a commit from an older one is refused.
    epoch: u64,
    /// The holder admitted with `epoch`, once one has claimed or committed.
    holder: Option<String>,
    pointer: Option<PointerRecord>,
    /// Newest first, at most [`FILE_POINTER_HISTORY`].
    checkpoints: Vec<PointerRecord>,
}

/// The pointer as one JSON file, for tests and for a self-hosted cell.
/// Writes go through a sibling lock file (advisory, released when the process
/// dies) and a temp file renamed into place.
///
/// Epochs: a commit from a newer epoch than the file has seen admits that
/// epoch (newest boot wins); [`FilePointer::claim`] admits one without
/// committing, which is what the graph's Durable Object does when it starts a
/// cell.
#[derive(Debug)]
pub(crate) struct FilePointer {
    path: PathBuf,
    local: Mutex<()>,
}

impl FilePointer {
    pub(crate) fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            local: Mutex::new(()),
        }
    }

    /// Admit `epoch` held by `holder`, fencing every older epoch. Refused if a
    /// newer epoch is already admitted.
    pub(crate) fn claim(&self, epoch: u64, holder: &str) -> Result<(), String> {
        self.update(|file| {
            if epoch < file.epoch {
                return Err(format!(
                    "epoch {epoch} cannot claim: epoch {} is already admitted",
                    file.epoch
                ));
            }
            file.epoch = epoch;
            file.holder = Some(holder.to_string());
            Ok(((), true))
        })
    }

    fn lock_path(&self) -> PathBuf {
        let name = self
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "pointer".into());
        self.path.with_file_name(format!(".{name}.lock"))
    }

    fn load(&self) -> Result<PointerFile, String> {
        match fs::read(&self.path) {
            Ok(bytes) => {
                let file: PointerFile = serde_json::from_slice(&bytes)
                    .map_err(|error| format!("read pointer {}: {error}", self.path.display()))?;
                if file.format != POINTER_FILE_FORMAT {
                    return Err(format!(
                        "pointer {} has format {}, not {POINTER_FILE_FORMAT}",
                        self.path.display(),
                        file.format
                    ));
                }
                Ok(file)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(PointerFile {
                format: POINTER_FILE_FORMAT,
                ..PointerFile::default()
            }),
            Err(error) => Err(format!("read pointer {}: {error}", self.path.display())),
        }
    }

    fn store(&self, file: &PointerFile) -> Result<(), String> {
        let bytes =
            serde_json::to_vec_pretty(file).map_err(|error| format!("encode pointer: {error}"))?;
        let name = self
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "pointer".into());
        let temp = self
            .path
            .with_file_name(format!(".{name}.tmp-{}", std::process::id()));
        let result = (|| -> Result<(), String> {
            let mut handle = fs::File::create(&temp)
                .map_err(|error| format!("create {}: {error}", temp.display()))?;
            handle
                .write_all(&bytes)
                .and_then(|()| crate::storage_atomic::traced_sync(&handle, "checkpoint_pointer"))
                .map_err(|error| format!("write {}: {error}", temp.display()))?;
            drop(handle);
            fs::rename(&temp, &self.path)
                .map_err(|error| format!("rename {}: {error}", self.path.display()))
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        } else if let Some(parent) = self.path.parent() {
            if let Ok(dir) = fs::File::open(parent) {
                let _ = dir.sync_all();
            }
        }
        result
    }

    /// Run `change` on the file under both locks; it returns its answer and
    /// whether to write the file back.
    fn update<T>(
        &self,
        change: impl FnOnce(&mut PointerFile) -> Result<(T, bool), String>,
    ) -> Result<T, String> {
        let _local = self
            .local
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("create {}: {error}", parent.display()))?;
        }
        let lock_path = self.lock_path();
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|error| format!("open {}: {error}", lock_path.display()))?;
        lock.lock_exclusive()
            .map_err(|error| format!("lock {}: {error}", lock_path.display()))?;
        let mut file = self.load()?;
        let (answer, write) = change(&mut file)?;
        if write {
            self.store(&file)?;
        }
        drop(lock);
        Ok(answer)
    }
}

impl CheckpointPointer for FilePointer {
    fn read(&self) -> Result<Option<PointerRecord>, String> {
        let _local = self
            .local
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Ok(self.load()?.pointer)
    }

    fn commit(&self, request: &CommitRequest) -> Result<PointerRecord, CommitError> {
        let mut refusal: Option<(Refusal, Option<PointerRecord>)> = None;
        let committed = self
            .update(|file| {
                if let Some(current) = &file.pointer {
                    if request.is_current(current) {
                        return Ok((Some(current.clone()), false));
                    }
                }
                let holder_differs = request.epoch == file.epoch
                    && file
                        .holder
                        .as_ref()
                        .is_some_and(|holder| holder != &request.holder);
                if request.epoch < file.epoch || holder_differs {
                    refusal = Some((Refusal::Epoch, file.pointer.clone()));
                    return Ok((None, false));
                }
                let current_seq = file.pointer.as_ref().map_or(0, |record| record.seq);
                if current_seq != request.parent_seq || request.seq <= request.parent_seq {
                    refusal = Some((Refusal::Stale, file.pointer.clone()));
                    return Ok((None, false));
                }
                let record = request.record(now_ms());
                file.epoch = request.epoch;
                file.holder = Some(request.holder.clone());
                file.pointer = Some(record.clone());
                file.checkpoints.insert(0, record.clone());
                file.checkpoints.truncate(FILE_POINTER_HISTORY);
                Ok((Some(record), true))
            })
            .map_err(CommitError::Unavailable)?;
        match (committed, refusal) {
            (Some(record), _) => Ok(record),
            (None, Some((reason, current))) => Err(CommitError::Refused { reason, current }),
            (None, None) => Err(CommitError::Unavailable(
                "the pointer gave no answer".into(),
            )),
        }
    }

    fn recent(&self, limit: usize) -> Result<Vec<PointerRecord>, String> {
        let _local = self
            .local
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut checkpoints = self.load()?.checkpoints;
        checkpoints.truncate(limit);
        Ok(checkpoints)
    }

    fn describe(&self) -> String {
        format!("pointer file {}", self.path.display())
    }
}

// ----------------------------------------------------------------------- HTTP

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct PointerAnswer {
    pub(crate) pointer: Option<PointerRecord>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct RefusalAnswer {
    pub(crate) refused: Refusal,
    pub(crate) pointer: Option<PointerRecord>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct CheckpointsAnswer {
    pub(crate) checkpoints: Vec<PointerRecord>,
}

/// The pointer protocol over HTTP (`docs/object-plane.md`): `GET {url}`,
/// `POST {url}/commit`, `GET {url}/checkpoints?limit=N`.
pub(crate) struct HttpPointer {
    url: String,
    token: Option<String>,
    agent: ureq::Agent,
}

impl HttpPointer {
    pub(crate) fn new(url: &str, token: Option<String>) -> Result<Self, String> {
        let url = url.trim().trim_end_matches('/').to_string();
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return Err(format!("{url:?} is not an http(s) URL"));
        }
        Ok(Self {
            url,
            token,
            agent: http_agent(),
        })
    }

    fn authorize<B>(&self, request: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        match &self.token {
            Some(token) => request.header("Authorization", format!("Bearer {token}")),
            None => request,
        }
    }
}

impl CheckpointPointer for HttpPointer {
    fn read(&self) -> Result<Option<PointerRecord>, String> {
        let what = "GET checkpoint pointer";
        let mut response =
            send_with_retries(what, || self.authorize(self.agent.get(&self.url)).call())?;
        match response.status().as_u16() {
            200 => {
                let body = read_body(&mut response, what, POINTER_BODY_MAX)?;
                serde_json::from_slice::<PointerAnswer>(&body)
                    .map(|answer| answer.pointer)
                    .map_err(|error| format!("{what}: {error}"))
            }
            status => Err(format!("{what}: HTTP {status}")),
        }
    }

    fn commit(&self, request: &CommitRequest) -> Result<PointerRecord, CommitError> {
        let what = "POST checkpoint commit";
        let url = format!("{}/commit", self.url);
        let body = serde_json::to_vec(request)
            .map_err(|error| CommitError::Unavailable(format!("{what}: {error}")))?;
        // A commit is idempotent (a repeat of the current one answers with
        // it), so a lost reply is retried like any other failure.
        let mut response = send_with_retries(what, || {
            self.authorize(self.agent.post(&url))
                .header("Content-Type", "application/json")
                .send(&body[..])
        })
        .map_err(CommitError::Unavailable)?;
        let status = response.status().as_u16();
        let answer =
            read_body(&mut response, what, POINTER_BODY_MAX).map_err(CommitError::Unavailable)?;
        match status {
            200 => serde_json::from_slice::<PointerAnswer>(&answer)
                .map_err(|error| CommitError::Unavailable(format!("{what}: {error}")))?
                .pointer
                .ok_or_else(|| CommitError::Unavailable(format!("{what}: 200 without a pointer"))),
            409 => {
                let refusal: RefusalAnswer = serde_json::from_slice(&answer)
                    .map_err(|error| CommitError::Unavailable(format!("{what}: 409: {error}")))?;
                Err(CommitError::Refused {
                    reason: refusal.refused,
                    current: refusal.pointer,
                })
            }
            status => Err(CommitError::Unavailable(format!("{what}: HTTP {status}"))),
        }
    }

    fn recent(&self, limit: usize) -> Result<Vec<PointerRecord>, String> {
        let what = "GET checkpoint list";
        let url = format!("{}/checkpoints", self.url);
        let limit = limit.to_string();
        let mut response = send_with_retries(what, || {
            self.authorize(self.agent.get(&url))
                .query("limit", &limit)
                .call()
        })?;
        match response.status().as_u16() {
            200 => {
                let body = read_body(&mut response, what, POINTER_BODY_MAX)?;
                serde_json::from_slice::<CheckpointsAnswer>(&body)
                    .map(|answer| answer.checkpoints)
                    .map_err(|error| format!("{what}: {error}"))
            }
            status => Err(format!("{what}: HTTP {status}")),
        }
    }

    fn describe(&self) -> String {
        format!("checkpoint pointer at {}", self.url)
    }
}
