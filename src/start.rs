//! `knaix start`: guided first-run from zero to a cited answer from your own document.
//!
//! Designed for both non-engineers and daily users: calm, plain-language steps
//! by default, with `--verbose` surfacing endpoints, instance IDs, and timings.
//! Never ships fake sample documents; instead, makes feeding in a real file,
//! folder, or URL effortless (including Finder/terminal drag-and-drop paths).

use crate::exit::{Code, WithCode};
use crate::nodes::{
    self, AnswerOptions, Echo, KnaixContext, Retrieval, Target, UploadOptions, Verbosity,
};
use anyhow::{anyhow, Context, Result};
use colored::*;
use std::io::{self, IsTerminal, Write};
use std::path::Path;

/// Options for `knaix start`.
pub struct StartOptions {
    pub node_id: Option<String>,
    pub source: Option<String>,
    pub question: Option<String>,
    pub allow_secrets: bool,
}

/// Run the guided first-run workflow.
pub async fn run(ctx: &KnaixContext, opts: StartOptions) -> Result<()> {
    let interactive =
        io::stdin().is_terminal() && io::stdout().is_terminal() && ctx.output_format != "json";

    ctx.debug(&format!(
        "knaix start (interactive={interactive}, node_arg={:?}, source={:?})",
        opts.node_id, opts.source
    ));

    let target = ensure_ready_target(ctx, opts.node_id, interactive).await?;
    run_with_target(
        ctx,
        &target,
        opts.source,
        opts.question,
        opts.allow_secrets,
        interactive,
    )
    .await
}

/// Ensure a healthy node is ready to ingest and answer.
async fn ensure_ready_target(
    ctx: &KnaixContext,
    node_id: Option<String>,
    interactive: bool,
) -> Result<Target> {
    if let Some(id) = node_id {
        if let Some(target) = nodes::resolve_target(ctx, Some(id)).await? {
            return Ok(target);
        }
    }

    // Prefer an already-running local node so no account is needed.
    if let Some(local_node) = crate::local::load() {
        let base = local_node.base_url();
        ctx.debug(&format!(
            "checking local node {} (instance {})",
            base, local_node.instance_id
        ));
        if is_local_healthy(ctx, &base).await {
            return Ok(Target::Local {
                base,
                instance_id: local_node.instance_id,
            });
        }
    }

    // If the user already has a default hosted node configured, use it.
    if ctx.config.default_node_id.is_some() && ctx.config.token.is_some() {
        if let Ok(Some(target)) = nodes::resolve_target(ctx, None).await {
            ctx.debug(&format!("using configured default node {}", target.label()));
            return Ok(target);
        }
    }

    if !interactive {
        return Err(anyhow!(
            "No running node found. Run 'knaix local setup' for a local node (no account needed), \
             or 'knaix login' and 'knaix up' for a hosted node."
        ))
        .coded(Code::Precondition);
    }

    println!("{}", "Setting up your private local node...".bold());
    crate::local::setup().await?;

    let local_node = crate::local::load().ok_or_else(|| {
        anyhow!("Local setup finished without starting a node. Run 'knaix doctor' to check why.")
    })?;
    Ok(Target::Local {
        base: local_node.base_url(),
        instance_id: local_node.instance_id,
    })
}

async fn is_local_healthy(ctx: &KnaixContext, base: &str) -> bool {
    ctx.client
        .get(format!("{base}/health"))
        .timeout(std::time::Duration::from_secs(2))
        .send()
        .await
        .map(|r| r.status().is_success())
        .unwrap_or(false)
}

