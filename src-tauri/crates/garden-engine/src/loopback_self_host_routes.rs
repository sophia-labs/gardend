//! The self-host HTTP surface (see `loopback_self_host` for the knobs).
//!
//! Installed only while self-host is active, as the router's fallback, so it
//! never shadows an API route: a path the API answers is answered by the API,
//! exactly as before. What reaches the fallback:
//!
//! - `GET /self-host.json`: `{"kind":"gardend-self-host","version",
//!   "auth":"cloudflare-access"|"key","user":{"email"}|null,
//!   "services":{"choreograph":{"configured","state"}}}`, public; `user` is
//!   filled when a valid Access token for a person came with the request;
//!   `services` names every local service gardend knows of (Choreograph
//!   always) and its state (`unconfigured`, `stopped`, `running`,
//!   `restarting`, `error` or `unavailable`, which carries a `reason`: what
//!   this computer lacks, such as Node.js) and, when configured, `enabled`
//!   (whether gardend starts it at boot), so the UI knows whether chat is
//!   there.
//! - the UI build (`GARDEN_UI_DIR`, or `ui/` next to the binary): a file that
//!   exists is served; a browser navigation (`Sec-Fetch-Mode: navigate`, or
//!   `Accept: text/html`) to a path with no file gets `index.html`; anything
//!   else gets the router's ordinary empty 404. Hashed build assets
//!   (`assets/<name>-<hash>.<ext>`) are `immutable`; everything else,
//!   `index.html` included, is `no-cache` with an `ETag`.
//!
//! [`access_signing_key_middleware`] runs ahead of every handler when Access
//! is configured, so the synchronous auth checks always find the signing key
//! a token names (fetched on first use and after Cloudflare rotates keys).

