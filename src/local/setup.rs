use super::*;

/// `knaix local setup` -- choose what answers, by looking rather than asking.
///
/// Probes the ports the common stacks listen on, lists the models the chosen
/// server actually hosts, and remembers the pick. Every choice offered is one
/// that answered a request seconds ago, so the failure mode of a typed URL
/// and model name -- a 404 at the first question -- is off the table.
pub async fn setup() -> Result<()> {
    use std::io::IsTerminal;

    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        return Err(anyhow!(
            "Setup is interactive. In a script, pass --model-url and --model to 'knaix local up' instead."
        ));
    }

    let saved = load();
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
        .and_then(|u| found.iter().position(|s| s.url == u))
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
