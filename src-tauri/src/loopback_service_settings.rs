//! The owner's settings for the services gardend supervises, on the control
//! plane (`/control/mcp`, the profile key only): what `gardend service
//! enable|disable` and `gardend service env set|unset|list` write, through
//! the same code, so a second program never writes the engine's files
//! itself. A value is write-only: it is never answered, and settings are
//! listed by name.
//!
//! The CLI starts or stops a service through the serving gardend's routes;
//! here the same start, stop and restart happen in process.

use crate::local_service_host::{
    is_service_id, read_service_autostart, read_service_grant, read_service_needs_owner,
    LocalServiceState, ServiceGrant,
};
use crate::loopback_state::LoopbackState;
use crate::selfhost::chat::{self, Scope};
use serde_json::{json, Value};
use std::sync::Arc;

/// A refusal (`code` -32602, or -32000 when the work failed), with a stable
/// `reason` a caller can branch on.
pub(crate) struct SettingsError {
    pub(crate) code: i64,
    pub(crate) reason: &'static str,
    pub(crate) message: String,
}

fn refuse(reason: &'static str, message: impl Into<String>) -> SettingsError {
    SettingsError {
        code: -32602,
        reason,
        message: message.into(),
    }
}

fn failed(message: impl Into<String>) -> SettingsError {
    SettingsError {
        code: -32000,
        reason: "failed",
        message: message.into(),
    }
}

pub(crate) const TOOL_NAMES: [&str; 7] = [
    "service_enable",
    "service_disable",
    "service_env_set",
    "service_env_unset",
    "service_grant_consent",
    "service_grant_withdraw",
    "service_settings",
];

pub(crate) fn tool_schemas() -> Vec<Value> {
    let id = json!({ "type": "string", "description": "A service id (lowercase letters, digits and dashes)." });
    vec![
        json!({
            "name": "service_enable",
            "description": "Owner only. What `gardend service enable <id> [--grant <g> --graph <id>...]` does: records the owner's consent to the grant the service's manifest requests (with grant and graphs; without them an earlier consent stands: service_grant_withdraw withdraws it), turns the service on at boot, clears a needs-the-owner mark, and starts it now (restarting it first when its consent changed). A grant the manifest does not request is refused.",
            "inputSchema": { "type": "object", "properties": {
                "serviceId": id, "grant": { "type": "string" },
                "graphs": { "type": "array", "items": { "type": "string" } } },
                "required": ["serviceId"], "additionalProperties": false },
        }),
        json!({
            "name": "service_disable",
            "description": "Owner only. What `gardend service disable <id>` does: withdraws the service's consent, turns it off at boot, and stops it now.",
            "inputSchema": { "type": "object", "properties": { "serviceId": id },
                "required": ["serviceId"], "additionalProperties": false },
        }),
        json!({
            "name": "service_env_set",
            "description": "Owner only. What `gardend service env set <NAME> [--service <id>]` does: saves the value for one service (serviceId) or every service (no serviceId), and restarts the running services that read it. The value is never answered.",
            "inputSchema": { "type": "object", "properties": {
                "serviceId": id, "name": { "type": "string" }, "value": { "type": "string" } },
                "required": ["name", "value"], "additionalProperties": false },
        }),
        json!({
            "name": "service_env_unset",
            "description": "Owner only. What `gardend service env unset <NAME> [--service <id>]` does; answers whether the name was set.",
            "inputSchema": { "type": "object", "properties": { "serviceId": id, "name": { "type": "string" } },
                "required": ["name"], "additionalProperties": false },
        }),
        json!({
            "name": "service_grant_consent",
            "description": "Owner only. Records the owner's consent to the grant a service's manifest requests, on the named graphs (<profile>/services/<id>.grant.json, as `gardend service enable <id> --grant ...` writes it), without changing whether it starts at boot; a running service restarts so its token matches. A grant the manifest does not request is refused.",
            "inputSchema": { "type": "object", "properties": {
                "serviceId": id, "grant": { "type": "string" },
                "graphs": { "type": "array", "items": { "type": "string" } } },
                "required": ["serviceId", "grant", "graphs"], "additionalProperties": false },
        }),
        json!({
            "name": "service_grant_withdraw",
            "description": "Owner only. Withdraws a service's consent (its token holds the member grant again); a running service restarts.",
            "inputSchema": { "type": "object", "properties": { "serviceId": id },
                "required": ["serviceId"], "additionalProperties": false },
        }),
        json!({
            "name": "service_settings",
            "description": "Owner only. Each service's settings, by name: whether it starts at boot (the profile's choice and the result), the env names set for it and for every service (never a value), the consent recorded (grant and graphs), the grant its manifest requests, and a needs-the-owner reason.",
            "inputSchema": { "type": "object", "properties": { "serviceId": id },
                "additionalProperties": false },
        }),
    ]
}

