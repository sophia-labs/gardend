//! What a person could do only in the old desktop app, through the real router on a throwaway profile: the model keys,
//! a picture redrawn with them, the old chats, and the example graph. Keys here are fakes; no test asks the Keychain.

use crate::graph_archive_export_tests::{post, request, tool, with_gardend, Reply, MASTER};
use crate::loopback_client_token_service::create_client_token;
use crate::loopback_client_token_types::CreateLoopbackClientTokenInput;
use crate::loopback_state::LoopbackState;
use axum::http::StatusCode;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

const FAKE: &str = "sk-fake-one-app-key";
const PICTURE: &str = "data:image/png;base64,QUJD";

/// Variables of this process, put back afterwards. The caller holds the lock for them (`with_gardend`).
struct Env(Vec<(&'static str, Option<std::ffi::OsString>)>);
impl Env {
    fn set(values: &[(&'static str, Option<&str>)]) -> Self {
        Self(
            values
                .iter()
                .map(|(name, value)| {
                    let before = std::env::var_os(name);
                    match value {
                        Some(value) => std::env::set_var(name, value),
                        None => std::env::remove_var(name),
                    }
                    (*name, before)
                })
                .collect(),
        )
    }
}
impl Drop for Env {
    fn drop(&mut self) {
        for (name, before) in &self.0 {
            match before {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }
}

async fn control(state: &Arc<LoopbackState>, token: &str, name: &str, arguments: Value) -> Reply {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": name, "arguments": arguments } });
    post(state, "/control/mcp", Some(token), body).await
}

async fn said(state: &Arc<LoopbackState>, name: &str, arguments: Value) -> Value {
    let reply = control(state, MASTER, name, arguments).await;
    assert_eq!(reply.status, StatusCode::OK, "{name}: {}", reply.text());
    let body = reply.json();
    assert!(body["error"].is_null(), "{name}: {body}");
    body["result"]["structuredContent"].clone()
}

fn token(state: &Arc<LoopbackState>, grant: &str) -> String {
    create_client_token(
        &state.app,
        CreateLoopbackClientTokenInput {
            label: Some(format!("one-app {grant}")),
            scopes: None,
            grant_profile_id: Some(grant.into()),
            expires_in_days: None,
        },
    )
    .unwrap()
    .token
}

fn openrouter(answer: &Value) -> Value {
    answer["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["provider"] == "openrouter")
        .unwrap()
        .clone()
}

#[test]
fn the_owner_sets_replaces_and_removes_a_model_key_and_is_never_told_it() {
    with_gardend("model-keys", |state, root| {
        let old_app = root.join("old-app");
        std::fs::create_dir_all(&old_app).unwrap();
        let old_file = old_app.join("provider-keys.json");
        std::fs::write(
            &old_file,
            json!({ "schema_version": 1, "keys": { "openrouter": "sk-fake-from-old-app" } })
                .to_string(),
        )
        .unwrap();
        let _env = Env::set(&[
            ("SOPHIA_OPENROUTER_API_KEY", None),
            ("GARDEN_KEYCHAIN_SERVICE", Some("off")),
            ("GARDEN_OLD_APP_PROFILE", Some(old_app.to_str().unwrap())),
        ]);
        crate::app_runtime::async_runtime::block_on(async {
            let none = openrouter(&said(&state, "model_keys", json!({})).await);
            assert_eq!(
                none,
                json!({ "provider": "openrouter", "set": false, "source": null, "inOldApp": true })
            );

            let set = said(
                &state,
                "model_key_set",
                json!({ "provider": "openrouter", "key": FAKE }),
            )
            .await;
            assert_eq!(openrouter(&set)["source"], "settings");
            let saved = std::fs::read_to_string(root.join("profile/services.env")).unwrap();
            assert!(
                saved.contains(&format!("OPENROUTER_API_KEY={FAKE}\n")),
                "the store `gardend chat key set` writes"
            );
            assert_eq!(
                crate::local_provider_keys::provider_key(&state.app, "openrouter").as_deref(),
                Some(FAKE),
                "the engine's own calls read it there"
            );

            let old = said(
                &state,
                "model_key_set",
                json!({ "provider": "openrouter", "from": "old-app" }),
            )
            .await;
            assert_eq!(openrouter(&old)["source"], "settings");
            let listed = said(&state, "model_keys", json!({})).await;
            for answer in [&set, &old, &listed] {
                assert!(!answer.to_string().contains("sk-fake"), "{answer}");
            }
            assert!(
                std::fs::read_to_string(&old_file)
                    .unwrap()
                    .contains("sk-fake-from-old-app"),
                "the old app's file stays as it was"
            );

            let refused = control(
                &state,
                MASTER,
                "model_key_set",
                json!({ "provider": "openrouter", "key": "sk-fake two" }),
            )
            .await;
            assert_eq!(refused.json()["error"]["data"]["reason"], "invalid_key");
            assert!(!refused.text().contains("sk-fake"), "{}", refused.text());

            let gone = said(
                &state,
                "model_key_remove",
                json!({ "provider": "openrouter" }),
            )
            .await;
            assert_eq!(openrouter(&gone)["set"], false);
            assert_eq!(
                crate::local_provider_keys::provider_key(&state.app, "openrouter"),
                None
            );

            let member = token(&state, "member");
            for name in [
                "model_keys",
                "model_key_set",
                "model_key_remove",
                "create_example_graph",
            ] {
                let reply = control(
                    &state,
                    &member,
                    name,
                    json!({ "provider": "openrouter", "key": FAKE }),
                )
                .await;
                assert_eq!(
                    reply.json()["error"]["data"]["reason"],
                    "not_owner",
                    "{name}"
                );
            }
            assert_eq!(
                crate::local_provider_keys::provider_key(&state.app, "openrouter"),
                None
            );
        });
    });
}

/// A listener where OpenRouter would be: what it was sent, and a picture back.
async fn image_model(seen: Arc<Mutex<Vec<(String, Value)>>>) -> String {
    let app = axum::Router::new().route(
        "/chat/completions",
        axum::routing::post(
            move |headers: axum::http::HeaderMap, axum::Json(body): axum::Json<Value>| {
                let seen = seen.clone();
                async move {
                    let auth = headers["authorization"].to_str().unwrap().to_string();
                    seen.lock().unwrap().push((auth, body));
                    axum::Json(json!({ "choices": [{ "message": { "images": [
                        { "image_url": { "url": "data:image/png;base64,REVG" } } ] } }] }))
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    format!("http://{address}")
}

#[test]
fn the_engine_redraws_a_picture_with_its_own_key() {
    with_gardend("picture", |state, root| {
        let _env = Env::set(&[
            ("SOPHIA_OPENROUTER_API_KEY", None),
            ("GARDEN_KEYCHAIN_SERVICE", Some("off")),
            ("GARDEN_OPENROUTER_URL", None),
        ]);
        crate::app_runtime::async_runtime::block_on(async {
            let seen = Arc::new(Mutex::new(Vec::new()));
            std::env::set_var("GARDEN_OPENROUTER_URL", image_model(seen.clone()).await);
            let ask = json!({ "imageDataUrl": PICTURE, "prompt": "make it blue" });

            let keyless = control(&state, MASTER, "edit_picture", ask.clone())
                .await
                .json();
            assert_eq!(
                keyless["error"]["data"]["reason"], "no_model_key",
                "{keyless}"
            );
            assert!(seen.lock().unwrap().is_empty());

            // A key saved by `gardend chat key set`, used by a member of this Sophia.
            crate::selfhost::chat::set_key(&root.join("profile"), FAKE).unwrap();
            let member = control(
                &state,
                &token(&state, "member"),
                "edit_picture",
                ask.clone(),
            )
            .await;
            assert_eq!(
                member.json()["result"]["structuredContent"],
                json!({ "imageDataUrl": "data:image/png;base64,REVG" }),
                "{}",
                member.text()
            );
            assert!(!member.text().contains(FAKE));
            let (auth, body) = seen.lock().unwrap().remove(0);
            assert_eq!(auth, format!("Bearer {FAKE}"));
            assert_eq!(body["messages"][0]["content"][0]["text"], "make it blue");
            assert_eq!(
                body["messages"][0]["content"][1]["image_url"]["url"],
                PICTURE
            );

            let reader = control(&state, &token(&state, "read-only"), "edit_picture", ask).await;
            assert_eq!(reader.json()["error"]["code"], -32003, "{}", reader.text());
            let words = control(
                &state,
                MASTER,
                "edit_picture",
                json!({ "imageDataUrl": "data:text/html;base64,QQ==", "prompt": "x" }),
            )
            .await;
            assert!(words.json()["error"].is_object());
            assert!(seen.lock().unwrap().is_empty(), "neither reached the model");
        });
    });
}

#[test]
fn the_old_apps_chats_are_read_by_the_owner_alone() {
    with_gardend("old-chats", |state, root| {
        let old_app = root.join("old-app");
        std::fs::create_dir_all(old_app.join("chat")).unwrap();
        let file = old_app.join("chat/s1.json");
        std::fs::write(&file, json!({ "session_id": "s1", "graph_id": "garden", "messages": [
            { "role": "user", "timestamp": 1_780_000_000_000_i64, "content": [{ "type": "text", "text": "Where were we?" }] } ] }).to_string()).unwrap();
        let before = std::fs::read(&file).unwrap();
        let _env = Env::set(&[("GARDEN_OLD_APP_PROFILE", Some(old_app.to_str().unwrap()))]);
        crate::app_runtime::async_runtime::block_on(async {
            let get = |path: String, key: String| {
                let state = state.clone();
                async move {
                    request(
                        &state,
                        "GET",
                        &path,
                        Some(&key),
                        "application/json",
                        Vec::new(),
                    )
                    .await
                }
            };
            let list = get(
                "/me/conversations?limit=50&order=recent".into(),
                MASTER.into(),
            )
            .await;
            assert_eq!(list.status, StatusCode::OK, "{}", list.text());
            let list = list.json();
            let item = &list["items"][0];
            assert_eq!(item["revision"]["title"], "Where were we?");
            let id = item["conversationId"].as_str().unwrap().replace(':', "%3A");
            let revision = item["revision"]["revisionId"].as_str().unwrap();
            let detail = get(format!("/me/conversations/{id}"), MASTER.into())
                .await
                .json();
            assert_eq!(detail["audience"]["ownerPrincipal"], "user:owner");
            let pages =
                format!("/me/conversations/{id}/revisions/{revision}/messages?cursor=0&limit=50");
            let page = get(pages.clone(), MASTER.into()).await.json();
            assert_eq!(page["messages"][0]["parts"][0]["content"], "Where were we?");

            let member = token(&state, "member");
            for path in [
                "/me/conversations".to_string(),
                format!("/me/conversations/{id}"),
                pages,
            ] {
                assert_eq!(
                    get(path.clone(), member.clone()).await.status,
                    StatusCode::FORBIDDEN,
                    "{path}"
                );
            }
            assert_eq!(std::fs::read(&file).unwrap(), before);
        });
    });
}

#[test]
fn the_example_graph_is_made_when_asked_and_never_over_a_graph() {
    with_gardend("example", |state, root| {
        crate::app_runtime::async_runtime::block_on(async {
            let folder = root.join("profile/graphs/onboarding");
            assert!(!folder.exists(), "never unasked");
            let made = said(&state, "create_example_graph", json!({})).await;
            assert_eq!(made["graphId"], "onboarding");
            let listed = tool(&state, "list_documents", json!({ "graphId": "onboarding" })).await;
            let text = listed.to_string();
            assert!(text.contains("garden-101"), "{text}");
            let page = tool(
                &state,
                "read_document",
                json!({ "graphId": "onboarding", "documentId": "garden-101" }),
            )
            .await;
            assert!(page.to_string().len() > 1000, "{page}");
            let pages = listed["documents"].as_array().unwrap();
            assert_eq!(pages.len(), 8, "{listed}");
            for page in pages {
                assert!(
                    page["title"]
                        .as_str()
                        .is_some_and(|title| !title.is_empty()),
                    "{page}"
                );
            }
            let wires = tool(
                &state,
                "get_wires",
                json!({ "graphId": "onboarding", "documentId": "faqs" }),
            )
            .await
            .to_string();
            assert!(wires.contains("infotech-timeline"), "connected: {wires}");
            assert!(
                !wires.contains("onboarding-v2"),
                "within this graph: {wires}"
            );

            tool(&state, "write_document", json!({ "graphId": "onboarding", "documentId": "mine", "title": "Mine", "content": "My own page." })).await;
            let again = control(&state, MASTER, "create_example_graph", json!({}))
                .await
                .json();
            assert_eq!(again["error"]["data"]["reason"], "graph_exists", "{again}");
            let mine = tool(
                &state,
                "read_document",
                json!({ "graphId": "onboarding", "documentId": "mine" }),
            )
            .await;
            assert!(mine.to_string().contains("My own page."));
        });
    });
}
