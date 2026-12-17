//! `knaix start`: guided first-run from zero to a cited answer from your own document.
//!
//! Designed for both non-engineers and daily users: calm, plain-language steps
//! by default, with `--verbose` surfacing endpoints, instance IDs, and timings.
//! Never ships fake sample documents; instead, makes feeding in a real file,
//! folder, or URL effortless (including Finder/terminal drag-and-drop paths).

use crate::ask::{Ask, Terminal};
use crate::exit::{Code, WithCode};
use crate::hardware::{self, HardwareProfile, RecommendedModel};
use crate::local::{AutoSetupOptions, ContainerChoice, ContainerRuntime, LaunchMode};
use crate::model_server::FoundServer;
use crate::nodes::{
    self, AnswerOptions, Echo, KnaixContext, Retrieval, Target, UploadOptions, Verbosity,
};
use anyhow::{anyhow, Context, Result};
use colored::*;
#[cfg(test)]
use std::io::Write;
use std::io::{self, IsTerminal};
use std::path::Path;

/// Options for `knaix start`.
pub struct StartOptions {
    pub node_id: Option<String>,
    pub source: Option<String>,
    pub question: Option<String>,
    pub allow_secrets: bool,
    /// Optional explicit runtime override (`--native`, `--docker`, `--podman`, `--container`).
    pub launch_mode: Option<LaunchMode>,
    /// Auto-configure the best local model for this machine's compute resources (ideal for EC2/CI).
    pub auto_model: bool,
    /// Skip interactive confirmation prompts.
    pub yes: bool,
}

/// Interactive choice in Step 1 of guided onboarding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnboardingRuntime {
    Native,
    Docker,
    Podman,
    Hosted,
}

/// Interactive choice in Step 2 (Model) of guided onboarding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OnboardingModelChoice {
    UseExisting { url: String, model: String },
    PullWithOllama { tag: String },
    InstallOllamaAndPull { tag: String },
    KeepMock,
}

