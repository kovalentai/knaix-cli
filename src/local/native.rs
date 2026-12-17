//! Native (Docker-free) local Node Runtime supervisor (ADR 0017).
//!
//! Runs `apps/agent-node` directly as a local Node.js process bound strictly to
//! `127.0.0.1`, storing tenant PGlite data under `~/.knaix/data/local/` (`0o700`)
//! and reading the runtime bundle from `~/.knaix/runtime/` (`0o700`), with an
//! allowlisted child environment and optional SHA-256 manifest verification.

use crate::exit::{Code, WithCode};
use crate::fs_util::{create_private_dir, sha256_file};
use crate::local::{LocalEngine, LocalNode};
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Minimum supported Node.js major version for the native local runtime.
pub const MIN_NODE_MAJOR: u32 = 20;

/// Optional SHA-256 manifest shipped inside `~/.knaix/runtime/manifest.json`.
#[derive(Serialize, Deserialize)]
pub struct RuntimeManifest {
    pub version: String,
    pub files: BTreeMap<String, String>,
}

/// Resolved paths for launching a native Node Runtime.
pub struct NativeRuntimeLayout {
    pub runtime_dir: PathBuf,
    pub entry_script: PathBuf,
    pub node_bin: PathBuf,
}

pub fn knaix_root() -> PathBuf {
    let mut path = crate::config::get_config_path();
    path.pop();
    path
}

/// Directory holding the installed native runtime bundle (`~/.knaix/runtime`).
pub fn runtime_dir() -> PathBuf {
    match std::env::var_os("KNAIX_NATIVE_RUNTIME_DIR") {
        Some(raw) if !raw.is_empty() => PathBuf::from(raw),
        _ => knaix_root().join("runtime"),
    }
}

/// Directory holding the native node's persistent PGlite database (`~/.knaix/data/local`).
pub fn data_dir() -> Result<PathBuf> {
    let dir = match std::env::var_os("KNAIX_LOCAL_DATA_DIR") {
        Some(raw) if !raw.is_empty() => PathBuf::from(raw),
        _ => knaix_root().join("data").join("local"),
    };
    create_private_dir(&dir)?;
    Ok(dir)
}

/// Log file for the native runtime process (`~/.knaix/local-native.log`).
pub fn log_path() -> PathBuf {
    knaix_root().join("local-native.log")
}

/// Parse a `node --version` string (e.g. `v20.19.0`) and verify major >= 20.
pub fn parse_node_major(version_output: &str) -> Result<u32> {
    let trimmed = version_output.trim().trim_start_matches('v');
    let major_str = trimmed.split('.').next().ok_or_else(|| {
        anyhow!(
            "Unrecognised Node.js version string '{}'",
            version_output.trim()
        )
    })?;
    let major: u32 = major_str.parse().map_err(|_| {
        anyhow!(
            "Unrecognised Node.js version string '{}'",
            version_output.trim()
        )
    })?;
    if major < MIN_NODE_MAJOR {
        return Err(anyhow!(
            "Native local runtime requires Node.js {} or newer (found {})",
            MIN_NODE_MAJOR,
            version_output.trim()
        ));
    }
    Ok(major)
}

/// Verify every file listed in `runtime_dir/manifest.json` matches its pinned
/// SHA-256 checksum. Returns `Ok(Some(version))` when a manifest is present and
/// verified, `Ok(None)` when no manifest file exists (developer checkout).
pub fn verify_manifest(dir: &Path) -> Result<Option<String>> {
    let manifest_path = dir.join("manifest.json");
    if !manifest_path.exists() {
        return Ok(None);
    }
    let raw = fs::read(&manifest_path).context("Could not read native runtime manifest")?;
    let manifest: RuntimeManifest =
        serde_json::from_slice(&raw).context("Invalid JSON in native runtime manifest")?;

    for (rel, expected) in &manifest.files {
        if rel.contains("..") || Path::new(rel).is_absolute() {
            return Err(anyhow!(
                "Refusing unsafe path '{}' in runtime manifest",
                rel
            ));
        }
        let target = dir.join(rel);
        if !target.exists() {
            return Err(anyhow!(
                "Runtime file '{}' is missing from {}",
                rel,
                dir.display()
            ));
        }
        let actual = sha256_file(&target)?;
        if actual != expected.to_ascii_lowercase() {
            return Err(anyhow!(
                "Checksum mismatch for runtime file '{}' (expected {}, got {})",
                rel,
                expected,
                actual
            ));
        }
    }
    Ok(Some(manifest.version))
}