use crate::{
    local_service_host::CHOREOGRAPH_SERVICE_ID,
    loopback_self_host::{access_jwt, SelfHost},
    loopback_state::LoopbackState,
};
use axum::{
    body::Body,
    extract::{Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::UNIX_EPOCH,
};

pub const SELF_HOST_JSON_PATH: &str = "/self-host.json";
pub const IMMUTABLE: &str = "public, max-age=31536000, immutable";
const NO_CACHE: &str = "no-cache";

/// Fetch the Access signing key a request's token names before any handler
/// verifies it (handlers verify synchronously against the cached keys).
pub async fn access_signing_key_middleware(
    State(state): State<Arc<LoopbackState>>,
    request: Request,
    next: Next,
) -> Response {
    if let Some(access) = state.self_host.access() {
        if let Some(jwt) = access_jwt(request.headers()).map(str::to_string) {
            access.ensure_signing_key(&jwt).await;
        }
    }
    next.run(request).await
}

/// The router fallback while self-host is active.
pub async fn self_host_fallback(
    State(state): State<Arc<LoopbackState>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if method != Method::GET && method != Method::HEAD {
        return not_found();
    }
    if uri.path() == SELF_HOST_JSON_PATH {
        return self_host_json(&state, &headers).await;
    }
    // Public mode: the MCP server card where SEP-2127 puts it (`/mcp` is the
    // only route under `/mcp`, so the path reaches this fallback).
    if uri.path() == crate::public_mode::SERVER_CARD_PATH {
        return match state
            .self_host
            .public()
            .and_then(|public| public.server_card())
        {
            Some(card) => {
                let mut response = Json(card.clone()).into_response();
                response
                    .headers_mut()
                    .insert(header::CACHE_CONTROL, HeaderValue::from_static(NO_CACHE));
                response
            }
            None => not_found(),
        };
    }
    // Public mode with a site: the site at `/`, the app under `/app/`.
    if let Some(site_dir) = state
        .self_host
        .public()
        .and_then(|public| public.site_dir())
    {
        return serve_public_site(site_dir, state.self_host.ui_dir(), uri.path(), &headers).await;
    }
    match state.self_host.ui_dir() {
        Some(ui_dir) => serve_ui(ui_dir, uri.path(), &headers).await,
        None => not_found(),
    }
}

/// The router's own answer to an unmatched path: 404, empty body.
fn not_found() -> Response {
    StatusCode::NOT_FOUND.into_response()
}

async fn self_host_json(state: &LoopbackState, headers: &HeaderMap) -> Response {
    let self_host: &SelfHost = &state.self_host;
    let user = match (self_host.access(), access_jwt(headers)) {
        (Some(access), Some(jwt)) => {
            access.ensure_signing_key(jwt).await;
            access.verify(jwt).ok().and_then(|grant| {
                grant
                    .email()
                    .map(|email| serde_json::json!({ "email": email }))
            })
        }
        _ => None,
    };
    let mut ids = state.services.service_ids(&state.app);
    ids.insert(CHOREOGRAPH_SERVICE_ID.to_string());
    let services: serde_json::Map<String, serde_json::Value> = ids
        .into_iter()
        .map(|service_id| {
            let status = state.services.status(&service_id, &state.app);
            let mut described =
                serde_json::json!({ "configured": status.configured, "state": status.state });
            if let Some(enabled) = status.enabled {
                // Whether gardend starts it at boot (`gardend service enable`).
                described["enabled"] = serde_json::Value::Bool(enabled);
            }
            if let Some(reason) = status.reason {
                // `unavailable`: what this computer lacks, in words for the
                // person (no paths), so the UI can say why chat is not there.
                described["reason"] = serde_json::Value::String(reason);
            }
            (service_id, described)
        })
        .collect();
    let mut described = serde_json::json!({
        "kind": "gardend-self-host",
        "version": env!("CARGO_PKG_VERSION"),
        "auth": self_host.auth_mode(),
        "user": user,
        "services": services,
    });
    if let Some(public) = self_host.public() {
        described["public"] = public.describe();
    }
    let mut response = Json(described).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

pub async fn serve_ui(ui_dir: &Path, path: &str, headers: &HeaderMap) -> Response {
    let Some(segments) = ui_relative_path(path) else {
        return not_found();
    };
    if !segments.is_empty() {
        let mut file = ui_dir.to_path_buf();
        file.extend(&segments);
        if let Some(response) = file_response(file, &segments.join("/"), headers).await {
            return response;
        }
        if !is_navigation(headers) {
            return not_found();
        }
    }
    file_response(ui_dir.join("index.html"), "index.html", headers)
        .await
        .unwrap_or_else(not_found)
}

/// Public mode with a site (`public_mode`): the app under [`crate::public_mode::APP_PATH`]
/// (its own SPA fallback), and everything else from the site: a file, a
/// folder's `index.html`, `/.well-known/...`. A path the site lacks but the
/// app has (an app built for `/` asks for `/assets/...`) is the app's file;
/// a page the site lacks is its `404.html` (status 404) when it has one.
async fn serve_public_site(
    site_dir: &Path,
    ui_dir: Option<&Path>,
    path: &str,
    headers: &HeaderMap,
) -> Response {
    let app = crate::public_mode::APP_PATH.trim_end_matches('/');
    if path == app {
        let mut response = StatusCode::PERMANENT_REDIRECT.into_response();
        response.headers_mut().insert(
            header::LOCATION,
            HeaderValue::from_static(crate::public_mode::APP_PATH),
        );
        return response;
    }
    if let Some(rest) = path.strip_prefix(app).filter(|rest| rest.starts_with('/')) {
        return match ui_dir {
            Some(ui_dir) => serve_ui(ui_dir, rest, headers).await,
            None => not_found(),
        };
    }
    let Some(segments) = site_relative_path(path) else {
        return not_found();
    };
    let relative = segments.join("/");
    let mut file = site_dir.to_path_buf();
    file.extend(&segments);
    let (file, relative) = if segments.is_empty() || file.is_dir() {
        (
            file.join("index.html"),
            if relative.is_empty() {
                "index.html".to_string()
            } else {
                format!("{relative}/index.html")
            },
        )
    } else {
        (file, relative)
    };
    // A page with a markdown twin (`index.html` and `index.md`): the twin for
    // a caller who prefers markdown or does not ask for HTML (an agent's
    // bare curl), the page for a browser; either way `Vary: Accept`.
    if let Some(stem) = relative.strip_suffix(".html") {
        let twin = file.with_extension("md");
        if twin.is_file() {
            let markdown = prefers_markdown(headers);
            let served = if markdown {
                file_response(twin, &format!("{stem}.md"), headers).await
            } else {
                file_response(file.clone(), &relative, headers).await
            };
            if let Some(mut response) = served {
                response
                    .headers_mut()
                    .insert(header::VARY, HeaderValue::from_static("Accept"));
                return response;
            }
        }
    }
    if let Some(response) = file_response(file, &relative, headers).await {
        return response;
    }
    if let (Some(ui_dir), Some(ui_segments)) = (ui_dir, ui_relative_path(path)) {
        if !ui_segments.is_empty() {
            let mut ui_file = ui_dir.to_path_buf();
            ui_file.extend(&ui_segments);
            if let Some(response) = file_response(ui_file, &ui_segments.join("/"), headers).await {
                return response;
            }
        }
    }
    if is_navigation(headers) {
        if let Some(mut response) =
            file_response(site_dir.join("404.html"), "404.html", &HeaderMap::new()).await
        {
            *response.status_mut() = StatusCode::NOT_FOUND;
            return response;
        }
    }
    not_found()
}

/// Whether a request would rather have markdown than HTML: it ranks
/// `text/markdown` at least as high as `text/html`, or does not ask for HTML
/// at all (`*/*`, no `Accept`).
fn prefers_markdown(headers: &HeaderMap) -> bool {
    let accept = headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let quality = |wanted: &[&str]| -> Option<f32> {
        accept
            .split(',')
            .filter_map(|entry| {
                let mut parts = entry.split(';');
                let media = parts.next()?.trim();
                if !wanted.contains(&media) {
                    return None;
                }
                let q = parts
                    .filter_map(|parameter| parameter.trim().strip_prefix("q="))
                    .find_map(|q| q.trim().parse::<f32>().ok())
                    .unwrap_or(1.0);
                Some(q)
            })
            .fold(None, |best: Option<f32>, q| {
                Some(best.map_or(q, |best| best.max(q)))
            })
    };
    let html = quality(&["text/html", "application/xhtml+xml"]).unwrap_or(0.0);
    let markdown = quality(&["text/markdown", "text/x-markdown"]).unwrap_or(0.0);
    html <= 0.0 || (markdown > 0.0 && markdown >= html)
}

/// [`ui_relative_path`], but a site may also serve `/.well-known/...`.
fn site_relative_path(path: &str) -> Option<Vec<String>> {
    match path.trim_start_matches('/').split_once('/') {
        Some((".well-known", rest)) => {
            let mut segments = vec![".well-known".to_string()];
            segments.extend(ui_relative_path(rest)?);
            Some(segments)
        }
        _ if path.trim_matches('/') == ".well-known" => Some(vec![".well-known".to_string()]),
        _ => ui_relative_path(path),
    }
}

/// A path segment, percent-decoded (as given when it does not decode).
pub fn decode_segment(segment: &str) -> String {
    percent_decode(segment).unwrap_or_else(|| segment.to_string())
}

fn is_navigation(headers: &HeaderMap) -> bool {
    let mode = headers
        .get("sec-fetch-mode")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let accept = headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    mode.eq_ignore_ascii_case("navigate") || accept.to_ascii_lowercase().contains("text/html")
}

/// The decoded path segments under the UI folder, or `None` for a path that
/// could leave it (`..`, dotfiles, separators or drive letters inside a
/// segment, bad percent-encoding).
pub fn ui_relative_path(path: &str) -> Option<Vec<String>> {
    let mut segments = Vec::new();
    for raw in path.split('/') {
        if raw.is_empty() {
            continue;
        }
        let segment = percent_decode(raw)?;
        if segment.starts_with('.') || segment.contains(['/', '\\', '\0', ':']) {
            return None;
        }
        segments.push(segment);
    }
    Some(segments)
}

fn percent_decode(input: &str) -> Option<String> {
    if !input.contains('%') {
        return Some(input.to_string());
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = input.get(index + 1..index + 3)?;
            if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return None;
            }
            out.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

async fn file_response(file: PathBuf, relative: &str, headers: &HeaderMap) -> Option<Response> {
    let (bytes, modified) = tokio::task::spawn_blocking(move || {
        let metadata = std::fs::metadata(&file).ok()?;
        if !metadata.is_file() {
            return None;
        }
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        std::fs::read(&file).ok().map(|bytes| (bytes, modified))
    })
    .await
    .ok()??;
    let etag = format!("\"{:x}-{:x}\"", bytes.len(), modified);
    let cache_control = if is_hashed_asset(relative) {
        IMMUTABLE
    } else {
        NO_CACHE
    };
    let unchanged = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|tags| {
            tags.split(',')
                .map(str::trim)
                .any(|tag| tag == "*" || tag.strip_prefix("W/").unwrap_or(tag) == etag)
        });
    let mut response = if unchanged {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        let mut response = Response::new(Body::from(bytes));
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static(content_type_for(relative)),
        );
        response
    };
    let response_headers = response.headers_mut();
    response_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control),
    );
    if let Ok(etag) = HeaderValue::from_str(&etag) {
        response_headers.insert(header::ETAG, etag);
    }
    response_headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    Some(response)
}

