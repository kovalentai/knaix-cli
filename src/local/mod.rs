//! `knaix local` -- run the whole stack on this machine.
//!
//! One container: the Node Runtime, holding its own PGlite store, its own
//! embedder, and its own reranker. No control plane, no account, no token. The
//! model artifacts are baked into the image, so once it is pulled the stack
//! needs no network at all.
//!
//! This is deliberately not a smaller version of the hosted product. It is the
//! same runtime a paid tenant gets, run against a store on your disk -- which
//! is what makes it worth testing against, and what makes "your data never
//! leaves the machine" checkable rather than promised.

use crate::ask::{Ask, Terminal};
use crate::exit::{Code, WithCode};
use anyhow::{anyhow, Context, Result};
use colored::*;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

mod docker;
mod relay;
mod setup;
#[cfg(test)]
mod tests;

#[cfg(test)]
use docker::image_matches;
#[cfg(all(test, unix))]
pub(crate) use docker::UseDocker;
pub use docker::{
    container_state, container_usage, docker_probe, docker_version, log_lines, summarize_within,
    Probe, PROBE_WAIT,
};
use docker::{
    docker, docker_available, docker_streaming, image_present, port_mapping,
    published_on_loopback_only, reachable_from_container, running_image_matches, HOST_GATEWAY,
    LOOPBACK_HOST,
};
pub use relay::{connect, connect_snapshot, disconnect, recent_container_logs};
#[cfg(test)]
use relay::{connect_snapshot_inner, parse_size, parse_stats_line, relay_loop};
use setup::generation_timeout_ms;
pub use setup::setup;
#[cfg(test)]
use setup::{choose, describe_model, order_by_fit, should_offer_default};

/// The node's own name for itself, and the reserved node id that routes a
/// command here instead of at a control plane.
pub const LOCAL_NODE_ID: &str = "local";

const CONTAINER: &str = "knaix-local";
/// Named volume, so `knaix local down` stops the node without discarding the
/// corpus someone spent an afternoon building.
const VOLUME: &str = "knaix-local-data";
const DEFAULT_PORT: u16 = 8080;

/// How long a served model may spend on one answer before the node gives up.
/// Sized for a reasoning model on consumer hardware, which reaches the first
/// word of the answer only after a long silent stretch of thinking. Generous
/// on purpose: a wait the spinner is counting out is a far smaller failure
/// than a working setup that cannot answer at all.
const DEFAULT_GENERATION_TIMEOUT_SECS: u64 = 180;

/// Published image. Overridable so a developer can run the tag they just built
/// rather than the released one.
fn image() -> String {
    std::env::var("KNAIX_LOCAL_IMAGE")
        .unwrap_or_else(|_| "ghcr.io/kovalentai/node-runtime:latest".to_string())
}

/// What `local up` recorded, so later commands can find the node it started.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct LocalNode {
    pub port: u16,
    /// The instance the node's store is keyed by. Generated once and kept, so
    /// restarting the node does not orphan everything already ingested.
    pub instance_id: String,
    pub image: String,
    /// The model server the node was last started against, remembered so a
    /// later `up` does not silently drop back to the mock. Absent on state
    /// written before this was recorded, and when the mock is in use.
    #[serde(default, alias = "llama_url")]
    pub model_url: Option<String>,
    /// Which model to ask that server for. Servers vary: llama-server ignores
    /// it, Ollama and vLLM require a name they actually host.
    #[serde(default, alias = "llama_model")]
    pub model: Option<String>,
    /// The control-plane instance id this node registered as, saved by
    /// `local connect` so telemetry and disconnect can address it.
    #[serde(default)]
    pub remote_id: Option<String>,
    /// PID of the background relay started by `local connect --daemon`.
    #[serde(default)]
    pub relay_pid: Option<u32>,
    /// How long the node waits for one answer, in seconds. Remembered like the
    /// model, because the model is why it was raised: a bigger or reasoning
    /// model needs longer, and forgetting it on the next `up` puts the timeouts
    /// back. Absent means the node's own default.
    #[serde(default)]
    pub generation_timeout_secs: Option<u64>,
}

