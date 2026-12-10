//! `knaix mcp`: the config block that points an MCP client at your node.
//!
//! The node speaks the Model Context Protocol and knows nothing about any
//! particular client, so any of them can search a knowledge base, ask it
//! grounded questions, and read its documents. What stands between a user and
//! that is a URL and a key in the right shape, which is exactly the kind of
//! thing people get wrong once and give up on.
//!
//! So the output is organised by the three shapes a client asks for its config
//! in -- a command, an HTTP server object, a stdio bridge -- with clients named
//! only as examples. A list of vendors would misdescribe what the node does and
//! would be wrong the week a new client appears.
//!
//! The two node kinds need different help, and pretending otherwise is what
//! would make this command useless:
//!
//! - A **local** node has no control plane to issue a key, so this mints one
//!   here and installs it on the node directly. That path exists because the
//!   node's credential surface is unauthenticated on loopback by design (`knaix
//!   local up` sets `A2A_AUTH_DISABLED`), and it is only ever taken against
//!   127.0.0.1.
//! - A **hosted** node holds keys the control plane issued, and this machine
//!   very likely cannot even reach it, since the endpoint is on the tenant's
//!   tailnet.
//!   So the block is printed with the real address and a placeholder key, and
//!   the output says plainly what else has to be true.

use crate::exit::{Code, WithCode};
use crate::local::{self, LocalKeyRecord};
use anyhow::{anyhow, Context, Result};
use clap::{Subcommand, ValueEnum};
use colored::*;
use comfy_table::{presets::UTF8_FULL_CONDENSED, Cell, Color, ContentArrangement, Table};
use serde::Deserialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

use crate::nodes::{resolve_target, KnaixContext, Target};

/// Scheme prefix every Kovalent key carries. Mirrors the control plane's.
pub(crate) const TOKEN_PREFIX: &str = "kvk_";

/// What a minted local key may do: everything the MCP and OpenAI surfaces cover,
/// since the user minting it on their own machine is the tenant.
pub(crate) const LOCAL_SCOPES: [&str; 3] = ["chat", "knowledge:read", "knowledge:write"];

/// The name the config block gives the server. Short, because it prefixes every
/// tool name a model sees.
const SERVER_NAME: &str = "kovalent";

/// Environment variable that supplies a hosted node's API key without placing
/// it in shell history.
const REMOTE_KEY_ENV: &str = "KNAIX_MCP_KEY";

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpClient {
    /// Claude Code (~/.claude.json or .mcp.json)
    #[value(name = "claude-code")]
    ClaudeCode,
    /// Cursor (~/.cursor/mcp.json or .cursor/mcp.json)
    #[value(name = "cursor")]
    Cursor,
    /// VS Code (.vscode/mcp.json or user mcp.json)
    #[value(name = "vscode")]
    Vscode,
    /// Windsurf (~/.codeium/windsurf/mcp_config.json or .windsurf/mcp.json)
    #[value(name = "windsurf")]
    Windsurf,
    /// Claude Desktop (user config, via stdio mcp-remote bridge)
    #[value(name = "claude-desktop")]
    ClaudeDesktop,
}

impl McpClient {
    pub const ALL: [McpClient; 5] = [
        McpClient::ClaudeCode,
        McpClient::Cursor,
        McpClient::Vscode,
        McpClient::Windsurf,
        McpClient::ClaudeDesktop,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            McpClient::ClaudeCode => "claude-code",
            McpClient::Cursor => "cursor",
            McpClient::Vscode => "vscode",
            McpClient::Windsurf => "windsurf",
            McpClient::ClaudeDesktop => "claude-desktop",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            McpClient::ClaudeCode => "Claude Code",
            McpClient::Cursor => "Cursor",
            McpClient::Vscode => "VS Code",
            McpClient::Windsurf => "Windsurf",
            McpClient::ClaudeDesktop => "Claude Desktop",
        }
    }

    pub fn root_key(self) -> &'static str {
        match self {
            McpClient::Vscode => "servers",
            _ => "mcpServers",
        }
    }

    pub fn transport_label(self) -> &'static str {
        match self {
            McpClient::ClaudeDesktop => "stdio-bridge",
            _ => "http",
        }
    }

    pub fn default_scope(self) -> McpScope {
        match self {
            McpClient::Vscode => McpScope::Project,
            _ => McpScope::User,
        }
    }
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpScope {
    /// Machine-wide user configuration file
    User,
    /// Repository-local configuration file under the current directory
    Project,
}

