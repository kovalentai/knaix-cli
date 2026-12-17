use super::*;
use crate::hardware::{self, HardwareProfile, RecommendedModel};
use std::io::IsTerminal;

const OLLAMA_DEFAULT_URL: &str = "http://127.0.0.1:11434";

/// Options for hardware-aware unattended model setup (`knaix local setup --auto`
/// and `knaix start --auto-model`).
#[derive(Clone, Debug, Default)]
pub struct AutoSetupOptions {
    pub yes: bool,
    pub no_pull: bool,
    pub dry_run: bool,
    pub model: Option<String>,
    pub json: bool,
    /// When false, updates `local.json` and skips restarting/starting the local node
    /// (useful when called before an explicit `local::up`).
    pub apply_node: bool,
}

/// Planned action computed deterministically from hardware + discovered servers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoAction {
    /// Connect directly to an already-running server that hosts a fitting model.
    ConnectExisting,
    /// Pull the recommended model on an already-running Ollama instance and connect.
    PullOnRunningOllama,
    /// Start `ollama serve`, pull the recommended model, and connect.
    StartOllamaAndPull,
    /// No server is running and Ollama is unavailable (or `--no-pull` blocked pulling).
    NeedsInstall,
}

/// Machine-readable plan returned by `plan_auto_setup` and emitted under `-o json`.
#[derive(Clone, Debug, Serialize)]
pub struct AutoSetupPlan {
    pub hardware: HardwareProfile,
    pub recommended: RecommendedModel,
    pub target_model: String,
    pub action: AutoAction,
    pub server_url: Option<String>,
    pub server_label: Option<String>,
    pub install_hint: String,
    pub reason: String,
}

/// Non-blocking PATH check for a companion CLI binary (e.g. `ollama`, `brew`).
pub fn binary_on_path(name: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return true;
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{name}.exe"));
            if exe.is_file() {
                return true;
            }
        }
    }
    false
}

pub fn ollama_on_path() -> bool {
    binary_on_path("ollama")
}

pub fn brew_on_path() -> bool {
    cfg!(target_os = "macos") && binary_on_path("brew")
}

/// Compute the deterministic auto-configuration plan from probed hardware and
/// discovered servers. Pure function so CI tests every branch without spawning
/// Ollama or touching disk.
pub fn plan_auto_setup(
    profile: &HardwareProfile,
    found: &[crate::model_server::FoundServer],
    ollama_installed: bool,
    opts: &AutoSetupOptions,
) -> AutoSetupPlan {
    let recommended = *hardware::recommend_model(profile.usable_bytes, &profile.backend);
    let target_model = opts
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(recommended.ollama_tag)
        .to_string();
    let install_hint = hardware::ollama_install_command(std::env::consts::OS).to_string();

    // 1. Prefer an already-running server that already has a fitting local model.
    for server in found {
        if let Some(chosen) =
            hardware::select_best_installed(&server.models, profile.usable_bytes, &target_model)
        {
            // When the caller explicitly pinned --model, only reuse an existing
            // server if it actually hosts that model; otherwise fall through to pull it.
            let pinned_mismatch = opts.model.is_some()
                && !chosen.eq_ignore_ascii_case(&target_model)
                && !chosen.eq_ignore_ascii_case(&format!("{target_model}:latest"));
            if !pinned_mismatch {
                return AutoSetupPlan {
                    hardware: profile.clone(),
                    recommended,
                    target_model: chosen.clone(),
                    action: AutoAction::ConnectExisting,
                    server_url: Some(server.url.clone()),
                    server_label: Some(server.label.clone()),
                    install_hint,
                    reason: format!(
                        "Reusing {} on {} (fits {} usable memory)",
                        chosen,
                        server.label,
                        hardware::human_size(profile.usable_bytes)
                    ),
                };
            }
        }
    }

    // 2. If Ollama is already answering, pull the recommended model onto it.
    if let Some(ollama) = found.iter().find(|s| s.label == "Ollama") {
        if opts.no_pull {
            return AutoSetupPlan {
                hardware: profile.clone(),
                recommended,
                target_model: target_model.clone(),
                action: AutoAction::NeedsInstall,
                server_url: Some(ollama.url.clone()),
                server_label: Some(ollama.label.clone()),
                install_hint: format!("ollama pull {}", target_model),
                reason: "Ollama is running with no fitting model and --no-pull was set".to_string(),
            };
        }
        return AutoSetupPlan {
            hardware: profile.clone(),
            recommended,
            target_model: target_model.clone(),
            action: AutoAction::PullOnRunningOllama,
            server_url: Some(ollama.url.clone()),
            server_label: Some("Ollama".to_string()),
            install_hint,
            reason: format!(
                "Pulling {} (~{:.1} GiB) on running Ollama for {}",
                target_model,
                recommended.weights_gib,
                profile.summary()
            ),
        };
    }

    // 3. If Ollama is installed on PATH but not yet started, start it and pull.
    if ollama_installed && !opts.no_pull {
        return AutoSetupPlan {
            hardware: profile.clone(),
            recommended,
            target_model: target_model.clone(),
            action: AutoAction::StartOllamaAndPull,
            server_url: Some(OLLAMA_DEFAULT_URL.to_string()),
            server_label: Some("Ollama".to_string()),
            install_hint,
            reason: format!(
                "Starting Ollama and pulling {} (~{:.1} GiB) for {}",
                target_model,
                recommended.weights_gib,
                profile.summary()
            ),
        };
    }

    // 4. Fail closed: no running model server and cannot pull automatically.
    AutoSetupPlan {
        hardware: profile.clone(),
        recommended,
        target_model,
        action: AutoAction::NeedsInstall,
        server_url: None,
        server_label: None,
        install_hint: install_hint.clone(),
        reason: if opts.no_pull {
            "No running model server with a fitting local model found (--no-pull set)".to_string()
        } else {
            format!(
                "No local model server is running and 'ollama' was not found on PATH. Install with: {install_hint}"
            )
        },
    }
}

