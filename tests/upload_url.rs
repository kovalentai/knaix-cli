//! End-to-end CLI tests for URL and multi-target ingestion in `knaix upload`.

mod common;

use common::{knaix_signed_out, record_local_node, scratch_home, server};
use serde_json::json;

#[test]
fn upload_accepts_urls_and_refuses_credentialed_urls() {
    let home = scratch_home("upload-url");
    let node = server(vec![(
        "POST /api/kb/ingest",
        200,
        json!({"chunkCount": 3, "embeddingProvider": "onnx", "source": "guide.html"}).to_string(),
    )]);
    record_local_node(&home, &node.url);

    // Dry-run works offline with no network call.
    let dry = knaix_signed_out(
        &home,
        "http://127.0.0.1:9",
        &["upload", "https://example.com/guide", "--dry-run"],
    );
    assert_eq!(dry.code, 0, "{}", dry.err);
    assert!(dry.out.contains("https://example.com/guide"));
    assert!(node.calls().is_empty());

    // URL with embedded credentials is refused with exit code 6 (Denied).
    let denied = knaix_signed_out(
        &home,
        "http://127.0.0.1:9",
        &[
            "upload",
            "https://user:pass@example.com/private",
            "--dry-run",
        ],
    );
    assert_eq!(denied.code, 6, "{}", denied.err);

    // Real URL upload posts to /api/kb/ingest.
    let ok = knaix_signed_out(
        &home,
        "http://127.0.0.1:9",
        &[
            "upload",
            "-n",
            "local",
            "https://example.com/guide",
            "--name",
            "guide.html",
        ],
    );
    assert_eq!(ok.code, 0, "{}", ok.err);
    let ingest = node
        .calls()
        .into_iter()
        .find(|c| c.route == "POST /api/kb/ingest")
        .expect("expected POST /api/kb/ingest");
    assert_eq!(ingest.body["url"], "https://example.com/guide");
    assert_eq!(ingest.body["filename"], "guide.html");
}
