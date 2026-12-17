//! `knaix node`: non-interactive self-hosted EC2/EKS/Linux node enrollment
//! and per-node mesh-signed lifecycle management (ADR 0018).
//!
//! Operators mint short-lived, bounded-use enrollment tokens (`kvne_...`) with
//! `knaix node token create`. Infrastructure automation (Terraform user-data,
//! Packer AMIs, or Kubernetes pod entrypoints) exchanges that token via
//! `knaix node enroll` without embedding a human session JWT, then runs
//! `knaix node run` to maintain HMAC-SHA256 signed heartbeats and clean
//! `SIGTERM` deregistration.

use crate::exit::{Code, WithCode};
use crate::fs_util::{hex_encode, write_private};
use crate::nodes::KnaixContext;
use anyhow::{anyhow, Context, Result};
use clap::{Args, Subcommand, ValueEnum};
use colored::*;
use comfy_table::{presets::UTF8_FULL_CONDENSED, Cell, Color, ContentArrangement, Table};
use ring::hmac;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const ENROLLMENT_TOKEN_PREFIX: &str = "kvne_";
const ENROLLMENT_TOKEN_ENV: &str = "KNAIX_ENROLLMENT_TOKEN";
const STATE_FILENAME: &str = "enrolled-node.json";

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeRuntimeKind {
    #[value(name = "self-hosted")]
    SelfHosted,
    #[value(name = "self-hosted-ec2", alias = "ec2")]
    Ec2,
    #[value(name = "self-hosted-eks", alias = "eks")]
    Eks,
    #[value(name = "self-hosted-linux", alias = "linux")]
    Linux,
}