async fn tags_ok(client: &reqwest::Client, url: &str) -> bool {
    matches!(client.get(url).send().await, Ok(r) if r.status().is_success())
}

/// Start `ollama serve` in the background if it is not already listening on `base_url`,
/// then wait up to `timeout` for `/api/tags` to respond.
async fn ensure_ollama_running_at(base_url: &str, timeout: Duration) -> Result<()> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()?;
    let tags_url = format!("{base_url}/api/tags");
    if tags_ok(&client, &tags_url).await {
        return Ok(());
    }

    let mut cmd = Command::new("ollama");
    cmd.arg("serve")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.spawn()
        .context("Could not start 'ollama serve'. Is Ollama installed on PATH?")?;

    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if tags_ok(&client, &tags_url).await {
            return Ok(());
        }
    }
    Err(anyhow!(
        "Timed out waiting for 'ollama serve' on {base_url}. Start it manually and retry."
    ))
    .coded(Code::Unavailable)
}

/// Run a companion command (`ollama pull <tag>` or `brew install ollama`) streaming to stdout.
pub fn run_companion(program: &str, args: &[&str]) -> Result<()> {
    let status = Command::new(program)
        .args(args)
        .status()
        .with_context(|| format!("Could not run '{program} {}'", args.join(" ")))?;
    if !status.success() {
        let code = match status.code() {
            Some(c) => c.to_string(),
            None => "signal".to_string(),
        };
        return Err(anyhow!(
            "'{program} {}' exited with status {code}",
            args.join(" "),
        ));
    }
    Ok(())
}

/// Ensure Ollama is serving and pull `tag`, returning `(OLLAMA_DEFAULT_URL, tag)`.
pub async fn ensure_ollama_and_pull(tag: &str, quiet: bool) -> Result<(String, String)> {
    if !quiet {
        println!(
            "{} Starting Ollama and downloading {}...",
            "Info:".blue(),
            tag.cyan()
        );
    }
    ensure_ollama_running_at(OLLAMA_DEFAULT_URL, Duration::from_secs(10)).await?;
    run_companion("ollama", &["pull", tag])?;
    Ok((OLLAMA_DEFAULT_URL.to_string(), tag.to_string()))
}

/// Switch `default_node_id` in `~/.knaix/config.json` to `"local"` so follow-up
/// commands (`knaix chat`, `repl`, `search`, `upload`) talk to the local node
/// immediately without needing `-n local` or a separate `knaix use local`.
///
/// Returns the previous non-local default node ID (if any) so callers can print
/// a one-line switch-back hint.
pub fn set_local_as_default(quiet: bool) -> Result<Option<String>> {
    let mut cfg = crate::config::load_stored_config();
    if cfg.default_node_id.as_deref() == Some(LOCAL_NODE_ID) {
        return Ok(None);
    }
    let previous = cfg.default_node_id.replace(LOCAL_NODE_ID.to_string());
    crate::config::save_config(&cfg)?;
    if !quiet {
        match &previous {
            Some(old) => println!(
                "{} Default node set to {} (was {}; switch back anytime with {}).",
                "✓".green(),
                LOCAL_NODE_ID.cyan(),
                old.dimmed(),
                crate::brand::cmd(&format!("use {old}"))
            ),
            None => println!(
                "{} Default node set to {} (knaix chat, repl, and upload now target it automatically).",
                "✓".green(),
                LOCAL_NODE_ID.cyan()
            ),
        }
    }
    Ok(previous)
}