/// Locate the native Node Runtime entry script and Node binary.
pub fn discover_runtime() -> Result<NativeRuntimeLayout> {
    let dir = runtime_dir();
    let entry = [dir.join("dist").join("server.js"), dir.join("server.js")]
        .into_iter()
        .find(|p| p.is_file())
        .ok_or_else(|| {
            anyhow!(
                "No native Node Runtime found at {}.\n\
                 Run 'knaix local install-runtime' to download and verify the native bundle \
                 (or set KNAIX_NATIVE_RUNTIME_DIR), or pass '--container', '--docker', or '--podman'.",
                dir.display()
            )
        })
        .coded(Code::Precondition)?;

    verify_manifest(&dir)?;

    let node_bin = resolve_node_binary(&dir)?;
    Ok(NativeRuntimeLayout {
        runtime_dir: dir,
        entry_script: entry,
        node_bin,
    })
}

fn resolve_node_binary(dir: &Path) -> Result<PathBuf> {
    if let Some(custom) = std::env::var_os("KNAIX_NODE_BIN") {
        if !custom.is_empty() {
            let p = PathBuf::from(custom);
            verify_node_binary(&p)?;
            return Ok(p);
        }
    }
    let bundled = dir
        .join("bin")
        .join(if cfg!(windows) { "node.exe" } else { "node" });
    if bundled.is_file() {
        verify_node_binary(&bundled)?;
        return Ok(bundled);
    }
    let system = PathBuf::from("node");
    verify_node_binary(&system)?;
    Ok(system)
}

fn verify_node_binary(bin: &Path) -> Result<()> {
    let out = Command::new(bin)
        .arg("--version")
        .output()
        .with_context(|| {
            format!(
                "Could not execute Node.js at '{}'. Install Node.js 20+ or pass --container (--docker / --podman) to use a container.",
                bin.display()
            )
        })
        .coded(Code::Precondition)?;
    if !out.status.success() {
        return Err(anyhow!(
            "Node.js at '{}' exited with status {}",
            bin.display(),
            out.status
        ))
        .coded(Code::Precondition);
    }
    let ver = String::from_utf8_lossy(&out.stdout);
    parse_node_major(&ver).coded(Code::Precondition)?;
    Ok(())
}

/// Build the strict allowlisted environment for the native Node Runtime process.
/// Sandbox mode preference for the native local runtime.
#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SandboxMode {
    /// Use the host OS sandbox (sandbox-exec / bwrap), or container mode inside pods/containers
    #[default]
    Auto,
    /// Require the host OS sandbox (fail closed if unavailable)
    Native,
    /// Rely on container/pod isolation (skip nested bwrap/sandbox-exec inside EKS/Docker)
    Container,
    /// Disable OS sandboxing explicitly
    None,
}

/// Detect whether the CLI is running inside a Linux/OCI container or Kubernetes pod.
pub fn running_in_container() -> bool {
    std::env::var_os("KUBERNETES_SERVICE_HOST").is_some()
        || Path::new("/.dockerenv").exists()
        || Path::new("/run/.containerenv").exists()
}

/// Validate a bind IP address passed to `--bind`.
pub fn validate_bind_host(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    let parsed: std::net::IpAddr = trimmed
        .parse()
        .map_err(|_| {
            anyhow!(
                "Invalid bind address '{raw}'. Pass an IP address such as 127.0.0.1 or 0.0.0.0."
            )
        })
        .coded(Code::Usage)?;
    Ok(parsed.to_string())
}

/// Build the allowlisted environment passed to the native Node Runtime process.
/// Deliberately drops ambient cloud credentials, SSH vars, and Knaix tokens.
#[cfg(test)]
pub fn build_native_env(
    port: u16,
    instance_id: &str,
    data_path: &Path,
    model_url: Option<&str>,
    model: Option<&str>,
    generation_timeout_ms: u64,
) -> Vec<(String, String)> {
    build_native_env_with_bind(
        port,
        "127.0.0.1",
        instance_id,
        data_path,
        model_url,
        model,
        generation_timeout_ms,
    )
}