impl NodeRuntimeKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            NodeRuntimeKind::SelfHosted => "self-hosted",
            NodeRuntimeKind::Ec2 => "self-hosted-ec2",
            NodeRuntimeKind::Eks => "self-hosted-eks",
            NodeRuntimeKind::Linux => "self-hosted-linux",
        }
    }

    pub fn detect_default() -> Self {
        if std::env::var_os("KUBERNETES_SERVICE_HOST").is_some() {
            NodeRuntimeKind::Eks
        } else {
            NodeRuntimeKind::SelfHosted
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TailscaleEnrollMode {
    /// Use Control Plane managed or BYOT Tailscale metadata
    #[default]
    Auto,
    /// Networking is handled by a Tailscale sidecar container (EKS / Kubernetes)
    Sidecar,
    /// Skip Tailscale enrollment metadata
    Skip,
}

impl TailscaleEnrollMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            TailscaleEnrollMode::Auto => "auto",
            TailscaleEnrollMode::Sidecar => "sidecar",
            TailscaleEnrollMode::Skip => "skip",
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeHealthStatus {
    Healthy,
    Degraded,
    Unhealthy,
}

impl NodeHealthStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            NodeHealthStatus::Healthy => "healthy",
            NodeHealthStatus::Degraded => "degraded",
            NodeHealthStatus::Unhealthy => "unhealthy",
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum NodeAction {
    /// Manage short-lived enrollment tokens (kvne_...) for EC2/EKS automation
    Token {
        #[clap(subcommand)]
        action: NodeTokenAction,
    },

    /// Enroll this EC2 instance, EKS pod, or Linux host non-interactively
    Enroll(Box<NodeEnrollArgs>),

    /// Run the per-node mesh-signed heartbeat loop (with clean SIGTERM deregistration)
    Run {
        /// Send a single signed heartbeat and exit
        #[clap(long)]
        once: bool,

        /// Heartbeat interval in seconds (default: 30)
        #[clap(long, default_value_t = 30, value_name = "SECS")]
        interval: u64,

        /// Override the Tailscale IPv4 reported in heartbeats
        #[clap(long, value_name = "IP")]
        tailscale_ip: Option<String>,

        /// Override the MagicDNS hostname (*.ts.net) reported in heartbeats
        #[clap(long, value_name = "HOST")]
        magic_dns: Option<String>,

        /// Override the health status reported (healthy, degraded, or unhealthy)
        #[clap(long, value_enum)]
        health_status: Option<NodeHealthStatus>,
    },

    /// Show local self-hosted node enrollment status (never prints secrets)
    Status,

    /// Deregister this self-hosted node from the control plane and remove local state
    Leave {
        /// Reason recorded in the control-plane audit log
        #[clap(long, default_value = "cli_leave")]
        reason: String,

        /// Skip the confirmation prompt
        #[clap(short = 'y', long)]
        yes: bool,
    },
}

#[derive(Args, Debug)]
pub struct NodeEnrollArgs {
    /// Read the enrollment token (kvne_...) from standard input
    #[clap(long, conflicts_with = "token_file")]
    pub token_stdin: bool,

    /// Read the enrollment token (kvne_...) from a file (for example a Kubernetes Secret mount)
    #[clap(long, value_name = "FILE", conflicts_with = "token_stdin")]
    pub token_file: Option<PathBuf>,

    /// Human-readable node name (defaults to the host's hostname)
    #[clap(long)]
    pub name: Option<String>,

    /// Self-hosted runtime profile (ec2, eks, linux, or self-hosted)
    #[clap(long, value_enum)]
    pub runtime: Option<NodeRuntimeKind>,

    /// Node Runtime HTTP port (default: 8080)
    #[clap(long, default_value_t = 8080)]
    pub port: u16,

    /// Tailscale integration mode (auto, sidecar, or skip)
    #[clap(long, value_enum, default_value_t = TailscaleEnrollMode::Auto)]
    pub tailscale: TailscaleEnrollMode,

    /// Explicit Tailscale IPv4 (100.64.0.0/10) to report on enrollment
    #[clap(long, value_name = "IP")]
    pub tailscale_ip: Option<String>,

    /// MagicDNS hostname (*.ts.net) to report on enrollment
    #[clap(long, value_name = "HOST")]
    pub magic_dns: Option<String>,

    /// Inference provider label (for example bedrock, ollama, openai, mock)
    #[clap(long)]
    pub provider: Option<String>,

    /// Default model ID served by this node
    #[clap(short = 'm', long, value_name = "NAME")]
    pub model: Option<String>,

    /// Cloud region label (for example us-west-2)
    #[clap(long)]
    pub region: Option<String>,

    /// Kubernetes cluster name (for EKS deployments)
    #[clap(long)]
    pub cluster: Option<String>,

    /// Key=value metadata label (repeatable)
    #[clap(long = "label", value_name = "KEY=VAL")]
    pub labels: Vec<String>,

    /// Write 0600 KEY=VALUE runtime environment file (for systemd EnvironmentFile or initContainer)
    #[clap(long, value_name = "FILE")]
    pub write_env: Option<PathBuf>,

    /// Control plane API URL override (defaults to active context / KNAIX_API_URL)
    #[clap(long, value_name = "URL")]
    pub api_url: Option<String>,

    /// Succeed without re-enrolling if enrolled-node.json is already present (idempotent initContainer mode)
    #[clap(long)]
    pub if_not_enrolled: bool,

    /// Stay running in the signed heartbeat loop after enrollment completes
    #[clap(long)]
    pub run: bool,

    /// Heartbeat interval in seconds when --run is set (default: 30)
    #[clap(long, default_value_t = 30, value_name = "SECS")]
    pub heartbeat_interval: u64,
}

#[derive(Subcommand, Debug)]
pub enum NodeTokenAction {
    /// Mint a short-lived, bounded-use enrollment token (secret is printed once)
    Create {
        /// Descriptive token name (for example eks-prod-usw2)
        name: String,

        /// Default runtime profile for nodes enrolled with this token
        #[clap(long, value_enum, default_value_t = NodeRuntimeKind::SelfHosted)]
        runtime: NodeRuntimeKind,

        /// Maximum number of hosts that may enroll with this token (1..1000, default: 1)
        #[clap(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=1000))]
        max_uses: u32,

        /// Token lifetime (for example 15m, 1h, 24h; max 24h)
        #[clap(long, default_value = "15m", value_name = "DURATION")]
        expires_in: String,

        /// Key=value default labels attached to enrolled nodes (repeatable)
        #[clap(long = "label", value_name = "KEY=VAL")]
        labels: Vec<String>,
    },

    /// List enrollment tokens on your account (secrets are never returned)
    #[clap(alias = "ls")]
    List,

    /// Revoke an enrollment token immediately
    #[clap(alias = "rm", alias = "delete")]
    Revoke {
        /// Enrollment token UUID to revoke
        token_id: String,

        /// Skip the confirmation prompt
        #[clap(short = 'y', long)]
        yes: bool,
    },
}

/// On-disk enrollment record (`0o600` inside `<config-dir>/enrolled-node.json`).
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct EnrolledNodeState {
    pub instance_id: String,
    pub client_id: String,
    pub name: String,
    pub runtime: String,
    pub api_url: String,
    pub mesh_key: String,
    pub node_runtime_port: u16,
    pub tailscale_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailscale_ip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub magic_dns_hostname: Option<String>,
    pub heartbeat_path: String,
    pub deregister_path: String,
}

fn state_path() -> Result<PathBuf> {
    Ok(crate::config::try_config_dir()?.join(STATE_FILENAME))
}

pub fn load_state() -> Result<Option<EnrolledNodeState>> {
    let path = state_path()?;
    if !path.is_file() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(&path).context("Could not read enrolled-node.json")?;
    let parsed: EnrolledNodeState =
        serde_json::from_str(&raw).context("Could not parse enrolled-node.json")?;
    Ok(Some(parsed))
}

fn save_state(state: &EnrolledNodeState) -> Result<PathBuf> {
    let path = state_path()?;
    let bytes = serde_json::to_vec_pretty(state)?;
    write_private(&path, &bytes).context("Could not persist enrolled-node.json")?;
    Ok(path)
}

fn clear_state() -> Result<()> {
    let path = state_path()?;
    if path.exists() {
        std::fs::remove_file(&path).context("Could not remove enrolled-node.json")?;
    }
    Ok(())
}

/// Parse repeatable `--label key=val` pairs into a sorted map.
pub(crate) fn parse_labels(raw: &[String]) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for entry in raw {
        let Some((k, v)) = entry.split_once('=') else {
            return Err(anyhow!(
                "Invalid label '{entry}'. Expected KEY=VALUE format."
            ))
            .coded(Code::Usage);
        };
        let key = k.trim();
        if key.is_empty() {
            return Err(anyhow!("Label key cannot be empty in '{entry}'.")).coded(Code::Usage);
        }
        out.insert(key.to_string(), v.trim().to_string());
    }
    Ok(out)
}

/// Sign an HTTP request using the ADR 0018 / `meshAuth.ts` canonical format:
/// `"{timestamp}\n{nonce}\n{METHOD}\n{path}\n{sha256_hex(body)}"`.
pub(crate) fn sign_mesh_request(
    method: &str,
    path: &str,
    body: &[u8],
    mesh_key: &str,
) -> (String, String, String) {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .to_string();
    let mut nonce_bytes = [0u8; 16];
    getrandom::getrandom(&mut nonce_bytes).expect("failed to read OS randomness");
    let nonce = hex_encode(&nonce_bytes);
    sign_mesh_request_at(method, path, body, mesh_key, &ts, &nonce)
}

pub(crate) fn sign_mesh_request_at(
    method: &str,
    path: &str,
    body: &[u8],
    mesh_key: &str,
    timestamp: &str,
    nonce: &str,
) -> (String, String, String) {
    let body_hash = hex_encode(&Sha256::digest(body));
    let canonical = format!(
        "{timestamp}\n{nonce}\n{}\n{path}\n{body_hash}",
        method.to_ascii_uppercase()
    );
    let key = hmac::Key::new(hmac::HMAC_SHA256, mesh_key.as_bytes());
    let tag = hmac::sign(&key, canonical.as_bytes());
    (
        timestamp.to_string(),
        nonce.to_string(),
        hex_encode(tag.as_ref()),
    )
}

fn read_enrollment_token(token_stdin: bool, token_file: Option<&Path>) -> Result<String> {
    let raw = if token_stdin {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .context("Could not read enrollment token from standard input")?;
        buf
    } else if let Some(path) = token_file {
        std::fs::read_to_string(path).context("Could not read enrollment token file")?
    } else if let Ok(env_val) = std::env::var(ENROLLMENT_TOKEN_ENV) {
        env_val
    } else {
        return Err(anyhow!(
            "No enrollment token provided. Pass --token-stdin, --token-file <PATH>, or set {ENROLLMENT_TOKEN_ENV}."
        ))
        .coded(Code::Usage);
    };

    let trimmed = raw.trim().to_string();
    if !trimmed.starts_with(ENROLLMENT_TOKEN_PREFIX)
        || trimmed.len() <= ENROLLMENT_TOKEN_PREFIX.len()
    {
        return Err(anyhow!(
            "Invalid enrollment token format. Expected a token starting with '{ENROLLMENT_TOKEN_PREFIX}'."
        ))
        .coded(Code::Usage);
    }
    Ok(trimmed)
}

fn default_hostname() -> String {
    for var in ["HOSTNAME", "COMPUTERNAME"] {
        if let Ok(v) = std::env::var(var) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    "self-hosted-node".to_string()
}

fn sanitize_env_value(val: &str) -> String {
    val.chars().filter(|c| !matches!(c, '\r' | '\n')).collect()
}

fn format_env_file(state: &EnrolledNodeState, ts_auth_key: Option<&str>) -> String {
    let mut lines = vec![
        format!("KB_INSTANCE_ID={}", sanitize_env_value(&state.instance_id)),
        format!("ORCHESTRATOR_KEY={}", sanitize_env_value(&state.mesh_key)),
        format!("NODE_NAME={}", sanitize_env_value(&state.client_id)),
        format!("PORT={}", state.node_runtime_port),
        format!("KNAIX_API_URL={}", sanitize_env_value(&state.api_url)),
    ];
    if let Some(key) = ts_auth_key {
        lines.push(format!("TS_AUTHKEY={}", sanitize_env_value(key)));
    }
    lines.push(String::new());
    lines.join("\n")
}

async fn api_error(resp: reqwest::Response, prefix: &str) -> anyhow::Error {
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    let detail = serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|v| {
            v["error"]
                .as_str()
                .or_else(|| v["message"].as_str())
                .map(str::to_string)
        })
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
    Err::<(), _>(anyhow!("{prefix}: {detail}"))
        .coded(Code::for_status(status.as_u16()))
        .unwrap_err()
}

pub async fn dispatch(ctx: &KnaixContext, action: NodeAction) -> Result<()> {
    match action {
        NodeAction::Token { action } => dispatch_token(ctx, action).await,
        NodeAction::Enroll(args) => {
            let run_after = args.run;
            let heartbeat_interval = args.heartbeat_interval;
            let state = enroll(ctx, *args).await?;
            if run_after {
                run_heartbeat_loop(ctx, &state, false, heartbeat_interval, None, None, None)
                    .await?;
            }
            Ok(())
        }
        NodeAction::Run {
            once,
            interval,
            tailscale_ip,
            magic_dns,
            health_status,
        } => {
            let state = load_state()?
                .ok_or_else(|| {
                    anyhow!(
                        "This host is not enrolled yet. Run 'knaix node enroll --token-stdin' first."
                    )
                })
                .coded(Code::Precondition)?;
            run_heartbeat_loop(
                ctx,
                &state,
                once,
                interval,
                tailscale_ip.as_deref(),
                magic_dns.as_deref(),
                health_status.map(|s| s.as_str()),
            )
            .await
        }
        NodeAction::Status => status(ctx),
        NodeAction::Leave { reason, yes } => leave(ctx, &reason, yes).await,
    }
}

async fn dispatch_token(ctx: &KnaixContext, action: NodeTokenAction) -> Result<()> {
    match action {
        NodeTokenAction::Create {
            name,
            runtime,
            max_uses,
            expires_in,
            labels,
        } => {
            let token = ctx.get_token()?;
            let ttl_secs = crate::keys::parse_expiry_duration(&expires_in)?;
            if !(60..=86_400).contains(&ttl_secs) {
                return Err(anyhow!(
                    "Enrollment token lifetime must be between 1m and 24h."
                ))
                .coded(Code::Usage);
            }
            let parsed_labels = parse_labels(&labels)?;
            let url = format!(
                "{}/api/nodes/enrollment-tokens",
                ctx.config.api_url.trim_end_matches('/')
            );
            let resp = ctx
                .client
                .post(&url)
                .bearer_auth(token)
                .json(&json!({
                    "name": name,
                    "runtime": runtime.as_str(),
                    "maxUses": max_uses,
                    "expiresInSeconds": ttl_secs,
                    "labels": parsed_labels,
                }))
                .send()
                .await
                .context("Could not reach the Kovalent API")
                .coded(Code::Unavailable)?;
            if !resp.status().is_success() {
                return Err(api_error(resp, "Could not create enrollment token").await);
            }
            let body: Value = resp.json().await.unwrap_or_default();
            if ctx.output_format == "json" {
                println!("{}", serde_json::to_string_pretty(&body)?);
            } else {
                let secret = body["secret"].as_str().unwrap_or_default();
                let id = body["token"]["id"].as_str().unwrap_or("-");
                let expires = body["token"]["expiresAt"].as_str().unwrap_or("-");
                println!(
                    "{} Created enrollment token '{}' ({})",
                    "✓".green(),
                    name.cyan(),
                    id.dimmed()
                );
                println!("  {} {}", "Token:  ".bold(), secret.green());
                println!("  {} {}", "Expires:".dimmed(), expires);
                println!(
                    "  {} Store or pipe this token now; it cannot be recovered later.",
                    "Note:".blue()
                );
            }
            Ok(())
        }
        NodeTokenAction::List => {
            let token = ctx.get_token()?;
            let url = format!(
                "{}/api/nodes/enrollment-tokens",
                ctx.config.api_url.trim_end_matches('/')
            );
            let resp = ctx
                .client
                .get(&url)
                .bearer_auth(token)
                .send()
                .await
                .context("Could not reach the Kovalent API")
                .coded(Code::Unavailable)?;
            if !resp.status().is_success() {
                return Err(api_error(resp, "Could not list enrollment tokens").await);
            }
            let body: Value = resp.json().await.unwrap_or_default();
            let rows = body["tokens"].as_array().cloned().unwrap_or_default();
            if ctx.output_format == "json" {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "tokens": rows }))?
                );
            } else if rows.is_empty() {
                println!(
                    "{} No enrollment tokens found. Create one with {}.",
                    "Info:".blue(),
                    crate::brand::cmd("node token create <name>")
                );
            } else {
                let mut table = Table::new();
                table.load_preset(UTF8_FULL_CONDENSED);
                table.set_content_arrangement(ContentArrangement::Dynamic);
                table.set_header(vec![
                    Cell::new("Name").fg(Color::Cyan),
                    Cell::new("ID").fg(Color::Cyan),
                    Cell::new("Runtime").fg(Color::Cyan),
                    Cell::new("Uses").fg(Color::Cyan),
                    Cell::new("Expires").fg(Color::Cyan),
                    Cell::new("Status").fg(Color::Cyan),
                ]);
                for t in &rows {
                    let id = t["id"].as_str().unwrap_or("-");
                    let short = if id.len() > 13 { &id[..13] } else { id };
                    let uses = format!(
                        "{}/{}",
                        t["uses"].as_u64().unwrap_or(0),
                        t["maxUses"].as_u64().unwrap_or(1)
                    );
                    let status = if !t["revokedAt"].is_null() {
                        "revoked"
                    } else if t["uses"].as_u64().unwrap_or(0) >= t["maxUses"].as_u64().unwrap_or(1)
                    {
                        "exhausted"
                    } else {
                        "active"
                    };
                    table.add_row(vec![
                        t["name"].as_str().unwrap_or("-"),
                        short,
                        t["runtime"].as_str().unwrap_or("-"),
                        &uses,
                        t["expiresAt"].as_str().unwrap_or("-"),
                        status,
                    ]);
                }
                println!("\n{}:", "Node Enrollment Tokens".bold());
                println!("{table}");
            }
            Ok(())
        }
        NodeTokenAction::Revoke { token_id, yes } => {
            if !yes {
                if !std::io::stdin().is_terminal() {
                    return Err(anyhow!(
                        "Refusing to revoke enrollment token '{token_id}' without confirmation. Pass --yes in a script."
                    ))
                    .coded(Code::Denied);
                }
                let ok =
                    dialoguer::Confirm::with_theme(&dialoguer::theme::ColorfulTheme::default())
                        .with_prompt(format!("Revoke enrollment token '{token_id}'?"))
                        .default(false)
                        .interact()
                        .unwrap_or(false);
                if !ok {
                    ctx.info(&format!("{} Nothing revoked.", "Info:".blue()));
                    return Ok(());
                }
            }
            let token = ctx.get_token()?;
            let url = format!(
                "{}/api/nodes/enrollment-tokens/{}",
                ctx.config.api_url.trim_end_matches('/'),
                token_id
            );
            let resp = ctx
                .client
                .delete(&url)
                .bearer_auth(token)
                .send()
                .await
                .context("Could not reach the Kovalent API")
                .coded(Code::Unavailable)?;
            if !resp.status().is_success() {
                return Err(api_error(resp, "Could not revoke enrollment token").await);
            }
            if ctx.output_format == "json" {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "revoked": true, "id": token_id }))?
                );
            } else {
                println!(
                    "{} Revoked enrollment token {}.",
                    "✓".green(),
                    token_id.cyan()
                );
            }
            Ok(())
        }
    }
}

