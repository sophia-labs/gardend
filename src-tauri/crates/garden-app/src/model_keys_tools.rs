//! The owner's model keys on the control plane (`/control/mcp`): whether each provider's key is set and where from, and
//! setting, replacing and removing it, through the one store (`local_provider_keys`). A key goes in and is never
//! answered: not by these tools, not in an error.

use crate::local_provider_keys::{
    is_known_provider, provider_key_states, remove_provider_key, store_provider_key,
    store_provider_key_from_old_app, KNOWN_PROVIDERS,
};
use crate::loopback_service_settings::{refuse, restart_running, SettingsError};
use crate::loopback_state::LoopbackState;
use serde_json::{json, Value};

pub const TOOL_NAMES: [&str; 3] = ["model_keys", "model_key_set", "model_key_remove"];

pub fn tool_schemas() -> Vec<Value> {
    let provider = json!({ "type": "string", "enum": KNOWN_PROVIDERS });
    vec![
        json!({
            "name": "model_keys",
            "description": "Owner only: for each model provider, whether this Sophia has a key and where it is kept (environment, settings, keychain, old-file), and whether the old desktop app has one (inOldApp). Never the key.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
        }),
        json!({
            "name": "model_key_set",
            "description": "Owner only: keep a provider's key in this profile (the store `gardend chat key set` writes), over any it had; running services restart to read it. `from: \"old-app\"` in place of `key` copies the one the old desktop app has.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "provider": provider,
                    "key": { "type": "string", "description": "Write-only: never answered." },
                    "from": { "type": "string", "enum": ["old-app"] },
                },
                "required": ["provider"],
                "additionalProperties": false,
            },
        }),
        json!({
            "name": "model_key_remove",
            "description": "Owner only: remove a provider's key from this profile; running services restart. A key in the environment or the Keychain is not this profile's, and stays.",
            "inputSchema": {
                "type": "object",
                "properties": { "provider": provider },
                "required": ["provider"],
                "additionalProperties": false,
            },
        }),
    ]
}

/// One call (the caller is the owner).
pub fn call(state: &LoopbackState, name: &str, arguments: &Value) -> Result<Value, SettingsError> {
    let profile = crate::paths::profile_dir(&state.app)
        .map_err(|error| refuse("no_profile", error.to_string()))?;
    let mut restarted = Vec::new();
    if name != "model_keys" {
        let provider = arguments["provider"].as_str().unwrap_or_default();
        if !is_known_provider(provider) {
            return Err(refuse(
                "unknown_provider",
                format!("provider is one of {}", KNOWN_PROVIDERS.join(", ")),
            ));
        }
        let changed = match (name, arguments["key"].as_str(), arguments["from"].as_str()) {
            ("model_key_remove", _, _) => remove_provider_key(&profile, provider),
            (_, Some(key), None) => store_provider_key(&profile, provider, key).map(|()| true),
            (_, None, Some("old-app")) => {
                store_provider_key_from_old_app(&profile, provider).map(|()| true)
            }
            _ => Err("give a key".to_string()),
        }
        .map_err(|error| refuse("invalid_key", error))?;
        if changed {
            restarted = restart_running(state, state.services.service_ids(&state.app));
        }
    }
    Ok(json!({ "providers": provider_key_states(&profile), "restarted": restarted }))
}
