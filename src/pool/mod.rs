//! Account-free LAN compute pooling (`knaix pool`, ADR 0016).
//!
//! Lets users pool multiple Macs, laptops, and Linux GPU workstations on their
//! own private LAN with zero cloud account, backed by the same sandboxed
//! loopback `rpc-server` and Ed25519-ticketed `KVRPC/1` gateway from ADR 0013.

pub mod bench;
pub mod coordinator;
pub mod crypto;
pub mod forward;
pub mod net;
pub mod planner;
pub mod state;
pub mod worker;

use crate::device::hardware::{self, Backend};
use crate::device::llama;
use crate::device::ticket::PinnedKey;
use crate::exit::{Code, WithCode};
use crate::nodes::KnaixContext;
use crate::pool::coordinator::{build_router, EnrollResponse, SharedCoordinator};
use crate::pool::crypto::{
    hmac_sign, normalize_pairing_code, random_pairing_code, random_token, CoordinatorKey,
    PairingToken, TicketInput, DEFAULT_PAIRING_TTL_SECS, DEFAULT_TICKET_TTL_SECS,
};
use crate::pool::forward::{ping_worker, spawn_forwarder, ForwardTarget};
use crate::pool::net::{
    detect_lan_ip, detect_lan_ip_for_peer, is_allowed_lan_ip, parse_lan_endpoint,
};
use crate::pool::planner::{
    is_online, lookup_catalog_model, plan_pool, recommend_models, ModelSpec, GIB, WIFI_WARN_RTT_MS,
};
use crate::pool::state::{
    load_coordinator, load_coordinator_key, load_coordinator_pid, load_worker, load_worker_pid,
    now_unix, remove_coordinator, remove_coordinator_pid, remove_worker, remove_worker_pid,
    save_coordinator, save_coordinator_key, save_coordinator_pid, save_worker, save_worker_pid,
    worker_log_path, CoordinatorState, PairingWindow, WorkerState,
};
use anyhow::{anyhow, Context, Result};
use clap::Subcommand;
use colored::*;
use comfy_table::{presets::UTF8_FULL_CONDENSED, Table};
use serde_json::json;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;

pub const DEFAULT_COORDINATOR_PORT: u16 = 50055;
pub const DEFAULT_WORKER_GATEWAY_PORT: u16 = 50052;

#[derive(Subcommand, Debug)]
pub enum PoolAction {
    /// Initialize a local LAN compute pool coordinator on this machine
    Init {
        /// Human-friendly name for this pool
        #[clap(long, default_value = "local-pool")]
        name: String,

        /// Private LAN IP to bind the coordinator listener on (auto-detected when omitted)
        #[clap(long)]
        bind: Option<String>,

        /// Coordinator enrollment and heartbeat port
        #[clap(long, default_value_t = DEFAULT_COORDINATOR_PORT)]
        port: u16,

        /// Pairing token lifetime in seconds
        #[clap(long, default_value_t = DEFAULT_PAIRING_TTL_SECS)]
        ttl: i64,

        /// Stay in the foreground serving LAN enrollment and heartbeats
        #[clap(long, conflicts_with = "daemon")]
        serve: bool,

        /// Run the coordinator listener in the background (stop with 'knaix pool stop')
        #[clap(long, conflicts_with = "serve")]
        daemon: bool,

        /// Internal flag for the detached background coordinator process
        #[clap(long, hide = true)]
        daemon_worker: bool,
    },

    /// Stop a background pool coordinator (or worker with --worker)
    Stop {
        /// Stop the background LAN worker started with 'knaix pool worker --daemon'
        #[clap(long)]
        worker: bool,
    },

    /// Mint a fresh pairing token for joining LAN machines, or revoke the active one
    Pair {
        /// Pairing token lifetime in seconds
        #[clap(long, default_value_t = DEFAULT_PAIRING_TTL_SECS)]
        ttl: i64,

        /// Close the active pairing window so no new workers can enroll
        #[clap(long)]
        revoke: bool,
    },

    /// Join an existing local LAN pool using a pairing code, token, or --self on the coordinator
    Join {
        /// Coordinator LAN address (with --code) or full 'knaix-pair-1:...' token
        token: Option<String>,

        /// Short pairing code (XXXX-XXXX) printed by 'knaix pool init' or 'knaix pool pair'
        #[clap(long, conflicts_with = "join_self")]
        code: Option<String>,

        /// Enroll this coordinator machine itself as a worker in its own pool
        #[clap(long = "self", conflicts_with = "token")]
        join_self: bool,

        /// Friendly name for this worker machine
        #[clap(long)]
        name: Option<String>,

        /// Port for this machine's KVRPC/1 gateway
        #[clap(long, default_value_t = DEFAULT_WORKER_GATEWAY_PORT)]
        port: u16,

        /// Optional cap on accelerator memory offered (e.g. '24GiB')
        #[clap(long)]
        max_memory: Option<String>,

        /// Override detected compute backend (metal, cuda, rocm, vulkan, or cpu to offer system RAM)
        #[clap(long)]
        backend: Option<String>,
    },

    /// Run the LAN worker KVRPC/1 gateway and 15s heartbeat loop
    Worker {
        /// Private LAN IP to bind the KVRPC/1 gateway on (auto-detected when omitted)
        #[clap(long)]
        bind: Option<String>,

        /// Optional loopback rpc-server port to forward verified KVRPC/1 tunnels to
        #[clap(long)]
        rpc_port: Option<u16>,

        /// Run the worker in the background (stop with 'knaix pool stop --worker')
        #[clap(long)]
        daemon: bool,

        /// Internal flag for the detached background worker process
        #[clap(long, hide = true)]
        daemon_worker: bool,
    },

    /// List machines enrolled in this local LAN pool
    #[clap(alias = "list")]
    Ls,

    /// Show coordinator and worker status, key fingerprint, and combined memory
    Status,

    /// Recommend open-weight models that fit across the pool's combined memory
    Models,

    /// Measure KVRPC/1 round-trip latency to every enrolled worker and record RTTs
    Ping,

    /// Compute a placement plan and --tensor-split for a model across enrolled workers
    Plan {
        /// Model name or catalog id
        #[clap(short = 'm', long, default_value = "llama-3.3-70b-q4")]
        model: String,

        /// Model weight size in GiB (auto-resolved for catalog IDs when omitted)
        #[clap(long)]
        weights_gib: Option<f64>,

        /// Context window in tokens (defaults to catalog value or 8192)
        #[clap(long = "ctx-size", alias = "context-length")]
        ctx_size: Option<u64>,

        /// Maximum allowed worker RTT in milliseconds (defaults to 25.0 ms)
        #[clap(long = "max-rtt-ms")]
        max_rtt_ms: Option<f64>,

        /// Open live loopback KVRPC/1 forwarders for each chosen worker (Ctrl+C to stop)
        #[clap(long)]
        bridge: bool,
    },

    /// Print the steps to graduate this local LAN pool to a Kovalent Tailscale pool
    Promote,

    /// Leave the local LAN pool (or remove coordinator state with --coordinator)
    Leave {
        /// Remove the local coordinator state instead of worker enrollment
        #[clap(long)]
        coordinator: bool,
    },
}