impl LocalNode {
    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}

fn state_path() -> PathBuf {
    let mut path = crate::config::get_config_path();
    path.pop();
    path.push("local.json");
    path
}

pub fn load() -> Option<LocalNode> {
    let raw = std::fs::read_to_string(state_path()).ok()?;
    serde_json::from_str(&raw).ok()
}

fn save(node: &LocalNode) -> Result<()> {
    let json = serde_json::to_string_pretty(node)?;
    crate::fs_util::write_private(&state_path(), json.as_bytes())
        .context("Could not record the local node's details")
}

fn clear_state() {
    let _ = std::fs::remove_file(state_path());
}

/// What this start should actually run with, after memory has its say.
struct Launch {
    port: u16,
    model_url: Option<String>,
    model: Option<String>,
    /// True when the server came from memory rather than a flag, so `up` can
    /// say so instead of reusing it silently.
    remembered: bool,
    generation_timeout_secs: Option<u64>,
}

/// Merge flags with the remembered node. Forgetting a flag must not change
/// what answers: the difference between a model and the mock is visible only
/// in the wording, and a dropped model name is worse -- Ollama and vLLM meet
/// it with a 404 at the first question, long after startup looked fine.
/// `--mock` is the deliberate way back.
fn resolve_launch(
    saved: Option<&LocalNode>,
    port: Option<u16>,
    model_url: Option<String>,
    model: Option<String>,
    mock: bool,
    generation_timeout_secs: Option<u64>,
) -> Launch {
    let port = port.or(saved.map(|n| n.port)).unwrap_or(DEFAULT_PORT);
    // Kept across the mock too: it describes how long this machine is willing
    // to wait, not which model it waits for.
    let timeout = generation_timeout_secs.or(saved.and_then(|n| n.generation_timeout_secs));
    if mock {
        return Launch {
            port,
            model_url: None,
            model: None,
            remembered: false,
            generation_timeout_secs: timeout,
        };
    }
    let saved_url = saved.and_then(|n| n.model_url.clone());
    let saved_model = saved.and_then(|n| n.model.clone());
    match model_url {
        Some(url) => {
            // A remembered model name belongs to its server; it does not
            // transfer to a different one.
            let same_server = saved_url.as_deref() == Some(url.as_str());
            let model = model.or(if same_server { saved_model } else { None });
            Launch {
                port,
                model_url: Some(url),
                model,
                remembered: false,
                generation_timeout_secs: timeout,
            }
        }
        None => Launch {
            port,
            remembered: saved_url.is_some(),
            model_url: saved_url,
            model: model.or(saved_model),
            generation_timeout_secs: timeout,
        },
    }
}

/// Where the saved default node stood after a local start.
enum DefaultOutcome {
    /// Nothing was chosen before, so `local` is now the default.
    JustSet,
    /// `local` was already the default.
    AlreadyLocal,
    /// A different node is the default; it was left untouched.
    Other(String),
}

/// Make `local` the default when the user has none, so later commands are just
/// `knaix chat "..."` with no `-n local`. A default the user already chose is
/// theirs to keep, hosted node included; we only fill an empty slot.
fn make_local_default_if_unset() -> DefaultOutcome {
    let mut cfg = crate::config::load_stored_config();
    match cfg.default_node_id.clone() {
        None => {
            cfg.default_node_id = Some(LOCAL_NODE_ID.to_string());
            // Failing here costs only the shorthand, not the running node, so
            // it is not worth failing the start over.
            let _ = crate::config::save_config(&cfg);
            DefaultOutcome::JustSet
        }
        Some(id) if id == LOCAL_NODE_ID => DefaultOutcome::AlreadyLocal,
        Some(other) => DefaultOutcome::Other(other),
    }
}

