//! The chats of the old desktop app, to read: one JSON file per conversation (`<profile>/chat/<session id>.json`), in
//! this profile and in the folder the old app kept for itself (`old_app`). Nothing here writes, moves or removes one.
//!
//! They are answered in the shape the hosted gateway uses for a person's imported conversations
//! (`GET /me/conversations`, `/{id}`, `/{id}/revisions/{revision}/messages`), so the page reads both with one reader.
//! The id of a conversation is the SHA-256 of its session id; its one revision is the SHA-256 of the file.

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

const CHAT_DIR: &str = "chat";
const ID_PREFIX: &str = "urn:sophia:conversation-archive:conversation:";
const TITLE_CHARS: usize = 80;
pub const MAX_PAGE: usize = 50;

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

struct OldChat {
    id: String,
    revision: String,
    graph_id: String,
    title: String,
    models: Vec<Value>,
    messages: Vec<Value>,
    voices: Map<String, Value>,
    parts: usize,
    first: Option<String>,
    last: Option<String>,
}

/// An ISO time from what the old app wrote: milliseconds in a message, text in a session.
fn iso_time(value: Option<&Value>) -> Option<String> {
    let at = match value? {
        Value::Number(ms) => chrono::DateTime::from_timestamp_millis(ms.as_i64()?)?,
        Value::String(text) => chrono::DateTime::parse_from_rfc3339(text.trim())
            .ok()?
            .with_timezone(&chrono::Utc),
        _ => return None,
    };
    Some(at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

fn text_of(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)?
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// The blocks of a message; a plain string is one text block.
fn blocks(message: &Value) -> Vec<Value> {
    match message.get("content") {
        Some(Value::String(text)) => vec![json!({ "type": "text", "text": text })],
        Some(Value::Array(blocks)) => blocks.clone(),
        _ => Vec::new(),
    }
}

/// What a tool answered, as text. A picture is named, not carried.
fn tool_output(message: &Value) -> String {
    blocks(message)
        .iter()
        .map(|block| match block.get("type").and_then(Value::as_str) {
            Some("text") => block["text"].as_str().unwrap_or_default().to_string(),
            Some("image") => format!(
                "[a picture, {}]",
                block["mimeType"].as_str().unwrap_or("image")
            ),
            _ => block.to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn is_tool_result(message: &Value) -> bool {
    message.get("role").and_then(Value::as_str) == Some("toolResult")
}

fn parse(bytes: &[u8]) -> Option<(String, OldChat)> {
    let session: Value = serde_json::from_slice(bytes).ok()?;
    let session_id = text_of(&session, "session_id")?;
    let written = session.get("messages")?.as_array()?;

    // A tool's answer is its own message in the file; a reader sees it with the call it answers.
    let results: HashMap<&str, &Value> = written
        .iter()
        .filter(|message| is_tool_result(message))
        .filter_map(|message| Some((message.get("toolCallId")?.as_str()?, message)))
        .collect();
    let called: BTreeSet<String> = written
        .iter()
        .flat_map(|message| blocks(message))
        .filter(|block| block["type"] == "toolCall")
        .filter_map(|block| block["id"].as_str().map(str::to_string))
        .collect();

    let mut messages = Vec::new();
    let mut voices = Map::new();
    let mut models: Vec<Value> = Vec::new();
    let mut part_count = 0;
    let mut title = text_of(&session, "title");
    for (index, message) in written.iter().enumerate() {
        let call = message.get("toolCallId").and_then(Value::as_str);
        if is_tool_result(message) && call.is_some_and(|id| called.contains(id)) {
            continue;
        }
        let id = format!("m{index}");
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("other");
        let mut parts = Vec::new();
        let mut part = |kind: &str, media: &str, content: Value| {
            parts.push(json!({
                "partId": format!("{id}-{}", parts.len()),
                "kind": kind,
                "mediaType": media,
                "content": content,
            }));
        };
        for block in blocks(message) {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => part("text", "text/markdown", block["text"].clone()),
                Some("thinking") => part("reasoning", "text/markdown", block["thinking"].clone()),
                Some("image") => {
                    let name = format!(
                        "A picture ({})",
                        block["mimeType"].as_str().unwrap_or("image")
                    );
                    part("attachment", "application/json", json!({ "name": name }));
                }
                Some("toolCall") => {
                    let result = block["id"].as_str().and_then(|id| results.get(id)).copied();
                    let failed =
                        result.is_some_and(|result| result["isError"].as_bool() == Some(true));
                    let said = result.map(tool_output);
                    let activity = json!({
                        "toolName": block["name"],
                        "state": if failed { "error" } else if result.is_some() { "completed" } else { "pending" },
                        "input": block["arguments"],
                        "output": if failed { Value::Null } else { json!(said) },
                        "error": if failed { json!(said) } else { Value::Null },
                    });
                    part(
                        "tool-activity",
                        "application/json",
                        json!(activity.to_string()),
                    );
                }
                other => part(
                    other.unwrap_or("unknown"),
                    "application/json",
                    block.clone(),
                ),
            }
        }
        // A turn that failed has its reason beside it and often no words.
        if let Some(error) = text_of(message, "errorMessage") {
            part("text", "text/plain", json!(error));
        }
        if title.is_none() && role == "user" {
            title = blocks(message)
                .iter()
                .find_map(|block| text_of(block, "text"))
                .map(|text| {
                    let line = text.lines().next().unwrap_or_default().trim();
                    let mut short: String = line.chars().take(TITLE_CHARS).collect();
                    if line.chars().count() > TITLE_CHARS {
                        short.push('…');
                    }
                    short
                });
        }
        if let (true, Some(model)) = (role == "assistant", text_of(message, "model")) {
            let provider = text_of(message, "provider");
            voices.insert(
                id.clone(),
                json!({ "modelId": model, "providerId": provider, "basis": "source-recorded" }),
            );
            let entry = json!({ "id": model, "provider": provider });
            if !models.contains(&entry) {
                models.push(entry);
            }
        }
        part_count += parts.len();
        messages.push(json!({
            "messageId": id,
            "role": if is_tool_result(message) { "tool" } else { role },
            "occurredAt": iso_time(message.get("timestamp")),
            "state": "recorded",
            "parts": parts,
        }));
    }
    let times = |key: &str| iso_time(session.get(key));
    let of = |message: Option<&Value>| {
        message
            .and_then(|message| message["occurredAt"].as_str())
            .map(str::to_string)
    };
    Some((
        session_id.clone(),
        OldChat {
            id: format!("{ID_PREFIX}{}", sha256_hex(session_id.as_bytes())),
            revision: sha256_hex(bytes),
            graph_id: text_of(&session, "graph_id").unwrap_or_default(),
            title: title
                .filter(|title| !title.is_empty())
                .unwrap_or_else(|| "Untitled conversation".to_string()),
            models,
            first: of(messages.first()).or_else(|| times("created_at")),
            last: of(messages.last()).or_else(|| times("updated_at")),
            messages,
            voices,
            parts: part_count,
        },
    ))
}

/// Where old chats are looked for: this profile, then the old app's own folder.
pub fn folders(profile_dir: &Path) -> Vec<PathBuf> {
    std::iter::once(profile_dir.to_path_buf())
        .chain(crate::old_app::profile_dir(profile_dir))
        .map(|dir| dir.join(CHAT_DIR))
        .collect()
}

/// Every old chat with something in it, newest first. A file that is not one is passed over; of two files for one
/// session, the first folder's is read.
fn read_all(folders: &[PathBuf]) -> Vec<OldChat> {
    let mut seen = BTreeSet::new();
    let mut chats = Vec::new();
    for folder in folders {
        let Ok(entries) = std::fs::read_dir(folder) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .collect();
        files.sort();
        for path in files {
            match std::fs::read(&path).ok().as_deref().and_then(parse) {
                Some((session, chat)) => {
                    if seen.insert(session) && !chat.messages.is_empty() {
                        chats.push(chat);
                    }
                }
                None => log::warn!("old chats: {} is not a conversation", path.display()),
            }
        }
    }
    chats.sort_by(|a, b| b.last.cmp(&a.last).then_with(|| a.id.cmp(&b.id)));
    chats
}

fn revision_row(chat: &OldChat) -> Value {
    json!({
        "revisionId": chat.revision,
        "title": chat.title,
        "messageCount": chat.messages.len(),
        "partCount": chat.parts,
    })
}

/// A page of the list, newest first. `after` is the last id of the page before.
pub fn catalogue(folders: &[PathBuf], after: Option<&str>, limit: usize) -> Result<Value, String> {
    let chats = read_all(folders);
    let start = match after {
        None => 0,
        Some(after) => {
            1 + chats
                .iter()
                .position(|chat| chat.id == after)
                .ok_or("that place in the list is gone; read it from the start")?
        }
    };
    let page: Vec<&OldChat> = chats
        .iter()
        .skip(start)
        .take(limit.clamp(1, MAX_PAGE))
        .collect();
    let more = start + page.len() < chats.len();
    Ok(json!({
        "schema": "sophia.private-conversation-catalogue.v1",
        "items": page.iter().map(|chat| json!({
            "conversationId": chat.id,
            "graphId": chat.graph_id,
            "revision": revision_row(chat),
            "revisionCount": 1,
            "firstOccurredAt": chat.first,
            "lastOccurredAt": chat.last,
            "models": chat.models,
        })).collect::<Vec<_>>(),
        "nextCursor": if more { json!(page.last().map(|chat| &chat.id)) } else { Value::Null },
    }))
}

/// One conversation's revisions (always one), or none of that id.
pub fn conversation(folders: &[PathBuf], id: &str, owner: &str) -> Option<Value> {
    let chat = read_all(folders).into_iter().find(|chat| chat.id == id)?;
    Some(json!({
        "conversationId": chat.id,
        "audience": { "kind": "owner-only", "ownerPrincipal": owner },
        "revisions": [revision_row(&chat)],
    }))
}

/// A page of messages, in order, or none of that id and revision.
pub fn messages(
    folders: &[PathBuf],
    id: &str,
    revision: &str,
    cursor: usize,
    limit: usize,
) -> Option<Value> {
    let chat = read_all(folders)
        .into_iter()
        .find(|chat| chat.id == id && chat.revision == revision)?;
    let total = chat.messages.len();
    let page: Vec<Value> = chat
        .messages
        .into_iter()
        .skip(cursor)
        .take(limit.clamp(1, MAX_PAGE))
        .collect();
    let next = cursor.saturating_add(page.len());
    let voices: Map<String, Value> = page
        .iter()
        .filter_map(|message| message["messageId"].as_str())
        .filter_map(|id| Some((id.to_string(), chat.voices.get(id)?.clone())))
        .collect();
    Some(json!({
        "conversationId": chat.id,
        "revisionId": chat.revision,
        "cursor": cursor,
        "messages": page,
        "nextCursor": if next < total { json!(next) } else { Value::Null },
        "totalMessages": total,
        "completeness": { "status": "complete", "reason": "The older app's own file." },
        "voice": { "byMessage": voices },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Folder(PathBuf);
    impl Folder {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("old-chats-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn write(&self, name: &str, value: &Value) {
            std::fs::write(self.0.join(name), value.to_string()).unwrap();
        }
    }
    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn session(id: &str, at: i64) -> Value {
        json!({
            "session_id": id, "title": null, "graph_id": "garden", "model": "m",
            "created_at": "2026-06-03T10:00:00.000Z", "updated_at": "2026-06-03T10:00:09.000Z",
            "messages": [
                { "role": "user", "timestamp": at, "content": [{ "type": "text", "text": format!("Question {id}\nand more") }] },
                { "role": "assistant", "timestamp": at + 1000, "model": "a/b", "provider": "openrouter", "content": [
                    { "type": "thinking", "thinking": "hm" },
                    { "type": "toolCall", "id": "t1", "name": "read_document", "arguments": { "id": "d" } },
                    { "type": "toolCall", "id": "t2", "name": "view", "arguments": {} },
                ] },
                { "role": "toolResult", "timestamp": at + 2000, "toolCallId": "t1", "toolName": "read_document", "isError": false,
                  "content": [{ "type": "text", "text": "the page" }, { "type": "image", "data": "QUJD", "mimeType": "image/png" }] },
                { "role": "toolResult", "timestamp": at + 2000, "toolCallId": "t2", "toolName": "view", "isError": true,
                  "content": [{ "type": "text", "text": "no such thing" }] },
                { "role": "assistant", "timestamp": at + 3000, "model": "a/b", "provider": "openrouter", "content": [], "errorMessage": "The model stopped." },
            ],
        })
    }

    #[test]
    fn an_old_chat_reads_with_its_tools_voices_and_times_and_stays_as_it_was() {
        let folder = Folder::new();
        folder.write("one.json", &session("one", 1_780_000_000_000));
        folder.write("broken.json", &json!("not a conversation"));
        folder.write(
            "empty.json",
            &json!({ "session_id": "empty", "messages": [] }),
        );
        let before = std::fs::read(folder.0.join("one.json")).unwrap();
        let folders = [folder.0.clone()];

        let list = catalogue(&folders, None, 50).unwrap();
        assert_eq!(list["items"].as_array().unwrap().len(), 1, "{list}");
        let item = &list["items"][0];
        let id = item["conversationId"].as_str().unwrap();
        assert!(id.len() == ID_PREFIX.len() + 64 && id.starts_with(ID_PREFIX));
        assert_eq!(item["revision"]["title"], "Question one");
        assert_eq!(item["revision"]["messageCount"], 3);
        assert_eq!(
            item["models"],
            json!([{ "id": "a/b", "provider": "openrouter" }])
        );

        let revision = item["revision"]["revisionId"].as_str().unwrap();
        assert_eq!(
            conversation(&folders, id, "user:owner").unwrap()["audience"]["ownerPrincipal"],
            "user:owner"
        );
        let page = messages(&folders, id, revision, 0, 50).unwrap();
        let parts = page["messages"][1]["parts"].as_array().unwrap();
        assert_eq!(parts[0]["kind"], "reasoning");
        let tool: Value = serde_json::from_str(parts[1]["content"].as_str().unwrap()).unwrap();
        assert_eq!(tool["output"], "the page\n[a picture, image/png]");
        let failed: Value = serde_json::from_str(parts[2]["content"].as_str().unwrap()).unwrap();
        assert_eq!(
            (failed["state"].as_str(), failed["error"].as_str()),
            (Some("error"), Some("no such thing"))
        );
        assert_eq!(
            page["messages"][2]["parts"][0]["content"],
            "The model stopped."
        );
        assert_eq!(
            page["messages"][0]["occurredAt"],
            "2026-05-28T20:26:40.000Z"
        );
        assert_eq!(page["voice"]["byMessage"]["m1"]["modelId"], "a/b");
        assert_eq!(page["nextCursor"], Value::Null);
        assert!(!page.to_string().contains("QUJD"));
        assert_eq!(std::fs::read(folder.0.join("one.json")).unwrap(), before);
    }

    #[test]
    fn the_list_is_newest_first_in_pages_and_a_session_is_listed_once() {
        let (here, there) = (Folder::new(), Folder::new());
        for (n, at) in [(1, 1_000), (2, 3_000), (3, 2_000)] {
            here.write(&format!("{n}.json"), &session(&format!("s{n}"), at));
        }
        there.write("2.json", &session("s2", 9_000));
        there.write("4.json", &session("s4", 4_000));
        let folders = [here.0.clone(), there.0.clone()];
        let mut titles = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let page = catalogue(&folders, after.as_deref(), 2).unwrap();
            for item in page["items"].as_array().unwrap() {
                titles.push(item["revision"]["title"].as_str().unwrap().to_string());
            }
            match page["nextCursor"].as_str() {
                Some(next) => after = Some(next.to_string()),
                None => break,
            }
        }
        assert_eq!(
            titles,
            ["Question s4", "Question s2", "Question s3", "Question s1"]
        );
        assert!(catalogue(&folders, Some("gone"), 2).is_err());

        let id = catalogue(&folders, None, 1).unwrap()["items"][0].clone();
        let (cid, rid) = (
            id["conversationId"].as_str().unwrap(),
            id["revision"]["revisionId"].as_str().unwrap(),
        );
        let first = messages(&folders, cid, rid, 0, 2).unwrap();
        assert_eq!(
            (
                first["messages"].as_array().unwrap().len(),
                &first["nextCursor"]
            ),
            (2, &json!(2))
        );
        let last = messages(&folders, cid, rid, 2, 2).unwrap();
        assert_eq!(
            (
                last["messages"].as_array().unwrap().len(),
                &last["nextCursor"]
            ),
            (1, &Value::Null)
        );
        assert!(messages(&folders, cid, "other", 0, 2).is_none());
    }
}
