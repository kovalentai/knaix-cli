//! `knaix keys`: first-class management of `kvk_` API keys on local and hosted nodes.
//!
//! On hosted nodes this talks directly to `/api/nodes/:nodeId/keys*`. On local
//! nodes it manages the digest set stored in `local.json` and pushes atomic
//! replacements to `/api/credentials/sync` (and reads usage from
//! `/api/credentials/usage`). Secrets are displayed once on creation or rotation
//! and are never stored in plaintext.

use crate::exit::{Code, WithCode};
use crate::local::{self, LocalKeyRecord};
use crate::mcp;
use crate::nodes::{resolve_target, KnaixContext, Target};
use anyhow::{anyhow, Context, Result};
use clap::Subcommand;
use colored::*;
use comfy_table::{presets::UTF8_FULL_CONDENSED, Cell, Color, ContentArrangement, Table};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::IsTerminal;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_EXPIRY_SECS: u64 = 365 * 24 * 60 * 60;

#[derive(Subcommand, Debug)]
pub enum KeysAction {
    /// List API keys configured on a node (secrets are never returned)
    #[clap(alias = "ls")]
    List {
        /// The node to inspect (falls back to the default)
        #[clap(short = 'n', long = "node-id", alias = "node")]
        node_id: Option<String>,
    },

    /// Issue a new API key on a node (secret is shown once)
    Create {
        /// Human-readable label for this key (for example ci-pipeline)
        name: String,

        /// The node to issue the key on (falls back to the default)
        #[clap(short = 'n', long = "node-id", alias = "node")]
        node_id: Option<String>,

        /// Scopes to grant (repeatable; defaults to chat, knowledge:read, knowledge:write)
        #[clap(long = "scope", value_name = "SCOPE")]
        scopes: Vec<String>,

        /// Expiry duration from now (for example 24h, 30d, 90d; max 365d)
        #[clap(long, value_name = "DURATION")]
        expires_in: Option<String>,
    },

    /// Rotate an existing API key in place (prints the new secret once)
    Rotate {
        /// Key ID or name to rotate
        key: String,

        /// The node holding the key (falls back to the default)
        #[clap(short = 'n', long = "node-id", alias = "node")]
        node_id: Option<String>,
    },

    /// Revoke an API key immediately
    #[clap(alias = "rm", alias = "delete")]
    Revoke {
        /// Key ID or name to revoke
        key: String,

        /// The node holding the key (falls back to the default)
        #[clap(short = 'n', long = "node-id", alias = "node")]
        node_id: Option<String>,

        /// Skip the confirmation prompt
        #[clap(short = 'y', long)]
        yes: bool,
    },

    /// Re-push the authoritative key set to the node
    Sync {
        /// The node to synchronize (falls back to the default)
        #[clap(short = 'n', long = "node-id", alias = "node")]
        node_id: Option<String>,
    },
}

#[derive(Deserialize)]
struct UsageResponse {
    #[serde(default)]
    usage: Vec<UsageRow>,
}

#[derive(Deserialize)]
struct UsageRow {
    id: String,
    last_used_at: Option<String>,
}

pub async fn dispatch(
    ctx: &KnaixContext,
    action: KeysAction,
    project_node: Option<String>,
) -> Result<()> {
    match action {
        KeysAction::List { node_id } => list(ctx, node_id.or(project_node)).await,
        KeysAction::Create {
            name,
            node_id,
            scopes,
            expires_in,
        } => create(ctx, node_id.or(project_node), &name, scopes, expires_in).await,
        KeysAction::Rotate { key, node_id } => rotate(ctx, node_id.or(project_node), &key).await,
        KeysAction::Revoke { key, node_id, yes } => {
            revoke(ctx, node_id.or(project_node), &key, yes).await
        }
        KeysAction::Sync { node_id } => sync(ctx, node_id.or(project_node)).await,
    }
}

