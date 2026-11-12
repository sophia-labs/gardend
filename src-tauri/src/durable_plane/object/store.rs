//! The object transport: the few operations the object plane needs from
//! object storage, and two implementations (`docs/object-plane.md`, "The
//! object protocol").
//!
//! * [`DirObjectStore`]: real files under one directory, written by temp file
//!   and an atomic no-overwrite link. Used by the tests and usable for a
//!   self-hosted cell.
//! * [`HttpObjectStore`]: the small HTTP protocol a Worker route in front of R2
//!   serves. The container never holds R2 credentials; it holds a bearer
//!   capability the graph's Durable Object minted.
//!
//! Keys are relative to the graph generation's prefix (the route scopes it):
//! `m/…` manifests, `p/…` packs, `b/xx/…` blobs and chunks. Nothing is ever
//! overwritten: `put_if_absent` is the only write, so R2's one-write-per-second
//! per key never applies. `list` is for garbage collection only; no hot path
//! lists.

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// The most keys one `list` call returns (R2's own page size).
pub(crate) const LIST_PAGE_MAX: usize = 1000;
const HTTP_ATTEMPTS: u32 = 5;
const HTTP_TIMEOUT: Duration = Duration::from_secs(300);
/// The most a list answer may be (1,000 keys of under 200 bytes each).
const LIST_BODY_MAX: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PutOutcome {
    /// The object was written.
    Created,
    /// An object already held the key; it was not touched.
    Exists,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ObjectInfo {
    pub(crate) size: u64,
    /// When the object was written, in milliseconds since the Unix epoch (0
    /// when the store cannot say).
    pub(crate) uploaded_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ListedObject {
    pub(crate) key: String,
    pub(crate) size: u64,
    pub(crate) uploaded_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ListPage {
    /// Ascending by key.
    pub(crate) objects: Vec<ListedObject>,
    /// Pass back to continue after the last key; `None` at the end.
    pub(crate) cursor: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ByteRange {
    pub(crate) offset: u64,
    pub(crate) len: u64,
}

/// Object storage as the object plane uses it.
pub(crate) trait ObjectStore: Send + Sync {
    /// Write `body` under `key` unless an object already holds it.
    fn put_if_absent(&self, key: &str, body: &[u8]) -> Result<PutOutcome, String>;

    /// The object's bytes, or the `range` of them; `None` if absent. Refuses
    /// an object (or range) longer than `limit`.
    fn get(
        &self,
        key: &str,
        range: Option<ByteRange>,
        limit: u64,
    ) -> Result<Option<Vec<u8>>, String>;

    fn head(&self, key: &str) -> Result<Option<ObjectInfo>, String>;

    /// Remove the object; absent is not an error.
    fn delete(&self, key: &str) -> Result<(), String>;

    /// Up to `limit` keys starting with `prefix`, after `cursor`, ascending.
    /// Garbage collection only.
    fn list(&self, prefix: &str, cursor: Option<&str>, limit: usize) -> Result<ListPage, String>;

    /// Where the objects are, for log lines (never a credential).
    fn describe(&self) -> String;
}

impl<T: ObjectStore + ?Sized> ObjectStore for Arc<T> {
    fn put_if_absent(&self, key: &str, body: &[u8]) -> Result<PutOutcome, String> {
        (**self).put_if_absent(key, body)
    }

    fn get(
        &self,
        key: &str,
        range: Option<ByteRange>,
        limit: u64,
    ) -> Result<Option<Vec<u8>>, String> {
        (**self).get(key, range, limit)
    }

    fn head(&self, key: &str) -> Result<Option<ObjectInfo>, String> {
        (**self).head(key)
    }

    fn delete(&self, key: &str) -> Result<(), String> {
        (**self).delete(key)
    }

    fn list(&self, prefix: &str, cursor: Option<&str>, limit: usize) -> Result<ListPage, String> {
        (**self).list(prefix, cursor, limit)
    }

    fn describe(&self) -> String {
        (**self).describe()
    }
}

/// A key the plane may use: lowercase ASCII letters, digits, `/ . - _`; no
/// empty, `.` or `..` component; no component starting with `.` (the
/// directory store's temp files) and no key starting with `_` (the HTTP
/// protocol's `_list`).
pub(crate) fn validate_key(key: &str) -> Result<(), String> {
    let charset = key.bytes().all(|byte| {
        byte.is_ascii_lowercase()
            || byte.is_ascii_digit()
            || matches!(byte, b'/' | b'.' | b'-' | b'_')
    });
    let components = key
        .split('/')
        .all(|part| !part.is_empty() && part != ".." && !part.starts_with('.'));
    if key.is_empty() || key.len() > 512 || key.starts_with('_') || !charset || !components {
        return Err(format!("{key:?} is not an object key"));
    }
    Ok(())
}

/// A list prefix: empty, or the start of a valid key.
fn validate_prefix(prefix: &str) -> Result<(), String> {
    if prefix.is_empty() {
        return Ok(());
    }
    validate_key(prefix.trim_end_matches('/'))
        .map_err(|_| format!("{prefix:?} is not a key prefix"))
}

fn modified_ms(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

fn sync_dir(dir: &Path) {
    if let Ok(handle) = fs::File::open(dir) {
        let _ = handle.sync_all();
    }
}

// ------------------------------------------------------------------ directory

/// Objects as files under `root`, one file per key (`root/b/ab/abcd…`).
#[derive(Debug)]
pub(crate) struct DirObjectStore {
    root: PathBuf,
    puts: AtomicU64,
    created: AtomicU64,
    temp_counter: AtomicU64,
}

impl DirObjectStore {
    pub(crate) fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            puts: AtomicU64::new(0),
            created: AtomicU64::new(0),
            temp_counter: AtomicU64::new(0),
        }
    }

    /// Every `put_if_absent` call so far (an R2 Class A operation each).
    pub(crate) fn put_calls(&self) -> u64 {
        self.puts.load(Ordering::Relaxed)
    }

    /// Puts that wrote an object.
    pub(crate) fn created(&self) -> u64 {
        self.created.load(Ordering::Relaxed)
    }

    /// The file a key lives in.
    pub(crate) fn path(&self, key: &str) -> Result<PathBuf, String> {
        validate_key(key)?;
        let mut path = self.root.clone();
        for part in key.split('/') {
            path.push(part);
        }
        Ok(path)
    }

    fn walk(
        &self,
        dir: &Path,
        key_prefix: &str,
        out: &mut Vec<ListedObject>,
    ) -> Result<(), String> {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("list {}: {error}", dir.display())),
        };
        for entry in entries {
            let entry = entry.map_err(|error| format!("list {}: {error}", dir.display()))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let key = if key_prefix.is_empty() {
                name
            } else {
                format!("{key_prefix}/{name}")
            };
            let file_type = entry
                .file_type()
                .map_err(|error| format!("list {}: {error}", entry.path().display()))?;
            if file_type.is_dir() {
                self.walk(&entry.path(), &key, out)?;
            } else if file_type.is_file() && validate_key(&key).is_ok() {
                let meta = entry
                    .metadata()
                    .map_err(|error| format!("stat {}: {error}", entry.path().display()))?;
                out.push(ListedObject {
                    key,
                    size: meta.len(),
                    uploaded_ms: modified_ms(&meta),
                });
            }
        }
        Ok(())
    }
}

impl ObjectStore for DirObjectStore {
    fn put_if_absent(&self, key: &str, body: &[u8]) -> Result<PutOutcome, String> {
        let path = self.path(key)?;
        self.puts.fetch_add(1, Ordering::Relaxed);
        if fs::symlink_metadata(&path).is_ok() {
            return Ok(PutOutcome::Exists);
        }
        let parent = path
            .parent()
            .ok_or_else(|| format!("object path {} has no parent", path.display()))?;
        fs::create_dir_all(parent)
            .map_err(|error| format!("create {}: {error}", parent.display()))?;
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let temp = parent.join(format!(
            ".{name}.tmp-{}-{}",
            std::process::id(),
            self.temp_counter.fetch_add(1, Ordering::Relaxed)
        ));
        let result = (|| -> Result<PutOutcome, String> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)
                .map_err(|error| format!("create {}: {error}", temp.display()))?;
            file.write_all(body)
                .and_then(|()| crate::storage_atomic::traced_sync(&file, "object_store"))
                .map_err(|error| format!("write {}: {error}", temp.display()))?;
            drop(file);
            // A hard link never replaces an existing name: the atomic
            // put-if-absent. A filesystem without links falls back to a
            // checked rename; two writers of one content-addressed key write
            // the same bytes, so that race cannot change an object.
            match fs::hard_link(&temp, &path) {
                Ok(()) => Ok(PutOutcome::Created),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    Ok(PutOutcome::Exists)
                }
                Err(link_error) => {
                    if fs::symlink_metadata(&path).is_ok() {
                        return Ok(PutOutcome::Exists);
                    }
                    fs::rename(&temp, &path).map_err(|error| {
                        format!(
                            "store {} (link: {link_error}; rename: {error})",
                            path.display()
                        )
                    })?;
                    Ok(PutOutcome::Created)
                }
            }
        })();
        let _ = fs::remove_file(&temp);
        if matches!(result, Ok(PutOutcome::Created)) {
            sync_dir(parent);
            self.created.fetch_add(1, Ordering::Relaxed);
        }
        result
    }

    fn get(
        &self,
        key: &str,
        range: Option<ByteRange>,
        limit: u64,
    ) -> Result<Option<Vec<u8>>, String> {
        let path = self.path(key)?;
        let mut file = match fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("open {}: {error}", path.display())),
        };
        let mut out = Vec::new();
        match range {
            Some(range) => {
                if range.len > limit {
                    return Err(format!(
                        "{key}: a {}-byte range passes the limit {limit}",
                        range.len
                    ));
                }
                file.seek(SeekFrom::Start(range.offset))
                    .map_err(|error| format!("seek {}: {error}", path.display()))?;
                file.take(range.len)
                    .read_to_end(&mut out)
                    .map_err(|error| format!("read {}: {error}", path.display()))?;
                if (out.len() as u64) < range.len {
                    return Err(format!(
                        "{key}: range {range:?} passes the end of the object"
                    ));
                }
            }
            None => {
                file.take(limit.saturating_add(1))
                    .read_to_end(&mut out)
                    .map_err(|error| format!("read {}: {error}", path.display()))?;
                if out.len() as u64 > limit {
                    return Err(format!(
                        "{key}: the object is larger than the {limit} bytes expected"
                    ));
                }
            }
        }
        Ok(Some(out))
    }

    fn head(&self, key: &str) -> Result<Option<ObjectInfo>, String> {
        let path = self.path(key)?;
        match fs::metadata(&path) {
            Ok(meta) if meta.is_file() => Ok(Some(ObjectInfo {
                size: meta.len(),
                uploaded_ms: modified_ms(&meta),
            })),
            Ok(_) => Err(format!("{} is not an object file", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("stat {}: {error}", path.display())),
        }
    }

    fn delete(&self, key: &str) -> Result<(), String> {
        let path = self.path(key)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("delete {}: {error}", path.display())),
        }
    }

    fn list(&self, prefix: &str, cursor: Option<&str>, limit: usize) -> Result<ListPage, String> {
        validate_prefix(prefix)?;
        // Walk only the top-level directory the prefix names, when it names one.
        let mut objects = Vec::new();
        match prefix.split_once('/') {
            Some((top, _)) => self.walk(&self.root.join(top), top, &mut objects)?,
            None => self.walk(&self.root, "", &mut objects)?,
        }
        objects.retain(|object| {
            object.key.starts_with(prefix)
                && cursor.is_none_or(|cursor| object.key.as_str() > cursor)
        });
        objects.sort_by(|a, b| a.key.cmp(&b.key));
        let limit = limit.clamp(1, LIST_PAGE_MAX);
        let more = objects.len() > limit;
        objects.truncate(limit);
        let cursor = if more {
            objects.last().map(|object| object.key.clone())
        } else {
            None
        };
        Ok(ListPage { objects, cursor })
    }

    fn describe(&self) -> String {
        format!("objects under {}", self.root.display())
    }
}

