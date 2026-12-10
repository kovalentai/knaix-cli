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

use std::collections::HashSet;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Maximum automatic SSE reconnect attempts when `--follow` drops mid-stream.
const MAX_RECONNECT_ATTEMPTS: u32 = 5;

#[derive(Debug, Clone, Default)]
pub struct TraceOptions {
    pub follow: bool,
    pub node: Option<String>,
    pub action: Option<String>,
    pub limit: Option<usize>,
    pub no_replay: bool,
    /// Optional lower timestamp bound (RFC 3339 or relative e.g. `5m`, `2h`, `1d`).
    pub since: Option<String>,
}

/// Parse an RFC 3339 UTC timestamp (`YYYY-MM-DDTHH:MM:SS[.fff]Z`) into Unix seconds.
pub fn parse_rfc3339_utc(raw: &str) -> Option<i64> {
    let s = raw.trim().strip_suffix('Z')?;
    let (date, time_part) = s.split_once('T')?;
    let mut d = date.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: u32 = d.next()?.parse().ok()?;
    let day: u32 = d.next()?.parse().ok()?;
    if d.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let time_no_frac = time_part.split('.').next()?;
    let mut t = time_no_frac.split(':');
    let hour: i64 = t.next()?.parse().ok()?;
    let min: i64 = t.next()?.parse().ok()?;
    let sec: i64 = t.next()?.parse().ok()?;
    if t.next().is_some()
        || !(0..24).contains(&hour)
        || !(0..60).contains(&min)
        || !(0..60).contains(&sec)
    {
        return None;
    }
    // Howard Hinnant's civil-from-days inverse (UTC days since 1970-01-01).
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = month as i64;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + (day as i64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hour * 3600 + min * 60 + sec)
}

/// Parse `--since`: either a relative duration (`30s`, `5m`, `2h`, `1d`) or an
/// RFC 3339 UTC timestamp (`2026-12-06T20:00:00Z`), returning Unix seconds.
pub fn parse_since_bound(raw: &str, now_secs: i64) -> Result<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("--since cannot be empty")).coded(Code::Usage);
    }
    if let Some(ts) = parse_rfc3339_utc(trimmed) {
        return Ok(ts);
    }
    let (num_str, unit) = trimmed.split_at(trimmed.len().saturating_sub(1));
    if let Ok(amount) = num_str.parse::<i64>() {
        if amount > 0 {
            let mult = match unit {
                "s" => Some(1),
                "m" => Some(60),
                "h" => Some(3600),
                "d" => Some(86_400),
                _ => None,
            };
            if let Some(m) = mult {
                return Ok(now_secs.saturating_sub(amount.saturating_mul(m)));
            }
        }
    }
    Err(anyhow!(
        "Invalid --since value '{}'. Use a relative window (e.g. 30s, 5m, 2h, 1d) or UTC RFC 3339 timestamp (e.g. 2026-12-06T20:00:00Z).",
        trimmed
    ))
    .coded(Code::Usage)
}