/// Parse a compact duration like `30m`, `24h`, or `90d` into seconds.
pub(crate) fn parse_expiry_duration(raw: &str) -> Result<u64> {
    let trimmed = raw.trim();
    if trimmed.len() < 2 {
        return Err(anyhow!(
            "Invalid duration '{raw}'. Use a number followed by m, h, or d (for example 24h or 30d)."
        ))
        .coded(Code::Usage);
    }
    let (num_str, unit) = trimmed.split_at(trimmed.len() - 1);
    let amount: u64 = num_str.parse().map_err(|_| {
        anyhow!("Invalid duration '{raw}'. Use a number followed by m, h, or d (for example 24h or 30d).")
    }).coded(Code::Usage)?;
    if amount == 0 {
        return Err(anyhow!("Duration must be greater than zero.")).coded(Code::Usage);
    }
    let multiplier = match unit {
        "m" | "M" => 60,
        "h" | "H" => 3600,
        "d" | "D" => 86_400,
        _ => {
            return Err(anyhow!(
                "Unknown duration unit '{unit}' in '{raw}'. Supported units: m, h, d."
            ))
            .coded(Code::Usage);
        }
    };
    let secs = amount.saturating_mul(multiplier);
    if secs > MAX_EXPIRY_SECS {
        return Err(anyhow!("Key expiry cannot exceed 365 days.")).coded(Code::Usage);
    }
    Ok(secs)
}

/// Format a UNIX timestamp (seconds) as an ISO-8601 UTC string (`YYYY-MM-DDTHH:MM:SSZ`).
pub(crate) fn format_utc_rfc3339(epoch_secs: u64) -> String {
    let secs_per_day: i64 = 86_400;
    let days = (epoch_secs as i64).div_euclid(secs_per_day);
    let rem = (epoch_secs as i64).rem_euclid(secs_per_day);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;

    // Howard Hinnant's civil-from-days algorithm (UTC proleptic Gregorian calendar).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn compute_expires_at(expires_in: Option<&str>) -> Result<Option<String>> {
    match expires_in {
        None => Ok(None),
        Some(raw) => {
            let delta = parse_expiry_duration(raw)?;
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or(Duration::from_secs(0))
                .as_secs();
            Ok(Some(format_utc_rfc3339(now.saturating_add(delta))))
        }
    }
}

fn resolve_scopes(requested: Vec<String>) -> Vec<String> {
    if requested.is_empty() {
        mcp::LOCAL_SCOPES.iter().map(|s| (*s).to_string()).collect()
    } else {
        let mut out = Vec::new();
        for s in requested {
            let trimmed = s.trim();
            if !trimmed.is_empty() && !out.iter().any(|x| x == trimmed) {
                out.push(trimmed.to_string());
            }
        }
        if out.is_empty() {
            mcp::LOCAL_SCOPES.iter().map(|s| (*s).to_string()).collect()
        } else {
            out
        }
    }
}

async fn resolve_required_target(ctx: &KnaixContext, node_id: Option<String>) -> Result<Target> {
    resolve_target(ctx, node_id)
        .await?
        .ok_or_else(|| anyhow!("No node selected. Pass --node <id> or run 'knaix use <node-id>'."))
        .coded(Code::Precondition)
}

async fn fetch_local_usage(
    ctx: &KnaixContext,
    base: &str,
    instance_id: &str,
) -> HashMap<String, Option<String>> {
    let url = format!("{base}/api/credentials/usage");
    let resp = ctx
        .client
        .post(&url)
        .json(&json!({ "instance_id": instance_id }))
        .send()
        .await;
    let Ok(r) = resp else {
        return HashMap::new();
    };
    if !r.status().is_success() {
        return HashMap::new();
    }
    let parsed: UsageResponse = r
        .json()
        .await
        .unwrap_or(UsageResponse { usage: Vec::new() });
    parsed
        .usage
        .into_iter()
        .map(|u| (u.id, u.last_used_at))
        .collect()
}

