//! End-to-end CLI tests for `knaix api` and `knaix api test`.

mod common;

use common::{knaix_signed_out, record_local_node, scratch_home, server};
use serde_json::{json, Value};

#[test]
fn api_exports_openai_env_and_tests_endpoint() {
    let home = scratch_home("api-commands");
    let node = server(vec![
        (
            "GET /v1/me",
            200,
            json!({
                "key_id": "key-1",
                "scopes": ["chat", "knowledge:read", "knowledge:write"],
                "node": "local",
                "tier": "Community",
                "instance_id": "inst-1"
            })
            .to_string(),
        ),
        (
            "GET /v1/models",
            200,
            json!({"object": "list", "data": [{"id": "qwen3:8b", "object": "model"}]}).to_string(),
        ),
        (
            "POST /api/credentials/sync",
            200,
            json!({"accepted": 1, "applied": true, "held_version": 1}).to_string(),
        ),
    ]);
    record_local_node(&home, &node.url);

    let sh = knaix_signed_out(
        &home,
        "http://127.0.0.1:9",
        &["api", "-n", "local", "--shell"],
    );
    assert_eq!(sh.code, 0, "{}", sh.err);
    assert!(sh.out.contains("export OPENAI_BASE_URL='http://127.0.0.1:"));
    assert!(sh.out.contains("export OPENAI_API_KEY='kvk_"));
    assert!(sh.out.contains("export OPENAI_MODEL='qwen3:8b'"));

    let dotenv = knaix_signed_out(
        &home,
        "http://127.0.0.1:9",
        &["api", "-n", "local", "--dotenv"],
    );
    assert_eq!(dotenv.code, 0, "{}", dotenv.err);
    assert!(dotenv.out.contains("OPENAI_BASE_URL=http://127.0.0.1:"));
    assert!(dotenv.out.contains("OPENAI_MODEL=qwen3:8b"));

    let tested = knaix_signed_out(
        &home,
        "http://127.0.0.1:9",
        &["-o", "json", "api", "test", "-n", "local"],
    );
    assert_eq!(tested.code, 0, "{}", tested.err);
    let payload: Value = serde_json::from_str(&tested.out).unwrap();
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["models"][0], "qwen3:8b");
}
