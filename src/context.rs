//! Named environment contexts (`knaix context`) and active identity reporting
//! (`knaix whoami`).

use crate::config::{load_config, load_stored_config, save_config, ContextProfile};
use crate::exit::{Code, WithCode};
use crate::nodes::KnaixContext;
use anyhow::{anyhow, Result};
use colored::*;
use comfy_table::{presets::UTF8_FULL_CONDENSED, ContentArrangement, Table};
use serde::Serialize;

/// Validate a context name (1..=64 ASCII alphanumeric, `.`, `_`, or `-`).
pub fn validate_name(name: &str) -> Result<()> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(anyhow!(
            "Invalid context name '{name}'. Use 1-64 letters, digits, '.', '_' or '-'."
        ))
        .coded(Code::Usage);
    }
    Ok(())
}

/// Add or update a named context profile.
pub fn add(
    ctx: &KnaixContext,
    name: &str,
    api_url: Option<String>,
    default_node_id: Option<String>,
    ca_cert: Option<String>,
    activate: bool,
) -> Result<()> {
    validate_name(name)?;
    if let Some(ref ca) = ca_cert {
        crate::fs_util::load_extra_ca_certs(std::path::Path::new(ca)).coded(Code::Precondition)?;
    }

    let mut stored = load_stored_config();
    let existing = stored.contexts.get(name).cloned();
    let profile = ContextProfile {
        api_url: api_url
            .or_else(|| existing.as_ref().map(|e| e.api_url.clone()))
            .unwrap_or_else(|| stored.api_url.clone()),
        username: existing.as_ref().and_then(|e| e.username.clone()),
        token: existing.as_ref().and_then(|e| e.token.clone()),
        default_node_id: default_node_id
            .or_else(|| existing.as_ref().and_then(|e| e.default_node_id.clone())),
        ca_cert: ca_cert.or_else(|| existing.as_ref().and_then(|e| e.ca_cert.clone())),
    };

    stored.contexts.insert(name.to_string(), profile.clone());
    if activate {
        if let Some(old) = stored.active_context.clone() {
            if old != name && stored.contexts.contains_key(&old) {
                let snap = stored.snapshot_active();
                stored.contexts.insert(old, snap);
            }
        } else if name != "default"
            && !stored.contexts.contains_key("default")
            && (stored.token.is_some()
                || stored.default_node_id.is_some()
                || stored.ca_cert.is_some())
        {
            // Preserve an existing unnamed session under `default` instead of
            // discarding its token or default node on first context switch.
            let snap = stored.snapshot_active();
            stored.contexts.insert("default".to_string(), snap);
        }
        stored.apply_profile(&profile);
        stored.active_context = Some(name.to_string());
    }
    save_config(&stored)?;

    if ctx.output_format == "json" {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "name": name,
                "apiUrl": profile.api_url,
                "defaultNode": profile.default_node_id,
                "active": stored.active_context.as_deref() == Some(name),
            }))?
        );
    } else {
        ctx.info(&format!(
            "{} Saved context {} ({}){}.",
            "✓".green(),
            name.cyan().bold(),
            profile.api_url,
            if activate { " and switched to it" } else { "" }
        ));
    }
    Ok(())
}

/// Switch to a saved context, snapshotting the previous active context first.
pub fn use_context(ctx: &KnaixContext, name: &str) -> Result<()> {
    let mut stored = load_stored_config();
    let Some(target) = stored.contexts.get(name).cloned() else {
        return Err(anyhow!(
            "No context named '{name}'. Run `knaix context list` to see saved contexts."
        ))
        .coded(Code::NotFound);
    };

    if let Some(old) = stored.active_context.clone() {
        if old != name && stored.contexts.contains_key(&old) {
            let snap = stored.snapshot_active();
            stored.contexts.insert(old, snap);
        }
    } else if name != "default"
        && !stored.contexts.contains_key("default")
        && (stored.token.is_some() || stored.default_node_id.is_some() || stored.ca_cert.is_some())
    {
        let snap = stored.snapshot_active();
        stored.contexts.insert("default".to_string(), snap);
    }

    stored.apply_profile(&target);
    stored.active_context = Some(name.to_string());
    save_config(&stored)?;

    if ctx.output_format == "json" {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "context": name,
                "apiUrl": target.api_url,
                "username": target.username,
                "defaultNode": target.default_node_id,
            }))?
        );
    } else {
        println!(
            "{} Switched to context {} ({}).",
            "✓".green(),
            name.cyan().bold(),
            target.api_url.dimmed()
        );
    }
    Ok(())
}

/// Delete a saved context.
pub fn remove(ctx: &KnaixContext, name: &str) -> Result<()> {
    let mut stored = load_stored_config();
    if stored.contexts.remove(name).is_none() {
        return Err(anyhow!("No context named '{name}'.")).coded(Code::NotFound);
    }
    if stored.active_context.as_deref() == Some(name) {
        stored.active_context = None;
    }
    save_config(&stored)?;

    if ctx.output_format == "json" {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({ "removed": name }))?
        );
    } else {
        println!("{} Removed context {}.", "✓".green(), name.cyan());
    }
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ContextRow {
    name: String,
    active: bool,
    api_url: String,
    username: Option<String>,
    default_node: Option<String>,
    authenticated: bool,
    has_ca_cert: bool,
}

