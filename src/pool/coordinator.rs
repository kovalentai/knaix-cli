//! Local LAN coordinator HTTP server (`GET /health`, `POST /enroll`,
//! `POST /heartbeat`, `DELETE /devices/{id}`) for ADR 0016.
//!
//! Authentication:
//! - `/enroll`: HMAC-SHA256 (`X-Knaix-Signature`) over raw request body bytes
//!   using the coordinator's active, non-expired pairing window secret.
//! - `/heartbeat` and `DELETE /devices/{id}`: per-device bearer token
//!   (`Authorization: Bearer kvl_...`) matched by SHA-256 hash.

use crate::pool::crypto::{hmac_verify, random_token, sha256_hex};
use crate::pool::net::parse_lan_endpoint;
use crate::pool::planner::{parse_build_number, MIN_SAFE_LLAMA_BUILD};
use crate::pool::state::{
    load_coordinator, now_unix, save_coordinator, CoordinatorState, PoolDevice,
};
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

const MAX_FAILED_CODE_ATTEMPTS: u32 = 5;

pub struct SharedCoordinator {
    pub state: Mutex<CoordinatorState>,
    /// Tracks consecutive failed short-code pairing attempts for the active
    /// pairing secret so a 40-bit LAN code cannot be brute-forced.
    code_failures: Mutex<(Option<String>, u32)>,
    /// When true, mutations are flushed to `~/.knaix/pool/coordinator.json`.
    pub persist: bool,
}

impl SharedCoordinator {
    pub fn new(state: CoordinatorState, persist: bool) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(state),
            code_failures: Mutex::new((None, 0)),
            persist,
        })
    }

    /// Reconcile fields that external CLI invocations (`pool pair`,
    /// `pool pair --revoke`, `pool init`, `pool stop`, `pool leave`) update on
    /// disk so a long-lived daemon never uses a stale pairing secret, resurrects
    /// a revoked window, or overwrites `daemon_pid`.
    ///
    /// Returns `false` when `persist` is enabled and `coordinator.json` has been
    /// removed from disk (`knaix pool leave --coordinator`).
    fn sync_external_fields_locked(&self, state: &mut CoordinatorState) -> bool {
        if !self.persist {
            return true;
        }
        match load_coordinator() {
            Ok(Some(disk)) => {
                state.pairing = disk.pairing;
                state.daemon_pid = disk.daemon_pid;
                state.name = disk.name;
                state.listen_addr = disk.listen_addr;
                true
            }
            Ok(None) => false,
            Err(_) => true,
        }
    }

    fn persist_locked(&self, state: &mut CoordinatorState) {
        if self.persist && self.sync_external_fields_locked(state) {
            let _ = save_coordinator(state);
        }
    }
}