fn render_keys_table(target_label: &str, rows: &[Value]) {
    if rows.is_empty() {
        println!(
            "{} No API keys configured on {}. Create one with {}.",
            "Info:".blue(),
            target_label.cyan(),
            crate::brand::cmd("keys create <name>")
        );
        return;
    }

    let mut table = Table::new();
    table.load_preset(UTF8_FULL_CONDENSED);
    table.set_content_arrangement(ContentArrangement::Dynamic);
    table.set_header(vec![
        Cell::new("Name").fg(Color::Cyan),
        Cell::new("ID").fg(Color::Cyan),
        Cell::new("Scopes").fg(Color::Cyan),
        Cell::new("Expires").fg(Color::Cyan),
        Cell::new("On Node").fg(Color::Cyan),
        Cell::new("Last Used").fg(Color::Cyan),
    ]);

    for k in rows {
        let name = k["name"]
            .as_str()
            .or_else(|| k["label"].as_str())
            .unwrap_or("-");
        let id = k["id"].as_str().unwrap_or("-");
        let short_id = if id.len() > 13 { &id[..13] } else { id };
        let scopes = k["scopes"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        let expires = k["expiresAt"].as_str().unwrap_or("never");
        let on_node = match k["onNode"].as_bool() {
            Some(true) => "yes",
            Some(false) => "no",
            None => "unknown",
        };
        let last_used = k["lastUsedAt"].as_str().unwrap_or("never");
        table.add_row(vec![name, short_id, &scopes, expires, on_node, last_used]);
    }

    println!("\n{} ({}):", "API Keys".bold(), target_label.cyan());
    println!("{table}");
}

async fn list(ctx: &KnaixContext, node_id: Option<String>) -> Result<()> {
    let target = resolve_required_target(ctx, node_id).await?;
    match target {
        Target::Local { base, instance_id } => {
            let keys = local::load_api_keys(&instance_id);
            let usage = fetch_local_usage(ctx, &base, &instance_id).await;
            let rows: Vec<Value> = keys
                .iter()
                .map(|k| {
                    let on_node = if usage.is_empty() {
                        Value::Null
                    } else {
                        Value::Bool(usage.contains_key(&k.id))
                    };
                    let last_used = usage
                        .get(&k.id)
                        .and_then(|opt| opt.clone())
                        .map(Value::String)
                        .unwrap_or(Value::Null);
                    json!({
                        "id": k.id,
                        "name": k.label,
                        "scopes": k.scopes,
                        "expiresAt": k.expires_at,
                        "onNode": on_node,
                        "lastUsedAt": last_used,
                    })
                })
                .collect();

            if ctx.output_format == "json" {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "target": local::LOCAL_NODE_ID,
                        "keys": rows,
                    }))?
                );
            } else {
                render_keys_table(local::LOCAL_NODE_ID, &rows);
            }
            Ok(())
        }
        Target::Remote { uuid } => {
            let token = ctx.get_token()?;
            let url = format!("{}/api/nodes/{}/keys", ctx.config.api_url, uuid);
            let resp = ctx
                .client
                .get(&url)
                .bearer_auth(token)
                .send()
                .await
                .context("Could not reach the Kovalent API")
                .coded(Code::Unavailable)?;
            if !resp.status().is_success() {
                return Err(api_error(resp, "Could not list API keys").await);
            }
            let body: Value = resp.json().await.unwrap_or_default();
            let rows = body["keys"].as_array().cloned().unwrap_or_default();
            if ctx.output_format == "json" {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "target": uuid,
                        "keys": rows,
                        "scopes": body["scopes"],
                    }))?
                );
            } else {
                render_keys_table(&uuid, &rows);
            }
            Ok(())
        }
    }
}

