//! What this machine can comfortably run.
//!
//! `knaix local setup` and `knaix start` size open-weight model recommendations
//! against the machine's actual compute backend (Metal unified memory, NVIDIA
//! CUDA VRAM, AMD ROCm VRAM, or CPU RAM) so interactive first runs and
//! unattended EC2/CI scripts pick a model that runs fast without swapping.

use crate::model_server::ModelInfo;
use serde::Serialize;

const GIB: u64 = 1 << 30;

/// Total physical memory, in bytes, or 0 where it cannot be read.
///
/// Read directly rather than through a crate that covers every platform: the
/// one that did pulled in Apple frameworks, and a macOS build cross-compiled
/// from Linux has no SDK to find them. Three calls is cheaper than that.
#[cfg(target_os = "macos")]
pub fn total_memory() -> u64 {
    let mut bytes: u64 = 0;
    let mut size = std::mem::size_of::<u64>();
    let name = c"hw.memsize";
    // Safe: the name is a literal, and the out-pointer and its size describe
    // the u64 above.
    let ok = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            &mut bytes as *mut u64 as *mut libc::c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if ok == 0 {
        bytes
    } else {
        0
    }
}

#[cfg(target_os = "linux")]
pub fn total_memory() -> u64 {
    let Ok(meminfo) = std::fs::read_to_string("/proc/meminfo") else {
        return 0;
    };
    meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|kb| kb.parse::<u64>().ok())
        // /proc/meminfo is in kibibytes.
        .map(|kb| kb * 1024)
        .unwrap_or(0)
}

#[cfg(windows)]
pub fn total_memory() -> u64 {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // Safe: dwLength is set, as the call requires, and the struct outlives it.
    // A non-zero return means it filled the struct; windows-sys types BOOL as
    // a plain i32, so this is the comparison rather than a method.
    if unsafe { GlobalMemoryStatusEx(&mut status) } != 0 {
        status.ullTotalPhys
    } else {
        0
    }
}

/// Nothing to read on a platform none of the above covers, which leaves every
/// model unjudged rather than wrongly judged.
#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub fn total_memory() -> u64 {
    0
}

/// How a model's weights sit against the memory this machine has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fit {
    /// Runs with room left for everything else.
    Comfortable,
    /// Runs, but this machine will not have much else to give.
    Tight,
    /// Does not fit. It will swap, and answers arrive at reading speed or not
    /// at all.
    TooLarge,
    /// The server did not say how big it is, so nothing is claimed.
    Unknown,
}

/// Weights this far into total memory still leave room for the OS, the node,
/// and the KV cache the context grows into.
const COMFORTABLE: f64 = 0.45;

/// Past this the weights alone crowd out everything else running.
const USABLE: f64 = 0.70;

/// Judge one model against a memory budget.
pub fn fit(size_bytes: Option<u64>, total_bytes: u64) -> Fit {
    let (Some(size), true) = (size_bytes, total_bytes > 0) else {
        return Fit::Unknown;
    };
    let share = size as f64 / total_bytes as f64;
    if share <= COMFORTABLE {
        Fit::Comfortable
    } else if share <= USABLE {
        Fit::Tight
    } else {
        Fit::TooLarge
    }
}

impl Fit {
    /// The note shown beside a model in the picker.
    pub fn note(self) -> &'static str {
        match self {
            Fit::Comfortable => "fits comfortably",
            Fit::Tight => "tight on this machine",
            Fit::TooLarge => "larger than this machine can hold",
            Fit::Unknown => "",
        }
    }

    /// Whether a choice should be steered away from rather than merely labelled.
    pub fn is_discouraged(self) -> bool {
        matches!(self, Fit::TooLarge)
    }
}

/// Bytes as the size a person would say out loud.
pub fn human_size(bytes: u64) -> String {
    const GB: f64 = (1u64 << 30) as f64;
    const MB: f64 = (1u64 << 20) as f64;
    if bytes as f64 >= GB {
        format!("{:.1} GB", bytes as f64 / GB)
    } else {
        format!("{:.0} MB", bytes as f64 / MB)
    }
}

/// Detected local compute profile used to recommend and auto-configure models.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HardwareProfile {
    pub backend: String,
    pub detail: String,
    pub total_bytes: u64,
    pub usable_bytes: u64,
}