pub async fn dispatch(ctx: &KnaixContext, action: PoolAction) -> Result<()> {
    let as_json = ctx.output_format == "json";
    match action {
        PoolAction::Init {
            name,
            bind,
            port,
            ttl,
            serve,
            daemon,
            daemon_worker,
        } => {
            if daemon_worker {
                cmd_serve_existing().await
            } else {
                cmd_init(&name, bind.as_deref(), port, ttl, serve, daemon, as_json).await
            }
        }
        PoolAction::Stop { worker } => {
            if worker {
                cmd_stop_worker(as_json)
            } else {
                cmd_stop(as_json)
            }
        }
        PoolAction::Pair { ttl, revoke } => cmd_pair(ttl, revoke, as_json),
        PoolAction::Join {
            token,
            code,
            join_self,
            name,
            port,
            max_memory,
            backend,
        } => {
            cmd_join(
                token.as_deref(),
                code.as_deref(),
                join_self,
                name.as_deref(),
                port,
                max_memory.as_deref(),
                backend.as_deref(),
                as_json,
            )
            .await
        }
        PoolAction::Worker {
            bind,
            rpc_port,
            daemon,
            daemon_worker,
        } => {
            if daemon_worker {
                worker::run_worker(bind.as_deref(), rpc_port, false).await
            } else if daemon {
                cmd_worker_daemon(bind.as_deref(), rpc_port, as_json).await
            } else {
                worker::run_worker(bind.as_deref(), rpc_port, as_json).await
            }
        }
        PoolAction::Ls => cmd_ls(as_json),
        PoolAction::Status => cmd_status(as_json),
        PoolAction::Models => cmd_models(as_json),
        PoolAction::Ping => cmd_ping(as_json).await,
        PoolAction::Plan {
            model,
            weights_gib,
            ctx_size,
            max_rtt_ms,
            bridge,
        } => cmd_plan(&model, weights_gib, ctx_size, max_rtt_ms, bridge, as_json).await,
        PoolAction::Promote => cmd_promote(ctx, as_json),
        PoolAction::Leave { coordinator } => cmd_leave(coordinator, as_json).await,
    }
}

fn resolve_bind_ip(bind: Option<&str>) -> Result<IpAddr> {
    match bind {
        Some(raw) => {
            let ip: IpAddr = raw
                .trim()
                .parse()
                .map_err(|_| anyhow!("Bind address '{}' must be an IPv4 or IPv6 address", raw))?;
            if !is_allowed_lan_ip(ip) {
                return Err(anyhow!(
                    "Bind address '{}' is outside private LAN / Tailscale / loopback ranges and was refused",
                    ip
                ));
            }
            Ok(ip)
        }
        None => Ok(detect_lan_ip()),
    }
}

fn short_coord_display(listen_addr: &str) -> String {
    if let Ok(sock) = listen_addr.parse::<SocketAddr>() {
        if sock.port() == DEFAULT_COORDINATOR_PORT {
            return sock.ip().to_string();
        }
    }
    listen_addr.to_string()
}

fn normalize_coord_addr(raw: &str) -> Result<String> {
    let trimmed = raw
        .trim()
        .strip_prefix("http://")
        .or_else(|| raw.trim().strip_prefix("https://"))
        .unwrap_or(raw.trim())
        .trim_end_matches('/');
    let candidate = if let Ok(ip) = trimmed.parse::<IpAddr>() {
        SocketAddr::new(ip, DEFAULT_COORDINATOR_PORT).to_string()
    } else {
        trimmed.to_string()
    };
    let sock = parse_lan_endpoint(&candidate)?;
    Ok(sock.to_string())
}

fn make_pairing_token(
    state: &CoordinatorState,
    ttl_secs: i64,
    now: u64,
) -> Result<(PairingWindow, String)> {
    if ttl_secs <= 0 || ttl_secs > 86_400 {
        return Err(anyhow!("Pairing TTL must be between 1 and 86400 seconds"));
    }
    let secret = random_token("")?;
    let code = random_pairing_code()?;
    let exp = now as i64 + ttl_secs;
    let tok = PairingToken {
        v: 1,
        coord: state.listen_addr.clone(),
        key_id: state.key_id.clone(),
        pub_pem: state.public_pem.clone(),
        secret: secret.clone(),
        exp,
    };
    let encoded = tok.encode()?;
    Ok((
        PairingWindow {
            secret,
            code: Some(code),
            exp,
        },
        encoded,
    ))
}

pub async fn cmd_init(
    name: &str,
    bind: Option<&str>,
    port: u16,
    ttl_secs: i64,
    serve: bool,
    daemon: bool,
    as_json: bool,
) -> Result<()> {
    let trimmed_name = name.trim();
    if trimmed_name.is_empty() {
        return Err(anyhow!("Pool name cannot be blank"));
    }
    if port == 0 {
        return Err(anyhow!("Coordinator port must be non-zero"));
    }

    let ip = resolve_bind_ip(bind)?;
    let listen_addr = SocketAddr::new(ip, port).to_string();
    let now = now_unix();

    let (key, mut state) = match load_coordinator()? {
        Some(existing) => {
            let der = load_coordinator_key()?;
            let key = CoordinatorKey::from_pkcs8(&der)?;
            let mut updated = existing;
            updated.name = trimmed_name.to_string();
            updated.listen_addr = listen_addr;
            (key, updated)
        }
        None => {
            let (key, der) = CoordinatorKey::generate()?;
            save_coordinator_key(&der)?;
            let pool_id = random_token("pool-")?[..21].to_string();
            let fresh = CoordinatorState {
                pool_id,
                name: trimmed_name.to_string(),
                listen_addr,
                key_id: key.key_id().to_string(),
                public_pem: key.public_pem().to_string(),
                coord_build: llama::BUILD.to_string(),
                plan_version: 1,
                pairing: None,
                devices: Vec::new(),
                daemon_pid: None,
                created_at: now,
            };
            (key, fresh)
        }
    };

    let (window, encoded) = make_pairing_token(&state, ttl_secs, now)?;
    state.pairing = Some(window.clone());

    let mut spawned_pid: Option<u32> = None;
    if daemon {
        if let Some(old_pid) = load_coordinator_pid()?.or(state.daemon_pid) {
            stop_pid(old_pid);
        }
        // Persist pairing token and listen_addr first so the detached child loads
        // the exact state without rotating the token printed to the caller.
        save_coordinator(&state)?;
        let pid = spawn_coordinator_daemon(&state.listen_addr).await?;
        save_coordinator_pid(pid)?;
        state.daemon_pid = Some(pid);
        spawned_pid = Some(pid);
    }

    save_coordinator(&state)?;

    let short_coord = short_coord_display(&state.listen_addr);
    let pairing_code = window.code.as_deref().unwrap_or("");
    let short_join_cmd = format!("knaix pool join {short_coord} --code {pairing_code}");

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "pool_id": state.pool_id,
                "name": state.name,
                "listen_addr": state.listen_addr,
                "key_id": key.key_id(),
                "coord_build": state.coord_build,
                "pairing_code": window.code,
                "pairing_token": encoded,
                "pairing_expires_at": window.exp,
                "daemon_pid": spawned_pid,
                "short_join_command": short_join_cmd,
                "join_command": format!("knaix pool join {encoded}"),
            }))?
        );
    } else {
        println!("{} {}", "Local LAN pool ready:".green().bold(), state.name);
        println!("  Pool ID:      {}", state.pool_id);
        println!("  Coordinator:  {}", state.listen_addr);
        println!("  Key ID:       {}", key.key_id());
        println!("  llama.cpp:    {}", state.coord_build);
        println!("  Pairing TTL:  {}s", ttl_secs);
        if let Some(pid) = spawned_pid {
            println!(
                "  Background:   running (pid {}); stop with {}",
                pid,
                "knaix pool stop".cyan()
            );
        }
        println!();
        println!("Join from another machine on the same LAN (short code):");
        println!("  {}", short_join_cmd.cyan());
        println!();
        println!("Or copy-paste the full pinned token:");
        println!("  {}", format!("knaix pool join {encoded}").dimmed());
        println!();
        println!(
            "To also contribute this machine's memory to the pool, run {} then {}.",
            "knaix pool join --self".cyan(),
            "knaix pool worker".cyan()
        );
        if !serve && !daemon {
            println!();
            println!(
                "Start the listener in the background with {} (or foreground with {}).",
                "knaix pool init --daemon".cyan(),
                "knaix pool init --serve".cyan()
            );
        }
    }

    if serve {
        let bind_addr = parse_lan_endpoint(&state.listen_addr)?;
        let listener = TcpListener::bind(bind_addr)
            .await
            .with_context(|| format!("Could not bind coordinator listener on {bind_addr}"))?;
        let shared = SharedCoordinator::new(state, true);
        let router = build_router(shared);
        if !as_json {
            eprintln!("Coordinator listening on http://{bind_addr} (Ctrl+C to stop)...");
        }
        axum::serve(listener, router)
            .with_graceful_shutdown(shutdown_signal())
            .await
            .context("Coordinator server exited with error")?;
    }

    Ok(())
}