// ----------------------------------------------------------------------- HTTP

/// The object protocol over HTTP (`docs/object-plane.md`): `PUT` with
/// `If-None-Match: *`, `GET` with an optional `Range`, `HEAD`, `DELETE`, and
/// `GET {base}/_list`. Retries transport failures and 408, 429, 500, 502, 503
/// and 504 with backoff; every request it repeats is idempotent.
pub(crate) struct HttpObjectStore {
    base: String,
    token: Option<String>,
    agent: ureq::Agent,
}

/// The agent both HTTP clients use: statuses are answers, not errors.
pub(crate) fn http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(HTTP_TIMEOUT))
        .user_agent(concat!("gardend/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

/// One request, retried while the answer is a transport failure or a
/// retryable status.
pub(crate) fn send_with_retries(
    what: &str,
    mut attempt: impl FnMut() -> Result<ureq::http::Response<ureq::Body>, ureq::Error>,
) -> Result<ureq::http::Response<ureq::Body>, String> {
    let mut delay = Duration::from_millis(200);
    let mut last = String::new();
    for round in 0..HTTP_ATTEMPTS {
        if round > 0 {
            std::thread::sleep(delay);
            delay = (delay * 2).min(Duration::from_secs(5));
        }
        match attempt() {
            Ok(response) => {
                let status = response.status().as_u16();
                if matches!(status, 408 | 429 | 500 | 502 | 503 | 504) {
                    last = format!("{what}: HTTP {status}");
                    continue;
                }
                return Ok(response);
            }
            Err(error) => last = format!("{what}: {error}"),
        }
    }
    Err(format!("{last} (gave up after {HTTP_ATTEMPTS} attempts)"))
}

/// Read a response body of at most `limit` bytes.
pub(crate) fn read_body(
    response: &mut ureq::http::Response<ureq::Body>,
    what: &str,
    limit: u64,
) -> Result<Vec<u8>, String> {
    response
        .body_mut()
        .with_config()
        .limit(limit)
        .read_to_vec()
        .map_err(|error| format!("{what}: reading the answer: {error}"))
}

pub(crate) fn header_u64(response: &ureq::http::Response<ureq::Body>, name: &str) -> Option<u64> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse().ok())
}