pub async fn up(
    port: Option<u16>,
    model_url: Option<String>,
    model: Option<String>,
    mock: bool,
    generation_timeout: Option<u64>,
    pull: bool,
) -> Result<()> {
    docker_available()?;

    // What is running under our name, if it is ours at all. `down` keeps the
    // state file so a stop does not orphan the corpus, which means the name and
    // the state together are not enough -- a container started afterwards would
    // inherit a claim it never earned, and what the claim authorises here is a
    // delete. The image `up` recorded settles it.
    let running = container_state().as_deref() == Some("running");
    let ours = if running {
        load().filter(|n| running_image_matches(&n.image))
    } else {
        None
    };
    if running && ours.is_none() {
        return Err(anyhow!(
            "A '{}' container is already running but was not started by this CLI. Remove it with 'knaix local down' first.",
            CONTAINER
        ));
    }

    // A node started by an older CLI is published on every interface with its
    // authentication disabled, so leaving it up is the exposure the loopback
    // binding exists to close. Re-creating it keeps the corpus -- that lives in
    // a named volume, and the identity is carried across below -- so close it
    // here rather than printing advice and hoping it is read.
    let exposed = ours.is_some()
        && !published_on_loopback_only(&docker(&["port", CONTAINER, "8080"]).unwrap_or_default());
    if exposed {
        println!(
            "{} This node was published on every network interface, so anyone on your\n  network could read and change its knowledge base without a credential.\n  Restarting it on {} now. Your documents are kept.",
            "Warning:".yellow(),
            LOOPBACK_HOST.cyan()
        );
        let _ = docker(&["rm", "-f", CONTAINER]);
    }

    if let (Some(node), false) = (&ours, exposed) {
        // The container reads its model configuration once, at startup. Flags
        // passed to a node that is already up are read here and dropped, so an
        // explicit request to change what answers has to say it did not take
        // rather than print the same "already running" line as a bare `up`.
        if mock || model_url.is_some() || model.is_some() {
            println!(
                "{} Local node already running on {}. Model flags only apply at startup, so it keeps its current answer source.\n  Run {} then {} to apply this, or {} to change it and restart in place.",
                "Warning:".yellow(),
                node.base_url().cyan(),
                crate::brand::cmd("local down"),
                crate::brand::cmd("local up"),
                crate::brand::cmd("local setup")
            );
        } else {
            println!(
                "{} Local node already running on {}.",
                "Info:".blue(),
                node.base_url().cyan()
            );
        }
        // A second `up` on a live node is still a chance to grant the shorthand
        // to someone who never set a default.
        if let DefaultOutcome::JustSet = make_local_default_if_unset() {
            println!(
                "  {} Set as your default node, so you can drop {}.",
                "✓".green(),
                "-n local".cyan()
            );
        }
        return Ok(());
    }

    let tag = image();
    // Pull only when asked or when the image is not already here, so a normal
    // start stays offline once the image has been fetched once.
    if pull || !image_present(&tag) {
        println!(
            "{} Fetching {} (about 380 MB, once).",
            "Info:".blue(),
            tag.cyan()
        );
        if let Err(e) = docker_streaming(&["pull", &tag]) {
            if !image_present(&tag) {
                return Err(anyhow!(
                    "Could not pull {}: {}\n       Set KNAIX_LOCAL_IMAGE to an image you already have if you are running a local build.",
                    tag,
                    e
                ));
            }
            println!(
                "{} Pull failed ({}); using the copy already on this machine.",
                "Warning:".yellow(),
                e
            );
        }
    }

    // A stopped container still holds the name and the port.
    if container_state().is_some() {
        let _ = docker(&["rm", "-f", CONTAINER]);
    }

    let saved = load();
    let model_flag_given = model.is_some();
    let launch = resolve_launch(
        saved.as_ref(),
        port,
        model_url,
        model,
        mock,
        generation_timeout,
    );

    if launch.remembered {
        let what = match &launch.model {
            Some(m) => format!(
                "{} at {}",
                m,
                launch.model_url.as_deref().unwrap_or_default()
            ),
            None => launch.model_url.clone().unwrap_or_default(),
        };
        println!(
            "{} Using the model server from last time: {}. {} to go back to the mock.",
            "Info:".blue(),
            what.cyan(),
            "--mock".cyan()
        );
    }
    if model_flag_given && launch.model_url.is_none() {
        println!(
            "{} A model name was given but no server is configured to ask for it.\n  Run {} or pass {} as well.",
            "Warning:".yellow(),
            crate::brand::cmd("local setup"),
            "--model-url".cyan()
        );
    }

    // Keep the instance id across restarts, or everything already ingested
    // becomes unreachable under a new one.
    // Carry the identity and any live connection across a restart.
    let (instance_id, prev_remote_id, prev_relay_pid) = match saved {
        Some(n) => (n.instance_id, n.remote_id, n.relay_pid),
        None => (new_instance_id(), None, None),
    };

    let port_map = port_mapping(launch.port);
    let volume_map = format!("{}:/data", VOLUME);
    let bound = format!("KB_INSTANCE_ID={}", instance_id);
    let mut args: Vec<String> = vec![
        "run",
        "-d",
        "--name",
        CONTAINER,
        "--restart",
        "unless-stopped",
    ]
    .into_iter()
    .map(String::from)
    .collect();

    for arg in [
        "-p",
        &port_map,
        "-v",
        &volume_map,
        "-e",
        "DATA_DIR=/data",
        "-e",
        &bound,
        // Safe only because `port_mapping` publishes to loopback: nothing off
        // this machine can open the socket, and there are no mesh peers. Both
        // of these turn the node's orchestrator routes -- the corpus, and the
        // credential set it accepts -- into an unauthenticated surface for
        // anyone who can reach the port, so they and the binding have to be
        // changed together or not at all.
        "-e",
        "A2A_AUTH_DISABLED=true",
        "-e",
        "A2A_ALLOW_PRIVATE_NETWORK=true",
    ] {
        args.push(arg.to_string());
    }

    // The node's own default is a minute, which a large or reasoning model on
    // consumer hardware passes routinely: a reasoning model spends most of its
    // output budget thinking before the first word of the answer, and a minute
    // is not enough to reach it. Leaving the node to decide meant a model the
    // picker itself offered timed out on every question. Only the mock runs
    // without one, and it has nothing to wait for.
    //
    // Saturating, though the flag is already bounded: a release build does not
    // check overflow, so a plain multiply turns a request for a long timeout
    // into a sub-second one without saying anything. State files are edited by
    // hand, so the bound at the flag is not the only way a value arrives here.
    if let Some(ms) =
        generation_timeout_ms(launch.model_url.as_deref(), launch.generation_timeout_secs)
    {
        args.push("-e".into());
        args.push(format!("GENERATION_TIMEOUT_MS={ms}"));
    }

    // The node clamps every answer to its own ceiling, and its default is the
    // same 1024 the CLI treats as normal -- so asking for a detailed answer was
    // clamped straight back to a normal one. Raise the ceiling to what the
    // longest level asks for and let the per-question ask do the limiting.
    args.push("-e".into());
    args.push(format!(
        "GENERATION_MAX_TOKENS={}",
        crate::nodes::MAX_ANSWER_TOKENS
    ));

    match &launch.model_url {
        // A real model, if one is being served on this machine.
        Some(url) => {
            let (reachable, rewritten) = reachable_from_container(url);
            if rewritten {
                println!(
                    "{} Model URL {} is loopback, which inside the container means the\n  container itself. Using {} so it reaches this machine.",
                    "Info:".blue(),
                    url.cyan(),
                    reachable.cyan()
                );
            }
            // Linux has no host.docker.internal; this maps it. Harmless where
            // Docker Desktop already provides it.
            args.push("--add-host".into());
            args.push(format!("{}:host-gateway", HOST_GATEWAY));
            args.push("-e".into());
            args.push(format!("LLAMA_SERVER_URL={}", reachable));
            // Servers differ on whether this matters: llama-server serves the
            // one model it was started with and ignores the name, while Ollama
            // and vLLM route on it and refuse a name they do not host. Sending
            // the wrong one fails at the first question rather than at startup,
            // which is the worst time to find out.
            if let Some(model) = &launch.model {
                args.push("-e".into());
                args.push(format!("LLAMA_MODEL_ID={}", model));
            }
        }
        // Nothing serves a model by default, and generation fails closed
        // without one. The deterministic mock answers from the chunks the node
        // actually retrieved, so retrieval and citations stay real.
        None => {
            args.push("-e".into());
            args.push("GENERATION_PROVIDER=mock".into());
        }
    }
    args.push(tag.clone());

    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    docker(&arg_refs).context("Could not start the local node")?;

    let node = LocalNode {
        port: launch.port,
        instance_id,
        image: tag,
        model_url: launch.model_url.clone(),
        model: launch.model.clone(),
        remote_id: prev_remote_id,
        relay_pid: prev_relay_pid,
        generation_timeout_secs: launch.generation_timeout_secs,
    };
    save(&node)?;

    wait_until_ready(&node).await?;
    warm_up(&node).await;

    println!(
        "\n{} Local node ready on {}.",
        "✓".green(),
        node.base_url().cyan()
    );
    if launch.model_url.is_none() {
        if mock {
            println!(
                "  {} The deterministic mock answers, as asked. {} when you want a model again.",
                "Note:".blue(),
                crate::brand::cmd("local setup")
            );
        } else {
            // Worth one probe: someone with a model server already running is
            // a single command away from real answers.
            match crate::model_server::discover(None).await.first() {
                Some(s) => println!(
                    "  {} No model is configured, so answers come from the deterministic mock.\n  {} is running at {}; {} to answer with it.",
                    "Note:".blue(),
                    s.label,
                    s.url.cyan(),
                    crate::brand::cmd("local setup")
                ),
                None => println!(
                    "  {} No model is configured, so answers come from the deterministic mock.\n  Retrieval and citations are real; {} picks a model to answer.",
                    "Note:".blue(),
                    crate::brand::cmd("local setup")
                ),
            }
        }
    }
    // Grant the shorthand so the very next command can be a bare `knaix chat`.
    let outcome = make_local_default_if_unset();
    match &outcome {
        DefaultOutcome::JustSet => println!(
            "  {} Set as your default node, so you can drop {}.",
            "✓".green(),
            "-n local".cyan()
        ),
        DefaultOutcome::Other(other) => {
            println!(
                "  {} Your default node is {}; pass {} to reach this one.",
                "Note:".blue(),
                other.cyan(),
                "-n local".cyan()
            );
            // Saying only "pass -n local" leaves the reader typing it forever.
            // The flag is the workaround; this is the way out of it.
            println!(
                "        Run {} to make this one the default instead.",
                "knaix use local".cyan()
            );
        }
        DefaultOutcome::AlreadyLocal => {}
    }

    // Only a non-local default still needs the flag spelled out.
    let flag = if matches!(outcome, DefaultOutcome::Other(_)) {
        "-n local "
    } else {
        ""
    };
    println!("\n  Try it:");
    println!(
        "    {}",
        crate::brand::cmd(&format!("upload {}./README.md", flag))
    );
    println!(
        "    {}",
        format!("knaix chat {}\"what is this about?\"", flag).cyan()
    );
    Ok(())
}

