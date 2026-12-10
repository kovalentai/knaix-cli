use super::*;

// Connecting a local node to the account. The node stays offline; the logged-in
// CLI relays its metrics and logs to the control plane, so it shows up in the
// dashboard next to hosted nodes.

/// Register the local node with the account and stream its telemetry until
/// interrupted. `--daemon` keeps relaying in the background instead.
pub async fn connect(daemon: bool, worker: bool) -> Result<()> {
    // The detached worker relays an already-registered node and nothing else.
    if worker {
        let node = load().ok_or_else(|| anyhow!("No local node to relay."))?;
        let client_id = node
            .remote_id
            .clone()
            .ok_or_else(|| anyhow!("Local node is not connected."))?;
        let ctx = crate::nodes::KnaixContext::new("text".to_string());
        return relay_loop(&ctx, &node, &client_id, RELAY_EVERY, std::future::pending()).await;
    }

    let node = load()
        .ok_or_else(|| anyhow!("No local node. Start one with 'knaix local up'."))
        .coded(Code::Precondition)?;
    let running = match node.engine {
        LocalEngine::Native => native::is_native_running(&node),
        LocalEngine::Container => {
            let rt = node
                .container_runtime
                .unwrap_or_else(active_container_runtime);
            runtime_available(rt)?;
            container_state_with(rt).as_deref() == Some("running")
        }
    };
    if !running {
        return Err(anyhow!(
            "The local node is not running. Start it with 'knaix local up'."
        ));
    }

    let ctx = crate::nodes::KnaixContext::new("text".to_string());
    ctx.get_token()
        .context("Connecting a local node needs an account. Run 'knaix login' first.")?;

    let client_id = register(&ctx, &node).await?;
    let mut saved = node.clone();
    saved.remote_id = Some(client_id.clone());
    save(&saved)?;

    println!(
        "{} Connected {} to your account; it will appear in your dashboard.",
        "✓".green(),
        LOCAL_NODE_ID.cyan()
    );

    if daemon {
        // Replace any previous relay so a second one is never left running.
        if let Some(old) = saved.relay_pid {
            let _ = Command::new("kill").arg(old.to_string()).status();
        }
        let pid = spawn_relay_worker()?;
        saved.relay_pid = Some(pid);
        save(&saved)?;
        println!(
            "  Relaying metrics and logs in the background (pid {}). {} stops it.",
            pid,
            crate::brand::cmd("local disconnect")
        );
        return Ok(());
    }

    println!("  Relaying metrics and logs. Press Ctrl-C to stop; the node stays connected.");
    relay_loop(
        &ctx,
        &saved,
        &client_id,
        RELAY_EVERY,
        crate::pool::shutdown_signal(),
    )
    .await
}

/// Stop relaying and mark the node offline in the account. The node keeps running.
pub async fn disconnect() -> Result<()> {
    disconnect_inner(false).await
}

/// Best-effort silent disconnect used during `knaix logout` so stdout (especially
/// `-o json`) is never polluted with local-node status lines.
pub async fn disconnect_quiet() -> Result<()> {
    disconnect_inner(true).await
}

async fn disconnect_inner(quiet: bool) -> Result<()> {
    let node = match load() {
        Some(n) => n,
        None => {
            if !quiet {
                println!("{} No local node on this machine.", "Info:".blue());
            }
            return Ok(());
        }
    };

    if quiet && node.relay_pid.is_none() && node.remote_id.is_none() {
        return Ok(());
    }

    if let Some(pid) = node.relay_pid {
        let _ = Command::new("kill").arg(pid.to_string()).status();
    }

    if let Some(client_id) = node.remote_id.as_deref() {
        let ctx = crate::nodes::KnaixContext::new("text".to_string());
        if let Ok(token) = ctx.get_token() {
            let url = format!(
                "{}/api/instances/{}/disconnect",
                ctx.config.api_url, client_id
            );
            let _ = ctx.client.post(&url).bearer_auth(token).send().await;
        }
    }

    let mut cleared = node;
    cleared.remote_id = None;
    cleared.relay_pid = None;
    let _ = save(&cleared);
    if !quiet {
        println!("{} Local node disconnected from your account.", "✓".green());
    }
    Ok(())
}

/// After login, register a running local node and push one snapshot so it shows
/// up right away. Best-effort and quiet: does nothing if nothing is running.
pub async fn connect_snapshot() {
    let ctx = crate::nodes::KnaixContext::new("text".to_string());
    // Bounded so a slow or unreachable control plane never holds up login.
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(8),
        connect_snapshot_inner(&ctx),
    )
    .await;
}

