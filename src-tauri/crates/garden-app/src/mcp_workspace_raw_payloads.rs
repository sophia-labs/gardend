pub fn move_folder_payload(arguments: &serde_json::Value, folder_id: String) -> serde_json::Value {
    serde_json::json!({
        "folderId": folder_id,
        "newParentId": arguments
            .get("newParentId")
            .or_else(|| arguments.get("new_parent_id"))
            .or_else(|| arguments.get("parentId"))
            .or_else(|| arguments.get("parent_id"))
            .cloned()
            .unwrap_or(serde_json::Value::Null),
        "newOrder": arguments
            .get("newOrder")
            .or_else(|| arguments.get("new_order"))
            .or_else(|| arguments.get("order"))
            .cloned()
            .unwrap_or(serde_json::Value::Null),
    })
}

/// The graph a call names, in either spelling and in the order the guards in
/// front of the tools read them; empty when it names none.
pub fn mcp_raw_graph_id_argument(arguments: &serde_json::Value) -> String {
    crate::mcp_utils::mcp_arg_string(arguments, &["graphId", "graph_id"]).unwrap_or_default()
}

pub fn create_document_payload(arguments: &serde_json::Value) -> serde_json::Value {
    let mut payload = serde_json::json!({
        "documentId": arguments.get("documentId").cloned().unwrap_or(serde_json::Value::Null),
        "title": arguments.get("title").cloned().unwrap_or_else(|| serde_json::json!("Untitled")),
        "parentId": arguments.get("parentId").cloned().unwrap_or(serde_json::Value::Null),
        "order": arguments.get("order").cloned().unwrap_or(serde_json::Value::Null),
    });
    // An existing id is refused unless the caller says otherwise
    // (`workspace_ops::admit_document_create`).
    if let Some(if_exists) = arguments
        .get("ifExists")
        .or_else(|| arguments.get("if_exists"))
    {
        payload["ifExists"] = if_exists.clone();
    }
    // The workspace entry's kind ("workflow", "daily-note", ...), which
    // `workspace_ops::write_workspace_document` stores and the workspace
    // projection emits as `doc:documentKind`. Only a non-empty string is
    // carried: absent leaves an existing kind untouched.
    if let Some(kind) = arguments
        .get("documentKind")
        .or_else(|| arguments.get("document_kind"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|kind| !kind.is_empty())
    {
        payload["documentKind"] = serde_json::json!(kind);
    }
    payload
}

pub fn create_folder_payload(arguments: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "folderId": arguments.get("folderId").cloned().unwrap_or(serde_json::Value::Null),
        "name": crate::mcp_utils::mcp_arg_string(arguments, &["name", "title"])
            .unwrap_or_else(|| "Untitled Folder".to_string()),
        "parentId": arguments.get("parentId").cloned().unwrap_or(serde_json::Value::Null),
        "section": arguments.get("section").cloned().unwrap_or_else(|| serde_json::json!("documents")),
        "order": arguments.get("order").cloned().unwrap_or(serde_json::Value::Null),
    })
}

pub fn move_documents_payload(arguments: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "documentIds": arguments.get("documentIds").cloned().unwrap_or_else(|| serde_json::json!([])),
        "parentId": arguments.get("parentId").cloned().unwrap_or(serde_json::Value::Null),
        "order": arguments.get("order").cloned().unwrap_or(serde_json::Value::Null),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn move_folder_payload_preserves_aliases_and_absent_values_as_null() {
        let payload = move_folder_payload(
            &serde_json::json!({
                "new_parent_id": "folder-parent",
                "order": 7,
            }),
            "folder-a".to_string(),
        );

        assert_eq!(
            payload,
            serde_json::json!({
                "folderId": "folder-a",
                "newParentId": "folder-parent",
                "newOrder": 7,
            })
        );

        assert_eq!(
            move_folder_payload(&serde_json::json!({}), "folder-a".to_string()),
            serde_json::json!({
                "folderId": "folder-a",
                "newParentId": null,
                "newOrder": null,
            })
        );
    }

    #[test]
    fn raw_crdt_payload_helpers_preserve_route_defaults() {
        assert_eq!(
            mcp_raw_graph_id_argument(&serde_json::json!({ "graph_id": "graph-b" })),
            "graph-b"
        );
        assert_eq!(
            mcp_raw_graph_id_argument(
                &serde_json::json!({ "graph_id": "graph-b", "graphId": "graph-a" })
            ),
            "graph-a"
        );
        assert_eq!(mcp_raw_graph_id_argument(&serde_json::json!({})), "");
        assert_eq!(
            create_document_payload(&serde_json::json!({})),
            serde_json::json!({
                "documentId": null,
                "title": "Untitled",
                "parentId": null,
                "order": null,
            })
        );
        assert_eq!(
            create_folder_payload(&serde_json::json!({})),
            serde_json::json!({
                "folderId": null,
                "name": "Untitled Folder",
                "parentId": null,
                "section": "documents",
                "order": null,
            })
        );
        assert_eq!(
            move_documents_payload(&serde_json::json!({})),
            serde_json::json!({
                "documentIds": [],
                "parentId": null,
                "order": null,
            })
        );
    }

    /// `create_document` carries a non-empty `documentKind` to the
    /// `workspace.createDocument` op (the writer stores it on the workspace
    /// entry); an absent, null, empty or non-string kind stays absent, so the
    /// writer leaves an existing kind untouched.
    #[test]
    fn create_document_payload_passes_document_kind_through() {
        let payload = create_document_payload(&serde_json::json!({
            "documentId": "doc-wf",
            "title": "Plan",
            "documentKind": "workflow",
        }));
        assert_eq!(payload["documentKind"], "workflow", "{payload}");

        let snake = create_document_payload(&serde_json::json!({
            "title": "Today",
            "document_kind": " daily-note ",
        }));
        assert_eq!(snake["documentKind"], "daily-note", "{snake}");

        for absent in [
            serde_json::json!({ "title": "Plain" }),
            serde_json::json!({ "title": "Plain", "documentKind": null }),
            serde_json::json!({ "title": "Plain", "documentKind": "" }),
            serde_json::json!({ "title": "Plain", "documentKind": "  " }),
            serde_json::json!({ "title": "Plain", "documentKind": 7 }),
        ] {
            let payload = create_document_payload(&absent);
            assert!(
                payload.get("documentKind").is_none(),
                "{absent} -> {payload}"
            );
        }
    }

    #[test]
    fn raw_crdt_payload_helpers_preserve_camel_case_values() {
        let arguments = serde_json::json!({
            "graphId": "graph-a",
            "documentId": "doc-a",
            "folderId": "folder-a",
            "title": "Doc A",
            "name": "Folder A",
            "parentId": "parent-a",
            "section": "library",
            "documentIds": ["doc-a", "doc-b"],
            "order": 4,
        });

        assert_eq!(mcp_raw_graph_id_argument(&arguments), "graph-a");
        assert_eq!(
            create_document_payload(&arguments),
            serde_json::json!({
                "documentId": "doc-a",
                "title": "Doc A",
                "parentId": "parent-a",
                "order": 4,
            })
        );
        assert_eq!(
            create_folder_payload(&arguments),
            serde_json::json!({
                "folderId": "folder-a",
                "name": "Folder A",
                "parentId": "parent-a",
                "section": "library",
                "order": 4,
            })
        );
        assert_eq!(
            move_documents_payload(&arguments),
            serde_json::json!({
                "documentIds": ["doc-a", "doc-b"],
                "parentId": "parent-a",
                "order": 4,
            })
        );
    }
}