fn text(arguments: &Value, key: &str) -> Option<String> {
    arguments
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn service_id(arguments: &Value, required: bool) -> Result<Option<String>, SettingsError> {
    match text(arguments, "serviceId") {
        Some(id) if is_service_id(&id) => Ok(Some(id)),
        Some(_) => Err(refuse(
            "invalid_service_id",
            "serviceId is not a service id (lowercase letters, digits and dashes)",
        )),
        None if required => Err(refuse("invalid_service_id", "serviceId is required")),
        None => Ok(None),
    }
}

fn grant_argument(arguments: &Value) -> Result<Option<ServiceGrant>, SettingsError> {
    let grant = text(arguments, "grant");
    let graphs: Option<Vec<String>> = match arguments.get("graphs") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| refuse("invalid_graphs", "graphs is a list of graph ids"))
                })
                .collect::<Result<_, _>>()?,
        ),
        Some(_) => return Err(refuse("invalid_graphs", "graphs is a list of graph ids")),
    };
    match (grant, graphs) {
        (None, None) => Ok(None),
        (None, Some(_)) => Err(refuse("invalid_graphs", "graphs needs a grant")),
        (Some(_), None) => Err(refuse(
            "no_graphs",
            "a grant is given only for named graphs",
        )),
        (Some(grant), Some(graphs)) => {
            for graph in &graphs {
                crate::ids::validate_local_id(graph, "graph")
                    .map_err(|error| refuse("invalid_graphs", error))?;
            }
            Ok(Some(ServiceGrant { grant, graphs }))
        }
    }
}

/// The consent the owner gives must be to the grant the service asks for.
fn require_requested(
    state: &LoopbackState,
    service_id: &str,
    grant: &ServiceGrant,
) -> Result<(), SettingsError> {
    let requested = state
        .services
        .requested_grant(&state.app, service_id)
        .map_err(|_| {
            refuse(
                "unknown_service",
                format!("no service {service_id} is installed here: its manifest says what grant it requests"),
            )
        })?;
    match requested {
        Some(requested)
            if crate::loopback_token_grants::grant_answers_request(&requested, &grant.grant) =>
        {
            Ok(())
        }
        Some(requested) => Err(refuse(
            "grant_not_requested",
            format!(
                "{service_id}'s manifest requests the {requested} grant, not {}",
                grant.grant
            ),
        )),
        None => Err(refuse(
            "grant_not_requested",
            format!("{service_id}'s manifest requests no grant"),
        )),
    }
}

fn is_running(state: &LoopbackState, service_id: &str) -> bool {
    state.services.status(service_id, &state.app).state == LocalServiceState::Running
}

/// Stop and start each running service named, so it reads what changed.
fn restart_running(state: &LoopbackState, ids: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut restarted = Vec::new();
    for id in ids {
        if !is_running(state, &id) {
            continue;
        }
        let _ = state.services.stop(&id, &state.app);
        if state
            .services
            .start(&id, &state.app, &state.manifest)
            .is_ok()
        {
            restarted.push(id);
        }
    }
    restarted
}

fn status_of(state: &LoopbackState, service_id: &str) -> Value {
    let status = state.services.status(service_id, &state.app);
    json!({
        "state": status.state,
        "pid": status.pid,
        "reason": status.reason,
        "lastError": status.last_error,
    })
}

/// A refusal from the shared writers, by what it says.
fn classify(error: String) -> SettingsError {
    if error.contains("not a variable name") {
        refuse("invalid_name", error)
    } else if error.contains("cannot be overridden") {
        refuse("owned_name", error)
    } else if error.contains("is empty")
        || error.contains("is one line")
        || error.contains("too long")
    {
        refuse("invalid_value", error)
    } else if error.contains("graph-limited grant") {
        refuse("grant_not_graph_limited", error)
    } else {
        failed(error)
    }
}