fn new_instance_id() -> String {
    // A v4-shaped id: the node stores by it, and its routes validate the shape.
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

/// Poll until the node reports ready, or explain why it never did.
/// How long a warm-up is allowed to run before `up` stops waiting on it.
///
/// Generous, because loading a model's weights is the slow part and is exactly
/// what this exists to absorb, but bounded: the node already serves, so a
/// warm-up that has not finished by now is better left to finish under the
/// first question than to hold up the command.
const WARM_TIMEOUT_SECS: u64 = 90;

/// Output tokens the warm-up asks for. Small, because the answer is discarded,
/// but not so small that the model can finish without saying anything.
const WARM_TOKENS: u32 = 8;

/// Ask the node one throwaway question, so the first real one does not pay for
/// the cold start.
///
/// A cold node loads its query embedder on the first question it answers, and a
/// model server loads its weights, which together are why the answer route is
/// given five minutes rather than the client default. Paying that here, once,
/// where it can be labelled, beats paying it invisibly under someone's first
/// question and leaving them to conclude the product is slow.
///
/// Best effort throughout. The node is already serving by this point, so a
/// warm-up that fails, times out, or hits a node with no model runtime is not a
/// reason to fail `up`; it only means the saving is not collected.
/// How a warm-up ended. A model that refused is worth telling apart from one
/// that was merely slow: the first is a setup that will never answer, and
/// reporting it as slowness is what let a broken model look like a warm cache.
enum Warmth {
    Warmed,
    /// The node answered, but generation did not. Carries the node's own words.
    Refused(String),
    /// No verdict: too slow, or the node could not be reached.
    Unknown,
}

async fn warm(node: &LocalNode) -> Warmth {
    let Ok(client) = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(WARM_TIMEOUT_SECS))
        .build()
    else {
        return Warmth::Unknown;
    };
    let body = serde_json::json!({
        "instance_id": node.instance_id,
        "query": "warm up",
        "system": "Reply with one word.",
        // Enough tokens that the model reliably produces some. The answer is
        // thrown away, so one was the obvious budget and the wrong one: a
        // single token is sometimes spent on an end-of-sequence marker, the
        // node reports a generation that returned no text, and the warm-up
        // fails on a node that is working. Measured against a real model, one
        // token failed once in five and eight never did.
        "max_tokens": WARM_TOKENS,
        // The same policy real questions ask for, so the reranker's model is
        // loaded here too. Warming without it would leave the largest of the
        // three cold starts to land on the first question after all.
        "policy": { "k": crate::nodes::DEFAULT_K, "rerank": true },
    });
    let resp = client
        .post(format!("{}/api/query/answer", node.base_url()))
        .json(&body)
        .send()
        .await;

    match resp {
        Ok(r) if r.status().is_success() => Warmth::Warmed,
        // The node fails closed on generation and says why. A 5xx here is the
        // model refusing, not the node being slow to wake.
        Ok(r) if r.status().is_server_error() => {
            let detail = r
                .text()
                .await
                .ok()
                .and_then(|b| generation_error_message(&b))
                .unwrap_or_else(|| "the model did not answer".to_string());
            Warmth::Refused(detail)
        }
        _ => Warmth::Unknown,
    }
}

