use crate::loopback_scopes::{
    crdt_operation_scope_rules, mcp_tool_observed_scope, mcp_tool_observed_scopes,
    mcp_tool_required_scope_mode, mcp_tool_scopes, TOKEN_SCOPE_MODE,
};
use std::{collections::HashSet, sync::OnceLock};

/// True iff `name` is a registered MCP tool in the embedded catalog
/// (`mcp_tool_catalog.json`) — the closed set of tool identifiers this cell
/// actually exposes. Used by the Observatory Capture spine's `ToolName`
/// (`capture_event.rs`) so an aggregate `tool_name` field can only ever hold
/// a real tool name, never identifier-shaped free text (e.g. a diagnosis or
/// a person's name that happens to pass a permissive identifier regex).
///
/// Deliberately does NOT reuse `mcp_tools_list_result` — that re-parses the
/// full catalog (JSON Schemas, scope metadata) on every call, which would be
/// wasteful for what should be a cheap per-event membership check. This
/// parses the catalog once into a name-only set and caches it.
pub fn is_known_mcp_tool_name(name: &str) -> bool {
    static NAMES: OnceLock<HashSet<String>> = OnceLock::new();
    NAMES
        .get_or_init(|| {
            let catalog: serde_json::Value = serde_json::from_str(include_str!(
                "../../garden-engine/src/mcp_tool_catalog.json"
            ))
            .expect("embedded MCP tool catalog must be valid JSON");
            catalog["tools"]
                .as_array()
                .expect("catalog tools array")
                .iter()
                .filter_map(|tool| tool["name"].as_str().map(str::to_string))
                .collect()
        })
        .contains(name)
}

/// The MCP `tools/list` result is intentionally a typed envelope that hands
/// the embedded catalog tools straight through. Each tool entry's `inputSchema`
/// is JSON Schema authored in `mcp_tool_catalog.json` (free-form by design),
/// and `_meta` keys carry dots (e.g. `sophia.local.requiredScopes`) which are
/// not valid Rust identifiers — so the inner tool shapes remain
/// `serde_json::Value`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct McpToolsListResult {
    /// JSON-Schema tool descriptors loaded from `mcp_tool_catalog.json`. Kept
    /// as `serde_json::Value` because each `inputSchema` is free-form JSON
    /// Schema and `_meta` keys carry dots, which Rust struct fields cannot.
    tools: Vec<serde_json::Value>,
}

pub(super) fn mcp_tools_list_result() -> McpToolsListResult {
    let mut envelope: McpToolsListResult = serde_json::from_str(include_str!(
        "../../garden-engine/src/mcp_tool_catalog.json"
    ))
    .expect("embedded MCP tool catalog must be valid JSON");
    attach_mcp_scope_metadata(&mut envelope.tools);
    envelope
}

pub(super) fn mcp_tools_list_result_for_boundary(
    boundary: &crate::cell_graph_boundary::CellGraphBoundary,
    role: crate::cell_graph_boundary::CellRole,
) -> McpToolsListResult {
    mcp_tools_list_result_with_optional(boundary, role, false)
}

pub fn mcp_tools_list_result_with_optional(
    boundary: &crate::cell_graph_boundary::CellGraphBoundary,
    role: crate::cell_graph_boundary::CellRole,
    custom_css: bool,
) -> McpToolsListResult {
    let mut envelope = mcp_tools_list_result();
    envelope.tools.retain(|tool| {
        (custom_css || tool.get("optionalCapability").is_none())
            && tool
                .get("name")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|name| boundary.mcp_tool_visible_for_role(name, role))
    });
    envelope
}

