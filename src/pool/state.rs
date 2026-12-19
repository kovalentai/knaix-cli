//! Private persistent state for local LAN compute pools (`~/.knaix/pool/`).
//!
//! Written atomically with `0o600` file permissions inside a `0o700` directory,
//! completely separate from hosted device state (`~/.knaix/device.json`).

use crate::fs_util::{create_private_dir, write_private};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

/// Directory holding local pool state (`~/.knaix/pool`, or `KNAIX_POOL_DIR` in tests).
pub fn pool_dir() -> Result<PathBuf> {
    let dir = match std::env::var_os("KNAIX_POOL_DIR") {
        Some(raw) if !raw.is_empty() => PathBuf::from(raw),
        _ => {
            let mut p = crate::config::get_config_path();
            p.pop();
            p.join("pool")
        }
    };
    create_private_dir(&dir)?;
    Ok(dir)
}

pub fn now_unix() -> u64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs(),
        Err(_) => 0,
    }
}

/// Active short-lived enrollment window on the coordinator.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PairingWindow {
    /// Raw hex enrollment secret used to verify enrollment HMACs.
    pub secret: String,
    /// Optional short human-typable pairing code (`XXXX-XXXX`) for LAN joins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub exp: i64,
}

/// One worker machine enrolled in this local LAN pool.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct PoolDevice {
    pub device_id: String,
    pub name: String,
    /// SHA-256 hex digest of the worker's `kvl_` heartbeat token.
    pub token_hash: String,
    /// Worker `KVRPC/1` gateway address (`ip:port`).
    pub endpoint: String,
    pub backend: String,
    pub llama_build: String,
    pub total_memory_bytes: u64,
    pub usable_memory_bytes: u64,
    #[serde(default)]
    pub rtt_ms: Option<f64>,
    pub last_seen_at: u64,
    pub enrolled_at: u64,
}

/// Local coordinator state (`~/.knaix/pool/coordinator.json`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CoordinatorState {
    pub pool_id: String,
    pub name: String,
    pub listen_addr: String,
    pub key_id: String,
    pub public_pem: String,
    pub coord_build: String,
    pub plan_version: i64,
    #[serde(default)]
    pub pairing: Option<PairingWindow>,
    #[serde(default)]
    pub devices: Vec<PoolDevice>,
    /// PID of the background coordinator spawned by `knaix pool init --daemon`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_pid: Option<u32>,
    pub created_at: u64,
}

/// Local worker state (`~/.knaix/pool/worker.json`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerState {
    pub device_id: String,
    pub name: String,
    pub coordinator_addr: String,
    /// `kvl_...` heartbeat/unenroll bearer token.
    pub token: String,
    pub key_id: String,
    pub public_pem: String,
    pub gateway_port: u16,
    pub backend: String,
    #[serde(default)]
    pub max_memory_bytes: Option<u64>,
    pub enrolled_at: u64,
}

pub fn coordinator_state_path() -> Result<PathBuf> {
    Ok(pool_dir()?.join("coordinator.json"))
}

pub fn coordinator_log_path() -> Result<PathBuf> {
    Ok(pool_dir()?.join("coordinator.log"))
}

pub fn coordinator_pid_path() -> Result<PathBuf> {
    Ok(pool_dir()?.join("coordinator.pid"))
}

pub fn save_coordinator_pid(pid: u32) -> Result<PathBuf> {
    let path = coordinator_pid_path()?;
    write_private(&path, format!("{pid}\n").as_bytes())?;
    Ok(path)
}

pub fn load_coordinator_pid() -> Result<Option<u32>> {
    let path = coordinator_pid_path()?;
    if !path.exists() {
        return Ok(None);
    }
    let raw =
        fs::read_to_string(&path).with_context(|| format!("Could not read {}", path.display()))?;
    Ok(raw.trim().parse::<u32>().ok())
}

pub fn remove_coordinator_pid() -> Result<()> {
    let path = coordinator_pid_path()?;
    if path.exists() {
        let _ = fs::remove_file(&path);
    }
    Ok(())
}

pub fn coordinator_key_path() -> Result<PathBuf> {
    Ok(pool_dir()?.join("coordinator.key"))
}

pub fn worker_state_path() -> Result<PathBuf> {
    Ok(pool_dir()?.join("worker.json"))
}

pub fn worker_log_path() -> Result<PathBuf> {
    Ok(pool_dir()?.join("worker.log"))
}

pub fn worker_pid_path() -> Result<PathBuf> {
    Ok(pool_dir()?.join("worker.pid"))
}

pub fn save_worker_pid(pid: u32) -> Result<PathBuf> {
    let path = worker_pid_path()?;
    write_private(&path, format!("{pid}\n").as_bytes())?;
    Ok(path)
}

pub fn load_worker_pid() -> Result<Option<u32>> {
    let path = worker_pid_path()?;
    if !path.exists() {
        return Ok(None);
    }
    let raw =
        fs::read_to_string(&path).with_context(|| format!("Could not read {}", path.display()))?;
    Ok(raw.trim().parse::<u32>().ok())
}

pub fn remove_worker_pid() -> Result<()> {
    let path = worker_pid_path()?;
    if path.exists() {
        let _ = fs::remove_file(&path);
    }
    Ok(())
}

pub fn save_coordinator_key(pkcs8_der: &[u8]) -> Result<PathBuf> {
    let path = coordinator_key_path()?;
    write_private(&path, pkcs8_der)?;
    Ok(path)
}