async fn enroll(ctx: &KnaixContext, opts: NodeEnrollArgs) -> Result<EnrolledNodeState> {
    if opts.if_not_enrolled {
        if let Some(existing) = load_state()? {
            if let Some(env_path) = opts.write_env {
                let env_content = format_env_file(&existing, None);
                write_private(&env_path, env_content.as_bytes())
                    .context("Could not write runtime environment file")?;
            }
            let saved_at = state_path()?;
            if ctx.output_format == "json" {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "enrolled": true,
                        "reused": true,
                        "instanceId": existing.instance_id,
                        "clientId": existing.client_id,
                        "name": existing.name,
                        "runtime": existing.runtime,
                        "nodeRuntimePort": existing.node_runtime_port,
                        "tailscaleMode": existing.tailscale_mode,
                        "stateFile": saved_at.display().to_string(),
                    }))?
                );
            } else {
                println!(
                    "{} Node '{}' ({}) is already enrolled; reusing saved state.",
                    "Info:".blue(),
                    existing.name.cyan(),
                    existing.client_id.bold()
                );
            }
            return Ok(existing);
        }
    }

    let enrollment_token = read_enrollment_token(opts.token_stdin, opts.token_file.as_deref())?;
    let parsed_labels = parse_labels(&opts.labels)?;
    let hostname = default_hostname();
    let name = opts.name.unwrap_or_else(|| hostname.clone());
    let runtime = opts.runtime.unwrap_or_else(NodeRuntimeKind::detect_default);

    let mut payload = json!({
        "name": name,
        "runtime": runtime.as_str(),
        "hostname": hostname,
        "port": opts.port,
        "tailscaleMode": opts.tailscale.as_str(),
        "labels": parsed_labels,
    });
    if let Some(ip) = opts.tailscale_ip {
        payload["tailscaleIp"] = Value::String(ip);
    }
    if let Some(dns) = opts.magic_dns {
        payload["magicDnsHostname"] = Value::String(dns);
    }
    if let Some(p) = opts.provider {
        payload["provider"] = Value::String(p);
    }
    if let Some(m) = opts.model {
        payload["model"] = Value::String(m);
    }
    if let Some(r) = opts.region {
        payload["region"] = Value::String(r);
    }
    if let Some(c) = opts.cluster {
        payload["clusterName"] = Value::String(c);
    }

    let api_url = opts
        .api_url
        .as_deref()
        .unwrap_or(&ctx.config.api_url)
        .trim_end_matches('/')
        .to_string();
    let url = format!("{api_url}/api/nodes/enroll");
    let resp = ctx
        .client
        .post(&url)
        .bearer_auth(&enrollment_token)
        .json(&payload)
        .send()
        .await
        .context("Could not reach the Kovalent API")
        .coded(Code::Unavailable)?;

    if !resp.status().is_success() {
        return Err(api_error(resp, "Node enrollment failed").await);
    }

    let body: Value = resp
        .json()
        .await
        .context("Invalid JSON response from /api/nodes/enroll")?;

    let instance_id = body["instanceId"]
        .as_str()
        .context("Enrollment response missing instanceId")?
        .to_string();
    let client_id = body["clientId"]
        .as_str()
        .context("Enrollment response missing clientId")?
        .to_string();
    let mesh_key = body["meshKey"]
        .as_str()
        .context("Enrollment response missing meshKey")?
        .to_string();
    let ts_mode = body["tailscale"]["mode"]
        .as_str()
        .unwrap_or("none")
        .to_string();
    let ts_auth_key = body["tailscale"]["authKey"].as_str();
    let heartbeat_path = body["heartbeatPath"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| format!("/api/nodes/{instance_id}/heartbeat"));
    let deregister_path = body["deregisterPath"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| format!("/api/nodes/{instance_id}/deregister"));

    let state = EnrolledNodeState {
        instance_id: instance_id.clone(),
        client_id: client_id.clone(),
        name: body["name"].as_str().unwrap_or(&name).to_string(),
        runtime: body["runtime"]
            .as_str()
            .unwrap_or(runtime.as_str())
            .to_string(),
        api_url,
        mesh_key,
        node_runtime_port: body["nodeRuntimePort"].as_u64().unwrap_or(opts.port as u64) as u16,
        tailscale_mode: ts_mode.clone(),
        tailscale_ip: payload["tailscaleIp"].as_str().map(str::to_string),
        magic_dns_hostname: payload["magicDnsHostname"].as_str().map(str::to_string),
        heartbeat_path,
        deregister_path,
    };

    let saved_at = save_state(&state)?;
    if let Some(env_path) = opts.write_env {
        let env_content = format_env_file(&state, ts_auth_key);
        write_private(&env_path, env_content.as_bytes())
            .context("Could not write runtime environment file")?;
    }

    if ctx.output_format == "json" {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "enrolled": true,
                "instanceId": state.instance_id,
                "clientId": state.client_id,
                "name": state.name,
                "runtime": state.runtime,
                "nodeRuntimePort": state.node_runtime_port,
                "tailscaleMode": state.tailscale_mode,
                "stateFile": saved_at.display().to_string(),
            }))?
        );
    } else {
        println!(
            "{} Enrolled self-hosted node '{}' ({})",
            "✓".green(),
            state.name.cyan(),
            state.client_id.bold()
        );
        println!("  {} {}", "Instance ID:".dimmed(), state.instance_id);
        println!("  {} {}", "Runtime:    ".dimmed(), state.runtime);
        println!("  {} {}", "Tailscale:  ".dimmed(), state.tailscale_mode);
        println!(
            "  {} {}",
            "State file: ".dimmed(),
            saved_at.display().to_string().dimmed()
        );
    }

    Ok(state)
}