impl HttpObjectStore {
    pub(crate) fn new(base: &str, token: Option<String>) -> Result<Self, String> {
        let base = base.trim().trim_end_matches('/').to_string();
        if !(base.starts_with("https://") || base.starts_with("http://")) {
            return Err(format!("{base:?} is not an http(s) URL"));
        }
        Ok(Self {
            base,
            token,
            agent: http_agent(),
        })
    }

    fn url(&self, key: &str) -> Result<String, String> {
        validate_key(key)?;
        Ok(format!("{}/{key}", self.base))
    }

    fn authorize<B>(&self, request: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        match &self.token {
            Some(token) => request.header("Authorization", format!("Bearer {token}")),
            None => request,
        }
    }

    fn refused(what: &str, status: u16) -> String {
        match status {
            401 | 403 => format!("{what}: the object route refused the capability (HTTP {status})"),
            _ => format!("{what}: unexpected HTTP {status}"),
        }
    }
}

impl ObjectStore for HttpObjectStore {
    fn put_if_absent(&self, key: &str, body: &[u8]) -> Result<PutOutcome, String> {
        let url = self.url(key)?;
        let what = format!("PUT {key}");
        let response = send_with_retries(&what, || {
            self.authorize(self.agent.put(&url))
                .header("If-None-Match", "*")
                .header("Content-Type", "application/octet-stream")
                .send(body)
        })?;
        match response.status().as_u16() {
            200 | 201 | 204 => Ok(PutOutcome::Created),
            412 => Ok(PutOutcome::Exists),
            status => Err(Self::refused(&what, status)),
        }
    }

