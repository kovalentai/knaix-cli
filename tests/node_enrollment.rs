mod common;

use common::{scratch_home, server, server_answering};
use ring::hmac;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

fn knaix_cmd(home: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_knaix"));
    c.env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("KNAIX_NO_UPDATE_CHECK", "1")
        .env("NO_COLOR", "1")
        .env_remove("KNAIX_TOKEN")
        .env_remove("KNAIX_API_URL")
        .env_remove("KNAIX_CA_CERT")
        .env_remove("KNAIX_CONTEXT")
        .env_remove("KNAIX_CONFIG_DIR")
        .env_remove("KNAIX_ENROLLMENT_TOKEN")
        .env_remove("KUBERNETES_SERVICE_HOST")
        .stdin(Stdio::null());
    c
}

fn exec(cmd: &mut Command) -> Out {
    let out = cmd.output().expect("failed to execute knaix binary");
    Out {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn exec_with_stdin(cmd: &mut Command, input: &str) -> Out {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("failed to spawn knaix");
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes());
    }
    let out = child.wait_with_output().expect("failed to wait on knaix");
    Out {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn verify_mesh_signature(call: &common::Call, method: &str, path: &str, mesh_key: &str) {
    let ts = call
        .headers
        .get("x-kovalent-timestamp")
        .expect("missing x-kovalent-timestamp");
    let nonce = call
        .headers
        .get("x-kovalent-nonce")
        .expect("missing x-kovalent-nonce");
    let sig = call
        .headers
        .get("x-kovalent-signature")
        .expect("missing x-kovalent-signature");
    let body_hash = hex_encode(&Sha256::digest(call.raw.as_bytes()));
    let canonical = format!(
        "{ts}\n{nonce}\n{}\n{path}\n{body_hash}",
        method.to_ascii_uppercase()
    );
    let key = hmac::Key::new(hmac::HMAC_SHA256, mesh_key.as_bytes());
    let expected = hex_encode(hmac::sign(&key, canonical.as_bytes()).as_ref());
    assert_eq!(sig, &expected, "canonical={canonical}");
}

fn write_cfg(home: &Path, json_body: &str) {
    fs::write(home.join(".knaix").join("config.json"), json_body).unwrap();
}

#[test]
fn node_token_create_list_and_revoke_lifecycle_works() {
    let home = scratch_home("node-tokens");
    let tok_id = "11111111-2222-3333-4444-555555555555";
    let api = server_answering(move |call| match call.route.as_str() {
        "POST /api/nodes/enrollment-tokens" => (
            201,
            json!({
                "success": true,
                "secret": "kvne_mock_secret_token_value",
                "token": {
                    "id": tok_id,
                    "name": call.body["name"],
                    "runtime": call.body["runtime"],
                    "maxUses": call.body["maxUses"],
                    "uses": 0,
                    "expiresAt": "2026-12-10T12:00:00Z",
                    "revokedAt": null,
                }
            })
            .to_string(),
        ),
        "GET /api/nodes/enrollment-tokens" => (
            200,
            json!({
                "success": true,
                "tokens": [
                    {
                        "id": tok_id,
                        "name": "eks-prod-usw2",
                        "runtime": "self-hosted-eks",
                        "uses": 1,
                        "maxUses": 5,
                        "expiresAt": "2026-12-10T12:00:00Z",
                        "revokedAt": null
                    },
                    {
                        "id": "22222222-2222-3333-4444-555555555555",
                        "name": "used-up",
                        "runtime": "self-hosted-ec2",
                        "uses": 1,
                        "maxUses": 1,
                        "expiresAt": "2026-12-10T12:00:00Z",
                        "revokedAt": null
                    },
                    {
                        "id": "33333333-2222-3333-4444-555555555555",
                        "name": "revoked-one",
                        "runtime": "self-hosted",
                        "uses": 0,
                        "maxUses": 1,
                        "expiresAt": "2026-12-10T12:00:00Z",
                        "revokedAt": "2026-12-10T09:00:00Z"
                    }
                ]
            })
            .to_string(),
        ),
        r if r == format!("DELETE /api/nodes/enrollment-tokens/{tok_id}") => (
            200,
            json!({ "success": true, "revoked": true, "id": tok_id }).to_string(),
        ),
        _ => (404, json!({ "error": "not found" }).to_string()),
    });

    write_cfg(
        &home,
        &json!({ "api_url": api.url, "token": "operator-jwt" }).to_string(),
    );

    // Create in text + JSON modes.
    let created_txt = exec(knaix_cmd(&home).args([
        "node",
        "token",
        "create",
        "eks-prod-usw2",
        "--runtime",
        "eks",
        "--max-uses",
        "5",
        "--expires-in",
        "1h",
        "--label",
        "env=prod",
    ]));
    assert_eq!(created_txt.code, 0, "stderr={}", created_txt.stderr);
    assert!(created_txt.stdout.contains("kvne_mock_secret_token_value"));

    let created_json = exec(knaix_cmd(&home).args([
        "-o",
        "json",
        "node",
        "token",
        "create",
        "ec2-batch",
        "--runtime",
        "ec2",
    ]));
    assert_eq!(created_json.code, 0, "stderr={}", created_json.stderr);
    let created_val: Value = serde_json::from_str(&created_json.stdout).unwrap();
    assert_eq!(created_val["secret"], "kvne_mock_secret_token_value");

    // Lifetime > 24h fails closed with Usage (exit 2).
    let too_long =
        exec(knaix_cmd(&home).args(["node", "token", "create", "bad-ttl", "--expires-in", "48h"]));
    assert_eq!(too_long.code, 2, "stderr={}", too_long.stderr);

    // List in text + JSON modes.
    let list_txt = exec(knaix_cmd(&home).args(["node", "token", "list"]));
    assert_eq!(list_txt.code, 0, "stderr={}", list_txt.stderr);
    assert!(list_txt.stdout.contains("eks-prod-usw2"));
    assert!(list_txt.stdout.contains("exhausted"));
    assert!(list_txt.stdout.contains("revoked"));

    let list_json = exec(knaix_cmd(&home).args(["-o", "json", "node", "token", "ls"]));
    assert_eq!(list_json.code, 0, "stderr={}", list_json.stderr);
    let list_val: Value = serde_json::from_str(&list_json.stdout).unwrap();
    assert_eq!(list_val["tokens"].as_array().unwrap().len(), 3);

    // Revoke refuses non-TTY without --yes (exit 6), succeeds with --yes.
    let refused = exec(knaix_cmd(&home).args(["node", "token", "revoke", tok_id]));
    assert_eq!(refused.code, 6, "stderr={}", refused.stderr);

    let revoked_txt = exec(knaix_cmd(&home).args(["node", "token", "revoke", tok_id, "--yes"]));
    assert_eq!(revoked_txt.code, 0, "stderr={}", revoked_txt.stderr);

    let revoked_json =
        exec(knaix_cmd(&home).args(["-o", "json", "node", "token", "revoke", tok_id, "--yes"]));
    assert_eq!(revoked_json.code, 0, "stderr={}", revoked_json.stderr);
    let revoked_val: Value = serde_json::from_str(&revoked_json.stdout).unwrap();
    assert_eq!(revoked_val["revoked"], true);

    // Empty token list text branch.
    let empty_api = server(vec![(
        "GET /api/nodes/enrollment-tokens",
        200,
        json!({ "success": true, "tokens": [] }).to_string(),
    )]);
    let empty_list = exec(
        knaix_cmd(&home)
            .env("KNAIX_API_URL", &empty_api.url)
            .args(["node", "token", "list"]),
    );
    assert_eq!(empty_list.code, 0, "stderr={}", empty_list.stderr);
    assert!(empty_list.stdout.contains("No enrollment tokens found"));
}

#[test]
fn node_enroll_status_signed_heartbeat_and_leave_work_end_to_end() {
    let home = scratch_home("node-enroll-e2e");
    let inst_id = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    let mesh_key = "a".repeat(64);
    let mesh_key_for_srv = mesh_key.clone();

    // Local Node Runtime /health probe target.
    let runtime_srv = server(vec![(
        "GET /health",
        200,
        json!({ "status": "ok" }).to_string(),
    )]);
    let runtime_port: u16 = runtime_srv.url.rsplit(':').next().unwrap().parse().unwrap();

    let api = server_answering(move |call| match call.route.as_str() {
        "POST /api/nodes/enroll" => (
            201,
            json!({
                "success": true,
                "instanceId": inst_id,
                "clientId": "self-acme-gpu-01-a1b2",
                "name": call.body["name"],
                "runtime": call.body["runtime"],
                "meshKey": mesh_key_for_srv,
                "nodeRuntimePort": call.body["port"],
                "tailscale": {
                    "mode": "managed",
                    "authKey": "mock-tailscale-ephemeral-join",
                    "expectedTags": ["tag:agent", "tag:u-acme"],
                    "hostname": "self-acme-gpu-01-a1b2",
                    "ephemeral": true
                },
                "heartbeatPath": format!("/api/nodes/{inst_id}/heartbeat"),
                "deregisterPath": format!("/api/nodes/{inst_id}/deregister")
            })
            .to_string(),
        ),
        r if r == format!("POST /api/nodes/{inst_id}/heartbeat") => (
            200,
            json!({
                "success": true,
                "status": "running",
                "healthStatus": call.body["healthStatus"],
                "tailscaleIp": call.body["tailscaleIp"]
            })
            .to_string(),
        ),
        r if r == format!("POST /api/nodes/{inst_id}/deregister") => (
            200,
            json!({
                "success": true,
                "deregistered": true,
                "instanceId": inst_id
            })
            .to_string(),
        ),
        _ => (404, json!({ "error": "not found" }).to_string()),
    });

    // Before enrollment: status says not enrolled; run/leave return Precondition (exit 5).
    let status_none = exec(knaix_cmd(&home).args(["-o", "json", "node", "status"]));
    assert_eq!(status_none.code, 0);
    let status_none_val: Value = serde_json::from_str(&status_none.stdout).unwrap();
    assert_eq!(status_none_val["enrolled"], false);

    let status_none_txt = exec(knaix_cmd(&home).args(["node", "status"]));
    assert_eq!(status_none_txt.code, 0);
    assert!(status_none_txt.stdout.contains("not enrolled"));

    let run_before = exec(knaix_cmd(&home).args(["node", "run", "--once"]));
    assert_eq!(run_before.code, 7, "stderr={}", run_before.stderr);

    // Missing token fails closed with Usage (exit 2).
    let no_tok = exec(knaix_cmd(&home).args(["node", "enroll"]));
    assert_eq!(no_tok.code, 2, "stderr={}", no_tok.stderr);

    // Enroll non-interactively via --token-stdin + --write-env + --api-url.
    let env_file = home.join("node.env");
    let enroll = exec_with_stdin(
        knaix_cmd(&home).args([
            "-o",
            "json",
            "node",
            "enroll",
            "--token-stdin",
            "--api-url",
            &api.url,
            "--name",
            "prod-gpu-01",
            "--runtime",
            "ec2",
            "--port",
            &runtime_port.to_string(),
            "--tailscale",
            "auto",
            "--tailscale-ip",
            "100.64.10.20",
            "--magic-dns",
            "prod-gpu-01.tail1234.ts.net",
            "--provider",
            "bedrock",
            "--model",
            "qwen2.5:14b",
            "--region",
            "us-west-2",
            "--cluster",
            "eks-usw2",
            "--label",
            "team=platform",
            "--write-env",
            env_file.to_str().unwrap(),
        ]),
        "kvne_stdin_enrollment_secret\n",
    );
    assert_eq!(enroll.code, 0, "stderr={}", enroll.stderr);
    let enroll_val: Value = serde_json::from_str(&enroll.stdout).unwrap();
    assert_eq!(enroll_val["enrolled"], true);
    assert_eq!(enroll_val["instanceId"], inst_id);
    // Mesh key must NEVER be echoed to stdout.
    assert!(!enroll.stdout.contains(&mesh_key));

    // Verify --write-env output contains the runtime credentials.
    let env_text = fs::read_to_string(&env_file).unwrap();
    assert!(env_text.contains(&format!("KB_INSTANCE_ID={inst_id}")));
    assert!(env_text.contains(&format!("ORCHESTRATOR_KEY={mesh_key}")));
    assert!(env_text.contains("TS_AUTHKEY=mock-tailscale-ephemeral-join"));

    // Idempotent --if-not-enrolled reuses state without making another /api/nodes/enroll call.
    let reuse = exec(knaix_cmd(&home).args([
        "-o",
        "json",
        "node",
        "enroll",
        "--if-not-enrolled",
        "--write-env",
        env_file.to_str().unwrap(),
    ]));
    assert_eq!(reuse.code, 0, "stderr={}", reuse.stderr);
    let reuse_val: Value = serde_json::from_str(&reuse.stdout).unwrap();
    assert_eq!(reuse_val["reused"], true);

    let reuse_txt = exec(knaix_cmd(&home).args(["node", "enroll", "--if-not-enrolled"]));
    assert_eq!(reuse_txt.code, 0, "stderr={}", reuse_txt.stderr);
    assert!(reuse_txt.stdout.contains("already enrolled"));

    // Status (JSON + text) reports node metadata and NEVER prints meshKey.
    let status_json = exec(knaix_cmd(&home).args(["-o", "json", "node", "status"]));
    assert_eq!(status_json.code, 0, "stderr={}", status_json.stderr);
    assert!(!status_json.stdout.contains(&mesh_key));
    let status_val: Value = serde_json::from_str(&status_json.stdout).unwrap();
    assert_eq!(status_val["enrolled"], true);
    assert_eq!(status_val["instanceId"], inst_id);

    let status_txt = exec(knaix_cmd(&home).args(["node", "status"]));
    assert_eq!(status_txt.code, 0, "stderr={}", status_txt.stderr);
    assert!(status_txt.stdout.contains("prod-gpu-01"));
    assert!(!status_txt.stdout.contains(&mesh_key));

    // Signed heartbeat via `node run --once` (probes local /health -> healthy).
    let hb_json = exec(knaix_cmd(&home).args(["-o", "json", "node", "run", "--once"]));
    assert_eq!(hb_json.code, 0, "stderr={}", hb_json.stderr);
    let hb_val: Value = serde_json::from_str(&hb_json.stdout).unwrap();
    assert_eq!(hb_val["ok"], true);
    assert_eq!(hb_val["healthStatus"], "healthy");

    // Signed heartbeat in text mode with explicit overrides.
    let hb_txt = exec(knaix_cmd(&home).args([
        "node",
        "run",
        "--once",
        "--health-status",
        "degraded",
        "--tailscale-ip",
        "100.64.10.21",
        "--magic-dns",
        "prod-gpu-01.tail1234.ts.net",
    ]));
    assert_eq!(hb_txt.code, 0, "stderr={}", hb_txt.stderr);
    assert!(hb_txt.stdout.contains("degraded"));

    // Leave refuses non-TTY without --yes (exit 6), succeeds with --yes and clears local state.
    let leave_denied = exec(knaix_cmd(&home).args(["node", "leave"]));
    assert_eq!(leave_denied.code, 6, "stderr={}", leave_denied.stderr);

    let leave_ok = exec(knaix_cmd(&home).args([
        "-o",
        "json",
        "node",
        "leave",
        "--reason",
        "ec2_asg_scale_in",
        "--yes",
    ]));
    assert_eq!(leave_ok.code, 0, "stderr={}", leave_ok.stderr);
    let leave_val: Value = serde_json::from_str(&leave_ok.stdout).unwrap();
    assert_eq!(leave_val["deregistered"], true);
    assert!(!home.join(".knaix").join("enrolled-node.json").exists());

    // Cryptographically verify every signed request recorded by the mock control plane.
    let calls = api.calls();
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.route == "POST /api/nodes/enroll")
            .count(),
        1
    );
    let enroll_call = calls
        .iter()
        .find(|c| c.route == "POST /api/nodes/enroll")
        .unwrap();
    assert_eq!(
        enroll_call.auth.as_deref(),
        Some("Bearer kvne_stdin_enrollment_secret")
    );

    let hb_path = format!("/api/nodes/{inst_id}/heartbeat");
    let hb_calls: Vec<_> = calls
        .iter()
        .filter(|c| c.route == format!("POST {hb_path}"))
        .collect();
    assert_eq!(hb_calls.len(), 2);
    for c in hb_calls {
        verify_mesh_signature(c, "POST", &hb_path, &mesh_key);
    }

    let dereg_path = format!("/api/nodes/{inst_id}/deregister");
    let dereg_call = calls
        .iter()
        .find(|c| c.route == format!("POST {dereg_path}"))
        .unwrap();
    verify_mesh_signature(dereg_call, "POST", &dereg_path, &mesh_key);
    assert_eq!(dereg_call.body["reason"], "ec2_asg_scale_in");
}