async fn send_signed_post(
    ctx: &KnaixContext,
    api_url: &str,
    path: &str,
    mesh_key: &str,
    payload: &Value,
) -> Result<Value> {
    let body_bytes = serde_json::to_vec(payload)?;
    let url = format!("{}{}", api_url.trim_end_matches('/'), path);
    let signed_path = reqwest::Url::parse(&url)
        .map(|u| match u.query() {
            Some(q) => format!("{}?{q}", u.path()),
            None => u.path().to_string(),
        })
        .unwrap_or_else(|_| path.to_string());
    let (ts, nonce, sig) = sign_mesh_request("POST", &signed_path, &body_bytes, mesh_key);
    let resp = ctx
        .client
        .post(&url)
        .header("content-type", "application/json")
        .header("x-kovalent-timestamp", ts)
        .header("x-kovalent-nonce", nonce)
        .header("x-kovalent-signature", sig)
        .body(body_bytes)
        .send()
        .await
        .context("Could not reach the Kovalent API")
        .coded(Code::Unavailable)?;

    if !resp.status().is_success() {
        return Err(api_error(resp, "Signed node request failed").await);
    }
    Ok(resp.json().await.unwrap_or_default())
}

async fn probe_local_runtime_health(ctx: &KnaixContext, port: u16) -> &'static str {
    let url = format!("http://127.0.0.1:{port}/health");
    match ctx.client.get(&url).send().await {
        Ok(r) if r.status().is_success() => "healthy",
        _ => "unhealthy",
    }
}