async fn create(
    ctx: &KnaixContext,
    node_id: Option<String>,
    name: &str,
    scopes: Vec<String>,
    expires_in: Option<String>,
) -> Result<()> {
    let trimmed_name = name.trim();
    if trimmed_name.is_empty() {
        return Err(anyhow!("Key name cannot be empty.")).coded(Code::Usage);
    }
    let expires_at = compute_expires_at(expires_in.as_deref())?;
    let scopes = resolve_scopes(scopes);
    let target = resolve_required_target(ctx, node_id).await?;

    match target {
        Target::Local { base, instance_id } => {
            let mut keys = local::load_api_keys(&instance_id);
            if keys
                .iter()
                .any(|k| k.label.eq_ignore_ascii_case(trimmed_name))
            {
                return Err(anyhow!(
                    "A local key named '{trimmed_name}' already exists. Run 'knaix keys rotate {trimmed_name}' to replace its secret."
                ))
                .coded(Code::Precondition);
            }
            let secret = mcp::mint_token();
            let record = LocalKeyRecord {
                id: mcp::new_key_id(),
                label: trimmed_name.to_string(),
                token_hash: mcp::hash_token(&secret),
                scopes: scopes.clone(),
                expires_at: expires_at.clone(),
            };
            keys.push(record.clone());
            mcp::sync_local_keys(ctx, &base, &instance_id, &keys).await?;
            local::save_api_keys(&instance_id, keys)?;

            let key_json = json!({
                "id": record.id,
                "name": record.label,
                "scopes": record.scopes,
                "expiresAt": record.expires_at,
            });
            print_issued_secret(ctx, &secret, &key_json, true, None, "Created")
        }
        Target::Remote { uuid } => {
            let token = ctx.get_token()?;
            let url = format!("{}/api/nodes/{}/keys", ctx.config.api_url, uuid);
            let mut payload = json!({
                "name": trimmed_name,
                "scopes": scopes,
            });
            if let Some(exp) = expires_at {
                payload["expiresAt"] = Value::String(exp);
            }
            let resp = ctx
                .client
                .post(&url)
                .bearer_auth(token)
                .json(&payload)
                .send()
                .await
                .context("Could not reach the Kovalent API")
                .coded(Code::Unavailable)?;
            if !resp.status().is_success() {
                return Err(api_error(resp, "Could not create API key").await);
            }
            let body: Value = resp.json().await.unwrap_or_default();
            let secret = body["secret"].as_str().unwrap_or_default();
            let synced = body["synced"].as_bool().unwrap_or(false);
            let warning = body["syncWarning"].as_str();
            print_issued_secret(ctx, secret, &body["key"], synced, warning, "Created")
        }
    }
}

async fn resolve_remote_key_id(ctx: &KnaixContext, uuid: &str, wanted: &str) -> Result<String> {
    let token = ctx.get_token()?;
    let url = format!("{}/api/nodes/{}/keys", ctx.config.api_url, uuid);
    let resp = ctx
        .client
        .get(&url)
        .bearer_auth(token)
        .send()
        .await
        .context("Could not reach the Kovalent API")
        .coded(Code::Unavailable)?;
    if !resp.status().is_success() {
        return Err(api_error(resp, "Could not list API keys").await);
    }
    let body: Value = resp.json().await.unwrap_or_default();
    let keys = body["keys"].as_array().cloned().unwrap_or_default();

    if let Some(found) = keys.iter().find(|k| k["id"].as_str() == Some(wanted)) {
        return Ok(found["id"].as_str().unwrap_or(wanted).to_string());
    }
    let by_name: Vec<&Value> = keys
        .iter()
        .filter(|k| {
            k["revokedAt"].is_null()
                && k["name"]
                    .as_str()
                    .is_some_and(|n| n.eq_ignore_ascii_case(wanted))
        })
        .collect();
    match by_name.as_slice() {
        [one] => Ok(one["id"].as_str().unwrap_or(wanted).to_string()),
        [] => Err(anyhow!(
            "No active API key matching '{wanted}' on node {uuid}."
        ))
        .coded(Code::NotFound),
        many => Err(anyhow!(
            "'{wanted}' matches {} active keys; pass the exact key ID instead.",
            many.len()
        ))
        .coded(Code::Usage),
    }
}