/// List all saved contexts.
pub fn list(ctx: &KnaixContext) -> Result<()> {
    let effective = load_config();
    let active_name = effective.active_context.as_deref();

    let rows: Vec<ContextRow> = effective
        .contexts
        .iter()
        .map(|(name, p)| {
            let is_active = active_name == Some(name.as_str());
            // For the active context, show the live top-level fields in case
            // the user ran `knaix login` or `knaix use` since switching.
            let (api_url, username, default_node, authenticated, has_ca_cert) = if is_active {
                (
                    effective.api_url.clone(),
                    effective.username.clone(),
                    effective.default_node_id.clone(),
                    effective.token.is_some(),
                    effective.ca_cert.is_some(),
                )
            } else {
                (
                    p.api_url.clone(),
                    p.username.clone(),
                    p.default_node_id.clone(),
                    p.token.is_some(),
                    p.ca_cert.is_some(),
                )
            };
            ContextRow {
                name: name.clone(),
                active: is_active,
                api_url,
                username,
                default_node,
                authenticated,
                has_ca_cert,
            }
        })
        .collect();

    if ctx.output_format == "json" {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }

    if rows.is_empty() {
        println!(
            "{} No saved contexts. Add one with {}.",
            "Info:".blue(),
            crate::brand::cmd("context add <name> --api-url <url>")
        );
        return Ok(());
    }

    let mut table = Table::new();
    table
        .load_preset(UTF8_FULL_CONDENSED)
        .set_content_arrangement(ContentArrangement::Dynamic)
        .set_header(vec!["", "Context", "API URL", "User", "Default Node"]);

    for r in &rows {
        let marker = if r.active {
            "*".green().bold().to_string()
        } else {
            String::new()
        };
        let user = r
            .username
            .as_deref()
            .unwrap_or(if r.authenticated { "(token)" } else { "-" });
        let node = r.default_node.as_deref().unwrap_or("-");
        table.add_row(vec![
            marker,
            r.name.clone(),
            r.api_url.clone(),
            user.into(),
            node.into(),
        ]);
    }
    println!("\n{table}\n");
    Ok(())
}

/// Print the active context name (`default` when none is set).
pub fn current(ctx: &KnaixContext) -> Result<()> {
    let effective = load_config();
    let name = effective.active_context.as_deref().unwrap_or("default");
    if ctx.output_format == "json" {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "context": name,
                "apiUrl": effective.api_url,
            }))?
        );
    } else {
        println!("{name}");
    }
    Ok(())
}