impl HardwareProfile {
    /// Probe the current machine's GPU/unified memory, falling back cleanly to
    /// host RAM so small VMs or containers without GPU drivers still get a safe
    /// CPU-sized recommendation.
    pub fn detect() -> Self {
        if let Ok(offer) = crate::device::hardware::detect(None, None) {
            return Self {
                backend: offer.backend.as_str().to_string(),
                detail: offer.detail,
                total_bytes: offer.total_bytes,
                usable_bytes: offer.usable_bytes,
            };
        }
        let total = total_memory();
        Self {
            backend: "cpu".to_string(),
            detail: "CPU".to_string(),
            total_bytes: total,
            usable_bytes: total / 2,
        }
    }

    pub fn usable_gib(&self) -> f64 {
        self.usable_bytes as f64 / GIB as f64
    }

    /// One-line human summary for `knaix start` and `knaix local setup`.
    pub fn summary(&self) -> String {
        if self.total_bytes > 0 {
            format!(
                "{} ({}) - {:.1} GB usable ({} total)",
                self.detail,
                self.backend,
                self.usable_gib(),
                human_size(self.total_bytes)
            )
        } else {
            format!("{} ({})", self.detail, self.backend)
        }
    }
}

/// A curated open-weight non-reasoning model suited to Kovalent's Node Runtime.
///
/// Ordered from highest capacity to smallest footprint so `recommend_model`
/// picks the strongest model that fits comfortably within usable memory.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct RecommendedModel {
    pub name: &'static str,
    pub ollama_tag: &'static str,
    pub weights_gib: f64,
    pub min_usable_gib: f64,
    pub reason: &'static str,
}

pub const RECOMMENDED_MODELS: &[RecommendedModel] = &[
    RecommendedModel {
        name: "Llama 3.3 70B (Q4_K_M)",
        ollama_tag: "llama3.3:70b",
        weights_gib: 42.5,
        min_usable_gib: 48.0,
        reason: "High-accuracy 70B model for 64+ GB Apple Silicon or multi-GPU EC2 instances",
    },
    RecommendedModel {
        name: "Qwen 2.5 32B (Q4_K_M)",
        ollama_tag: "qwen2.5:32b",
        weights_gib: 19.8,
        min_usable_gib: 24.0,
        reason: "Strong 32B technical model for 36-48 GB unified memory or 32+ GB VRAM",
    },
    RecommendedModel {
        name: "Qwen 2.5 14B (Q4_K_M)",
        ollama_tag: "qwen2.5:14b",
        weights_gib: 9.0,
        min_usable_gib: 12.0,
        reason: "Fast 14B general & coding model; ideal for 24 GB Macs and EC2 g5.xlarge (A10G)",
    },
    RecommendedModel {
        name: "Qwen 2.5 7B (Q4_K_M)",
        ollama_tag: "qwen2.5:7b",
        weights_gib: 4.7,
        min_usable_gib: 6.5,
        reason: "Balanced 7B model for 16 GB laptops and mid-range GPUs",
    },
    RecommendedModel {
        name: "Llama 3.2 3B (Q4_K_M)",
        ollama_tag: "llama3.2:3b",
        weights_gib: 2.0,
        min_usable_gib: 3.2,
        reason: "Lightweight 3B model for 8 GB laptops or CPU-only servers",
    },
    RecommendedModel {
        name: "Qwen 2.5 1.5B (Q4_K_M)",
        ollama_tag: "qwen2.5:1.5b",
        weights_gib: 1.0,
        min_usable_gib: 1.5,
        reason: "Compact 1.5B fallback for memory-constrained VMs and small CPU instances",
    },
];

