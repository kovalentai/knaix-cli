//! Shareable local LAN pool benchmark card (`knaix bench --pool`, Wave B).
//!
//! Probes every enrolled worker over `KVRPC/1-PING`, computes placement for the
//! target model size, and prints a compact, copy-friendly terminal summary card
//! (or structured JSON with `-o json`).

use crate::pool::crypto::{CoordinatorKey, TicketInput, DEFAULT_TICKET_TTL_SECS};
use crate::pool::forward::ping_worker;
use crate::pool::net::parse_lan_endpoint;
use crate::pool::planner::{is_online, plan_pool, ModelSpec, PoolPlan, GIB};
use crate::pool::state::{load_coordinator, load_coordinator_key, now_unix, save_coordinator};
use anyhow::{anyhow, Result};
use colored::*;
use comfy_table::{presets::UTF8_FULL_CONDENSED, Table};
use serde::Serialize;
use std::time::Duration;

#[derive(Clone, Debug, Serialize)]
pub struct PoolDeviceBench {
    pub device_id: String,
    pub name: String,
    pub backend: String,
    pub usable_memory_bytes: u64,
    pub reachable: bool,
    pub rtt_ms: Option<f64>,
    pub split_share: Option<f64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct PoolBenchReport {
    pub pool_id: String,
    pub pool_name: String,
    pub coord_build: String,
    pub model: String,
    pub weights_bytes: u64,
    pub context_tokens: u64,
    pub online_devices: usize,
    pub combined_usable_bytes: u64,
    pub feasible: bool,
    pub tensor_split: String,
    pub devices: Vec<PoolDeviceBench>,
    pub warnings: Vec<String>,
    pub reason: Option<String>,
}

/// Run `knaix bench --pool`: probe worker RTTs, compute placement, and print
/// the shareable benchmark card (or JSON).
pub async fn run_pool_bench(
    model: &str,
    weights_gib: f64,
    context: u64,
    as_json: bool,
) -> Result<PoolBenchReport> {
    if !weights_gib.is_finite() || weights_gib <= 0.0 {
        return Err(anyhow!("--weights-gib must be a positive number"));
    }

    let mut state = load_coordinator()?.ok_or_else(|| {
        anyhow!(
            "No local pool coordinator initialized on this machine. Run 'knaix pool init' first."
        )
    })?;
    let key = CoordinatorKey::from_pkcs8(&load_coordinator_key()?)?;
    let coord_ip = parse_lan_endpoint(&state.listen_addr)?.ip().to_string();
    let now = now_unix();

    let mut reachable_map = Vec::with_capacity(state.devices.len());
    for d in &mut state.devices {
        let ok = match parse_lan_endpoint(&d.endpoint) {
            Ok(addr) => {
                let ticket = key.sign_ticket(&TicketInput {
                    pool_id: &state.pool_id,
                    coord_id: &state.pool_id,
                    device_id: &d.device_id,
                    peer_ip: &coord_ip,
                    plan_version: state.plan_version,
                    now_unix: now as i64,
                    ttl_secs: DEFAULT_TICKET_TTL_SECS,
                })?;
                match ping_worker(addr, &ticket, Duration::from_secs(2)).await {
                    Ok(ms) => {
                        d.rtt_ms = Some(ms);
                        d.last_seen_at = now_unix();
                        true
                    }
                    Err(_) => false,
                }
            }
            Err(_) => false,
        };
        reachable_map.push(ok);
    }
    save_coordinator(&state)?;

    let spec = ModelSpec {
        id: model.to_string(),
        weights_bytes: (weights_gib * GIB as f64) as u64,
        context_tokens: context,
        kv_bytes_per_token: None,
        rtt_ceiling_ms: None,
    };
    let plan: PoolPlan = plan_pool(&state.devices, &spec, &state.coord_build, now_unix());
    let online_devices = state
        .devices
        .iter()
        .filter(|d| is_online(d, now_unix()))
        .count();
    let combined_usable_bytes: u64 = state
        .devices
        .iter()
        .filter(|d| is_online(d, now_unix()))
        .map(|d| d.usable_memory_bytes)
        .sum();

    let devices: Vec<PoolDeviceBench> = state
        .devices
        .iter()
        .zip(reachable_map)
        .map(|(d, reachable)| {
            let share = plan
                .selected
                .iter()
                .find(|s| s.device_id == d.device_id)
                .map(|s| s.split_share);
            PoolDeviceBench {
                device_id: d.device_id.clone(),
                name: d.name.clone(),
                backend: d.backend.clone(),
                usable_memory_bytes: d.usable_memory_bytes,
                reachable,
                rtt_ms: d.rtt_ms,
                split_share: share,
            }
        })
        .collect();

    let report = PoolBenchReport {
        pool_id: state.pool_id,
        pool_name: state.name,
        coord_build: state.coord_build,
        model: model.to_string(),
        weights_bytes: spec.weights_bytes,
        context_tokens: context,
        online_devices,
        combined_usable_bytes,
        feasible: plan.feasible,
        tensor_split: plan.tensor_split,
        devices,
        warnings: plan.warnings,
        reason: plan.reason,
    };

    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_card(&report);
    }
    Ok(report)
}

