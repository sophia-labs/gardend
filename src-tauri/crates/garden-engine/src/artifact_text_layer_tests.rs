//! Acceptance step 1 of the drama project's contract (E2a), through MCP and nothing else: the two
//! books are uploaded with `upload_artifact` from the same files the garden-text tests read, then
//! read back with `artifact_outline` and `read_artifact_text`, each call through the dispatch
//! registry's handler, the path a tools/call takes after authorization. A real engine in a
//! disposable profile; no mocks.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::local_jobs::LocalJobRegistry;
use crate::mcp_dispatch_registry::{lookup, McpCallCtx};

const GRAPH: &str = "drama-e2a";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("crates/garden-text/tests/fixtures")
        .join(name)
}

fn gt_path() -> PathBuf {
    fixture("nietzsche-geburt-der-tragoedie.epub")
}

fn udt_path() -> PathBuf {
    fixture("benjamin-ursprung-des-deutschen-trauerspiels.epub")
}

struct Env {
    app: crate::app_runtime::AppHandle,
    jobs: Arc<LocalJobRegistry>,
    scratch: PathBuf,
}

impl Env {
    /// A tools/call with exactly these arguments.
    fn call_raw(&self, name: &str, args: Value) -> Result<Value, String> {
        let entry = lookup(name).unwrap_or_else(|| panic!("dispatch entry for {name}"));
        let ctx = McpCallCtx {
            app: self.app.clone(),
            jobs: &self.jobs,
        };
        crate::app_runtime::async_runtime::block_on((entry.handler)(&ctx, &args))
            .map_err(|error| error.to_string())
    }

    fn call(&self, name: &str, mut args: Value) -> Result<Value, String> {
        if args.get("graphId").is_none() && args.get("graph_id").is_none() {
            args["graphId"] = json!(GRAPH);
        }
        self.call_raw(name, args)
    }

    fn graph_dir(&self) -> PathBuf {
        crate::graph_paths::existing_graph_dir(&self.app, GRAPH).unwrap()
    }

    fn document_count(&self) -> usize {
        crate::files_service::workspace_snapshot(&self.app, GRAPH)
            .unwrap()
            .and_then(|snapshot| {
                snapshot
                    .get("documents")
                    .and_then(Value::as_array)
                    .map(Vec::len)
            })
            .unwrap_or(0)
    }

    fn wait_for_job(&self, job_id: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let status = self
                .call_raw("get_job_status", json!({ "job_id": job_id }))
                .unwrap();
            match status["status"].as_str() {
                Some("succeeded") | Some("failed") | Some("cancelled") => return status,
                _ if Instant::now() > deadline => panic!("job {job_id} did not finish: {status}"),
                _ => std::thread::sleep(Duration::from_millis(100)),
            }
        }
    }
}

fn with_env(test: impl FnOnce(&Env)) {
    let _serial = crate::tauri_runtime::profile_env_serial()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let previous = std::env::var_os("GARDEN_PROFILE_DIR");
    let root = std::env::temp_dir().join(format!("garden-e2a-{}", uuid::Uuid::new_v4()));
    let profile = root.join("profile");
    let scratch = root.join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    std::env::set_var("GARDEN_PROFILE_DIR", &profile);
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let app = crate::tauri_runtime::build_mock_app_for_tests(true);
        crate::graph_service::create_graph_service(
            &app,
            crate::graph_service::CreateGraphInput {
                graph_id: Some(GRAPH.into()),
                title: "Tragödie und Trauerspiel".into(),
                description: None,
                operation_id: None,
            },
        )
        .unwrap();
        let jobs = Arc::new(LocalJobRegistry::new(root.join("jobs")).expect("job registry"));
        test(&Env {
            app,
            jobs,
            scratch: scratch.clone(),
        });
    }));
    match previous {
        Some(value) => std::env::set_var("GARDEN_PROFILE_DIR", value),
        None => std::env::remove_var("GARDEN_PROFILE_DIR"),
    }
    let _ = std::fs::remove_dir_all(&root);
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