/// The message out of the node's generation error body.
fn generation_error_message(body: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let text = v
        .get("message")
        .or_else(|| v.get("error"))
        .and_then(|m| m.as_str())?
        .trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// Warm the node and say how long it took, or say nothing at all.
///
/// The timing is worth printing because it is the wait it just moved off the
/// first question. A failure is not worth printing: nothing is wrong with the
/// node, and an alarming line about an optimization would be worse than silence.
/// A dot per second while the warm-up runs, matching how waiting for the store
/// to open already reads. Loading a large model's weights is most of this wait,
/// and it can run to the timeout; an unchanging line for ninety seconds is the
/// exact thing this command is meant to stop doing.
async fn warm_up(node: &LocalNode) {
    print!("  Warming the store and model");
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let started = std::time::Instant::now();

    let mut warming = std::pin::pin!(warm(node));
    let mut ticks = tokio::time::interval(std::time::Duration::from_secs(1));
    // The first tick resolves immediately, which would print a dot before any
    // waiting has happened.
    ticks.tick().await;

    let warmed = loop {
        tokio::select! {
            done = &mut warming => break done,
            _ = ticks.tick() => {
                print!(".");
                let _ = std::io::Write::flush(&mut std::io::stdout());
            }
        }
    };

    match warmed {
        Warmth::Warmed => println!(" ({:.1}s)", started.elapsed().as_secs_f64()),
        // Not slowness. Every question will fail the same way, so say that here
        // rather than letting the first one deliver the news.
        Warmth::Refused(why) => {
            println!();
            println!(
                "\n{} The model did not answer: {}",
                "Warning:".yellow(),
                why
            );
            println!(
                "  Questions will fail until this is fixed. {} picks another model.",
                "knaix local setup".cyan()
            );
        }
        // Said, not silent. The node is fine and the only cost is that the
        // first question pays what this was meant to absorb -- but printing
        // nothing meant a warm-up that never worked looked identical to one
        // that did, which is how this stayed hidden.
        Warmth::Unknown => println!(
            " {}",
            "skipped; the first question will be slower.".dimmed()
        ),
    }
}

async fn wait_until_ready(node: &LocalNode) -> Result<()> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(2))
        .build()?;
    let url = format!("{}/health", node.base_url());

    print!("  Waiting for the node to open its store");
    let _ = std::io::Write::flush(&mut std::io::stdout());

    for _ in 0..60 {
        if let Ok(resp) = client.get(&url).send().await {
            if resp.status().is_success() {
                println!();
                return Ok(());
            }
        }
        // A container that has already exited will never become ready, and its
        // logs say why; waiting out the timeout would only bury them.
        if container_state().as_deref() != Some("running") {
            println!();
            let logs = docker(&["logs", "--tail", "20", CONTAINER]).unwrap_or_default();
            return Err(anyhow!("The local node stopped while starting:\n{}", logs));
        }
        print!(".");
        let _ = std::io::Write::flush(&mut std::io::stdout());
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }

    println!();
    let logs = docker(&["logs", "--tail", "20", CONTAINER]).unwrap_or_default();
    Err(anyhow!(
        "The local node did not become ready in time. Recent logs:\n{}",
        logs
    ))
}