/// `tools/list` for a caller bound to one graph (a delegation token): the
/// tools it may call there (the bindable policy classes, and only those whose
/// scopes it holds), with the graph argument taken out of every schema, since
/// gardend fills it in.
pub(super) fn mcp_tools_list_result_for_bound_graph(
    boundary: &crate::cell_graph_boundary::CellGraphBoundary,
    token_scopes: &[String],
    custom_css: bool,
) -> McpToolsListResult {
    let held = |scope: &str| token_scopes.iter().any(|candidate| candidate == scope);
    let mut envelope = mcp_tools_list_result();
    envelope.tools.retain(|tool| {
        let Some(name) = tool.get("name").and_then(serde_json::Value::as_str) else {
            return false;
        };
        let scopes = mcp_tool_scopes(name);
        let callable = if mcp_tool_required_scope_mode(name) == "operation-kind" {
            scopes.iter().any(|scope| held(scope))
        } else {
            scopes.iter().all(|scope| held(scope))
        };
        (custom_css || tool.get("optionalCapability").is_none())
            && boundary.mcp_tool_bindable(name)
            && callable
    });
    for tool in &mut envelope.tools {
        if let Some(schema) = tool.get_mut("inputSchema") {
            strip_graph_argument(schema);
        }
    }
    envelope
}

/// Say on every listed tool whether the caller's token may call it, as
/// `_meta["sophia.local.callable"]`: `true`, `false`, or
/// `"with-agent-observer"` when a scope it lacks is stood in for by an
/// observed scope it holds (`loopback_agent_memory`), so the call must name an
/// agent as its observer. The list itself is not narrowed: a client that
/// requires a tool by name (Choreograph's `requiredTools`) still finds it, and
/// learns here whether it may call it. A tool with no declared scopes is left
/// unmarked.
pub(super) fn annotate_callable(listed: &mut McpToolsListResult, token_scopes: &[String]) {
    let held = |scope: &str| token_scopes.iter().any(|candidate| candidate == scope);
    for tool in &mut listed.tools {
        let Some(name) = tool.get("name").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let scopes = mcp_tool_scopes(name);
        if scopes.is_empty() {
            continue;
        }
        let callable = if mcp_tool_required_scope_mode(name) == "operation-kind" {
            serde_json::json!(scopes.iter().any(|scope| held(scope)))
        } else {
            let mut observed = false;
            let mut callable = true;
            for scope in &scopes {
                if held(scope) {
                    continue;
                }
                match mcp_tool_observed_scope(name, scope) {
                    Some(stand_in) if held(stand_in) => observed = true,
                    _ => callable = false,
                }
            }
            match (callable, observed) {
                (false, _) => serde_json::json!(false),
                (true, true) => serde_json::json!("with-agent-observer"),
                (true, false) => serde_json::json!(true),
            }
        };
        if let Some(object) = tool.as_object_mut() {
            let meta = object
                .entry("_meta")
                .or_insert_with(|| serde_json::json!({}));
            if let Some(meta) = meta.as_object_mut() {
                meta.insert("sophia.local.callable".to_string(), callable);
            }
        }
    }
}

/// One cached unfiltered-by-lender `tools/list` result.
struct CachedToolsList {
    /// A `Weak` (not an address): while it exists the boundary's allocation
    /// cannot be reused, so pointer identity is sound, and a boundary that has
    /// been dropped invalidates its entries.
    boundary: std::sync::Weak<crate::cell_graph_boundary::CellGraphBoundary>,
    role: crate::cell_graph_boundary::CellRole,
    optional: bool,
    bound: bool,
    scopes: Vec<String>,
    result: std::sync::Arc<serde_json::Value>,
}

const TOOLS_LIST_CACHE_ENTRIES: usize = 32;

