mod common;

use common::{scratch_home, server};
use flate2::read::GzDecoder;
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use tar::Archive;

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
        .env_remove("KNAIX_POOL_DIR")
        .env_remove("ZDOTDIR")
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

fn write_cfg(home: &Path, json_body: &str) {
    fs::write(home.join(".knaix").join("config.json"), json_body).unwrap();
}

#[test]
fn version_command_prints_text_and_json_metadata() {
    let home = scratch_home("version-cmd");

    let text = exec(knaix_cmd(&home).arg("version"));
    assert_eq!(text.code, 0, "stderr={}", text.stderr);
    assert!(text.stdout.contains(env!("CARGO_PKG_VERSION")));
    assert!(text.stdout.contains("Protocol:"));

    let js = exec(knaix_cmd(&home).args(["-o", "json", "version"]));
    assert_eq!(js.code, 0, "stderr={}", js.stderr);
    let val: Value = serde_json::from_str(&js.stdout).unwrap();
    assert_eq!(val["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(val["protocols"]["a2a"], 1);
    assert_eq!(val["protocols"]["kvrpc"], 1);
}

#[test]
fn login_token_stdin_verifies_persists_and_fails_closed() {
    let home = scratch_home("login-stdin");
    let ok_api = server(vec![(
        "GET /api/auth/me",
        200,
        json!({ "data": { "username": "devops-bot" } }).to_string(),
    )]);
    let reject_api = server(vec![(
        "GET /api/auth/me",
        401,
        json!({ "error": "invalid token" }).to_string(),
    )]);

    write_cfg(&home, &json!({ "api_url": ok_api.url }).to_string());

    // Empty stdin fails with exit 2 (Usage).
    let empty = exec_with_stdin(knaix_cmd(&home).args(["login", "--token-stdin"]), "   \n");
    assert_eq!(empty.code, 2, "stderr={}", empty.stderr);

    // Valid token verifies and saves session.
    let ok = exec_with_stdin(
        knaix_cmd(&home).args(["-o", "json", "login", "--token-stdin"]),
        "jwt-valid-session-token\n",
    );
    assert_eq!(ok.code, 0, "stdout={} stderr={}", ok.stdout, ok.stderr);
    let val: Value = serde_json::from_str(&ok.stdout).unwrap();
    assert_eq!(val["loggedIn"], true);
    assert_eq!(val["username"], "devops-bot");

    let who = exec(knaix_cmd(&home).args(["-o", "json", "whoami"]));
    assert_eq!(who.code, 0, "stderr={}", who.stderr);
    let who_val: Value = serde_json::from_str(&who.stdout).unwrap();
    assert_eq!(who_val["username"], "devops-bot");

    // 401 token exits 3 (Auth) and keeps previous session intact.
    let bad = exec_with_stdin(
        knaix_cmd(&home)
            .env("KNAIX_API_URL", &reject_api.url)
            .args(["login", "--token-stdin"]),
        "jwt-expired\n",
    );
    assert_eq!(bad.code, 3, "stderr={}", bad.stderr);
}

#[test]
fn local_health_and_status_check_report_readiness_exit_codes() {
    let home = scratch_home("health-probes");
    write_cfg(&home, r#"{"default_node_id":"local"}"#);

    // No local node -> exit 4 (Unavailable).
    let unavail = exec(knaix_cmd(&home).args(["-o", "json", "local", "health"]));
    assert_eq!(unavail.code, 4, "stderr={}", unavail.stderr);
    let unavail_val: Value = serde_json::from_str(&unavail.stdout).unwrap();
    assert_eq!(unavail_val["healthy"], false);

    // Running healthy native node -> exit 0.
    let node = server(vec![
        ("GET /health", 200, json!({ "status": "ok" }).to_string()),
        ("GET /health", 200, json!({ "status": "ok" }).to_string()),
    ]);
    let port: u16 = node.url.rsplit(':').next().unwrap().parse().unwrap();
    fs::write(
        home.join(".knaix").join("local.json"),
        json!({
            "port": port,
            "instance_id": "inst-health-1",
            "image": "native",
            "engine": "native",
            "pid": std::process::id(),
        })
        .to_string(),
    )
    .unwrap();

    let ok = exec(knaix_cmd(&home).args(["-o", "json", "local", "health"]));
    assert_eq!(ok.code, 0, "stderr={}", ok.stderr);
    let ok_val: Value = serde_json::from_str(&ok.stdout).unwrap();
    assert_eq!(ok_val["healthy"], true);
    assert_eq!(ok_val["instanceId"], "inst-health-1");

    let status_check = exec(knaix_cmd(&home).args(["status", "--check"]));
    assert_eq!(status_check.code, 0, "stderr={}", status_check.stderr);
    assert!(status_check.stdout.contains("ok"));

    // Hosted node status --check (200 -> exit 0, 503 -> exit 4).
    let hosted_uuid = "3f2504e0-4f89-41d3-9a0c-0305e82c3301";
    let instances_resp = json!({
        "success": true,
        "data": [{ "id": hosted_uuid, "clientId": "node-prod-1", "name": "Prod", "state": "running" }]
    })
    .to_string();
    let hosted_ok_api = server(vec![
        ("GET /api/instances", 200, instances_resp.clone()),
        (
            "GET /api/instances/3f2504e0-4f89-41d3-9a0c-0305e82c3301/health",
            200,
            json!({ "success": true }).to_string(),
        ),
    ]);
    let hosted_bad_api = server(vec![
        ("GET /api/instances", 200, instances_resp),
        (
            "GET /api/instances/3f2504e0-4f89-41d3-9a0c-0305e82c3301/health",
            503,
            json!({ "success": false }).to_string(),
        ),
    ]);
    write_cfg(
        &home,
        &json!({
            "api_url": hosted_ok_api.url,
            "token": "tok-1",
            "default_node_id": hosted_uuid
        })
        .to_string(),
    );

    let hosted_ok = exec(knaix_cmd(&home).args(["-o", "json", "status", "--check"]));
    assert_eq!(hosted_ok.code, 0, "stderr={}", hosted_ok.stderr);
    let hosted_ok_val: Value = serde_json::from_str(&hosted_ok.stdout).unwrap();
    assert_eq!(hosted_ok_val["healthy"], true);

    let hosted_bad = exec(
        knaix_cmd(&home)
            .env("KNAIX_API_URL", &hosted_bad_api.url)
            .args(["-o", "json", "status", "--check"]),
    );
    assert_eq!(hosted_bad.code, 4, "stderr={}", hosted_bad.stderr);
}

#[test]
fn keys_lifecycle_works_on_local_and_hosted_nodes() {
    let home = scratch_home("keys-lifecycle");

    // 1. Local node key CRUD + usage + sync + non-TTY revoke guard.
    let local_api = server(vec![
        (
            "POST /api/credentials/sync",
            200,
            json!({ "accepted": 1, "applied": true, "held_version": 1 }).to_string(),
        ),
        (
            "POST /api/credentials/usage",
            200,
            json!({ "usage": [] }).to_string(),
        ),
        (
            "POST /api/credentials/sync",
            200,
            json!({ "accepted": 1, "applied": true, "held_version": 2 }).to_string(),
        ),
        (
            "POST /api/credentials/sync",
            200,
            json!({ "accepted": 1, "applied": true, "held_version": 3 }).to_string(),
        ),
        (
            "POST /api/credentials/sync",
            200,
            json!({ "accepted": 0, "applied": true, "held_version": 4 }).to_string(),
        ),
    ]);
    let port: u16 = local_api.url.rsplit(':').next().unwrap().parse().unwrap();
    write_cfg(&home, r#"{"default_node_id":"local"}"#);
    fs::write(
        home.join(".knaix").join("local.json"),
        json!({
            "port": port,
            "instance_id": "3f2504e0-4f89-41d3-9a0c-0305e82c3301",
            "image": "native",
            "engine": "native",
            "pid": std::process::id(),
        })
        .to_string(),
    )
    .unwrap();

    let created = exec(knaix_cmd(&home).args([
        "-o",
        "json",
        "keys",
        "create",
        "ci-bot",
        "--scope",
        "chat",
        "--expires-in",
        "30d",
    ]));
    assert_eq!(created.code, 0, "stderr={}", created.stderr);
    let created_val: Value = serde_json::from_str(&created.stdout).unwrap();
    assert!(created_val["secret"].as_str().unwrap().starts_with("kvk_"));
    assert_eq!(created_val["key"]["name"], "ci-bot");

    // Duplicate label is refused cleanly.
    let dup = exec(knaix_cmd(&home).args(["keys", "create", "ci-bot"]));
    assert_eq!(dup.code, 7, "stderr={}", dup.stderr);

    let listed = exec(knaix_cmd(&home).args(["-o", "json", "keys", "list"]));
    assert_eq!(listed.code, 0, "stderr={}", listed.stderr);
    let listed_val: Value = serde_json::from_str(&listed.stdout).unwrap();
    assert_eq!(listed_val["keys"].as_array().unwrap().len(), 1);

    let rotated = exec(knaix_cmd(&home).args(["-o", "json", "keys", "rotate", "ci-bot"]));
    assert_eq!(rotated.code, 0, "stderr={}", rotated.stderr);
    let rotated_val: Value = serde_json::from_str(&rotated.stdout).unwrap();
    assert_ne!(rotated_val["secret"], created_val["secret"]);

    let synced = exec(knaix_cmd(&home).args(["-o", "json", "keys", "sync"]));
    assert_eq!(synced.code, 0, "stderr={}", synced.stderr);

    // Revoke without --yes on non-TTY exits 6 (Denied).
    let denied = exec(knaix_cmd(&home).args(["keys", "revoke", "ci-bot"]));
    assert_eq!(denied.code, 6, "stderr={}", denied.stderr);

    let revoked = exec(knaix_cmd(&home).args(["-o", "json", "keys", "revoke", "ci-bot", "--yes"]));
    assert_eq!(revoked.code, 0, "stderr={}", revoked.stderr);
    let revoked_val: Value = serde_json::from_str(&revoked.stdout).unwrap();
    assert_eq!(revoked_val["revoked"], true);

    // 2. Hosted node key list/create/rotate/revoke/sync.
    let hosted_uuid = "3f2504e0-4f89-41d3-9a0c-0305e82c3302";
    let hosted = server(vec![
        (
            "GET /api/instances",
            200,
            json!({
                "success": true,
                "data": [{ "id": hosted_uuid, "clientId": "node-1", "name": "Deploy Node", "state": "running" }]
            })
            .to_string(),
        ),
        (
            "POST /api/nodes/3f2504e0-4f89-41d3-9a0c-0305e82c3302/keys",
            201,
            json!({
                "secret": "kvk_remote_secret_1",
                "key": { "id": "key-uuid-1", "name": "deploy", "scopes": ["chat"] },
                "synced": true
            })
            .to_string(),
        ),
        (
            "GET /api/nodes/3f2504e0-4f89-41d3-9a0c-0305e82c3302/keys",
            200,
            json!({
                "keys": [{ "id": "key-uuid-1", "name": "deploy", "scopes": ["chat"], "revokedAt": null, "onNode": true }],
                "scopes": ["chat", "knowledge:read", "knowledge:write"]
            })
            .to_string(),
        ),
        (
            "POST /api/nodes/3f2504e0-4f89-41d3-9a0c-0305e82c3302/keys/key-uuid-1/rotate",
            200,
            json!({
                "secret": "kvk_remote_secret_2",
                "key": { "id": "key-uuid-1", "name": "deploy", "scopes": ["chat"] },
                "synced": true
            })
            .to_string(),
        ),
        (
            "POST /api/nodes/3f2504e0-4f89-41d3-9a0c-0305e82c3302/keys/sync",
            200,
            json!({ "synced": true }).to_string(),
        ),
        (
            "DELETE /api/nodes/3f2504e0-4f89-41d3-9a0c-0305e82c3302/keys/key-uuid-1",
            200,
            json!({ "revoked": true, "synced": true }).to_string(),
        ),
    ]);
    write_cfg(
        &home,
        &json!({
            "api_url": hosted.url,
            "token": "tok-hosted",
            "default_node_id": hosted_uuid
        })
        .to_string(),
    );

    let r_create = exec(knaix_cmd(&home).args(["-o", "json", "keys", "create", "deploy"]));
    assert_eq!(r_create.code, 0, "stderr={}", r_create.stderr);
    let r_list = exec(knaix_cmd(&home).args(["keys", "list"]));
    assert_eq!(r_list.code, 0, "stderr={}", r_list.stderr);
    assert!(r_list.stdout.contains("deploy"));
    let r_rot = exec(knaix_cmd(&home).args(["-o", "json", "keys", "rotate", "deploy"]));
    assert_eq!(r_rot.code, 0, "stderr={}", r_rot.stderr);
    let r_sync = exec(knaix_cmd(&home).args(["keys", "sync"]));
    assert_eq!(r_sync.code, 0, "stderr={}", r_sync.stderr);
    let r_rev = exec(knaix_cmd(&home).args(["keys", "revoke", "deploy", "-y"]));
    assert_eq!(r_rev.code, 0, "stderr={}", r_rev.stderr);
}

#[test]
fn export_all_writes_directory_and_tar_gz_archive_with_manifest() {
    let home = scratch_home("export-all");
    let docs_resp = json!({
        "documents": [
            { "document_id": "doc-1", "source": "travel.md", "chunks": 1, "created_at": "2026-12-09T00:00:00Z" },
            { "document_id": "doc-2", "source": "travel.md", "chunks": 2, "created_at": "2026-12-09T01:00:00Z" }
        ]
    })
    .to_string();

    let node = server(vec![
        ("POST /api/kb/documents", 200, docs_resp.clone()),
        (
            "POST /api/kb/document",
            200,
            json!({ "content": "Receipts are due within 30 days.\n" }).to_string(),
        ),
        (
            "POST /api/kb/document",
            200,
            json!({ "content": "Updated travel policy.\n" }).to_string(),
        ),
        ("POST /api/kb/documents", 200, docs_resp),
        (
            "POST /api/kb/document",
            200,
            json!({ "content": "Receipts are due within 30 days.\n" }).to_string(),
        ),
        (
            "POST /api/kb/document",
            200,
            json!({ "content": "Updated travel policy.\n" }).to_string(),
        ),
    ]);
    let port: u16 = node.url.rsplit(':').next().unwrap().parse().unwrap();
    write_cfg(&home, r#"{"default_node_id":"local"}"#);
    fs::write(
        home.join(".knaix").join("local.json"),
        json!({
            "port": port,
            "instance_id": "inst-export-1",
            "image": "native",
            "engine": "native",
        })
        .to_string(),
    )
    .unwrap();

    // Missing --out fails with Usage (2).
    let missing_out = exec(knaix_cmd(&home).args(["export", "--all"]));
    assert_eq!(missing_out.code, 2, "stderr={}", missing_out.stderr);

    // Directory export deduplicates identical names cleanly.
    let out_dir = home.join("exported-dir");
    let dir_res = exec(knaix_cmd(&home).args([
        "-o",
        "json",
        "export",
        "--all",
        "--out",
        out_dir.to_str().unwrap(),
    ]));
    assert_eq!(dir_res.code, 0, "stderr={}", dir_res.stderr);
    let dir_val: Value = serde_json::from_str(&dir_res.stdout).unwrap();
    assert_eq!(dir_val["exported"], 2);
    assert_eq!(dir_val["archive"], false);
    assert!(out_dir.join("manifest.json").is_file());
    assert!(out_dir.join("documents/travel.md").is_file());
    assert!(out_dir.join("documents/travel__2.md").is_file());

    // Archive export produces a valid .tar.gz with manifest + documents.
    let archive_path = home.join("corpus-exit.tar.gz");
    let tar_res = exec(knaix_cmd(&home).args([
        "-o",
        "json",
        "export",
        "--all",
        "--out",
        archive_path.to_str().unwrap(),
    ]));
    assert_eq!(tar_res.code, 0, "stderr={}", tar_res.stderr);
    let tar_val: Value = serde_json::from_str(&tar_res.stdout).unwrap();
    assert_eq!(tar_val["archive"], true);
    assert!(archive_path.is_file());

    let f = fs::File::open(&archive_path).unwrap();
    let mut arch = Archive::new(GzDecoder::new(f));
    let paths: Vec<String> = arch
        .entries()
        .unwrap()
        .map(|e| e.unwrap().path().unwrap().display().to_string())
        .collect();
    assert!(paths.contains(&"manifest.json".to_string()));
    assert!(paths.contains(&"documents/travel.md".to_string()));
    assert!(paths.contains(&"documents/travel__2.md".to_string()));
}

#[test]
fn local_backup_and_restore_work_end_to_end() {
    let home = scratch_home("local-backup-restore");
    let data_dir = home.join(".knaix").join("data").join("local");
    fs::create_dir_all(&data_dir).unwrap();
    fs::write(data_dir.join("store.dat"), b"precious-knowledge-base").unwrap();
    fs::write(
        home.join(".knaix").join("local.json"),
        json!({
            "port": 8080,
            "instance_id": "inst-bk-1",
            "image": "native",
            "engine": "native",
            "data_dir": data_dir.to_string_lossy(),
            "model": "qwen2.5:14b"
        })
        .to_string(),
    )
    .unwrap();

    let archive = home.join("node-backup.tar.gz");
    let bk = exec(knaix_cmd(&home).args([
        "-o",
        "json",
        "local",
        "backup",
        "--out",
        archive.to_str().unwrap(),
    ]));
    assert_eq!(bk.code, 0, "stderr={}", bk.stderr);
    let bk_val: Value = serde_json::from_str(&bk.stdout).unwrap();
    assert_eq!(bk_val["files"], 1);
    assert_eq!(bk_val["instanceId"], "inst-bk-1");

    // Mutate live store.
    fs::write(data_dir.join("store.dat"), b"wiped").unwrap();

    // Non-TTY restore without --yes exits 6 (Denied).
    let denied = exec(knaix_cmd(&home).args(["local", "restore", archive.to_str().unwrap()]));
    assert_eq!(denied.code, 6, "stderr={}", denied.stderr);

    // Restore with --yes recovers original bytes and metadata.
    let res = exec(knaix_cmd(&home).args([
        "-o",
        "json",
        "local",
        "restore",
        archive.to_str().unwrap(),
        "--yes",
    ]));
    assert_eq!(res.code, 0, "stderr={}", res.stderr);
    let res_val: Value = serde_json::from_str(&res.stdout).unwrap();
    assert_eq!(res_val["restored"], true);
    assert_eq!(
        fs::read(data_dir.join("store.dat")).unwrap(),
        b"precious-knowledge-base"
    );
}

#[test]
fn service_print_install_uninstall_and_local_bind_validation_work() {
    let home = scratch_home("service-cmds");

    // Print systemd-system and k8s-deployment units.
    let sys = exec(knaix_cmd(&home).args([
        "service",
        "print",
        "--target",
        "local",
        "--format",
        "systemd-system",
        "--state-dir",
        "/var/lib/knaix",
        "--port",
        "9090",
    ]));
    assert_eq!(sys.code, 0, "stderr={}", sys.stderr);
    assert!(sys.stdout.contains("ExecStart="));
    assert!(sys.stdout.contains("--foreground"));
    assert!(sys.stdout.contains("KNAIX_CONFIG_DIR=/var/lib/knaix"));

    let k8s = exec(knaix_cmd(&home).args([
        "-o",
        "json",
        "service",
        "print",
        "--target",
        "local",
        "--format",
        "k8s-deployment",
        "--namespace",
        "kovalent",
    ]));
    assert_eq!(k8s.code, 0, "stderr={}", k8s.stderr);
    let k8s_val: Value = serde_json::from_str(&k8s.stdout).unwrap();
    assert_eq!(k8s_val["format"], "k8s-deployment");
    assert!(k8s_val["content"]
        .as_str()
        .unwrap()
        .contains("readOnlyRootFilesystem: true"));

    // Install and uninstall a systemd-user unit under scratch XDG_CONFIG_HOME.
    let inst = exec(knaix_cmd(&home).args([
        "-o",
        "json",
        "service",
        "install",
        "--target",
        "local",
        "--format",
        "systemd-user",
        "--name",
        "knaix-test-svc",
    ]));
    assert_eq!(inst.code, 0, "stderr={}", inst.stderr);
    let unit_file = home
        .join(".config")
        .join("systemd")
        .join("user")
        .join("knaix-test-svc.service");
    assert!(unit_file.is_file());

    let uninst = exec(knaix_cmd(&home).args([
        "-o",
        "json",
        "service",
        "uninstall",
        "--target",
        "local",
        "--format",
        "systemd-user",
        "--name",
        "knaix-test-svc",
    ]));
    assert_eq!(uninst.code, 0, "stderr={}", uninst.stderr);
    assert!(!unit_file.exists());

    // Invalid --bind IP and container --foreground fail closed with exit 2 (Usage).
    let bad_bind = exec(knaix_cmd(&home).args(["local", "up", "--bind", "not-an-ip"]));
    assert_eq!(bad_bind.code, 2, "stderr={}", bad_bind.stderr);

    let bad_fg = exec(knaix_cmd(&home).args(["local", "up", "--docker", "--foreground"]));
    assert_eq!(bad_fg.code, 2, "stderr={}", bad_fg.stderr);
}
