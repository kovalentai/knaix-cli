//! End-to-end CLI tests for account-free LAN compute pooling (`knaix pool`).

mod common;

use common::{knaix_signed_out, scratch_home};
use serde_json::Value;

#[test]
fn pool_init_status_ls_models_pair_plan_promote_and_leave_work_without_account() {
    let home = scratch_home("pool-commands");

    let init = knaix_signed_out(
        &home,
        "http://127.0.0.1:9",
        &[
            "-o",
            "json",
            "pool",
            "init",
            "--name",
            "desk-cluster",
            "--bind",
            "127.0.0.1",
            "--port",
            "50055",
        ],
    );
    assert_eq!(init.code, 0, "{}", init.err);
    let init_json: Value = serde_json::from_str(&init.out).unwrap();
    assert_eq!(init_json["name"], "desk-cluster");
    assert_eq!(init_json["listen_addr"], "127.0.0.1:50055");
    assert!(init_json["pairing_token"]
        .as_str()
        .unwrap()
        .starts_with("knaix-pair-1:"));

    let status = knaix_signed_out(
        &home,
        "http://127.0.0.1:9",
        &["-o", "json", "pool", "status"],
    );
    assert_eq!(status.code, 0, "{}", status.err);
    let status_json: Value = serde_json::from_str(&status.out).unwrap();
    assert_eq!(status_json["coordinator"]["name"], "desk-cluster");
    assert_eq!(status_json["coordinator"]["pairing_open"], true);

    let ls = knaix_signed_out(&home, "http://127.0.0.1:9", &["-o", "json", "pool", "ls"]);
    assert_eq!(ls.code, 0, "{}", ls.err);
    let ls_json: Value = serde_json::from_str(&ls.out).unwrap();
    assert_eq!(ls_json["devices"].as_array().unwrap().len(), 0);

    let models = knaix_signed_out(
        &home,
        "http://127.0.0.1:9",
        &["-o", "json", "pool", "models"],
    );
    assert_eq!(models.code, 0, "{}", models.err);
    let models_json: Value = serde_json::from_str(&models.out).unwrap();
    assert_eq!(models_json["online_devices"], 0);

    let plan = knaix_signed_out(
        &home,
        "http://127.0.0.1:9",
        &["-o", "json", "pool", "plan", "--weights-gib", "42.5"],
    );
    assert_eq!(plan.code, 0, "{}", plan.err);
    let plan_json: Value = serde_json::from_str(&plan.out).unwrap();
    assert_eq!(plan_json["feasible"], false);

    let ping = knaix_signed_out(&home, "http://127.0.0.1:9", &["-o", "json", "pool", "ping"]);
    assert_eq!(ping.code, 0, "{}", ping.err);

    let bench = knaix_signed_out(
        &home,
        "http://127.0.0.1:9",
        &["-o", "json", "bench", "--pool", "--weights-gib", "19.9"],
    );
    assert_eq!(bench.code, 0, "{}", bench.err);
    let bench_json: Value = serde_json::from_str(&bench.out).unwrap();
    assert_eq!(bench_json["pool_name"], "desk-cluster");
    assert_eq!(bench_json["feasible"], false);

    let promote = knaix_signed_out(
        &home,
        "http://127.0.0.1:9",
        &["-o", "json", "pool", "promote"],
    );
    assert_eq!(promote.code, 0, "{}", promote.err);
    let promote_json: Value = serde_json::from_str(&promote.out).unwrap();
    assert_eq!(promote_json["signed_in"], false);

    let revoke = knaix_signed_out(
        &home,
        "http://127.0.0.1:9",
        &["-o", "json", "pool", "pair", "--revoke"],
    );
    assert_eq!(revoke.code, 0, "{}", revoke.err);

    // Public IP bind is refused fail-closed.
    let public = knaix_signed_out(
        &home,
        "http://127.0.0.1:9",
        &["pool", "init", "--bind", "8.8.8.8"],
    );
    assert_ne!(public.code, 0);

    let leave = knaix_signed_out(
        &home,
        "http://127.0.0.1:9",
        &["-o", "json", "pool", "leave", "--coordinator"],
    );
    assert_eq!(leave.code, 0, "{}", leave.err);
    let leave_json: Value = serde_json::from_str(&leave.out).unwrap();
    assert_eq!(leave_json["removed_coordinator"], true);
}

