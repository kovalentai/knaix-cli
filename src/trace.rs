//! Live A2A mesh telemetry inspection and streaming (`knaix trace`).
//!
//! Connects to the control plane's telemetry broker (`GET /api/telemetry/recent`
//! for a snapshot, `GET /api/telemetry/stream` for Server-Sent Events). Only
//! mesh metadata crosses this boundary; raw document content never leaves a node.

use crate::exit::{Code, WithCode};
use crate::nodes::KnaixContext;
use anyhow::{anyhow, Context, Result};
use colored::*;
use futures_util::StreamExt;
use reqwest::header::AUTHORIZATION;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default)]
pub struct TraceOptions {
    pub follow: bool,
    pub node: Option<String>,
    pub action: Option<String>,
    pub limit: Option<usize>,
    pub no_replay: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TelemetryTrace {
    pub source_node: String,
    #[serde(default)]
    pub target_node: Option<String>,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replayed: Option<bool>,
}

#[derive(Deserialize)]
struct RecentResponse {
    #[serde(default)]
    traces: Vec<TelemetryTrace>,
}

/// Whether `trace` matches the optional `--node` and `--action` filters.
pub fn matches_filter(trace: &TelemetryTrace, opts: &TraceOptions) -> bool {
    if let Some(ref wanted) = opts.node {
        let needle = wanted.to_ascii_lowercase();
        let src_hit = trace.source_node.to_ascii_lowercase().contains(&needle);
        let dst_hit = trace
            .target_node
            .as_deref()
            .is_some_and(|t| t.to_ascii_lowercase().contains(&needle));
        if !src_hit && !dst_hit {
            return false;
        }
    }
    if let Some(ref wanted) = opts.action {
        if !trace
            .action
            .to_ascii_lowercase()
            .contains(&wanted.to_ascii_lowercase())
        {
            return false;
        }
    }
    true
}

/// Format one trace for terminal output.
pub fn format_trace_line(trace: &TelemetryTrace) -> String {
    let ts = trace
        .timestamp
        .as_deref()
        .and_then(|s| s.split('T').nth(1))
        .map(|t| t.trim_end_matches('Z'))
        .or(trace.timestamp.as_deref())
        .unwrap_or("--:--:--");
    let route = match trace.target_node.as_deref() {
        Some(dst) if !dst.is_empty() => format!("{} -> {}", trace.source_node.cyan(), dst.cyan()),
        _ => trace.source_node.cyan().to_string(),
    };
    let tier = trace
        .tier
        .as_deref()
        .map(|t| format!(" [{}]", t.dimmed()))
        .unwrap_or_default();
    let replay = if trace.replayed == Some(true) {
        format!(" {}", "(replay)".dimmed())
    } else {
        String::new()
    };
    format!(
        "{}  {}  {}{}{}",
        ts.dimmed(),
        route,
        trace.action.bold(),
        tier,
        replay
    )
}

fn check_status(status: reqwest::StatusCode) -> Result<()> {
    if status.is_success() {
        return Ok(());
    }
    if status == reqwest::StatusCode::FORBIDDEN {
        return Err(anyhow!(
            "Mesh telemetry requires organization_admin or super_admin permissions (HTTP 403)."
        ))
        .coded(Code::Denied);
    }
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return Err(anyhow!(
            "Your session was rejected (HTTP 401). Run `knaix login` to sign in again."
        ))
        .coded(Code::Auth);
    }
    Err(anyhow!("Telemetry request failed: HTTP {status}")).coded(Code::for_status(status.as_u16()))
}

/// Fetch a snapshot or stream live A2A traces from the control plane.
pub async fn run(ctx: &KnaixContext, opts: &TraceOptions) -> Result<()> {
    if opts.follow {
        let stop = async {
            let _ = tokio::signal::ctrl_c().await;
        };
        stream_until(ctx, opts, stop).await
    } else {
        snapshot(ctx, opts).await
    }
}

