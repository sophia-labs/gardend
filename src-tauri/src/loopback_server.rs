use crate::app_runtime::AppHandle;
use crate::app_runtime::Manager;
use crate::{
    cell_graph_boundary::CellGraphBoundary,
    clock::timestamp,
    local_jobs::LocalJobRegistry,
    local_service_host::LocalServiceHost,
    loopback_router::loopback_router,
    loopback_self_host::SelfHost,
    loopback_state::{LoopbackManifest, LoopbackState},
    loopback_token_grants::session_all_token_grant,
    paths::{jobs_dir, loopback_manifest_path},
    profile_service::ensure_profile,
    runtime_config::{init_self_heal_graphs_from_env, LOOPBACK_BIND_HOST, RUNTIME_PROFILE},
    storage::{display_path, write_secret_json},
};
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener},
    process,
    sync::Arc,
};
use uuid::Uuid;

pub(super) fn start_loopback_server(app: AppHandle) -> Result<LoopbackManifest, String> {
    // `setup_core` installs this before journal recovery. Reuse that exact
    // owner here so ingress, recovered work, and schedulers cannot disagree.
    let cell_graph = app.state::<Arc<CellGraphBoundary>>().inner().clone();
    ensure_profile(&app)?;
    // Container/headless overrides; defaults preserve desktop behavior
    // (127.0.0.1, OS-assigned port, per-run random token).
    init_self_heal_graphs_from_env();
    // Self-host knobs (GARDEN_UI_DIR, GARDEN_CF_ACCESS_*, GARDEN_ALLOWED_ORIGINS),
    // checked before anything binds or is written. None set: off, and the
    // server is exactly what it was without them.
    // Public mode (`<profile>/public.json`): listed graphs readable by anyone.
    // Never in a hosted cell, whatever its profile holds; only the headless
    // gardend reads it.
    let public = load_public_mode(&app, cell_graph.is_enabled())?;
    let self_host = Arc::new(SelfHost::from_env()?.with_public(
        public,
        std::env::var("GARDEN_PUBLIC_BASE_URL").ok().as_deref(),
    ));
    log_self_host(&self_host);
    let bind_ip: IpAddr = match std::env::var("GARDEN_LOOPBACK_HOST") {
        Ok(host) if !host.trim().is_empty() => host
            .trim()
            .parse()
            .map_err(|error| format!("parse GARDEN_LOOPBACK_HOST: {error}"))?,
        _ => IpAddr::V4(Ipv4Addr::LOCALHOST),
    };
    let bind_port: u16 = match std::env::var("GARDEN_LOOPBACK_PORT") {
        Ok(port) if !port.trim().is_empty() => port
            .trim()
            .parse()
            .map_err(|error| format!("parse GARDEN_LOOPBACK_PORT: {error}"))?,
        _ => 0,
    };
    // A cell on the object plane bound this address before hydrate and has answered `/health`
    // on it since (`cell_boot`): serve on that same socket, so no connection is ever refused.
    let listener = match crate::cell_boot::take_prebound_listener() {
        Some(listener) => listener,
        None => TcpListener::bind(SocketAddr::new(bind_ip, bind_port))
            .map_err(|error| format!("bind loopback API: {error}"))?,
    };
    listener
        .set_nonblocking(true)
        .map_err(|error| format!("configure loopback API socket: {error}"))?;
    let addr = listener
        .local_addr()
        .map_err(|error| format!("read loopback API address: {error}"))?;
    let token = match std::env::var("GARDEN_LOOPBACK_TOKEN") {
        Ok(token) if !token.trim().is_empty() => token.trim().to_string(),
        _ => Uuid::new_v4().simple().to_string(),
    };
    // Behind a gateway/proxy the cell's loopback address is meaningless to
    // clients — advertise the public base (e.g. https://gw/g/{graph}) when
    // the operator provides one.
    let api_url = match std::env::var("GARDEN_PUBLIC_BASE_URL") {
        Ok(base) if !base.trim().is_empty() => base.trim().trim_end_matches('/').to_string(),
        _ => format!("http://{LOOPBACK_BIND_HOST}:{}", addr.port()),
    };
    let mcp_url = format!("{api_url}/mcp");
    let openapi_url = format!("{api_url}/openapi.json");
    let manifest_path = loopback_manifest_path(&app)?;
    let jobs = Arc::new(LocalJobRegistry::new_bound(jobs_dir(&app)?, &cell_graph)?);
    let lifecycle = app.state::<Arc<crate::cell_lifecycle::CellLifecycle>>();
    let lifecycle = lifecycle.inner().clone();
    let token_grant = session_all_token_grant();
    let manifest = LoopbackManifest {
        runtime_profile: RUNTIME_PROFILE,
        bind_host: LOOPBACK_BIND_HOST,
        port: addr.port(),
        api_url,
        mcp_url,
        openapi_url,
        token: token.clone(),
        pid: process::id(),
        started_at: timestamp(),
        manifest_path: display_path(&manifest_path),
        auth_header: "Authorization: Bearer <token>",
        token_audience: "tauri-runtime-compatibility",
        token_storage: "plaintext-owner-only-profile-manifest",
        security_warning: "The per-run session token currently grants every local loopback/MCP scope for compatibility. Do not share loopback.json or expose this token to third-party clients.",
        cell_graph_id: cell_graph.owner_graph_id().map(str::to_string),
        cell_owner: cell_graph.owner_principal().map(str::to_string),
        cell_generation: cell_graph.graph_generation(),
        cell_registry_revision: cell_graph.registry_revision(),
        capabilities: token_grant.scopes.clone(),
        token_scope_mode: token_grant.scope_mode,
        token_scopes: token_grant.scopes,
        scope_details: token_grant.scope_details,
        grant_profiles: token_grant.grant_profiles,
    };
    write_secret_json(&manifest_path, &ManifestRecord::of(&manifest))?;

    // A supervised local service reaches this server over loopback, never
    // through the public URL a gateway or a Cloudflare Tunnel puts in front.
    let services = Arc::new(LocalServiceHost::default());
    services.set_local_api_url(local_api_url(bind_ip, addr.port()));
    let app_for_state = app.clone();
    let state = Arc::new(LoopbackState {
        app,
        token,
        manifest: manifest.clone(),
        jobs,
        services,
        lifecycle,
        cell_graph,
        self_host,
    });
    app_for_state.manage(state.clone());
    let door_enabled = crate::loopback_door::door_enabled(&state);
    let door_state = state.clone();
    let router = loopback_router(state);
    // SPIKE (local door): the `/o/{owner}/g/{graph}` prefix is stripped before
    // route matching. A `Router::layer` runs after matching, so the strip sits
    // on an outer router whose only route is the real one, as its fallback.
    // A hosted cell passes straight through.
    let router =
        axum::Router::new()
            .fallback_service(router)
            .layer(axum::middleware::from_fn_with_state(
                (door_enabled, door_state),
                crate::loopback_door::door_prefix,
            ));
    crate::app_runtime::async_runtime::spawn(async move {
        // The boot-status server stops accepting first (a no-op unless one ran); what arrives
        // meanwhile waits in the socket's backlog for this server.
        crate::cell_boot::stop_boot_server().await;
        let listener = match tokio::net::TcpListener::from_std(listener) {
            Ok(listener) => listener,
            Err(error) => {
                log::error!("Failed to create loopback API listener: {error}");
                return;
            }
        };
        // The peer address reaches the handlers (public mode's per-address
        // rate limits).
        let service = router.into_make_service_with_connect_info::<SocketAddr>();
        if let Err(error) = axum::serve(listener, service).await {
            log::error!("loopback API stopped: {error}");
        }
    });

    log::info!(
        "Loopback API listening at {}; manifest {}",
        manifest.port,
        manifest.manifest_path
    );
    Ok(manifest)
}

