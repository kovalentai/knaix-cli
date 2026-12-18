//! Pure compute-pool planner and combined-memory model advisor (ADR 0016).
//!
//! Mirrors `apps/api/src/services/compute/poolPlanner.ts`:
//!   - Online devices only (heartbeat within 45s)
//!   - Valid private LAN / Tailscale / loopback gateway endpoint
//!   - Exact llama.cpp build match and at or above the safe build floor
//!   - Measured RTT at or below ceiling (25 ms default), warning on Wi-Fi jitter
//!   - Fewest devices covering weights + KV cache + per-device overhead
//!     (largest usable memory first, lower RTT breaking ties)
//!   - Fail-closed infeasibility with per-device diagnostics

use crate::pool::net::parse_lan_endpoint;
use crate::pool::state::PoolDevice;
use serde::{Deserialize, Serialize};

pub const GIB: u64 = 1 << 30;
pub const MIB: u64 = 1 << 20;
pub const KIB: u64 = 1 << 10;

pub const OFFLINE_AFTER_SECS: u64 = 45;
pub const DEFAULT_RTT_CEILING_MS: f64 = 25.0;
pub const WIFI_WARN_RTT_MS: f64 = 5.0;
pub const PER_DEVICE_OVERHEAD_BYTES: u64 = 512 * MIB;
pub const DEFAULT_KV_BYTES_PER_TOKEN: u64 = 256 * KIB;
/// Minimum safe llama.cpp build floor matching `src/device/llama.rs`.
pub const MIN_SAFE_LLAMA_BUILD: u64 = 11669;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModelSpec {
    pub id: String,
    pub weights_bytes: u64,
    pub context_tokens: u64,
    pub kv_bytes_per_token: Option<u64>,
    pub rtt_ceiling_ms: Option<f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct PlannedDevice {
    pub device_id: String,
    pub name: String,
    pub endpoint: String,
    pub backend: String,
    pub usable_memory_bytes: u64,
    pub rtt_ms: Option<f64>,
    /// Proportional share in `0.0..=1.0`, matching `--tensor-split` order.
    pub split_share: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExcludedDevice {
    pub device_id: String,
    pub name: String,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct PoolPlan {
    pub feasible: bool,
    pub required_bytes: u64,
    pub allocated_bytes: u64,
    pub selected: Vec<PlannedDevice>,
    pub excluded: Vec<ExcludedDevice>,
    /// Comma-separated `--tensor-split` argument in `selected` order.
    pub tensor_split: String,
    pub warnings: Vec<String>,
    pub reason: Option<String>,
}

/// Parse the leading integer build number from `<build>-<commit>` (e.g. `11669-620d222`).
pub fn parse_build_number(build: &str) -> Option<u64> {
    let head = build.trim().split('-').next()?;
    if head.is_empty() {
        return None;
    }
    head.parse::<u64>().ok()
}

/// True when `device` has heartbeated within `OFFLINE_AFTER_SECS`.
pub fn is_online(device: &PoolDevice, now_unix: u64) -> bool {
    now_unix.saturating_sub(device.last_seen_at) <= OFFLINE_AFTER_SECS
}

/// Compute a fail-closed placement plan for `spec` across `devices`.
pub fn plan_pool(
    devices: &[PoolDevice],
    spec: &ModelSpec,
    coord_build: &str,
    now_unix: u64,
) -> PoolPlan {
    let rtt_ceiling = spec.rtt_ceiling_ms.unwrap_or(DEFAULT_RTT_CEILING_MS);
    let kv_bytes = spec.context_tokens.saturating_mul(
        spec.kv_bytes_per_token
            .unwrap_or(DEFAULT_KV_BYTES_PER_TOKEN),
    );
    let base_required = spec.weights_bytes.saturating_add(kv_bytes);

    let mut eligible: Vec<&PoolDevice> = Vec::new();
    let mut excluded: Vec<ExcludedDevice> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    for d in devices {
        if !is_online(d, now_unix) {
            excluded.push(ExcludedDevice {
                device_id: d.device_id.clone(),
                name: d.name.clone(),
                reason: "offline (heartbeat timed out)".into(),
            });
            continue;
        }
        if parse_lan_endpoint(&d.endpoint).is_err() {
            excluded.push(ExcludedDevice {
                device_id: d.device_id.clone(),
                name: d.name.clone(),
                reason: "endpoint outside private LAN / Tailscale / loopback".into(),
            });
            continue;
        }
        match parse_build_number(&d.llama_build) {
            Some(n) if n >= MIN_SAFE_LLAMA_BUILD => {}
            _ => {
                excluded.push(ExcludedDevice {
                    device_id: d.device_id.clone(),
                    name: d.name.clone(),
                    reason: format!(
                        "llama.cpp build '{}' is below safe floor {}",
                        d.llama_build, MIN_SAFE_LLAMA_BUILD
                    ),
                });
                continue;
            }
        }
        if d.llama_build != coord_build {
            excluded.push(ExcludedDevice {
                device_id: d.device_id.clone(),
                name: d.name.clone(),
                reason: format!(
                    "build_mismatch (worker {}, coordinator {})",
                    d.llama_build, coord_build
                ),
            });
            continue;
        }
        if let Some(rtt) = d.rtt_ms {
            if rtt > rtt_ceiling {
                excluded.push(ExcludedDevice {
                    device_id: d.device_id.clone(),
                    name: d.name.clone(),
                    reason: format!(
                        "rtt {:.1}ms exceeds {:.1}ms ceiling (use wired Ethernet for pooling)",
                        rtt, rtt_ceiling
                    ),
                });
                continue;
            }
            if rtt >= WIFI_WARN_RTT_MS {
                warnings.push(format!(
                    "Device '{}' RTT is {:.1}ms (likely Wi-Fi); token speed will be faster over wired Ethernet.",
                    d.name, rtt
                ));
            }
        }
        if d.usable_memory_bytes <= PER_DEVICE_OVERHEAD_BYTES {
            excluded.push(ExcludedDevice {
                device_id: d.device_id.clone(),
                name: d.name.clone(),
                reason: "usable memory too small to cover compute buffer overhead".into(),
            });
            continue;
        }
        eligible.push(d);
    }

    // Largest usable memory first, lowest RTT tie-breaker, then deterministic device_id.
    eligible.sort_by(|a, b| {
        b.usable_memory_bytes
            .cmp(&a.usable_memory_bytes)
            .then_with(|| {
                let ra = a.rtt_ms.unwrap_or(0.0);
                let rb = b.rtt_ms.unwrap_or(0.0);
                ra.total_cmp(&rb)
            })
            .then_with(|| a.device_id.cmp(&b.device_id))
    });

    // Greedy minimal-hop selection: fewest devices whose net usable capacity
    // (usable - per_device_overhead) covers weights + KV cache.
    let mut chosen: Vec<&PoolDevice> = Vec::new();
    let mut net_covered: u64 = 0;
    for d in &eligible {
        chosen.push(*d);
        net_covered = net_covered.saturating_add(d.usable_memory_bytes - PER_DEVICE_OVERHEAD_BYTES);
        if net_covered >= base_required {
            break;
        }
    }

    let overhead_total = (chosen.len() as u64).saturating_mul(PER_DEVICE_OVERHEAD_BYTES);
    let required_bytes = base_required.saturating_add(overhead_total);
    let allocated_bytes: u64 = chosen.iter().map(|d| d.usable_memory_bytes).sum();

    if chosen.is_empty() || net_covered < base_required {
        let total_net: u64 = eligible
            .iter()
            .map(|d| d.usable_memory_bytes - PER_DEVICE_OVERHEAD_BYTES)
            .sum();
        return PoolPlan {
            feasible: false,
            required_bytes: base_required.saturating_add(PER_DEVICE_OVERHEAD_BYTES),
            allocated_bytes: total_net,
            selected: Vec::new(),
            excluded,
            tensor_split: String::new(),
            warnings,
            reason: Some(format!(
                "Model '{}' needs {:.1} GiB (weights + KV cache) but eligible online devices offer {:.1} GiB net usable memory",
                spec.id,
                base_required as f64 / GIB as f64,
                total_net as f64 / GIB as f64,
            )),
        };
    }

    let total_f = allocated_bytes as f64;
    let selected: Vec<PlannedDevice> = chosen
        .iter()
        .map(|d| PlannedDevice {
            device_id: d.device_id.clone(),
            name: d.name.clone(),
            endpoint: d.endpoint.clone(),
            backend: d.backend.clone(),
            usable_memory_bytes: d.usable_memory_bytes,
            rtt_ms: d.rtt_ms,
            split_share: d.usable_memory_bytes as f64 / total_f,
        })
        .collect();

    for d in &selected {
        if d.backend == "cpu" {
            warnings.push(format!(
                "Device '{}' is enrolled on CPU RAM; token speed will be slower than GPU/Metal VRAM.",
                d.name
            ));
        }
    }

    let tensor_split = selected
        .iter()
        .map(|d| format!("{:.3}", d.split_share))
        .collect::<Vec<_>>()
        .join(",");

    PoolPlan {
        feasible: true,
        required_bytes,
        allocated_bytes,
        selected,
        excluded,
        tensor_split,
        warnings,
        reason: None,
    }
}

/// Curated open-weight GGUF reference catalog for the combined-memory advisor.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ModelRecommendation {
    pub id: String,
    pub label: String,
    pub quantization: String,
    pub weights_bytes: u64,
    pub context_tokens: u64,
    pub fits: bool,
    pub devices_needed: usize,
    pub headroom_bytes: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct MemoryAdvice {
    pub online_devices: usize,
    pub total_usable_bytes: u64,
    pub recommendations: Vec<ModelRecommendation>,
}

struct CatalogEntry {
    id: &'static str,
    label: &'static str,
    quantization: &'static str,
    weights_gib: f64,
    context_tokens: u64,
}

const MODEL_CATALOG: &[CatalogEntry] = &[
    CatalogEntry {
        id: "llama-3.3-70b-q4",
        label: "Llama 3.3 70B Instruct",
        quantization: "Q4_K_M",
        weights_gib: 42.5,
        context_tokens: 8192,
    },
    CatalogEntry {
        id: "qwen-2.5-72b-q4",
        label: "Qwen 2.5 72B Instruct",
        quantization: "Q4_K_M",
        weights_gib: 44.0,
        context_tokens: 8192,
    },
    CatalogEntry {
        id: "qwen-2.5-32b-q4",
        label: "Qwen 2.5 32B Instruct",
        quantization: "Q4_K_M",
        weights_gib: 19.9,
        context_tokens: 8192,
    },
    CatalogEntry {
        id: "deepseek-r1-32b-q4",
        label: "DeepSeek-R1-Distill 32B",
        quantization: "Q4_K_M",
        weights_gib: 19.9,
        context_tokens: 8192,
    },
    CatalogEntry {
        id: "qwen3-30b-a3b-q4",
        label: "Qwen 3 30B-A3B (MoE)",
        quantization: "Q4_K_M",
        weights_gib: 17.5,
        context_tokens: 8192,
    },
    CatalogEntry {
        id: "qwen-2.5-32b-iq4xs",
        label: "Qwen 2.5 32B Instruct",
        quantization: "IQ4_XS",
        weights_gib: 17.1,
        context_tokens: 8192,
    },
    CatalogEntry {
        id: "qwen-2.5-14b-q4",
        label: "Qwen 2.5 14B Instruct",
        quantization: "Q4_K_M",
        weights_gib: 9.0,
        context_tokens: 8192,
    },
    CatalogEntry {
        id: "llama-3.1-8b-q4",
        label: "Llama 3.1 8B Instruct",
        quantization: "Q4_K_M",
        weights_gib: 4.9,
        context_tokens: 8192,
    },
    CatalogEntry {
        id: "qwen-2.5-7b-q4",
        label: "Qwen 2.5 7B Instruct",
        quantization: "Q4_K_M",
        weights_gib: 4.7,
        context_tokens: 8192,
    },
];

/// Look up a curated catalog model by ID (case-insensitive) and return
/// `(weights_gib, default_context_tokens)`.
pub fn lookup_catalog_model(id: &str) -> Option<(f64, u64)> {
    let needle = id.trim();
    MODEL_CATALOG
        .iter()
        .find(|e| e.id.eq_ignore_ascii_case(needle))
        .map(|e| (e.weights_gib, e.context_tokens))
}

/// Evaluate which catalog models fit across the pool's online devices.
pub fn recommend_models(devices: &[PoolDevice], coord_build: &str, now_unix: u64) -> MemoryAdvice {
    let online: Vec<&PoolDevice> = devices.iter().filter(|d| is_online(d, now_unix)).collect();
    let total_usable_bytes: u64 = online.iter().map(|d| d.usable_memory_bytes).sum();

    let recommendations = MODEL_CATALOG
        .iter()
        .map(|entry| {
            let weights_bytes = (entry.weights_gib * GIB as f64) as u64;
            let spec = ModelSpec {
                id: entry.id.to_string(),
                weights_bytes,
                context_tokens: entry.context_tokens,
                kv_bytes_per_token: None,
                rtt_ceiling_ms: None,
            };
            let plan = plan_pool(devices, &spec, coord_build, now_unix);
            let headroom_bytes = (plan.allocated_bytes as i64) - (plan.required_bytes as i64);
            ModelRecommendation {
                id: entry.id.to_string(),
                label: entry.label.to_string(),
                quantization: entry.quantization.to_string(),
                weights_bytes,
                context_tokens: entry.context_tokens,
                fits: plan.feasible,
                devices_needed: plan.selected.len(),
                headroom_bytes,
            }
        })
        .collect();

    MemoryAdvice {
        online_devices: online.len(),
        total_usable_bytes,
        recommendations,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUILD: &str = "11669-620d222";
    const NOW: u64 = 1_760_000_100;

    fn dev(id: &str, gib: u64, rtt: Option<f64>) -> PoolDevice {
        PoolDevice {
            device_id: id.into(),
            name: id.into(),
            token_hash: "0".repeat(64),
            endpoint: "192.168.1.20:50052".into(),
            backend: "metal".into(),
            llama_build: BUILD.into(),
            total_memory_bytes: (gib + 4) * GIB,
            usable_memory_bytes: gib * GIB,
            rtt_ms: rtt,
            last_seen_at: NOW - 5,
            enrolled_at: NOW - 60,
        }
    }

    fn spec(weights_gib: u64) -> ModelSpec {
        ModelSpec {
            id: "test-model".into(),
            weights_bytes: weights_gib * GIB,
            context_tokens: 4096,
            kv_bytes_per_token: None,
            rtt_ceiling_ms: None,
        }
    }

    #[test]
    fn selects_fewest_largest_devices_and_computes_proportional_tensor_split() {
        let devices = vec![
            dev("small", 12, Some(0.5)),
            dev("studio", 48, Some(0.8)),
            dev("linux-gpu", 24, Some(0.6)),
        ];
        // 42 GiB weights + 1 GiB KV = 43 GiB; studio alone (47.5 GiB net) fits in 1 hop.
        let single = plan_pool(&devices, &spec(42), BUILD, NOW);
        assert!(single.feasible);
        assert_eq!(single.selected.len(), 1);
        assert_eq!(single.selected[0].device_id, "studio");
        assert_eq!(single.tensor_split, "1.000");

        // 55 GiB weights + 1 GiB KV = 56 GiB; studio (48) + linux-gpu (24) = 72 GiB -> 0.667,0.333.
        let dual = plan_pool(&devices, &spec(55), BUILD, NOW);
        assert!(dual.feasible);
        assert_eq!(dual.selected.len(), 2);
        assert_eq!(dual.selected[0].device_id, "studio");
        assert_eq!(dual.selected[1].device_id, "linux-gpu");
        assert_eq!(dual.tensor_split, "0.667,0.333");
    }

    #[test]
    fn excludes_offline_public_mismatched_high_rtt_and_tiny_devices_and_warns_on_wifi() {
        let mut offline = dev("off", 32, Some(0.5));
        offline.last_seen_at = NOW - 120;

        let mut public = dev("pub", 32, Some(0.5));
        public.endpoint = "8.8.8.8:50052".into();

        let mut old_build = dev("old", 32, Some(0.5));
        old_build.llama_build = "9000-abc".into();

        let mut wrong_build = dev("mismatch", 32, Some(0.5));
        wrong_build.llama_build = "11670-other".into();

        let slow = dev("slow", 32, Some(30.0));

        let mut tiny = dev("tiny", 0, Some(0.5));
        tiny.usable_memory_bytes = 256 * MIB;

        let wifi = dev("wifi", 24, Some(6.5));

        let plan = plan_pool(
            &[offline, public, old_build, wrong_build, slow, tiny, wifi],
            &spec(10),
            BUILD,
            NOW,
        );
        assert!(plan.feasible);
        assert_eq!(plan.selected.len(), 1);
        assert_eq!(plan.selected[0].device_id, "wifi");
        assert_eq!(plan.excluded.len(), 6);
        assert_eq!(plan.warnings.len(), 1);
        assert!(plan.warnings[0].contains("Wi-Fi"));
    }

    #[test]
    fn fails_closed_when_combined_memory_is_insufficient() {
        let plan = plan_pool(&[dev("laptop", 8, Some(0.4))], &spec(42), BUILD, NOW);
        assert!(!plan.feasible);
        assert!(plan.selected.is_empty());
        assert!(plan.reason.unwrap().contains("43.0 GiB"));
    }

    #[test]
    fn recommends_models_matching_combined_pool_memory() {
        let devices = vec![dev("mac-a", 32, Some(0.5)), dev("mac-b", 32, Some(0.6))];
        let advice = recommend_models(&devices, BUILD, NOW);
        assert_eq!(advice.online_devices, 2);
        assert_eq!(advice.total_usable_bytes, 64 * GIB);
        let llama70 = advice
            .recommendations
            .iter()
            .find(|r| r.id == "llama-3.3-70b-q4")
            .unwrap();
        assert!(llama70.fits);
        assert_eq!(llama70.devices_needed, 2);

        let empty = recommend_models(&[], BUILD, NOW);
        assert_eq!(empty.online_devices, 0);
        assert!(empty.recommendations.iter().all(|r| !r.fits));
        assert_eq!(parse_build_number(""), None);
        assert_eq!(parse_build_number("11669-620d222"), Some(11669));

        // 15 GiB Metal + 6 GiB CUDA (21 GiB combined) fits Qwen 3 30B-A3B MoE
        // and Qwen 2.5 32B IQ4_XS across both devices, and CPU workers emit a
        // speed warning in plan_pool.
        let mut cpu_win = dev("win-cpu", 16, Some(0.8));
        cpu_win.backend = "cpu".into();
        let cpu_plan = plan_pool(&[cpu_win], &spec(9), BUILD, NOW);
        assert!(cpu_plan.feasible);
        assert!(cpu_plan
            .warnings
            .iter()
            .any(|w| w.contains("enrolled on CPU RAM")));

        let hybrid_pool = vec![
            dev("mac-metal", 15, Some(0.5)),
            dev("win-cuda", 6, Some(0.8)),
        ];
        let hybrid_advice = recommend_models(&hybrid_pool, BUILD, NOW);
        let moe = hybrid_advice
            .recommendations
            .iter()
            .find(|r| r.id == "qwen3-30b-a3b-q4")
            .unwrap();
        assert!(moe.fits);
        assert_eq!(moe.devices_needed, 2);
    }
}
