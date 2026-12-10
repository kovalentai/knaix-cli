mod common;

use common::{scratch_home, server};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

fn knaix_cmd(home: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_knaix"));
    c.env("HOME", home)
        .env("USERPROFILE", home)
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

fn write_cfg(home: &Path, json_body: &str) {
    fs::write(home.join(".knaix").join("config.json"), json_body).unwrap();
}

#[cfg(unix)]
#[test]
fn readonly_home_does_not_panic_on_version_or_completions_and_config_dir_works() {
    use std::os::unix::fs::PermissionsExt;

    let home = scratch_home("readonly-home");
    let ro_home = home.join("ro");
    fs::create_dir_all(&ro_home).unwrap();
    fs::set_permissions(&ro_home, fs::Permissions::from_mode(0o555)).unwrap();

    let ver = exec(knaix_cmd(&ro_home).arg("--version"));
    let ver_json = exec(knaix_cmd(&ro_home).args(["-o", "json", "--version"]));
    let comp = exec(knaix_cmd(&ro_home).args(["completions", "zsh"]));

    // Explicitly writable KNAIX_CONFIG_DIR works even when HOME is read-only.
    let cfg_dir = home.join("custom-cfg");
    let cfg_res = exec(knaix_cmd(&ro_home).env("KNAIX_CONFIG_DIR", &cfg_dir).args([
        "config",
        "--api-url",
        "https://custom.example.test",
    ]));

    // Restore permissions before cleanup.
    let _ = fs::set_permissions(&ro_home, fs::Permissions::from_mode(0o755));

    assert_eq!(ver.code, 0, "stderr={}", ver.stderr);
    assert_eq!(ver_json.code, 0, "stderr={}", ver_json.stderr);
    let parsed_ver: Value = serde_json::from_str(&ver_json.stdout).unwrap();
    assert_eq!(parsed_ver["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(comp.code, 0, "stderr={}", comp.stderr);
    assert!(comp.stdout.contains("#compdef knaix"));
    assert_eq!(cfg_res.code, 0, "stderr={}", cfg_res.stderr);
    assert!(cfg_dir.join("config.json").is_file());
}

#[test]
fn missing_ca_cert_fails_closed_on_status_and_list() {
    let home = scratch_home("ca-fail-closed");
    write_cfg(&home, r#"{"default_node_id":"local"}"#);

    let out = exec(
        knaix_cmd(&home)
            .env("KNAIX_CA_CERT", "/nonexistent/ca-bundle.pem")
            .arg("status"),
    );
    assert_eq!(
        out.code, 7,
        "status must fail closed on missing KNAIX_CA_CERT: stdout={} stderr={}",
        out.stdout, out.stderr
    );

    let out_ls = exec(
        knaix_cmd(&home)
            .env("KNAIX_CA_CERT", "/nonexistent/ca-bundle.pem")
            .arg("ls"),
    );
    assert_eq!(
        out_ls.code, 7,
        "ls must fail closed on missing KNAIX_CA_CERT: stdout={} stderr={}",
        out_ls.stdout, out_ls.stderr
    );
}

#[test]
fn context_typo_fails_closed_empty_token_ignored_and_context_add_preserves_default() {
    let home = scratch_home("ctx-hardening");
    write_cfg(
        &home,
        r#"{"api_url":"https://default.example.test","token":"tok-default","username":"alice","default_node_id":"local"}"#,
    );

    // 1. Unknown KNAIX_CONTEXT fails closed with exit 5 (NotFound).
    let typo = exec(
        knaix_cmd(&home)
            .env("KNAIX_CONTEXT", "does-not-exist")
            .arg("whoami"),
    );
    assert_eq!(typo.code, 5, "stderr={}", typo.stderr);

    // 2. Adding a new context with --use snapshots the unnamed default session.
    let add = exec(knaix_cmd(&home).args([
        "context",
        "add",
        "staging",
        "--api-url",
        "https://staging.example.test",
        "--use",
    ]));
    assert_eq!(add.code, 0, "stderr={}", add.stderr);

    // Switch back to `default` and verify alice's token survived.
    let back = exec(knaix_cmd(&home).args(["context", "use", "default"]));
    assert_eq!(back.code, 0, "stderr={}", back.stderr);
    let who = exec(knaix_cmd(&home).args(["-o", "json", "whoami"]));
    assert_eq!(who.code, 0, "stderr={}", who.stderr);
    let who_val: Value = serde_json::from_str(&who.stdout).unwrap();
    assert_eq!(who_val["loggedIn"], true);
    assert_eq!(who_val["username"], "alice");

    // 3. KNAIX_CONTEXT=staging write (`use`) updates staging without mutating default.
    let set_stage_node = exec(
        knaix_cmd(&home)
            .env("KNAIX_CONTEXT", "staging")
            .args(["use", "stage-node-1"]),
    );
    assert_eq!(set_stage_node.code, 0, "stderr={}", set_stage_node.stderr);
    let who_default: Value =
        serde_json::from_str(&exec(knaix_cmd(&home).args(["-o", "json", "whoami"])).stdout)
            .unwrap();
    assert_eq!(who_default["defaultNode"], "local");
    let who_stage = exec(
        knaix_cmd(&home)
            .env("KNAIX_CONTEXT", "staging")
            .args(["-o", "json", "whoami"]),
    );
    assert_eq!(who_stage.code, 3);
    let who_stage_val: Value = serde_json::from_str(&who_stage.stdout).unwrap();
    assert_eq!(who_stage_val["defaultNode"], "stage-node-1");

    // 4. Empty KNAIX_TOKEN="" does not forge loggedIn=true when logged out.
    let empty_tok = exec(
        knaix_cmd(&home)
            .env("KNAIX_CONTEXT", "staging")
            .env("KNAIX_TOKEN", "")
            .args(["-o", "json", "whoami"]),
    );
    assert_eq!(empty_tok.code, 3, "stdout={}", empty_tok.stdout);
    let empty_val: Value = serde_json::from_str(&empty_tok.stdout).unwrap();
    assert_eq!(empty_val["loggedIn"], false);
}

#[test]
fn invalid_output_format_exits_usage_and_upload_dry_run_supports_json() {
    let home = scratch_home("output-and-dryrun");
    let bad = exec(knaix_cmd(&home).args(["-o", "yaml", "config"]));
    assert_eq!(bad.code, 2, "stderr={}", bad.stderr);

    let docs = home.join("docs");
    fs::create_dir_all(&docs).unwrap();
    fs::write(docs.join("policy.md"), "Submit receipts within 30 days.\n").unwrap();
    fs::write(
        docs.join(".env"),
        concat!("API_KEY=ghp_", "000000000000000000000000000000000000\n"),
    )
    .unwrap();

    let dry =
        exec(knaix_cmd(&home).args(["-o", "json", "upload", docs.to_str().unwrap(), "--dry-run"]));
    assert_eq!(dry.code, 0, "stderr={}", dry.stderr);
    let parsed: Value = serde_json::from_str(&dry.stdout).unwrap_or_else(|e| {
        panic!(
            "upload --dry-run -o json not valid JSON: {e}\n{}",
            dry.stdout
        )
    });
    assert_eq!(parsed[0]["wouldIngest"][0], "policy.md");
    assert_eq!(parsed[0]["skipped"].as_array().unwrap().len(), 1);
}

#[test]
fn search_reads_nested_metadata_source_name_from_local_sse_meta() {
    let home = scratch_home("search-source");
    let sse = "event: meta\n\
data: {\"model\":\"local:qwen2.5:14b\",\"citations\":[{\"index\":1,\"content\":\"Receipts are due in 30 days.\",\"metadata\":{\"source\":{\"name\":\"travel.md\",\"type\":\"text\"}},\"score\":0.99}]}\n\n\
event: done\n\
data: {\"model\":\"local:qwen2.5:14b\"}\n\n";

    let node = server(vec![(
        "POST /api/query/answer/stream",
        200,
        sse.to_string(),
    )]);
    let port: u16 = node.url.rsplit(':').next().unwrap().parse().unwrap();
    write_cfg(&home, r#"{"default_node_id":"local"}"#);
    fs::write(
        home.join(".knaix").join("local.json"),
        json!({
            "port": port,
            "instance_id": "inst-search",
            "image": "native",
            "engine": "native"
        })
        .to_string(),
    )
    .unwrap();

    let out = exec(knaix_cmd(&home).args(["-o", "json", "search", "travel receipts"]));
    assert_eq!(out.code, 0, "stderr={}", out.stderr);
    let parsed: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(parsed["matches"][0]["source"], "travel.md");
}

#[test]
fn top_exits_immediately_on_non_tty_stdin_without_hanging() {
    let home = scratch_home("top-nontty");
    write_cfg(&home, r#"{}"#);

    let started = Instant::now();
    let out = exec(knaix_cmd(&home).arg("top"));
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "knaix top < /dev/null should not hang"
    );
    assert_eq!(out.code, 0, "stderr={}", out.stderr);
}

#[test]
fn shell_init_install_refuses_non_tty_without_yes_and_installs_with_yes() {
    let home = scratch_home("shell-init-yes");
    fs::write(home.join(".zshrc"), "# existing\n").unwrap();

    let refused = exec(knaix_cmd(&home).args(["shell-init", "zsh", "--install"]));
    assert_eq!(refused.code, 6, "stderr={}", refused.stderr);

    let ok = exec(knaix_cmd(&home).args(["shell-init", "zsh", "--install", "--yes"]));
    assert_eq!(ok.code, 0, "stderr={}", ok.stderr);
    let rc = fs::read_to_string(home.join(".zshrc")).unwrap();
    assert!(rc.contains("eval \"$(knaix shell-init zsh)\""));
}

#[test]
fn init_escapes_special_characters_and_does_not_corrupt_toml() {
    let home = scratch_home("toml-escape");
    let proj = home.join("proj");
    fs::create_dir_all(&proj).unwrap();

    let res = exec(knaix_cmd(&home).current_dir(&proj).args([
        "init",
        "-n",
        r#"node"with\quotes"#,
        "--include",
        "*.md",
    ]));
    assert_eq!(res.code, 0, "stderr={}", res.stderr);
    let toml_text = fs::read_to_string(proj.join(".knaix.toml")).unwrap();
    let parsed: toml::Value = toml::from_str(&toml_text)
        .unwrap_or_else(|e| panic!("generated .knaix.toml is invalid: {e}\n{toml_text}"));
    assert_eq!(parsed["node"].as_str(), Some(r#"node"with\quotes"#));
}

#[cfg(unix)]
#[test]
fn pool_daemon_reloads_pairing_and_honors_revoke_and_stop() {
    let coord_home = scratch_home("pool-daemon-coord");
    let worker_a_home = scratch_home("pool-daemon-wa");
    let worker_b_home = scratch_home("pool-daemon-wb");

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let init = exec(knaix_cmd(&coord_home).args([
        "-o",
        "json",
        "pool",
        "init",
        "--name",
        "reload-test",
        "--bind",
        "127.0.0.1",
        "--port",
        &port.to_string(),
        "--daemon",
    ]));
    assert_eq!(
        init.code, 0,
        "stdout={} stderr={}",
        init.stdout, init.stderr
    );
    let init_val: Value = serde_json::from_str(&init.stdout).unwrap();
    let tok1 = init_val["pairing_token"].as_str().unwrap().to_string();

    // Rotate pairing token while daemon is running; new token must be accepted.
    let pair = exec(knaix_cmd(&coord_home).args(["-o", "json", "pool", "pair", "--ttl", "300"]));
    assert_eq!(pair.code, 0, "stderr={}", pair.stderr);
    let pair_val: Value = serde_json::from_str(&pair.stdout).unwrap();
    let tok2 = pair_val["pairing_token"].as_str().unwrap().to_string();
    assert_ne!(tok1, tok2);

    let join_ok =
        exec(knaix_cmd(&worker_a_home).args(["pool", "join", &tok2, "--name", "worker-a"]));
    assert_eq!(
        join_ok.code, 0,
        "fresh pool pair token must be accepted by running daemon: stdout={} stderr={}",
        join_ok.stdout, join_ok.stderr
    );

    // Revoke pairing window while daemon is running; tok2 must now be rejected (exit 6).
    let revoke = exec(knaix_cmd(&coord_home).args(["pool", "pair", "--revoke"]));
    assert_eq!(revoke.code, 0, "stderr={}", revoke.stderr);

    let join_revoked =
        exec(knaix_cmd(&worker_b_home).args(["pool", "join", &tok2, "--name", "worker-b"]));
    assert_eq!(
        join_revoked.code, 6,
        "revoked pairing token must be rejected by running daemon: stdout={} stderr={}",
        join_revoked.stdout, join_revoked.stderr
    );

    // Stop daemon and verify it reports stopped=true (PID was not wiped by enroll).
    let stop = exec(knaix_cmd(&coord_home).args(["-o", "json", "pool", "stop"]));
    assert_eq!(stop.code, 0, "stderr={}", stop.stderr);
    let stop_val: Value = serde_json::from_str(&stop.stdout).unwrap();
    assert_eq!(stop_val["stopped"], true, "stop output={}", stop.stdout);
}

#[test]
fn global_config_dir_context_no_project_and_json_mutations_work() {
    let home = scratch_home("global-flags");
    let custom_cfg = home.join("alt-cfg");
    fs::create_dir_all(&custom_cfg).unwrap();
    fs::write(
        custom_cfg.join("config.json"),
        json!({
            "api_url": "https://default.example.test",
            "token": "tok-default",
            "username": "alice",
            "active_context": "prod",
            "contexts": {
                "prod": {
                    "api_url": "https://prod.example.test",
                    "token": "tok-prod",
                    "username": "prod-user"
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    // Put a broken .knaix.toml in a working dir; --no-project bypasses it cleanly.
    let broken = home.join("broken-proj");
    fs::create_dir_all(&broken).unwrap();
    fs::write(broken.join(".knaix.toml"), "node = [broken").unwrap();

    let status_bypass = exec(knaix_cmd(&home).current_dir(&broken).args([
        "--config-dir",
        custom_cfg.to_str().unwrap(),
        "--context",
        "prod",
        "--no-project",
        "--verbose",
        "status",
    ]));
    assert_eq!(status_bypass.code, 0, "stderr={}", status_bypass.stderr);
    assert!(status_bypass.stderr.contains("[verbose]"));

    let use_json = exec(knaix_cmd(&home).args([
        "--config-dir",
        custom_cfg.to_str().unwrap(),
        "--context",
        "prod",
        "-o",
        "json",
        "use",
        "local",
    ]));
    assert_eq!(use_json.code, 0, "stderr={}", use_json.stderr);
    let use_val: Value = serde_json::from_str(&use_json.stdout).unwrap();
    assert_eq!(use_val["defaultNodeId"], "local");

    let logout_json = exec(knaix_cmd(&home).args([
        "--config-dir",
        custom_cfg.to_str().unwrap(),
        "--context",
        "prod",
        "-o",
        "json",
        "logout",
    ]));
    assert_eq!(logout_json.code, 0, "stderr={}", logout_json.stderr);
    let logout_val: Value = serde_json::from_str(&logout_json.stdout).unwrap();
    assert_eq!(logout_val["loggedOut"], true);
}
