//! `loopback_scopes` in the app: the engine's, plus the test that reaches the app, hosted here under the module path it had.

pub use garden_engine::loopback_scopes::*;

#[cfg(test)]
mod tests {
    use super::*;

    /// The observed scopes stand in for one full scope each, on the Geist
    /// write tools only, and are the service-only scopes of
    /// `loopback_agent_memory`, never catalog scopes.
    #[test]
    fn observed_scopes_admit_only_the_geist_writes() {
        use std::collections::BTreeSet;
        let service_only = crate::loopback_agent_memory::AGENT_MEMORY_SCOPES
            .iter()
            .map(LoopbackScopeDetail::key)
            .collect::<BTreeSet<_>>();
        let catalog = crate::loopback_scope_catalog::loopback_scope_keys()
            .into_iter()
            .collect::<BTreeSet<_>>();
        let mut declared = BTreeSet::new();
        for entry in local_mcp_tool_scope_entries() {
            for (full, observed) in &entry.observed_scopes {
                assert!(
                    entry.scopes.contains(full),
                    "{}: {observed} stands in for {full}, which it does not require",
                    entry.name
                );
                assert!(service_only.contains(observed.as_str()), "{observed}");
                assert!(!catalog.contains(observed.as_str()), "{observed}");
                declared.insert(entry.name.as_str());
            }
        }
        assert_eq!(
            declared,
            BTreeSet::from(["remember", "remember_batch", "revaluate", "sing", "value"])
        );
        assert_eq!(
            mcp_tool_observed_scope("remember", "memory.write"),
            Some("memory.write.observed")
        );
        assert_eq!(
            mcp_tool_observed_scope("value", "salience.write"),
            Some("salience.write.observed")
        );
        for commons in ["care", "archive_memories", "backfill_memory_projection"] {
            assert_eq!(mcp_tool_observed_scope(commons, "memory.write"), None);
        }
        assert_eq!(mcp_tool_observed_scope("remember", "rdf.update"), None);
    }
}