/// Persist `(model_url, model)` onto local state and restart/start the local node.
pub async fn connect_model_and_restart(url: String, model: String) -> Result<()> {
    let node = remember_choice(load(), Some(url), Some(model))?;
    apply_node_choice(&node).await
}

/// Restart or start the local node with the saved choice without interactive prompts.
pub async fn apply_node_choice(node: &LocalNode) -> Result<()> {
    apply_node_choice_with_quiet(node, false).await
}

pub async fn apply_node_choice_with_quiet(node: &LocalNode, quiet: bool) -> Result<()> {
    let container_rt = node
        .container_runtime
        .unwrap_or_else(active_container_runtime);
    let running = match node.engine {
        LocalEngine::Native => native::is_native_running(node),
        LocalEngine::Container => container_state_with(container_rt).as_deref() == Some("running"),
    };
    if running {
        match node.engine {
            LocalEngine::Native => {
                if let Some(pid) = node.pid {
                    native::stop_native_pid(pid);
                }
            }
            LocalEngine::Container => {
                runtime_cmd(container_rt, &["rm", "-f", CONTAINER])
                    .context("Could not stop the node")?;
            }
        }
    }
    let mode = match node.engine {
        LocalEngine::Native => LaunchMode::Native,
        LocalEngine::Container => LaunchMode::Container(ContainerChoice::Runtime(container_rt)),
    };
    up_with_options(
        None,
        node.model_url.clone(),
        node.model.clone(),
        node.model_url.is_none(),
        None,
        false,
        mode,
        false,
        quiet,
    )
    .await
}