/// `<profile>/loopback.json`: the manifest, plus which engine wrote it.
/// Only the file carries these; `GET /manifest` and the managed state do not.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ManifestRecord<'a> {
    #[serde(flatten)]
    manifest: &'a LoopbackManifest,
    /// Random per engine start: a client tells a restarted engine from the
    /// one it attached to, even on the same pid and port.
    instance_id: &'static str,
    engine_version: &'static str,
    /// `GARDEN_GIT_COMMIT` at build time, when the build sets it.
    #[serde(skip_serializing_if = "Option::is_none")]
    engine_commit: Option<&'static str>,
    storage_format: u32,
}

impl<'a> ManifestRecord<'a> {
    fn of(manifest: &'a LoopbackManifest) -> Self {
        Self {
            manifest,
            instance_id: instance_id(),
            engine_version: env!("CARGO_PKG_VERSION"),
            engine_commit: option_env!("GARDEN_GIT_COMMIT")
                .map(str::trim)
                .filter(|commit| !commit.is_empty()),
            storage_format: crate::storage_format::STORAGE_FORMAT,
        }
    }
}

/// This engine start's id (`instanceId` in `loopback.json`).
pub(crate) fn instance_id() -> &'static str {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(|| Uuid::new_v4().to_string())
}

/// A clean stop: remove `<profile>/loopback.json` if it still names this
/// process. `Ok(true)` when it was removed.
pub(crate) fn remove_own_loopback_manifest(app: &AppHandle) -> Result<bool, String> {
    remove_manifest_if_pid(&loopback_manifest_path(app)?, process::id())
}