/// One control-plane settings call (the caller is the owner).
pub(crate) fn call(
    state: &Arc<LoopbackState>,
    name: &str,
    arguments: &Value,
) -> Result<Value, SettingsError> {
    let profile = crate::paths::profile_dir(&state.app).map_err(failed)?;
    match name {
        "service_enable" => {
            let id = service_id(arguments, true)?.unwrap_or_default();
            let grant = grant_argument(arguments)?;
            if let Some(grant) = &grant {
                require_requested(state, &id, grant)?;
            }
            // Without a grant, enabling leaves the consent as it stands;
            // service_grant_withdraw (or service_disable) withdraws it.
            let consent = match &grant {
                Some(grant) => chat::Consent::Give(grant),
                None => chat::Consent::Keep,
            };
            let write = chat::write_enabled(&profile, &id, true, consent).map_err(classify)?;
            if write.grant_changed && is_running(state, &id) {
                let _ = state.services.stop(&id, &state.app);
            }
            let started = state.services.start(&id, &state.app, &state.manifest);
            Ok(json!({
                "serviceId": id,
                "enabled": true,
                "grant": grant,
                "grantChanged": write.grant_changed,
                "started": started.is_ok(),
                "error": started.err(),
                "status": status_of(state, &id),
            }))
        }
        "service_disable" => {
            let id = service_id(arguments, true)?.unwrap_or_default();
            let write = chat::write_enabled(&profile, &id, false, chat::Consent::Withdraw)
                .map_err(classify)?;
            let _ = state.services.stop(&id, &state.app);
            Ok(json!({
                "serviceId": id,
                "enabled": false,
                "grantChanged": write.grant_changed,
                "status": status_of(state, &id),
            }))
        }
        "service_env_set" | "service_env_unset" => {
            let id = service_id(arguments, false)?;
            let scope = match &id {
                Some(id) => Scope::Service(id.clone()),
                None => Scope::Shared,
            };
            let env_name = text(arguments, "name")
                .ok_or_else(|| refuse("invalid_name", "name is required"))?;
            let changed = if name == "service_env_set" {
                let value = text(arguments, "value")
                    .ok_or_else(|| refuse("invalid_value", "value is required"))?;
                chat::write_env_value(&profile, &scope, &env_name, &value).map_err(classify)?;
                true
            } else {
                chat::remove_env_value(&profile, &scope, &env_name).map_err(classify)?
            };
            let restarted = if changed {
                match &id {
                    Some(id) => restart_running(state, [id.clone()]),
                    None => restart_running(state, state.services.service_ids(&state.app)),
                }
            } else {
                Vec::new()
            };
            let mut answer = json!({
                "serviceId": id,
                "name": env_name,
                "restarted": restarted,
            });
            answer[if name == "service_env_set" {
                "set"
            } else {
                "removed"
            }] = json!(changed);
            Ok(answer)
        }
        "service_grant_consent" | "service_grant_withdraw" => {
            let id = service_id(arguments, true)?.unwrap_or_default();
            let grant = if name == "service_grant_consent" {
                let grant = grant_argument(arguments)?
                    .ok_or_else(|| refuse("no_graphs", "grant and graphs are required"))?;
                require_requested(state, &id, &grant)?;
                Some(grant)
            } else {
                None
            };
            let changed = chat::write_consent(&profile, &id, grant.as_ref()).map_err(classify)?;
            let restarted = if changed {
                restart_running(state, [id.clone()])
            } else {
                Vec::new()
            };
            Ok(
                json!({ "serviceId": id, "grant": grant, "changed": changed, "restarted": restarted }),
            )
        }
        "service_settings" => {
            let only = service_id(arguments, false)?;
            let mut ids = state.services.service_ids(&state.app);
            if let Ok(entries) = std::fs::read_dir(profile.join("services")) {
                for entry in entries.flatten() {
                    let file = entry.file_name().to_string_lossy().to_string();
                    for suffix in [".env", ".autostart", ".grant.json", ".needs-owner"] {
                        if let Some(id) = file.strip_suffix(suffix).filter(|id| is_service_id(id)) {
                            ids.insert(id.to_string());
                        }
                    }
                }
            }
            if let Some(only) = &only {
                ids.retain(|id| id == only);
                ids.insert(only.clone());
            }
            let mut rows = Vec::new();
            for id in ids {
                let status = state.services.status(&id, &state.app);
                rows.push(json!({
                    "serviceId": id,
                    "configured": status.configured,
                    "autostart": read_service_autostart(&profile, &id).ok().flatten(),
                    "enabled": status.enabled,
                    "env": chat::env_names(&profile, &Scope::Service(id.clone())).map_err(classify)?,
                    "requestsGrant": state.services.requested_grant(&state.app, &id).ok().flatten(),
                    "grant": read_service_grant(&profile, &id).ok().flatten(),
                    "needsOwner": read_service_needs_owner(&profile, &id),
                    "state": status.state,
                }));
            }
            Ok(json!({
                "sharedEnv": chat::env_names(&profile, &Scope::Shared).map_err(classify)?,
                "services": rows,
            }))
        }
        other => Err(refuse(
            "unknown_tool",
            format!("unknown settings tool {other}"),
        )),
    }
}