/// Bounded exponential backoff delay for SSE reconnects (`1s, 2s, 4s, 8s, 15s`).
pub fn reconnect_backoff(attempt: u32) -> Duration {
    let secs = (1u64 << attempt.min(4)).min(15);
    Duration::from_secs(secs)
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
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

/// Whether `trace` matches the optional `--node`, `--action`, and `--since` filters.
pub fn matches_filter_with_since(
    trace: &TelemetryTrace,
    opts: &TraceOptions,
    since_unix: Option<i64>,
) -> bool {
    if let Some(bound) = since_unix {
        let Some(ts) = trace.timestamp.as_deref().and_then(parse_rfc3339_utc) else {
            return false;
        };
        if ts < bound {
            return false;
        }
    }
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

/// Whether `trace` matches the optional `--node` and `--action` filters.
#[cfg(test)]
pub fn matches_filter(trace: &TelemetryTrace, opts: &TraceOptions) -> bool {
    matches_filter_with_since(trace, opts, None)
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
        stream_until(ctx, opts, crate::pool::shutdown_signal()).await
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

    let since_unix = match opts.since.as_deref() {
        Some(raw) => Some(parse_since_bound(raw, now_unix_secs())?),
        None => None,
    };

    let mut filtered: Vec<TelemetryTrace> = payload
        .traces
        .into_iter()
        .filter(|t| matches_filter_with_since(t, opts, since_unix))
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
    stream_until_with_policy(ctx, opts, stop, MAX_RECONNECT_ATTEMPTS, reconnect_backoff).await
}

async fn stream_until_with_policy(
    ctx: &KnaixContext,
    opts: &TraceOptions,
    stop: impl std::future::Future<Output = ()>,
    max_reconnects: u32,
    backoff_fn: fn(u32) -> Duration,
) -> Result<()> {
    let token = ctx.get_token()?;
    let since_unix = match opts.since.as_deref() {
        Some(raw) => Some(parse_since_bound(raw, now_unix_secs())?),
        None => None,
    };
    let url = format!(
        "{}/api/telemetry/stream",
        ctx.config.api_url.trim_end_matches('/')
    );
    let client = crate::fs_util::http_client_streaming()?;

    let mut shown = 0usize;
    let mut attempt = 0u32;
    let mut connected_once = false;
    let mut seen_keys: HashSet<String> = HashSet::new();
    tokio::pin!(stop);

    loop {
        let resp = match client
            .get(&url)
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                if !connected_once || attempt >= max_reconnects {
                    return Err(e)
                        .context("Could not reach the Kovalent API")
                        .coded(Code::Unavailable);
                }
                let delay = backoff_fn(attempt);
                attempt += 1;
                if ctx.output_format != "json" {
                    ctx.info(&format!(
                        "{} Telemetry stream disconnected; reconnecting in {}s ({}/{})...",
                        "Warning:".yellow(),
                        delay.as_secs().max(1),
                        attempt,
                        max_reconnects
                    ));
                }
                tokio::select! {
                    _ = &mut stop => return Ok(()),
                    _ = tokio::time::sleep(delay) => continue,
                }
            }
        };
        // Auth/permission/client errors fail closed immediately without retrying.
        check_status(resp.status())?;

        if !connected_once && ctx.output_format != "json" {
            ctx.info(&format!(
                "{} Streaming A2A mesh telemetry from {}. Press Ctrl-C to stop.",
                "Info:".blue(),
                ctx.config.api_url.bold()
            ));
        }
        let is_reconnect = connected_once;
        connected_once = true;
        let mut received_any_event = false;

        let mut stream = resp.bytes_stream();
        let mut buf: Vec<u8> = Vec::new();

        loop {
            let chunk = tokio::select! {
                _ = &mut stop => return Ok(()),
                next = stream.next() => match next {
                    Some(Ok(c)) => c,
                    Some(Err(_)) | None => break,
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
                if (opts.no_replay || is_reconnect) && trace.replayed == Some(true) {
                    continue;
                }
                if !matches_filter_with_since(&trace, opts, since_unix) {
                    continue;
                }
                let dedupe_key = format!(
                    "{}|{}|{}|{}",
                    trace.timestamp.as_deref().unwrap_or(""),
                    trace.source_node,
                    trace.target_node.as_deref().unwrap_or(""),
                    trace.action
                );
                if is_reconnect && !seen_keys.insert(dedupe_key.clone()) {
                    continue;
                }
                seen_keys.insert(dedupe_key);

                if ctx.output_format == "json" {
                    println!("{}", serde_json::to_string(&trace)?);
                } else {
                    println!("{}", format_trace_line(&trace));
                }
                received_any_event = true;
                attempt = 0;
                shown += 1;
                if opts.limit.is_some_and(|max| shown >= max) {
                    return Ok(());
                }
            }
        }

        if received_any_event {
            attempt = 0;
        }
        if attempt >= max_reconnects {
            return Err(anyhow!(
                "Telemetry stream closed repeatedly and exceeded maximum reconnect attempts ({max_reconnects})."
            ))
            .coded(Code::Unavailable);
        }
        let delay = backoff_fn(attempt);
        attempt += 1;
        if ctx.output_format != "json" {
            ctx.info(&format!(
                "{} Telemetry stream closed; reconnecting in {}s ({}/{})...",
                "Warning:".yellow(),
                delay.as_secs().max(1),
                attempt,
                max_reconnects
            ));
        }
        tokio::select! {
            _ = &mut stop => return Ok(()),
            _ = tokio::time::sleep(delay) => continue,
        }
    }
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

    #[tokio::test]
    async fn since_parsing_and_bounded_sse_reconnect_work() {
        let now = parse_rfc3339_utc("2026-12-06T20:00:00Z").unwrap();
        assert_eq!(parse_since_bound("30s", now).unwrap(), now - 30);
        assert_eq!(parse_since_bound("5m", now).unwrap(), now - 300);
        assert_eq!(parse_since_bound("2h", now).unwrap(), now - 7200);
        assert_eq!(parse_since_bound("1d", now).unwrap(), now - 86_400);
        assert_eq!(
            parse_since_bound("2026-12-06T19:00:00Z", now).unwrap(),
            now - 3600
        );
        assert_eq!(
            code_of(&parse_since_bound("nonsense", now).unwrap_err()),
            Code::Usage
        );
        assert_eq!(reconnect_backoff(0), Duration::from_secs(1));
        assert_eq!(reconnect_backoff(3), Duration::from_secs(8));
        assert_eq!(reconnect_backoff(10), Duration::from_secs(15));

        // Server drops after 1 event on the first request, then yields the 2nd
        // event on reconnect; stream_until_with_policy reconnects and reaches limit=2.
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let app = Router::new().route(
            "/api/telemetry/stream",
            get(move || {
                let n = hits_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move {
                    let body = if n == 0 {
                        "data: {\"sourceNode\":\"a\",\"action\":\"hello\",\"timestamp\":\"2026-12-06T20:00:01Z\"}\n\n"
                    } else {
                        "data: {\"sourceNode\":\"b\",\"action\":\"search\",\"timestamp\":\"2026-12-06T20:00:02Z\"}\n\n"
                    };
                    ([("content-type", "text/event-stream")], body)
                }
            }),
        );
        let base = serve(app).await;
        let opts = TraceOptions {
            follow: true,
            limit: Some(2),
            since: Some("2026-12-06T20:00:00Z".into()),
            ..TraceOptions::default()
        };
        stream_until_with_policy(
            &test_ctx(&base, "text"),
            &opts,
            std::future::pending(),
            3,
            |_| Duration::from_millis(5),
        )
        .await
        .unwrap();
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);

        // Older trace before --since is filtered out, and missing timestamp is filtered out.
        let older = TelemetryTrace {
            source_node: "a".into(),
            target_node: None,
            action: "old".into(),
            tier: None,
            timestamp: Some("2026-12-06T18:00:00Z".into()),
            replayed: None,
        };
        assert!(!matches_filter_with_since(
            &older,
            &TraceOptions::default(),
            Some(now)
        ));
        let no_ts = TelemetryTrace {
            timestamp: None,
            ..older
        };
        assert!(!matches_filter_with_since(
            &no_ts,
            &TraceOptions::default(),
            Some(now)
        ));

        // Stream auth error fails closed immediately without retrying.
        let denied_base = serve(Router::new().route(
            "/api/telemetry/stream",
            get(|| async { StatusCode::FORBIDDEN }),
        ))
        .await;
        let denied = stream_until_with_policy(
            &test_ctx(&denied_base, "text"),
            &TraceOptions {
                follow: true,
                ..TraceOptions::default()
            },
            std::future::pending(),
            2,
            |_| Duration::from_millis(1),
        )
        .await
        .unwrap_err();
        assert_eq!(code_of(&denied), Code::Denied);

        // Unreachable endpoint on initial connect fails with Code::Unavailable.
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_url = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        let unavail = stream_until_with_policy(
            &test_ctx(&closed_url, "text"),
            &TraceOptions {
                follow: true,
                ..TraceOptions::default()
            },
            std::future::pending(),
            1,
            |_| Duration::from_millis(1),
        )
        .await
        .unwrap_err();
        assert_eq!(code_of(&unavail), Code::Unavailable);
    }
}