async fn rotate(ctx: &KnaixContext, node_id: Option<String>, wanted: &str) -> Result<()> {
    let target = resolve_required_target(ctx, node_id).await?;
    match target {
        Target::Local { base, instance_id } => {
            let mut keys = local::load_api_keys(&instance_id);
            let idx = keys
                .iter()
                .position(|k| k.id == wanted || k.label.eq_ignore_ascii_case(wanted))
                .ok_or_else(|| anyhow!("No local API key matching '{wanted}'."))
                .coded(Code::NotFound)?;

            let secret = mcp::mint_token();
            keys[idx].token_hash = mcp::hash_token(&secret);
            let updated = keys[idx].clone();
            mcp::sync_local_keys(ctx, &base, &instance_id, &keys).await?;
            local::save_api_keys(&instance_id, keys)?;

            let key_json = json!({
                "id": updated.id,
                "name": updated.label,
                "scopes": updated.scopes,
                "expiresAt": updated.expires_at,
            });
            print_issued_secret(ctx, &secret, &key_json, true, None, "Rotated")
        }
        Target::Remote { uuid } => {
            let key_id = resolve_remote_key_id(ctx, &uuid, wanted).await?;
            let token = ctx.get_token()?;
            let url = format!(
                "{}/api/nodes/{}/keys/{}/rotate",
                ctx.config.api_url, uuid, key_id
            );
            let resp = ctx
                .client
                .post(&url)
                .bearer_auth(token)
                .send()
                .await
                .context("Could not reach the Kovalent API")
                .coded(Code::Unavailable)?;
            if !resp.status().is_success() {
                return Err(api_error(resp, "Could not rotate API key").await);
            }
            let body: Value = resp.json().await.unwrap_or_default();
            let secret = body["secret"].as_str().unwrap_or_default();
            let synced = body["synced"].as_bool().unwrap_or(false);
            let warning = body["syncWarning"].as_str();
            print_issued_secret(ctx, secret, &body["key"], synced, warning, "Rotated")
        }
    }
}

async fn revoke(
    ctx: &KnaixContext,
    node_id: Option<String>,
    wanted: &str,
    yes: bool,
) -> Result<()> {
    if !yes {
        if !std::io::stdin().is_terminal() {
            return Err(anyhow!(
                "Refusing to revoke API key '{wanted}' without confirmation. Pass --yes in a script."
            ))
            .coded(Code::Denied);
        }
        let confirmed = dialoguer::Confirm::with_theme(&dialoguer::theme::ColorfulTheme::default())
            .with_prompt(format!(
                "Revoke API key '{wanted}'? Clients using it will stop working immediately"
            ))
            .default(false)
            .interact()
            .unwrap_or(false);
        if !confirmed {
            ctx.info(&format!("{} Nothing revoked.", "Info:".blue()));
            return Ok(());
        }
    }

    let target = resolve_required_target(ctx, node_id).await?;
    match target {
        Target::Local { base, instance_id } => {
            let keys = local::load_api_keys(&instance_id);
            let pos = keys
                .iter()
                .position(|k| k.id == wanted || k.label.eq_ignore_ascii_case(wanted))
                .ok_or_else(|| anyhow!("No local API key matching '{wanted}'."))
                .coded(Code::NotFound)?;
            let mut remaining = keys;
            let removed = remaining.remove(pos);
            mcp::sync_local_keys(ctx, &base, &instance_id, &remaining).await?;
            local::save_api_keys(&instance_id, remaining)?;

            if ctx.output_format == "json" {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "revoked": true,
                        "id": removed.id,
                        "name": removed.label,
                        "synced": true,
                    }))?
                );
            } else {
                println!(
                    "{} Revoked local API key '{}' ({}).",
                    "✓".green(),
                    removed.label.cyan(),
                    removed.id.dimmed()
                );
            }
            Ok(())
        }
        Target::Remote { uuid } => {
            let key_id = resolve_remote_key_id(ctx, &uuid, wanted).await?;
            let token = ctx.get_token()?;
            let url = format!("{}/api/nodes/{}/keys/{}", ctx.config.api_url, uuid, key_id);
            let resp = ctx
                .client
                .delete(&url)
                .bearer_auth(token)
                .send()
                .await
                .context("Could not reach the Kovalent API")
                .coded(Code::Unavailable)?;
            if !resp.status().is_success() {
                return Err(api_error(resp, "Could not revoke API key").await);
            }
            let body: Value = resp.json().await.unwrap_or_default();
            let synced = body["synced"].as_bool().unwrap_or(false);
            let warning = body["syncWarning"].as_str();
            if ctx.output_format == "json" {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "revoked": true,
                        "id": key_id,
                        "synced": synced,
                        "syncWarning": warning,
                    }))?
                );
            } else {
                println!("{} Revoked API key {}.", "✓".green(), key_id.cyan());
                if let Some(w) = warning {
                    eprintln!("{} {w}", "Warning:".yellow());
                }
            }
            Ok(())
        }
    }
}