async fn snapshot(ctx: &KnaixContext, opts: &TraceOptions) -> Result<()> {
    let token = ctx.get_token()?;
    let url = format!(
        "{}/api/telemetry/recent",
        ctx.config.api_url.trim_end_matches('/')
    );
    let resp = ctx
        .client
        .get(&url)
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .send()
        .await
        .context("Could not reach the Kovalent API")
        .coded(Code::Unavailable)?;
    check_status(resp.status())?;

    let payload: RecentResponse = resp
        .json()
        .await
        .context("Could not parse telemetry snapshot")?;

    let mut filtered: Vec<TelemetryTrace> = payload
        .traces
        .into_iter()
        .filter(|t| matches_filter(t, opts))
        .collect();
    let limit = opts.limit.unwrap_or(50);
    if filtered.len() > limit {
        let drop_n = filtered.len() - limit;
        filtered.drain(..drop_n);
    }

    if ctx.output_format == "json" {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "count": filtered.len(),
                "traces": filtered,
            }))?
        );
        return Ok(());
    }

    if filtered.is_empty() {
        println!("{}", "No matching telemetry traces recorded.".dimmed());
        return Ok(());
    }

    for trace in &filtered {
        println!("{}", format_trace_line(trace));
    }
    Ok(())
}

async fn stream_until(
    ctx: &KnaixContext,
    opts: &TraceOptions,
    stop: impl std::future::Future<Output = ()>,
) -> Result<()> {
    let token = ctx.get_token()?;
    let url = format!(
        "{}/api/telemetry/stream",
        ctx.config.api_url.trim_end_matches('/')
    );
    let client = crate::fs_util::http_client_streaming()?;
    let resp = client
        .get(&url)
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .send()
        .await
        .context("Could not reach the Kovalent API")
        .coded(Code::Unavailable)?;
    check_status(resp.status())?;

    if ctx.output_format != "json" {
        ctx.info(&format!(
            "{} Streaming A2A mesh telemetry from {}. Press Ctrl-C to stop.",
            "Info:".blue(),
            ctx.config.api_url.bold()
        ));
    }

    let mut stream = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    let mut shown = 0usize;
    tokio::pin!(stop);

    loop {
        let chunk = tokio::select! {
            _ = &mut stop => break,
            next = stream.next() => match next {
                Some(Ok(c)) => c,
                Some(Err(e)) => return Err(e).context("Telemetry stream interrupted"),
                None => break,
            }
        };
        buf.extend_from_slice(&chunk);
        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let raw = &buf[..pos];
            let trimmed = raw.strip_suffix(b"\r").unwrap_or(raw);
            let line = String::from_utf8_lossy(trimmed).into_owned();
            buf.drain(..=pos);

            let Some(data) = line.strip_prefix("data: ") else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<serde_json::Value>(data) else {
                continue;
            };
            if value.get("type").and_then(|v| v.as_str()) == Some("connected") {
                continue;
            }
            let Ok(trace) = serde_json::from_value::<TelemetryTrace>(value) else {
                continue;
            };
            if opts.no_replay && trace.replayed == Some(true) {
                continue;
            }
            if !matches_filter(&trace, opts) {
                continue;
            }

            if ctx.output_format == "json" {
                println!("{}", serde_json::to_string(&trace)?);
            } else {
                println!("{}", format_trace_line(&trace));
            }
            shown += 1;
            if opts.limit.is_some_and(|max| shown >= max) {
                return Ok(());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exit::code_of;
    use axum::{http::StatusCode, routing::get, Json, Router};

    fn test_ctx(api_url: &str, format: &str) -> KnaixContext {
        KnaixContext {
            config: crate::config::Config {
                token: Some("admin-tok".into()),
                api_url: api_url.to_string(),
                ..crate::config::Config::default()
            },
            client: reqwest::Client::new(),
            output_format: format.to_string(),
            quiet: true,
            verbose: false,
        }
    }

    async fn serve(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        origin
    }

    #[test]
    fn filter_and_format_handle_source_target_action_and_replay() {
        let t = TelemetryTrace {
            source_node: "node-alpha".into(),
            target_node: Some("node-beta".into()),
            action: "a2a.search".into(),
            tier: Some("pro".into()),
            timestamp: Some("2026-12-05T12:34:56Z".into()),
            replayed: Some(true),
        };
        assert!(matches_filter(&t, &TraceOptions::default()));
        assert!(matches_filter(
            &t,
            &TraceOptions {
                node: Some("BETA".into()),
                action: Some("SEARCH".into()),
                ..TraceOptions::default()
            }
        ));
        assert!(!matches_filter(
            &t,
            &TraceOptions {
                node: Some("gamma".into()),
                ..TraceOptions::default()
            }
        ));
        assert!(!matches_filter(
            &t,
            &TraceOptions {
                action: Some("synthesize".into()),
                ..TraceOptions::default()
            }
        ));

        let line = format_trace_line(&t);
        assert!(line.contains("12:34:56"));
        assert!(line.contains("node-alpha"));
        assert!(line.contains("node-beta"));
        assert!(line.contains("a2a.search"));
        assert!(line.contains("replay"));

        let single = TelemetryTrace {
            target_node: None,
            tier: None,
            timestamp: None,
            replayed: None,
            ..t
        };
        assert!(format_trace_line(&single).contains("--:--:--"));
    }

    #[tokio::test]
    async fn snapshot_fetches_filters_limits_and_handles_auth_errors() {
        let app = Router::new().route(
            "/api/telemetry/recent",
            get(|| async {
                Json(serde_json::json!({
                    "count": 2,
                    "traces": [
                        { "sourceNode": "a", "targetNode": "b", "action": "hello", "timestamp": "2026-12-05T01:00:00Z" },
                        { "sourceNode": "b", "targetNode": "c", "action": "search", "timestamp": "2026-12-05T01:00:01Z" }
                    ]
                }))
            }),
        );
        let base = serve(app).await;

        let opts = TraceOptions {
            limit: Some(1),
            ..TraceOptions::default()
        };
        run(&test_ctx(&base, "text"), &opts).await.unwrap();
        run(&test_ctx(&base, "json"), &opts).await.unwrap();

        // Empty filter match prints empty message cleanly.
        run(
            &test_ctx(&base, "text"),
            &TraceOptions {
                node: Some("zzz".into()),
                ..TraceOptions::default()
            },
        )
        .await
        .unwrap();

        // 403 -> Code::Denied, 401 -> Code::Auth, 500 -> Code::Error
        for (status, expected) in [
            (StatusCode::FORBIDDEN, Code::Denied),
            (StatusCode::UNAUTHORIZED, Code::Auth),
            (StatusCode::INTERNAL_SERVER_ERROR, Code::Error),
        ] {
            let err_base = serve(
                Router::new().route("/api/telemetry/recent", get(move || async move { status })),
            )
            .await;
            let err = run(&test_ctx(&err_base, "text"), &TraceOptions::default())
                .await
                .unwrap_err();
            assert_eq!(code_of(&err), expected);
        }
    }

    #[tokio::test]
    async fn stream_reads_sse_skips_pings_connected_and_replays_and_respects_limit() {
        let app = Router::new().route(
            "/api/telemetry/stream",
            get(|| async {
                let sse = concat!(
                    ": ping 123\n\n",
                    "data: {\"type\":\"connected\",\"timestamp\":\"2026-12-05T01:00:00Z\"}\n\n",
                    "data: {\"sourceNode\":\"old\",\"action\":\"hello\",\"replayed\":true}\n\n",
                    "data: {\"sourceNode\":\"alpha\",\"targetNode\":\"beta\",\"action\":\"a2a.search\"}\n\n",
                    "data: {\"sourceNode\":\"alpha\",\"targetNode\":\"gamma\",\"action\":\"a2a.synthesize\"}\n\n"
                );
                ([("content-type", "text/event-stream")], sse)
            }),
        );
        let base = serve(app).await;

        let opts = TraceOptions {
            follow: true,
            no_replay: true,
            limit: Some(1),
            ..TraceOptions::default()
        };
        stream_until(&test_ctx(&base, "text"), &opts, std::future::pending())
            .await
            .unwrap();
        stream_until(&test_ctx(&base, "json"), &opts, std::future::pending())
            .await
            .unwrap();
    }
}