async fn run_heartbeat_loop(
    ctx: &KnaixContext,
    state: &EnrolledNodeState,
    once: bool,
    interval_secs: u64,
    tailscale_ip_override: Option<&str>,
    magic_dns_override: Option<&str>,
    health_override: Option<&str>,
) -> Result<()> {
    let tick = Duration::from_secs(interval_secs.max(5));

    loop {
        let health = match health_override {
            Some(h) => h,
            None => probe_local_runtime_health(ctx, state.node_runtime_port).await,
        };
        let mut payload = json!({
            "healthStatus": health,
            "nodeRuntimePort": state.node_runtime_port,
            "version": env!("CARGO_PKG_VERSION"),
        });
        if let Some(ip) = tailscale_ip_override.or(state.tailscale_ip.as_deref()) {
            payload["tailscaleIp"] = Value::String(ip.to_string());
        }
        if let Some(dns) = magic_dns_override.or(state.magic_dns_hostname.as_deref()) {
            payload["magicDnsHostname"] = Value::String(dns.to_string());
        }

        let reply = send_signed_post(
            ctx,
            &state.api_url,
            &state.heartbeat_path,
            &state.mesh_key,
            &payload,
        )
        .await;

        match reply {
            Ok(body) if once => {
                if ctx.output_format == "json" {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "ok": true,
                            "instanceId": state.instance_id,
                            "healthStatus": health,
                            "response": body,
                        }))?
                    );
                } else {
                    println!(
                        "{} Heartbeat sent for {} ({}).",
                        "✓".green(),
                        state.client_id.cyan(),
                        health
                    );
                }
                return Ok(());
            }
            Err(err) if once => return Err(err),
            Err(err) => {
                eprintln!("{} Heartbeat failed (retrying): {err}", "Warning:".yellow());
            }
            Ok(_) => {}
        }

        tokio::select! {
            _ = crate::pool::shutdown_signal() => {
                let _ = send_signed_post(
                    ctx,
                    &state.api_url,
                    &state.deregister_path,
                    &state.mesh_key,
                    &json!({ "reason": "shutdown_signal" }),
                )
                .await;
                return Ok(());
            }
            _ = tokio::time::sleep(tick) => {}
        }
    }
}