/// Resolves on either SIGINT (`Ctrl+C`) or Unix SIGTERM so systemd, Kubernetes,
/// and `knaix pool stop` shut down the coordinator and worker cleanly.
pub(crate) async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn cmd_serve_existing() -> Result<()> {
    cmd_serve_existing_until(shutdown_signal()).await
}

async fn cmd_serve_existing_until(
    stop: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let state = load_coordinator()?
        .context("No local LAN pool initialized on this machine. Run 'knaix pool init' first.")
        .coded(Code::Precondition)?;
    let bind_addr = parse_lan_endpoint(&state.listen_addr).coded(Code::Usage)?;
    let listener = TcpListener::bind(bind_addr)
        .await
        .context("Could not bind coordinator listener")?;
    let shared = SharedCoordinator::new(state, true);
    let router = build_router(shared);
    axum::serve(listener, router)
        .with_graceful_shutdown(stop)
        .await
        .context("Coordinator server exited with an error")
}

async fn spawn_coordinator_daemon(listen_addr: &str) -> Result<u32> {
    let exe = std::env::current_exe().context("Could not locate knaix binary")?;
    let log_path = crate::pool::state::coordinator_log_path()?;
    let mut log_opts = std::fs::OpenOptions::new();
    log_opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        log_opts.mode(0o600);
    }
    let log_file = log_opts
        .open(&log_path)
        .context("Could not open coordinator log file")?;
    let stderr_file = log_file.try_clone()?;

    let mut cmd = std::process::Command::new(exe);
    cmd.args(["pool", "init", "--daemon-worker"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(log_file))
        .stderr(std::process::Stdio::from(stderr_file));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd
        .spawn()
        .context("Failed to launch background pool coordinator")?;
    let pid = child.id();

    // Wait briefly until the listener accepts `/health` so callers can enroll
    // immediately and bind failures surface cleanly instead of failing later.
    let health_url = format!("http://{listen_addr}/health");
    if let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_millis(250))
        .build()
    {
        for _ in 0..30 {
            if let Ok(Some(status)) = child.try_wait() {
                return Err(anyhow!(
                    "Background pool coordinator exited immediately ({status}); check {}",
                    log_path.display()
                ))
                .coded(Code::Precondition);
            }
            if matches!(client.get(&health_url).send().await, Ok(r) if r.status().is_success()) {
                return Ok(pid);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    Ok(pid)
}

#[cfg(unix)]
fn stop_pid(pid: u32) -> bool {
    if !crate::device::runner::alive(pid) {
        return false;
    }
    if let Ok(raw) = libc::pid_t::try_from(pid) {
        if raw > 0 {
            unsafe {
                libc::kill(raw, libc::SIGTERM);
            }
            return true;
        }
    }
    false
}

#[cfg(not(unix))]
fn stop_pid(pid: u32) -> bool {
    std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/F"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub fn cmd_stop(as_json: bool) -> Result<()> {
    let mut state = load_coordinator()?
        .context("No local LAN pool initialized on this machine. Run 'knaix pool init' first.")
        .coded(Code::Precondition)?;
    let pid_from_file = load_coordinator_pid()?;
    let stopped_pid = pid_from_file.or(state.daemon_pid.take());
    state.daemon_pid = None;
    let was_running = stopped_pid.is_some_and(stop_pid);
    let _ = remove_coordinator_pid();
    save_coordinator(&state)?;

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "stopped": was_running,
                "pid": stopped_pid,
            }))?
        );
    } else if was_running {
        println!(
            "{} Stopped background pool coordinator (pid {}).",
            "✓".green(),
            stopped_pid.unwrap_or(0)
        );
    } else {
        println!(
            "{} No background pool coordinator is running.",
            "Info:".blue()
        );
    }
    Ok(())
}

async fn cmd_worker_daemon(bind: Option<&str>, rpc_port: Option<u16>, as_json: bool) -> Result<()> {
    let _worker = load_worker()?
        .ok_or_else(|| {
            anyhow!(
                "This machine is not enrolled in a local LAN pool. Run 'knaix pool join <token>' first."
            )
        })
        .coded(Code::Precondition)?;

    if let Some(old_pid) = load_worker_pid()? {
        stop_pid(old_pid);
    }

    let (pid, log_path) = spawn_worker_daemon(bind, rpc_port).await?;
    save_worker_pid(pid)?;

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "daemon_pid": pid,
                "log_path": log_path.display().to_string(),
                "stop_command": "knaix pool stop --worker",
            }))?
        );
    } else {
        println!(
            "  Background:   running (pid {}); stop with {}",
            pid,
            "knaix pool stop --worker".cyan()
        );
        println!(
            "  Logs:         {}",
            format!("tail -f {}", log_path.display()).dimmed()
        );
    }
    Ok(())
}

async fn spawn_worker_daemon(
    bind: Option<&str>,
    rpc_port: Option<u16>,
) -> Result<(u32, std::path::PathBuf)> {
    let exe = std::env::current_exe().context("Could not locate knaix binary")?;
    let log_path = worker_log_path()?;
    let mut log_opts = std::fs::OpenOptions::new();
    log_opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        log_opts.mode(0o600);
    }
    let log_file = log_opts
        .open(&log_path)
        .context("Could not open worker log file")?;
    let stderr_file = log_file.try_clone()?;

    let mut cmd = std::process::Command::new(exe);
    cmd.args(["pool", "worker", "--daemon-worker"]);
    if let Some(ip) = bind {
        cmd.args(["--bind", ip]);
    }
    if let Some(port) = rpc_port {
        cmd.args(["--rpc-port", &port.to_string()]);
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(log_file))
        .stderr(std::process::Stdio::from(stderr_file));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd
        .spawn()
        .context("Failed to launch background pool worker")?;
    let pid = child.id();

    for _ in 0..4 {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(anyhow!(
                "Background pool worker exited immediately ({status}); check {}",
                log_path.display()
            ))
            .coded(Code::Precondition);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    Ok((pid, log_path))
}

pub fn cmd_stop_worker(as_json: bool) -> Result<()> {
    let _worker = load_worker()?
        .context(
            "This machine is not enrolled in a local LAN pool. Run 'knaix pool join <token>' first.",
        )
        .coded(Code::Precondition)?;
    let stopped_pid = load_worker_pid()?;
    let was_running = stopped_pid.is_some_and(stop_pid);
    let _ = remove_worker_pid();

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "role": "worker",
                "stopped": was_running,
                "pid": stopped_pid,
            }))?
        );
    } else if was_running {
        println!(
            "{} Stopped background pool worker (pid {}).",
            "✓".green(),
            stopped_pid.unwrap_or(0)
        );
    } else {
        println!("{} No background pool worker is running.", "Info:".blue());
    }
    Ok(())
}