pub(super) async fn connect_snapshot_inner(ctx: &crate::nodes::KnaixContext) {
    let node = match load() {
        Some(n) => n,
        None => return,
    };
    let running = match node.engine {
        LocalEngine::Native => native::is_native_running(&node),
        LocalEngine::Container => {
            let rt = node
                .container_runtime
                .unwrap_or_else(active_container_runtime);
            runtime_available(rt).is_ok() && container_state_with(rt).as_deref() == Some("running")
        }
    };
    if !running {
        return;
    }
    // Signed out, `register` refuses before it sends anything.
    let client_id = match register(ctx, &node).await {
        Ok(c) => c,
        Err(_) => return,
    };
    let mut saved = node.clone();
    saved.remote_id = Some(client_id.clone());
    let _ = save(&saved);
    let sample = gather_sample(ctx, &node).await;
    let logs = recent_log_lines(30);
    let _ = push_telemetry(ctx, &client_id, sample, logs).await;
    println!(
        "  Your local node is now connected; see it in the dashboard. {} streams live telemetry.",
        crate::brand::cmd("local connect")
    );
}

pub(super) async fn register(ctx: &crate::nodes::KnaixContext, node: &LocalNode) -> Result<String> {
    let token = ctx.get_token()?;
    let url = format!("{}/api/instances/local/connect", ctx.config.api_url);
    let resp = ctx
        .client
        .post(&url)
        .bearer_auth(token)
        .json(&serde_json::json!({
            "localInstanceId": node.instance_id,
            "name": hostname_label(),
            "port": node.port,
            "model": node.model,
        }))
        .send()
        .await
        .context("Could not reach the control plane to register the node.")?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(anyhow!("Register failed ({}): {}", status, body));
    }
    let body: serde_json::Value = resp.json().await?;
    body["data"]["clientId"]
        .as_str()
        .map(|s| s.to_string())
        .ok_or_else(|| anyhow!("The control plane did not return a node id."))
}

pub(super) async fn push_telemetry(
    ctx: &crate::nodes::KnaixContext,
    client_id: &str,
    metrics: serde_json::Value,
    logs: Vec<String>,
) -> Result<()> {
    let token = ctx.get_token()?;
    let url = format!(
        "{}/api/instances/{}/telemetry",
        ctx.config.api_url, client_id
    );
    let resp = ctx
        .client
        .post(&url)
        .bearer_auth(token)
        .json(&serde_json::json!({ "metrics": metrics, "logs": logs }))
        .send()
        .await?;
    if !resp.status().is_success() {
        return Err(anyhow!("Telemetry push was refused ({}).", resp.status()));
    }
    Ok(())
}

/// How often the relay sends a sample.
pub(super) const RELAY_EVERY: Duration = Duration::from_secs(15);

/// Send a sample and the new log lines every `every`, until `stop` ends. The
/// commands pass a `stop` that never does: they relay until killed.
pub(super) async fn relay_loop(
    ctx: &crate::nodes::KnaixContext,
    node: &LocalNode,
    client_id: &str,
    every: Duration,
    stop: impl std::future::Future<Output = ()>,
) -> Result<()> {
    tokio::pin!(stop);
    let mut since: Option<u64> = None;
    loop {
        let sample = gather_sample(ctx, node).await;
        let logs = new_log_lines(node, &mut since);
        if let Err(e) = push_telemetry(ctx, client_id, sample, logs).await {
            eprintln!("{} {}", "Warning:".yellow(), e);
        }
        tokio::select! {
            _ = &mut stop => return Ok(()),
            _ = tokio::time::sleep(every) => {}
        }
    }
}

/// Local node log lines written since the last call, so the same lines are not
/// relayed over and over. Seeds with a recent tail on the first call.
pub(super) fn new_log_lines(node: &LocalNode, since: &mut Option<u64>) -> Vec<String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if node.engine == LocalEngine::Native {
        use std::io::{Read, Seek, SeekFrom};
        let path = native::log_path();
        let Ok(mut file) = std::fs::File::open(&path) else {
            return Vec::new();
        };
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        let lines = match *since {
            None => native::read_native_logs(30).unwrap_or_default(),
            Some(prev_offset) => {
                // When the log was truncated/rotated, start from 0; otherwise read newly appended bytes.
                let start = if len < prev_offset { 0 } else { prev_offset };
                if start >= len {
                    Vec::new()
                } else {
                    let mut buf = Vec::new();
                    if file.seek(SeekFrom::Start(start)).is_ok()
                        && file.read_to_end(&mut buf).is_ok()
                    {
                        String::from_utf8_lossy(&buf)
                            .lines()
                            .map(str::to_string)
                            .collect()
                    } else {
                        Vec::new()
                    }
                }
            }
        };
        *since = Some(len);
        return lines;
    }
    let out = match *since {
        None => docker(&["logs", "--tail", "30", CONTAINER]),
        Some(ts) => docker(&["logs", "--since", &ts.to_string(), CONTAINER]),
    };
    *since = Some(now);
    out.map(|o| o.lines().map(|l| l.to_string()).collect())
        .unwrap_or_default()
}