/// Core guided workflow against a resolved target (also called directly by tests).
async fn run_with_target(
    ctx: &KnaixContext,
    target: &Target,
    source_arg: Option<String>,
    question_arg: Option<String>,
    allow_secrets: bool,
    interactive: bool,
) -> Result<()> {
    ctx.debug(&format!("target ready: {}", target.label()));

    if ctx.output_format != "json" {
        let where_label = if target.is_local() {
            "this machine (no account needed)"
        } else {
            "your Kovalent node"
        };
        println!("{} Node ready on {}.", "✓".green(), where_label.cyan());
    }

    // Step 1: Decide what real document, folder, or URL to ingest.
    let source = match source_arg {
        Some(raw) => Some(clean_dropped_path(&raw)),
        None if interactive => prompt_for_source(ctx, allow_secrets)?,
        None => None,
    };

    let mut ingested_label: Option<String> = None;
    if let Some(src) = source {
        let label = ingest_source(ctx, target, &src, allow_secrets).await?;
        ingested_label = Some(label);
    } else if !interactive && question_arg.is_none() {
        return Err(anyhow!(
            "Pass a file, folder, or URL to ingest (for example: 'knaix start ./docs' or \
             'knaix start https://example.com/guide'), or run in an interactive terminal."
        ))
        .coded(Code::Usage);
    }

    // Step 2: Ask a real question grounded in the user's document.
    let suggested = suggest_starter_question(ingested_label.as_deref().unwrap_or(""));
    let question = match question_arg {
        Some(q) if !q.trim().is_empty() => q,
        _ if interactive => prompt_for_question(&suggested)?,
        _ => suggested.clone(),
    };

    if ctx.output_format != "json" {
        println!();
        println!("{} {}", "Asking:".dimmed(), question.bold());
        println!();
    }

    let options = AnswerOptions {
        verbosity: Verbosity::Normal,
        retrieval: Retrieval {
            k: nodes::DEFAULT_K,
            document_ids: Vec::new(),
        },
    };

    let echo = if ctx.output_format == "json" {
        Echo::Silent
    } else {
        Echo::Raw
    };

    let answer = nodes::chat(ctx, target, &question, echo, &[], &options, None).await?;

    if ctx.output_format == "json" {
        let out = serde_json::json!({
            "node": target.label(),
            "ingested": ingested_label,
            "question": question,
            "answer": answer.text,
            "citations": answer.citations,
            "model": answer.model,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    nodes::print_scope_note(&answer);
    if ctx.verbose {
        if let Some(ms) = answer.total_ms {
            ctx.debug(&format!(
                "answer completed in {} (ttft={:?}ms, citations={})",
                nodes::format_duration_ms(ms),
                answer.first_token_ms,
                answer.citations.len()
            ));
        }
    }
    nodes::print_answer_timing(&answer);
    nodes::print_answer_footer(target, &answer);

    println!();
    println!("{}", "Keep going:".bold());
    println!(
        "  {}  stay in a conversation with your documents",
        crate::brand::cmd("repl")
    );
    println!(
        "  {}  connect Cursor, Claude Code, or VS Code in one step",
        crate::brand::cmd("mcp install <client>")
    );
    println!(
        "  {}  use this node from any OpenAI-compatible tool",
        crate::brand::cmd("api")
    );
    Ok(())
}

async fn ingest_source(
    ctx: &KnaixContext,
    target: &Target,
    src: &str,
    allow_secrets: bool,
) -> Result<String> {
    // Keep stdout clean JSON under `-o json` by silencing upload commentary.
    let upload_ctx = if ctx.output_format == "json" {
        KnaixContext {
            config: ctx.config.clone(),
            client: ctx.client.clone(),
            output_format: ctx.output_format.clone(),
            quiet: true,
            verbose: false,
        }
    } else {
        KnaixContext {
            config: ctx.config.clone(),
            client: ctx.client.clone(),
            output_format: ctx.output_format.clone(),
            quiet: ctx.quiet,
            verbose: ctx.verbose,
        }
    };

    if nodes::looks_like_url(src) {
        let valid = nodes::validate_upload_url(src, allow_secrets)?;
        ctx.debug(&format!("ingesting URL {valid}"));
        nodes::upload_url(&upload_ctx, target, &valid, None, true).await?;
        return Ok(valid);
    }

    let opts = UploadOptions {
        include: Vec::new(),
        exclude: Vec::new(),
        all: false,
        allow_secrets,
    };
    let plan = nodes::plan_upload(&upload_ctx, src, &opts)?;
    let label = if let Some(single) = &plan.single_file {
        single.clone()
    } else if let Some(first) = plan.queue.first() {
        first
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(src)
            .to_string()
    } else {
        src.to_string()
    };
    ctx.debug(&format!(
        "planned {} file(s) from {} ({} skipped)",
        plan.queue.len(),
        src,
        plan.summary.skipped.len()
    ));
    nodes::upload(&upload_ctx, target, src, plan, true).await?;
    Ok(label)
}

/// Check if the current folder already has readable documents (honoring the
/// secret guard and ignore rules) so pressing Enter ingests them effortlessly.
fn detect_cwd_candidates(ctx: &KnaixContext, cwd: &Path, allow_secrets: bool) -> usize {
    let opts = UploadOptions {
        include: Vec::new(),
        exclude: Vec::new(),
        all: false,
        allow_secrets,
    };
    let quiet_ctx = KnaixContext {
        config: ctx.config.clone(),
        client: ctx.client.clone(),
        output_format: ctx.output_format.clone(),
        quiet: true,
        verbose: false,
    };
    nodes::plan_upload(&quiet_ctx, &cwd.display().to_string(), &opts)
        .map(|p| p.queue.len())
        .unwrap_or(0)
}

fn prompt_for_source(ctx: &KnaixContext, allow_secrets: bool) -> Result<Option<String>> {
    let cwd = std::env::current_dir().context("Could not determine the current directory")?;
    let stdin = io::stdin();
    let mut handle = stdin.lock();
    prompt_for_source_from(ctx, &cwd, allow_secrets, &mut handle)
}

fn prompt_for_source_from(
    ctx: &KnaixContext,
    cwd: &Path,
    allow_secrets: bool,
    reader: &mut dyn io::BufRead,
) -> Result<Option<String>> {
    let cwd_count = detect_cwd_candidates(ctx, cwd, allow_secrets);

    println!();
    if cwd_count > 0 {
        println!(
            "  Found {} readable document{} in {}.",
            cwd_count.to_string().cyan(),
            if cwd_count == 1 { "" } else { "s" },
            cwd.display().to_string().dimmed()
        );
        print!(
            "  Press {} to read them, drop a file/folder here, or paste a URL: ",
            "Enter".bold()
        );
    } else {
        print!("  Drop a file or folder here, or paste a URL (https://...): ");
    }
    io::stdout().flush()?;

    let mut line = String::new();
    reader.read_line(&mut line)?;
    let trimmed = line.trim();
    if trimmed.is_empty() {
        if cwd_count > 0 {
            return Ok(Some(cwd.display().to_string()));
        }
        return Ok(None);
    }
    Ok(Some(clean_dropped_path(trimmed)))
}

fn prompt_for_question(suggested: &str) -> Result<String> {
    let stdin = io::stdin();
    let mut handle = stdin.lock();
    prompt_for_question_from(suggested, &mut handle)
}

fn prompt_for_question_from(suggested: &str, reader: &mut dyn io::BufRead) -> Result<String> {
    println!();
    print!("  Ask a question [{}]: ", suggested.dimmed());
    io::stdout().flush()?;

    let mut line = String::new();
    reader.read_line(&mut line)?;
    let trimmed = line.trim();
    if trimmed.is_empty() {
        Ok(suggested.to_string())
    } else {
        Ok(trimmed.to_string())
    }
}

/// Normalize a path or URL pasted or dragged into a terminal.
///
/// Dragging a file from Finder or a Linux file manager often adds surrounding
/// quotes, backslash-escaped spaces (`My\ File.pdf`), or a `file://` URI
/// prefix. Cleaning those makes drag-and-drop work on the first try.
pub fn clean_dropped_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if nodes::looks_like_url(trimmed) {
        return trimmed.to_string();
    }

    // Strip matching single or double quotes added by terminals on drag-and-drop.
    if trimmed.len() >= 2
        && ((trimmed.starts_with('\'') && trimmed.ends_with('\''))
            || (trimmed.starts_with('"') && trimmed.ends_with('"')))
    {
        return trimmed[1..trimmed.len() - 1].to_string();
    }

    // Convert `file:///path/to/My%20File.pdf` into a local filesystem path.
    if trimmed.to_ascii_lowercase().starts_with("file://") {
        if let Ok(url) = url::Url::parse(trimmed) {
            if let Ok(path) = url.to_file_path() {
                return path.display().to_string();
            }
        }
    }

    // Unescape POSIX shell backslashes (e.g. `/Users/me/My\ File.pdf`), leaving
    // Windows drive paths like `C:\Users\me\doc.pdf` intact.
    let is_windows_drive = trimmed.len() >= 2
        && trimmed.as_bytes()[0].is_ascii_alphabetic()
        && trimmed.as_bytes()[1] == b':';
    if !is_windows_drive && trimmed.contains('\\') {
        let mut out = String::with_capacity(trimmed.len());
        let mut chars = trimmed.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                } else {
                    out.push(c);
                }
            } else {
                out.push(c);
            }
        }
        return out;
    }

    trimmed.to_string()
}

