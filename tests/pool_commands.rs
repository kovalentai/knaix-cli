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