pub fn load_coordinator_key() -> Result<Vec<u8>> {
    let path = coordinator_key_path()?;
    fs::read(&path).with_context(|| format!("Could not read coordinator key at {}", path.display()))
}

pub fn save_coordinator(state: &CoordinatorState) -> Result<PathBuf> {
    let path = coordinator_state_path()?;
    let bytes =
        serde_json::to_vec_pretty(state).context("Could not serialize coordinator state")?;
    write_private(&path, &bytes)?;
    Ok(path)
}

pub fn load_coordinator() -> Result<Option<CoordinatorState>> {
    let path = coordinator_state_path()?;
    if !path.exists() {
        return Ok(None);
    }
    let bytes = fs::read(&path).with_context(|| format!("Could not read {}", path.display()))?;
    let state: CoordinatorState = serde_json::from_slice(&bytes)
        .with_context(|| format!("Invalid JSON in {}", path.display()))?;
    Ok(Some(state))
}

pub fn remove_coordinator() -> Result<bool> {
    let state = coordinator_state_path()?;
    let key = coordinator_key_path()?;
    let pid = coordinator_pid_path()?;
    let mut removed = false;
    if state.exists() {
        fs::remove_file(&state)?;
        removed = true;
    }
    if key.exists() {
        fs::remove_file(&key)?;
        removed = true;
    }
    if pid.exists() {
        fs::remove_file(&pid)?;
        removed = true;
    }
    Ok(removed)
}

pub fn save_worker(state: &WorkerState) -> Result<PathBuf> {
    let path = worker_state_path()?;
    let bytes = serde_json::to_vec_pretty(state).context("Could not serialize worker state")?;
    write_private(&path, &bytes)?;
    Ok(path)
}

pub fn load_worker() -> Result<Option<WorkerState>> {
    let path = worker_state_path()?;
    if !path.exists() {
        return Ok(None);
    }
    let bytes = fs::read(&path).with_context(|| format!("Could not read {}", path.display()))?;
    let state: WorkerState = serde_json::from_slice(&bytes)
        .with_context(|| format!("Invalid JSON in {}", path.display()))?;
    Ok(Some(state))
}

pub fn remove_worker() -> Result<bool> {
    let path = worker_state_path()?;
    let pid = worker_pid_path()?;
    let mut removed = false;
    if path.exists() {
        fs::remove_file(&path)?;
        removed = true;
    }
    if pid.exists() {
        fs::remove_file(&pid)?;
        removed = true;
    }
    Ok(removed)
}

#[cfg(test)]
pub static POOL_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coordinator_and_worker_state_round_trip_and_clean_up() {
        let _guard = POOL_ENV_LOCK.lock().unwrap();
        let tmp = std::env::temp_dir().join(format!("knaix-pool-state-{}", now_unix()));
        std::env::set_var("KNAIX_POOL_DIR", &tmp);

        assert!(load_coordinator().unwrap().is_none());
        assert!(load_worker().unwrap().is_none());
        assert!(!remove_coordinator().unwrap());
        assert!(!remove_worker().unwrap());

        save_coordinator_key(b"secret-der").unwrap();
        assert_eq!(load_coordinator_key().unwrap(), b"secret-der");

        let coord = CoordinatorState {
            pool_id: "pool-1".into(),
            name: "home-lan".into(),
            listen_addr: "192.168.1.10:50055".into(),
            key_id: "1111111111111111".into(),
            public_pem: "PEM".into(),
            coord_build: "11669-620d222".into(),
            plan_version: 1,
            pairing: Some(PairingWindow {
                secret: "a".repeat(64),
                code: Some("ABCD-2345".into()),
                exp: 2_000_000_000,
            }),
            devices: vec![],
            daemon_pid: None,
            created_at: 1_760_000_000,
        };
        save_coordinator(&coord).unwrap();
        assert_eq!(load_coordinator().unwrap().unwrap(), coord);
        assert_eq!(load_coordinator_pid().unwrap(), None);
        save_coordinator_pid(42424).unwrap();
        assert_eq!(load_coordinator_pid().unwrap(), Some(42424));
        remove_coordinator_pid().unwrap();
        assert_eq!(load_coordinator_pid().unwrap(), None);
        save_coordinator_pid(42425).unwrap();
        assert!(remove_coordinator().unwrap());
        assert!(load_coordinator().unwrap().is_none());
        assert!(load_coordinator_pid().unwrap().is_none());
        assert!(load_coordinator_key().is_err());

        let worker = WorkerState {
            device_id: "dev-1".into(),
            name: "studio".into(),
            coordinator_addr: "192.168.1.10:50055".into(),
            token: "kvl_abc".into(),
            key_id: "1111111111111111".into(),
            public_pem: "PEM".into(),
            gateway_port: 50052,
            backend: "metal".into(),
            max_memory_bytes: None,
            enrolled_at: 1_760_000_000,
        };
        save_worker(&worker).unwrap();
        assert_eq!(load_worker().unwrap().unwrap(), worker);
        assert_eq!(load_worker_pid().unwrap(), None);
        save_worker_pid(51515).unwrap();
        assert_eq!(load_worker_pid().unwrap(), Some(51515));
        remove_worker_pid().unwrap();
        assert_eq!(load_worker_pid().unwrap(), None);
        save_worker_pid(51516).unwrap();
        assert!(remove_worker().unwrap());
        assert!(load_worker().unwrap().is_none());
        assert!(load_worker_pid().unwrap().is_none());

        std::env::remove_var("KNAIX_POOL_DIR");
        let _ = fs::remove_dir_all(&tmp);
    }
}