/// Report the active identity, context, auth source, and default node.
/// Exits 3 (`Code::Auth`) when no session token is configured.
pub fn whoami(ctx: &KnaixContext, project_node: Option<&str>) -> Result<()> {
    let effective = crate::config::try_load_config()?;
    let from_env_token = std::env::var("KNAIX_TOKEN")
        .ok()
        .is_some_and(|v| !v.trim().is_empty());
    let auth_source = if from_env_token {
        "KNAIX_TOKEN"
    } else if effective.token.is_some() {
        "config"
    } else {
        "none"
    };
    let logged_in = effective.token.is_some();
    let context_name = effective.active_context.as_deref().unwrap_or("default");
    let default_node = project_node
        .map(str::to_string)
        .or_else(|| effective.default_node_id.clone());

    if ctx.output_format == "json" {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "loggedIn": logged_in,
                "username": effective.username,
                "context": context_name,
                "apiUrl": effective.api_url,
                "authSource": auth_source,
                "defaultNode": default_node,
                "caCert": effective.ca_cert,
            }))?
        );
    } else if logged_in {
        let user = effective.username.as_deref().unwrap_or("(token session)");
        println!("{} ({})", user.cyan().bold(), auth_source.dimmed());
        println!("  Context:      {}", context_name);
        println!("  API URL:      {}", effective.api_url);
        if let Some(ref n) = default_node {
            println!("  Default node: {}", n);
        }
        if let Some(ref ca) = effective.ca_cert {
            println!("  CA cert:      {}", ca);
        }
    } else {
        println!(
            "{} Not logged in. Run {} or set {}.",
            "Info:".blue(),
            crate::brand::cmd("login"),
            "KNAIX_TOKEN".cyan()
        );
    }

    if !logged_in {
        return Err(anyhow!("Not logged in.")).coded(Code::Auth);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ScratchHome;
    use crate::exit::code_of;

    fn test_ctx(format: &str) -> KnaixContext {
        KnaixContext {
            config: crate::config::Config::default(),
            client: reqwest::Client::new(),
            output_format: format.to_string(),
            quiet: true,
            verbose: false,
        }
    }

    #[test]
    fn validate_name_accepts_slugs_and_rejects_bad_names() {
        assert!(validate_name("prod").is_ok());
        assert!(validate_name("us-east_1.stage").is_ok());
        assert_eq!(code_of(&validate_name("").unwrap_err()), Code::Usage);
        assert_eq!(
            code_of(&validate_name("bad name").unwrap_err()),
            Code::Usage
        );
        assert_eq!(code_of(&validate_name("../etc").unwrap_err()), Code::Usage);
    }

    #[test]
    fn context_lifecycle_add_switch_snapshot_list_current_and_remove() {
        let _home = ScratchHome::new();
        let text = test_ctx("text");
        let json = test_ctx("json");

        // Empty list & default current
        list(&text).unwrap();
        current(&text).unwrap();
        current(&json).unwrap();

        // Add two contexts and activate the first
        add(
            &text,
            "prod",
            Some("https://api.kovalentai.com".into()),
            Some("prod-node".into()),
            None,
            true,
        )
        .unwrap();
        add(
            &json,
            "staging",
            Some("https://staging.example.test".into()),
            Some("stage-node".into()),
            None,
            false,
        )
        .unwrap();

        // Simulate logging in while on `prod`
        let mut stored = load_stored_config();
        stored.token = Some("prod-jwt".into());
        stored.username = Some("alice".into());
        save_config(&stored).unwrap();

        // Switch to `staging`; `prod` session must be snapshotted
        use_context(&text, "staging").unwrap();
        let after_stage = load_stored_config();
        assert_eq!(after_stage.active_context.as_deref(), Some("staging"));
        assert_eq!(after_stage.api_url, "https://staging.example.test");
        assert_eq!(after_stage.default_node_id.as_deref(), Some("stage-node"));
        assert!(after_stage.token.is_none());

        // Switch back to `prod`; `prod` session is restored
        use_context(&json, "prod").unwrap();
        let back_prod = load_stored_config();
        assert_eq!(back_prod.token.as_deref(), Some("prod-jwt"));
        assert_eq!(back_prod.username.as_deref(), Some("alice"));

        list(&text).unwrap();
        list(&json).unwrap();

        // Missing context fails with NotFound
        assert_eq!(
            code_of(&use_context(&text, "missing").unwrap_err()),
            Code::NotFound
        );
        assert_eq!(
            code_of(&remove(&text, "missing").unwrap_err()),
            Code::NotFound
        );

        // Removing active context clears active_context
        remove(&text, "prod").unwrap();
        assert!(load_stored_config().active_context.is_none());
        remove(&json, "staging").unwrap();
    }

    #[test]
    fn whoami_reports_identity_and_exits_auth_when_logged_out() {
        let _home = ScratchHome::new();
        let text = test_ctx("text");
        let json = test_ctx("json");

        assert_eq!(code_of(&whoami(&text, None).unwrap_err()), Code::Auth);
        assert_eq!(code_of(&whoami(&json, None).unwrap_err()), Code::Auth);

        let mut cfg = load_stored_config();
        cfg.token = Some("tok-123".into());
        cfg.username = Some("diego".into());
        cfg.default_node_id = Some("node-a".into());
        save_config(&cfg).unwrap();

        whoami(&text, Some("project-node")).unwrap();
        whoami(&json, None).unwrap();
    }

    #[test]
    fn updating_existing_context_preserves_session_and_rejects_bad_ca_cert() {
        let _home = ScratchHome::new();
        let text = test_ctx("text");

        // Invalid CA cert fails closed before saving.
        let err = add(
            &text,
            "corp",
            Some("https://corp.example.test".into()),
            None,
            Some("/no/such/ca.pem".into()),
            false,
        )
        .unwrap_err();
        assert_eq!(code_of(&err), Code::Precondition);

        // Create `first` active, then save a session on it.
        add(&text, "first", None, Some("n-1".into()), None, true).unwrap();
        let mut stored = load_stored_config();
        stored.token = Some("first-tok".into());
        stored.username = Some("bob".into());
        save_config(&stored).unwrap();

        // Activating `second` via `add(..., true)` snapshots `first`.
        add(
            &text,
            "second",
            Some("https://second.example.test".into()),
            None,
            None,
            true,
        )
        .unwrap();

        // Updating `first` with `None` fields preserves its saved URL, session, and node.
        add(&text, "first", None, None, None, false).unwrap();
        let after = load_stored_config();
        let first = after.contexts.get("first").unwrap();
        assert_eq!(first.token.as_deref(), Some("first-tok"));
        assert_eq!(first.username.as_deref(), Some("bob"));
        assert_eq!(first.default_node_id.as_deref(), Some("n-1"));

        // Token-only session (no username) with ca_cert renders cleanly in whoami.
        let mut tok_only = load_stored_config();
        tok_only.token = Some("bare-token".into());
        tok_only.username = None;
        tok_only.ca_cert = Some("/etc/ssl/corp.pem".into());
        save_config(&tok_only).unwrap();
        whoami(&text, None).unwrap();
    }
}