/// Run hardware-aware unattended model configuration (`knaix local setup --auto`
/// or `knaix start --auto-model`). Designed for AWS EC2 user-data scripts, CI,
/// and one-shot terminal setup.
pub async fn auto_setup(opts: AutoSetupOptions) -> Result<Option<(String, String)>> {
    let saved = load();
    let profile = HardwareProfile::detect();
    let found =
        crate::model_server::discover(saved.as_ref().and_then(|n| n.model_url.clone())).await;
    let plan = plan_auto_setup(&profile, &found, ollama_on_path(), &opts);

    if opts.dry_run {
        if opts.json {
            println!("{}", serde_json::to_string_pretty(&plan)?);
        } else {
            println!("{} {}", "Hardware:".bold(), plan.hardware.summary());
            println!(
                "{} {} ({:.1} GiB) - {}",
                "Recommended:".bold(),
                plan.recommended.ollama_tag.cyan(),
                plan.recommended.weights_gib,
                plan.recommended.reason
            );
            let action_label = match plan.action {
                AutoAction::ConnectExisting => "Connect to running model server",
                AutoAction::PullOnRunningOllama => "Pull model on running Ollama",
                AutoAction::StartOllamaAndPull => "Start Ollama and pull model",
                AutoAction::NeedsInstall => "Model server or model install required",
            };
            println!("{} {}", "Planned action:".bold(), action_label);
            println!("  {}", plan.reason);
        }
        return Ok(None);
    }

    if !opts.json {
        println!("{} {}", "Hardware:".bold(), plan.hardware.summary());
        println!(
            "{} {} (~{:.1} GiB) - {}",
            "Recommended:".bold(),
            plan.recommended.ollama_tag.cyan(),
            plan.recommended.weights_gib,
            plan.recommended.reason
        );
    }

    let (url, model) = match plan.action {
        AutoAction::ConnectExisting => (
            plan.server_url
                .as_deref()
                .unwrap_or(OLLAMA_DEFAULT_URL)
                .to_string(),
            plan.target_model.clone(),
        ),
        AutoAction::PullOnRunningOllama => {
            if !opts.yes && !opts.json && std::io::stdin().is_terminal() {
                let term = Terminal;
                if !term.confirm(
                    &format!(
                        "Download {} (~{:.1} GiB) via Ollama now?",
                        plan.target_model, plan.recommended.weights_gib
                    ),
                    true,
                ) {
                    return Err(anyhow!("Auto-setup cancelled.")).coded(Code::Usage);
                }
            }
            if !opts.json {
                println!(
                    "{} Pulling {} on running Ollama...",
                    "Info:".blue(),
                    plan.target_model.cyan()
                );
            }
            run_companion("ollama", &["pull", &plan.target_model])?;
            (
                plan.server_url
                    .as_deref()
                    .unwrap_or(OLLAMA_DEFAULT_URL)
                    .to_string(),
                plan.target_model.clone(),
            )
        }
        AutoAction::StartOllamaAndPull => {
            if !opts.yes && !opts.json && std::io::stdin().is_terminal() {
                let term = Terminal;
                if !term.confirm(
                    &format!(
                        "Start Ollama and download {} (~{:.1} GiB) now?",
                        plan.target_model, plan.recommended.weights_gib
                    ),
                    true,
                ) {
                    return Err(anyhow!("Auto-setup cancelled.")).coded(Code::Usage);
                }
            }
            ensure_ollama_and_pull(&plan.target_model, opts.json).await?
        }
        AutoAction::NeedsInstall => {
            if opts.json {
                println!("{}", serde_json::to_string_pretty(&plan)?);
            }
            return Err(anyhow!("{}", plan.reason)).coded(Code::Precondition);
        }
    };

    let node = remember_choice(saved, Some(url.clone()), Some(model.clone()))?;
    if opts.apply_node {
        apply_node_choice_with_quiet(&node, opts.json).await?;
        let _ = set_local_as_default(opts.json);
    }

    if opts.json {
        let out = serde_json::json!({
            "hardware": plan.hardware,
            "recommended": plan.recommended,
            "action": plan.action,
            "server_url": url,
            "model": model,
            "applied": opts.apply_node,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        println!(
            "{} Configured {} at {} automatically.",
            "✓".green(),
            model.cyan(),
            url.cyan()
        );
    }

    Ok(Some((url, model)))
}

/// `knaix local setup` -- choose what answers, by looking rather than asking.
///
/// Probes the ports the common stacks listen on, lists the models the chosen
/// server actually hosts, and remembers the pick. Pass `--auto` for unattended
/// hardware-aware setup in shell scripts or AWS EC2 user-data.
pub async fn setup(auto: bool, opts: AutoSetupOptions) -> Result<()> {
    if auto || opts.dry_run {
        auto_setup(AutoSetupOptions {
            apply_node: true,
            ..opts
        })
        .await?;
        return Ok(());
    }

    use std::io::IsTerminal;

    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        return Err(anyhow!(
            "Setup is interactive. In a script, pass --model-url and --model to 'knaix local up' \
             instead, or run 'knaix local setup --auto --yes'."
        ));
    }

    let saved = load();
    let profile = HardwareProfile::detect();
    let rec = hardware::recommend_model(profile.usable_bytes, &profile.backend);
    println!("{} {}", "Hardware:".bold(), profile.summary());
    println!(
        "{} {} (~{:.1} GiB) - {}",
        "Recommended:".bold(),
        rec.ollama_tag.cyan(),
        rec.weights_gib,
        rec.reason
    );
    println!(
        "{} Looking for model servers on this machine...",
        "Info:".blue()
    );
    let found =
        crate::model_server::discover(saved.as_ref().and_then(|n| n.model_url.clone())).await;
    choose(&Terminal, saved, found).await
}

/// The rest of `setup`: offer what `found` holds and what else can answer,
/// remember the choice, and get the node running it.
pub(super) async fn choose(
    ask: &dyn Ask,
    saved: Option<LocalNode>,
    found: Vec<crate::model_server::FoundServer>,
) -> Result<()> {
    if found.is_empty() {
        println!(
            "  None answering on the usual ports: Ollama (11434), LM Studio (1234), vLLM (8000), llama-server (8081)."
        );
    }

    let mut items: Vec<String> = found
        .iter()
        .map(|s| {
            let count = match s.models.len() {
                0 => "no models pulled".to_string(),
                1 => "1 model".to_string(),
                n => format!("{} models", n),
            };
            format!("{} at {} ({})", s.label, s.url, count)
        })
        .collect();
    let manual_idx = items.len();
    items.push("A server somewhere else...".to_string());
    let mock_idx = items.len();
    items.push("No model: the deterministic mock (retrieval and citations stay real)".to_string());

    // Land the cursor on what is already chosen, so Enter changes nothing.
    let default = saved
        .as_ref()
        .and_then(|n| n.model_url.as_deref())
        .and_then(|u| {
            found
                .iter()
                .position(|s| crate::model_server::same_endpoint(&s.url, u))
        })
        .unwrap_or(0);

    let Some(pick) = ask.pick("What should answer?", &items, default, false) else {
        println!("{} Nothing changed.", "Info:".blue());
        return Ok(());
    };

    if pick == mock_idx {
        let node = remember_choice(saved, None, None)?;
        println!(
            "\n{} The deterministic mock answers. Retrieval and citations stay real.",
            "✓".green()
        );
        return offer_start_or_restart(ask, &node).await;
    }

    // Set where the server is known not to be running: the choice was already
    // confirmed once on that basis, and asking a model there to answer can only
    // fail for the reason already accepted.
    let mut server_absent = false;
    let (url, models) = if pick == manual_idx {
        let raw = ask.text(
            "Server URL (the base, e.g. http://192.168.1.50:11434)",
            false,
        )?;
        let url = raw.trim().trim_end_matches('/').to_string();
        let label = crate::model_server::label_for(&url);
        match crate::model_server::probe(&url, label, std::time::Duration::from_secs(2)).await {
            Some(s) => (s.url, s.models),
            None => {
                // Maybe it is not running yet; refusing to save would make
                // setup unusable for a server someone is about to start.
                let keep = ask.confirm("Nothing answered there. Remember it anyway?", false);
                if !keep {
                    println!("{} Nothing changed.", "Info:".blue());
                    return Ok(());
                }
                server_absent = true;
                (url, Vec::new())
            }
        }
    } else {
        let s = &found[pick];
        (s.url.clone(), s.models.clone())
    };

    // A server can list a model it cannot run from here. Offering one is how a
    // first run ends with every question failing, so they are named and set
    // aside rather than mixed into the choices.
    let (models, hosted): (Vec<_>, Vec<_>) = models.into_iter().partition(|m| m.local);
    if !hosted.is_empty() {
        println!(
            "{} Not offered, hosted elsewhere rather than pulled here: {}.",
            "Info:".blue(),
            hosted
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    let total_memory = crate::hardware::total_memory();
    let models = order_by_fit(models, total_memory);

    let model = match models.len() {
        0 => {
            let name = ask.text(
                "Model to request (Enter for none; llama-server ignores the name)",
                true,
            )?;
            let name = name.trim().to_string();
            if name.is_empty() {
                None
            } else {
                Some(name)
            }
        }
        1 => {
            println!(
                "{} One model to run: {}.",
                "Info:".blue(),
                describe_model(&models[0], total_memory).cyan()
            );
            Some(models[0].id.clone())
        }
        _ => {
            let current = saved
                .as_ref()
                .and_then(|n| n.model.as_deref())
                .and_then(|m| models.iter().position(|x| x.id == m))
                .unwrap_or(0);
            let items: Vec<String> = models
                .iter()
                .map(|m| describe_model(m, total_memory))
                .collect();
            let Some(i) = ask.pick("Which model?", &items, current, true) else {
                println!("{} Nothing changed.", "Info:".blue());
                return Ok(());
            };
            Some(models[i].id.clone())
        }
    };

    // Picking one anyway is allowed -- it is their machine -- but it should not
    // be a surprise later, when the only symptom is an answer that never
    // arrives.
    if let Some(chosen) = model
        .as_deref()
        .and_then(|id| models.iter().find(|m| m.id == id))
    {
        let fit = crate::hardware::fit(chosen.size_bytes, total_memory);
        if fit.is_discouraged() {
            println!(
                "\n{} {} is {}, and this machine has {}. It will swap to disk, and\n  answers will be slow or will not arrive. A smaller model will serve better.",
                "Warning:".yellow(),
                chosen.id.cyan(),
                crate::hardware::human_size(chosen.size_bytes.unwrap_or(0)),
                crate::hardware::human_size(total_memory)
            );
        }
    }

    // Ask for one token before saving. A model that cannot answer is worth
    // finding here, where there is still a picker to go back to, rather than
    // at the first question.
    let verdict = if server_absent {
        crate::model_server::GenerationCheck::Works
    } else {
        println!("{} Checking that it answers...", "Info:".blue());
        crate::model_server::check_generation(
            &url,
            model.as_deref(),
            std::time::Duration::from_secs(20),
        )
        .await
    };
    if let crate::model_server::GenerationCheck::Failed(why) = verdict {
        println!("\n{} That model did not answer: {}", "✗".red(), why);
        if !ask.confirm("Remember it anyway?", false) {
            println!(
                "{} Nothing changed. Run setup again to pick another.",
                "Info:".blue()
            );
            return Ok(());
        }
    }

    let node = remember_choice(saved, Some(url.clone()), model.clone())?;
    match &model {
        Some(m) => println!(
            "\n{} {} at {} will answer.",
            "✓".green(),
            m.cyan(),
            url.cyan()
        ),
        None => println!("\n{} The model at {} will answer.", "✓".green(), url.cyan()),
    }
    offer_start_or_restart(ask, &node).await
}

/// How long the node may spend on one answer, in milliseconds, or None to let
/// the node keep its own default.
pub(super) fn generation_timeout_ms(
    model_url: Option<&str>,
    explicit_secs: Option<u64>,
) -> Option<u64> {
    // The mock answers instantly and has nothing to wait for; a served model is
    // the only case where the node's own minute is too short to reach the first
    // word of a reasoning model's answer.
    let secs = match (model_url, explicit_secs) {
        (_, Some(secs)) => secs,
        (Some(_), None) => DEFAULT_GENERATION_TIMEOUT_SECS,
        (None, None) => return None,
    };
    Some(secs.saturating_mul(1000))
}

/// Models with the ones this machine runs well first, and the ones it cannot
/// hold last. Order within a band is left as the server gave it, which for
/// Ollama is most recently pulled first.
pub(super) fn order_by_fit(
    models: Vec<crate::model_server::ModelInfo>,
    total_memory: u64,
) -> Vec<crate::model_server::ModelInfo> {
    use crate::hardware::Fit;
    let rank =
        |m: &crate::model_server::ModelInfo| match crate::hardware::fit(m.size_bytes, total_memory)
        {
            Fit::Comfortable => 0,
            // An unmeasured model is not demoted: nothing is known about it, and
            // most servers report no size at all.
            Fit::Unknown => 1,
            Fit::Tight => 2,
            Fit::TooLarge => 3,
        };
    let mut models = models;
    models.sort_by_key(rank);
    models
}

/// One line in the picker: the name, how big it is, and whether it fits.
pub(super) fn describe_model(model: &crate::model_server::ModelInfo, total_memory: u64) -> String {
    let fit = crate::hardware::fit(model.size_bytes, total_memory);
    match (model.size_bytes, fit.note()) {
        (Some(bytes), note) if !note.is_empty() => {
            format!(
                "{}  ({}, {})",
                model.id,
                crate::hardware::human_size(bytes),
                note
            )
        }
        (Some(bytes), _) => format!("{}  ({})", model.id, crate::hardware::human_size(bytes)),
        (None, _) => model.id.clone(),
    }
}

/// Record the choice, creating state if the node has never been started.
pub(super) fn remember_choice(
    saved: Option<LocalNode>,
    model_url: Option<String>,
    model: Option<String>,
) -> Result<LocalNode> {
    let mut node = saved.unwrap_or_else(|| LocalNode {
        port: DEFAULT_PORT,
        instance_id: new_instance_id(),
        image: image(),
        engine: LocalEngine::Native,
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
    node.model_url = model_url;
    node.model = model;
    save(&node)?;
    Ok(node)
}

/// Get the node running the choice just made. A running node is restarted (the
/// choice only takes effect at startup, and a node still answering with the old
/// one looks broken); a stopped or never-started node is offered a start, so
/// `knaix local setup` can stand the whole thing up in one command.
pub(super) async fn offer_start_or_restart(ask: &dyn Ask, node: &LocalNode) -> Result<()> {
    let container_rt = node
        .container_runtime
        .unwrap_or_else(active_container_runtime);
    let running = match node.engine {
        LocalEngine::Native => native::is_native_running(node),
        LocalEngine::Container => container_state_with(container_rt).as_deref() == Some("running"),
    };
    let prompt = if running {
        "The node is running with the previous choice. Restart it now?"
    } else {
        "Start the local node now?"
    };
    if !ask.confirm(prompt, true) {
        if running {
            println!(
                "  It keeps answering with the previous choice until {}.",
                crate::brand::cmd("local up")
            );
        } else {
            println!("  Start it with {}.", crate::brand::cmd("local up"));
        }
        return Ok(());
    }
    // A running node holds the name and port; free them first. up() starts a
    // stopped or absent one on its own.
    if running {
        match node.engine {
            LocalEngine::Native => {
                if let Some(pid) = node.pid {
                    native::stop_native_pid(pid);
                }
            }
            LocalEngine::Container => {
                runtime_cmd(container_rt, &["rm", "-f", CONTAINER])
                    .context("Could not stop the node")?;
            }
        }
    }
    // The choice is passed explicitly, not left to memory: it silences the
    // "from last time" line, and mock=true when the mock was just chosen
    // silences the hint that suggests undoing what the user did.
    let mode = match node.engine {
        LocalEngine::Native => LaunchMode::Native,
        LocalEngine::Container => LaunchMode::Container(ContainerChoice::Runtime(container_rt)),
    };
    up(
        None,
        node.model_url.clone(),
        node.model.clone(),
        node.model_url.is_none(),
        // Left to memory: setup chooses a model, not how long to wait for it.
        None,
        false,
        mode,
    )
    .await?;

    offer_local_as_default(ask);
    Ok(())
}

/// Whether setup should offer the default, and the node it would replace.
///
/// `None` when there is nothing to ask: no default at all, because `up` has
/// already granted it; or `local` already, because there is nothing to change.
/// Setup has already refused to run without a terminal, so there is always
/// someone to ask.
pub(super) fn should_offer_default(current: Option<&str>) -> Option<String> {
    match current {
        None => None,
        Some(id) if id == LOCAL_NODE_ID => None,
        Some(other) => Some(other.to_string()),
    }
}

/// Offer to hand the default to `local`, at the end of setup only.
///
/// `up` deliberately never takes a default the user chose, because starting a
/// node is not a statement about which one you address. Setup is: somebody who
/// has just picked a server and a model is onboarding onto this node, and
/// ending that with "pass -n local to everything from now on" is the wrong
/// answer to what they came to do. So it asks, once, rather than either
/// stealing the default or leaving them with a flag they have to remember.
pub(super) fn offer_local_as_default(ask: &dyn Ask) {
    let cfg = crate::config::load_stored_config();
    let Some(current) = should_offer_default(cfg.default_node_id.as_deref()) else {
        return;
    };

    if !ask.confirm(
        &format!("Make local your default node instead of {current}?"),
        false,
    ) {
        return;
    }

    let mut cfg = crate::config::load_stored_config();
    cfg.default_node_id = Some(LOCAL_NODE_ID.to_string());
    match crate::config::save_config(&cfg) {
        Ok(()) => println!(
            "  {} local is your default node. {} needs no {}.",
            "✓".green(),
            "knaix chat".cyan(),
            "-n local".cyan()
        ),
        // The node is up either way, so this costs the shorthand and nothing else.
        Err(e) => println!("  {} Could not save the default: {e}", "Note:".blue()),
    }
}

#[cfg(test)]
mod auto_tests {
    use super::*;
    use crate::model_server::{FoundServer, ModelInfo};

    const GB: u64 = 1 << 30;

    fn ec2_g5_profile() -> HardwareProfile {
        HardwareProfile {
            backend: "cuda".into(),
            detail: "NVIDIA A10G".into(),
            total_bytes: 24 * GB,
            usable_bytes: 21 * GB,
        }
    }

    #[test]
    fn plans_connect_existing_when_running_server_hosts_fitting_model() {
        let profile = ec2_g5_profile();
        let found = vec![FoundServer {
            url: "http://localhost:11434".into(),
            label: "Ollama".into(),
            models: vec![ModelInfo {
                id: "qwen2.5:14b".into(),
                size_bytes: Some(9 * GB),
                local: true,
            }],
        }];
        let plan = plan_auto_setup(&profile, &found, true, &AutoSetupOptions::default());
        assert_eq!(plan.action, AutoAction::ConnectExisting);
        assert_eq!(plan.target_model, "qwen2.5:14b");
        assert_eq!(plan.server_url.as_deref(), Some("http://localhost:11434"));
    }

    #[test]
    fn plans_pull_on_running_ollama_when_model_is_missing_or_pinned_override() {
        let profile = ec2_g5_profile();
        let found = vec![FoundServer {
            url: "http://localhost:11434".into(),
            label: "Ollama".into(),
            models: vec![],
        }];
        let plan = plan_auto_setup(&profile, &found, true, &AutoSetupOptions::default());
        assert_eq!(plan.action, AutoAction::PullOnRunningOllama);
        assert_eq!(plan.target_model, "qwen2.5:14b");

        // Respects --no-pull by failing closed with NeedsInstall.
        let no_pull = AutoSetupOptions {
            no_pull: true,
            ..Default::default()
        };
        let blocked = plan_auto_setup(&profile, &found, true, &no_pull);
        assert_eq!(blocked.action, AutoAction::NeedsInstall);

        // Respects explicit --model override when existing server has a different model.
        let found_other = vec![FoundServer {
            url: "http://localhost:11434".into(),
            label: "Ollama".into(),
            models: vec![ModelInfo {
                id: "llama3.2:3b".into(),
                size_bytes: Some(2 * GB),
                local: true,
            }],
        }];
        let pinned = AutoSetupOptions {
            model: Some("qwen2.5:7b".into()),
            ..Default::default()
        };
        let override_plan = plan_auto_setup(&profile, &found_other, true, &pinned);
        assert_eq!(override_plan.action, AutoAction::PullOnRunningOllama);
        assert_eq!(override_plan.target_model, "qwen2.5:7b");
    }

    #[test]
    fn plans_start_ollama_or_needs_install_when_no_server_answers() {
        let profile = ec2_g5_profile();
        let start_plan = plan_auto_setup(&profile, &[], true, &AutoSetupOptions::default());
        assert_eq!(start_plan.action, AutoAction::StartOllamaAndPull);
        assert_eq!(start_plan.target_model, "qwen2.5:14b");

        let missing_plan = plan_auto_setup(&profile, &[], false, &AutoSetupOptions::default());
        assert_eq!(missing_plan.action, AutoAction::NeedsInstall);
        assert!(missing_plan.reason.contains("ollama"));

        let no_pull_plan = plan_auto_setup(
            &profile,
            &[],
            true,
            &AutoSetupOptions {
                no_pull: true,
                ..Default::default()
            },
        );
        assert_eq!(no_pull_plan.action, AutoAction::NeedsInstall);
    }

    #[tokio::test]
    async fn auto_setup_dry_run_and_companion_helpers() {
        let _home = crate::config::ScratchHome::new();
        // Text dry-run + JSON dry-run both succeed without writing local.json.
        assert!(auto_setup(AutoSetupOptions {
            yes: true,
            no_pull: true,
            dry_run: true,
            model: None,
            json: false,
            apply_node: false,
        })
        .await
        .unwrap()
        .is_none());

        assert!(auto_setup(AutoSetupOptions {
            yes: true,
            no_pull: true,
            dry_run: true,
            model: None,
            json: true,
            apply_node: false,
        })
        .await
        .unwrap()
        .is_none());
        assert!(load().is_none());

        // Non-dry-run with no_pull and an unhosted pinned model fails closed with Precondition (7)
        // even when a developer machine already has Ollama running locally.
        let err = auto_setup(AutoSetupOptions {
            yes: true,
            no_pull: true,
            dry_run: false,
            model: Some("knaix-nonexistent-test-model:999b".into()),
            json: true,
            apply_node: false,
        })
        .await
        .unwrap_err();
        assert_eq!(crate::exit::code_of(&err), Code::Precondition);

        // PATH lookup + run_companion success/failure + ensure_ollama_running_at against mock server.
        assert!(!binary_on_path("knaix-definitely-absent-binary-xyz"));
        let _ = ollama_on_path();
        let _ = brew_on_path();
        #[cfg(unix)]
        {
            run_companion("true", &[]).unwrap();
            assert!(run_companion("false", &[]).is_err());
        }
        assert!(run_companion("knaix-definitely-absent-binary-xyz", &[]).is_err());

        let api = crate::testing::fake_api(vec![(
            "GET /api/tags",
            200,
            serde_json::json!({"models": []}),
        )])
        .await;
        ensure_ollama_running_at(&api.url, Duration::from_secs(1))
            .await
            .unwrap();

        // setup(true, dry_run=true) routes directly through auto_setup without TTY.
        setup(
            true,
            AutoSetupOptions {
                yes: true,
                no_pull: true,
                dry_run: true,
                model: None,
                json: false,
                apply_node: false,
            },
        )
        .await
        .unwrap();

        // connect_model_and_restart saves the model choice and attempts native start
        // (fails cleanly with Precondition when no runtime bundle is installed in ScratchHome).
        let err = connect_model_and_restart(api.url.clone(), "qwen2.5:14b".into())
            .await
            .unwrap_err();
        assert_eq!(crate::exit::code_of(&err), Code::Precondition);
        let saved = load().unwrap();
        assert_eq!(saved.model_url.as_deref(), Some(api.url.as_str()));
        assert_eq!(saved.model.as_deref(), Some("qwen2.5:14b"));

        // auto_setup end-to-end ConnectExisting against a mock OpenAI-compatible server.
        let model_api = crate::testing::fake_api(vec![(
            "GET /v1/models",
            200,
            serde_json::json!({"data": [{"id": "knaix-mock-local-model"}]}),
        )])
        .await;
        remember_choice(load(), Some(model_api.url.clone()), None).unwrap();
        let connected = auto_setup(AutoSetupOptions {
            yes: true,
            no_pull: true,
            dry_run: false,
            model: Some("knaix-mock-local-model".into()),
            json: true,
            apply_node: false,
        })
        .await
        .unwrap();
        assert_eq!(
            connected,
            Some((model_api.url, "knaix-mock-local-model".to_string()))
        );

        // Text-mode ConnectExisting + ensure_ollama_and_pull error path when Ollama is absent.
        let connected_text = auto_setup(AutoSetupOptions {
            yes: true,
            no_pull: true,
            dry_run: false,
            model: Some("knaix-mock-local-model".into()),
            json: false,
            apply_node: false,
        })
        .await
        .unwrap();
        assert!(connected_text.is_some());
        if !ollama_on_path() {
            assert!(ensure_ollama_and_pull("qwen2.5:14b", false).await.is_err());
        }

        // setup(false, ...) refuses non-interactive stdin cleanly.
        assert!(setup(false, AutoSetupOptions::default()).await.is_err());

        // ensure_ollama_running_at returns Unavailable on a closed port when ollama cannot start.
        let closed =
            ensure_ollama_running_at("http://127.0.0.1:9", Duration::from_millis(50)).await;
        assert!(closed.is_err());

        // set_local_as_default wires empty config, replaces a previous hosted default, and is idempotent.
        assert_eq!(set_local_as_default(false).unwrap(), None);
        assert_eq!(
            crate::config::load_stored_config()
                .default_node_id
                .as_deref(),
            Some(LOCAL_NODE_ID)
        );
        // Already local -> idempotent no-op.
        assert_eq!(set_local_as_default(false).unwrap(), None);

        let mut cfg = crate::config::load_stored_config();
        cfg.default_node_id = Some("hosted-node-123".into());
        crate::config::save_config(&cfg).unwrap();
        assert_eq!(
            set_local_as_default(false).unwrap().as_deref(),
            Some("hosted-node-123")
        );
        assert_eq!(
            crate::config::load_stored_config()
                .default_node_id
                .as_deref(),
            Some(LOCAL_NODE_ID)
        );
    }
}