pub fn cmd_pair(ttl_secs: i64, revoke: bool, as_json: bool) -> Result<()> {
    let mut state = load_coordinator()?
        .ok_or_else(|| {
            anyhow!(
                "No local pool coordinator initialized on this machine. Run 'knaix pool init' first."
            )
        })
        .coded(Code::Precondition)?;

    if revoke {
        state.pairing = None;
        save_coordinator(&state)?;
        if as_json {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({ "revoked": true }))?
            );
        } else {
            println!(
                "Pairing window closed; no new workers can enroll until you run 'knaix pool pair'."
            );
        }
        return Ok(());
    }

    let now = now_unix();
    let (window, encoded) = make_pairing_token(&state, ttl_secs, now)?;
    state.pairing = Some(window.clone());
    save_coordinator(&state)?;

    let short_coord = short_coord_display(&state.listen_addr);
    let pairing_code = window.code.as_deref().unwrap_or("");
    let short_join_cmd = format!("knaix pool join {short_coord} --code {pairing_code}");

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "pool_id": state.pool_id,
                "pairing_code": window.code,
                "pairing_token": encoded,
                "pairing_expires_at": window.exp,
                "short_join_command": short_join_cmd,
                "join_command": format!("knaix pool join {encoded}"),
            }))?
        );
    } else {
        println!("Fresh pairing code (valid for {}s):", ttl_secs);
        println!("  {}", short_join_cmd.cyan());
        println!();
        println!("Or copy-paste the full pinned token:");
        println!("  {}", format!("knaix pool join {encoded}").dimmed());
    }
    Ok(())
}

fn clean_hostname(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches(".local").trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn default_worker_name() -> String {
    for var in ["HOSTNAME", "COMPUTERNAME"] {
        if let Ok(h) = std::env::var(var) {
            if let Some(clean) = clean_hostname(&h) {
                return clean;
            }
        }
    }
    #[cfg(unix)]
    if let Ok(out) = std::process::Command::new("hostname").arg("-s").output() {
        if out.status.success() {
            if let Ok(s) = String::from_utf8(out.stdout) {
                if let Some(clean) = clean_hostname(&s) {
                    return clean;
                }
            }
        }
    }
    if let Ok(out) = std::process::Command::new("hostname").output() {
        if out.status.success() {
            if let Ok(s) = String::from_utf8(out.stdout) {
                if let Some(clean) = clean_hostname(&s) {
                    return clean;
                }
            }
        }
    }
    "lan-worker".to_string()
}

#[allow(clippy::too_many_arguments)]
pub async fn cmd_join(
    raw_token: Option<&str>,
    raw_code: Option<&str>,
    join_self: bool,
    name: Option<&str>,
    gateway_port: u16,
    max_memory: Option<&str>,
    forced_backend: Option<&str>,
    as_json: bool,
) -> Result<()> {
    if gateway_port == 0 {
        return Err(anyhow!("Worker gateway port must be non-zero"));
    }
    let now = now_unix();

    enum JoinAuth {
        Token(PairingToken),
        Code { coord: String, code: String },
    }

    let auth = if join_self {
        let mut state = load_coordinator()?
            .ok_or_else(|| {
                anyhow!(
                    "No local pool coordinator initialized on this machine. Run 'knaix pool init --daemon' first."
                )
            })
            .coded(Code::Precondition)?;
        let active_secret = match &state.pairing {
            Some(p) if p.exp >= now as i64 => p.secret.clone(),
            _ => {
                let (window, _) = make_pairing_token(&state, DEFAULT_PAIRING_TTL_SECS, now)?;
                let sec = window.secret.clone();
                state.pairing = Some(window);
                save_coordinator(&state)?;
                sec
            }
        };
        JoinAuth::Token(PairingToken {
            v: 1,
            coord: state.listen_addr,
            key_id: state.key_id,
            pub_pem: state.public_pem,
            secret: active_secret,
            exp: now as i64 + DEFAULT_PAIRING_TTL_SECS,
        })
    } else if let Some(code_raw) = raw_code {
        let coord_raw = raw_token
            .ok_or_else(|| {
                anyhow!(
                    "Provide the coordinator LAN address with --code, e.g. 'knaix pool join 10.0.0.145 --code XXXX-XXXX'"
                )
            })
            .coded(Code::Usage)?;
        let coord = normalize_coord_addr(coord_raw).coded(Code::Usage)?;
        let code = normalize_pairing_code(code_raw).coded(Code::Usage)?;
        JoinAuth::Code { coord, code }
    } else if let Some(tok_raw) = raw_token {
        let token = PairingToken::decode(tok_raw, now as i64)?;
        JoinAuth::Token(token)
    } else {
        return Err(anyhow!(
            "Pass a pairing token, '<lan-ip> --code XXXX-XXXX', or '--self' on the coordinator machine."
        ))
        .coded(Code::Usage);
    };

    let max_bytes = match max_memory {
        Some(raw) => Some(hardware::parse_size(raw)?),
        None => None,
    };
    let parsed_backend = match forced_backend {
        Some(raw) => Some(Backend::parse(raw)?),
        None => None,
    };

    let offer = hardware::detect(parsed_backend, max_bytes)?;
    let coord_for_route = match &auth {
        JoinAuth::Token(tok) => tok.coord.as_str(),
        JoinAuth::Code { coord, .. } => coord.as_str(),
    };
    let worker_ip = detect_lan_ip_for_peer(coord_for_route);
    let worker_endpoint = SocketAddr::new(worker_ip, gateway_port).to_string();
    let worker_name = match name {
        Some(n) if !n.trim().is_empty() => n.trim().to_string(),
        _ => default_worker_name(),
    };

    let backend_str = backend_name(offer.backend);
    let payload = serde_json::to_vec(&json!({
        "name": worker_name,
        "endpoint": worker_endpoint,
        "backend": backend_str,
        "llama_build": llama::BUILD,
        "total_memory_bytes": offer.total_bytes,
        "usable_memory_bytes": offer.usable_bytes,
    }))?;

    let (coord_addr, sig, pairing_mode, pinned_token) = match auth {
        JoinAuth::Token(tok) => {
            let sig = hmac_sign(&tok.secret, &payload);
            (tok.coord.clone(), sig, "token", Some(tok))
        }
        JoinAuth::Code { coord, code } => {
            let sig = hmac_sign(&code, &payload);
            (coord, sig, "code", None)
        }
    };

    let url = format!("http://{coord_addr}/enroll");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;
    let res = client
        .post(&url)
        .header("content-type", "application/json")
        .header("x-knaix-signature", sig)
        .header("x-knaix-pairing-mode", pairing_mode)
        .body(payload)
        .send()
        .await
        .with_context(|| {
            if join_self {
                format!(
                    "Could not reach local coordinator at http://{coord_addr}. Start it first with 'knaix pool init --daemon' (or '--serve')."
                )
            } else {
                format!("Could not reach coordinator at http://{coord_addr}")
            }
        })?;

    if !res.status().is_success() {
        let status = res.status();
        let detail = res.text().await.unwrap_or_default();
        let code = match status.as_u16() {
            401 => Code::Auth,
            403 => Code::Denied,
            400 | 422 => Code::Usage,
            _ => Code::for_status(status.as_u16()),
        };
        return Err(anyhow!(
            "Coordinator rejected enrollment ({status}): {detail}"
        ))
        .coded(code);
    }

    let enrolled: EnrollResponse = res
        .json()
        .await
        .context("Coordinator returned an invalid enrollment response")?;

    let (key_id, public_pem) = match pinned_token {
        Some(tok) => (tok.key_id, tok.pub_pem),
        None => {
            if enrolled.public_pem.is_empty() || enrolled.key_id.is_empty() {
                return Err(anyhow!(
                    "Coordinator did not return a public key for short-code enrollment; upgrade the coordinator or use the full pairing token"
                ));
            }
            let pinned = PinnedKey::from_pem(&enrolled.public_pem)
                .context("Coordinator returned an invalid Ed25519 public key")?;
            if pinned.key_id != enrolled.key_id {
                return Err(anyhow!(
                    "Coordinator key_id '{}' does not match its public key '{}'",
                    enrolled.key_id,
                    pinned.key_id
                ));
            }
            (enrolled.key_id, enrolled.public_pem)
        }
    };

    let worker = WorkerState {
        device_id: enrolled.device_id.clone(),
        name: worker_name.clone(),
        coordinator_addr: coord_addr.clone(),
        token: enrolled.token,
        key_id: key_id.clone(),
        public_pem,
        gateway_port,
        backend: backend_str.to_string(),
        max_memory_bytes: max_bytes,
        enrolled_at: now,
    };
    save_worker(&worker)?;

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "enrolled": true,
                "device_id": enrolled.device_id,
                "pool_id": enrolled.pool_id,
                "name": worker_name,
                "coordinator": coord_addr,
                "gateway_endpoint": worker_endpoint,
                "key_id": key_id,
                "backend": backend_str,
                "usable_memory_bytes": offer.usable_bytes,
            }))?
        );
    } else {
        println!("{} {}", "Joined LAN pool:".green().bold(), enrolled.pool_id);
        println!("  Device:       {} ({})", worker_name, enrolled.device_id);
        println!("  Coordinator:  {} (key {})", coord_addr, key_id);
        println!("  Gateway:      {}", worker_endpoint);
        println!(
            "  Hardware:     {} ({:.1} GiB usable)",
            backend_str,
            offer.usable_bytes as f64 / GIB as f64
        );
        println!();
        println!(
            "Next: run {} to start serving this machine's memory.",
            "knaix pool worker".cyan()
        );
    }
    Ok(())
}