/// `knaix local reset` -- empty the store and start fresh, keeping the model
/// choice. `down --purge` also deletes the store, but it forgets the model and
/// leaves the node stopped; reset is the friendlier front door for "clear what
/// I ingested and let me start over", which is exactly what someone hits after
/// testing against a corpus they no longer want in their answers.
pub async fn reset(yes: bool) -> Result<()> {
    use dialoguer::{theme::ColorfulTheme, Confirm};
    use std::io::IsTerminal;

    docker_available()?;

    // The corpus is what the user wants gone, not the server they picked to
    // answer with, so the model choice is read now and carried through.
    let saved = load();

    if !yes {
        if !std::io::stdin().is_terminal() {
            return Err(anyhow!(
                "Refusing to delete the local store without confirmation. Pass --yes to reset in a script."
            ))
            .coded(Code::Denied);
        }
        let go = Confirm::with_theme(&ColorfulTheme::default())
            .with_prompt("Delete everything ingested into the local node and start fresh?")
            .default(false)
            .interact()
            .unwrap_or(false);
        if !go {
            println!("{} Nothing changed.", "Info:".blue());
            return Ok(());
        }
    }

    // The running container holds the volume open; remove it so the store can
    // be deleted, then let up() recreate an empty one.
    if container_state().is_some() {
        docker(&["rm", "-f", CONTAINER]).context("Could not stop the node")?;
    }
    match docker(&["volume", "rm", VOLUME]) {
        Ok(_) => println!("{} Local store deleted.", "✓".green()),
        // A node that was never started has no volume yet, which is already the
        // empty state reset is trying to reach.
        Err(e) if e.to_string().contains("No such volume") => {}
        Err(e) => return Err(anyhow!("Could not delete the local store: {}", e)),
    }

    let (model_url, model) = saved
        .map(|n| (n.model_url, n.model))
        .unwrap_or((None, None));
    let mock = model_url.is_none();
    // Start again, so reset leaves a running, empty node rather than a stopped
    // one the user then has to bring up by hand.
    up(None, model_url, model, mock, None, false).await
}

