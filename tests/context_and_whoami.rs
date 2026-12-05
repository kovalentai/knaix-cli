mod common;

use common::scratch_home;
use std::process::Command;

fn knaix(home: &std::path::Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_knaix"));
    cmd.env("HOME", home)
        .env("USERPROFILE", home)
        .env("KNAIX_NO_UPDATE_CHECK", "1")
        .env_remove("KNAIX_TOKEN")
        .env_remove("KNAIX_API_URL")
        .env_remove("KNAIX_CONTEXT")
        .env_remove("KNAIX_CA_CERT");
    cmd
}

#[test]
fn context_commands_manage_profiles_and_whoami_reports_identity() {
    let home = scratch_home("context-cli");

    // Logged out -> whoami exits 3 (Code::Auth)
    let out = knaix(&home).arg("whoami").output().unwrap();
    assert_eq!(out.status.code(), Some(3));

    // Add two contexts via the CLI, activating `prod`
    let out = knaix(&home)
        .args([
            "context",
            "add",
            "prod",
            "--api-url",
            "https://prod.example.test",
            "-n",
            "node-prod",
            "--use",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let out = knaix(&home)
        .args([
            "context",
            "add",
            "staging",
            "--api-url",
            "https://staging.example.test",
            "-n",
            "node-stage",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());

    // Current reports `prod`
    let out = knaix(&home).args(["context", "current"]).output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "prod");

    // List in JSON shows both contexts with `prod` active
    let out = knaix(&home)
        .args(["-o", "json", "context", "list"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let rows: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 2);

    // KNAIX_CONTEXT + KNAIX_TOKEN env overrides work in `whoami -o json`
    let out = knaix(&home)
        .env("KNAIX_CONTEXT", "staging")
        .env("KNAIX_TOKEN", "ephemeral-ci-token")
        .args(["-o", "json", "whoami"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let who: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(who["loggedIn"], true);
    assert_eq!(who["context"], "staging");
    assert_eq!(who["apiUrl"], "https://staging.example.test");
    assert_eq!(who["authSource"], "KNAIX_TOKEN");
    assert_eq!(who["defaultNode"], "node-stage");

    // Switch and remove contexts
    assert!(knaix(&home)
        .args(["context", "use", "staging"])
        .status()
        .unwrap()
        .success());
    assert!(knaix(&home)
        .args(["context", "rm", "staging"])
        .status()
        .unwrap()
        .success());
    assert!(knaix(&home)
        .args(["context", "rm", "prod"])
        .status()
        .unwrap()
        .success());
}