/// Pick the best open-weight non-reasoning model for this machine's usable
/// memory and compute backend.
///
/// CPU-only hosts are capped at 7B (and 3B below 12 GiB usable) because
/// running 14B-70B on CPU RAM produces sub-token/sec latency even when the
/// weights technically fit.
pub fn recommend_model(usable_bytes: u64, backend: &str) -> &'static RecommendedModel {
    let usable_gib = usable_bytes as f64 / GIB as f64;
    let is_cpu = backend.eq_ignore_ascii_case("cpu");

    let max_weights_gib = if is_cpu {
        if usable_gib >= 12.0 {
            5.0
        } else if usable_gib >= 4.0 {
            2.5
        } else {
            1.5
        }
    } else {
        f64::INFINITY
    };

    RECOMMENDED_MODELS
        .iter()
        .find(|m| usable_gib >= m.min_usable_gib && m.weights_gib <= max_weights_gib)
        .unwrap_or(&RECOMMENDED_MODELS[RECOMMENDED_MODELS.len() - 1])
}

/// Choose the best already-installed local model from a discovered server.
///
/// Prefers an exact or family match for `preferred_tag`; otherwise selects the
/// largest local model whose reported size fits within 85% of `usable_bytes`
/// (or the first local model when the server does not report sizes, as with
/// vLLM, LM Studio, and llama-server).
pub fn select_best_installed(
    models: &[ModelInfo],
    usable_bytes: u64,
    preferred_tag: &str,
) -> Option<String> {
    let local: Vec<&ModelInfo> = models.iter().filter(|m| m.local).collect();
    if local.is_empty() {
        return None;
    }

    let pref_lower = preferred_tag.to_ascii_lowercase();
    if let Some(exact) = local.iter().find(|m| {
        let id = m.id.to_ascii_lowercase();
        id == pref_lower || id == format!("{pref_lower}:latest")
    }) {
        return Some(exact.id.clone());
    }

    let cap = ((usable_bytes as f64) * 0.85) as u64;
    let mut fitting_sized: Vec<&ModelInfo> = local
        .iter()
        .copied()
        .filter(|m| matches!(m.size_bytes, Some(sz) if cap == 0 || sz <= cap))
        .collect();
    if !fitting_sized.is_empty() {
        fitting_sized.sort_by_key(|m| std::cmp::Reverse(m.size_bytes.unwrap_or(0)));
        return Some(fitting_sized[0].id.clone());
    }

    local
        .iter()
        .find(|m| m.size_bytes.is_none())
        .map(|m| m.id.clone())
}