#[derive(Deserialize)]
pub struct EnrollRequest {
    pub name: String,
    pub endpoint: String,
    pub backend: String,
    pub llama_build: String,
    pub total_memory_bytes: u64,
    pub usable_memory_bytes: u64,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct EnrollResponse {
    pub device_id: String,
    pub token: String,
    pub pool_id: String,
    pub coord_build: String,
    #[serde(default)]
    pub key_id: String,
    #[serde(default)]
    pub public_pem: String,
}

#[derive(Deserialize)]
pub struct HeartbeatRequest {
    pub endpoint: String,
    pub backend: String,
    pub llama_build: String,
    pub total_memory_bytes: u64,
    pub usable_memory_bytes: u64,
}

/// Build the local coordinator axum router.
pub fn build_router(shared: Arc<SharedCoordinator>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/enroll", post(enroll))
        .route("/heartbeat", post(heartbeat))
        .route("/devices/{id}", delete(remove_device))
        .with_state(shared)
}

async fn health(State(shared): State<Arc<SharedCoordinator>>) -> (StatusCode, Json<Value>) {
    let st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    (
        StatusCode::OK,
        Json(json!({
            "status": "ok",
            "pool_id": st.pool_id,
            "name": st.name,
            "key_id": st.key_id,
            "coord_build": st.coord_build,
            "devices": st.devices.len(),
        })),
    )
}

async fn enroll(
    State(shared): State<Arc<SharedCoordinator>>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    let sig = match headers
        .get("x-knaix-signature")
        .and_then(|v| v.to_str().ok())
    {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "Missing X-Knaix-Signature header" })),
            );
        }
    };

    let req: EnrollRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Invalid enrollment JSON payload" })),
            );
        }
    };

    if req.name.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Device name is required" })),
        );
    }
    if let Err(err) = parse_lan_endpoint(&req.endpoint) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        );
    }

    let now = now_unix();
    let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    if !shared.sync_external_fields_locked(&mut st) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "Local pool coordinator state was removed" })),
        );
    }
    let pairing = match &st.pairing {
        Some(p) if p.exp >= now as i64 => p,
        _ => {
            return (
                StatusCode::FORBIDDEN,
                Json(
                    json!({ "error": "Pairing window is closed or expired; run 'knaix pool pair' on the coordinator" }),
                ),
            );
        }
    };

    let pairing_mode = headers
        .get("x-knaix-pairing-mode")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("token");

    if pairing_mode == "code" {
        let Some(code) = pairing.code.as_deref() else {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "error": "Short pairing codes are not active on this coordinator; run 'knaix pool pair' or use the full pairing token"
                })),
            );
        };
        if !hmac_verify(code, &body, &sig) {
            let mut tracker = shared
                .code_failures
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if tracker.0.as_deref() != Some(pairing.secret.as_str()) {
                *tracker = (Some(pairing.secret.clone()), 0);
            }
            tracker.1 += 1;
            if tracker.1 >= MAX_FAILED_CODE_ATTEMPTS {
                st.pairing = None;
                shared.persist_locked(&mut st);
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({
                        "error": "Too many failed pairing code attempts; pairing window closed. Run 'knaix pool pair' on the coordinator"
                    })),
                );
            }
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "Invalid pairing code" })),
            );
        }
    } else if !hmac_verify(&pairing.secret, &body, &sig) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "Invalid pairing signature" })),
        );
    }

    let token = match random_token("kvl_") {
        Ok(t) => t,
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Could not mint device token" })),
            );
        }
    };
    let device_id = match random_token("dev-") {
        Ok(raw) => raw[..20].to_string(),
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Could not mint device id" })),
            );
        }
    };

    let device = PoolDevice {
        device_id: device_id.clone(),
        name: req.name.trim().to_string(),
        token_hash: sha256_hex(token.as_bytes()),
        endpoint: req.endpoint.trim().to_string(),
        backend: req.backend.trim().to_string(),
        llama_build: req.llama_build.trim().to_string(),
        total_memory_bytes: req.total_memory_bytes,
        usable_memory_bytes: req.usable_memory_bytes,
        rtt_ms: None,
        last_seen_at: now,
        enrolled_at: now,
    };

    // Re-enrolling a machine on the same gateway endpoint replaces its stale
    // device entry so `knaix pool ping` does not hit an obsolete device_id.
    st.devices.retain(|d| d.endpoint != device.endpoint);
    st.devices.push(device);
    st.plan_version += 1;
    let pool_id = st.pool_id.clone();
    let coord_build = st.coord_build.clone();
    let key_id = st.key_id.clone();
    let public_pem = st.public_pem.clone();
    shared.persist_locked(&mut st);

    (
        StatusCode::CREATED,
        Json(json!(EnrollResponse {
            device_id,
            token,
            pool_id,
            coord_build,
            key_id,
            public_pem,
        })),
    )
}

fn bearer_hash(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get("authorization")?.to_str().ok()?;
    let token = raw.strip_prefix("Bearer ")?.trim();
    if token.is_empty() {
        return None;
    }
    Some(sha256_hex(token.as_bytes()))
}