pub fn down(purge: bool) -> Result<()> {
    docker_available()?;

    if container_state().is_none() {
        println!("{} No local node is running.", "Info:".blue());
    } else {
        docker(&["rm", "-f", CONTAINER]).context("Could not stop the node")?;
        println!("{} Local node stopped.", "✓".green());
    }

    if purge {
        // Only on request: the volume is the corpus, and losing it to a stop
        // command would be the expensive kind of surprise.
        match docker(&["volume", "rm", VOLUME]) {
            Ok(_) => println!("{} Local store deleted.", "✓".green()),
            Err(e) => println!(
                "{} Could not delete the local store: {}",
                "Warning:".yellow(),
                e
            ),
        }
        clear_state();
    } else if load().is_some() {
        println!(
            "  Its store is kept in the {} volume; {} to delete it.",
            VOLUME.cyan(),
            crate::brand::cmd("local down --purge")
        );
    }
    Ok(())
}

/// The local node at a glance, for `knaix status`.
pub struct LocalSummary {
    /// "running", "none", or whatever docker reports for a stopped container.
    pub state: String,
    pub url: Option<String>,
}

/// Never fails: a machine without docker simply has no local node.
pub fn summarize() -> LocalSummary {
    let state = container_state().unwrap_or_else(|| "none".to_string());
    let url = load().map(|n| n.base_url());
    LocalSummary { state, url }
}