fn backend_name(backend: Backend) -> &'static str {
    match backend {
        Backend::Metal => "metal",
        Backend::Cuda => "cuda",
        Backend::Vulkan => "vulkan",
        Backend::Rocm => "rocm",
        Backend::Cpu => "cpu",
    }
}

pub fn cmd_ls(as_json: bool) -> Result<()> {
    let state = load_coordinator()?.ok_or_else(|| {
        anyhow!(
            "No local pool coordinator initialized on this machine. Run 'knaix pool init' first."
        )
    })?;
    let now = now_unix();

    if as_json {
        let items: Vec<_> = state
            .devices
            .iter()
            .map(|d| {
                json!({
                    "device_id": d.device_id,
                    "name": d.name,
                    "online": is_online(d, now),
                    "backend": d.backend,
                    "usable_memory_bytes": d.usable_memory_bytes,
                    "rtt_ms": d.rtt_ms,
                    "llama_build": d.llama_build,
                    "endpoint": d.endpoint,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "pool_id": state.pool_id,
                "name": state.name,
                "devices": items,
            }))?
        );
        return Ok(());
    }

    if state.devices.is_empty() {
        println!(
            "No devices enrolled in '{}' yet. Run {} to join another machine, or {} to enroll this machine.",
            state.name,
            "knaix pool pair".cyan(),
            "knaix pool join --self".cyan()
        );
        return Ok(());
    }

    let mut table = Table::new();
    table.load_preset(UTF8_FULL_CONDENSED);
    table.set_header(vec![
        "Device",
        "Status",
        "Backend",
        "Usable RAM",
        "RTT",
        "Build",
        "Endpoint",
    ]);
    for d in &state.devices {
        let status = if is_online(d, now) {
            "online".green().to_string()
        } else {
            "offline".red().to_string()
        };
        let rtt = match d.rtt_ms {
            Some(ms) => format!("{ms:.1} ms"),
            None => "-".to_string(),
        };
        table.add_row(vec![
            d.name.clone(),
            status,
            d.backend.clone(),
            format!("{:.1} GiB", d.usable_memory_bytes as f64 / GIB as f64),
            rtt,
            d.llama_build.clone(),
            d.endpoint.clone(),
        ]);
    }
    println!("{table}");
    Ok(())
}

pub fn cmd_status(as_json: bool) -> Result<()> {
    let coord = load_coordinator()?;
    let worker = load_worker()?;
    let now = now_unix();

    let daemon_pid = load_coordinator_pid().ok().flatten();
    if as_json {
        let coord_json = coord.as_ref().map(|c| {
            let online: Vec<_> = c.devices.iter().filter(|d| is_online(d, now)).collect();
            let usable: u64 = online.iter().map(|d| d.usable_memory_bytes).sum();
            let pairing_open = c.pairing.as_ref().is_some_and(|p| p.exp >= now as i64);
            let effective_pid = daemon_pid.or(c.daemon_pid);
            let daemon_running = effective_pid.is_some_and(crate::device::runner::alive);
            json!({
                "pool_id": c.pool_id,
                "name": c.name,
                "listen_addr": c.listen_addr,
                "key_id": c.key_id,
                "coord_build": c.coord_build,
                "devices_total": c.devices.len(),
                "devices_online": online.len(),
                "combined_usable_bytes": usable,
                "pairing_open": pairing_open,
                "daemon_running": daemon_running,
                "daemon_pid": if daemon_running { effective_pid } else { None },
            })
        });
        let worker_json = worker.as_ref().map(|w| {
            json!({
                "device_id": w.device_id,
                "name": w.name,
                "coordinator_addr": w.coordinator_addr,
                "key_id": w.key_id,
                "gateway_port": w.gateway_port,
                "backend": w.backend,
            })
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "coordinator": coord_json,
                "worker": worker_json,
            }))?
        );
        return Ok(());
    }

    if coord.is_none() && worker.is_none() {
        println!(
            "This machine is not in a local LAN pool. Run {} or {}.",
            "knaix pool init".cyan(),
            "knaix pool join <token>".cyan()
        );
        return Ok(());
    }

    if let Some(c) = coord {
        let online: Vec<_> = c.devices.iter().filter(|d| is_online(d, now)).collect();
        let usable: u64 = online.iter().map(|d| d.usable_memory_bytes).sum();
        let pairing_str = match &c.pairing {
            Some(p) if p.exp >= now as i64 => format!("open ({}s left)", p.exp - now as i64),
            _ => "closed".to_string(),
        };
        println!("{} {} ({})", "Coordinator:".bold(), c.name, c.pool_id);
        println!("  Address:   {}", c.listen_addr);
        println!("  Key ID:    {}", c.key_id);
        println!(
            "  Devices:   {} online / {} enrolled",
            online.len(),
            c.devices.len()
        );
        println!(
            "  Memory:    {:.1} GiB combined usable",
            usable as f64 / GIB as f64
        );
        println!("  Pairing:   {pairing_str}");
        let effective_pid = daemon_pid.or(c.daemon_pid);
        if let Some(pid) = effective_pid.filter(|p| crate::device::runner::alive(*p)) {
            println!("  Daemon:    running (pid {pid})");
        } else {
            println!("  Daemon:    stopped");
        }
    }

    if let Some(w) = worker {
        println!("{} {} ({})", "Worker:".bold(), w.name, w.device_id);
        println!(
            "  Coordinator:  {} (pinned key {})",
            w.coordinator_addr, w.key_id
        );
        println!("  Gateway port: {}", w.gateway_port);
        println!("  Backend:      {}", w.backend);
    }
    Ok(())
}

pub fn cmd_models(as_json: bool) -> Result<()> {
    let state = load_coordinator()?.ok_or_else(|| {
        anyhow!(
            "No local pool coordinator initialized on this machine. Run 'knaix pool init' first."
        )
    })?;
    let advice = recommend_models(&state.devices, &state.coord_build, now_unix());

    if as_json {
        println!("{}", serde_json::to_string_pretty(&advice)?);
        return Ok(());
    }

    println!(
        "{} {} online device(s), {:.1} GiB combined usable memory",
        "Pool capacity:".bold(),
        advice.online_devices,
        advice.total_usable_bytes as f64 / GIB as f64
    );
    let mut table = Table::new();
    table.load_preset(UTF8_FULL_CONDENSED);
    table.set_header(vec![
        "Model", "Quant", "Weights", "Fits", "Devices", "Headroom",
    ]);
    for r in &advice.recommendations {
        let fits = if r.fits {
            "yes".green().to_string()
        } else {
            "no".dimmed().to_string()
        };
        let headroom = format!("{:+.1} GiB", r.headroom_bytes as f64 / GIB as f64);
        table.add_row(vec![
            r.label.clone(),
            r.quantization.clone(),
            format!("{:.1} GiB", r.weights_bytes as f64 / GIB as f64),
            fits,
            if r.fits {
                r.devices_needed.to_string()
            } else {
                "-".into()
            },
            headroom,
        ]);
    }
    println!("{table}");
    Ok(())
}