/// Leaves a missing, unreadable or unparsable record, or one naming another
/// pid (a successor wrote it), as it is.
fn remove_manifest_if_pid(path: &std::path::Path, pid: u32) -> Result<bool, String> {
    let Ok(raw) = std::fs::read(path) else {
        return Ok(false);
    };
    let named = serde_json::from_slice::<serde_json::Value>(&raw)
        .ok()
        .and_then(|value| value.get("pid").and_then(serde_json::Value::as_u64));
    if named != Some(u64::from(pid)) {
        return Ok(false);
    }
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("remove {}: {error}", display_path(path))),
    }
}

/// This server as a process on the same machine reaches it: a loopback or
/// unspecified bind (0.0.0.0, ::) through 127.0.0.1, any other bind directly.
fn local_api_url(bind_ip: IpAddr, port: u16) -> String {
    if bind_ip.is_loopback() || bind_ip.is_unspecified() {
        format!("http://{LOOPBACK_BIND_HOST}:{port}")
    } else if bind_ip.is_ipv6() {
        format!("http://[{bind_ip}]:{port}")
    } else {
        format!("http://{bind_ip}:{port}")
    }
}

#[cfg(feature = "headless")]
fn load_public_mode(
    app: &AppHandle,
    hosted_cell: bool,
) -> Result<Option<crate::public_mode::PublicMode>, String> {
    let profile_dir = crate::profile_paths::profile_dir(app)?;
    if hosted_cell {
        if profile_dir
            .join(crate::public_mode::PUBLIC_CONFIG_FILE)
            .exists()
            || std::env::var_os(crate::public_mode::PUBLIC_GRAPHS_ENV).is_some()
            || std::env::var_os(crate::public_mode::PUBLIC_CONFIG_ENV).is_some()
        {
            log::warn!("public mode is never on in a hosted cell: its settings are ignored");
        }
        return Ok(None);
    }
    crate::public_mode::PublicMode::load(
        &profile_dir,
        crate::loopback_self_host::binary_dir().as_deref(),
    )
}

#[cfg(all(test, feature = "headless"))]
pub(crate) fn load_public_mode_for_test(
    app: &AppHandle,
    hosted_cell: bool,
) -> Result<Option<crate::public_mode::PublicMode>, String> {
    load_public_mode(app, hosted_cell)
}

#[cfg(not(feature = "headless"))]
fn load_public_mode(
    _app: &AppHandle,
    _hosted_cell: bool,
) -> Result<Option<crate::public_mode::PublicMode>, String> {
    Ok(None)
}

fn log_self_host(self_host: &SelfHost) {
    if !self_host.is_active() {
        return;
    }
    if let Some(public) = self_host.public() {
        log::info!(
            "public mode ({}): anyone may read {}; services open to visitors: {}{}{}",
            public.config_source(),
            public
                .graphs()
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join(", "),
            public.describe()["services"],
            public
                .site_dir()
                .map(|dir| format!(
                    "; the site from {} at /, the app at /app/",
                    display_path(dir)
                ))
                .unwrap_or_default(),
            if public.accounts().is_some() {
                "; Sophia accounts sign in with ID tokens"
            } else {
                ""
            },
        );
    }
    if let Some(dir) = self_host.ui_dir() {
        log::info!("self-host: serving the UI from {}", display_path(dir));
    }
    if let Some(access) = self_host.access() {
        log::info!(
            "self-host: Cloudflare Access login for team {} ({})",
            access.team_domain(),
            if access.admin_emails_configured() {
                "listed admins get session-all, everyone else the member grant"
            } else {
                "everyone Access admits gets session-all"
            }
        );
        if self_host.allowed_origins().is_empty() {
            log::warn!(
                "self-host: Cloudflare Access is on but no origin is allowed: set GARDEN_PUBLIC_BASE_URL (or GARDEN_ALLOWED_ORIGINS) to your public URL, or browsers' writes through it are refused as an invalid origin"
            );
        }
    }
    if !self_host.allowed_origins().is_empty() {
        log::info!(
            "self-host: allowed origins {}",
            self_host.allowed_origins().join(", ")
        );
    }
}

#[cfg(test)]
mod loopback_record_tests {
    use super::remove_manifest_if_pid;

    #[test]
    fn a_clean_stop_removes_only_its_own_record() {
        let dir = std::env::temp_dir().join(format!(
            "garden-loopback-record-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("loopback.json");
        assert!(!remove_manifest_if_pid(&path, 42).unwrap(), "no record");

        std::fs::write(&path, r#"{"pid":41,"port":1}"#).unwrap();
        assert!(!remove_manifest_if_pid(&path, 42).unwrap());
        assert!(path.exists(), "another process's record stays");

        std::fs::write(&path, "not json").unwrap();
        assert!(!remove_manifest_if_pid(&path, 42).unwrap());
        assert!(path.exists(), "an unparsable record stays");

        std::fs::write(&path, r#"{"pid":42,"port":1}"#).unwrap();
        assert!(remove_manifest_if_pid(&path, 42).unwrap());
        assert!(!path.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