async fn sync(ctx: &KnaixContext, node_id: Option<String>) -> Result<()> {
    let target = resolve_required_target(ctx, node_id).await?;
    match target {
        Target::Local { base, instance_id } => {
            let keys = local::load_api_keys(&instance_id);
            mcp::sync_local_keys(ctx, &base, &instance_id, &keys).await?;
            if ctx.output_format == "json" {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "target": local::LOCAL_NODE_ID,
                        "synced": true,
                        "count": keys.len(),
                    }))?
                );
            } else {
                println!(
                    "{} Synchronized {} local API key(s).",
                    "✓".green(),
                    keys.len()
                );
            }
            Ok(())
        }
        Target::Remote { uuid } => {
            let token = ctx.get_token()?;
            let url = format!("{}/api/nodes/{}/keys/sync", ctx.config.api_url, uuid);
            let resp = ctx
                .client
                .post(&url)
                .bearer_auth(token)
                .send()
                .await
                .context("Could not reach the Kovalent API")
                .coded(Code::Unavailable)?;
            if !resp.status().is_success() {
                return Err(api_error(resp, "Could not sync API keys").await);
            }
            let body: Value = resp.json().await.unwrap_or_default();
            let synced = body["synced"].as_bool().unwrap_or(false);
            let warning = body["syncWarning"].as_str();
            if ctx.output_format == "json" {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "target": uuid,
                        "synced": synced,
                        "syncWarning": warning,
                    }))?
                );
            } else if synced {
                println!(
                    "{} Synchronized API keys to node {}.",
                    "✓".green(),
                    uuid.cyan()
                );
            } else {
                eprintln!(
                    "{} {}",
                    "Warning:".yellow(),
                    warning.unwrap_or("Node did not confirm key synchronization.")
                );
            }
            Ok(())
        }
    }
}

