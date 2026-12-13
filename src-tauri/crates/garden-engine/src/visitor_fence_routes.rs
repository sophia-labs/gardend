//! The visitor fence at public mode's REST door: which REST routes a fence admits for one request (trash and restore of
//! one's own documents), and the 404 for a route that names a trashed document. The fence itself (`fence_for`, the
//! ownership and content checks) is `visitor_fence`'s.
//!
//! Split out of `visitor_fence` (S5 cut-prep): these read public mode and the loopback state, which are garden-app's,
//! while the fence is the engine's (the room code consults it). The bodies are unchanged, but for one argument:
//! `rest_admission` hands `fence_for` public mode's visitor folders, which it took the public mode to find.

use crate::app_runtime::AppHandle;
use crate::visitor_fence::{
    fence_for, own_document, trashed_documents, FenceContext, NoFence, VisitorAccount,
};

/// A public request for a route that names a document in the Trash: 404.
pub async fn trashed_route_refusal(
    app: &AppHandle,
    matched_path: &str,
    path: &str,
) -> Option<String> {
    let graph = crate::cell_graph_boundary::path_parameter(matched_path, path, "{graph_id}")?;
    let document = crate::cell_graph_boundary::path_parameter(matched_path, path, "{document_id}")
        .or_else(|| crate::cell_graph_boundary::path_parameter(matched_path, path, "{doc_id}"))?;
    let graph = crate::loopback_self_host_routes::decode_segment(graph);
    let document = crate::loopback_self_host_routes::decode_segment(document);
    match trashed_documents(app, &graph).await {
        Ok(trashed) if trashed.contains(document.trim()) => {
            Some(format!("no document {document} in {graph}"))
        }
        Ok(_) => None,
        // The route itself answers for a graph that is not there.
        Err(_) => None,
    }
}

/// The two REST routes a fence may admit: the scopes each needs (lent for the
/// one request) and the document it names.
fn fenced_rest_route(
    method: &axum::http::Method,
    matched_path: &str,
) -> Option<&'static [&'static str]> {
    match (method.as_str(), matched_path) {
        ("DELETE", "/navigation/{graph_id}/documents/{document_id}") => {
            Some(&["workspace.delete.crdt", "artifacts.delete"])
        }
        ("POST", "/navigation/{graph_id}/trash/{artifact_id}/restore") => {
            Some(&["workspace.write.crdt", "artifacts.write"])
        }
        _ => None,
    }
}

/// `None`: not a route a fence admits (public mode's gate decides). Else the
/// fence context to run the handler in, or the refusal.
pub async fn rest_admission(
    state: &crate::loopback_state::LoopbackState,
    public: &crate::public_mode::PublicMode,
    method: &axum::http::Method,
    matched_path: &str,
    path: &str,
    query: Option<&str>,
    account_token: Option<&str>,
) -> Option<Result<FenceContext, (axum::http::StatusCode, &'static str, String)>> {
    use axum::http::StatusCode;
    let lent = fenced_rest_route(method, matched_path)?;
    public.visitor_folders()?;
    let refuse = |status, code, message: String| Some(Err((status, code, message)));
    let graph = crate::cell_graph_boundary::path_parameter(matched_path, path, "{graph_id}")
        .map(crate::loopback_self_host_routes::decode_segment)
        .unwrap_or_default();
    let document = crate::cell_graph_boundary::path_parameter(
        matched_path,
        path,
        if matched_path.contains("{document_id}") {
            "{document_id}"
        } else {
            "{artifact_id}"
        },
    )
    .map(crate::loopback_self_host_routes::decode_segment)
    .unwrap_or_default();
    if !public.is_public_graph(&graph) {
        return refuse(
            StatusCode::NOT_FOUND,
            "graph_not_found",
            "graph not found".into(),
        );
    }
    if matched_path.ends_with("/restore")
        && !query
            .unwrap_or_default()
            .split('&')
            .any(|pair| pair == "kind=document")
    {
        return refuse(
            StatusCode::FORBIDDEN,
            "public_read_only",
            "a visitor restores only their own documents (?kind=document)".into(),
        );
    }
    let Some(token) = account_token else {
        return refuse(
            StatusCode::FORBIDDEN,
            "public_read_only",
            NoFence::NotAnAccount.message(&graph),
        );
    };
    let accounts = public.accounts()?;
    let identity = match accounts.verify(token) {
        Ok(identity) => identity,
        Err(_) => {
            return refuse(
                StatusCode::UNAUTHORIZED,
                "invalid_account_token",
                "invalid or expired Sophia account token (sign in again)".into(),
            )
        }
    };
    let account = VisitorAccount {
        sub: identity.sub,
        email_verified: identity.email_verified,
    };
    let fence = match fence_for(public.visitor_folders(), Some(&account), &graph) {
        Ok(fence) => fence,
        Err(why) => return refuse(StatusCode::FORBIDDEN, why.code(), why.message(&graph)),
    };
    let folders = public.visitor_folders()?;
    if let Err(retry) = folders.take_write(&fence.account, &fence.quotas) {
        return refuse(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            format!("slow down: try again in {retry} s"),
        );
    }
    let checked = fence.clone();
    let owned = async {
        let graph_dir = crate::graph_paths::existing_graph_dir(&state.app, &graph)?;
        let room =
            crate::crdt_engine::workspace_ops::workspace_room(&state.app, &graph, &graph_dir)
                .await?;
        let id = document.clone();
        room.with_doc(move |doc| {
            use yrs::Transact;
            let txn = doc.transact();
            own_document(&txn, &checked, &id).map(|_| ())
        })
        .await
    }
    .await;
    if let Err(error) = owned {
        return refuse(StatusCode::FORBIDDEN, "visitor_fence", error);
    }
    Some(Ok(FenceContext {
        fence,
        lent_scopes: lent.iter().map(|scope| (*scope).to_string()).collect(),
    }))
}