pub async fn cmd_ping(as_json: bool) -> Result<()> {
    let mut state = load_coordinator()?.ok_or_else(|| {
        anyhow!(
            "No local pool coordinator initialized on this machine. Run 'knaix pool init' first."
        )
    })?;
    let key = CoordinatorKey::from_pkcs8(&load_coordinator_key()?)?;
    let coord_ip = parse_lan_endpoint(&state.listen_addr)?.ip().to_string();
    let now = now_unix() as i64;
    let mut results = Vec::new();

    for d in &mut state.devices {
        let outcome = match parse_lan_endpoint(&d.endpoint) {
            Ok(addr) => {
                let ticket = key.sign_ticket(&TicketInput {
                    pool_id: &state.pool_id,
                    coord_id: &state.pool_id,
                    device_id: &d.device_id,
                    peer_ip: &coord_ip,
                    plan_version: state.plan_version,
                    now_unix: now,
                    ttl_secs: DEFAULT_TICKET_TTL_SECS,
                })?;
                match ping_worker(addr, &ticket, Duration::from_secs(3)).await {
                    Ok(ms) => {
                        d.rtt_ms = Some(ms);
                        d.last_seen_at = now_unix();
                        Ok(ms)
                    }
                    Err(e) => Err(e.to_string()),
                }
            }
            Err(e) => Err(e.to_string()),
        };

        match outcome {
            Ok(ms) => results.push(json!({
                "device_id": d.device_id,
                "name": d.name,
                "endpoint": d.endpoint,
                "ok": true,
                "rtt_ms": ms,
                "wifi_warning": ms >= WIFI_WARN_RTT_MS,
            })),
            Err(err) => results.push(json!({
                "device_id": d.device_id,
                "name": d.name,
                "endpoint": d.endpoint,
                "ok": false,
                "error": err,
            })),
        }
    }
    save_coordinator(&state)?;

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({ "results": results }))?
        );
        return Ok(());
    }
    if results.is_empty() {
        println!("No devices enrolled in '{}' yet.", state.name);
        return Ok(());
    }
    for r in &results {
        let name = r["name"].as_str().unwrap_or("");
        if r["ok"] == true {
            let ms = r["rtt_ms"].as_f64().unwrap_or(0.0);
            let note = if r["wifi_warning"] == true {
                " (high latency; wired Ethernet recommended)"
            } else {
                ""
            };
            println!("  {} {}: {:.2} ms{}", "ok".green(), name, ms, note.yellow());
        } else {
            let err = r["error"].as_str().unwrap_or("unreachable");
            println!("  {} {}: {}", "fail".red(), name, err);
        }
    }
    Ok(())
}

/// Resolve model weight size and context tokens from explicit CLI flags or `MODEL_CATALOG`.
pub fn resolve_plan_spec(
    model: &str,
    weights_gib: Option<f64>,
    context: Option<u64>,
    max_rtt_ms: Option<f64>,
) -> Result<ModelSpec> {
    let catalog = lookup_catalog_model(model);
    let resolved_weights = match weights_gib {
        Some(w) => w,
        None => match catalog {
            Some((w, _)) => w,
            None => {
                return Err(anyhow!(
                    "Unknown model '{}'. Pass --weights-gib <GiB> or choose a catalog ID from 'knaix pool models'.",
                    model
                ))
                .coded(Code::Usage);
            }
        },
    };
    if !resolved_weights.is_finite() || resolved_weights <= 0.0 {
        return Err(anyhow!("--weights-gib must be a positive number")).coded(Code::Usage);
    }
    if let Some(rtt) = max_rtt_ms {
        if !rtt.is_finite() || rtt <= 0.0 {
            return Err(anyhow!("--max-rtt-ms must be a positive number")).coded(Code::Usage);
        }
    }
    let resolved_ctx = context.unwrap_or_else(|| catalog.map(|(_, c)| c).unwrap_or(8192));
    Ok(ModelSpec {
        id: model.to_string(),
        weights_bytes: (resolved_weights * GIB as f64) as u64,
        context_tokens: resolved_ctx,
        kv_bytes_per_token: None,
        rtt_ceiling_ms: max_rtt_ms,
    })
}

pub async fn cmd_plan(
    model: &str,
    weights_gib: Option<f64>,
    context: Option<u64>,
    max_rtt_ms: Option<f64>,
    bridge: bool,
    as_json: bool,
) -> Result<()> {
    let spec = resolve_plan_spec(model, weights_gib, context, max_rtt_ms)?;
    let state = load_coordinator()?.ok_or_else(|| {
        anyhow!(
            "No local pool coordinator initialized on this machine. Run 'knaix pool init' first."
        )
    })?;
    let plan = plan_pool(&state.devices, &spec, &state.coord_build, now_unix());

    if !bridge {
        if as_json {
            println!("{}", serde_json::to_string_pretty(&plan)?);
            return Ok(());
        }
        if plan.feasible {
            println!(
                "{} {} across {} device(s) ({:.1} GiB allocated / {:.1} GiB required)",
                "Plan feasible:".green().bold(),
                model,
                plan.selected.len(),
                plan.allocated_bytes as f64 / GIB as f64,
                plan.required_bytes as f64 / GIB as f64,
            );
            println!("  --tensor-split {}", plan.tensor_split);
            for d in &plan.selected {
                println!(
                    "  - {} ({}, {:.1} GiB, share {:.1}%)",
                    d.name,
                    d.backend,
                    d.usable_memory_bytes as f64 / GIB as f64,
                    d.split_share * 100.0
                );
            }
        } else {
            println!(
                "{} {}",
                "Plan infeasible:".red().bold(),
                plan.reason.as_deref().unwrap_or("insufficient capacity")
            );
            for ex in &plan.excluded {
                println!("  - {} excluded: {}", ex.name, ex.reason);
            }
        }
        for w in &plan.warnings {
            println!("  {} {}", "warning:".yellow(), w);
        }
        return Ok(());
    }

    if !plan.feasible {
        return Err(anyhow!(
            "{}",
            plan.reason
                .unwrap_or_else(|| "Pool plan is infeasible".into())
        ))
        .coded(Code::Precondition);
    }
    let self_id = load_worker().ok().flatten().map(|w| w.device_id);
    let (rpc_arg, tensor_split, handles) =
        open_plan_forwarders(&state, &plan, self_id.as_deref()).await?;
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "rpc": rpc_arg,
                "tensor_split": tensor_split,
                "devices": plan.selected.len(),
            }))?
        );
    } else if rpc_arg.is_empty() {
        println!("Model fits on this coordinator alone (no remote KVRPC/1 forwarders needed):");
        println!("  llama-server -m <model.gguf> -ngl 999");
    } else {
        println!("KVRPC/1 loopback forwarders active (Ctrl+C to stop):");
        println!(
            "  llama-server -m <model.gguf> --rpc {} --tensor-split {} -ngl 999",
            rpc_arg, tensor_split
        );
    }
    if !handles.is_empty() {
        shutdown_signal().await;
        for h in handles {
            h.abort();
        }
    }
    Ok(())
}