/// The `tools/list` result of the non-public path (tools, `callable` marks and
/// the `optionalCapabilities` meta), built once per catalogue state: the
/// embedded catalog and scope tables are constants, and the boundary is
/// immutable, so the state is (boundary, role, optional capabilities, bound or
/// not, the token's scopes). Tools lent by services and the bound-graph meta
/// are added by the caller, per call, outside the cache.
pub fn cached_tools_list_result(
    boundary: &std::sync::Arc<crate::cell_graph_boundary::CellGraphBoundary>,
    role: crate::cell_graph_boundary::CellRole,
    optional: bool,
    bound: bool,
    token_scopes: &[String],
) -> std::sync::Arc<serde_json::Value> {
    static CACHE: std::sync::Mutex<Vec<CachedToolsList>> = std::sync::Mutex::new(Vec::new());
    {
        let mut cache = CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.retain(|entry| entry.boundary.strong_count() > 0);
        if let Some(entry) = cache.iter().find(|entry| {
            std::ptr::eq(entry.boundary.as_ptr(), std::sync::Arc::as_ptr(boundary))
                && entry.role == role
                && entry.optional == optional
                && entry.bound == bound
                && entry.scopes == token_scopes
        }) {
            return entry.result.clone();
        }
    }
    let mut listed = if bound {
        mcp_tools_list_result_for_bound_graph(boundary, token_scopes, optional)
    } else {
        mcp_tools_list_result_with_optional(boundary, role, optional)
    };
    annotate_callable(&mut listed, token_scopes);
    let mut result = serde_json::to_value(listed).expect("McpToolsListResult always serializes");
    result["_meta"] = serde_json::json!({"sophia.optionalCapabilities":[{"id":"custom-css","description":"Explicit graph stylesheet read/guide and guarded write/reset; local application requires user consent","request":{"optionalCapabilities":["custom-css"]}}]});
    let result = std::sync::Arc::new(result);
    let mut cache = CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if cache.len() >= TOOLS_LIST_CACHE_ENTRIES {
        cache.remove(0);
    }
    cache.push(CachedToolsList {
        boundary: std::sync::Arc::downgrade(boundary),
        role,
        optional,
        bound,
        scopes: token_scopes.to_vec(),
        result: result.clone(),
    });
    result
}

/// Take the graph argument out of a JSON schema: its properties, its
/// `required` lists, and the `anyOf`/`oneOf`/`allOf` branches that only asked
/// for it (`write_document` requires `graph_id` or `graphId` through one).
fn strip_graph_argument(schema: &mut serde_json::Value) {
    const GRAPH_ARGUMENTS: [&str; 2] = ["graphId", "graph_id"];
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    if let Some(properties) = object
        .get_mut("properties")
        .and_then(serde_json::Value::as_object_mut)
    {
        for name in GRAPH_ARGUMENTS {
            properties.remove(name);
        }
    }
    if let Some(required) = object
        .get_mut("required")
        .and_then(serde_json::Value::as_array_mut)
    {
        required.retain(|name| {
            !name
                .as_str()
                .is_some_and(|name| GRAPH_ARGUMENTS.contains(&name))
        });
    }
    // A branch left asking for nothing: an `anyOf`/`oneOf` holding one is
    // met by anything (drop it whole); in an `allOf` it is just dropped.
    let asks_nothing = |branch: &serde_json::Value| {
        branch.as_object().is_some_and(|branch| {
            branch.iter().all(|(key, value)| {
                key == "required" && value.as_array().is_some_and(|names| names.is_empty())
            })
        })
    };
    for key in ["anyOf", "oneOf", "allOf"] {
        let Some(branches) = object
            .get_mut(key)
            .and_then(serde_json::Value::as_array_mut)
        else {
            continue;
        };
        for branch in branches.iter_mut() {
            strip_graph_argument(branch);
        }
        if key == "allOf" {
            branches.retain(|branch| !asks_nothing(branch));
        } else if branches.iter().any(asks_nothing) {
            branches.clear();
        }
        if branches.is_empty() {
            object.remove(key);
        }
    }
}