    fn get(
        &self,
        key: &str,
        range: Option<ByteRange>,
        limit: u64,
    ) -> Result<Option<Vec<u8>>, String> {
        let url = self.url(key)?;
        let what = format!("GET {key}");
        if let Some(range) = range {
            if range.len == 0 || range.len > limit {
                return Err(format!(
                    "{what}: a {}-byte range against the limit {limit}",
                    range.len
                ));
            }
        }
        let mut response = send_with_retries(&what, || {
            let request = self.authorize(self.agent.get(&url));
            match range {
                Some(range) => request
                    .header(
                        "Range",
                        format!("bytes={}-{}", range.offset, range.offset + range.len - 1),
                    )
                    .call(),
                None => request.call(),
            }
        })?;
        match (response.status().as_u16(), range) {
            (200, None) | (206, Some(_)) => {
                let body = read_body(&mut response, &what, limit.saturating_add(1))?;
                if body.len() as u64 > limit {
                    return Err(format!(
                        "{what}: the object is larger than the {limit} bytes expected"
                    ));
                }
                if let Some(range) = range {
                    if body.len() as u64 != range.len {
                        return Err(format!(
                            "{what}: asked for {range:?}, got {} bytes",
                            body.len()
                        ));
                    }
                }
                Ok(Some(body))
            }
            (200, Some(_)) => Err(format!("{what}: the route ignored the Range header")),
            (404, _) => Ok(None),
            (status, _) => Err(Self::refused(&what, status)),
        }
    }