fn print_issued_secret(
    ctx: &KnaixContext,
    secret: &str,
    key: &Value,
    synced: bool,
    warning: Option<&str>,
    verb: &str,
) -> Result<()> {
    if ctx.output_format == "json" {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "secret": secret,
                "key": key,
                "synced": synced,
                "syncWarning": warning,
            }))?
        );
    } else {
        let name = key["name"].as_str().unwrap_or("-");
        let id = key["id"].as_str().unwrap_or("-");
        println!(
            "{} {} API key '{}' ({})",
            "✓".green(),
            verb,
            name.cyan(),
            id.dimmed()
        );
        println!("  {} {}", "Secret:".bold(), secret.green());
        println!(
            "  {} Store this secret now; it cannot be recovered later.",
            "Note:".blue()
        );
        if let Some(w) = warning {
            eprintln!("  {} {w}", "Warning:".yellow());
        }
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expiry_duration_parses_units_and_rejects_bad_values() {
        assert_eq!(parse_expiry_duration("30m").unwrap(), 1800);
        assert_eq!(parse_expiry_duration("24h").unwrap(), 86_400);
        assert_eq!(parse_expiry_duration("30d").unwrap(), 30 * 86_400);
        assert!(parse_expiry_duration("0d").is_err());
        assert!(parse_expiry_duration("400d").is_err());
        assert!(parse_expiry_duration("7w").is_err());
        assert!(parse_expiry_duration("abc").is_err());
    }

    #[test]
    fn utc_rfc3339_formats_known_epochs() {
        assert_eq!(format_utc_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc_rfc3339(1_700_000_000), "2023-11-14T22:13:20Z");
        // Leap day 2024-02-29T12:34:56Z
        assert_eq!(format_utc_rfc3339(1_709_210_096), "2024-02-29T12:34:56Z");
    }

    #[test]
    fn resolve_scopes_deduplicates_and_defaults() {
        assert_eq!(
            resolve_scopes(vec![]),
            vec!["chat", "knowledge:read", "knowledge:write"]
        );
        assert_eq!(
            resolve_scopes(vec!["   ".into()]),
            vec!["chat", "knowledge:read", "knowledge:write"]
        );
        assert_eq!(
            resolve_scopes(vec![
                "chat".into(),
                " chat ".into(),
                "knowledge:read".into()
            ]),
            vec!["chat", "knowledge:read"]
        );
    }

    #[test]
    fn render_table_and_secret_formatting_cover_empty_and_populated_rows() {
        render_keys_table("local", &[]);
        render_keys_table(
            "local",
            &[
                json!({
                    "id": "3f2504e0-4f89-41d3-9a0c-0305e82c3301",
                    "name": "ci",
                    "scopes": ["chat"],
                    "expiresAt": "2027-01-01T00:00:00Z",
                    "onNode": true,
                    "lastUsedAt": "2026-12-09T00:00:00Z",
                }),
                json!({
                    "id": "short-id",
                    "label": "legacy-label",
                    "scopes": ["chat", "knowledge:read"],
                    "expiresAt": null,
                    "onNode": false,
                    "lastUsedAt": null,
                }),
                json!({
                    "id": "id-3",
                    "name": "unknown-node",
                    "scopes": [],
                    "onNode": null,
                }),
            ],
        );

        let ctx_text = KnaixContext::new("text".into());
        print_issued_secret(
            &ctx_text,
            "kvk_abc",
            &json!({"id": "k1", "name": "ci"}),
            false,
            Some("node is stopped"),
            "Created",
        )
        .unwrap();
    }

    #[tokio::test]
    async fn local_usage_and_error_helpers_handle_responses_cleanly() {
        use crate::testing::fake_api;

        let _home = crate::config::ScratchHome::new();
        let api = fake_api(vec![
            (
                "POST /api/credentials/usage",
                200,
                json!({
                    "usage": [
                        { "id": "k1", "last_used_at": "2026-12-09T00:00:00Z" }
                    ]
                }),
            ),
            (
                "GET /api/instances",
                200,
                json!({ "success": true, "data": [] }),
            ),
            (
                "GET /err-json",
                403,
                json!({ "error": "forbidden by policy" }),
            ),
            ("GET /err-msg", 404, json!({ "message": "not found here" })),
            ("GET /err-plain", 502, json!({})),
        ])
        .await;

        let mut ctx = KnaixContext::new("text".into());
        ctx.config.api_url = api.url.clone();
        ctx.config.token = Some("tok-test".into());
        ctx.config.default_node_id = None;
        let usage = fetch_local_usage(&ctx, &api.url, "inst-1").await;
        assert_eq!(
            usage.get("k1").and_then(|v| v.as_deref()),
            Some("2026-12-09T00:00:00Z")
        );

        let r1 = ctx
            .client
            .get(format!("{}/err-json", api.url))
            .send()
            .await
            .unwrap();
        let e1 = api_error(r1, "op").await;
        assert!(e1.to_string().contains("forbidden by policy"));
        assert_eq!(crate::exit::code_of(&e1), Code::Auth);

        let r2 = ctx
            .client
            .get(format!("{}/err-msg", api.url))
            .send()
            .await
            .unwrap();
        let e2 = api_error(r2, "op").await;
        assert!(e2.to_string().contains("not found here"));
        assert_eq!(crate::exit::code_of(&e2), Code::NotFound);

        let r3 = ctx
            .client
            .get(format!("{}/err-plain", api.url))
            .send()
            .await
            .unwrap();
        let e3 = api_error(r3, "op").await;
        assert!(e3.to_string().contains("HTTP 502"));
        assert_eq!(crate::exit::code_of(&e3), Code::for_status(502));

        // Account has zero nodes and no local node -> Precondition.
        let err = resolve_required_target(&ctx, None).await.unwrap_err();
        assert_eq!(crate::exit::code_of(&err), Code::Precondition);
    }
}