/// Build the allowlisted environment with an explicit `BIND_HOST`.
pub fn build_native_env_with_bind(
    port: u16,
    bind_host: &str,
    instance_id: &str,
    data_path: &Path,
    model_url: Option<&str>,
    model: Option<&str>,
    generation_timeout_ms: u64,
) -> Vec<(String, String)> {
    let mut env = vec![
        ("NODE_ENV".into(), "production".into()),
        ("PORT".into(), port.to_string()),
        ("BIND_HOST".into(), bind_host.to_string()),
        ("A2A_AUTH_DISABLED".into(), "true".into()),
        ("KB_INSTANCE_ID".into(), instance_id.to_string()),
        ("DATA_DIR".into(), data_path.to_string_lossy().into_owned()),
        ("NODE_NAME".into(), "local".into()),
        ("TIER".into(), "Community".into()),
        (
            "GENERATION_TIMEOUT_MS".into(),
            generation_timeout_ms.to_string(),
        ),
        (
            "GENERATION_MAX_TOKENS".into(),
            crate::nodes::MAX_ANSWER_TOKENS.to_string(),
        ),
    ];

    for passthrough in [
        "PATH",
        "HOME",
        "TMPDIR",
        "LANG",
        "LC_ALL",
        "SYSTEMROOT",
        "TEMP",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
        "http_proxy",
        "https_proxy",
        "no_proxy",
    ] {
        if let Ok(val) = std::env::var(passthrough) {
            env.push((passthrough.into(), val));
        }
    }

    match model_url {
        Some(url) => {
            env.push(("LLAMA_SERVER_URL".into(), url.to_string()));
            if let Some(m) = model {
                env.push(("LLAMA_MODEL_ID".into(), m.to_string()));
            }
        }
        None => {
            env.push(("GENERATION_PROVIDER".into(), "mock".into()));
        }
    }

    env
}

/// Options for launching the native Node Runtime process.
pub struct NativeSpawnConfig<'a> {
    pub port: u16,
    pub bind_host: &'a str,
    pub instance_id: &'a str,
    pub data_path: &'a Path,
    pub model_url: Option<&'a str>,
    pub model: Option<&'a str>,
    pub generation_timeout_ms: u64,
    pub sandbox: SandboxMode,
    pub foreground: bool,
}

/// Spawn the native Node Runtime with explicit bind address, sandbox policy,
/// and foreground/detached stdio handling.
pub fn spawn_native_configured(
    layout: &NativeRuntimeLayout,
    cfg: &NativeSpawnConfig<'_>,
) -> Result<(std::process::Child, &'static str)> {
    let env = build_native_env_with_bind(
        cfg.port,
        cfg.bind_host,
        cfg.instance_id,
        cfg.data_path,
        cfg.model_url,
        cfg.model,
        cfg.generation_timeout_ms,
    );

    let allow_remote_model_outbound = cfg.model_url.is_some_and(|raw| {
        url::Url::parse(raw)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
            .is_some_and(|h| !matches!(h.as_str(), "localhost" | "127.0.0.1" | "[::1]" | "::1"))
    });

    let effective_sandbox = match cfg.sandbox {
        SandboxMode::Auto if running_in_container() => SandboxMode::Container,
        other => other,
    };

    let (program, args, child_env, sandbox_mode): (
        PathBuf,
        Vec<String>,
        Vec<(String, String)>,
        &'static str,
    ) = match effective_sandbox {
        SandboxMode::Container => (
            layout.node_bin.clone(),
            vec![layout.entry_script.to_string_lossy().into_owned()],
            env,
            "container",
        ),
        SandboxMode::None => (
            layout.node_bin.clone(),
            vec![layout.entry_script.to_string_lossy().into_owned()],
            env,
            "none",
        ),
        SandboxMode::Auto | SandboxMode::Native => {
            let sandbox_paths = crate::device::sandbox::NativeNodeSandboxPaths {
                node_bin: &layout.node_bin,
                entry_script: &layout.entry_script,
                runtime_dir: &layout.runtime_dir,
                data_dir: cfg.data_path,
                allow_remote_model_outbound,
            };
            let plan = crate::device::sandbox::choose_native_node_sandbox(&sandbox_paths, &env);
            if effective_sandbox == SandboxMode::Native && plan.mode == "direct" {
                return Err(anyhow!(
                    "Host OS sandbox (sandbox-exec / bwrap) is unavailable and --sandbox native requires it. \
                     Use --sandbox container inside Kubernetes/Docker or --sandbox none to opt out explicitly."
                ))
                .coded(Code::Precondition);
            }
            (plan.program, plan.args, plan.env, plan.mode)
        }
    };

    let mut cmd = Command::new(&program);
    cmd.args(&args)
        .current_dir(&layout.runtime_dir)
        .env_clear()
        .envs(child_env)
        .stdin(Stdio::null());

    if cfg.foreground {
        cmd.stdout(Stdio::inherit()).stderr(Stdio::inherit());
    } else {
        let log_file_path = log_path();
        if let Some(parent) = log_file_path.parent() {
            create_private_dir(parent)?;
        }
        let mut log_opts = OpenOptions::new();
        log_opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            log_opts.mode(0o600);
        }
        let stdout_file = log_opts
            .open(&log_file_path)
            .context("Could not open native runtime log file")?;
        let stderr_file = stdout_file.try_clone()?;
        cmd.stdout(Stdio::from(stdout_file))
            .stderr(Stdio::from(stderr_file));
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Detach into its own process group so the native daemon survives
            // invoking SSH sessions, CI steps, or subshells that reap their group.
            cmd.process_group(0);
        }
    }

    let child = cmd
        .spawn()
        .context("Failed to launch native Node Runtime process")?;
    Ok((child, sandbox_mode))
}