#[cfg(unix)]
#[test]
fn pool_init_daemon_starts_background_coordinator_and_stop_terminates_it() {
    let home = scratch_home("pool-daemon");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    drop(listener);

    let init = knaix_signed_out(
        &home,
        "http://127.0.0.1:9",
        &[
            "-o",
            "json",
            "pool",
            "init",
            "--name",
            "bg-cluster",
            "--bind",
            "127.0.0.1",
            "--port",
            &port,
            "--daemon",
        ],
    );
    assert_eq!(init.code, 0, "stdout={}\nstderr={}", init.out, init.err);
    let init_json: Value = serde_json::from_str(&init.out).unwrap();
    assert!(init_json["daemon_pid"].as_u64().is_some(), "{init_json}");

    // Stop terminates the background coordinator cleanly.
    let stop = knaix_signed_out(&home, "http://127.0.0.1:9", &["-o", "json", "pool", "stop"]);
    assert_eq!(stop.code, 0, "stdout={}\nstderr={}", stop.out, stop.err);
    let stop_json: Value = serde_json::from_str(&stop.out).unwrap();
    assert_eq!(stop_json["stopped"], true, "{stop_json}");

    // Second stop reports stopped=false cleanly in both JSON and text modes.
    let stop2 = knaix_signed_out(&home, "http://127.0.0.1:9", &["-o", "json", "pool", "stop"]);
    assert_eq!(stop2.code, 0, "{}", stop2.err);
    let stop2_json: Value = serde_json::from_str(&stop2.out).unwrap();
    assert_eq!(stop2_json["stopped"], false, "{stop2_json}");

    // Restart with text output and stop with text output.
    let init_text = knaix_signed_out(
        &home,
        "http://127.0.0.1:9",
        &[
            "pool",
            "init",
            "--name",
            "bg-cluster",
            "--bind",
            "127.0.0.1",
            "--port",
            &port,
            "--daemon",
        ],
    );
    assert_eq!(init_text.code, 0, "{}", init_text.err);
    assert!(init_text.out.contains("Background:"), "{}", init_text.out);
    let stop_text = knaix_signed_out(&home, "http://127.0.0.1:9", &["pool", "stop"]);
    assert_eq!(stop_text.code, 0, "{}", stop_text.err);
    assert!(
        stop_text
            .out
            .contains("Stopped background pool coordinator"),
        "{}",
        stop_text.out
    );
}

#[cfg(unix)]
#[test]
fn pool_worker_daemon_starts_background_worker_and_stop_terminates_it() {
    let home = scratch_home("pool-worker-daemon");
    let coord_sock = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let coord_port = coord_sock.local_addr().unwrap().port().to_string();
    drop(coord_sock);
    let gw_sock = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let gw_port = gw_sock.local_addr().unwrap().port().to_string();
    drop(gw_sock);

    // Stopping a worker before enrollment fails cleanly.
    let stop_missing = knaix_signed_out(&home, "http://127.0.0.1:9", &["pool", "stop", "--worker"]);
    assert_ne!(stop_missing.code, 0);

    // Start background coordinator and enroll this machine with --self.
    let init = knaix_signed_out(
        &home,
        "http://127.0.0.1:9",
        &[
            "-o",
            "json",
            "pool",
            "init",
            "--name",
            "worker-bg",
            "--bind",
            "127.0.0.1",
            "--port",
            &coord_port,
            "--daemon",
        ],
    );
    assert_eq!(init.code, 0, "stdout={}\nstderr={}", init.out, init.err);

    let join = knaix_signed_out(
        &home,
        "http://127.0.0.1:9",
        &[
            "-o",
            "json",
            "pool",
            "join",
            "--self",
            "--backend",
            "cpu",
            "--port",
            &gw_port,
        ],
    );
    assert_eq!(join.code, 0, "stdout={}\nstderr={}", join.out, join.err);

    // Start background worker with JSON output, then stop it with JSON output.
    let start_json = knaix_signed_out(
        &home,
        "http://127.0.0.1:9",
        &[
            "-o",
            "json",
            "pool",
            "worker",
            "--bind",
            "127.0.0.1",
            "--daemon",
        ],
    );
    assert_eq!(
        start_json.code, 0,
        "stdout={}\nstderr={}",
        start_json.out, start_json.err
    );
    let started: Value = serde_json::from_str(&start_json.out).unwrap();
    assert!(started["daemon_pid"].as_u64().is_some(), "{started}");
    assert_eq!(started["stop_command"], "knaix pool stop --worker");

    let stop_json = knaix_signed_out(
        &home,
        "http://127.0.0.1:9",
        &["-o", "json", "pool", "stop", "--worker"],
    );
    assert_eq!(
        stop_json.code, 0,
        "stdout={}\nstderr={}",
        stop_json.out, stop_json.err
    );
    let stopped: Value = serde_json::from_str(&stop_json.out).unwrap();
    assert_eq!(stopped["role"], "worker");
    assert_eq!(stopped["stopped"], true, "{stopped}");

    // Second stop reports stopped=false cleanly.
    let stop2 = knaix_signed_out(
        &home,
        "http://127.0.0.1:9",
        &["-o", "json", "pool", "stop", "--worker"],
    );
    assert_eq!(stop2.code, 0, "{}", stop2.err);
    assert_eq!(
        serde_json::from_str::<Value>(&stop2.out).unwrap()["stopped"],
        false
    );

    // Restart with text output and stop with text output.
    let start_text = knaix_signed_out(
        &home,
        "http://127.0.0.1:9",
        &["pool", "worker", "--bind", "127.0.0.1", "--daemon"],
    );
    assert_eq!(start_text.code, 0, "{}", start_text.err);
    assert!(start_text.out.contains("Background:"), "{}", start_text.out);
    assert!(start_text.out.contains("Logs:"), "{}", start_text.out);

    let stop_text = knaix_signed_out(&home, "http://127.0.0.1:9", &["pool", "stop", "--worker"]);
    assert_eq!(stop_text.code, 0, "{}", stop_text.err);
    assert!(
        stop_text.out.contains("Stopped background pool worker"),
        "{}",
        stop_text.out
    );

    // Invalid public bind exits immediately and surfaces worker.log path.
    let bad_bind = knaix_signed_out(
        &home,
        "http://127.0.0.1:9",
        &["pool", "worker", "--bind", "8.8.8.8", "--daemon"],
    );
    assert_ne!(bad_bind.code, 0);

    // Stop coordinator cleanly.
    let stop_coord = knaix_signed_out(&home, "http://127.0.0.1:9", &["pool", "stop"]);
    assert_eq!(stop_coord.code, 0, "{}", stop_coord.err);
}