    fn head(&self, key: &str) -> Result<Option<ObjectInfo>, String> {
        let url = self.url(key)?;
        let what = format!("HEAD {key}");
        let response = send_with_retries(&what, || self.authorize(self.agent.head(&url)).call())?;
        match response.status().as_u16() {
            200 => {
                let size = header_u64(&response, "x-object-size")
                    .or_else(|| header_u64(&response, "content-length"))
                    .ok_or_else(|| format!("{what}: the answer names no size"))?;
                Ok(Some(ObjectInfo {
                    size,
                    uploaded_ms: header_u64(&response, "x-uploaded-ms").unwrap_or(0),
                }))
            }
            404 => Ok(None),
            status => Err(Self::refused(&what, status)),
        }
    }

    fn delete(&self, key: &str) -> Result<(), String> {
        let url = self.url(key)?;
        let what = format!("DELETE {key}");
        let response = send_with_retries(&what, || self.authorize(self.agent.delete(&url)).call())?;
        match response.status().as_u16() {
            200 | 202 | 204 | 404 => Ok(()),
            status => Err(Self::refused(&what, status)),
        }
    }

    fn list(&self, prefix: &str, cursor: Option<&str>, limit: usize) -> Result<ListPage, String> {
        validate_prefix(prefix)?;
        let url = format!("{}/_list", self.base);
        let what = format!("LIST {prefix:?}");
        let limit = limit.clamp(1, LIST_PAGE_MAX).to_string();
        let mut response = send_with_retries(&what, || {
            let mut request = self
                .authorize(self.agent.get(&url))
                .query("prefix", prefix)
                .query("limit", &limit);
            if let Some(cursor) = cursor {
                request = request.query("cursor", cursor);
            }
            request.call()
        })?;
        match response.status().as_u16() {
            200 => {
                let body = read_body(&mut response, &what, LIST_BODY_MAX)?;
                serde_json::from_slice(&body).map_err(|error| format!("{what}: {error}"))
            }
            status => Err(Self::refused(&what, status)),
        }
    }

    fn describe(&self) -> String {
        format!("objects at {}", self.base)
    }
}