/// Open authenticated `KVRPC/1` loopback forwarders for every remote worker in
/// `plan`, skipping the coordinator's local `--self` GPU so `llama-server` uses
/// it natively without a loopback TCP hop. Returns `(rpc_arg, tensor_split, handles)`
/// with `tensor_split` ordered `[...remote, local (if selected)]` to match
/// `llama.cpp`, which indexes `--rpc` devices (`RPC0..`) before local GPUs (`MTL0`).
pub async fn open_plan_forwarders(
    state: &CoordinatorState,
    plan: &crate::pool::planner::PoolPlan,
    self_device_id: Option<&str>,
) -> Result<(String, String, Vec<tokio::task::JoinHandle<()>>)> {
    let key = Arc::new(CoordinatorKey::from_pkcs8(&load_coordinator_key()?)?);
    let coord_ip = parse_lan_endpoint(&state.listen_addr)?.ip().to_string();
    let mut rpc_addrs = Vec::new();
    let mut handles = Vec::new();
    let mut local_shares = Vec::new();
    let mut remote_shares = Vec::new();
    for d in &plan.selected {
        if self_device_id == Some(d.device_id.as_str()) {
            local_shares.push(format!("{:.3}", d.split_share));
            continue;
        }
        let worker_addr = parse_lan_endpoint(&d.endpoint)?;
        let (local, handle) = spawn_forwarder(ForwardTarget {
            worker_addr,
            key: key.clone(),
            pool_id: state.pool_id.clone(),
            coord_id: state.pool_id.clone(),
            coord_peer_ip: coord_ip.clone(),
            device_id: d.device_id.clone(),
            plan_version: state.plan_version,
        })
        .await?;
        rpc_addrs.push(local.to_string());
        remote_shares.push(format!("{:.3}", d.split_share));
        handles.push(handle);
    }
    remote_shares.extend(local_shares);
    Ok((rpc_addrs.join(","), remote_shares.join(","), handles))
}

pub fn cmd_promote(ctx: &KnaixContext, as_json: bool) -> Result<()> {
    let state = load_coordinator()?.ok_or_else(|| {
        anyhow!(
            "No local pool coordinator initialized on this machine. Run 'knaix pool init' first."
        )
    })?;
    let signed_in = ctx
        .config
        .token
        .as_ref()
        .is_some_and(|t| !t.trim().is_empty());
    let steps = vec![
        if signed_in {
            "Already signed in to Kovalent.".to_string()
        } else {
            "Run 'knaix login' to sign in to your Kovalent account.".to_string()
        },
        "On each LAN worker machine, run 'knaix device join' to enroll onto your managed Tailscale mesh.".to_string(),
        "On this coordinator, run 'knaix local connect' to link your local node or attach the devices to a cloud coordinator in the dashboard.".to_string(),
    ];

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "pool_id": state.pool_id,
                "name": state.name,
                "enrolled_devices": state.devices.len(),
                "signed_in": signed_in,
                "steps": steps,
            }))?
        );
        return Ok(());
    }

    println!(
        "{} {} ({} LAN device(s))",
        "Graduate pool to Kovalent:".bold(),
        state.name,
        state.devices.len()
    );
    println!("LAN pooling works on one private network. Moving to Kovalent adds Tailscale WAN/NAT access, cloud coordinators, and team workspaces:");
    for (i, step) in steps.iter().enumerate() {
        println!("  {}. {}", i + 1, step);
    }
    Ok(())
}