#[test]
fn node_enroll_via_env_and_service_print_for_node_target_work() {
    let home = scratch_home("node-enroll-env-svc");
    let inst_id = "12121212-3434-5656-7878-909090909090";
    let api = server(vec![
        (
            "POST /api/nodes/enroll",
            201,
            json!({
                "success": true,
                "instanceId": inst_id,
                "clientId": "self-acme-eks-pod-1",
                "name": "eks-pod-1",
                "runtime": "self-hosted-eks",
                "meshKey": "b".repeat(64),
                "nodeRuntimePort": 8080,
                "tailscale": { "mode": "byot", "expectedTags": ["tag:agent"], "hostname": "self-acme-eks-pod-1", "ephemeral": true },
                "heartbeatPath": format!("/api/nodes/{inst_id}/heartbeat"),
                "deregisterPath": format!("/api/nodes/{inst_id}/deregister")
            })
            .to_string(),
        ),
        (
            "POST /api/nodes/12121212-3434-5656-7878-909090909090/deregister",
            200,
            json!({ "success": true, "deregistered": true }).to_string(),
        ),
    ]);

    // Enroll via KNAIX_ENROLLMENT_TOKEN env var in text mode, auto-detecting EKS via KUBERNETES_SERVICE_HOST.
    let enrolled = exec(
        knaix_cmd(&home)
            .env("KNAIX_API_URL", &api.url)
            .env("KNAIX_ENROLLMENT_TOKEN", "kvne_env_secret_token")
            .env("KUBERNETES_SERVICE_HOST", "10.96.0.1")
            .args(["node", "enroll", "--tailscale", "sidecar"]),
    );
    assert_eq!(enrolled.code, 0, "stderr={}", enrolled.stderr);
    assert!(enrolled.stdout.contains("Enrolled self-hosted node"));

    // Leave in text mode.
    let left = exec(knaix_cmd(&home).args(["node", "leave", "--yes"]));
    assert_eq!(left.code, 0, "stderr={}", left.stderr);
    assert!(left.stdout.contains("Deregistered self-hosted node"));

    // Service print for --target node (systemd-system + k8s-deployment).
    let systemd = exec(knaix_cmd(&home).args([
        "service",
        "print",
        "--target",
        "node",
        "--format",
        "systemd-system",
        "--state-dir",
        "/var/lib/knaix",
    ]));
    assert_eq!(systemd.code, 0, "stderr={}", systemd.stderr);
    assert!(systemd.stdout.contains("node run"));
    assert!(systemd
        .stdout
        .contains("Environment=KNAIX_CONFIG_DIR=/var/lib/knaix"));

    let k8s = exec(knaix_cmd(&home).args([
        "service",
        "print",
        "--target",
        "node",
        "--format",
        "k8s-deployment",
        "--namespace",
        "ai-mesh",
        "--name",
        "knaix-eks-node",
    ]));
    assert_eq!(k8s.code, 0, "stderr={}", k8s.stderr);
    assert!(k8s.stdout.contains("name: knaix-enroll"));
    assert!(k8s.stdout.contains("name: knaix-heartbeat"));
    assert!(k8s.stdout.contains("secretName: knaix-eks-node-enrollment"));
    assert!(k8s.stdout.contains("--if-not-enrolled"));
}