fn sha256_of(path: &Path) -> String {
    format!("{:x}", Sha256::digest(std::fs::read(path).unwrap()))
}

#[test]
fn the_two_books_upload_as_epub_artifacts_with_the_books_addresses() {
    with_env(|env| {
        let documents_before = env.document_count();
        let gt_bytes_before = std::fs::read(gt_path()).unwrap();

        let gt = env
            .call(
                "upload_artifact",
                json!({ "file_path": gt_path(), "label": "Die Geburt der Tragödie" }),
            )
            .unwrap();
        assert_eq!(gt["kind"], "epub", "{gt:#}");
        let gt_id = gt["artifactId"].as_str().unwrap().to_string();
        assert!(gt_id.starts_with("file-"), "{gt_id}");
        let gt_issue = gt["issue"].as_str().unwrap().to_string();
        assert!(gt_issue.starts_with("rev-"), "{gt_issue}");
        assert_eq!(gt["sha256"], sha256_of(&gt_path()));
        assert_eq!(gt["mimeType"], "application/epub+zip");
        assert_eq!(gt["label"], "Die Geburt der Tragödie");
        assert!(gt.get("ingest").is_none());
        assert_eq!(gt["artifact"]["id"], gt_id.as_str(), "{gt:#}");
        let layer = &gt["textLayer"];
        assert_eq!(layer["format"], "epub");
        assert_eq!(layer["parser"], garden_text::PARSER_VERSION);
        // The contract expected 206 blocks and addressSource "book": 206 is the count of the
        // book's own ids; the title page (4 paragraphs) and colophon (heading and 4 paragraphs)
        // carry none, so their 9 blocks are minted and the layer is "mixed".
        assert_eq!(layer["blocks"], 215, "{layer:#}");
        assert_eq!(layer["addressCounts"], json!({ "book": 206, "minted": 9 }));
        assert_eq!(layer["addressSource"], "mixed");
        assert_eq!(layer["notes"], 0);
        assert_eq!(layer["warnings"], json!([]));

        let udt = env
            .call("upload_artifact", json!({ "filePath": udt_path() }))
            .unwrap();
        assert_eq!(udt["kind"], "epub");
        let udt_id = udt["artifactId"].as_str().unwrap().to_string();
        let layer = &udt["textLayer"];
        assert_eq!(layer["blocks"], 618, "{layer:#}");
        assert_eq!(layer["addressCounts"], json!({ "book": 610, "minted": 8 }));
        assert_eq!(layer["notes"], 503);
        assert_eq!(
            udt["label"],
            "benjamin-ursprung-des-deutschen-trauerspiels.epub"
        );

        // An artifact and its first issue, never a document; the caller's file untouched.
        assert_eq!(env.document_count(), documents_before);
        assert_eq!(std::fs::read(gt_path()).unwrap(), gt_bytes_before);
        let issues = env
            .call("list_artifact_revisions", json!({ "artifactId": gt_id }))
            .unwrap();
        let issues = issues["revisions"].as_array().expect("revisions array");
        assert_eq!(issues.len(), 1, "{issues:#?}");
        assert_eq!(issues[0]["revisionId"], gt_issue.as_str());
        assert_eq!(issues[0]["label"], "Uploaded");
        assert_eq!(issues[0]["contentHashSha256"], gt["sha256"]);

        // gt-05-p05 by address, as blocks and as markdown.
        let page = env
            .call(
                "read_artifact_text",
                json!({ "artifactId": gt_id, "address": "gt-05-p05" }),
            )
            .unwrap();
        assert_eq!(page["issue"], gt_issue.as_str());
        assert_eq!(page["sha256"], gt["sha256"]);
        assert_eq!(page["matched"], 1);
        let block = &page["blocks"][0];
        assert_eq!(block["address"], "gt-05-p05");
        assert_eq!(block["kind"], "paragraph");
        assert_eq!(block["division"], json!(["toc~10", "gt-05"]));
        assert_eq!(block["source"]["elementId"], "gt-05-p05");
        assert_eq!(block["source"]["spineHref"], "gt-05.xhtml");
        assert!(block["text"]
            .as_str()
            .unwrap()
            .contains("dass die ganze Kunstkomödie durchaus nicht für uns"));
        let markdown = env
            .call_raw(
                "read_artifact_text",
                json!({ "graph_id": GRAPH, "artifact_id": gt_id, "address": "gt-05-p05", "format": "markdown" }),
            )
            .unwrap();
        assert!(markdown["markdown"]
            .as_str()
            .unwrap()
            .starts_with("<!-- gt-05-p05 -->\n"));
        assert_eq!(markdown["addresses"], json!(["gt-05-p05"]));

        // Benjamin's notes are blocks of kind note, listed by the block that calls them.
        let called = env
            .call(
                "read_artifact_text",
                json!({ "artifactId": udt_id, "address": "udt-tt-2-p01", "includeNotes": true }),
            )
            .unwrap();
        let calls: Vec<&str> = called["blocks"][0]["notes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n.as_str().unwrap())
            .collect();
        assert!(calls.contains(&"udt-tt-2-n002"), "{calls:?}");
        let notes = called["notes"].as_array().unwrap();
        assert_eq!(notes.len(), calls.len());
        assert!(notes.iter().all(|note| note["kind"] == "note"));
    });
}

#[test]
fn outline_divisions_and_pages_read_a_whole_division() {
    with_env(|env| {
        let gt = env
            .call("upload_artifact", json!({ "file_path": gt_path() }))
            .unwrap();
        let gt_id = gt["artifactId"].as_str().unwrap().to_string();
        let outline = env
            .call("artifact_outline", json!({ "artifactId": gt_id }))
            .unwrap();
        assert_eq!(outline["kind"], "epub");
        assert_eq!(outline["blocks"], 215);
        assert_eq!(outline["metadata"]["title"], "Die Geburt der Tragödie");
        let top: Vec<&str> = outline["divisions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["address"].as_str().unwrap())
            .collect();
        assert_eq!(
            top,
            vec!["title", "toc~1", "gt-vorwort", "toc~10", "colophon"]
        );
        let chapters = outline["divisions"][3]["children"].as_array().unwrap();
        assert_eq!(chapters.len(), 25);
        let gt05 = &chapters[4];
        assert_eq!(gt05["address"], "gt-05");
        let in_division = gt05["blocks"].as_u64().unwrap() as usize;

        // A division, page by page, comes back whole and in order.
        let mut cursor: Option<String> = None;
        let mut read = Vec::new();
        loop {
            let mut args = json!({ "artifactId": gt_id, "division": "gt-05", "limit": 4 });
            if let Some(cursor) = &cursor {
                args["cursor"] = json!(cursor);
            }
            let page = env.call("read_artifact_text", args).unwrap();
            assert_eq!(page["matched"], in_division);
            for block in page["blocks"].as_array().unwrap() {
                read.push(block["address"].as_str().unwrap().to_string());
            }
            match page["nextCursor"].as_str() {
                Some(next) => cursor = Some(next.to_string()),
                None => break,
            }
        }
        assert_eq!(read.len(), in_division);
        assert_eq!(read[0], "gt-05-h");
        assert!(read.contains(&"gt-05-p05".to_string()));

        // A range by address.
        let range = env
            .call(
                "read_artifact_text",
                json!({ "artifactId": gt_id, "from": "gt-05-p03", "to": "gt-05-p05" }),
            )
            .unwrap();
        let addresses: Vec<&str> = range["blocks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["address"].as_str().unwrap())
            .collect();
        assert_eq!(addresses, vec!["gt-05-p03", "gt-05-p04", "gt-05-p05"]);
    });
}

#[test]
fn a_text_layer_is_derived_again_from_the_issue_bytes_when_its_file_is_gone() {
    with_env(|env| {
        let gt = env
            .call("upload_artifact", json!({ "file_path": gt_path() }))
            .unwrap();
        let gt_id = gt["artifactId"].as_str().unwrap().to_string();
        let sha = gt["sha256"].as_str().unwrap().to_string();
        let stored = env
            .graph_dir()
            .join("artifacts")
            .join(&gt_id)
            .join("text-layers")
            .join(format!("epub-{sha}.json"));
        assert!(stored.is_file(), "{}", stored.display());
        let first = env
            .call(
                "read_artifact_text",
                json!({ "artifactId": gt_id, "limit": 1000 }),
            )
            .unwrap();
        std::fs::remove_file(&stored).unwrap();
        let again = env
            .call(
                "read_artifact_text",
                json!({ "artifactId": gt_id, "limit": 1000 }),
            )
            .unwrap();
        assert_eq!(first["blocks"], again["blocks"]);
        assert_eq!(again["matched"], 215);
        assert!(stored.is_file(), "the derived layer is stored again");
        // A stored file that names other bytes is not trusted.
        let mut tampered: Value = serde_json::from_slice(&std::fs::read(&stored).unwrap()).unwrap();
        tampered["sha256"] = json!("0".repeat(64));
        tampered["layer"]["blocks"] = json!([]);
        std::fs::write(&stored, serde_json::to_vec(&tampered).unwrap()).unwrap();
        let healed = env
            .call("artifact_outline", json!({ "artifactId": gt_id }))
            .unwrap();
        assert_eq!(healed["blocks"], 215);

        // The issue by id; an unknown issue, address or division is refused with what exists.
        let issue = gt["issue"].as_str().unwrap();
        let by_issue = env
            .call(
                "artifact_outline",
                json!({ "artifactId": gt_id, "issue": issue }),
            )
            .unwrap();
        assert_eq!(by_issue["issue"], issue);
        let error = env
            .call(
                "artifact_outline",
                json!({ "artifactId": gt_id, "issue": "rev-0-none" }),
            )
            .unwrap_err();
        assert!(error.contains(issue), "{error}");
        let error = env
            .call(
                "read_artifact_text",
                json!({ "artifactId": gt_id, "address": "gt-05-p99" }),
            )
            .unwrap_err();
        assert!(
            error.contains("no block has the address gt-05-p99"),
            "{error}"
        );
        assert!(error.contains("gt-05-p"), "{error}");
        let error = env
            .call(
                "read_artifact_text",
                json!({ "artifactId": gt_id, "division": "gt-99" }),
            )
            .unwrap_err();
        assert!(error.contains("gt-99"), "{error}");
        for (args, needle) in [
            (json!({ "artifactId": gt_id, "format": "xml" }), "format"),
            (json!({ "artifactId": gt_id, "limit": 0 }), "limit"),
            (json!({ "artifactId": gt_id, "limit": "5" }), "limit"),
            (
                json!({ "artifactId": gt_id, "address": "gt-05-h", "division": "gt-05" }),
                "one",
            ),
            (
                json!({ "artifactId": gt_id, "includeNotes": "yes" }),
                "includeNotes",
            ),
            (json!({}), "artifactId"),
        ] {
            let error = env.call("read_artifact_text", args.clone()).unwrap_err();
            assert!(error.contains(needle), "{args}: {error}");
        }
        let read = env
            .call("read_artifact", json!({ "artifactId": gt_id }))
            .unwrap();
        assert_eq!(read["kind"], "epub");
        assert!(read["note"]
            .as_str()
            .unwrap()
            .contains("read_artifact_text"));
    });
}

#[test]
fn other_files_are_artifacts_with_or_without_a_text_layer() {
    with_env(|env| {
        let md = env.scratch.join("Notiz.md");
        std::fs::write(&md, "# Notiz {#n}\n\nEin *Satz* über »Spiel«.\n").unwrap();
        let note = env
            .call("upload_artifact", json!({ "file_path": md }))
            .unwrap();
        assert_eq!(note["kind"], "text");
        assert_eq!(note["textLayer"]["format"], "markdown");
        assert_eq!(note["textLayer"]["blocks"], 2);
        let page = env
            .call(
                "read_artifact_text",
                json!({ "artifactId": note["artifactId"], "address": "text~2" }),
            )
            .unwrap();
        assert_eq!(page["blocks"][0]["text"], "Ein Satz über »Spiel«.");
        assert_eq!(
            page["blocks"][0]["marks"][0],
            json!({ "type": "emphasis", "start": 4, "end": 8 })
        );

        let pdf = env.scratch.join("scan.pdf");
        std::fs::write(&pdf, b"%PDF-1.4\n%not really a pdf\n").unwrap();
        let scan = env
            .call("upload_artifact", json!({ "file_path": pdf }))
            .unwrap();
        assert_eq!(scan["kind"], "pdf");
        assert!(scan["issue"].as_str().unwrap().starts_with("rev-"));
        assert!(scan["textLayer"].is_null());
        assert!(scan["textLayerReason"]
            .as_str()
            .unwrap()
            .contains("no text layer"));

        let broken = env.scratch.join("broken.epub");
        std::fs::write(&broken, b"PK\x03\x04 this is no zip").unwrap();
        let broken = env
            .call("upload_artifact", json!({ "file_path": broken }))
            .unwrap();
        assert_eq!(broken["kind"], "epub");
        assert!(broken["textLayer"].is_null());
        assert!(
            broken["textLayerReason"]
                .as_str()
                .unwrap()
                .contains("cannot read"),
            "{broken:#}"
        );

        for (args, needle) in [
            (json!({ "file_path": md, "ingest": "yes" }), "ingest"),
            (
                json!({ "file_path": env.scratch.join("missing.md") }),
                "missing.md",
            ),
            (
                json!({ "file_path": md, "parentId": "no-such-folder" }),
                "no-such-folder",
            ),
        ] {
            let error = env.call("upload_artifact", args.clone()).unwrap_err();
            assert!(error.contains(needle), "{args}: {error}");
        }
    });
}

#[test]
fn ingest_true_also_makes_a_document_without_the_parser_pool() {
    with_env(|env| {
        let documents_before = env.document_count();
        let gt = env
            .call(
                "upload_artifact",
                json!({ "file_path": gt_path(), "ingest": true }),
            )
            .unwrap();
        assert_eq!(gt["kind"], "epub");
        assert_eq!(gt["textLayer"]["blocks"], 215);
        let job_id = gt["ingest"]["jobId"].as_str().unwrap().to_string();
        let document_id = gt["ingest"]["documentId"].as_str().unwrap().to_string();
        assert_ne!(document_id, gt["artifactId"].as_str().unwrap());
        let status = env.wait_for_job(&job_id);
        assert_eq!(status["status"], "succeeded", "{status:#}");
        let result = env
            .call_raw("get_job_result", json!({ "job_id": job_id }))
            .unwrap();
        assert_eq!(result["documentId"], document_id.as_str(), "{result:#}");
        assert_eq!(env.document_count(), documents_before + 1);
        // The whole document, a page at a time.
        let mut text = String::new();
        let mut offset = 0u64;
        for _ in 0..1000 {
            let page = env
                .call(
                    "read_document",
                    json!({ "documentId": document_id, "offset": offset, "includeComments": false }),
                )
                .unwrap();
            text.push_str(page["content"].as_str().unwrap_or_default());
            match page["nextOffset"].as_u64() {
                Some(next) if next > offset => offset = next,
                _ => break,
            }
        }
        assert!(
            text.contains("dass die ganze Kunstkomödie durchaus nicht für uns"),
            "{}",
            text.chars().take(2000).collect::<String>()
        );
    });
}