impl McpScope {
    pub fn as_str(self) -> &'static str {
        match self {
            McpScope::User => "user",
            McpScope::Project => "project",
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum McpAction {
    /// Wire an editor or MCP client directly to a node
    Install {
        /// Which client to configure
        client: McpClient,

        /// The node to connect to (falls back to the default)
        #[clap(short = 'n', long = "node-id", alias = "node")]
        node_id: Option<String>,

        /// Install into the user or project config file
        #[clap(long, value_enum)]
        scope: Option<McpScope>,

        /// Override the target config file path directly
        #[clap(long, value_name = "FILE")]
        path: Option<PathBuf>,

        /// Server entry name in the client config (default: kovalent)
        #[clap(long, default_value = SERVER_NAME)]
        name: String,

        /// API key for a hosted node (or set KNAIX_MCP_KEY); local nodes mint one automatically
        #[clap(long, value_name = "TOKEN")]
        key: Option<String>,

        /// Revoke other local keys instead of keeping previously wired clients working
        #[clap(long)]
        replace_keys: bool,

        /// Show what would be written without minting a key or modifying files
        #[clap(long)]
        dry_run: bool,
    },

    /// Remove Kovalent's MCP entry from an editor config (and revoke its local key)
    Uninstall {
        /// Which client to remove from
        client: McpClient,

        /// The node whose local key should be revoked (falls back to the default)
        #[clap(short = 'n', long = "node-id", alias = "node")]
        node_id: Option<String>,

        /// Remove from the user or project config file
        #[clap(long, value_enum)]
        scope: Option<McpScope>,

        /// Override the target config file path directly
        #[clap(long, value_name = "FILE")]
        path: Option<PathBuf>,

        /// Server entry name to remove (default: kovalent)
        #[clap(long, default_value = SERVER_NAME)]
        name: String,

        /// Show what would change without modifying files or revoking keys
        #[clap(long)]
        dry_run: bool,
    },

    /// List supported MCP clients and their config paths on this machine
    Clients,
}

#[derive(Deserialize)]
struct ConnectionResponse {
    urls: ConnectionUrls,
}

#[derive(Deserialize)]
struct ConnectionUrls {
    /// Absent on a node with no runtime deployed to serve it.
    mcp: Option<String>,
}

/// Dispatch `knaix mcp <subcommand>`.
pub async fn dispatch(
    ctx: &KnaixContext,
    action: McpAction,
    project_node: Option<String>,
) -> Result<()> {
    match action {
        McpAction::Install {
            client,
            node_id,
            scope,
            path,
            name,
            key,
            replace_keys,
            dry_run,
        } => {
            install(
                ctx,
                client,
                node_id.or(project_node),
                scope,
                path,
                &name,
                key,
                replace_keys,
                dry_run,
            )
            .await
        }
        McpAction::Uninstall {
            client,
            node_id,
            scope,
            path,
            name,
            dry_run,
        } => {
            uninstall(
                ctx,
                client,
                node_id.or(project_node),
                scope,
                path,
                &name,
                dry_run,
            )
            .await
        }
        McpAction::Clients => list_clients(ctx),
    }
}

/// Print the client config for a node, installing a key first when it is local.
pub async fn run(ctx: &KnaixContext, node_id: Option<String>, replace_keys: bool) -> Result<()> {
    let target = resolve_target(ctx, node_id)
        .await?
        .ok_or_else(|| anyhow!("No node selected. Run 'knaix list' to see your nodes."))?;

    match target {
        Target::Local { base, instance_id } => local(ctx, &base, &instance_id, replace_keys).await,
        Target::Remote { uuid } => remote(ctx, &uuid).await,
    }
}

/// A local node: mint a key, install it, and print a block that works as-is.
///
/// The surface is checked before the key is minted, and the order is the point.
/// Pushing a key when the node cannot serve MCP would touch its key set in
/// exchange for nothing.
async fn local(
    ctx: &KnaixContext,
    base: &str,
    instance_id: &str,
    replace_keys: bool,
) -> Result<()> {
    require_mcp_surface(ctx, base).await?;

    let (token, active_count) =
        mint_and_install_local_key(ctx, base, instance_id, "mcp", replace_keys).await?;

    let url = format!("{}/mcp", base);
    print_block(&url, &token, ctx.output_format == "json")?;

    if ctx.output_format != "json" {
        println!();
        println!(
            "{} Minted and installed on the local node ({} active key{}). To wire an\n  \
             editor directly without copy-pasting, run {}.",
            "Note:".blue(),
            active_count,
            if active_count == 1 { "" } else { "s" },
            crate::brand::cmd("mcp install <client>")
        );
    }
    Ok(())
}

/// A hosted node: print its real address, and say what a working setup needs.
async fn remote(ctx: &KnaixContext, uuid: &str) -> Result<()> {
    let endpoint = fetch_remote_mcp_url(ctx, uuid).await?;

    print_block(&endpoint, "kvk_YOUR_API_KEY", ctx.output_format == "json")?;

    if ctx.output_format != "json" {
        println!();
        println!(
            "{} Issue a key from the dashboard (Keys tab on the node) and paste it in\n  \
             place of the placeholder, or run {} with {}.\n  \
             Scopes decide what the client can do: {} to ask questions, {} to search\n  \
             and read documents, {} to add them.",
            "Next:".blue(),
            crate::brand::cmd("mcp install <client>"),
            format!("--key <token> / {REMOTE_KEY_ENV}").cyan(),
            "chat".cyan(),
            "knowledge:read".cyan(),
            "knowledge:write".cyan()
        );
        println!(
            "{} That address is on your tailnet. The machine running the client has to\n  \
             be on it too, or the client will not reach the node.",
            "Note:".blue()
        );
    }
    Ok(())
}

async fn fetch_remote_mcp_url(ctx: &KnaixContext, uuid: &str) -> Result<String> {
    let token = ctx.get_token()?;
    let url = format!("{}/api/nodes/{}/connection", ctx.config.api_url, uuid);

    let response = ctx
        .client
        .get(&url)
        .bearer_auth(token)
        .send()
        .await
        .context("Could not reach the Kovalent API")?;

    if !response.status().is_success() {
        return Err(anyhow!(
            "Could not read that node's connection details ({}).",
            response.status()
        ))
        .coded(Code::for_status(response.status().as_u16()));
    }

    let connection: ConnectionResponse = response
        .json()
        .await
        .context("The API returned connection details this version cannot read")?;

    connection.urls.mcp.ok_or_else(|| {
        anyhow!(
            "That node has no MCP endpoint. It is running a build older than the \
             Node Runtime that serves one; provision or upgrade it first."
        )
    })
}

#[allow(clippy::too_many_arguments)]
async fn install(
    ctx: &KnaixContext,
    client: McpClient,
    node_id: Option<String>,
    scope: Option<McpScope>,
    explicit_path: Option<PathBuf>,
    server_name: &str,
    key_flag: Option<String>,
    replace_keys: bool,
    dry_run: bool,
) -> Result<()> {
    validate_server_name(server_name)?;

    let home =
        crate::config::home().ok_or_else(|| anyhow!("Could not determine your home directory."))?;
    let cwd = std::env::current_dir().context("Could not determine the current directory")?;
    let (target_path, resolved_scope) =
        resolve_client_path(client, scope, explicit_path.as_deref(), &home, &cwd)?;

    let target = resolve_target(ctx, node_id)
        .await?
        .ok_or_else(|| anyhow!("No node selected. Run 'knaix list' to see your nodes."))?;

    let key_label = local_key_label(client, server_name);
    let (endpoint, token, active_keys) = match &target {
        Target::Local { base, instance_id } => {
            require_mcp_surface(ctx, base).await?;
            let url = format!("{}/mcp", base);
            if dry_run {
                (url, "kvk_<minted-on-install>".to_string(), None)
            } else {
                let (tok, count) =
                    mint_and_install_local_key(ctx, base, instance_id, &key_label, replace_keys)
                        .await?;
                (url, tok, Some(count))
            }
        }
        Target::Remote { uuid } => {
            let env_key = std::env::var(REMOTE_KEY_ENV)
                .ok()
                .filter(|v| !v.trim().is_empty());
            let resolved_key = key_flag.or(env_key);
            let tok = match resolved_key {
                Some(k) => {
                    validate_remote_key(&k)?;
                    k
                }
                None if dry_run => "kvk_YOUR_API_KEY".to_string(),
                None => {
                    return Err(anyhow!(
                        "A hosted node requires an API key from the dashboard (Keys tab). \
                         Pass --key <token> or set {REMOTE_KEY_ENV}."
                    ))
                    .coded(Code::Usage);
                }
            };
            let url = fetch_remote_mcp_url(ctx, uuid).await?;
            (url, tok, None)
        }
    };

    let existing = if target_path.exists() {
        Some(
            std::fs::read_to_string(&target_path)
                .with_context(|| format!("Could not read {}", target_path.display()))?,
        )
    } else {
        None
    };

    let entry = server_entry(client, &endpoint, &token);
    let (merged, replaced) = merge_server_entry(
        existing.as_deref(),
        client.root_key(),
        server_name,
        entry.clone(),
    )?;

    if !dry_run {
        crate::fs_util::write_private(&target_path, merged.as_bytes())
            .with_context(|| format!("Could not write {}", target_path.display()))?;
    }

    if ctx.output_format == "json" {
        let out = serde_json::json!({
            "action": "install",
            "dryRun": dry_run,
            "client": client.as_str(),
            "scope": resolved_scope.as_str(),
            "path": target_path.display().to_string(),
            "rootKey": client.root_key(),
            "serverName": server_name,
            "url": endpoint,
            "replaced": replaced,
            "activeLocalKeys": active_keys,
            "entry": entry,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    let verb = if dry_run {
        "Would configure"
    } else if replaced {
        "Updated"
    } else {
        "Configured"
    };
    println!(
        "{} {} {} ({}) at {}",
        "✓".green(),
        verb,
        client.display_name().bold(),
        server_name.cyan(),
        target_path.display().to_string().cyan()
    );
    println!("  {} {}", "Endpoint:".dimmed(), endpoint);
    if let Some(count) = active_keys {
        println!(
            "  {} minted local key '{}' ({} active key{} on this node)",
            "Key:".dimmed(),
            key_label,
            count,
            if count == 1 { "" } else { "s" }
        );
    }
    if dry_run {
        println!("\n{}", serde_json::to_string_pretty(&entry)?);
    } else {
        println!(
            "  {} Restart or reload {} if it does not pick up the server automatically.",
            "Next:".blue(),
            client.display_name()
        );
    }
    Ok(())
}

async fn uninstall(
    ctx: &KnaixContext,
    client: McpClient,
    node_id: Option<String>,
    scope: Option<McpScope>,
    explicit_path: Option<PathBuf>,
    server_name: &str,
    dry_run: bool,
) -> Result<()> {
    validate_server_name(server_name)?;

    let home =
        crate::config::home().ok_or_else(|| anyhow!("Could not determine your home directory."))?;
    let cwd = std::env::current_dir().context("Could not determine the current directory")?;
    let (target_path, resolved_scope) =
        resolve_client_path(client, scope, explicit_path.as_deref(), &home, &cwd)?;

    let mut removed_entry = false;
    if target_path.exists() {
        let existing = std::fs::read_to_string(&target_path)
            .with_context(|| format!("Could not read {}", target_path.display()))?;
        let (updated, found) = remove_server_entry(&existing, client.root_key(), server_name)?;
        removed_entry = found;
        if found && !dry_run {
            crate::fs_util::write_private(&target_path, updated.as_bytes())
                .with_context(|| format!("Could not write {}", target_path.display()))?;
        }
    }

    // Best-effort revocation of the matching local key if this machine has a
    // local node and the target resolves to it.
    let key_label = local_key_label(client, server_name);
    let mut revoked_key = false;
    if !dry_run {
        if let Ok(Some(Target::Local { base, instance_id })) = resolve_target(ctx, node_id).await {
            if let Ok(true) = revoke_local_key(ctx, &base, &instance_id, &key_label).await {
                revoked_key = true;
            }
        }
    }

    if ctx.output_format == "json" {
        let out = serde_json::json!({
            "action": "uninstall",
            "dryRun": dry_run,
            "client": client.as_str(),
            "scope": resolved_scope.as_str(),
            "path": target_path.display().to_string(),
            "serverName": server_name,
            "removed": removed_entry,
            "revokedLocalKey": revoked_key,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    if removed_entry {
        let verb = if dry_run { "Would remove" } else { "Removed" };
        println!(
            "{} {} '{}' from {} ({})",
            "✓".green(),
            verb,
            server_name.cyan(),
            client.display_name().bold(),
            target_path.display().to_string().dimmed()
        );
    } else {
        println!(
            "{} No '{}' entry found for {} at {}.",
            "Info:".blue(),
            server_name,
            client.display_name(),
            target_path.display()
        );
    }
    if revoked_key {
        println!(
            "  {} Revoked local key '{}' on the local node.",
            "✓".green(),
            key_label
        );
    }
    Ok(())
}

fn list_clients(ctx: &KnaixContext) -> Result<()> {
    let home =
        crate::config::home().ok_or_else(|| anyhow!("Could not determine your home directory."))?;
    let cwd = std::env::current_dir().context("Could not determine the current directory")?;

    let rows: Vec<Value> = McpClient::ALL
        .iter()
        .map(|&client| {
            let scope = client.default_scope();
            let (path, _) = resolve_client_path(client, Some(scope), None, &home, &cwd)
                .unwrap_or_else(|_| (PathBuf::new(), scope));
            serde_json::json!({
                "id": client.as_str(),
                "name": client.display_name(),
                "transport": client.transport_label(),
                "defaultScope": scope.as_str(),
                "rootKey": client.root_key(),
                "path": path.display().to_string(),
                "exists": path.exists(),
            })
        })
        .collect();

    if ctx.output_format == "json" {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }

    let mut table = Table::new();
    table
        .load_preset(UTF8_FULL_CONDENSED)
        .set_content_arrangement(ContentArrangement::Dynamic)
        .set_header(vec![
            Cell::new("Client").fg(Color::Cyan),
            Cell::new("Transport").fg(Color::Cyan),
            Cell::new("Default Scope").fg(Color::Cyan),
            Cell::new("Config Path").fg(Color::Cyan),
        ]);

    for row in &rows {
        table.add_row(vec![
            Cell::new(row["id"].as_str().unwrap_or("")),
            Cell::new(row["transport"].as_str().unwrap_or("")),
            Cell::new(row["defaultScope"].as_str().unwrap_or("")),
            Cell::new(row["path"].as_str().unwrap_or("")),
        ]);
    }
    println!("{table}");
    println!(
        "\n  Install with: {}",
        crate::brand::cmd("mcp install <client>")
    );
    Ok(())
}

fn local_key_label(client: McpClient, server_name: &str) -> String {
    format!("mcp:{}:{}", client.as_str(), server_name)
}

fn validate_server_name(name: &str) -> Result<()> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(anyhow!(
            "Invalid MCP server name '{}'. Use 1 to 64 letters, digits, '.', '_' or '-'.",
            name
        ))
        .coded(Code::Usage);
    }
    Ok(())
}

fn validate_remote_key(key: &str) -> Result<()> {
    let trimmed = key.trim();
    if !trimmed.starts_with(TOKEN_PREFIX)
        || trimmed.len() <= TOKEN_PREFIX.len()
        || trimmed.chars().any(char::is_whitespace)
    {
        return Err(anyhow!(
            "Invalid API key format. Expected a key starting with '{}'.",
            TOKEN_PREFIX
        ))
        .coded(Code::Usage);
    }
    Ok(())
}

fn os_app_config_dir(home: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        home.join("Library").join("Application Support")
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData").join("Roaming"))
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"))
    }
}

fn resolve_client_path(
    client: McpClient,
    scope: Option<McpScope>,
    explicit: Option<&Path>,
    home: &Path,
    cwd: &Path,
) -> Result<(PathBuf, McpScope)> {
    let resolved_scope = scope.unwrap_or_else(|| client.default_scope());
    if let Some(path) = explicit {
        return Ok((path.to_path_buf(), resolved_scope));
    }

    let path = match (client, resolved_scope) {
        (McpClient::ClaudeCode, McpScope::User) => home.join(".claude.json"),
        (McpClient::ClaudeCode, McpScope::Project) => cwd.join(".mcp.json"),
        (McpClient::Cursor, McpScope::User) => home.join(".cursor").join("mcp.json"),
        (McpClient::Cursor, McpScope::Project) => cwd.join(".cursor").join("mcp.json"),
        (McpClient::Vscode, McpScope::Project) => cwd.join(".vscode").join("mcp.json"),
        (McpClient::Vscode, McpScope::User) => os_app_config_dir(home)
            .join("Code")
            .join("User")
            .join("mcp.json"),
        (McpClient::Windsurf, McpScope::User) => home
            .join(".codeium")
            .join("windsurf")
            .join("mcp_config.json"),
        (McpClient::Windsurf, McpScope::Project) => cwd.join(".windsurf").join("mcp.json"),
        (McpClient::ClaudeDesktop, McpScope::User) => os_app_config_dir(home)
            .join("Claude")
            .join("claude_desktop_config.json"),
        (McpClient::ClaudeDesktop, McpScope::Project) => {
            return Err(anyhow!(
                "Claude Desktop only reads its user configuration file; omit --scope project."
            ))
            .coded(Code::Usage);
        }
    };
    Ok((path, resolved_scope))
}

fn server_entry(client: McpClient, url: &str, token: &str) -> Value {
    match client {
        McpClient::ClaudeDesktop => serde_json::json!({
            "command": "npx",
            "args": ["-y", "mcp-remote", url, "--header", "Authorization:${AUTH_HEADER}"],
            "env": { "AUTH_HEADER": format!("Bearer {}", token) }
        }),
        _ => serde_json::json!({
            "type": "http",
            "url": url,
            "headers": { "Authorization": format!("Bearer {}", token) }
        }),
    }
}

/// Merge `entry` into an existing client config file under `<root_key>[server_name]`,
/// preserving every unrelated top-level setting and other MCP server entry.
fn merge_server_entry(
    existing: Option<&str>,
    root_key: &str,
    server_name: &str,
    entry: Value,
) -> Result<(String, bool)> {
    let mut root: Map<String, Value> = match existing {
        Some(raw) if !raw.trim().is_empty() => match serde_json::from_str::<Value>(raw) {
            Ok(Value::Object(map)) => map,
            Ok(_) => {
                return Err(anyhow!(
                    "Existing config file is not a JSON object; refusing to overwrite it."
                ));
            }
            Err(e) => {
                return Err(anyhow!(
                    "Existing config file is not valid JSON ({}); refusing to overwrite it.",
                    e
                ));
            }
        },
        _ => Map::new(),
    };

    let servers_val = root
        .entry(root_key.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let servers = servers_val.as_object_mut().ok_or_else(|| {
        anyhow!(
            "Existing '{}' field is not a JSON object; refusing to overwrite it.",
            root_key
        )
    })?;

    let replaced = servers.insert(server_name.to_string(), entry).is_some();
    let mut out = serde_json::to_string_pretty(&Value::Object(root))?;
    out.push('\n');
    Ok((out, replaced))
}

/// Remove `<root_key>[server_name]` from a client config file without touching
/// other servers or settings.
fn remove_server_entry(
    existing: &str,
    root_key: &str,
    server_name: &str,
) -> Result<(String, bool)> {
    if existing.trim().is_empty() {
        return Ok((String::new(), false));
    }
    let mut root = match serde_json::from_str::<Value>(existing) {
        Ok(Value::Object(map)) => map,
        Ok(_) => {
            return Err(anyhow!(
                "Existing config file is not a JSON object; refusing to modify it."
            ));
        }
        Err(e) => {
            return Err(anyhow!(
                "Existing config file is not valid JSON ({}); refusing to modify it.",
                e
            ));
        }
    };

    let removed = root
        .get_mut(root_key)
        .and_then(Value::as_object_mut)
        .and_then(|map| map.remove(server_name))
        .is_some();

    let mut out = serde_json::to_string_pretty(&Value::Object(root))?;
    out.push('\n');
    Ok((out, removed))
}

/// Refuse early if the node cannot serve MCP, and say which reason it is.
///
/// A `GET` on the endpoint is the whole probe. It changes nothing, needs no key,
/// and the three answers a node can give are already distinct:
///
/// - **405**: served. The endpoint is stateless and offers no SSE stream, so
///   the spec has it refuse a GET; reaching that refusal proves the route is
///   mounted. A node that later grows a stream would answer 200, which is just
///   as good an answer to the only question being asked.
/// - **404**: no MCP surface. The node predates it. This is the case worth
///   catching, because the credential push it would otherwise be followed by
///   succeeds on these nodes, leaving a printed config that looks ready and
///   fails in the user's editor instead.
/// - **503**: mounted but refusing, because the node is not bound to an
///   instance. Telling this user to pull a newer image would send them to fix
///   something that is not broken.
///
/// Anything else is treated as served: the question is whether the route exists,
/// and a node answering 401 or 400 has answered it.
async fn require_mcp_surface(ctx: &KnaixContext, base: &str) -> Result<()> {
    let url = format!("{}/mcp", base);
    let response = ctx.client.get(&url).send().await.with_context(|| {
        format!(
            "Could not reach the local node at {}. Is it running? Try '{}'.",
            base,
            crate::brand::cmd("local up")
        )
    })?;

    match response.status().as_u16() {
        404 => Err(anyhow!(
            "This node does not serve MCP. Its image predates the endpoint, so there \
             is nothing for a client to connect to yet.\n       Fetch the current \
             runtime with '{}', then run this again.",
            crate::brand::cmd("local up --pull")
        )),
        503 => Err(anyhow!(
            "This node is running but not bound to an instance, so it refuses every \
             route including MCP.\n       Restart it with '{}'.",
            crate::brand::cmd("local up")
        )),
        _ => Ok(()),
    }
}

/// Mint a `kvk_` token. Same shape as a control-plane key so the node's guard,
/// which checks the prefix before anything else, treats it identically.
pub(crate) fn mint_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).expect("failed to read OS randomness");
    format!("{}{}", TOKEN_PREFIX, crate::fs_util::hex_encode(&bytes))
}

/// A v4-shaped id for the key row, which the node's credential route validates.
pub(crate) fn new_key_id() -> String {
    let mut b = [0u8; 16];
    getrandom::getrandom(&mut b).expect("failed to read OS randomness");
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: Vec<String> = b.iter().map(|x| format!("{:02x}", x)).collect();
    format!(
        "{}-{}-{}-{}-{}",
        h[0..4].join(""),
        h[4..6].join(""),
        h[6..8].join(""),
        h[8..10].join(""),
        h[10..16].join("")
    )
}

/// Digest a token the way the node does, so the two agree on what matches.
/// Must stay byte-identical to `hashToken` on both the node and the control
/// plane: this produces the digest they compare against.
pub(crate) fn hash_token(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    crate::fs_util::hex_encode(&digest)
}

/// What the node says it did with a pushed key set.
#[derive(Deserialize)]
struct SyncResponse {
    /// False when the node already holds a set at this version or newer, in
    /// which case the pushed key was discarded and does not work.
    applied: bool,
    held_version: u64,
}

/// Mint a local key and sync the full active key set to the local node.
///
/// Unless `replace_all` is true, existing keys with different labels stay
/// active so wiring Cursor does not invalidate Claude Code or `knaix api`.
/// Re-running with the same label rotates just that client's key.
pub(crate) async fn mint_and_install_local_key(
    ctx: &KnaixContext,
    base: &str,
    instance_id: &str,
    label: &str,
    replace_all: bool,
) -> Result<(String, usize)> {
    let token = mint_token();
    let record = LocalKeyRecord {
        id: new_key_id(),
        label: label.to_string(),
        token_hash: hash_token(&token),
        scopes: LOCAL_SCOPES.iter().map(|s| (*s).to_string()).collect(),
        expires_at: None,
    };

    let mut keys = if replace_all {
        Vec::new()
    } else {
        local::load_api_keys(instance_id)
            .into_iter()
            .filter(|k| k.label != label)
            .collect()
    };
    keys.push(record);

    sync_local_keys(ctx, base, instance_id, &keys).await?;
    local::save_api_keys(instance_id, keys.clone())?;
    Ok((token, keys.len()))
}

/// Remove the local key matching `label` and re-sync the remaining set.
pub(crate) async fn revoke_local_key(
    ctx: &KnaixContext,
    base: &str,
    instance_id: &str,
    label: &str,
) -> Result<bool> {
    let existing = local::load_api_keys(instance_id);
    let remaining: Vec<LocalKeyRecord> =
        existing.into_iter().filter(|k| k.label != label).collect();
    if remaining.len() == local::load_api_keys(instance_id).len() {
        return Ok(false);
    }
    sync_local_keys(ctx, base, instance_id, &remaining).await?;
    local::save_api_keys(instance_id, remaining)?;
    Ok(true)
}

/// Install a key set on the local node.
///
/// A push only lands if its version is strictly newer than the one the node
/// holds; anything older or equal is discarded as stale, and the node reports
/// that in `applied` rather than as an error. So this reads the answer instead
/// of trusting the status code, and pushes again one past whatever the node
/// turned out to be holding. Without that, two runs in the same instant printed
/// a second key that had never been installed and answered 401 on first use.
///
/// The first push deliberately carries version 0, the lowest a node can accept.
/// A timestamp would be simpler and is wrong: the control plane versions its own
/// pushes with a per-instance counter that increments by one, so a key set
/// stamped with the current epoch would sit billions of versions above anything
/// it can ever send, and every later push it made -- including a revocation --
/// would be discarded while it reported success. Staying in the counter's number
/// space costs one extra round trip against loopback and cannot poison it.
pub(crate) async fn sync_local_keys(
    ctx: &KnaixContext,
    base: &str,
    instance_id: &str,
    keys: &[LocalKeyRecord],
) -> Result<()> {
    let first = push_keys(ctx, base, instance_id, keys, 0).await?;
    if first.applied {
        return Ok(());
    }

    let retry = push_keys(ctx, base, instance_id, keys, first.held_version + 1).await?;
    if retry.applied {
        return Ok(());
    }
    Err(anyhow!(
        "The local node kept a newer key set (version {}) and did not install this key. \
         Run the command again.",
        retry.held_version
    ))
}

/// One credential push. The set is a replacement, so callers pass the full
/// active digest list to add or revoke keys atomically.
async fn push_keys(
    ctx: &KnaixContext,
    base: &str,
    instance_id: &str,
    keys: &[LocalKeyRecord],
    version: u64,
) -> Result<SyncResponse> {
    let url = format!("{}/api/credentials/sync", base);
    let wire_keys: Vec<Value> = keys
        .iter()
        .map(|k| {
            let mut obj = serde_json::json!({
                "id": k.id,
                "token_hash": k.token_hash,
                "scopes": k.scopes,
            });
            if let Some(exp) = &k.expires_at {
                obj["expires_at"] = Value::String(exp.clone());
            }
            obj
        })
        .collect();
    let body = serde_json::json!({
        "instance_id": instance_id,
        "version": version,
        "keys": wire_keys,
    });

    let response = ctx
        .client
        .post(&url)
        .json(&body)
        .send()
        .await
        .with_context(|| {
            format!(
                "Could not reach the local node at {}. Is it running? Try '{}'.",
                base,
                crate::brand::cmd("local up")
            )
        })?;

    if !response.status().is_success() {
        let status = response.status();
        let detail = response.text().await.unwrap_or_default();
        return Err(anyhow!(
            "The local node refused the key ({}): {}",
            status,
            detail.trim()
        ));
    }

    response
        .json::<SyncResponse>()
        .await
        .context("The local node answered the key push in a shape this version cannot read")
}

/// The three shapes a client asks for its config in.
///
/// Named by shape, not by vendor. The node implements the protocol and nothing
/// else, so what a user needs is the shape their client takes: a command, an
/// HTTP server object, or a stdio bridge for a client that only launches local
/// processes. Every client falls into one, including ones that do not exist yet.
///
/// Two facts are all any of them carry -- the node's URL and the key as an
/// `Authorization` header -- so a client whose format is none of these three is
/// still one substitution away.
///
/// The wrapper key is the one thing that genuinely differs between config-file
/// clients: most take `mcpServers`, and VS Code takes `servers`. It is called
/// out rather than picked, because guessing wrong produces a file the client
/// silently ignores.
fn print_block(url: &str, token: &str, json_only: bool) -> Result<()> {
    let block = serde_json::json!({
        "mcpServers": {
            SERVER_NAME: {
                "type": "http",
                "url": url,
                "headers": { "Authorization": format!("Bearer {}", token) }
            }
        }
    });
    let rendered = serde_json::to_string_pretty(&block)?;

    if json_only {
        println!("{}", rendered);
        return Ok(());
    }

    println!(
        "{}",
        "A command, for a client that registers servers itself".bold()
    );
    println!("  {} Claude Code", "·".dimmed());
    println!(
        "  claude mcp add --transport http {} {} --header \"Authorization: Bearer {}\"",
        SERVER_NAME, url, token
    );
    println!();
    println!("{}", "An HTTP server object, for a config file".bold());
    println!(
        "  {} Cursor, Windsurf and most others use {}; VS Code uses {}",
        "·".dimmed(),
        "\"mcpServers\"".cyan(),
        "\"servers\"".cyan()
    );
    println!("{}", rendered);
    println!();
    println!(
        "{}",
        "A stdio bridge, for a client that cannot dial HTTP".bold()
    );
    println!(
        "  {} Claude Desktop, and anything else that only launches local processes",
        "·".dimmed()
    );
    println!("{}", bridge_block(url, token)?);
    Ok(())
}

/// A stdio bridge to the node's HTTP endpoint, for a client that launches
/// servers as local processes and cannot dial one.
///
/// The header argument carries no space around the colon and its value lives in
/// `env`: several clients mangle spaces inside `args` when they invoke npx, and
/// the token would arrive truncated.
fn bridge_block(url: &str, token: &str) -> Result<String> {
    let block = serde_json::json!({
        "mcpServers": {
            SERVER_NAME: {
                "command": "npx",
                "args": ["-y", "mcp-remote", url, "--header", "Authorization:${AUTH_HEADER}"],
                "env": { "AUTH_HEADER": format!("Bearer {}", token) }
            }
        }
    });
    Ok(serde_json::to_string_pretty(&block)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The golden vector asserted on the node and in the control plane. If this
    /// drifts, a key minted here hashes to something the node will never match
    /// and the printed config fails with an invalid-key error that names nothing
    /// useful.
    #[test]
    fn hashes_a_token_the_way_the_node_does() {
        assert_eq!(
            hash_token("kvk_golden_vector"),
            hex_sha256("kvk_golden_vector")
        );
        // Known-answer check, independent of the implementation above.
        assert_eq!(
            hash_token("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    fn hex_sha256(input: &str) -> String {
        Sha256::digest(input.as_bytes())
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect()
    }

    #[test]
    fn mints_a_token_the_node_guard_will_accept() {
        let token = mint_token();
        assert!(token.starts_with(TOKEN_PREFIX));
        // 32 random bytes, hex-encoded.
        assert_eq!(token.len(), TOKEN_PREFIX.len() + 64);
        assert_ne!(token, mint_token());
    }

    #[test]
    fn mints_key_ids_the_node_route_accepts_as_uuids() {
        let id = new_key_id();
        assert_eq!(id.len(), 36);
        assert_eq!(id.chars().nth(14), Some('4'));
        assert!(matches!(id.chars().nth(19), Some('8' | '9' | 'a' | 'b')));
    }

    /// Serve one canned status on a loopback port and return its base URL.
    /// Records how many requests arrived, which is how the ordering assertion
    /// below tells a probe that refused from one that went on to push a key.
    fn node_answering(
        status: &'static str,
        body: &'static str,
    ) -> (String, std::sync::Arc<std::sync::Mutex<usize>>) {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = std::sync::Arc::new(std::sync::Mutex::new(0usize));
        let counted = hits.clone();

        std::thread::spawn(move || {
            use std::io::{Read, Write};
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                *counted.lock().unwrap() += 1;
                let response = format!(
                    "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    status,
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });

        (format!("http://127.0.0.1:{}", port), hits)
    }

    /// The answer a node that serves MCP actually gives a GET: the endpoint is
    /// stateless, so the spec has it refuse the stream. Verified against a real
    /// Node Runtime, which is where this status comes from.
    #[tokio::test]
    async fn treats_the_spec_s_refusal_of_a_get_as_proof_the_route_is_mounted() {
        let (base, _) = node_answering(
            "405 Method Not Allowed",
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"This endpoint offers no SSE stream."}}"#,
        );
        let ctx = KnaixContext::new("text".to_string());
        assert!(require_mcp_surface(&ctx, &base).await.is_ok());
    }

    /// The case this probe exists for. A node whose image predates MCP still
    /// accepts the credential push, so without the probe the command installs a
    /// key, prints a config, and fails only once the user opens their editor.
    #[tokio::test]
    async fn names_the_remedy_when_the_node_predates_the_endpoint() {
        let (base, _) = node_answering("404 Not Found", r#"{"error":"not found"}"#);
        let ctx = KnaixContext::new("text".to_string());

        let err = require_mcp_surface(&ctx, &base)
            .await
            .expect_err("a node without the route must not be printed a config");
        let message = err.to_string();
        assert!(message.contains("predates"), "{}", message);
        assert!(
            message.contains("--pull"),
            "the remedy must be named: {}",
            message
        );
    }

    /// An unbound node has the route and refuses it. Telling this user to pull a
    /// newer image would send them to fix something that is not broken.
    #[tokio::test]
    async fn tells_an_unbound_node_apart_from_an_old_one() {
        let (base, _) = node_answering(
            "503 Service Unavailable",
            r#"{"error":"node is not bound to an instance (KB_INSTANCE_ID unset); refusing routes"}"#,
        );
        let ctx = KnaixContext::new("text".to_string());

        let message = require_mcp_surface(&ctx, &base)
            .await
            .expect_err("an unbound node cannot serve MCP either")
            .to_string();
        assert!(message.contains("not bound"), "{}", message);
        assert!(
            !message.contains("--pull"),
            "an unbound node is not an old one: {}",
            message
        );
    }

    /// The whole reason the probe runs before the mint: installing a key
    /// replaces the node's entire key set, so a command that cannot succeed must
    /// not have touched it.
    #[tokio::test]
    async fn refuses_before_it_can_replace_the_node_s_key_set() {
        let (base, hits) = node_answering("404 Not Found", r#"{"error":"not found"}"#);
        let ctx = KnaixContext::new("text".to_string());

        local(&ctx, &base, "3f2504e0-4f89-41d3-9a0c-0305e82c3301", false)
            .await
            .expect_err("a node without MCP must not get a key installed");

        assert_eq!(
            *hits.lock().unwrap(),
            1,
            "only the probe should have been sent; a credential push would be a \
             second request and would have replaced the node's key set"
        );
    }

    /// The staleness rule the node applies is `version <= held`, so a push has
    /// to clear what the node holds -- and must not overshoot it, because the
    /// control plane versions its own pushes with a counter that steps by one
    /// and could never catch up to a timestamp. Both halves are pinned here:
    /// the first push starts at 0, and a discarded one is retried at held + 1.
    #[tokio::test]
    async fn retries_one_past_the_version_the_node_turned_out_to_hold() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();

        // First push is discarded as stale, second must carry held + 1.
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
        let recorded = seen.clone();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            for (i, stream) in listener.incoming().enumerate().take(2) {
                let mut stream = stream.unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap();
                let request = String::from_utf8_lossy(&buf[..n]).to_string();
                let version = request
                    .split("\"version\":")
                    .nth(1)
                    .and_then(|rest| rest.split(&[',', '}'][..]).next())
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .unwrap();
                recorded.lock().unwrap().push(version);

                let body = if i == 0 {
                    r#"{"accepted":1,"applied":false,"held_version":9000}"#
                } else {
                    r#"{"accepted":1,"applied":true,"held_version":9001}"#
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });

        let ctx = KnaixContext::new("text".to_string());
        let base = format!("http://127.0.0.1:{}", port);
        let record = LocalKeyRecord {
            id: new_key_id(),
            label: "mcp".to_string(),
            token_hash: hash_token("kvk_test"),
            scopes: LOCAL_SCOPES.iter().map(|s| (*s).to_string()).collect(),
            expires_at: None,
        };
        sync_local_keys(
            &ctx,
            &base,
            "3f2504e0-4f89-41d3-9a0c-0305e82c3301",
            &[record],
        )
        .await
        .expect("the retry should install the key");

        let versions = seen.lock().unwrap().clone();
        assert_eq!(versions.len(), 2, "a discarded push must be retried");
        assert_eq!(versions[0], 0, "the probe must start at the lowest version");
        assert_eq!(
            versions[1], 9001,
            "the retry must clear the held version by exactly one, staying in \
             the control plane's counter space"
        );
    }

    #[test]
    fn validates_server_names_and_remote_keys() {
        assert!(validate_server_name("kovalent").is_ok());
        assert!(validate_server_name("work-node_1.local").is_ok());
        assert!(validate_server_name("").is_err());
        assert!(validate_server_name("bad name").is_err());
        assert!(validate_server_name("bad/name").is_err());
        assert!(validate_server_name(&"a".repeat(65)).is_err());

        assert!(validate_remote_key("kvk_abc123").is_ok());
        assert!(validate_remote_key("kvk_").is_err());
        assert!(validate_remote_key("sk_wrong").is_err());
        assert!(validate_remote_key("kvk_has space").is_err());
    }

    #[test]
    fn resolves_client_paths_and_rejects_project_scope_for_claude_desktop() {
        let home = Path::new("/tmp/home");
        let cwd = Path::new("/tmp/repo");

        let (p, s) = resolve_client_path(McpClient::ClaudeCode, None, None, home, cwd).unwrap();
        assert_eq!(s, McpScope::User);
        assert_eq!(p, home.join(".claude.json"));

        let (p, s) = resolve_client_path(
            McpClient::ClaudeCode,
            Some(McpScope::Project),
            None,
            home,
            cwd,
        )
        .unwrap();
        assert_eq!(s, McpScope::Project);
        assert_eq!(p, cwd.join(".mcp.json"));

        let (p, s) = resolve_client_path(McpClient::Cursor, None, None, home, cwd).unwrap();
        assert_eq!(s, McpScope::User);
        assert_eq!(p, home.join(".cursor").join("mcp.json"));

        let (p, _) =
            resolve_client_path(McpClient::Cursor, Some(McpScope::Project), None, home, cwd)
                .unwrap();
        assert_eq!(p, cwd.join(".cursor").join("mcp.json"));

        let (p, s) = resolve_client_path(McpClient::Vscode, None, None, home, cwd).unwrap();
        assert_eq!(s, McpScope::Project);
        assert_eq!(p, cwd.join(".vscode").join("mcp.json"));

        let (p, s) =
            resolve_client_path(McpClient::Vscode, Some(McpScope::User), None, home, cwd).unwrap();
        assert_eq!(s, McpScope::User);
        assert!(p.ends_with(Path::new("Code").join("User").join("mcp.json")));

        let (p, _) = resolve_client_path(McpClient::Windsurf, None, None, home, cwd).unwrap();
        assert_eq!(
            p,
            home.join(".codeium")
                .join("windsurf")
                .join("mcp_config.json")
        );

        let (p, _) = resolve_client_path(
            McpClient::Windsurf,
            Some(McpScope::Project),
            None,
            home,
            cwd,
        )
        .unwrap();
        assert_eq!(p, cwd.join(".windsurf").join("mcp.json"));

        let (p, _) = resolve_client_path(McpClient::ClaudeDesktop, None, None, home, cwd).unwrap();
        assert!(p.ends_with(Path::new("Claude").join("claude_desktop_config.json")));

        let err = resolve_client_path(
            McpClient::ClaudeDesktop,
            Some(McpScope::Project),
            None,
            home,
            cwd,
        )
        .expect_err("Claude Desktop does not support project scope");
        assert_eq!(crate::exit::code_of(&err), Code::Usage);

        let custom = Path::new("/tmp/custom.json");
        let (p, _) = resolve_client_path(McpClient::Cursor, None, Some(custom), home, cwd).unwrap();
        assert_eq!(p, custom);
    }

    #[test]
    fn merges_and_removes_server_entries_without_touching_unrelated_config() {
        let initial = r#"{
  "theme": "light",
  "mcpServers": {
    "github": { "type": "http", "url": "https://api.github.com/mcp" }
  }
}"#;
        let entry = server_entry(McpClient::Cursor, "http://127.0.0.1:8080/mcp", "kvk_abc");
        let (merged, replaced) =
            merge_server_entry(Some(initial), "mcpServers", "kovalent", entry.clone()).unwrap();
        assert!(!replaced);
        let parsed: Value = serde_json::from_str(&merged).unwrap();
        assert_eq!(parsed["theme"], "light");
        assert_eq!(
            parsed["mcpServers"]["github"]["url"],
            "https://api.github.com/mcp"
        );
        assert_eq!(
            parsed["mcpServers"]["kovalent"]["url"],
            "http://127.0.0.1:8080/mcp"
        );

        // Re-installing updates in place and reports replaced = true.
        let (updated, replaced2) =
            merge_server_entry(Some(&merged), "mcpServers", "kovalent", entry).unwrap();
        assert!(replaced2);

        // Removing deletes only kovalent and preserves github and theme.
        let (after_rm, removed) = remove_server_entry(&updated, "mcpServers", "kovalent").unwrap();
        assert!(removed);
        let parsed_rm: Value = serde_json::from_str(&after_rm).unwrap();
        assert_eq!(parsed_rm["theme"], "light");
        assert!(parsed_rm["mcpServers"]["github"].is_object());
        assert!(parsed_rm["mcpServers"].get("kovalent").is_none());

        // Second remove reports false cleanly.
        let (_, removed_again) = remove_server_entry(&after_rm, "mcpServers", "kovalent").unwrap();
        assert!(!removed_again);

        // Creating from scratch works when file did not exist.
        let bridge = server_entry(
            McpClient::ClaudeDesktop,
            "http://127.0.0.1:8080/mcp",
            "kvk_desk",
        );
        assert_eq!(bridge["command"], "npx");
        assert_eq!(bridge["env"]["AUTH_HEADER"], "Bearer kvk_desk");
        let (fresh, was_rep) = merge_server_entry(None, "servers", "kovalent", bridge).unwrap();
        assert!(!was_rep);
        assert!(serde_json::from_str::<Value>(&fresh).unwrap()["servers"]["kovalent"].is_object());
    }

    #[test]
    fn refuses_malformed_or_non_object_config_files() {
        let entry = server_entry(McpClient::Cursor, "http://127.0.0.1:8080/mcp", "kvk_abc");
        assert!(merge_server_entry(
            Some("{not valid json"),
            "mcpServers",
            "kovalent",
            entry.clone()
        )
        .is_err());
        assert!(
            merge_server_entry(Some("[1, 2, 3]"), "mcpServers", "kovalent", entry.clone()).is_err()
        );
        assert!(merge_server_entry(
            Some(r#"{"mcpServers": "nope"}"#),
            "mcpServers",
            "kovalent",
            entry
        )
        .is_err());

        assert!(remove_server_entry("{bad", "mcpServers", "kovalent").is_err());
        assert!(remove_server_entry("[]", "mcpServers", "kovalent").is_err());
        assert!(
            !remove_server_entry("   ", "mcpServers", "kovalent")
                .unwrap()
                .1
        );
    }

    #[tokio::test]
    async fn additive_local_keys_preserve_earlier_clients_and_revoke_selectively() {
        let _home = crate::config::ScratchHome::new();
        let instance_id = "3f2504e0-4f89-41d3-9a0c-0305e82c3301";

        let api = crate::testing::fake_api(vec![
            ("GET /mcp", 405, serde_json::json!({"error": "no sse"})),
            (
                "POST /api/credentials/sync",
                200,
                serde_json::json!({"accepted": 1, "applied": true, "held_version": 1}),
            ),
        ])
        .await;
        let port: u16 = api.url.rsplit(':').next().unwrap().parse().unwrap();
        let local_state = local::LocalNode {
            port,
            instance_id: instance_id.to_string(),
            image: "img".to_string(),
            engine: local::LocalEngine::Container,
            container_runtime: None,
            pid: None,
            data_dir: None,
            sandbox: None,
            bind_host: None,
            model_url: None,
            model: None,
            remote_id: None,
            relay_pid: None,
            generation_timeout_secs: None,
            api_keys: Vec::new(),
        };
        let mut local_path = crate::config::get_config_path();
        local_path.pop();
        local_path.push("local.json");
        crate::fs_util::write_private(
            &local_path,
            serde_json::to_string_pretty(&local_state)
                .unwrap()
                .as_bytes(),
        )
        .unwrap();

        let ctx = KnaixContext::new("json".to_string());
        let cursor_cfg = _home.0.join("cursor-mcp.json");
        let claude_cfg = _home.0.join("claude-mcp.json");

        // Dry run does not mint or write anything.
        install(
            &ctx,
            McpClient::Cursor,
            Some("local".into()),
            None,
            Some(cursor_cfg.clone()),
            "kovalent",
            None,
            false,
            true,
        )
        .await
        .unwrap();
        assert!(!cursor_cfg.exists());
        assert!(local::load_api_keys(instance_id).is_empty());

        // Install Cursor, then Claude Code: both keys remain active on the node.
        install(
            &ctx,
            McpClient::Cursor,
            Some("local".into()),
            None,
            Some(cursor_cfg.clone()),
            "kovalent",
            None,
            false,
            false,
        )
        .await
        .unwrap();
        assert_eq!(local::load_api_keys(instance_id).len(), 1);
        assert!(cursor_cfg.exists());

        install(
            &ctx,
            McpClient::ClaudeCode,
            Some("local".into()),
            None,
            Some(claude_cfg.clone()),
            "kovalent",
            None,
            false,
            false,
        )
        .await
        .unwrap();
        let keys_after_two = local::load_api_keys(instance_id);
        assert_eq!(keys_after_two.len(), 2);

        // Verify the second sync pushed BOTH key digests to the node.
        let sync_calls: Vec<_> = api
            .calls()
            .into_iter()
            .filter(|c| c.route == "POST /api/credentials/sync")
            .collect();
        assert_eq!(
            sync_calls.last().unwrap().body["keys"]
                .as_array()
                .unwrap()
                .len(),
            2
        );

        // Re-installing Cursor rotates only Cursor's key (still 2 active keys).
        install(
            &ctx,
            McpClient::Cursor,
            Some("local".into()),
            None,
            Some(cursor_cfg.clone()),
            "kovalent",
            None,
            false,
            false,
        )
        .await
        .unwrap();
        assert_eq!(local::load_api_keys(instance_id).len(), 2);

        // Uninstalling Cursor removes its entry and revokes only Cursor's key.
        uninstall(
            &ctx,
            McpClient::Cursor,
            Some("local".into()),
            None,
            Some(cursor_cfg.clone()),
            "kovalent",
            false,
        )
        .await
        .unwrap();
        let remaining = local::load_api_keys(instance_id);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].label, "mcp:claude-code:kovalent");

        let cursor_json: Value =
            serde_json::from_str(&std::fs::read_to_string(&cursor_cfg).unwrap()).unwrap();
        assert!(cursor_json["mcpServers"].get("kovalent").is_none());

        // `clients` listing succeeds in both text and json modes.
        list_clients(&ctx).unwrap();
        list_clients(&KnaixContext::new("text".to_string())).unwrap();
    }

    #[tokio::test]
    async fn hosted_install_requires_api_key_unless_dry_run() {
        let _home = crate::config::ScratchHome::new();
        let uuid = "11111111-1111-4111-8111-111111111111";
        let api = crate::testing::fake_api(vec![
            (
                "GET /api/instances",
                200,
                serde_json::json!({
                    "data": [{ "id": uuid, "name": "acme-prod", "state": "running" }]
                }),
            ),
            (
                "GET /api/nodes/11111111-1111-4111-8111-111111111111/connection",
                200,
                serde_json::json!({
                    "urls": { "mcp": "http://my-node.tailnet:8080/mcp" }
                }),
            ),
        ])
        .await;
        let mut ctx = KnaixContext::new("text".to_string());
        ctx.config.api_url = api.url.clone();
        ctx.config.token = Some("sess-tok".into());

        let cfg = _home.0.join("hosted-cursor.json");
        let err = install(
            &ctx,
            McpClient::Cursor,
            Some(uuid.into()),
            None,
            Some(cfg.clone()),
            "kovalent",
            None,
            false,
            false,
        )
        .await
        .expect_err("hosted install without --key must fail");
        assert_eq!(crate::exit::code_of(&err), Code::Usage);

        // Dry run succeeds without a key and leaves disk untouched.
        install(
            &ctx,
            McpClient::Cursor,
            Some(uuid.into()),
            None,
            Some(cfg.clone()),
            "kovalent",
            None,
            false,
            true,
        )
        .await
        .unwrap();
        assert!(!cfg.exists());

        // With an explicit --key, hosted install writes the real endpoint and key.
        dispatch(
            &ctx,
            McpAction::Install {
                client: McpClient::Cursor,
                node_id: Some(uuid.into()),
                scope: None,
                path: Some(cfg.clone()),
                name: "kovalent".into(),
                key: Some("kvk_hosted123".into()),
                replace_keys: false,
                dry_run: false,
            },
            None,
        )
        .await
        .unwrap();
        let written: Value = serde_json::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(
            written["mcpServers"]["kovalent"]["url"],
            "http://my-node.tailnet:8080/mcp"
        );
        assert_eq!(
            written["mcpServers"]["kovalent"]["headers"]["Authorization"],
            "Bearer kvk_hosted123"
        );

        // Hosted print mode and uninstall via dispatch also succeed.
        remote(&ctx, uuid).await.unwrap();
        dispatch(
            &ctx,
            McpAction::Uninstall {
                client: McpClient::Cursor,
                node_id: Some(uuid.into()),
                scope: None,
                path: Some(cfg.clone()),
                name: "kovalent".into(),
                dry_run: false,
            },
            None,
        )
        .await
        .unwrap();
        dispatch(&ctx, McpAction::Clients, None).await.unwrap();

        // Hosted node without an MCP endpoint fails with a clear upgrade hint.
        let old_api = crate::testing::fake_api(vec![(
            "GET /api/nodes/11111111-1111-4111-8111-111111111111/connection",
            200,
            serde_json::json!({ "urls": { "mcp": null } }),
        )])
        .await;
        ctx.config.api_url = old_api.url.clone();
        let err = fetch_remote_mcp_url(&ctx, uuid).await.unwrap_err();
        assert!(err.to_string().contains("no MCP endpoint"));

        // Non-200 connection response maps its status cleanly.
        let forbidden = crate::testing::fake_api(vec![(
            "GET /api/nodes/11111111-1111-4111-8111-111111111111/connection",
            403,
            serde_json::json!({ "error": "forbidden" }),
        )])
        .await;
        ctx.config.api_url = forbidden.url.clone();
        let err = fetch_remote_mcp_url(&ctx, uuid).await.unwrap_err();
        assert_eq!(crate::exit::code_of(&err), Code::for_status(403));
    }
}