fn status(ctx: &KnaixContext) -> Result<()> {
    let state = load_state()?;
    if ctx.output_format == "json" {
        let val = match state {
            Some(s) => json!({
                "enrolled": true,
                "instanceId": s.instance_id,
                "clientId": s.client_id,
                "name": s.name,
                "runtime": s.runtime,
                "apiUrl": s.api_url,
                "nodeRuntimePort": s.node_runtime_port,
                "tailscaleMode": s.tailscale_mode,
                "tailscaleIp": s.tailscale_ip,
                "magicDnsHostname": s.magic_dns_hostname,
            }),
            None => json!({ "enrolled": false }),
        };
        println!("{}", serde_json::to_string_pretty(&val)?);
        return Ok(());
    }

    match state {
        Some(s) => {
            println!("\n{}:", "Enrolled Self-Hosted Node".bold());
            println!("  Name:        {}", s.name.cyan());
            println!("  Client ID:   {}", s.client_id);
            println!("  Instance ID: {}", s.instance_id);
            println!("  Runtime:     {}", s.runtime);
            println!("  Control API: {}", s.api_url.dimmed());
            println!("  Port:        {}", s.node_runtime_port);
            println!("  Tailscale:   {}", s.tailscale_mode);
            if let Some(ip) = s.tailscale_ip {
                println!("  Tailnet IP:  {ip}");
            }
        }
        None => {
            println!(
                "{} This host is not enrolled. Run {} to enroll it.",
                "Info:".blue(),
                crate::brand::cmd("node enroll --token-stdin")
            );
        }
    }
    Ok(())
}