async fn heartbeat(
    State(shared): State<Arc<SharedCoordinator>>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    let hash = match bearer_hash(&headers) {
        Some(h) => h,
        None => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "Missing Bearer device token" })),
            );
        }
    };

    let req: HeartbeatRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Invalid heartbeat JSON payload" })),
            );
        }
    };

    if let Err(err) = parse_lan_endpoint(&req.endpoint) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        );
    }

    let now = now_unix();
    let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    let coord_build = st.coord_build.clone();

    let Some(dev) = st.devices.iter_mut().find(|d| d.token_hash == hash) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "Unknown device token" })),
        );
    };

    dev.endpoint = req.endpoint.trim().to_string();
    dev.backend = req.backend.trim().to_string();
    dev.llama_build = req.llama_build.trim().to_string();
    dev.total_memory_bytes = req.total_memory_bytes;
    dev.usable_memory_bytes = req.usable_memory_bytes;
    dev.last_seen_at = now;

    let mut warnings = Vec::new();
    match parse_build_number(&dev.llama_build) {
        Some(n) if n >= MIN_SAFE_LLAMA_BUILD => {}
        _ => warnings.push(format!(
            "Worker build '{}' is below safe floor {}",
            dev.llama_build, MIN_SAFE_LLAMA_BUILD
        )),
    }
    if dev.llama_build != coord_build {
        warnings.push(format!(
            "Worker build '{}' differs from coordinator build '{}'",
            dev.llama_build, coord_build
        ));
    }

    shared.persist_locked(&mut st);
    (
        StatusCode::OK,
        Json(json!({ "ok": true, "warnings": warnings })),
    )
}