pub async fn cmd_leave(coordinator: bool, as_json: bool) -> Result<()> {
    if coordinator {
        if let Some(pid) = load_coordinator_pid()
            .ok()
            .flatten()
            .or_else(|| load_coordinator().ok().flatten().and_then(|c| c.daemon_pid))
        {
            stop_pid(pid);
        }
        let removed = remove_coordinator()?;
        if as_json {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({ "removed_coordinator": removed }))?
            );
        } else if removed {
            println!("Removed local LAN pool coordinator state.");
        } else {
            println!("No local pool coordinator state found.");
        }
        return Ok(());
    }

    let Some(worker) = load_worker()? else {
        if as_json {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({ "left": false }))?
            );
        } else {
            println!("This machine is not enrolled as a local pool worker.");
        }
        return Ok(());
    };

    // Best-effort unenroll notification to the coordinator before removing local state.
    let url = format!(
        "http://{}/devices/{}",
        worker.coordinator_addr, worker.device_id
    );
    let notified = match reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
    {
        Ok(client) => client
            .delete(&url)
            .header("authorization", format!("Bearer {}", worker.token))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success()),
        Err(_) => false,
    };
    remove_worker()?;

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "left": true,
                "device_id": worker.device_id,
                "coordinator_notified": notified,
            }))?
        );
    } else {
        println!("Left local LAN pool (device {}).", worker.device_id);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pool::state::POOL_ENV_LOCK;

    #[test]
    fn resolve_bind_ip_accepts_private_and_rejects_public_or_malformed() {
        assert_eq!(
            resolve_bind_ip(Some("127.0.0.1")).unwrap().to_string(),
            "127.0.0.1"
        );
        assert!(resolve_bind_ip(Some("8.8.8.8")).is_err());
        assert!(resolve_bind_ip(Some("not-an-ip")).is_err());
        assert!(is_allowed_lan_ip(resolve_bind_ip(None).unwrap()));
        assert_eq!(backend_name(Backend::Metal), "metal");
        assert_eq!(backend_name(Backend::Cuda), "cuda");
        assert_eq!(backend_name(Backend::Vulkan), "vulkan");
        assert_eq!(backend_name(Backend::Rocm), "rocm");
        assert_eq!(backend_name(Backend::Cpu), "cpu");
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn init_pair_join_ls_status_models_and_leave_flow_end_to_end() {
        let _guard = POOL_ENV_LOCK.lock().unwrap();
        let tmp = std::env::temp_dir().join(format!("knaix-pool-e2e-{}", now_unix()));
        std::env::set_var("KNAIX_POOL_DIR", &tmp);

        // Status before anything is configured.
        cmd_status(false).unwrap();
        cmd_status(true).unwrap();
        assert!(cmd_ls(false).is_err());
        assert!(cmd_models(false).is_err());
        assert!(cmd_pair(600, false, false).is_err());
        assert!(cmd_stop(false).is_err());
        assert!(cmd_init("  ", None, 50055, 600, false, false, false)
            .await
            .is_err());
        assert!(cmd_init("desk", None, 0, 600, false, false, false)
            .await
            .is_err());
        assert!(cmd_init("desk", None, 50055, 0, false, false, false)
            .await
            .is_err());
        assert!(
            cmd_join(Some("bad"), None, false, None, 0, None, None, false)
                .await
                .is_err()
        );

        // Bind a real ephemeral coordinator port so `join` can enroll over loopback HTTP.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        cmd_init("home-lab", Some("127.0.0.1"), port, 600, false, false, true)
            .await
            .unwrap();
        // Re-running init updates name/addr while keeping the same keypair.
        cmd_init(
            "home-lab-2",
            Some("127.0.0.1"),
            port,
            600,
            false,
            false,
            false,
        )
        .await
        .unwrap();

        let state = load_coordinator().unwrap().unwrap();
        let short_code = state.pairing.as_ref().unwrap().code.clone().unwrap();
        let listen_addr = state.listen_addr.clone();
        let token = PairingToken {
            v: 1,
            coord: state.listen_addr.clone(),
            key_id: state.key_id.clone(),
            pub_pem: state.public_pem.clone(),
            secret: state.pairing.as_ref().unwrap().secret.clone(),
            exp: state.pairing.as_ref().unwrap().exp,
        }
        .encode()
        .unwrap();

        let shared = SharedCoordinator::new(state, true);
        let router = build_router(shared);
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        // Empty list / models before join.
        cmd_ls(false).unwrap();
        cmd_ls(true).unwrap();
        cmd_models(false).unwrap();
        cmd_models(true).unwrap();

        // Join as a worker against the live coordinator via token, short code (--backend cpu), and --self.
        cmd_join(
            Some(&token),
            None,
            false,
            Some("test-mac"),
            50052,
            None,
            None,
            true,
        )
        .await
        .unwrap();
        cmd_join(
            Some(&listen_addr),
            Some(&short_code),
            false,
            Some("code-mac"),
            50053,
            Some("8GiB"),
            Some("cpu"),
            false,
        )
        .await
        .unwrap();
        cmd_join(
            None,
            None,
            true,
            Some("coord-self"),
            50054,
            None,
            None,
            true,
        )
        .await
        .unwrap();

        // Now ls, status, models, ping, plan, and promote reflect the enrolled workers.
        cmd_ls(false).unwrap();
        cmd_ls(true).unwrap();
        cmd_status(false).unwrap();
        cmd_status(true).unwrap();
        cmd_models(false).unwrap();
        cmd_models(true).unwrap();

        // Ping against a live KVRPC/1 gateway (first device) and a closed port (second device).
        let mut st = load_coordinator().unwrap().unwrap();
        let first_dev_id = st.devices[0].device_id.clone();
        let pinned = crate::device::ticket::PinnedKey::from_pem(&st.public_pem).unwrap();
        let gw = crate::device::gateway::Gateway::new(crate::device::gateway::Config {
            key: pinned,
            device_id: first_dev_id,
            upstream: Arc::new(std::sync::RwLock::new(None)),
            node_tag: None,
            tailscale: None,
            log: None,
            on_log: None,
            now: crate::device::gateway::system_now,
        });
        let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw_listener.local_addr().unwrap();
        let gw_task = tokio::spawn(async move {
            let _ = gw.serve(gw_listener).await;
        });
        st.devices[0].endpoint = gw_addr.to_string();
        save_coordinator(&st).unwrap();

        cmd_ping(false).await.unwrap();
        cmd_ping(true).await.unwrap();
        let after_ping = load_coordinator().unwrap().unwrap();
        assert!(after_ping.devices[0].rtt_ms.is_some());

        // Plan feasible + catalog lookup + open_plan_forwarders + infeasible paths + validation.
        assert!(cmd_plan("bad", Some(0.0), Some(4096), None, false, false)
            .await
            .is_err());
        assert!(resolve_plan_spec("unknown-custom-model", None, None, None).is_err());
        assert!(resolve_plan_spec("qwen3-30b-a3b-q4", None, None, Some(0.0)).is_err());
        let qwen_spec = resolve_plan_spec("qwen3-30b-a3b-q4", None, None, Some(30.0)).unwrap();
        assert_eq!(qwen_spec.weights_bytes, (17.5 * GIB as f64) as u64);
        assert_eq!(qwen_spec.context_tokens, 8192);
        assert_eq!(qwen_spec.rtt_ceiling_ms, Some(30.0));
        cmd_plan("small-7b", Some(4.0), Some(4096), None, false, false)
            .await
            .unwrap();
        cmd_plan("small-7b", Some(4.0), Some(4096), None, false, true)
            .await
            .unwrap();
        let feasible = plan_pool(
            &after_ping.devices,
            &ModelSpec {
                id: "small-7b".into(),
                weights_bytes: 4 * GIB,
                context_tokens: 4096,
                kv_bytes_per_token: None,
                rtt_ceiling_ms: None,
            },
            &after_ping.coord_build,
            now_unix(),
        );
        // Remote worker gets a loopback KVRPC/1 forwarder.
        let (rpc_arg, split_arg, fwd_handles) = open_plan_forwarders(&after_ping, &feasible, None)
            .await
            .unwrap();
        assert!(rpc_arg.starts_with("127.0.0.1:"));
        assert_eq!(split_arg, "1.000");
        assert_eq!(fwd_handles.len(), 1);
        for h in fwd_handles {
            h.abort();
        }
        // When the selected device is the coordinator's own --self GPU, skip loopback forwarding.
        let self_id = feasible.selected[0].device_id.as_str();
        let (self_rpc, self_split, self_handles) =
            open_plan_forwarders(&after_ping, &feasible, Some(self_id))
                .await
                .unwrap();
        assert!(self_rpc.is_empty());
        assert_eq!(self_split, "1.000");
        assert!(self_handles.is_empty());
        gw_task.abort();
        cmd_plan("huge-405b", Some(250.0), Some(8192), None, false, false)
            .await
            .unwrap();
        cmd_plan("huge-405b", Some(250.0), Some(8192), None, false, true)
            .await
            .unwrap();
        assert!(resolve_plan_spec("bad", Some(f64::NAN), None, None).is_err());
        assert!(resolve_plan_spec("qwen3-30b-a3b-q4", None, None, Some(f64::NAN)).is_err());
        assert!(
            cmd_plan("huge-405b", Some(250.0), Some(8192), None, true, false)
                .await
                .is_err()
        );

        // Exercise daemon stop + worker stop + serve_existing_until cleanly in-process.
        cmd_stop(false).unwrap();
        cmd_stop(true).unwrap();
        assert!(save_worker_pid(999_999_999).is_ok());
        cmd_stop_worker(false).unwrap();
        assert_eq!(load_worker_pid().unwrap(), None);
        cmd_stop_worker(true).unwrap();
        assert!(!stop_pid(999_999_999));
        let free_sock = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let free_addr = free_sock.local_addr().unwrap().to_string();
        drop(free_sock);
        let orig_state = load_coordinator().unwrap().unwrap();
        let mut ephemeral = orig_state.clone();
        ephemeral.listen_addr = free_addr;
        save_coordinator(&ephemeral).unwrap();
        cmd_serve_existing_until(tokio::time::sleep(Duration::from_millis(15)))
            .await
            .unwrap();
        save_coordinator(&orig_state).unwrap();

        // Promote both signed-out and signed-in.
        let mut ctx = KnaixContext {
            client: reqwest::Client::new(),
            config: crate::config::Config::default(),
            output_format: "text".into(),
            quiet: false,
            verbose: false,
        };
        cmd_promote(&ctx, false).unwrap();
        ctx.config.token = Some("jwt-token".into());
        cmd_promote(&ctx, true).unwrap();

        // Refresh & revoke pairing window.
        cmd_pair(300, false, false).unwrap();
        cmd_pair(300, false, true).unwrap();
        cmd_pair(300, true, false).unwrap();
        cmd_pair(300, true, true).unwrap();

        // Leave as worker (notifies coordinator), then leave when already gone, then remove coordinator.
        cmd_leave(false, false).await.unwrap();
        cmd_leave(false, true).await.unwrap();
        cmd_leave(false, false).await.unwrap();
        cmd_leave(true, true).await.unwrap();
        cmd_leave(true, false).await.unwrap();

        server_task.abort();
        std::env::remove_var("KNAIX_POOL_DIR");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn pool_join_helpers_and_usage_errors_fail_closed() {
        assert_eq!(short_coord_display("10.0.0.145:50055"), "10.0.0.145");
        assert_eq!(short_coord_display("10.0.0.145:50999"), "10.0.0.145:50999");
        assert_eq!(short_coord_display("not-a-sock"), "not-a-sock");

        assert_eq!(
            normalize_coord_addr("10.0.0.145").unwrap(),
            "10.0.0.145:50055"
        );
        assert_eq!(
            normalize_coord_addr("http://192.168.1.10:50099/").unwrap(),
            "192.168.1.10:50099"
        );
        assert!(normalize_coord_addr("8.8.8.8").is_err());

        assert_eq!(
            clean_hostname("MacBook-Pro.local\n").as_deref(),
            Some("MacBook-Pro")
        );
        assert_eq!(clean_hostname("  .local  "), None);
        assert!(!default_worker_name().is_empty());

        // Usage errors for cmd_join fail closed before touching the network.
        assert!(cmd_join(None, None, false, None, 50052, None, None, false)
            .await
            .is_err());
        assert!(cmd_join(
            None,
            Some("ABCD-2345"),
            false,
            None,
            50052,
            None,
            None,
            false
        )
        .await
        .is_err());
        assert!(cmd_join(
            Some("10.0.0.145"),
            Some("0000-0000"),
            false,
            None,
            50052,
            None,
            None,
            false
        )
        .await
        .is_err());
        assert!(cmd_join(
            Some("10.0.0.145"),
            Some("ABCD-2345"),
            false,
            None,
            50052,
            None,
            Some("bogus-backend"),
            false
        )
        .await
        .is_err());
    }
}
