//! `knaix api`: connect any OpenAI-compatible tool to a Kovalent node.
//!
//! Every Node Runtime serves `/v1/chat/completions`, `/v1/models`, and `/v1/me`
//! behind tenant API keys (`apps/agent-node/src/publicApiRoutes.ts`). This
//! command hands out the exact `OPENAI_BASE_URL`, `OPENAI_API_KEY`, and
//! `OPENAI_MODEL` values in human, shell (`eval "$(knaix api --shell)"`),
//! dotenv, or JSON form, and `knaix api test` verifies the key against `/v1/me`
//! and `/v1/models`.

use crate::exit::{Code, WithCode};
use crate::mcp::{self, TOKEN_PREFIX};
use crate::nodes::{resolve_target, KnaixContext, Target};
use anyhow::{anyhow, Context, Result};
use clap::Subcommand;
use colored::*;
use serde::Deserialize;

/// Key label recorded in `local.json` so `knaix api` stays additive alongside
/// MCP editor keys.
const LOCAL_API_KEY_LABEL: &str = "api";

#[derive(Subcommand, Debug)]
pub enum ApiAction {
    /// Verify the node's /v1/me and /v1/models endpoints with a bearer key
    Test {
        /// The node to test (falls back to the default)
        #[clap(short = 'n', long = "node-id", alias = "node")]
        node_id: Option<String>,

        /// API key to test (defaults to KNAIX_API_KEY / OPENAI_API_KEY, or mints one on local)
        #[clap(long, value_name = "TOKEN")]
        key: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportFormat {
    Human,
    Shell,
    Dotenv,
    Json,
}

#[derive(Deserialize)]
struct ConnectionResponse {
    urls: ConnectionUrls,
}

#[derive(Deserialize)]
struct ConnectionUrls {
    api: Option<String>,
}

#[derive(Deserialize)]
struct ModelsResponse {
    #[serde(default)]
    data: Vec<ModelEntry>,
}

#[derive(Deserialize)]
struct ModelEntry {
    id: String,
}

#[derive(Deserialize)]
struct MeResponse {
    key_id: String,
    #[serde(default)]
    scopes: Vec<String>,
    node: String,
    tier: String,
    instance_id: String,
}

/// Print OpenAI-compatible connection settings for a node.
pub async fn run(
    ctx: &KnaixContext,
    node_id: Option<String>,
    shell: bool,
    dotenv: bool,
    replace_keys: bool,
) -> Result<()> {
    let format = if ctx.output_format == "json" {
        ExportFormat::Json
    } else if shell {
        ExportFormat::Shell
    } else if dotenv {
        ExportFormat::Dotenv
    } else {
        ExportFormat::Human
    };

    let Some(target) = resolve_target(ctx, node_id).await? else {
        return Err(anyhow!(
            "No node selected. Run 'knaix list' to see your nodes."
        ));
    };

    match target {
        Target::Local { base, instance_id } => {
            run_local(ctx, &base, &instance_id, format, replace_keys).await
        }
        Target::Remote { uuid } => run_remote(ctx, &uuid, format).await,
    }
}

/// Dispatch `knaix api <subcommand>`.
pub async fn dispatch(
    ctx: &KnaixContext,
    action: ApiAction,
    project_node: Option<String>,
) -> Result<()> {
    match action {
        ApiAction::Test { node_id, key } => test_endpoint(ctx, node_id.or(project_node), key).await,
    }
}

fn first_non_empty_env(names: &[&str]) -> Option<String> {
    for name in names {
        if let Ok(val) = std::env::var(name) {
            if !val.trim().is_empty() {
                return Some(val);
            }
        }
    }
    None
}

async fn run_local(
    ctx: &KnaixContext,
    base: &str,
    instance_id: &str,
    format: ExportFormat,
    replace_keys: bool,
) -> Result<()> {
    require_v1_surface(ctx, base).await?;

    let (token, active_keys) =
        mcp::mint_and_install_local_key(ctx, base, instance_id, LOCAL_API_KEY_LABEL, replace_keys)
            .await?;

    let base_url = format!("{}/v1", base);
    let model = fetch_first_model(ctx, &base_url, &token).await;

    render_config(
        format,
        &base_url,
        &token,
        model.as_deref(),
        true,
        Some(active_keys),
    )
}

async fn run_remote(ctx: &KnaixContext, uuid: &str, format: ExportFormat) -> Result<()> {
    let base_url = fetch_remote_api_url(ctx, uuid).await?;
    render_config(format, &base_url, "kvk_YOUR_API_KEY", None, false, None)
}

async fn test_endpoint(
    ctx: &KnaixContext,
    node_id: Option<String>,
    key_flag: Option<String>,
) -> Result<()> {
    let Some(target) = resolve_target(ctx, node_id).await? else {
        return Err(anyhow!(
            "No node selected. Run 'knaix list' to see your nodes."
        ));
    };

    let supplied_key =
        key_flag.or_else(|| first_non_empty_env(&["KNAIX_API_KEY", "OPENAI_API_KEY"]));

    let (base_url, token) = match target {
        Target::Local { base, instance_id } => {
            require_v1_surface(ctx, &base).await?;
            let url = format!("{}/v1", base);
            let tok = match supplied_key {
                Some(k) => k,
                None => {
                    let (minted, _) = mcp::mint_and_install_local_key(
                        ctx,
                        &base,
                        &instance_id,
                        LOCAL_API_KEY_LABEL,
                        false,
                    )
                    .await?;
                    minted
                }
            };
            (url, tok)
        }
        Target::Remote { uuid } => {
            let Some(tok) = supplied_key else {
                return Err(anyhow!(
                    "Testing a hosted node's /v1 surface requires an API key. \
                     Pass --key <token> or set KNAIX_API_KEY / OPENAI_API_KEY."
                ))
                .coded(Code::Usage);
            };
            let url = fetch_remote_api_url(ctx, &uuid).await?;
            (url, tok)
        }
    };

    if !token.starts_with(TOKEN_PREFIX) {
        return Err(anyhow!(
            "Invalid API key format. Expected a key starting with '{}'.",
            TOKEN_PREFIX
        ))
        .coded(Code::Usage);
    }

    let me_url = format!("{}/me", base_url);
    let me_resp = match ctx.client.get(&me_url).bearer_auth(&token).send().await {
        Ok(resp) => resp,
        Err(err) => return Err(err).context(format!("Could not reach {me_url}")),
    };

    if !me_resp.status().is_success() {
        let status = me_resp.status();
        let detail = me_resp.text().await.unwrap_or_default();
        return Err(anyhow!(
            "API key check failed at {}/me ({}): {}",
            base_url,
            status,
            detail.trim()
        ))
        .coded(Code::for_status(status.as_u16()));
    }
    let me: MeResponse = me_resp
        .json()
        .await
        .context("The node returned /v1/me in an unexpected shape")?;

    let models = fetch_models(ctx, &base_url, &token).await?;

    if ctx.output_format == "json" {
        let out = serde_json::json!({
            "ok": true,
            "baseUrl": base_url,
            "keyId": me.key_id,
            "scopes": me.scopes,
            "node": me.node,
            "tier": me.tier,
            "instanceId": me.instance_id,
            "models": models,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    println!(
        "{} OpenAI-compatible API verified at {}",
        "✓".green(),
        base_url.cyan()
    );
    println!("  {} {} ({})", "Node:".dimmed(), me.node, me.tier);
    println!("  {} {}", "Key ID:".dimmed(), me.key_id);
    println!("  {} {}", "Scopes:".dimmed(), me.scopes.join(", "));
    if models.is_empty() {
        println!(
            "  {} none advertised (configure a model with '{}')",
            "Models:".dimmed(),
            crate::brand::cmd("local setup")
        );
    } else {
        println!("  {} {}", "Models:".dimmed(), models.join(", ").cyan());
    }
    Ok(())
}

/// Probe `GET /v1/me` without a token before minting a key.
///
/// 401 proves the `/v1` surface is mounted and bound. 404 means the node
/// predates `/v1`, and 503 means the node is unbound.
async fn require_v1_surface(ctx: &KnaixContext, base: &str) -> Result<()> {
    let url = format!("{}/v1/me", base);
    let response = match ctx.client.get(&url).send().await {
        Ok(resp) => resp,
        Err(err) => {
            return Err(err).context(format!(
                "Could not reach the local node at {}. Is it running? Try '{}'.",
                base,
                crate::brand::cmd("local up")
            ));
        }
    };

    match response.status().as_u16() {
        404 => Err(anyhow!(
            "This node does not serve the OpenAI-compatible /v1 API. \
             Fetch the current runtime with '{}', then run this again.",
            crate::brand::cmd("local up --pull")
        )),
        503 => Err(anyhow!(
            "This node is running but not bound to an instance, so it refuses /v1 routes.\n  \
             Restart it with '{}'.",
            crate::brand::cmd("local up")
        )),
        _ => Ok(()),
    }
}

async fn fetch_remote_api_url(ctx: &KnaixContext, uuid: &str) -> Result<String> {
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

    match connection.urls.api {
        Some(endpoint) => Ok(endpoint),
        None => Err(anyhow!(
            "That node has no /v1 API endpoint. It is running a build older than the \
             Node Runtime that serves one; provision or upgrade it first."
        )),
    }
}

async fn fetch_models(ctx: &KnaixContext, base_url: &str, token: &str) -> Result<Vec<String>> {
    let models_url = format!("{}/models", base_url);
    let resp = match ctx.client.get(&models_url).bearer_auth(token).send().await {
        Ok(resp) => resp,
        Err(err) => return Err(err).context(format!("Could not reach {models_url}")),
    };
    if !resp.status().is_success() {
        return Ok(Vec::new());
    }
    let body: ModelsResponse = resp
        .json()
        .await
        .unwrap_or(ModelsResponse { data: Vec::new() });
    Ok(body.data.into_iter().map(|m| m.id).collect())
}

async fn fetch_first_model(ctx: &KnaixContext, base_url: &str, token: &str) -> Option<String> {
    fetch_models(ctx, base_url, token)
        .await
        .ok()
        .and_then(|models| models.into_iter().next())
}

/// POSIX single-quote escaping for `--shell` export lines.
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn format_shell_exports(base_url: &str, token: &str, model: Option<&str>) -> String {
    let mut lines = vec![
        format!("export OPENAI_BASE_URL={}", shell_quote(base_url)),
        format!("export OPENAI_API_KEY={}", shell_quote(token)),
    ];
    if let Some(m) = model {
        lines.push(format!("export OPENAI_MODEL={}", shell_quote(m)));
    }
    lines.join("\n")
}

fn format_dotenv(base_url: &str, token: &str, model: Option<&str>) -> String {
    let mut lines = vec![
        format!("OPENAI_BASE_URL={base_url}"),
        format!("OPENAI_API_KEY={token}"),
    ];
    if let Some(m) = model {
        lines.push(format!("OPENAI_MODEL={m}"));
    }
    lines.join("\n")
}

fn render_config(
    format: ExportFormat,
    base_url: &str,
    token: &str,
    model: Option<&str>,
    is_local: bool,
    active_keys: Option<usize>,
) -> Result<()> {
    match format {
        ExportFormat::Json => {
            let out = serde_json::json!({
                "baseUrl": base_url,
                "apiKey": token,
                "model": model,
                "citationsHeader": "x-kovalent-citations: inline",
                "local": is_local,
                "activeLocalKeys": active_keys,
            });
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        ExportFormat::Shell => {
            println!("{}", format_shell_exports(base_url, token, model));
        }
        ExportFormat::Dotenv => {
            println!("{}", format_dotenv(base_url, token, model));
        }
        ExportFormat::Human => {
            println!("{}", "OpenAI-compatible endpoint".bold());
            println!("  {} {}", "OPENAI_BASE_URL:".dimmed(), base_url.cyan());
            println!("  {} {}", "OPENAI_API_KEY: ".dimmed(), token);
            if let Some(m) = model {
                println!("  {} {}", "OPENAI_MODEL:   ".dimmed(), m.cyan());
            }
            println!();
            println!("{}", "Export into your current shell".bold());
            println!("  eval \"$({} --shell)\"", crate::brand::cmd("api"));
            println!();
            println!("{}", "Quick test with curl".bold());
            println!(
                "  curl -sS {}/chat/completions \\\n    \
                 -H \"Authorization: Bearer {}\" \\\n    \
                 -H \"Content-Type: application/json\" \\\n    \
                 -H \"x-kovalent-citations: inline\" \\\n    \
                 -d '{{\"model\":\"{}\",\"messages\":[{{\"role\":\"user\",\"content\":\"What is in my docs?\"}}]}}'",
                base_url,
                token,
                model.unwrap_or("kovalent")
            );
            println!();
            if is_local {
                let count = active_keys.unwrap_or(1);
                println!(
                    "{} Minted and installed on the local node ({} active key{}). \
                     Every answer is grounded in this node's knowledge base.",
                    "Note:".blue(),
                    count,
                    if count == 1 { "" } else { "s" }
                );
            } else {
                println!(
                    "{} Issue a key from the dashboard (Keys tab on the node) and replace the placeholder.\n  \
                     That address is on your tailnet, so this machine must be on it too.",
                    "Next:".blue()
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_shell_and_dotenv_safely() {
        assert_eq!(shell_quote("simple"), "'simple'");
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");

        let sh = format_shell_exports("http://127.0.0.1:8080/v1", "kvk_abc", Some("qwen3:8b"));
        assert!(sh.contains("export OPENAI_BASE_URL='http://127.0.0.1:8080/v1'"));
        assert!(sh.contains("export OPENAI_API_KEY='kvk_abc'"));
        assert!(sh.contains("export OPENAI_MODEL='qwen3:8b'"));

        let env = format_dotenv("http://127.0.0.1:8080/v1", "kvk_abc", None);
        assert_eq!(
            env,
            "OPENAI_BASE_URL=http://127.0.0.1:8080/v1\nOPENAI_API_KEY=kvk_abc"
        );
    }

    #[tokio::test]
    async fn probes_v1_surface_and_refuses_old_or_unbound_nodes() {
        let ok_api = crate::testing::fake_api(vec![(
            "GET /v1/me",
            401,
            serde_json::json!({"error": "unauthorized"}),
        )])
        .await;
        let ctx = KnaixContext::new("text".to_string());
        assert!(require_v1_surface(&ctx, &ok_api.url).await.is_ok());

        let old_api = crate::testing::fake_api(vec![(
            "GET /v1/me",
            404,
            serde_json::json!({"error": "not found"}),
        )])
        .await;
        let err = require_v1_surface(&ctx, &old_api.url).await.unwrap_err();
        assert!(err.to_string().contains("--pull"));

        let unbound_api = crate::testing::fake_api(vec![(
            "GET /v1/me",
            503,
            serde_json::json!({"error": "unbound"}),
        )])
        .await;
        let err = require_v1_surface(&ctx, &unbound_api.url)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not bound"));

        // Unreachable endpoints report actionable network context.
        let unreachable = require_v1_surface(&ctx, "http://127.0.0.1:9")
            .await
            .unwrap_err();
        assert!(unreachable.to_string().contains("Could not reach"));
        assert!(fetch_models(&ctx, "http://127.0.0.1:9/v1", "kvk_test")
            .await
            .is_err());

        // Non-200 /models degrades cleanly to an empty list.
        assert!(
            fetch_models(&ctx, &format!("{}/v1", old_api.url), "kvk_test")
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn local_api_mints_additive_key_and_verifies_endpoint() {
        let _home = crate::config::ScratchHome::new();
        let instance_id = "4f2504e0-4f89-41d3-9a0c-0305e82c3301";
        let api = crate::testing::fake_api(vec![
            (
                "GET /v1/me",
                200,
                serde_json::json!({
                    "key_id": "k-1",
                    "scopes": ["chat", "knowledge:read", "knowledge:write"],
                    "node": "local",
                    "tier": "Community",
                    "instance_id": instance_id
                }),
            ),
            (
                "GET /v1/models",
                200,
                serde_json::json!({
                    "object": "list",
                    "data": [{ "id": "qwen3:8b", "object": "model" }]
                }),
            ),
            (
                "POST /api/credentials/sync",
                200,
                serde_json::json!({
                    "accepted": 1, "applied": true, "held_version": 1
                }),
            ),
        ])
        .await;

        let port: u16 = api.url.rsplit(':').next().unwrap().parse().unwrap();
        let local_state = crate::local::LocalNode {
            port,
            instance_id: instance_id.to_string(),
            image: "img".to_string(),
            engine: crate::local::LocalEngine::Container,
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

        // Exercise human, shell, dotenv, and json output modes.
        let text_ctx = KnaixContext::new("text".to_string());
        run(&text_ctx, Some("local".into()), false, false, false)
            .await
            .unwrap();
        run(&text_ctx, Some("local".into()), true, false, false)
            .await
            .unwrap();
        run(&text_ctx, Some("local".into()), false, true, false)
            .await
            .unwrap();
        let json_ctx = KnaixContext::new("json".to_string());
        run(&json_ctx, Some("local".into()), false, false, false)
            .await
            .unwrap();

        assert_eq!(crate::local::load_api_keys(instance_id).len(), 1);
        assert_eq!(crate::local::load_api_keys(instance_id)[0].label, "api");

        // Verify `knaix api test` in both text and json modes.
        dispatch(
            &text_ctx,
            ApiAction::Test {
                node_id: Some("local".into()),
                key: None,
            },
            None,
        )
        .await
        .unwrap();
        dispatch(
            &json_ctx,
            ApiAction::Test {
                node_id: Some("local".into()),
                key: Some("kvk_explicit".into()),
            },
            None,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn hosted_api_returns_connection_url_and_requires_key_for_test() {
        let _home = crate::config::ScratchHome::new();
        let uuid = "33333333-3333-4333-8333-333333333333";
        let api = crate::testing::fake_api(vec![
            (
                "GET /api/instances",
                200,
                serde_json::json!({
                    "data": [{ "id": uuid, "name": "prod-1", "state": "running" }]
                }),
            ),
            (
                "GET /api/nodes/33333333-3333-4333-8333-333333333333/connection",
                200,
                serde_json::json!({
                    "urls": { "api": "http://prod-1.tailnet:8080/v1" }
                }),
            ),
        ])
        .await;

        let mut ctx = KnaixContext::new("text".to_string());
        ctx.config.api_url = api.url.clone();
        ctx.config.token = Some("sess-tok".into());

        run(&ctx, Some(uuid.into()), false, false, false)
            .await
            .unwrap();

        let err = dispatch(
            &ctx,
            ApiAction::Test {
                node_id: Some(uuid.into()),
                key: None,
            },
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(crate::exit::code_of(&err), Code::Usage);

        let bad_key = dispatch(
            &ctx,
            ApiAction::Test {
                node_id: Some(uuid.into()),
                key: Some("not_a_kvk_key".into()),
            },
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(crate::exit::code_of(&bad_key), Code::Usage);

        // Hosted node without a /v1 endpoint reports the missing-runtime error clearly.
        let old_api = crate::testing::fake_api(vec![
            (
                "GET /api/instances",
                200,
                serde_json::json!({
                    "data": [{ "id": uuid, "name": "prod-1", "state": "running" }]
                }),
            ),
            (
                "GET /api/nodes/33333333-3333-4333-8333-333333333333/connection",
                200,
                serde_json::json!({ "urls": { "api": null } }),
            ),
        ])
        .await;
        ctx.config.api_url = old_api.url.clone();
        let err = fetch_remote_api_url(&ctx, uuid).await.unwrap_err();
        assert!(err.to_string().contains("no /v1 API endpoint"));

        // Rejected key at /v1/me surfaces HTTP status and maps to Auth exit code.
        let rejected = crate::testing::fake_api(vec![
            (
                "GET /api/instances",
                200,
                serde_json::json!({
                    "data": [{ "id": uuid, "name": "prod-1", "state": "running" }]
                }),
            ),
            (
                "GET /api/nodes/33333333-3333-4333-8333-333333333333/connection",
                200,
                serde_json::json!({ "urls": { "api": format!("{}/v1", api.url) } }),
            ),
        ])
        .await;
        ctx.config.api_url = rejected.url.clone();
        let unauth = dispatch(
            &ctx,
            ApiAction::Test {
                node_id: Some(uuid.into()),
                key: Some("kvk_bad".into()),
            },
            None,
        )
        .await
        .unwrap_err();
        assert!(unauth.to_string().contains("/me"));

        // Non-200 /connection maps status cleanly.
        let forbidden = crate::testing::fake_api(vec![(
            "GET /api/nodes/33333333-3333-4333-8333-333333333333/connection",
            403,
            serde_json::json!({ "error": "forbidden" }),
        )])
        .await;
        ctx.config.api_url = forbidden.url.clone();
        let err = fetch_remote_api_url(&ctx, uuid).await.unwrap_err();
        assert_eq!(crate::exit::code_of(&err), Code::for_status(403));

        // Empty models list renders cleanly in `knaix api test`.
        let empty_models = crate::testing::fake_api(vec![
            (
                "GET /api/instances",
                200,
                serde_json::json!({
                    "data": [{ "id": uuid, "name": "prod-1", "state": "running" }]
                }),
            ),
            (
                "GET /api/nodes/33333333-3333-4333-8333-333333333333/connection",
                200,
                serde_json::json!({ "urls": { "api": format!("{}/v1", forbidden.url) } }),
            ),
            (
                "GET /v1/me",
                200,
                serde_json::json!({
                    "key_id": "k-2",
                    "scopes": ["chat"],
                    "node": "prod-1",
                    "tier": "Pro",
                    "instance_id": uuid
                }),
            ),
            (
                "GET /v1/models",
                200,
                serde_json::json!({ "object": "list", "data": [] }),
            ),
        ])
        .await;
        // Point urls.api at empty_models itself.
        let hosted_ok = crate::testing::fake_api(vec![
            (
                "GET /api/instances",
                200,
                serde_json::json!({
                    "data": [{ "id": uuid, "name": "prod-1", "state": "running" }]
                }),
            ),
            (
                "GET /api/nodes/33333333-3333-4333-8333-333333333333/connection",
                200,
                serde_json::json!({ "urls": { "api": format!("{}/v1", empty_models.url) } }),
            ),
        ])
        .await;
        ctx.config.api_url = hosted_ok.url.clone();
        dispatch(
            &ctx,
            ApiAction::Test {
                node_id: Some(uuid.into()),
                key: Some("kvk_good".into()),
            },
            None,
        )
        .await
        .unwrap();
    }
}
