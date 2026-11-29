use crate::app_runtime::AppHandle;
use crate::app_runtime::Manager;
use crate::runtime_config::{LOOPBACK_MANIFEST_FILE, PROFILE_ID};
use std::path::PathBuf;

pub(crate) fn profile_dir(app: &AppHandle) -> Result<PathBuf, String> {
    // Headless/container override (also handy for desktop debugging):
    // GARDEN_PROFILE_DIR points directly at the profile directory.
    // This is the hosted cell's rule and stays env-only: the self-host verbs
    // resolve the home rule (`selfhost::resolve_home`) first and hand the
    // result to the engine as GARDEN_PROFILE_DIR (`ServePlan::apply_env`), so
    // every verb lands here with it set.
    if let Ok(dir) = std::env::var("GARDEN_PROFILE_DIR") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    Ok(app
        .path()
        .app_data_dir()
        .map_err(|error| format!("resolve app data dir: {error}"))?
        .join("profiles")
        .join(PROFILE_ID))
}

pub(crate) fn graphs_dir(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(profile_dir(app)?.join("graphs"))
}

pub(crate) fn jobs_dir(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(profile_dir(app)?.join("jobs"))
}

pub(crate) fn loopback_manifest_path(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(profile_dir(app)?.join(LOOPBACK_MANIFEST_FILE))
}

/// Hashed client tokens (`gardend token ...`, the desktop token commands).
pub(crate) const LOOPBACK_CLIENT_TOKENS_FILE: &str = "loopback-client-tokens.json";
pub(crate) const LOOPBACK_AUDIT_LOG_FILE: &str = "loopback-audit.jsonl";

pub(crate) fn loopback_audit_log_path(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(profile_dir(app)?.join(LOOPBACK_AUDIT_LOG_FILE))
}