/// Derive a natural starter question from the user's real document name or URL.
pub fn suggest_starter_question(source_label: &str) -> String {
    let trimmed = source_label.trim();
    if trimmed.is_empty() {
        return "What are the main points in my documents?".to_string();
    }
    if nodes::looks_like_url(trimmed) {
        if let Ok(parsed) = url::Url::parse(trimmed) {
            if let Some(host) = parsed.host_str() {
                return format!("What are the main points on {}?", host);
            }
        }
        return "What are the main points on this page?".to_string();
    }

    let stem = Path::new(trimmed)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(trimmed);
    let readable: String = stem
        .replace(['-', '_'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if readable.is_empty() || readable.eq_ignore_ascii_case("readme") {
        "What is this document about?".to_string()
    } else {
        format!("What are the key points in {}?", readable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_finder_and_terminal_dropped_paths() {
        assert_eq!(
            clean_dropped_path("  '/Users/me/My Report.pdf'  "),
            "/Users/me/My Report.pdf"
        );
        assert_eq!(
            clean_dropped_path("\"/Users/me/Q4 Plan.docx\""),
            "/Users/me/Q4 Plan.docx"
        );
        assert_eq!(
            clean_dropped_path("/Users/me/My\\ File\\ \\(final\\).pdf"),
            "/Users/me/My File (final).pdf"
        );
        assert_eq!(
            clean_dropped_path("https://docs.kovalentai.com/security"),
            "https://docs.kovalentai.com/security"
        );
        assert_eq!(
            clean_dropped_path(r"C:\Users\me\docs\guide.pdf"),
            r"C:\Users\me\docs\guide.pdf"
        );
        #[cfg(unix)]
        assert_eq!(
            clean_dropped_path("file:///tmp/My%20Doc.pdf"),
            "/tmp/My Doc.pdf"
        );
    }

    #[test]
    fn suggests_starter_question_from_real_source_names() {
        assert_eq!(
            suggest_starter_question("refund-policy_2026.pdf"),
            "What are the key points in refund policy 2026?"
        );
        assert_eq!(
            suggest_starter_question("README.md"),
            "What is this document about?"
        );
        assert_eq!(
            suggest_starter_question("https://docs.kovalentai.com/security"),
            "What are the main points on docs.kovalentai.com?"
        );
        assert_eq!(
            suggest_starter_question(""),
            "What are the main points in my documents?"
        );
    }

    #[test]
    fn detects_only_safe_readable_candidates_in_a_directory() {
        let dir = crate::config::ScratchHome::new();
        std::fs::write(
            dir.0.join("notes.md"),
            "Refunds are processed within 14 days.",
        )
        .unwrap();
        std::fs::write(dir.0.join(".env"), "API_KEY=secret").unwrap();
        let ctx = KnaixContext::new("text".to_string());
        assert_eq!(detect_cwd_candidates(&ctx, &dir.0, false), 1);
    }

    #[tokio::test]
    async fn start_ingests_real_file_and_url_and_answers_with_citations() {
        let dir = crate::config::ScratchHome::new();
        let doc_path = dir.0.join("refund-policy.md");
        std::fs::write(&doc_path, "Refunds are issued within 14 business days.").unwrap();

        let sse_body = concat!(
            "event: meta\n",
            "data: {\"citations\":[{\"index\":1,\"content\":\"Refunds are issued within 14 business days.\",\"source\":{\"name\":\"refund-policy.md\"}}],\"model\":\"qwen3:8b\"}\n\n",
            "data: {\"token\":\"Refunds take 14 business days [1].\"}\n\n",
            "event: done\n",
            "data: {\"citedIndexes\":[1]}\n\n"
        );

        let api = crate::testing::fake_api(vec![
            ("GET /health", 200, serde_json::json!({"ok": true})),
            (
                "POST /api/kb/ingest",
                200,
                serde_json::json!({"chunkCount": 2, "embeddingProvider": "onnx:arctic-embed-s", "source": "refund-policy.md"}),
            ),
            (
                "POST /api/query/answer/stream",
                200,
                serde_json::Value::String(sse_body.to_string()),
            ),
        ])
        .await;

        let target = Target::Local {
            base: api.url.clone(),
            instance_id: "inst-start".to_string(),
        };

        // Text + verbose mode with a real local file.
        let verbose_ctx = KnaixContext::with_flags("text".to_string(), false, true);
        run_with_target(
            &verbose_ctx,
            &target,
            Some(format!("'{}'", doc_path.display())),
            None,
            false,
            false,
        )
        .await
        .unwrap();

        // JSON mode with a URL and explicit question.
        let json_ctx = KnaixContext::new("json".to_string());
        run_with_target(
            &json_ctx,
            &target,
            Some("https://example.com/guide".to_string()),
            Some("What is the policy?".to_string()),
            false,
            false,
        )
        .await
        .unwrap();

        // Non-interactive with neither source nor question returns Code::Usage.
        let err = run_with_target(&json_ctx, &target, None, None, false, false)
            .await
            .unwrap_err();
        assert_eq!(crate::exit::code_of(&err), Code::Usage);

        // Local health helper returns true for healthy node and false for dead port.
        assert!(is_local_healthy(&verbose_ctx, &api.url).await);
        assert!(!is_local_healthy(&verbose_ctx, "http://127.0.0.1:9").await);

        // Prompt helpers: pressing Enter accepts cwd docs or suggested question,
        // typing overrides with dropped path or custom question.
        let mut enter = io::Cursor::new("\n");
        let picked = prompt_for_source_from(&verbose_ctx, &dir.0, false, &mut enter)
            .unwrap()
            .unwrap();
        assert_eq!(picked, dir.0.display().to_string());

        let mut dropped = io::Cursor::new("'/tmp/my doc.pdf'\n");
        let picked2 = prompt_for_source_from(&verbose_ctx, &dir.0, false, &mut dropped)
            .unwrap()
            .unwrap();
        assert_eq!(picked2, "/tmp/my doc.pdf");

        let empty_dir = dir.0.join("empty-sub");
        std::fs::create_dir_all(&empty_dir).unwrap();
        let mut enter_empty = io::Cursor::new("\n");
        assert!(
            prompt_for_source_from(&verbose_ctx, &empty_dir, false, &mut enter_empty)
                .unwrap()
                .is_none()
        );

        let mut accept_q = io::Cursor::new("\n");
        assert_eq!(
            prompt_for_question_from("What is this about?", &mut accept_q).unwrap(),
            "What is this about?"
        );
        let mut custom_q = io::Cursor::new("Who signed it?\n");
        assert_eq!(
            prompt_for_question_from("What is this about?", &mut custom_q).unwrap(),
            "Who signed it?"
        );

        // ensure_ready_target fails cleanly with Precondition when non-interactive and no node is up.
        let err = ensure_ready_target(&verbose_ctx, None, false)
            .await
            .unwrap_err();
        assert_eq!(crate::exit::code_of(&err), Code::Precondition);

        // When a healthy local node is recorded, ensure_ready_target picks it automatically.
        let port: u16 = api.url.rsplit(':').next().unwrap().parse().unwrap();
        let local_state = crate::local::LocalNode {
            port,
            instance_id: "inst-start".to_string(),
            image: "img".to_string(),
            engine: crate::local::LocalEngine::Container,
            container_runtime: None,
            pid: None,
            data_dir: None,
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
        let ready = ensure_ready_target(&verbose_ctx, None, false)
            .await
            .unwrap();
        assert!(ready.is_local());
    }
}