/// One health + resource sample, shaped for the control plane's telemetry route.
pub(super) async fn gather_sample(
    ctx: &crate::nodes::KnaixContext,
    node: &LocalNode,
) -> serde_json::Value {
    let url = format!("{}/health", node.base_url());
    let started = std::time::Instant::now();
    let healthy = matches!(ctx.client.get(&url).send().await, Ok(r) if r.status().is_success());
    let latency_ms = started.elapsed().as_millis() as u64;
    let (cpu, mem, mem_used) = if node.engine == LocalEngine::Native {
        (None, None, None)
    } else {
        docker_stats()
    };
    serde_json::json!({
        "healthy": healthy,
        "latencyMs": latency_ms,
        "cpuPct": cpu,
        "memPct": mem,
        "memUsedBytes": mem_used,
    })
}

/// CPU %, memory %, and memory bytes from `docker stats`. None where unavailable.
pub(super) fn docker_stats() -> (Option<f64>, Option<f64>, Option<u64>) {
    match docker(&[
        "stats",
        "--no-stream",
        "--format",
        "{{.CPUPerc}}\t{{.MemPerc}}\t{{.MemUsage}}",
        CONTAINER,
    ]) {
        Ok(out) => parse_stats_line(&out),
        Err(_) => (None, None, None),
    }
}

/// Parse a `docker stats` line "cpu%\tmem%\tused / total" into (cpu, mem, bytes).
pub(super) fn parse_stats_line(out: &str) -> (Option<f64>, Option<f64>, Option<u64>) {
    let parts: Vec<&str> = out.split('\t').collect();
    let pct = |s: &&str| s.trim().trim_end_matches('%').parse::<f64>().ok();
    let cpu = parts.first().and_then(pct);
    let mem = parts.get(1).and_then(pct);
    let mem_used = parts
        .get(2)
        .and_then(|s| s.split('/').next())
        .and_then(|s| parse_size(s.trim()));
    (cpu, mem, mem_used)
}

/// Parse a docker size like "104.9MiB" or "1.5GB" into bytes.
pub(super) fn parse_size(s: &str) -> Option<u64> {
    let idx = s.find(|c: char| c.is_alphabetic())?;
    let (num, unit) = s.split_at(idx);
    let n: f64 = num.trim().parse().ok()?;
    let mult = match unit.trim() {
        "B" => 1.0,
        "KiB" | "kB" | "KB" => 1024.0,
        "MiB" | "MB" => 1024.0 * 1024.0,
        "GiB" | "GB" => 1024.0 * 1024.0 * 1024.0,
        "TiB" | "TB" => 1024.0f64.powi(4),
        _ => return None,
    };
    Some((n * mult) as u64)
}

/// Recent local node log lines, for a diagnostic report.
///
/// Bounded like the other probes: a wedged daemon must not hang the command
/// that is trying to describe the wedged daemon.
pub fn recent_container_logs(n: usize) -> Vec<String> {
    if load().is_some_and(|node| node.engine == LocalEngine::Native) {
        return native::read_native_logs(n).unwrap_or_default();
    }
    match docker_probe(&["logs", "--tail", &n.to_string(), CONTAINER], PROBE_WAIT) {
        Probe::Answered(out) => out.lines().map(|l| l.to_string()).collect(),
        _ => Vec::new(),
    }
}

pub(super) fn recent_log_lines(n: usize) -> Vec<String> {
    if load().is_some_and(|node| node.engine == LocalEngine::Native) {
        return native::read_native_logs(n).unwrap_or_default();
    }
    docker(&["logs", "--tail", &n.to_string(), CONTAINER])
        .map(|out| out.lines().map(|l| l.to_string()).collect())
        .unwrap_or_default()
}

pub(super) fn hostname_label() -> String {
    let name = Command::new("hostname")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());
    match name {
        Some(h) => format!("Local node ({})", h),
        None => "Local node".to_string(),
    }
}

/// Re-exec this binary as a detached relay worker and return its pid.
#[cfg(unix)]
pub(super) fn spawn_relay_worker() -> Result<u32> {
    use std::os::unix::process::CommandExt;
    let exe = std::env::current_exe()
        .context("Could not find the knaix binary to relay in the background.")?;
    let child = Command::new(exe)
        .args(["local", "connect", "--worker"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
        .context("Could not start the background relay.")?;
    Ok(child.id())
}

#[cfg(not(unix))]
pub(super) fn spawn_relay_worker() -> Result<u32> {
    Err(anyhow!("--daemon is only supported on macOS and Linux."))
}
