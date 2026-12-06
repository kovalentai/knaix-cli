//! End-to-end CLI tests for `knaix start` and global `--verbose`.

mod common;

use common::{knaix_signed_out, record_local_node, scratch_home, server};
use serde_json::{json, Value};
use std::fs;

fn sse_answer() -> String {
    concat!(
        "event: meta\n",
        "data: {\"citations\":[{\"index\":1,\"content\":\"Refunds take 14 days.\",\"source\":{\"name\":\"policy.md\"}}],\"model\":\"qwen3:8b\"}\n\n",
        "data: {\"token\":\"Refunds take 14 days [1].\"}\n\n",
        "event: done\n",
        "data: {\"citedIndexes\":[1]}\n\n"
    )
    .to_string()
}

#[test]
fn start_ingests_real_document_and_prints_cited_answer_with_verbose() {
    let home = scratch_home("start-commands");
    let doc = home.join("policy.md");
    fs::write(&doc, "Refunds take 14 days.").unwrap();

    let node = server(vec![
        ("GET /health", 200, json!({"ok": true}).to_string()),
        (
            "POST /api/kb/ingest",
            200,
            json!({"chunkCount": 1, "embeddingProvider": "onnx", "source": "policy.md"})
                .to_string(),
        ),
        ("POST /api/query/answer/stream", 200, sse_answer()),
    ]);
    record_local_node(&home, &node.url);

    let run = knaix_signed_out(
        &home,
        "http://127.0.0.1:9",
        &[
            "--verbose",
            "start",
            doc.to_str().unwrap(),
            "--question",
            "How long do refunds take?",
        ],
    );
    assert_eq!(run.code, 0, "{}", run.err);
    assert!(run.out.contains("Refunds take 14 days"));
    assert!(run.err.contains("[verbose]"));

    // Directory target also works end to end in JSON mode.
    let sub = home.join("docs");
    fs::create_dir_all(&sub).unwrap();
    fs::write(sub.join("notes.md"), "Refunds take 14 days.").unwrap();
    let dir_run = knaix_signed_out(
        &home,
        "http://127.0.0.1:9",
        &["-o", "json", "start", sub.to_str().unwrap()],
    );
    assert_eq!(dir_run.code, 0, "{}", dir_run.err);
    let payload: Value = serde_json::from_str(&dir_run.out).unwrap();
    assert_eq!(payload["ingested"], "notes.md");
}