/// Whether a recorded native local node PID is still alive.
pub fn is_native_running(node: &LocalNode) -> bool {
    if node.engine != LocalEngine::Native {
        return false;
    }
    match node.pid {
        Some(pid) => crate::device::runner::alive(pid),
        None => false,
    }
}

/// Stop a running native local node process cleanly.
#[cfg(unix)]
pub fn stop_native_pid(pid: u32) -> bool {
    if !crate::device::runner::alive(pid) {
        return false;
    }
    if let Ok(raw) = libc::pid_t::try_from(pid) {
        if raw > 0 {
            unsafe {
                libc::kill(raw, libc::SIGTERM);
            }
            for _ in 0..40 {
                if !crate::device::runner::alive(pid) {
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            unsafe {
                libc::kill(raw, libc::SIGKILL);
            }
            return true;
        }
    }
    false
}

#[cfg(not(unix))]
pub fn stop_native_pid(_pid: u32) -> bool {
    false
}

/// Tail the last `lines` lines of `~/.knaix/local-native.log` without loading
/// arbitrarily large log files completely into memory.
pub fn read_native_logs(lines: usize) -> Result<Vec<String>> {
    use std::io::{Read, Seek, SeekFrom};

    const MAX_TAIL_BYTES: u64 = 1024 * 1024;
    let path = log_path();
    if !path.exists() {
        return Err(anyhow!(
            "No native local node logs found at {}. Start one with 'knaix local up'.",
            path.display()
        ))
        .coded(Code::Precondition);
    }
    let mut file = fs::File::open(&path).context("Could not read native runtime log file")?;
    let len = file.metadata()?.len();
    let start_pos = len.saturating_sub(MAX_TAIL_BYTES);
    file.seek(SeekFrom::Start(start_pos))?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    let content = String::from_utf8_lossy(&buf);
    let mut iter = content.lines();
    if start_pos > 0 {
        // Drop potentially partial first line when seeking mid-file.
        let _ = iter.next();
    }
    let all: Vec<String> = iter.map(str::to_string).collect();
    let start = all.len().saturating_sub(lines);
    Ok(all[start..].to_vec())
}

/// Delete the native local data directory and log file on `--purge`.
pub fn purge_native_data(node: Option<&LocalNode>) -> Result<()> {
    let target = match node.and_then(|n| n.data_dir.as_ref()) {
        Some(p) => PathBuf::from(p),
        None => knaix_root().join("data").join("local"),
    };
    if target.exists() {
        fs::remove_dir_all(&target).context("Could not delete native local store directory")?;
    }
    let log = log_path();
    if log.exists() {
        let _ = fs::remove_file(log);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_node_major_enforces_node_20_floor() {
        assert_eq!(parse_node_major("v20.19.0\n").unwrap(), 20);
        assert_eq!(parse_node_major("v22.4.1").unwrap(), 22);
        assert!(parse_node_major("v18.20.0").is_err());
        assert!(parse_node_major("not-a-version").is_err());
        assert!(parse_node_major("").is_err());
    }

    #[test]
    fn verify_manifest_accepts_valid_checksums_and_refuses_tampering_or_traversal() {
        let dir =
            std::env::temp_dir().join(format!("knaix-native-manifest-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("dist")).unwrap();
        fs::write(dir.join("dist/server.js"), b"console.log('ok');").unwrap();

        // No manifest -> dev checkout allowed.
        assert_eq!(verify_manifest(&dir).unwrap(), None);

        let sum = sha256_file(&dir.join("dist/server.js")).unwrap();
        let mut files = BTreeMap::new();
        files.insert("dist/server.js".into(), sum);
        let manifest = RuntimeManifest {
            version: "0.42.0".into(),
            files,
        };
        fs::write(
            dir.join("manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        assert_eq!(verify_manifest(&dir).unwrap().as_deref(), Some("0.42.0"));

        // Tampered file -> refused.
        fs::write(dir.join("dist/server.js"), b"tampered").unwrap();
        assert!(verify_manifest(&dir).is_err());

        // Missing file -> refused.
        fs::remove_file(dir.join("dist/server.js")).unwrap();
        assert!(verify_manifest(&dir).is_err());

        // Traversal path -> refused.
        let mut bad_files = BTreeMap::new();
        bad_files.insert("../escape.js".into(), "0".repeat(64));
        let bad = RuntimeManifest {
            version: "0.42.0".into(),
            files: bad_files,
        };
        fs::write(dir.join("manifest.json"), serde_json::to_vec(&bad).unwrap()).unwrap();
        assert!(verify_manifest(&dir).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_native_env_sets_loopback_bind_host_and_drops_unrelated_secrets() {
        let env = build_native_env(
            8080,
            "inst-1",
            Path::new("/tmp/data"),
            Some("http://127.0.0.1:11434/v1"),
            Some("qwen2.5:7b"),
            180_000,
        );
        let map: BTreeMap<String, String> = env.into_iter().collect();
        assert_eq!(map.get("BIND_HOST").map(String::as_str), Some("127.0.0.1"));
        assert_eq!(
            map.get("A2A_AUTH_DISABLED").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            map.get("LLAMA_SERVER_URL").map(String::as_str),
            Some("http://127.0.0.1:11434/v1")
        );
        assert_eq!(
            map.get("LLAMA_MODEL_ID").map(String::as_str),
            Some("qwen2.5:7b")
        );
        assert!(!map.contains_key("KNAIX_TOKEN"));
        assert!(!map.contains_key("AWS_SECRET_ACCESS_KEY"));

        let mock_env = build_native_env(8080, "inst-1", Path::new("/tmp/data"), None, None, 60_000);
        let mock_map: BTreeMap<String, String> = mock_env.into_iter().collect();
        assert_eq!(
            mock_map.get("GENERATION_PROVIDER").map(String::as_str),
            Some("mock")
        );
    }

    #[test]
    fn native_logs_purge_and_running_checks_behave_safely() {
        let _home = crate::config::ScratchHome::new();
        let data = data_dir().unwrap();
        assert!(data.is_dir());

        // Missing log file returns a helpful error.
        assert!(read_native_logs(10).is_err());
        let lp = log_path();
        fs::write(&lp, "line1\nline2\nline3\n").unwrap();
        assert_eq!(read_native_logs(2).unwrap(), vec!["line2", "line3"]);

        // Non-native node and missing/dead PIDs report not running.
        let mut node = LocalNode {
            port: 8080,
            instance_id: "inst-1".into(),
            image: "native".into(),
            engine: LocalEngine::Container,
            container_runtime: None,
            pid: Some(std::process::id()),
            data_dir: Some(data.display().to_string()),
            sandbox: Some("sandbox-exec".into()),
            bind_host: None,
            model_url: None,
            model: None,
            remote_id: None,
            relay_pid: None,
            generation_timeout_secs: None,
            api_keys: Vec::new(),
        };
        assert!(!is_native_running(&node));
        node.engine = LocalEngine::Native;
        #[cfg(unix)]
        assert!(is_native_running(&node));
        node.pid = None;
        assert!(!is_native_running(&node));
        assert!(!stop_native_pid(999_999_999));

        // Purge removes both data_dir and log file cleanly.
        purge_native_data(Some(&node)).unwrap();
        assert!(!data.exists());
        assert!(!lp.exists());
        purge_native_data(None).unwrap();

        // verify_manifest catches invalid JSON, missing file, and checksum mismatch.
        let bad_dir = _home.0.join("bad-manifest");
        fs::create_dir_all(&bad_dir).unwrap();
        fs::write(bad_dir.join("manifest.json"), "{bad json").unwrap();
        assert!(verify_manifest(&bad_dir).is_err());

        assert_eq!(validate_bind_host(" 127.0.0.1 ").unwrap(), "127.0.0.1");
        assert_eq!(validate_bind_host("0.0.0.0").unwrap(), "0.0.0.0");
        assert!(validate_bind_host("not-an-ip").is_err());
        let _ = running_in_container();
    }
}