async fn leave(ctx: &KnaixContext, reason: &str, yes: bool) -> Result<()> {
    let state = load_state()?
        .ok_or_else(|| anyhow!("This host is not enrolled."))
        .coded(Code::Precondition)?;

    if !yes {
        if !std::io::stdin().is_terminal() {
            return Err(anyhow!(
                "Refusing to deregister node '{}' without confirmation. Pass --yes in a script.",
                state.client_id
            ))
            .coded(Code::Denied);
        }
        let ok = dialoguer::Confirm::with_theme(&dialoguer::theme::ColorfulTheme::default())
            .with_prompt(format!(
                "Deregister self-hosted node '{}' ({}) from {}?",
                state.name, state.client_id, state.api_url
            ))
            .default(false)
            .interact()
            .unwrap_or(false);
        if !ok {
            ctx.info(&format!("{} Cancelled.", "Info:".blue()));
            return Ok(());
        }
    }

    send_signed_post(
        ctx,
        &state.api_url,
        &state.deregister_path,
        &state.mesh_key,
        &json!({ "reason": reason }),
    )
    .await?;
    clear_state()?;

    if ctx.output_format == "json" {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "deregistered": true,
                "instanceId": state.instance_id,
                "clientId": state.client_id,
            }))?
        );
    } else {
        println!(
            "{} Deregistered self-hosted node '{}' ({}).",
            "✓".green(),
            state.name.cyan(),
            state.client_id.dimmed()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_mesh_signature_is_deterministic_and_verifiable() {
        let body = br#"{"healthStatus":"healthy"}"#;
        let (ts, nonce, sig) = sign_mesh_request_at(
            "post",
            "/api/nodes/1234/heartbeat",
            body,
            "test-mesh-secret",
            "1700000000",
            "nonce-1",
        );
        assert_eq!(ts, "1700000000");
        assert_eq!(nonce, "nonce-1");
        assert_eq!(sig.len(), 64);
        // Same inputs produce identical signature.
        let (_, _, sig2) = sign_mesh_request_at(
            "POST",
            "/api/nodes/1234/heartbeat",
            body,
            "test-mesh-secret",
            "1700000000",
            "nonce-1",
        );
        assert_eq!(sig, sig2);
        // Different key produces different signature.
        let (_, _, sig3) = sign_mesh_request_at(
            "POST",
            "/api/nodes/1234/heartbeat",
            body,
            "other-secret",
            "1700000000",
            "nonce-1",
        );
        assert_ne!(sig, sig3);
    }

    #[test]
    fn parses_labels_and_validates_tokens_and_env_file() {
        let labels = parse_labels(&["env=prod".into(), "cluster = eks-usw2".into()]).unwrap();
        assert_eq!(labels.get("env").map(String::as_str), Some("prod"));
        assert_eq!(labels.get("cluster").map(String::as_str), Some("eks-usw2"));
        assert!(parse_labels(&["missing-equals".into()]).is_err());
        assert!(parse_labels(&["=no-key".into()]).is_err());

        assert_eq!(NodeRuntimeKind::Ec2.as_str(), "self-hosted-ec2");
        assert_eq!(NodeRuntimeKind::Eks.as_str(), "self-hosted-eks");
        assert_eq!(NodeRuntimeKind::Linux.as_str(), "self-hosted-linux");
        assert_eq!(NodeRuntimeKind::SelfHosted.as_str(), "self-hosted");
        let _ = NodeRuntimeKind::detect_default();
        assert_eq!(TailscaleEnrollMode::Auto.as_str(), "auto");
        assert_eq!(TailscaleEnrollMode::Sidecar.as_str(), "sidecar");
        assert_eq!(TailscaleEnrollMode::Skip.as_str(), "skip");

        let state = EnrolledNodeState {
            instance_id: "inst-1".into(),
            client_id: "self-acme-gpu-1".into(),
            name: "gpu-1".into(),
            runtime: "self-hosted-ec2".into(),
            api_url: "https://api.kovalentai.com".into(),
            mesh_key: "deadbeef".into(),
            node_runtime_port: 8080,
            tailscale_mode: "managed".into(),
            tailscale_ip: Some("100.64.1.2".into()),
            magic_dns_hostname: None,
            heartbeat_path: "/api/nodes/inst-1/heartbeat".into(),
            deregister_path: "/api/nodes/inst-1/deregister".into(),
        };
        let env_text = format_env_file(&state, Some("mock-ts-auth"));
        assert!(env_text.contains("KB_INSTANCE_ID=inst-1"));
        assert!(env_text.contains("ORCHESTRATOR_KEY=deadbeef"));
        assert!(env_text.contains("TS_AUTHKEY=mock-ts-auth"));
    }

    #[test]
    fn enrollment_token_file_and_state_round_trip() {
        let home = crate::config::ScratchHome::new();
        assert!(load_state().unwrap().is_none());

        let tok_file = home.0.join("token.txt");
        std::fs::write(&tok_file, "kvne_valid_test_token_12345\n").unwrap();
        assert_eq!(
            read_enrollment_token(false, Some(&tok_file)).unwrap(),
            "kvne_valid_test_token_12345"
        );

        let bad_file = home.0.join("bad.txt");
        std::fs::write(&bad_file, "not-a-valid-prefix\n").unwrap();
        assert_eq!(
            crate::exit::code_of(&read_enrollment_token(false, Some(&bad_file)).unwrap_err()),
            Code::Usage
        );

        assert_eq!(NodeHealthStatus::Healthy.as_str(), "healthy");
        assert_eq!(NodeHealthStatus::Degraded.as_str(), "degraded");
        assert_eq!(NodeHealthStatus::Unhealthy.as_str(), "unhealthy");
        assert_eq!(sanitize_env_value("abc\r\ndef"), "abcdef");
    }

    #[tokio::test]
    async fn handles_api_errors_and_unreachable_health_probes_cleanly() {
        let _home = crate::config::ScratchHome::new();
        let err_body = json!({ "error": "forbidden_by_policy" });
        let err_srv = crate::testing::fake_api(vec![
            ("POST /api/nodes/enrollment-tokens", 403, err_body.clone()),
            ("GET /api/nodes/enrollment-tokens", 403, err_body.clone()),
            (
                "DELETE /api/nodes/enrollment-tokens/tok-1",
                403,
                err_body.clone(),
            ),
            ("POST /api/nodes/enroll", 403, err_body.clone()),
            ("POST /api/nodes/inst-err/heartbeat", 403, err_body.clone()),
            ("POST /api/nodes/inst-err/deregister", 403, err_body),
        ])
        .await;

        let mut ctx = KnaixContext::new("json".into());
        ctx.config.api_url = err_srv.url.clone();
        ctx.config.token = Some("tok-1".into());

        // Token create/list/revoke surface API error codes cleanly.
        assert_eq!(
            crate::exit::code_of(
                &dispatch(
                    &ctx,
                    NodeAction::Token {
                        action: NodeTokenAction::Create {
                            name: "t1".into(),
                            runtime: NodeRuntimeKind::Ec2,
                            max_uses: 1,
                            expires_in: "15m".into(),
                            labels: vec![],
                        },
                    },
                )
                .await
                .unwrap_err()
            ),
            Code::Auth
        );
        assert_eq!(
            crate::exit::code_of(
                &dispatch(
                    &ctx,
                    NodeAction::Token {
                        action: NodeTokenAction::List,
                    },
                )
                .await
                .unwrap_err()
            ),
            Code::Auth
        );
        assert_eq!(
            crate::exit::code_of(
                &dispatch(
                    &ctx,
                    NodeAction::Token {
                        action: NodeTokenAction::Revoke {
                            token_id: "tok-1".into(),
                            yes: true,
                        },
                    },
                )
                .await
                .unwrap_err()
            ),
            Code::Auth
        );

        // Enroll failure returns mapped status code; probe against unused port returns unhealthy.
        let tok_file = _home.0.join("tok.txt");
        std::fs::write(&tok_file, "kvne_test_secret_token").unwrap();
        assert_eq!(
            crate::exit::code_of(
                &dispatch(
                    &ctx,
                    NodeAction::Enroll(Box::new(NodeEnrollArgs {
                        token_stdin: false,
                        token_file: Some(tok_file),
                        name: Some("host-1".into()),
                        runtime: Some(NodeRuntimeKind::Linux),
                        port: 1,
                        tailscale: TailscaleEnrollMode::Skip,
                        tailscale_ip: None,
                        magic_dns: None,
                        provider: None,
                        model: None,
                        region: None,
                        cluster: None,
                        labels: vec![],
                        write_env: None,
                        api_url: None,
                        if_not_enrolled: false,
                        run: false,
                        heartbeat_interval: 30,
                    })),
                )
                .await
                .unwrap_err()
            ),
            Code::Auth
        );
        assert_eq!(probe_local_runtime_health(&ctx, 1).await, "unhealthy");

        // Signed request against error server returns Auth.
        let state = EnrolledNodeState {
            instance_id: "inst-err".into(),
            client_id: "self-err".into(),
            name: "err".into(),
            runtime: "self-hosted".into(),
            api_url: err_srv.url.clone(),
            mesh_key: "c".repeat(64),
            node_runtime_port: 1,
            tailscale_mode: "none".into(),
            tailscale_ip: None,
            magic_dns_hostname: None,
            heartbeat_path: "/api/nodes/inst-err/heartbeat".into(),
            deregister_path: "/api/nodes/inst-err/deregister".into(),
        };
        save_state(&state).unwrap();
        assert_eq!(
            crate::exit::code_of(
                &dispatch(
                    &ctx,
                    NodeAction::Run {
                        once: true,
                        interval: 30,
                        tailscale_ip: None,
                        magic_dns: None,
                        health_status: None,
                    },
                )
                .await
                .unwrap_err()
            ),
            Code::Auth
        );
        assert_eq!(
            crate::exit::code_of(
                &dispatch(
                    &ctx,
                    NodeAction::Leave {
                        reason: "test".into(),
                        yes: true,
                    },
                )
                .await
                .unwrap_err()
            ),
            Code::Auth
        );
        clear_state().unwrap();
    }
}
