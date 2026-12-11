//! The narrow grant for agent memory: what a supervised local service may
//! write of the Geist of the agents it runs, and nothing else of memory.
//!
//! A self-hosted Compute holds the member grant, which has no `memory.write`
//! or `salience.write` (`loopback_token_grants`). A service whose `service.json`
//! says `"agentMemory": true` also holds the two scopes below. Each admits a
//! write tool only for a call that names an agent as its observer
//! (`observer_agent_id`, an agent id: `agent-` and 16 lowercase hex digits), so
//! the write lands in that agent's own witness graphs
//! (`…:projection:{memory|song|salience}:agent:{id}`) and never in the commons.
//! Which tool each admits is in the effect registry
//! (`parity/local-loopback-surface.json`, `observedScopes`), beside the full
//! scope it stands in for; `mcp_tool_dispatch` checks it on every call.
//!
//! Only a service token can carry them. They are not in the loopback scope
//! catalog (`loopback_scope_catalog`), so no grant profile has them
//! (`session-all`, the master key's, included) and a client token cannot be
//! minted with them ("unknown loopback scope"). A delegation token carries
//! the scopes of the person it acts for, never the service's.

use crate::loopback_scope_types::{scope, LoopbackScopeDetail};

pub const MEMORY_WRITE_OBSERVED: &str = "memory.write.observed";
pub const SALIENCE_WRITE_OBSERVED: &str = "salience.write.observed";

/// The two service-only scopes, described as the catalog describes its own.
pub const AGENT_MEMORY_SCOPES: &[LoopbackScopeDetail] = &[
    scope(
        MEMORY_WRITE_OBSERVED,
        "memory",
        "write",
        "Write the memory and Song of the agent a call names as its observer (observer_agent_id: agent- and 16 hex digits), never the commons. Held only by a supervised service whose service.json says \"agentMemory\": true.",
    ),
    scope(
        SALIENCE_WRITE_OBSERVED,
        "salience",
        "write",
        "Write the valuations of the agent a call names as its observer, never the commons. Held only by a supervised service whose service.json says \"agentMemory\": true.",
    ),
];

/// The two spellings of the observer the Geist tools read, in the order they
/// read them (`mcp_arg_string`: the first non-empty string wins).
pub const OBSERVER_ARGUMENT_KEYS: &[&str] = &["observer_agent_id", "observerAgentId"];

/// The scopes of a supervised service's own MCP token: the member grant, and
/// the observed writes when its manifest asks for agent memory.
pub fn service_token_scopes(agent_memory: bool) -> Vec<String> {
    let mut scopes = crate::loopback_token_grants::grant_profile_scopes(
        crate::loopback_token_grants::MEMBER_GRANT_PROFILE,
    );
    if agent_memory {
        scopes.extend(
            AGENT_MEMORY_SCOPES
                .iter()
                .map(|detail| detail.key().to_string()),
        );
    }
    scopes
}

/// An agent id as gardend names witness graphs by it: `agent-` and 16
/// lowercase hex digits (Choreograph's `mintStandaloneAgentId`). An IRI
/// (`urn:sophia:agent:agent-…`) names a different graph, and a person's name
/// names no agent.
pub fn is_agent_id(value: &str) -> bool {
    value.strip_prefix("agent-").is_some_and(|hex| {
        hex.len() == 16
            && hex
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

/// The observer an argument object names: both spellings must agree, since
/// not every tool reads them in the same order (`value` after source
/// activation reads `observerAgentId` first).
fn named_observer(arguments: &serde_json::Value) -> Result<Option<String>, String> {
    let mut spellings = OBSERVER_ARGUMENT_KEYS
        .iter()
        .filter_map(|key| crate::mcp_utils::mcp_arg_string(arguments, &[key]));
    let first = spellings.next();
    if let Some(other) = spellings.find(|other| Some(other) != first.as_ref()) {
        return Err(format!(
            "observer_agent_id {first:?} and observerAgentId {other:?} name different observers"
        ));
    }
    Ok(first)
}

/// The agent a witness-bound call writes for, read as the tool reads it, or
/// why the call names none. For `remember_batch` the batch names it, and
/// every record names none or the same one (the tool files each record for
/// the batch's observer).
pub fn observed_call_agent(tool: &str, arguments: &serde_json::Value) -> Result<String, String> {
    let named = named_observer(arguments)?
        .ok_or_else(|| "the call names no observer_agent_id".to_string())?;
    if !is_agent_id(&named) {
        return Err(format!(
            "observer_agent_id {named:?} is not an agent id (agent- and 16 lowercase hex digits)"
        ));
    }
    if tool == "remember_batch" {
        let records = arguments
            .get("records")
            .and_then(serde_json::Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        for (index, record) in records.iter().enumerate() {
            let own = named_observer(record).map_err(|why| format!("records[{index}]: {why}"))?;
            if let Some(own) = own {
                if own != named {
                    return Err(format!(
                        "records[{index}] names observer {own}, not the batch's {named}"
                    ));
                }
            }
        }
    }
    Ok(named)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_agent_id_is_agent_and_sixteen_lowercase_hex_digits() {
        assert!(is_agent_id("agent-0123456789abcdef"));
        for not_one in [
            "",
            "agent-",
            "agent-0123456789abcde",
            "agent-0123456789abcdef0",
            "agent-0123456789ABCDEF",
            "agent-0123456789abcdeg",
            "urn:sophia:agent:agent-0123456789abcdef",
            "vera",
            " agent-0123456789abcdef",
        ] {
            assert!(!is_agent_id(not_one), "{not_one:?}");
        }
    }

    /// The gate reads the observer exactly as the tools do: the first
    /// non-empty spelling, trimmed.
    #[test]
    fn an_observed_call_names_its_agent_as_the_tool_reads_it() {
        let agent = "agent-0123456789abcdef";
        assert_eq!(
            observed_call_agent("remember", &json!({"observer_agent_id": agent})).as_deref(),
            Ok(agent)
        );
        assert_eq!(
            observed_call_agent("sing", &json!({"observerAgentId": format!(" {agent} ")}))
                .as_deref(),
            Ok(agent)
        );
        // An empty first spelling is skipped by the tools too.
        assert_eq!(
            observed_call_agent(
                "value",
                &json!({"observer_agent_id": "  ", "observerAgentId": agent})
            )
            .as_deref(),
            Ok(agent)
        );
        // Two spellings must name one observer: the tools do not all read
        // them in the same order.
        assert!(observed_call_agent(
            "remember",
            &json!({"observer_agent_id": "vera", "observerAgentId": agent})
        )
        .is_err());
        assert!(observed_call_agent(
            "value",
            &json!({"observer_agent_id": agent, "observerAgentId": "agent-fedcba9876543210"})
        )
        .is_err_and(|why| why.contains("different observers")));
        assert_eq!(
            observed_call_agent(
                "value",
                &json!({"observer_agent_id": agent, "observerAgentId": agent})
            )
            .as_deref(),
            Ok(agent)
        );
        assert!(observed_call_agent("remember", &json!({})).is_err());
        assert!(observed_call_agent("remember", &json!({"observer_agent_id": 7})).is_err());
        let batch = |records: serde_json::Value| {
            observed_call_agent(
                "remember_batch",
                &json!({"observer_agent_id": agent, "records": records}),
            )
        };
        assert!(batch(json!([{"content": "x"}, {"observerAgentId": agent}])).is_ok());
        assert!(
            batch(json!([{"observer_agent_id": "agent-fedcba9876543210"}]))
                .is_err_and(|why| why.contains("records[0]"))
        );
    }
}
