//! End-to-end tests for the Docker-free native local runtime (ADR 0017).
//!
//! Runs with NO `docker` binary anywhere on PATH, proving `knaix local up`
//! (native by default), `--native`, `status`, `logs`, `reset`, and `down`
//! operate completely without Docker while enforcing `BIND_HOST=127.0.0.1`.
#![cfg(unix)]

use serde_json::Value;
use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn scratch_home(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("knaix-native-e2e-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join(".knaix/runtime/dist")).unwrap();
    fs::create_dir_all(dir.join(".knaix/runtime/bin")).unwrap();
    dir
}

/// Stand-in Node 20 executable that answers `--version` with `v20.19.0`,
/// verifies `BIND_HOST=127.0.0.1`, prints startup logs, and runs a tiny Python3
/// HTTP server answering `/health` and `/api/kb/search` on `127.0.0.1:$PORT`.
fn install_fake_native_runtime(home: &Path) {
    let runtime = home.join(".knaix/runtime");
    fs::write(runtime.join("dist/server.js"), "// native runtime entry\n").unwrap();

    let node_bin = runtime.join("bin/node");
    let script = r#"#!/bin/sh
if [ "$1" = "--version" ]; then
  echo "v20.19.0"
  exit 0
fi
if [ "$BIND_HOST" != "127.0.0.1" ]; then
  echo "FAIL: expected BIND_HOST=127.0.0.1, got $BIND_HOST" >&2
  exit 1
fi
echo "native runtime booting on $BIND_HOST:$PORT"
exec /usr/bin/env python3 -u -c '
import http.server, os, signal, sys

port = int(os.environ["PORT"])

class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(b"{\"status\":\"healthy\"}")
    def do_POST(self):
        n = int(self.headers.get("Content-Length", "0"))
        if n:
            self.rfile.read(n)
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(b"{\"matches\":[]}")
    def log_message(self, *args):
        pass

srv = http.server.HTTPServer(("127.0.0.1", port), H)
signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
print("native runtime ready", flush=True)
srv.serve_forever()
'
"#;
    fs::write(&node_bin, script).unwrap();
    fs::set_permissions(&node_bin, fs::Permissions::from_mode(0o755)).unwrap();
}

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn run_knaix(home: &Path, args: &[&str]) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_knaix"))
        .env("HOME", home)
        // Deliberately NO docker anywhere on PATH; only basic system utilities for python3.
        .env("PATH", "/usr/bin:/bin")
        .env_remove("KNAIX_TOKEN")
        .env_remove("KNAIX_NATIVE_RUNTIME_DIR")
        .env_remove("KNAIX_LOCAL_DATA_DIR")
        .env_remove("KNAIX_NODE_BIN")
        .env_remove("XDG_CONFIG_HOME")
        .env("KNAIX_API_URL", "http://127.0.0.1:9")
        .env("KNAIX_NO_UPDATE_CHECK", "1")
        .env("NO_COLOR", "1")
        .current_dir(home)
        .stdin(Stdio::null())
        .args(args)
        .output()
        .expect("failed to execute knaix");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn native_local_lifecycle_runs_by_default_without_docker() {
    let home = scratch_home("lifecycle");

    // Without a runtime bundle installed, bare `local up` guides the user without demanding Docker.
    let (code, _, err) = run_knaix(&home, &["local", "up"]);
    assert_ne!(code, 0);
    assert!(err.contains("No native Node Runtime found"), "{err}");
    assert!(err.contains("--container"), "{err}");

    install_fake_native_runtime(&home);
    let port = free_port().to_string();

    // 1. Default `knaix local up` starts natively with no Docker required.
    let (code, out, err) = run_knaix(&home, &["local", "up", "--port", &port, "--mock"]);
    assert_eq!(code, 0, "stdout={out}\nstderr={err}");
    assert!(out.contains("Local native node ready"), "{out}");
    assert!(out.contains("no Docker required"), "{out}");

    // 2. Second `local up --native` recognises the running native node (both bare and with --mock warning).
    let (code, out, err) = run_knaix(&home, &["local", "up", "--native"]);
    assert_eq!(code, 0, "stdout={out}\nstderr={err}");
    assert!(out.contains("already running"), "{out}");

    let (code, out, err) = run_knaix(&home, &["local", "up", "--native", "--mock"]);
    assert_eq!(code, 0, "stdout={out}\nstderr={err}");
    assert!(out.contains("Model flags only apply at startup"), "{out}");

    // 3. `local status` reports engine=native, pid, running=true, healthy=true.
    let (code, out, err) = run_knaix(&home, &["-o", "json", "local", "status"]);
    assert_eq!(code, 0, "stderr={err}");
    let status: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(status["engine"], "native");
    assert_eq!(status["running"], true);
    assert_eq!(status["healthy"], true);
    assert!(status["pid"].as_u64().is_some());

    let (code, text_status, _) = run_knaix(&home, &["local", "status"]);
    assert_eq!(code, 0);
    assert!(text_status.contains("native (pid"), "{text_status}");

    // 4. `local logs` reads `~/.knaix/local-native.log` in both JSON and text modes without Docker.
    let (code, logs_json, err) = run_knaix(&home, &["-o", "json", "local", "logs", "-l", "20"]);
    assert_eq!(code, 0, "stderr={err}");
    assert!(
        logs_json.contains("native runtime booting on 127.0.0.1:"),
        "{logs_json}"
    );

    let (code, logs_text, err) = run_knaix(&home, &["local", "logs", "-l", "20"]);
    assert_eq!(code, 0, "stderr={err}");
    assert!(logs_text.contains("native runtime ready"), "{logs_text}");

    // 5. `local reset --yes` stops, purges data, and restarts the native node cleanly without Docker.
    let (code, out, err) = run_knaix(&home, &["local", "reset", "--yes"]);
    assert_eq!(code, 0, "stdout={out}\nstderr={err}");
    assert!(out.contains("Local store deleted"), "{out}");
    assert!(out.contains("Local native node ready"), "{out}");

    // 6. `local down` stops the native PID (and a second `local down` says none is running).
    let (code, out, err) = run_knaix(&home, &["local", "down"]);
    assert_eq!(code, 0, "stderr={err}");
    assert!(out.contains("Local native node stopped"), "{out}");

    let (code, out, err) = run_knaix(&home, &["local", "down"]);
    assert_eq!(code, 0, "stderr={err}");
    assert!(out.contains("No local native node is running"), "{out}");

    let (code, stopped_json, _) = run_knaix(&home, &["-o", "json", "local", "status"]);
    assert_eq!(code, 0);
    let stopped: Value = serde_json::from_str(&stopped_json).unwrap();
    assert_eq!(stopped["running"], false);
    assert_eq!(stopped["state"], "stopped");

    // 6. `local down --purge` cleans up the data directory and local.json.
    let (code, out, err) = run_knaix(&home, &["local", "down", "--purge"]);
    assert_eq!(code, 0, "stderr={err}");
    assert!(out.contains("Local store deleted"), "{out}");
    assert!(!home.join(".knaix/local.json").exists());

    let _ = fs::remove_dir_all(&home);
}