/// Vite's content-hashed output: `assets/<name>-<hash>.<ext>`, the hash at
/// least eight `[A-Za-z0-9_]` characters. A hash this misses is only served
/// `no-cache`, never stale.
pub fn is_hashed_asset(relative: &str) -> bool {
    let Some(rest) = relative.strip_prefix("assets/") else {
        return false;
    };
    let name = rest.rsplit('/').next().unwrap_or(rest);
    let Some((stem, _extension)) = name.rsplit_once('.') else {
        return false;
    };
    let Some((_, hash)) = stem.rsplit_once('-') else {
        return false;
    };
    hash.len() >= 8
        && hash
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn content_type_for(relative: &str) -> &'static str {
    let name = relative.rsplit('/').next().unwrap_or(relative);
    let extension = name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" | "cjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "webmanifest" => "application/manifest+json",
        "txt" => "text/plain; charset=utf-8",
        "md" | "markdown" => "text/markdown; charset=utf-8",
        "jsonld" => "application/ld+json",
        "geojson" => "application/geo+json",
        "ipynb" => "application/x-ipynb+json",
        "csv" => "text/csv; charset=utf-8",
        "ttl" => "text/turtle; charset=utf-8",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "wasm" => "application/wasm",
        "pdf" => "application/pdf",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        _ => "application/octet-stream",
    }
}