/// Platform-appropriate one-line command to install Ollama.
pub fn ollama_install_command(os: &str) -> &'static str {
    match os {
        "macos" => "brew install ollama",
        "windows" => "winget install Ollama.Ollama",
        _ => "curl -fsSL https://ollama.com/install.sh | sh",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1 << 30;

    #[test]
    fn a_small_model_on_a_big_machine_is_comfortable() {
        assert_eq!(fit(Some(4 * GB), 32 * GB), Fit::Comfortable);
        // Exactly on the line is still comfortable.
        assert_eq!(fit(Some(144 * GB / 10), 32 * GB), Fit::Comfortable);
    }

    #[test]
    fn a_model_filling_most_of_memory_is_tight() {
        assert_eq!(fit(Some(10 * GB), 16 * GB), Fit::Tight);
    }

    #[test]
    fn a_model_larger_than_memory_does_not_fit() {
        assert_eq!(fit(Some(30 * GB), 16 * GB), Fit::TooLarge);
        assert!(fit(Some(30 * GB), 16 * GB).is_discouraged());
    }

    #[test]
    fn recommends_models_by_gpu_and_unified_memory_tiers() {
        // Multi-GPU EC2 g5.12xlarge or 128 GB Mac Studio -> 70B.
        assert_eq!(recommend_model(60 * GB, "cuda").ollama_tag, "llama3.3:70b");
        // 48 GB Mac Studio (~31.6 GiB usable) -> 32B.
        assert_eq!(recommend_model(30 * GB, "metal").ollama_tag, "qwen2.5:32b");
        // AWS EC2 g5.xlarge A10G (24 GB VRAM -> ~21.6 GiB usable) -> 14B.
        assert_eq!(recommend_model(21 * GB, "cuda").ollama_tag, "qwen2.5:14b");
        // 16 GB laptop (~9.2 GiB usable) -> 7B.
        assert_eq!(recommend_model(9 * GB, "metal").ollama_tag, "qwen2.5:7b");
        // 8 GB laptop (~3.6 GiB usable) -> 3B.
        assert_eq!(recommend_model(4 * GB, "metal").ollama_tag, "llama3.2:3b");
        // Tiny 2 GB VM -> 1.5B fallback.
        assert_eq!(recommend_model(2 * GB, "metal").ollama_tag, "qwen2.5:1.5b");
    }

    #[test]
    fn caps_cpu_only_hosts_for_practical_latency() {
        // Large CPU-only EC2 box (64 GB RAM -> 32 GB usable) still caps at 7B.
        assert_eq!(recommend_model(32 * GB, "cpu").ollama_tag, "qwen2.5:7b");
        // Mid CPU box (16 GB RAM -> 8 GB usable) picks 3B.
        assert_eq!(recommend_model(8 * GB, "cpu").ollama_tag, "llama3.2:3b");
        // Small CPU box (4 GB RAM -> 2 GB usable) picks 1.5B.
        assert_eq!(recommend_model(2 * GB, "cpu").ollama_tag, "qwen2.5:1.5b");
    }

    #[test]
    fn selects_best_installed_model_respecting_preference_and_fit() {
        let models = vec![
            ModelInfo {
                id: "llama3.3:70b".into(),
                size_bytes: Some(42 * GB),
                local: true,
            },
            ModelInfo {
                id: "qwen2.5:14b".into(),
                size_bytes: Some(9 * GB),
                local: true,
            },
            ModelInfo {
                id: "llama3.2:3b".into(),
                size_bytes: Some(2 * GB),
                local: true,
            },
        ];
        // Prefers exact match when installed.
        assert_eq!(
            select_best_installed(&models, 20 * GB, "qwen2.5:14b").as_deref(),
            Some("qwen2.5:14b")
        );
        // Without exact match, picks largest fitting model (skips 70B on 20 GiB).
        assert_eq!(
            select_best_installed(&models, 20 * GB, "gemma3:12b").as_deref(),
            Some("qwen2.5:14b")
        );
        // Unmeasured models (vLLM / LM Studio) still resolve cleanly.
        let unmeasured = vec![ModelInfo::unmeasured("meta-llama/Llama-3.1-8B".into())];
        assert_eq!(
            select_best_installed(&unmeasured, 16 * GB, "qwen2.5:14b").as_deref(),
            Some("meta-llama/Llama-3.1-8B")
        );
        // Empty or hosted-only returns None.
        assert_eq!(select_best_installed(&[], 16 * GB, "qwen2.5:7b"), None);
    }

    #[test]
    fn formats_hardware_profile_and_install_commands() {
        let p = HardwareProfile {
            backend: "cuda".into(),
            detail: "NVIDIA A10G".into(),
            total_bytes: 24 * GB,
            usable_bytes: 21 * GB,
        };
        assert!(p.summary().contains("NVIDIA A10G (cuda)"));
        assert!((p.usable_gib() - 21.0).abs() < 0.01);
        let zero = HardwareProfile {
            backend: "cpu".into(),
            detail: "CPU".into(),
            total_bytes: 0,
            usable_bytes: 0,
        };
        assert_eq!(zero.summary(), "CPU (cpu)");
        let _ = HardwareProfile::detect();
        assert_eq!(ollama_install_command("macos"), "brew install ollama");
        assert!(ollama_install_command("linux").contains("ollama.com/install.sh"));
        assert!(ollama_install_command("windows").contains("winget"));
    }

    #[test]
    fn an_unmeasured_model_is_not_judged() {
        // Only Ollama reports sizes. Everywhere else, saying nothing beats
        // guessing at a number the server never gave.
        assert_eq!(fit(None, 32 * GB), Fit::Unknown);
        assert_eq!(fit(Some(4 * GB), 0), Fit::Unknown);
        assert!(Fit::Unknown.note().is_empty());
        assert!(!Fit::Unknown.is_discouraged());
    }

    #[test]
    fn sizes_read_the_way_they_are_spoken() {
        assert_eq!(human_size(9_608_350_718), "8.9 GB");
        assert_eq!(human_size(367), "0 MB");
        assert_eq!(human_size(6_594_474_711), "6.1 GB");
    }

    #[test]
    fn this_machine_reports_some_memory() {
        // A machine running the test suite has memory; a zero here means the
        // probe failed and every model would come back Unknown.
        assert!(total_memory() > 0);
    }
}