/// Run the guided first-run workflow.
pub async fn run(ctx: &KnaixContext, opts: StartOptions) -> Result<()> {
    let interactive =
        io::stdin().is_terminal() && io::stdout().is_terminal() && ctx.output_format != "json";

    ctx.debug(&format!(
        "knaix start (interactive={interactive}, node_arg={:?}, source={:?}, launch_mode={:?}, auto_model={})",
        opts.node_id, opts.source, opts.launch_mode, opts.auto_model
    ));

    if interactive && !ctx.quiet {
        print_onboarding_banner();
    }

    let target = ensure_ready_target(ctx, opts.node_id, opts.launch_mode, interactive).await?;
    if target.is_local() {
        let _ = crate::local::set_local_as_default(ctx.quiet || ctx.output_format == "json");
        ensure_onboarding_model(ctx, opts.auto_model, opts.yes, interactive).await?;
    }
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

fn print_onboarding_banner() {
    println!();
    println!(
        "  {}  {}",
        "knaix".bold().cyan(),
        "Private AI on your machine, in 4 quick steps.".bold()
    );
    println!(
        "  {}  ->  {}  ->  {}  ->  {}",
        "[1/4] Runtime".cyan(),
        "[2/4] Model".dimmed(),
        "[3/4] Your docs".dimmed(),
        "[4/4] First answer".dimmed()
    );
    println!();
}

/// Prompt the user with a friendly arrow-key menu to choose how to run their node.
pub fn choose_onboarding_runtime(ask: &dyn Ask) -> Option<OnboardingRuntime> {
    let items = vec![
        "Native on this machine (recommended, no Docker or Podman needed)".to_string(),
        "Docker container (isolated OCI runtime)".to_string(),
        "Podman container (rootless OCI runtime)".to_string(),
        "Hosted Kovalent Cloud node (sign in with your account)".to_string(),
    ];
    match ask.pick(
        "Step 1/4: How would you like to run your node?",
        &items,
        0,
        false,
    ) {
        Some(0) => Some(OnboardingRuntime::Native),
        Some(1) => Some(OnboardingRuntime::Docker),
        Some(2) => Some(OnboardingRuntime::Podman),
        Some(3) => Some(OnboardingRuntime::Hosted),
        _ => None,
    }
}

/// Build and run the Step 2/4 model picker based on detected hardware,
/// discovered local model servers, and whether Ollama is installed.
pub fn choose_onboarding_model(
    ask: &dyn Ask,
    profile: &HardwareProfile,
    recommended: &RecommendedModel,
    found: &[FoundServer],
    ollama_installed: bool,
) -> OnboardingModelChoice {
    let mut items: Vec<String> = Vec::new();
    let mut actions: Vec<OnboardingModelChoice> = Vec::new();

    for server in found {
        if let Some(model) = hardware::select_best_installed(
            &server.models,
            profile.usable_bytes,
            recommended.ollama_tag,
        ) {
            items.push(format!(
                "Use {} on {} ({}) [ready now]",
                model, server.label, server.url
            ));
            actions.push(OnboardingModelChoice::UseExisting {
                url: server.url.clone(),
                model,
            });
        }
    }

    let ollama_running = found.iter().any(|s| s.label == "Ollama");
    if ollama_installed || ollama_running {
        items.push(format!(
            "Download & connect recommended model: {} (~{:.1} GiB via Ollama)",
            recommended.ollama_tag, recommended.weights_gib
        ));
        actions.push(OnboardingModelChoice::PullWithOllama {
            tag: recommended.ollama_tag.to_string(),
        });
    } else {
        items.push(format!(
            "Install Ollama & download recommended model: {} (~{:.1} GiB)",
            recommended.ollama_tag, recommended.weights_gib
        ));
        actions.push(OnboardingModelChoice::InstallOllamaAndPull {
            tag: recommended.ollama_tag.to_string(),
        });
    }

    items
        .push("Continue with mock wording for now (retrieval and citations stay real)".to_string());
    actions.push(OnboardingModelChoice::KeepMock);

    match ask.pick(
        "Step 2/4: Choose a local model for this machine",
        &items,
        0,
        false,
    ) {
        Some(i) if i < actions.len() => actions[i].clone(),
        _ => OnboardingModelChoice::KeepMock,
    }
}

/// Step 2/4: analyze compute resources, recommend a fitting open-weight model,
/// and either auto-configure (`--auto-model`) or guide the user interactively.
async fn ensure_onboarding_model(
    ctx: &KnaixContext,
    auto_model: bool,
    yes: bool,
    interactive: bool,
) -> Result<()> {
    if auto_model {
        crate::local::auto_setup(AutoSetupOptions {
            yes: yes || !interactive,
            no_pull: false,
            dry_run: false,
            model: None,
            json: false,
            apply_node: true,
        })
        .await?;
        return Ok(());
    }

    if !interactive {
        return Ok(());
    }

    // If a real model server is already wired on this local node, skip Step 2.
    let saved = crate::local::load();
    if let Some(ref node) = saved {
        if let Some(ref url) = node.model_url {
            if !ctx.quiet {
                let model_name = node.model.as_deref().unwrap_or("server default");
                println!(
                    "{} Using configured model {} at {}.",
                    "✓".green(),
                    model_name.cyan(),
                    url.cyan()
                );
            }
            return Ok(());
        }
    }

    let profile = HardwareProfile::detect();
    let rec = hardware::recommend_model(profile.usable_bytes, &profile.backend);
    if !ctx.quiet {
        println!();
        println!("  {} {}", "Compute:".bold(), profile.summary());
        println!(
            "  {} {} (~{:.1} GiB) - {}",
            "Recommended model:".bold(),
            rec.ollama_tag.cyan(),
            rec.weights_gib,
            rec.reason
        );
    }

    let found = crate::model_server::discover(None).await;
    let ollama_installed = crate::local::ollama_on_path();
    let term = Terminal;
    let choice = choose_onboarding_model(&term, &profile, rec, &found, ollama_installed);

    match choice {
        OnboardingModelChoice::UseExisting { url, model } => {
            crate::local::connect_model_and_restart(url.clone(), model.clone()).await?;
            println!(
                "{} Connected {} at {}.",
                "✓".green(),
                model.cyan(),
                url.cyan()
            );
        }
        OnboardingModelChoice::PullWithOllama { tag } => {
            let (url, model) = crate::local::ensure_ollama_and_pull(&tag, ctx.quiet).await?;
            crate::local::connect_model_and_restart(url.clone(), model.clone()).await?;
            println!(
                "{} Connected {} at {}.",
                "✓".green(),
                model.cyan(),
                url.cyan()
            );
        }
        OnboardingModelChoice::InstallOllamaAndPull { tag } => {
            let cmd = hardware::ollama_install_command(std::env::consts::OS);
            if crate::local::brew_on_path()
                && term.confirm(&format!("Run '{cmd}' now to install Ollama?"), true)
            {
                crate::local::run_companion("brew", &["install", "ollama"])?;
                let (url, model) = crate::local::ensure_ollama_and_pull(&tag, ctx.quiet).await?;
                crate::local::connect_model_and_restart(url.clone(), model.clone()).await?;
                println!(
                    "{} Connected {} at {}.",
                    "✓".green(),
                    model.cyan(),
                    url.cyan()
                );
            } else {
                println!("  {} Install Ollama with: {}", "Next:".cyan(), cmd.bold());
                println!(
                    "  Then run {} to pull {} automatically.",
                    crate::brand::cmd("local setup --auto --yes"),
                    tag.cyan()
                );
                println!("  Continuing this walkthrough with mock wording (retrieval & citations stay real).");
            }
        }
        OnboardingModelChoice::KeepMock => {
            if !ctx.quiet {
                println!(
                    "  {} Using mock wording for now (run {} anytime to connect a model).",
                    "Info:".blue(),
                    crate::brand::cmd("local setup --auto --yes")
                );
            }
        }
    }
    Ok(())
}

/// Ensure a healthy node is ready to ingest and answer.
async fn ensure_ready_target(
    ctx: &KnaixContext,
    node_id: Option<String>,
    launch_mode: Option<LaunchMode>,
    interactive: bool,
) -> Result<Target> {
    let term = Terminal;
    ensure_ready_target_with(ctx, node_id, launch_mode, interactive, &term).await
}

async fn ensure_ready_target_with(
    ctx: &KnaixContext,
    node_id: Option<String>,
    launch_mode: Option<LaunchMode>,
    interactive: bool,
    ask: &dyn Ask,
) -> Result<Target> {
    if let Some(id) = node_id {
        if let Some(target) = nodes::resolve_target(ctx, Some(id)).await? {
            return Ok(target);
        }
    }

    // Prefer an already-running local node so no account is needed (unless the
    // caller explicitly requested a specific runtime flag).
    if launch_mode.is_none() {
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
    }

    // If the user already has a default hosted node configured, use it.
    if launch_mode.is_none() && ctx.config.default_node_id.is_some() && ctx.config.token.is_some() {
        if let Ok(Some(target)) = nodes::resolve_target(ctx, None).await {
            ctx.debug(&format!("using configured default node {}", target.label()));
            return Ok(target);
        }
    }

    if let Some(mode) = launch_mode {
        crate::local::up(None, None, None, false, None, false, mode).await?;
        let local_node = crate::local::load().ok_or_else(|| {
            anyhow!(
                "Local node did not save state after starting. Run 'knaix doctor' to check why."
            )
        })?;
        return Ok(Target::Local {
            base: local_node.base_url(),
            instance_id: local_node.instance_id,
        });
    }

    if !interactive {
        return Err(anyhow!(
            "No running node found. Run 'knaix local up' (or pass --docker / --podman) for a local node, \
             or 'knaix login' and 'knaix up' for a hosted node."
        ))
        .coded(Code::Precondition);
    }

    match choose_onboarding_runtime(ask) {
        Some(OnboardingRuntime::Native) => {
            crate::local::up(None, None, None, false, None, false, LaunchMode::Native).await?;
        }
        Some(OnboardingRuntime::Docker) => {
            crate::local::up(
                None,
                None,
                None,
                false,
                None,
                false,
                LaunchMode::Container(ContainerChoice::Runtime(ContainerRuntime::Docker)),
            )
            .await?;
        }
        Some(OnboardingRuntime::Podman) => {
            crate::local::up(
                None,
                None,
                None,
                false,
                None,
                false,
                LaunchMode::Container(ContainerChoice::Runtime(ContainerRuntime::Podman)),
            )
            .await?;
        }
        Some(OnboardingRuntime::Hosted) => {
            if ctx.config.token.is_none() {
                crate::login::login().await?;
            }
            let refreshed =
                KnaixContext::try_with_flags(ctx.output_format.clone(), ctx.quiet, ctx.verbose)?;
            if let Some(target) = nodes::resolve_target(&refreshed, None).await? {
                return Ok(target);
            }
            return Err(anyhow!(
                "No hosted node found on your account yet. Run 'knaix up' to provision one."
            ))
            .coded(Code::Precondition);
        }
        None => {
            return Err(anyhow!("Setup cancelled.")).coded(Code::Usage);
        }
    }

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
        None if interactive => {
            let cwd =
                std::env::current_dir().context("Could not determine the current directory")?;
            let cwd_count = detect_cwd_candidates(ctx, &cwd, allow_secrets);
            let term = Terminal;
            choose_onboarding_source(&term, &cwd, cwd_count)?
        }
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
        _ if interactive => {
            let term = Terminal;
            choose_onboarding_question(&term, ingested_label.as_deref().unwrap_or(""))?
        }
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
        "  {}  sub-second semantic search without waiting for generation",
        crate::brand::cmd("search \"<query>\"")
    );
    println!(
        "  {}  auto-sync a folder as you edit files",
        crate::brand::cmd("watch .")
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

/// Interactive arrow-key source picker for Step 2/3 of `knaix start`.
pub fn choose_onboarding_source(
    ask: &dyn Ask,
    cwd: &Path,
    cwd_count: usize,
) -> Result<Option<String>> {
    let mut items = Vec::new();
    let has_cwd = cwd_count > 0;
    if has_cwd {
        let folder = cwd
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("this folder");
        items.push(format!(
            "Read {} safe document{} in ./{} (respects .gitignore & secret guard)",
            cwd_count,
            if cwd_count == 1 { "" } else { "s" },
            folder
        ));
    }
    items.push("Enter or drag-and-drop a file or folder path".to_string());
    items.push("Ingest a web page URL (https://...)".to_string());
    items.push("Skip ingest and ask what is already in this node".to_string());

    let picked = ask.pick(
        "Step 3/4: What should your node read first?",
        &items,
        0,
        false,
    );
    let idx = match picked {
        Some(i) => i,
        None => return Ok(None),
    };

    let offset = usize::from(has_cwd);
    if has_cwd && idx == 0 {
        return Ok(Some(cwd.display().to_string()));
    }
    if idx == offset {
        let raw = ask.text("Drop a file or folder path here", true)?;
        let cleaned = clean_dropped_path(&raw);
        return Ok((!cleaned.is_empty()).then_some(cleaned));
    }
    if idx == offset + 1 {
        let raw = ask.text("Paste a web page URL (https://...)", true)?;
        let cleaned = clean_dropped_path(&raw);
        return Ok((!cleaned.is_empty()).then_some(cleaned));
    }
    Ok(None)
}

/// Interactive arrow-key starter question picker for Step 3/3 of `knaix start`.
pub fn choose_onboarding_question(ask: &dyn Ask, source_label: &str) -> Result<String> {
    let suggestions = suggest_starter_questions(source_label);
    let mut items = suggestions.clone();
    items.push("Type my own question...".to_string());

    match ask.pick(
        "Step 4/4: Pick a starter question or type your own",
        &items,
        0,
        false,
    ) {
        Some(i) if i < suggestions.len() => Ok(suggestions[i].clone()),
        Some(_) => {
            let typed = ask.text("Your question", true)?;
            let trimmed = typed.trim();
            if trimmed.is_empty() {
                Ok(suggestions[0].clone())
            } else {
                Ok(trimmed.to_string())
            }
        }
        None => Ok(suggestions[0].clone()),
    }
}

/// Build three tailored starter questions for the interactive onboarding menu.
pub fn suggest_starter_questions(source_label: &str) -> Vec<String> {
    let primary = suggest_starter_question(source_label);
    vec![
        primary,
        "Summarize the key takeaways in 3 concise bullet points.".to_string(),
        "What open questions, risks, or action items are mentioned?".to_string(),
    ]
}

#[cfg(test)]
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

#[cfg(test)]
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
        let err = ensure_ready_target(&verbose_ctx, None, None, false)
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
        let ready = ensure_ready_target(&verbose_ctx, None, None, false)
            .await
            .unwrap();
        assert!(ready.is_local());
    }

    #[tokio::test]
    async fn interactive_onboarding_pickers_handle_runtime_source_and_questions() {
        let _home = crate::config::ScratchHome::new();
        let verbose_ctx = KnaixContext::new("text".to_string());
        struct MockAsk {
            choice: Option<usize>,
            reply: String,
        }
        impl Ask for MockAsk {
            fn pick(
                &self,
                _prompt: &str,
                _items: &[String],
                _default: usize,
                _fuzzy: bool,
            ) -> Option<usize> {
                self.choice
            }
            fn confirm(&self, _prompt: &str, default: bool) -> bool {
                default
            }
            fn text(&self, _prompt: &str, _allow_empty: bool) -> Result<String> {
                Ok(self.reply.clone())
            }
        }

        assert_eq!(
            choose_onboarding_runtime(&MockAsk {
                choice: Some(0),
                reply: String::new(),
            }),
            Some(OnboardingRuntime::Native)
        );
        assert_eq!(
            choose_onboarding_runtime(&MockAsk {
                choice: Some(1),
                reply: String::new(),
            }),
            Some(OnboardingRuntime::Docker)
        );
        assert_eq!(
            choose_onboarding_runtime(&MockAsk {
                choice: Some(2),
                reply: String::new(),
            }),
            Some(OnboardingRuntime::Podman)
        );
        assert_eq!(
            choose_onboarding_runtime(&MockAsk {
                choice: Some(3),
                reply: String::new(),
            }),
            Some(OnboardingRuntime::Hosted)
        );
        assert_eq!(
            choose_onboarding_runtime(&MockAsk {
                choice: None,
                reply: String::new(),
            }),
            None
        );

        let cwd = Path::new("/tmp/project-docs");
        assert_eq!(
            choose_onboarding_source(
                &MockAsk {
                    choice: Some(0),
                    reply: String::new(),
                },
                cwd,
                3
            )
            .unwrap()
            .as_deref(),
            Some("/tmp/project-docs")
        );
        assert_eq!(
            choose_onboarding_source(
                &MockAsk {
                    choice: Some(1),
                    reply: "'/tmp/My Guide.pdf'".to_string(),
                },
                cwd,
                3
            )
            .unwrap()
            .as_deref(),
            Some("/tmp/My Guide.pdf")
        );
        assert_eq!(
            choose_onboarding_source(
                &MockAsk {
                    choice: Some(2),
                    reply: "https://docs.kovalentai.com".to_string(),
                },
                cwd,
                3
            )
            .unwrap()
            .as_deref(),
            Some("https://docs.kovalentai.com")
        );
        assert_eq!(
            choose_onboarding_source(
                &MockAsk {
                    choice: Some(3),
                    reply: String::new(),
                },
                cwd,
                3
            )
            .unwrap(),
            None
        );

        let qs = suggest_starter_questions("architecture.md");
        assert_eq!(qs.len(), 3);
        assert_eq!(
            choose_onboarding_question(
                &MockAsk {
                    choice: Some(1),
                    reply: String::new(),
                },
                "architecture.md"
            )
            .unwrap(),
            qs[1]
        );
        // Call banner and explicit launch_mode / cancel / runtime picker paths for full coverage.
        print_onboarding_banner();
        let err_missing_native =
            ensure_ready_target(&verbose_ctx, None, Some(LaunchMode::Native), false)
                .await
                .unwrap_err();
        assert_eq!(
            crate::exit::code_of(&err_missing_native),
            Code::Precondition
        );

        let err_cancelled = ensure_ready_target_with(
            &verbose_ctx,
            None,
            None,
            true,
            &MockAsk {
                choice: None,
                reply: String::new(),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(crate::exit::code_of(&err_cancelled), Code::Usage);

        for choice_idx in [0usize, 1, 2] {
            let err = ensure_ready_target_with(
                &verbose_ctx,
                None,
                None,
                true,
                &MockAsk {
                    choice: Some(choice_idx),
                    reply: String::new(),
                },
            )
            .await
            .unwrap_err();
            assert_eq!(crate::exit::code_of(&err), Code::Precondition);
        }

        assert_eq!(
            choose_onboarding_source(
                &MockAsk {
                    choice: None,
                    reply: String::new(),
                },
                cwd,
                0
            )
            .unwrap(),
            None
        );
        assert_eq!(
            choose_onboarding_question(
                &MockAsk {
                    choice: Some(3),
                    reply: "   ".to_string(),
                },
                "architecture.md"
            )
            .unwrap(),
            qs[0]
        );
        assert_eq!(
            choose_onboarding_question(
                &MockAsk {
                    choice: None,
                    reply: String::new(),
                },
                "architecture.md"
            )
            .unwrap(),
            qs[0]
        );

        // Step 2/4 model picker: discovered server, Ollama pull, Ollama install, mock fallback.
        let profile = HardwareProfile {
            backend: "metal".into(),
            detail: "Apple silicon".into(),
            total_bytes: 36 * (1u64 << 30),
            usable_bytes: 23 * (1u64 << 30),
        };
        let rec = hardware::recommend_model(profile.usable_bytes, &profile.backend);
        let found = vec![FoundServer {
            url: "http://localhost:11434".into(),
            label: "Ollama".into(),
            models: vec![crate::model_server::ModelInfo {
                id: "qwen2.5:14b".into(),
                size_bytes: Some(9 * (1u64 << 30)),
                local: true,
            }],
        }];
        assert_eq!(
            choose_onboarding_model(
                &MockAsk {
                    choice: Some(0),
                    reply: String::new(),
                },
                &profile,
                rec,
                &found,
                true,
            ),
            OnboardingModelChoice::UseExisting {
                url: "http://localhost:11434".into(),
                model: "qwen2.5:14b".into(),
            }
        );
        assert_eq!(
            choose_onboarding_model(
                &MockAsk {
                    choice: Some(1),
                    reply: String::new(),
                },
                &profile,
                rec,
                &found,
                true,
            ),
            OnboardingModelChoice::PullWithOllama {
                tag: "qwen2.5:14b".into(),
            }
        );
        assert_eq!(
            choose_onboarding_model(
                &MockAsk {
                    choice: Some(0),
                    reply: String::new(),
                },
                &profile,
                rec,
                &[],
                false,
            ),
            OnboardingModelChoice::InstallOllamaAndPull {
                tag: "qwen2.5:14b".into(),
            }
        );
        assert_eq!(
            choose_onboarding_model(
                &MockAsk {
                    choice: None,
                    reply: String::new(),
                },
                &profile,
                rec,
                &[],
                false,
            ),
            OnboardingModelChoice::KeepMock
        );

        // Non-interactive without --auto-model is a clean no-op.
        ensure_onboarding_model(&verbose_ctx, false, true, false)
            .await
            .unwrap();

        // Interactive with an already-configured model_url returns Ok immediately.
        let mut node = crate::local::load().unwrap_or(crate::local::LocalNode {
            port: 8080,
            instance_id: "inst-m".into(),
            image: "native".into(),
            engine: crate::local::LocalEngine::Native,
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
        });
        node.model_url = Some("http://127.0.0.1:11434".into());
        node.model = Some("qwen2.5:14b".into());
        let mut local_path = crate::config::get_config_path();
        local_path.pop();
        local_path.push("local.json");
        crate::fs_util::write_private(
            &local_path,
            serde_json::to_string_pretty(&node).unwrap().as_bytes(),
        )
        .unwrap();
        ensure_onboarding_model(&verbose_ctx, false, true, true)
            .await
            .unwrap();

        // auto_model=true against a running mock model server configures cleanly (or fails cleanly when offline).
        let model_api = crate::testing::fake_api(vec![(
            "GET /v1/models",
            200,
            serde_json::json!({"data": [{"id": "qwen2.5:14b"}]}),
        )])
        .await;
        node.model_url = Some(model_api.url);
        node.model = None;
        crate::fs_util::write_private(
            &local_path,
            serde_json::to_string_pretty(&node).unwrap().as_bytes(),
        )
        .unwrap();
        let auto_err = ensure_onboarding_model(&verbose_ctx, true, true, false)
            .await
            .unwrap_err();
        assert_eq!(crate::exit::code_of(&auto_err), Code::Precondition);
    }
}