fn print_card(report: &PoolBenchReport) {
    println!(
        "{} {} (llama.cpp {})",
        "Knaix LAN Pool Benchmark:".bold(),
        report.pool_name,
        report.coord_build
    );
    println!(
        "  Capacity: {} online device(s), {:.1} GiB combined usable RAM",
        report.online_devices,
        report.combined_usable_bytes as f64 / GIB as f64
    );
    println!(
        "  Target:   {} ({:.1} GiB weights, {} ctx) -> {}",
        report.model,
        report.weights_bytes as f64 / GIB as f64,
        report.context_tokens,
        if report.feasible {
            format!("fits (split {})", report.tensor_split)
                .green()
                .to_string()
        } else {
            "infeasible".red().to_string()
        }
    );

    if !report.devices.is_empty() {
        let mut table = Table::new();
        table.load_preset(UTF8_FULL_CONDENSED);
        table.set_header(vec!["Device", "Backend", "Usable RAM", "LAN RTT", "Share"]);
        for d in &report.devices {
            let rtt = match (d.reachable, d.rtt_ms) {
                (true, Some(ms)) => format!("{ms:.2} ms"),
                _ => "unreachable".red().to_string(),
            };
            let share = match d.split_share {
                Some(s) => format!("{:.1}%", s * 100.0),
                None => "-".into(),
            };
            table.add_row(vec![
                d.name.clone(),
                d.backend.clone(),
                format!("{:.1} GiB", d.usable_memory_bytes as f64 / GIB as f64),
                rtt,
                share,
            ]);
        }
        println!("{table}");
    }

    if let Some(reason) = &report.reason {
        println!("  {} {}", "Note:".yellow(), reason);
    }
    for w in &report.warnings {
        println!("  {} {}", "Warning:".yellow(), w);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::llama;
    use crate::pool::state::WorkerState;
    use crate::pool::state::{save_coordinator_key, CoordinatorState, PoolDevice, POOL_ENV_LOCK};
    use crate::pool::worker::build_lan_gateway;
    use tokio::net::TcpListener;

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn pool_bench_probes_live_gateway_and_renders_feasible_and_infeasible_cards() {
        let _guard = POOL_ENV_LOCK.lock().unwrap();
        let tmp = std::env::temp_dir().join(format!("knaix-pool-bench-{}", now_unix()));
        std::env::set_var("KNAIX_POOL_DIR", &tmp);

        assert!(run_pool_bench("m", 0.0, 4096, false).await.is_err());
        assert!(run_pool_bench("m", 4.0, 4096, false).await.is_err());

        let (key, der) = CoordinatorKey::generate().unwrap();
        save_coordinator_key(&der).unwrap();

        let worker_state = WorkerState {
            device_id: "dev-bench-1".into(),
            name: "mac-studio".into(),
            coordinator_addr: "127.0.0.1:50055".into(),
            token: "kvl_bench".into(),
            key_id: key.key_id().into(),
            public_pem: key.public_pem().into(),
            gateway_port: 0,
            backend: "metal".into(),
            max_memory_bytes: None,
            enrolled_at: now_unix(),
        };
        let (gw, _) = build_lan_gateway(&worker_state, None).unwrap();
        let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw_listener.local_addr().unwrap();
        let gw_task = tokio::spawn(async move {
            let _ = gw.serve(gw_listener).await;
        });

        let state = CoordinatorState {
            pool_id: "pool-bench".into(),
            name: "studio-lan".into(),
            listen_addr: "127.0.0.1:50055".into(),
            key_id: key.key_id().into(),
            public_pem: key.public_pem().into(),
            coord_build: llama::BUILD.into(),
            plan_version: 1,
            pairing: None,
            devices: vec![
                PoolDevice {
                    device_id: "dev-bench-1".into(),
                    name: "mac-studio".into(),
                    token_hash: "1".repeat(64),
                    endpoint: gw_addr.to_string(),
                    backend: "metal".into(),
                    llama_build: llama::BUILD.into(),
                    total_memory_bytes: 64 * GIB,
                    usable_memory_bytes: 48 * GIB,
                    rtt_ms: None,
                    last_seen_at: now_unix(),
                    enrolled_at: now_unix(),
                },
                PoolDevice {
                    device_id: "dev-bench-2".into(),
                    name: "offline-box".into(),
                    token_hash: "2".repeat(64),
                    endpoint: "127.0.0.1:1".into(),
                    backend: "cuda".into(),
                    llama_build: llama::BUILD.into(),
                    total_memory_bytes: 24 * GIB,
                    usable_memory_bytes: 20 * GIB,
                    rtt_ms: None,
                    last_seen_at: now_unix() - 200,
                    enrolled_at: now_unix() - 300,
                },
            ],
            daemon_pid: None,
            created_at: now_unix(),
        };
        save_coordinator(&state).unwrap();

        let ok = run_pool_bench("llama-3.3-70b-q4", 42.5, 8192, false)
            .await
            .unwrap();
        assert!(ok.feasible);
        assert_eq!(ok.online_devices, 1);
        assert!(ok.devices[0].reachable);
        assert!(ok.devices[0].rtt_ms.is_some());
        assert!(!ok.devices[1].reachable);

        let infeasible = run_pool_bench("huge-405b", 250.0, 8192, true)
            .await
            .unwrap();
        assert!(!infeasible.feasible);
        assert!(infeasible.reason.is_some());

        gw_task.abort();
        std::env::remove_var("KNAIX_POOL_DIR");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