pub async fn status(json: bool) -> Result<()> {
    let node = load();
    let state = container_state();
    let running = state.as_deref() == Some("running");

    let healthy = match (&node, running) {
        (Some(n), true) => reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(2))
            .build()?
            .get(format!("{}/health", n.base_url()))
            .send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false),
        _ => false,
    };

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "running": running,
                "healthy": healthy,
                "state": state,
                "url": node.as_ref().map(|n| n.base_url()),
                "modelUrl": node.as_ref().and_then(|n| n.model_url.clone()),
                "model": node.as_ref().and_then(|n| n.model.clone()),
                "instanceId": node.as_ref().map(|n| n.instance_id.clone()),
                "image": node.as_ref().map(|n| n.image.clone()),
            }))?
        );
        return Ok(());
    }

    println!("\n{}", "Local node:".bold().underline());
    let mut table = comfy_table::Table::new();
    table.load_preset(comfy_table::presets::UTF8_FULL);
    table.apply_modifier(comfy_table::modifiers::UTF8_ROUND_CORNERS);
    table.set_header(vec!["Setting", "Value"]);
    table.add_row(vec![
        "State".dimmed().to_string(),
        match (running, healthy) {
            (true, true) => "running (healthy)".green().to_string(),
            (true, false) => "running (not ready)".yellow().to_string(),
            _ => state
                .clone()
                .unwrap_or_else(|| "not created".into())
                .red()
                .to_string(),
        },
    ]);
    if let Some(n) = &node {
        table.add_row(vec![
            "URL".dimmed().to_string(),
            n.base_url().cyan().to_string(),
        ]);
        table.add_row(vec![
            "Instance".dimmed().to_string(),
            n.instance_id.dimmed().to_string(),
        ]);
        table.add_row(vec![
            "Image".dimmed().to_string(),
            n.image.dimmed().to_string(),
        ]);
        // What is actually answering. The difference between a model and the
        // mock shows up only in the wording, so it has to be stated somewhere.
        table.add_row(vec![
            "Answers".dimmed().to_string(),
            match &n.model_url {
                Some(url) => match &n.model {
                    Some(model) => format!("{} at {}", model, url).green().to_string(),
                    None => format!("model at {}", url).green().to_string(),
                },
                None => "deterministic mock (retrieval is real)"
                    .yellow()
                    .to_string(),
            },
        ]);
    }
    println!("{table}");

    if !running {
        println!("  Start it with {}.\n", crate::brand::cmd("local up"));
    } else {
        println!();
    }
    Ok(())
}

pub fn logs(lines: usize, json: bool) -> Result<()> {
    docker_available()?;
    if container_state().is_none() {
        return Err(anyhow!(
            "No local node exists. Start one with 'knaix local up'."
        ));
    }
    let n = lines.to_string();
    let out =
        docker(&["logs", "--tail", &n, CONTAINER]).context("Could not read the node's logs")?;
    if json {
        let v = serde_json::json!({ "lines": out.lines().collect::<Vec<_>>() });
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
    } else {
        println!("{}", out);
    }
    Ok(())
}