async fn remove_device(
    State(shared): State<Arc<SharedCoordinator>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> (StatusCode, Json<Value>) {
    let hash = match bearer_hash(&headers) {
        Some(h) => h,
        None => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "Missing Bearer device token" })),
            );
        }
    };

    let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    let idx = st
        .devices
        .iter()
        .position(|d| d.device_id == id && d.token_hash == hash);

    match idx {
        Some(i) => {
            st.devices.remove(i);
            st.plan_version += 1;
            shared.persist_locked(&mut st);
            (StatusCode::OK, Json(json!({ "removed": true })))
        }
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Device not found or token mismatch" })),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pool::crypto::hmac_sign;
    use crate::pool::state::PairingWindow;
    use tokio::net::TcpListener;

    async fn spawn_test_coord(pairing: Option<PairingWindow>) -> (String, Arc<SharedCoordinator>) {
        let state = CoordinatorState {
            pool_id: "pool-test".into(),
            name: "desk-pool".into(),
            listen_addr: "127.0.0.1:0".into(),
            key_id: "1111111111111111".into(),
            public_pem: "PEM".into(),
            coord_build: "11669-620d222".into(),
            plan_version: 1,
            pairing,
            devices: vec![],
            daemon_pid: None,
            created_at: now_unix(),
        };
        let shared = SharedCoordinator::new(state, false);
        let app = build_router(shared.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), shared)
    }

    #[tokio::test]
    async fn full_enroll_heartbeat_and_unenroll_lifecycle_enforces_hmac_and_lan_rules() {
        let secret = "a".repeat(64);
        let (base, shared) = spawn_test_coord(Some(PairingWindow {
            secret: secret.clone(),
            code: Some("ABCD-2345".into()),
            exp: now_unix() as i64 + 600,
        }))
        .await;
        let client = reqwest::Client::new();

        // Health
        let health: Value = client
            .get(format!("{base}/health"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(health["status"], "ok");
        assert_eq!(health["devices"], 0);

        // Missing signature -> 401
        let res = client
            .post(format!("{base}/enroll"))
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        // Bad JSON -> 400
        let res = client
            .post(format!("{base}/enroll"))
            .header("x-knaix-signature", "abc")
            .body("not-json")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);

        // Blank name -> 400
        let blank_body = serde_json::to_vec(&json!({
            "name": "   ",
            "endpoint": "192.168.1.50:50052",
            "backend": "metal",
            "llama_build": "11669-620d222",
            "total_memory_bytes": 32_u64 << 30,
            "usable_memory_bytes": 24_u64 << 30,
        }))
        .unwrap();
        let res = client
            .post(format!("{base}/enroll"))
            .header("x-knaix-signature", hmac_sign(&secret, &blank_body))
            .body(blank_body)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);

        // Public IP -> 400 (fail closed)
        let pub_body = serde_json::to_vec(&json!({
            "name": "evil",
            "endpoint": "8.8.8.8:50052",
            "backend": "cuda",
            "llama_build": "11669-620d222",
            "total_memory_bytes": 32_u64 << 30,
            "usable_memory_bytes": 24_u64 << 30,
        }))
        .unwrap();
        let res = client
            .post(format!("{base}/enroll"))
            .header("x-knaix-signature", hmac_sign(&secret, &pub_body))
            .body(pub_body)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);

        // Valid payload with wrong signature -> 401
        let good_body = serde_json::to_vec(&json!({
            "name": "mac-studio",
            "endpoint": "192.168.1.50:50052",
            "backend": "metal",
            "llama_build": "11669-620d222",
            "total_memory_bytes": 64_u64 << 30,
            "usable_memory_bytes": 48_u64 << 30,
        }))
        .unwrap();
        let res = client
            .post(format!("{base}/enroll"))
            .header("x-knaix-signature", "00".repeat(32))
            .body(good_body.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        // Valid enrollment -> 201
        let res = client
            .post(format!("{base}/enroll"))
            .header("x-knaix-signature", hmac_sign(&secret, &good_body))
            .body(good_body.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CREATED);
        let enrolled: EnrollResponse = res.json().await.unwrap();
        assert!(enrolled.token.starts_with("kvl_"));
        assert_eq!(enrolled.pool_id, "pool-test");

        // Heartbeat checks: missing auth, bad JSON, public IP, unknown token, valid with build warning.
        assert_eq!(
            client
                .post(format!("{base}/heartbeat"))
                .body("{}")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            client
                .post(format!("{base}/heartbeat"))
                .header("authorization", format!("Bearer {}", enrolled.token))
                .body("bad")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            client
                .post(format!("{base}/heartbeat"))
                .header("authorization", format!("Bearer {}", enrolled.token))
                .json(&json!({
                    "endpoint": "8.8.8.8:50052",
                    "backend": "metal",
                    "llama_build": "11669-620d222",
                    "total_memory_bytes": 64_u64 << 30,
                    "usable_memory_bytes": 48_u64 << 30,
                }))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            client
                .post(format!("{base}/heartbeat"))
                .header("authorization", "Bearer kvl_wrong")
                .json(&json!({
                    "endpoint": "192.168.1.50:50052",
                    "backend": "metal",
                    "llama_build": "11669-620d222",
                    "total_memory_bytes": 64_u64 << 30,
                    "usable_memory_bytes": 48_u64 << 30,
                }))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let hb: Value = client
            .post(format!("{base}/heartbeat"))
            .header("authorization", format!("Bearer {}", enrolled.token))
            .json(&json!({
                "endpoint": "192.168.1.50:50052",
                "backend": "metal",
                "llama_build": "9000-old",
                "total_memory_bytes": 64_u64 << 30,
                "usable_memory_bytes": 48_u64 << 30,
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(hb["ok"], true);
        assert_eq!(hb["warnings"].as_array().unwrap().len(), 2);

        // Delete checks: missing auth, wrong id, valid delete.
        assert_eq!(
            client
                .delete(format!("{base}/devices/{}", enrolled.device_id))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            client
                .delete(format!("{base}/devices/wrong-id"))
                .header("authorization", format!("Bearer {}", enrolled.token))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        let del = client
            .delete(format!("{base}/devices/{}", enrolled.device_id))
            .header("authorization", format!("Bearer {}", enrolled.token))
            .send()
            .await
            .unwrap();
        assert_eq!(del.status(), StatusCode::OK);
        assert_eq!(shared.state.lock().unwrap().devices.len(), 0);

        // Closing pairing window -> 403 on enroll.
        shared.state.lock().unwrap().pairing = None;
        let closed = client
            .post(format!("{base}/enroll"))
            .header("x-knaix-signature", hmac_sign(&secret, &good_body))
            .body(good_body)
            .send()
            .await
            .unwrap();
        assert_eq!(closed.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn sync_external_fields_picks_up_disk_revoke_and_removal() {
        let _guard = crate::pool::state::POOL_ENV_LOCK.lock().unwrap();
        let tmp = std::env::temp_dir().join(format!("knaix-coord-sync-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::env::set_var("KNAIX_POOL_DIR", &tmp);

        let mut initial = CoordinatorState {
            pool_id: "pool-sync".into(),
            name: "sync-test".into(),
            listen_addr: "127.0.0.1:50055".into(),
            key_id: "k1".into(),
            public_pem: "PEM".into(),
            coord_build: "11669-620d222".into(),
            plan_version: 1,
            pairing: Some(crate::pool::state::PairingWindow {
                secret: "a".repeat(64),
                code: Some("WXYZ-6789".into()),
                exp: now_unix() as i64 + 600,
            }),
            devices: vec![],
            daemon_pid: None,
            created_at: now_unix(),
        };
        save_coordinator(&initial).unwrap();
        let shared = SharedCoordinator::new(initial.clone(), true);

        // External revoke + PID write on disk must sync into daemon memory and
        // never be overwritten by persist_locked.
        initial.pairing = None;
        initial.daemon_pid = Some(99999);
        save_coordinator(&initial).unwrap();

        {
            let mut st = shared.state.lock().unwrap();
            assert!(shared.sync_external_fields_locked(&mut st));
            assert!(st.pairing.is_none());
            assert_eq!(st.daemon_pid, Some(99999));
            shared.persist_locked(&mut st);
        }
        let disk = load_coordinator().unwrap().unwrap();
        assert!(disk.pairing.is_none());
        assert_eq!(disk.daemon_pid, Some(99999));

        // Removing coordinator.json stops persist_locked from recreating it.
        crate::pool::state::remove_coordinator().unwrap();
        {
            let mut st = shared.state.lock().unwrap();
            assert!(!shared.sync_external_fields_locked(&mut st));
            shared.persist_locked(&mut st);
        }
        assert!(load_coordinator().unwrap().is_none());

        std::env::remove_var("KNAIX_POOL_DIR");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn short_code_enrollment_verifies_and_locks_out_after_five_failures() {
        let client = reqwest::Client::new();
        let body = serde_json::to_vec(&json!({
            "name": "win-pc",
            "endpoint": "192.168.1.40:50052",
            "backend": "cuda",
            "llama_build": "11669-620d222",
            "total_memory_bytes": 24 * 1024 * 1024 * 1024u64,
            "usable_memory_bytes": 20 * 1024 * 1024 * 1024u64,
        }))
        .unwrap();

        // Coordinator with no short code active refuses code-mode enrollment with 403.
        let (no_code_base, _) = spawn_test_coord(Some(PairingWindow {
            secret: "b".repeat(64),
            code: None,
            exp: now_unix() as i64 + 600,
        }))
        .await;
        let res = client
            .post(format!("{no_code_base}/enroll"))
            .header(
                "x-knaix-signature",
                crate::pool::crypto::hmac_sign("ABCD-2345", &body),
            )
            .header("x-knaix-pairing-mode", "code")
            .body(body.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);

        // Valid short code succeeds and returns key_id + public_pem.
        let (base, shared) = spawn_test_coord(Some(PairingWindow {
            secret: "c".repeat(64),
            code: Some("ABCD-2345".into()),
            exp: now_unix() as i64 + 600,
        }))
        .await;
        let ok = client
            .post(format!("{base}/enroll"))
            .header(
                "x-knaix-signature",
                crate::pool::crypto::hmac_sign("ABCD-2345", &body),
            )
            .header("x-knaix-pairing-mode", "code")
            .body(body.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::CREATED);
        let enrolled: EnrollResponse = ok.json().await.unwrap();
        assert!(!enrolled.key_id.is_empty());
        assert!(!enrolled.public_pem.is_empty());

        // Re-enrolling the same endpoint replaces the old entry instead of
        // leaving a duplicate device_id behind.
        let ok2 = client
            .post(format!("{base}/enroll"))
            .header(
                "x-knaix-signature",
                crate::pool::crypto::hmac_sign("ABCD-2345", &body),
            )
            .header("x-knaix-pairing-mode", "code")
            .body(body.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(ok2.status(), StatusCode::CREATED);
        let enrolled2: EnrollResponse = ok2.json().await.unwrap();
        assert_ne!(enrolled2.device_id, enrolled.device_id);
        {
            let st = shared.state.lock().unwrap();
            assert_eq!(st.devices.len(), 1);
            assert_eq!(st.devices[0].device_id, enrolled2.device_id);
        }

        // Four wrong codes return 401; the fifth closes the pairing window with 403.
        let bad_sig = crate::pool::crypto::hmac_sign("WXYZ-6789", &body);
        for attempt in 1..=4 {
            let r = client
                .post(format!("{base}/enroll"))
                .header("x-knaix-signature", &bad_sig)
                .header("x-knaix-pairing-mode", "code")
                .body(body.clone())
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "attempt {attempt}");
        }
        let locked = client
            .post(format!("{base}/enroll"))
            .header("x-knaix-signature", &bad_sig)
            .header("x-knaix-pairing-mode", "code")
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(locked.status(), StatusCode::FORBIDDEN);
        assert!(shared.state.lock().unwrap().pairing.is_none());
    }
}