fn attach_mcp_scope_metadata(tools: &mut [serde_json::Value]) {
    for tool in tools {
        let Some(name) = tool
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
        else {
            continue;
        };
        let scopes = mcp_tool_scopes(&name);
        if scopes.is_empty() {
            continue;
        }
        let required_scope_mode = mcp_tool_required_scope_mode(&name);
        let is_crdt_operation = name == "crdt_operation";
        if let Some(tool_object) = tool.as_object_mut() {
            let mut meta = serde_json::json!({
                "sophia.local.requiredScopes": scopes,
                "sophia.local.scopeMode": TOKEN_SCOPE_MODE,
                "sophia.local.requiredScopeMode": required_scope_mode,
            });
            let observed = mcp_tool_observed_scopes(&name);
            if !observed.is_empty() {
                meta["sophia.local.observedScopes"] = observed
                    .into_iter()
                    .map(|(full, stand_in)| (full.to_string(), serde_json::json!(stand_in)))
                    .collect::<serde_json::Map<String, serde_json::Value>>()
                    .into();
            }
            if is_crdt_operation {
                meta["sophia.local.operationScopes"] = crdt_operation_scope_rules()
                    .iter()
                    .map(|rule| (rule.kind.to_string(), serde_json::json!(rule.scopes)))
                    .collect::<serde_json::Map<String, serde_json::Value>>()
                    .into();
            }
            tool_object.insert("_meta".to_string(), meta);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loopback_scope_catalog::loopback_scope_keys;
    use std::collections::BTreeSet;

    #[test]
    fn tool_registry_names_are_unique_and_schema_shaped() {
        let result = serde_json::to_value(mcp_tools_list_result())
            .expect("McpToolsListResult always serializes");
        let tools = result
            .get("tools")
            .and_then(serde_json::Value::as_array)
            .expect("tools array");
        // 102 base + 2 flow-board tools (main) + 8 engine-line tools
        // (custom_css/read_custom_css/write_custom_css, agent_status,
        // status, create_document_once, create_artifact_text,
        // write_artifact_text) = 112 (113 with the one added since), then
        // + datasheet_import and datasheet_facts (datasheets slice 1) = 115,
        // + find (the RDF entity index) = 116, + the three RDF-native
        // workflow plan tools (workflow_plan_create/read/compose) = 119,
        // + workflow_plan_publish = 120, + the scan reader's two
        // (read_scan_text, scan_text_layer) = 122, + workflow_run_record = 123,
        // + emporium_describe (typed objects) = 124, + the three whiteboard
        // tools (whiteboard_create/read/apply) = 127, + get_backlinks = 128.
        // + prepare_semantic_model and refresh_semantic_index = 130.
        // + the six swarm read tools (swarm_load/query/save_query/query_named/semantic_search/traverse) = 136.
        // + artifact_outline and read_artifact_text (text layers, E2a) = 138.
        // + the run tools (workflow_plan_run, workflow_run_follow/results/list/stop) = 143.
        assert_eq!(tools.len(), 143);

        let known_scopes = loopback_scope_keys()
            .into_iter()
            .collect::<BTreeSet<&'static str>>();
        let mut names = BTreeSet::new();
        for tool in tools {
            let name = tool
                .get("name")
                .and_then(serde_json::Value::as_str)
                .expect("tool name");
            assert!(names.insert(name.to_string()), "duplicate tool name {name}");
            assert!(
                tool.get("description")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|description| !description.trim().is_empty()),
                "tool {name} must have a non-empty description"
            );
            assert_eq!(
                tool.pointer("/inputSchema/type")
                    .and_then(serde_json::Value::as_str),
                Some("object"),
                "tool {name} must declare an object input schema"
            );
            let scopes = tool
                .pointer("/_meta/sophia.local.requiredScopes")
                .and_then(serde_json::Value::as_array)
                .expect("scope metadata");
            assert!(!scopes.is_empty(), "tool {name} must declare local scopes");
            for scope in scopes {
                let scope = scope.as_str().expect("scope string");
                assert!(
                    known_scopes.contains(scope),
                    "tool {name} declared unknown scope {scope}"
                );
            }
            assert_eq!(
                tool.pointer("/_meta/sophia.local.scopeMode")
                    .and_then(serde_json::Value::as_str),
                Some(TOKEN_SCOPE_MODE),
                "tool {name} must declare scope mode"
            );
            assert_eq!(
                tool.pointer("/_meta/sophia.local.requiredScopeMode")
                    .and_then(serde_json::Value::as_str),
                Some(mcp_tool_required_scope_mode(name)),
                "tool {name} must declare required scope mode"
            );
            if name == "crdt_operation" {
                let operation_scopes = tool
                    .pointer("/_meta/sophia.local.operationScopes")
                    .and_then(serde_json::Value::as_object)
                    .expect("crdt_operation operation scopes");
                assert!(
                    operation_scopes.contains_key("document.write"),
                    "crdt_operation must expose document operation scopes"
                );
                for (operation_kind, scopes) in operation_scopes {
                    let scopes = scopes.as_array().unwrap_or_else(|| {
                        panic!("operation {operation_kind} scopes must be an array")
                    });
                    assert!(
                        !scopes.is_empty(),
                        "operation {operation_kind} must have scopes"
                    );
                    for scope in scopes {
                        let scope = scope.as_str().expect("operation scope string");
                        assert!(
                            known_scopes.contains(scope),
                            "operation {operation_kind} declared unknown scope {scope}"
                        );
                    }
                }
            }
        }
        assert!(names.contains("list_graphs"));
        assert!(names.contains("write_document"));
        assert!(names.contains("create_document_once"));
        assert!(names.contains("semantic_search"));
        assert!(names.contains("memory_semantic_recall"));
        assert!(names.contains("prepare_semantic_model"));
        assert!(names.contains("refresh_semantic_index"));
        assert!(names.contains("semantic_reason"));
        assert!(names.contains("graph_intuition"));
        assert!(names.contains("workflow_book_open"));
        assert!(names.contains("workflow_book_choose"));
        assert!(names.contains("workflow_book_apply"));
        assert!(names.contains("workflow_book_compose"));
        assert!(names.contains("workflow_book_validate"));
        assert!(names.contains("workflow_authoring_session"));
        assert!(names.contains("workflow_run_start"));
        assert!(names.contains("workflow_run_monitor"));
        for run_tool in [
            "workflow_plan_run",
            "workflow_run_follow",
            "workflow_run_results",
            "workflow_run_list",
            "workflow_run_stop",
        ] {
            assert!(names.contains(run_tool), "{run_tool}");
        }
        assert!(names.contains("source_pull"));
        assert!(names.contains("source_push"));
        assert!(names.contains("source_rebuild"));
    }

    #[test]
    fn is_known_mcp_tool_name_is_a_closed_allowlist() {
        assert!(is_known_mcp_tool_name("sparql_query"));
        assert!(is_known_mcp_tool_name("read_document"));
        assert!(is_known_mcp_tool_name("write_document"));
        assert!(is_known_mcp_tool_name("create_document_once"));
        // Identifier-shaped, but not a registered tool — must be rejected,
        // not merely "shape valid".
        assert!(!is_known_mcp_tool_name("MyPrivateDiagnosis"));
        assert!(!is_known_mcp_tool_name("sparql_query_but_typo"));
        assert!(!is_known_mcp_tool_name(""));
    }

    #[test]
    fn desktop_catalog_exposes_the_complete_agent_tool_surface() {
        let boundary = crate::cell_graph_boundary::CellGraphBoundary::for_test(None);
        let result = serde_json::to_value(mcp_tools_list_result_for_boundary(
            &boundary,
            crate::cell_graph_boundary::CellRole::Owner,
        ))
        .expect("desktop tools list serializes");
        let tools = result["tools"].as_array().expect("tools");

        // 143 registered tools minus the two explicitly optional CSS schemas.
        assert_eq!(tools.len(), 141);
        assert!(tools.iter().any(|tool| tool["name"] == "read_document"));
        assert!(tools.iter().any(|tool| tool["name"] == "write_document"));
        assert!(tools
            .iter()
            .any(|tool| tool["name"] == "create_document_once"));
    }

    #[test]
    fn cell_catalog_omits_profile_lifecycle_host_file_and_service_effect_tools() {
        let boundary = crate::cell_graph_boundary::CellGraphBoundary::for_test(Some("graph-a"));
        let result = serde_json::to_value(mcp_tools_list_result_for_boundary(
            &boundary,
            crate::cell_graph_boundary::CellRole::Owner,
        ))
        .expect("cell tools list serializes");
        let names = result["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect::<BTreeSet<_>>();

        // 115 catalog tools − 9 profile-denied − 2 optional CSS schemas
        // (opt-in, not default-discoverable) = 104. G4's two flow tools are
        // cell-visible (documents.write.crdt / documents.read). The three
        // source_* tools are cell-visible too: main's 0db7586 originally
        // fenced them (mcpProfileDenied) the day the registry gained them
        // unclassified, but 6e70030 "fix(cell): authorize graph source
        // tools for editors" (2026-09-06, upstream of the deployed
        // fix/cutover-history-sharing-20260920 engine line) superseded that
        // with real Editor+ role mapping (sources.read/write/rebuild are
        // classified Editor in `minimum_role_for_effect`) — the merge keeps
        // that later, deployed decision, not main's earlier blanket fence.
        // + the four workflow plan tools (graph-scoped, cell-visible) = 108,
        // + read_scan_text and scan_text_layer (graph-scoped) = 110,
        // + workflow_run_record (graph-scoped) = 111, + emporium_describe
        // (graph-scoped; emporium_vocab moved from global to graph-scoped and
        // stays visible) = 112, + the three whiteboard tools (graph-scoped) = 115,
        // + get_backlinks (graph-scoped) = 116, + the two semantic job tools = 118.
        // The six swarm tools are local-profile only: swarm_load reads host paths, and on a shared box
        // that would reach other graphs' files, so all six are denied in cell mode.
        // + artifact_outline and read_artifact_text (graph-scoped) = 120.
        assert_eq!(names.len(), 120);
        for added in ["custom_css", "agent_status", "agent_self_image", "status"] {
            assert!(names.contains(added), "missing default tool {added}");
        }
        for optional in ["read_custom_css", "write_custom_css"] {
            assert!(
                !names.contains(optional),
                "optional tool leaked into default discovery: {optional}"
            );
        }
        for denied in [
            "create_graph",
            "duplicate_graph",
            "graph_intuition",
            "list_graphs",
            "manage_graph",
            "upload_artifact",
            "workflow_authoring_session",
            "workflow_run_monitor",
            "workflow_run_start",
            "workflow_plan_run",
            "workflow_run_follow",
            "workflow_run_results",
            "workflow_run_list",
            "workflow_run_stop",
            "swarm_load",
            "swarm_query",
            "swarm_save_query",
            "swarm_query_named",
            "swarm_semantic_search",
            "swarm_traverse",
        ] {
            assert!(!names.contains(denied));
        }
        assert!(names.contains("read_document"));
        assert!(names.contains("get_job_status"));
        assert!(names.contains("create_document_once"));
        assert!(names.contains("source_pull"));
        assert!(names.contains("source_push"));
        assert!(names.contains("source_rebuild"));
    }

    /// A delegation token's `tools/list`: what it may call on its graph, and
    /// no graph argument anywhere (gardend fills it in).
    #[test]
    fn a_graph_bound_tool_list_has_no_graph_argument_and_only_callable_tools() {
        let boundary = crate::cell_graph_boundary::CellGraphBoundary::for_test(None);
        let member = crate::loopback_token_grants::grant_profile_scopes("member");
        let mut viewer = crate::loopback_token_grants::grant_profile_scopes("read-only");
        viewer.push("mcp.tools.call".into());
        let names_of = |scopes: &[String]| {
            let listed = serde_json::to_value(mcp_tools_list_result_for_bound_graph(
                &boundary, scopes, false,
            ))
            .unwrap();
            for tool in listed["tools"].as_array().unwrap() {
                let schema = tool["inputSchema"].to_string();
                assert!(
                    !schema.contains("\"graphId\"") && !schema.contains("\"graph_id\""),
                    "{}: {schema}",
                    tool["name"]
                );
            }
            listed["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["name"].as_str().unwrap().to_string())
                .collect::<BTreeSet<_>>()
        };
        let writer = names_of(&member);
        let reader = names_of(&viewer);
        for tool in [
            "read_document",
            "search_blocks",
            "datasheet_facts",
            "read_artifact",
        ] {
            assert!(writer.contains(tool) && reader.contains(tool), "{tool}");
        }
        for tool in [
            "write_document",
            "insert_blocks",
            "edit_comment",
            "create_wires",
            "create_artifact_text",
        ] {
            assert!(writer.contains(tool), "a member writes with {tool}");
            assert!(!reader.contains(tool), "a viewer is not offered {tool}");
        }
        for tool in [
            "list_graphs",
            "create_graph",
            "upload_artifact",
            "sparql_update",
            "rdf_load",
        ] {
            assert!(
                !writer.contains(tool),
                "{tool} is not for a graph-bound member"
            );
        }
        let write_document = serde_json::to_value(mcp_tools_list_result_for_bound_graph(
            &boundary, &member, false,
        ))
        .unwrap()["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "write_document")
            .cloned()
            .unwrap();
        // Flat since 2026-10-14 (OpenAI refuses a top-level allOf); the
        // document and content requirements are the handler's, and said in
        // the description.
        assert!(write_document["inputSchema"].get("allOf").is_none());
        assert!(write_document["inputSchema"]
            .to_string()
            .contains("documentId"));
        assert!(write_document["description"]
            .as_str()
            .unwrap()
            .contains("exactly one of content or tiptapJson"));
    }

    /// Every input schema a tools/list can hand out must be one OpenAI's
    /// function calling takes (Anthropic's and Gemini's take the same shape):
    /// a plain `type: "object"` at the top, with no `allOf`/`anyOf`/`oneOf`/
    /// `enum`/`const`/`not` (or `if`/`then`/`else`) there (OpenAI's words:
    /// "schema must have type 'object' and not have 'oneOf'/'anyOf'/'allOf'/
    /// 'enum'/'const'/'not' at the top level"); and, all the way down, an
    /// array schema always says its `items`, as one schema, and nothing points
    /// through `$ref`. OpenAI refused gardend's `write_document` for its
    /// top-level `allOf`, so no owner's or editor's chat could run on an OpenAI
    /// model (V-followups-vehicle, 2026-10-13). Walks the whole catalog and
    /// every list a caller gets: desktop, cell, and graph-bound for each grant.
    #[test]
    fn every_tool_input_schema_has_the_openai_compatible_shape() {
        fn walk(tool: &str, path: &str, schema: &serde_json::Value, problems: &mut Vec<String>) {
            let Some(object) = schema.as_object() else {
                if !schema.is_boolean() {
                    problems.push(format!(
                        "{tool}{path}: a schema must be an object or a boolean"
                    ));
                }
                return;
            };
            if object.contains_key("$ref") {
                problems.push(format!("{tool}{path}: $ref"));
            }
            let types: Vec<&str> = match object.get("type") {
                Some(serde_json::Value::String(t)) => vec![t.as_str()],
                Some(serde_json::Value::Array(ts)) => {
                    ts.iter().filter_map(|t| t.as_str()).collect()
                }
                _ => Vec::new(),
            };
            if types.contains(&"array") {
                match object.get("items") {
                    Some(items) if items.is_object() || items.is_boolean() => {}
                    Some(_) => problems.push(format!("{tool}{path}: items must be one schema")),
                    None => problems.push(format!("{tool}{path}: array schema missing items")),
                }
            }
            if let Some(properties) = object.get("properties") {
                match properties.as_object() {
                    Some(properties) => {
                        for (name, property) in properties {
                            walk(
                                tool,
                                &format!("{path}/properties/{name}"),
                                property,
                                problems,
                            );
                        }
                    }
                    None => problems.push(format!("{tool}{path}: properties must be an object")),
                }
            }
            for key in ["items", "additionalProperties"] {
                if let Some(child) = object.get(key).filter(|child| child.is_object()) {
                    walk(tool, &format!("{path}/{key}"), child, problems);
                }
            }
            for key in ["anyOf", "oneOf", "allOf"] {
                for (index, branch) in object
                    .get(key)
                    .and_then(serde_json::Value::as_array)
                    .into_iter()
                    .flatten()
                    .enumerate()
                {
                    walk(tool, &format!("{path}/{key}/{index}"), branch, problems);
                }
            }
        }

        fn audit(label: &str, listed: &McpToolsListResult) -> usize {
            let listed = serde_json::to_value(listed).unwrap();
            let tools = listed["tools"].as_array().expect("tools");
            let mut problems = Vec::new();
            for tool in tools {
                let name = tool["name"].as_str().unwrap_or("?");
                let schema = &tool["inputSchema"];
                let Some(top) = schema.as_object() else {
                    problems.push(format!("{name}: inputSchema must be an object"));
                    continue;
                };
                if top.get("type").and_then(serde_json::Value::as_str) != Some("object") {
                    problems.push(format!("{name}: top-level type must be \"object\""));
                }
                for key in [
                    "allOf", "anyOf", "oneOf", "enum", "const", "not", "if", "then", "else",
                ] {
                    if top.contains_key(key) {
                        problems.push(format!("{name}: top-level {key}"));
                    }
                }
                if let Some(required) = top.get("required") {
                    let declared = top.get("properties").and_then(serde_json::Value::as_object);
                    for field in required.as_array().into_iter().flatten() {
                        let field = field.as_str().unwrap_or("");
                        if !declared.is_some_and(|declared| declared.contains_key(field)) {
                            problems.push(format!("{name}: requires undeclared {field:?}"));
                        }
                    }
                }
                walk(name, "", schema, &mut problems);
            }
            assert!(problems.is_empty(), "{label}: {problems:#?}");
            tools.len()
        }

        assert_eq!(audit("catalog", &mcp_tools_list_result()), 143);
        let desktop = crate::cell_graph_boundary::CellGraphBoundary::for_test(None);
        let cell = crate::cell_graph_boundary::CellGraphBoundary::for_test(Some("graph-a"));
        for role in [
            crate::cell_graph_boundary::CellRole::Owner,
            crate::cell_graph_boundary::CellRole::Viewer,
        ] {
            assert!(
                audit(
                    "desktop",
                    &mcp_tools_list_result_with_optional(&desktop, role, true)
                ) > 0
            );
            assert!(
                audit(
                    "cell",
                    &mcp_tools_list_result_with_optional(&cell, role, true)
                ) > 0
            );
        }
        for grant in ["member", "read-only", "authoring", "session-all"] {
            let mut scopes = crate::loopback_token_grants::grant_profile_scopes(grant);
            scopes.push("mcp.tools.call".into());
            let listed = mcp_tools_list_result_for_bound_graph(&desktop, &scopes, true);
            assert!(audit(grant, &listed) > 0, "{grant}");
        }
    }

    #[test]
    fn tools_list_is_built_once_per_catalogue_state() {
        use crate::cell_graph_boundary::{CellGraphBoundary, CellRole};
        use std::sync::Arc;
        let boundary = Arc::new(CellGraphBoundary::for_test(None));
        let scopes = vec!["mcp.tools.read".to_string()];
        let first = cached_tools_list_result(&boundary, CellRole::Owner, false, false, &scopes);
        let again = cached_tools_list_result(&boundary, CellRole::Owner, false, false, &scopes);
        assert!(Arc::ptr_eq(&first, &again), "same state: same built list");
        let other_scopes = vec!["mcp.tools.read".to_string(), "documents.read".to_string()];
        let other =
            cached_tools_list_result(&boundary, CellRole::Owner, false, false, &other_scopes);
        assert!(!Arc::ptr_eq(&first, &other), "scopes are part of the state");
        let with_optional =
            cached_tools_list_result(&boundary, CellRole::Owner, true, false, &scopes);
        assert!(!Arc::ptr_eq(&first, &with_optional));
        // Equal to what the uncached path builds.
        let mut listed = mcp_tools_list_result_with_optional(&boundary, CellRole::Owner, false);
        annotate_callable(&mut listed, &scopes);
        let mut expected = serde_json::to_value(listed).unwrap();
        expected["_meta"] = first["_meta"].clone();
        assert_eq!(*first, expected);
        assert!(first["_meta"]["sophia.optionalCapabilities"].is_array());
        // Another boundary never reads this one's entry.
        let second_boundary = Arc::new(CellGraphBoundary::for_test(None));
        let theirs =
            cached_tools_list_result(&second_boundary, CellRole::Owner, false, false, &scopes);
        assert!(!Arc::ptr_eq(&first, &theirs));
    }

    /// `capture_event::ToolName` with this catalog (moved here from `capture_event`'s tests,
    /// which are below the catalog).
    #[cfg(feature = "headless")]
    #[test]
    fn tool_name_rejects_identifier_shaped_values_not_in_the_mcp_catalog() {
        use crate::capture_event::ToolName;
        // Shape-valid (matches the tool_name domain regex exactly) but not a
        // registered tool: the closed-catalog check must still reject it.
        // This is the concrete case the shape-only regex used to miss.
        assert!(ToolName::new("MyPrivateDiagnosis", is_known_mcp_tool_name).is_err());
        assert!(ToolName::new("sparql_query_but_not_real", is_known_mcp_tool_name).is_err());
        // A registered tool remains accepted.
        assert!(ToolName::new("write_document", is_known_mcp_tool_name).is_ok());
    }
}
