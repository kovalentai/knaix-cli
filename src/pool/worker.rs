//! Long-running LAN pool worker daemon (`knaix pool worker`, ADR 0016).
//!
//! Runs the existing `KVRPC/1` Ed25519 gateway (`crate::device::gateway::Gateway`)
//! on this machine's private LAN address using the coordinator public key pinned
//! at `knaix pool join`, and sends periodic heartbeats to the coordinator.

use crate::device::gateway::{
    self, Config as GatewayConfig, Gateway, LogSink, SharedUpstream, Upstream,
};
use crate::device::hardware;
use crate::device::llama;
use crate::device::ticket::PinnedKey;
use crate::exit::{Code, WithCode};
use crate::pool::net::{detect_lan_ip, detect_lan_ip_for_peer, is_allowed_lan_ip};
use crate::pool::state::{load_worker, worker_log_path, WorkerState};
use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use serde_json::json;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::net::TcpListener;

pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

#[derive(Debug, Deserialize, PartialEq, Eq)]
pub struct HeartbeatReply {
    pub ok: bool,
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Send one authenticated heartbeat (`Authorization: Bearer kvl_...`) to the
/// local LAN coordinator and return any build or capacity warnings.
pub async fn send_worker_heartbeat(
    client: &reqwest::Client,
    worker: &WorkerState,
    endpoint: &str,
    llama_build: &str,
    total_memory_bytes: u64,
    usable_memory_bytes: u64,
) -> Result<HeartbeatReply> {
    let url = format!("http://{}/heartbeat", worker.coordinator_addr);
    let res = client
        .post(&url)
        .header("authorization", format!("Bearer {}", worker.token))
        .json(&json!({
            "endpoint": endpoint,
            "backend": worker.backend,
            "llama_build": llama_build,
            "total_memory_bytes": total_memory_bytes,
            "usable_memory_bytes": usable_memory_bytes,
        }))
        .send()
        .await
        .with_context(|| format!("Could not reach coordinator at {url}"))?;

    if !res.status().is_success() {
        let status = res.status();
        let detail = res.text().await.unwrap_or_default();
        return Err(anyhow!("Coordinator heartbeat failed ({status}): {detail}"));
    }

    res.json::<HeartbeatReply>()
        .await
        .context("Coordinator returned an invalid heartbeat response")
}

/// Resolve the worker gateway bind IP (fail-closed on public addresses).
pub fn resolve_worker_bind(bind: Option<&str>) -> Result<IpAddr> {
    match bind {
        Some(raw) => {
            let ip: IpAddr = raw
                .trim()
                .parse()
                .map_err(|_| anyhow!("Gateway bind '{}' must be a valid IP address", raw))?;
            if !is_allowed_lan_ip(ip) {
                return Err(anyhow!(
                    "Gateway bind '{}' is outside private LAN / Tailscale / loopback ranges",
                    ip
                ));
            }
            Ok(ip)
        }
        None => Ok(detect_lan_ip()),
    }
}

/// Resolve the worker gateway bind IP for a given coordinator address
/// (fail-closed on public addresses; prefers the NIC that routes to the coordinator).
pub fn resolve_worker_bind_for_peer(bind: Option<&str>, coordinator_addr: &str) -> Result<IpAddr> {
    match bind {
        Some(_) => resolve_worker_bind(bind),
        None => Ok(detect_lan_ip_for_peer(coordinator_addr)),
    }
}

/// Format a secret-free live worker event line.
pub fn format_worker_event(event: &str) -> String {
    format!("[worker] {event}")
}

/// Build the `KVRPC/1` gateway configured for a LAN worker (pinned coordinator
/// key, no Tailscale WhoIs requirement, optional loopback `rpc-server` port).
#[cfg(test)]
pub fn build_lan_gateway(
    worker: &WorkerState,
    rpc_port: Option<u16>,
) -> Result<(Arc<Gateway>, SharedUpstream)> {
    build_lan_gateway_with_sink(worker, rpc_port, None, None)
}

/// Build the LAN worker `KVRPC/1` gateway with an optional log file and live event sink.
pub fn build_lan_gateway_with_sink(
    worker: &WorkerState,
    rpc_port: Option<u16>,
    log: Option<std::path::PathBuf>,
    on_log: Option<LogSink>,
) -> Result<(Arc<Gateway>, SharedUpstream)> {
    let key = PinnedKey::from_pem(&worker.public_pem)
        .context("Stored coordinator public key is invalid")?;
    let upstream: SharedUpstream = Arc::new(RwLock::new(rpc_port.map(Upstream::Tcp)));
    let gw = Gateway::new(GatewayConfig {
        key,
        device_id: worker.device_id.clone(),
        upstream: upstream.clone(),
        node_tag: None,
        tailscale: None,
        log,
        on_log,
        now: gateway::system_now,
    });
    Ok((gw, upstream))
}

/// Search for an installed `ggml-rpc-server` (or legacy `rpc-server`) binary
/// in `path_var` directories.
fn find_rpc_server_in_paths(path_var: Option<&std::ffi::OsStr>) -> Option<std::path::PathBuf> {
    let names: &[&str] = if cfg!(windows) {
        &["ggml-rpc-server.exe", "rpc-server.exe"]
    } else {
        &["ggml-rpc-server", "rpc-server"]
    };
    let path_var = path_var?;
    for dir in std::env::split_paths(path_var) {
        for name in names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Search for an installed `ggml-rpc-server` (or legacy `rpc-server`) binary
/// in Knaix's managed llama install directory or on `PATH`.
fn find_rpc_server_binary() -> Option<std::path::PathBuf> {
    for variant in llama::VARIANTS {
        if let Ok(path) = llama::verify(variant) {
            return Some(path);
        }
    }
    find_rpc_server_in_paths(std::env::var_os("PATH").as_deref())
}

/// Spawn a loopback-only RPC server binary on an ephemeral `127.0.0.1` port.
fn spawn_rpc_server_at(bin: &std::path::Path) -> Option<(u16, std::process::Child)> {
    let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).ok()?;
    let port = listener.local_addr().ok()?.port();
    drop(listener);

    let child = std::process::Command::new(bin)
        .args(["-H", "127.0.0.1", "-p", &port.to_string()])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    Some((port, child))
}

/// Spawn a loopback-only `ggml-rpc-server` on an ephemeral `127.0.0.1` port so
/// `knaix pool worker` can serve verified `KVRPC/1` tunnels out of the box.
fn maybe_spawn_local_rpc_server() -> Option<(u16, std::process::Child)> {
    let bin = find_rpc_server_binary()?;
    spawn_rpc_server_at(&bin)
}

/// Run the LAN worker gateway and 15s heartbeat loop in the foreground.
pub async fn run_worker(bind: Option<&str>, rpc_port: Option<u16>, as_json: bool) -> Result<()> {
    let worker = load_worker()?
        .ok_or_else(|| {
            anyhow!("This machine is not enrolled in a local LAN pool. Run 'knaix pool join <token>' first.")
        })
        .coded(Code::Precondition)?;

    let mut managed_rpc: Option<std::process::Child> = None;
    let effective_rpc_port = match rpc_port {
        Some(p) => Some(p),
        None => match maybe_spawn_local_rpc_server() {
            Some((port, child)) => {
                managed_rpc = Some(child);
                Some(port)
            }
            None => {
                if !as_json {
                    eprintln!(
                        "Note: ggml-rpc-server not found on PATH; running in ping/heartbeat mode. Pass --rpc-port <port> or install ggml-rpc-server to serve tensors."
                    );
                }
                None
            }
        },
    };

    let res = run_worker_with(
        worker,
        bind,
        effective_rpc_port,
        as_json,
        crate::pool::shutdown_signal(),
    )
    .await;

    if let Some(mut child) = managed_rpc {
        let _ = child.kill();
        let _ = child.wait();
    }
    res
}

/// Core worker loop with an injectable worker state and stop signal for testing.
async fn run_worker_with(
    worker: WorkerState,
    bind: Option<&str>,
    rpc_port: Option<u16>,
    as_json: bool,
    stop: impl std::future::Future<Output = ()>,
) -> Result<()> {
    let ip = resolve_worker_bind_for_peer(bind, &worker.coordinator_addr)?;
    let gw_addr = SocketAddr::new(ip, worker.gateway_port);
    let log_file = if as_json {
        worker_log_path().ok()
    } else {
        None
    };
    let on_log: Option<LogSink> = if as_json {
        None
    } else {
        Some(Arc::new(|line: &str| {
            eprintln!("{}", format_worker_event(line));
        }))
    };
    let (gw, _upstream) = build_lan_gateway_with_sink(&worker, rpc_port, log_file, on_log)?;
    let listener = TcpListener::bind(gw_addr)
        .await
        .with_context(|| format!("Could not bind KVRPC/1 gateway on {gw_addr}"))?;
    let actual_addr = listener.local_addr()?;

    let forced_backend = hardware::Backend::parse(&worker.backend).ok();
    let offer = hardware::detect(forced_backend, worker.max_memory_bytes)?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?;
    let endpoint = actual_addr.to_string();

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "device_id": worker.device_id,
                "gateway": endpoint,
                "coordinator": worker.coordinator_addr,
                "key_id": worker.key_id,
                "rpc_port": rpc_port,
            }))?
        );
    } else {
        let mode = match rpc_port {
            Some(p) => format!("serving rpc-server on 127.0.0.1:{p}"),
            None => "ping/heartbeat mode".to_string(),
        };
        println!(
            "LAN worker '{}' listening on {} ({}, pinned key {}, Ctrl+C to stop)",
            worker.name, endpoint, mode, worker.key_id
        );
    }

    // Immediate heartbeat on startup so the coordinator sees this worker online right away.
    let mut last_heartbeat_ok: Option<bool>;
    match send_worker_heartbeat(
        &client,
        &worker,
        &endpoint,
        llama::BUILD,
        offer.total_bytes,
        offer.usable_bytes,
    )
    .await
    {
        Ok(reply) => {
            last_heartbeat_ok = Some(true);
            if !as_json {
                eprintln!(
                    "{}",
                    format_worker_event(&format!(
                        "heartbeat ok -> coordinator {}",
                        worker.coordinator_addr
                    ))
                );
                for w in reply.warnings {
                    eprintln!("{}", format_worker_event(&format!("warning: {w}")));
                }
            }
        }
        Err(err) => {
            last_heartbeat_ok = Some(false);
            if !as_json {
                eprintln!(
                    "{}",
                    format_worker_event(&format!("initial heartbeat failed: {err}"))
                );
            }
        }
    }

    let gw_task = tokio::spawn(async move {
        let _ = gw.serve(listener).await;
    });

    tokio::pin!(stop);
    let mut ticker = tokio::time::interval(HEARTBEAT_INTERVAL);
    ticker.tick().await;
    loop {
        tokio::select! {
            _ = &mut stop => break,
            _ = ticker.tick() => {
                match send_worker_heartbeat(
                    &client,
                    &worker,
                    &endpoint,
                    llama::BUILD,
                    offer.total_bytes,
                    offer.usable_bytes,
                )
                .await
                {
                    Ok(reply) => {
                        if last_heartbeat_ok != Some(true) && !as_json {
                            eprintln!(
                                "{}",
                                format_worker_event(&format!(
                                    "heartbeat recovered -> coordinator {}",
                                    worker.coordinator_addr
                                ))
                            );
                        }
                        if !as_json {
                            for w in reply.warnings {
                                eprintln!("{}", format_worker_event(&format!("warning: {w}")));
                            }
                        }
                        last_heartbeat_ok = Some(true);
                    }
                    Err(err) => {
                        if last_heartbeat_ok != Some(false) && !as_json {
                            eprintln!(
                                "{}",
                                format_worker_event(&format!("heartbeat failed: {err}"))
                            );
                        }
                        last_heartbeat_ok = Some(false);
                    }
                }
            }
        }
    }

    gw_task.abort();
    if !as_json {
        eprintln!("{}", format_worker_event("shutting down"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pool::coordinator::{build_router, EnrollResponse, SharedCoordinator};
    use crate::pool::crypto::{hmac_sign, CoordinatorKey, TicketInput};
    use crate::pool::forward::ping_worker;
    use crate::pool::state::{now_unix, CoordinatorState, PairingWindow};

    #[test]
    fn resolve_worker_bind_enforces_private_lan_ips() {
        assert_eq!(
            resolve_worker_bind(Some("127.0.0.1")).unwrap().to_string(),
            "127.0.0.1"
        );
        assert!(resolve_worker_bind(Some("8.8.8.8")).is_err());
        assert!(resolve_worker_bind(Some("bad-ip")).is_err());
        assert!(is_allowed_lan_ip(resolve_worker_bind(None).unwrap()));
    }

    #[tokio::test]
    async fn lan_worker_gateway_and_heartbeat_work_end_to_end() {
        let (key, _) = CoordinatorKey::generate().unwrap();
        let secret = "b".repeat(64);
        let state = CoordinatorState {
            pool_id: "pool-w".into(),
            name: "work".into(),
            listen_addr: "127.0.0.1:0".into(),
            key_id: key.key_id().into(),
            public_pem: key.public_pem().into(),
            coord_build: llama::BUILD.into(),
            plan_version: 1,
            pairing: Some(PairingWindow {
                secret: secret.clone(),
                code: None,
                exp: now_unix() as i64 + 600,
            }),
            devices: vec![],
            daemon_pid: None,
            created_at: now_unix(),
        };
        let shared = SharedCoordinator::new(state, false);
        let coord_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let coord_addr = coord_listener.local_addr().unwrap();
        let app = build_router(shared);
        let coord_task = tokio::spawn(async move {
            let _ = axum::serve(coord_listener, app).await;
        });

        let client = reqwest::Client::new();
        let enroll_body = serde_json::to_vec(&json!({
            "name": "worker-1",
            "endpoint": "127.0.0.1:50052",
            "backend": "cpu",
            "llama_build": llama::BUILD,
            "total_memory_bytes": 32_u64 << 30,
            "usable_memory_bytes": 24_u64 << 30,
        }))
        .unwrap();
        let enrolled: EnrollResponse = client
            .post(format!("http://{coord_addr}/enroll"))
            .header("x-knaix-signature", hmac_sign(&secret, &enroll_body))
            .body(enroll_body)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();

        let worker = WorkerState {
            device_id: enrolled.device_id.clone(),
            name: "worker-1".into(),
            coordinator_addr: coord_addr.to_string(),
            token: enrolled.token,
            key_id: key.key_id().into(),
            public_pem: key.public_pem().into(),
            gateway_port: 0,
            backend: "cpu".into(),
            max_memory_bytes: None,
            enrolled_at: now_unix(),
        };

        // Start real KVRPC/1 gateway from build_lan_gateway_with_sink and verify
        // both ping success and live secret-free event sink delivery.
        let events: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(vec![]));
        let events_sink = events.clone();
        let sink: LogSink = Arc::new(move |line: &str| {
            events_sink.lock().unwrap().push(format_worker_event(line));
        });
        let (gw, _) = build_lan_gateway_with_sink(&worker, None, None, Some(sink)).unwrap();
        let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw_listener.local_addr().unwrap();
        let gw_task = tokio::spawn(async move {
            let _ = gw.serve(gw_listener).await;
        });

        let ticket = key
            .sign_ticket(&TicketInput {
                pool_id: "pool-w",
                coord_id: "pool-w",
                device_id: &worker.device_id,
                peer_ip: "127.0.0.1",
                plan_version: 1,
                now_unix: now_unix() as i64,
                ttl_secs: 60,
            })
            .unwrap();
        assert!(ping_worker(gw_addr, &ticket, Duration::from_secs(3))
            .await
            .is_ok());
        assert!(
            ping_worker(gw_addr, "invalid-ticket", Duration::from_secs(3))
                .await
                .is_err()
        );

        let logged = events.lock().unwrap().clone();
        assert!(logged.iter().any(|l| l.starts_with("[worker] ping from ")));
        assert!(logged.iter().any(|l| l.starts_with("[worker] refused ")));
        assert!(logged.iter().all(|l| !l.contains(&worker.token)));
        assert!(logged.iter().all(|l| !l.contains(&ticket)));

        // Valid heartbeat succeeds with no warnings.
        let reply = send_worker_heartbeat(
            &client,
            &worker,
            &gw_addr.to_string(),
            llama::BUILD,
            32_u64 << 30,
            24_u64 << 30,
        )
        .await
        .unwrap();
        assert!(reply.ok);
        assert!(reply.warnings.is_empty());

        // Bad token returns error cleanly.
        let bad_worker = WorkerState {
            token: "kvl_invalid".into(),
            ..worker.clone()
        };
        assert!(send_worker_heartbeat(
            &client,
            &bad_worker,
            &gw_addr.to_string(),
            llama::BUILD,
            32_u64 << 30,
            24_u64 << 30,
        )
        .await
        .is_err());

        // Bad PEM rejected by build_lan_gateway.
        let bad_pem = WorkerState {
            public_pem: "nope".into(),
            ..worker.clone()
        };
        assert!(build_lan_gateway(&bad_pem, None).is_err());

        // Exercise live run_worker_with startup, initial heartbeat, and shutdown without touching disk state.
        let mut persisted_worker = worker;
        persisted_worker.gateway_port = 0;
        run_worker_with(
            persisted_worker.clone(),
            Some("127.0.0.1"),
            None,
            true,
            tokio::time::sleep(Duration::from_millis(20)),
        )
        .await
        .unwrap();
        run_worker_with(
            persisted_worker.clone(),
            Some("127.0.0.1"),
            None,
            false,
            tokio::time::sleep(Duration::from_millis(20)),
        )
        .await
        .unwrap();

        // Exercise rpc-port display branch and initial heartbeat failure branch.
        let unreachable_worker = WorkerState {
            coordinator_addr: "127.0.0.1:9".into(),
            ..persisted_worker
        };
        run_worker_with(
            unreachable_worker,
            Some("127.0.0.1"),
            Some(50051),
            false,
            tokio::time::sleep(Duration::from_millis(20)),
        )
        .await
        .unwrap();
        assert!(is_allowed_lan_ip(
            resolve_worker_bind_for_peer(None, "127.0.0.1:50055").unwrap()
        ));
        assert_eq!(
            resolve_worker_bind_for_peer(Some("127.0.0.1"), "127.0.0.1:50055")
                .unwrap()
                .to_string(),
            "127.0.0.1"
        );

        gw_task.abort();
        coord_task.abort();
    }

    #[test]
    fn rpc_server_discovery_and_spawn_helpers_work() {
        assert!(find_rpc_server_in_paths(None).is_none());

        let tmp_dir = std::env::temp_dir().join(format!(
            "knaix-rpc-test-{}-{}",
            std::process::id(),
            now_unix()
        ));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        assert!(find_rpc_server_in_paths(Some(tmp_dir.as_os_str())).is_none());

        let bin_name = if cfg!(windows) {
            "ggml-rpc-server.exe"
        } else {
            "ggml-rpc-server"
        };
        let fake_bin = tmp_dir.join(bin_name);
        std::fs::write(&fake_bin, b"stub").unwrap();
        assert_eq!(
            find_rpc_server_in_paths(Some(tmp_dir.as_os_str())).as_deref(),
            Some(fake_bin.as_path())
        );

        // Missing executable fails closed without panicking.
        assert!(spawn_rpc_server_at(&tmp_dir.join("does-not-exist-rpc-bin")).is_none());

        // Valid executable spawns on an ephemeral loopback port and cleans up cleanly.
        let exe = std::env::current_exe().unwrap();
        let (port, mut child) = spawn_rpc_server_at(&exe).expect("spawn current_exe");
        assert!(port > 0);
        let _ = child.kill();
        let _ = child.wait();

        // Full auto-discovery helper works whether or not ggml-rpc-server is installed.
        if let Some((_p, mut c)) = maybe_spawn_local_rpc_server() {
            let _ = c.kill();
            let _ = c.wait();
        }
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
