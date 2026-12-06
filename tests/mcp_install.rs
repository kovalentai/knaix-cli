//! End-to-end CLI tests for `knaix mcp install`, `uninstall`, `clients`, and bare `knaix mcp`.

mod common;

use common::{knaix_signed_out, record_local_node, scratch_home, server};
use serde_json::{json, Value};
use std::fs;

#[test]
fn mcp_install_uninstall_and_clients_work_end_to_end() {
    let home = scratch_home("mcp-install");
    let node = server(vec![
        ("GET /mcp", 405, json!({"error": "no sse"}).to_string()),
        (
            "POST /api/credentials/sync",
            200,
            json!({"accepted": 1, "applied": true, "held_version": 1}).to_string(),
        ),
    ]);
    record_local_node(&home, &node.url);

    let cfg_path = home.join("cursor-mcp.json");
    let cfg_str = cfg_path.to_str().unwrap();

    // `knaix mcp clients -o json` lists supported editors.
    let clients = knaix_signed_out(
        &home,
        "http://127.0.0.1:9",
        &["-o", "json", "mcp", "clients"],
    );
    assert_eq!(clients.code, 0, "{}", clients.err);
    let list: Value = serde_json::from_str(&clients.out).unwrap();
    assert_eq!(list.as_array().unwrap().len(), 5);

    // Bare `knaix mcp -n local` prints all three config shapes and installs an additive key.
    let printed = knaix_signed_out(&home, "http://127.0.0.1:9", &["mcp", "-n", "local"]);
    assert_eq!(printed.code, 0, "{}", printed.err);
    assert!(printed.out.contains("claude mcp add"));
    assert!(printed.out.contains("mcp-remote"));

    // Install into Cursor config file.
    let inst = knaix_signed_out(
        &home,
        "http://127.0.0.1:9",
        &["mcp", "install", "cursor", "-n", "local", "--path", cfg_str],
    );
    assert_eq!(inst.code, 0, "{}", inst.err);
    assert!(inst.out.contains("Configured Cursor"));

    let written: Value = serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert!(written["mcpServers"]["kovalent"]["url"]
        .as_str()
        .unwrap()
        .ends_with("/mcp"));

    // Uninstall removes only the kovalent entry and revokes the local key.
    let uninst = knaix_signed_out(
        &home,
        "http://127.0.0.1:9",
        &[
            "mcp",
            "uninstall",
            "cursor",
            "-n",
            "local",
            "--path",
            cfg_str,
        ],
    );
    assert_eq!(uninst.code, 0, "{}", uninst.err);
    assert!(uninst.out.contains("Removed"));

    let after: Value = serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert!(after["mcpServers"].get("kovalent").is_none());
}
