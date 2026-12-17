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

pub mod backup;
mod docker;
pub mod installer;
pub mod native;
mod relay;
mod setup;

#[cfg(all(test, unix))]
use docker::docker_version;
#[cfg(test)]
use docker::image_matches;
#[cfg(all(test, unix))]
pub(crate) use docker::UseDocker;
#[cfg(all(test, unix))]
pub(crate) use docker::UsePodman;
use docker::{
    active_container_runtime, container_state_with, docker, image_present_with, port_mapping,
    published_on_loopback_only, reachable_from_container_for, resolve_container_runtime,
    running_image_matches_with, runtime_available, runtime_cmd, runtime_streaming,
    runtime_streaming_with_env, LOOPBACK_HOST,
};
pub use docker::{
    container_runtime_version, container_state, container_usage, docker_probe, log_lines,
    summarize_within, ContainerRuntime, Probe, PROBE_WAIT,
};
#[cfg(test)]
use docker::{reachable_from_container, HOST_GATEWAY};
pub use relay::{connect, connect_snapshot, disconnect, disconnect_quiet, recent_container_logs};
#[cfg(all(test, unix))]
use relay::{connect_snapshot_inner, relay_loop};
#[cfg(test)]
use relay::{parse_size, parse_stats_line};
#[cfg(all(test, unix))]
use setup::choose;
use setup::generation_timeout_ms;
pub use setup::{
    auto_setup, brew_on_path, connect_model_and_restart, ensure_ollama_and_pull, ollama_on_path,
    run_companion, set_local_as_default, setup, AutoSetupOptions,
};
#[cfg(test)]
use setup::{describe_model, order_by_fit, should_offer_default};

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

/// Digest of an API key installed on the local node.
///
/// Stored as its SHA-256 hash only -- never the raw bearer token -- so
/// `knaix mcp` and `knaix api` can add or rotate one client's key without
/// wiping keys already handed to other editors or tools.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct LocalKeyRecord {
    pub id: String,
    pub label: String,
    pub token_hash: String,
    pub scopes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

/// Which runtime engine backs the local node (ADR 0017).
///
/// Native (no container runtime required) is the default for new runs; users who
/// prefer container isolation pass `--container`, `--docker`, or `--podman`.
/// Legacy `local.json` files without an `engine` field deserialize as `Container`.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LocalEngine {
    Native,
    Container,
}

/// Container runtime choice passed to `knaix local up`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerChoice {
    /// Auto-detect Docker or Podman (respecting `KNAIX_CONTAINER_RUNTIME`).
    Auto,
    /// Explicitly requested OCI runtime (`docker` or `podman`).
    Runtime(ContainerRuntime),
}

/// Requested execution mode for `knaix local up`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchMode {
    Native,
    Container(ContainerChoice),
}

fn default_legacy_engine() -> LocalEngine {
    LocalEngine::Container
}

/// Resolve the launch mode from `--native`, `--container[=docker|podman]`,
/// `--docker`, and `--podman` flags. Defaults to `LaunchMode::Native` so users
/// are never forced to install Docker or Podman.
pub fn resolve_launch_mode(
    native: bool,
    container: Option<&str>,
    docker_flag: bool,
    podman_flag: bool,
) -> Result<LaunchMode> {
    if docker_flag {
        return Ok(LaunchMode::Container(ContainerChoice::Runtime(
            ContainerRuntime::Docker,
        )));
    }
    if podman_flag {
        return Ok(LaunchMode::Container(ContainerChoice::Runtime(
            ContainerRuntime::Podman,
        )));
    }
    if let Some(raw) = container {
        let trimmed = raw.trim().to_ascii_lowercase();
        if trimmed.is_empty() || trimmed == "auto" {
            return Ok(LaunchMode::Container(ContainerChoice::Auto));
        }
        return Ok(LaunchMode::Container(ContainerChoice::Runtime(
            ContainerRuntime::parse(&trimmed)?,
        )));
    }
    let _ = native;
    Ok(LaunchMode::Native)
}

/// What `local up` recorded, so later commands can find the node it started.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct LocalNode {
    pub port: u16,
    /// The instance the node's store is keyed by. Generated once and kept, so
    /// restarting the node does not orphan everything already ingested.
    pub instance_id: String,
    pub image: String,
    /// Engine running this local node (`native` or `container`).
    #[serde(default = "default_legacy_engine")]
    pub engine: LocalEngine,
    /// OCI container runtime when `engine == LocalEngine::Container` (`docker` or `podman`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_runtime: Option<ContainerRuntime>,
    /// OS process ID when running with `LocalEngine::Native`.
    #[serde(default)]
    pub pid: Option<u32>,
    /// On-disk PGlite data directory when running with `LocalEngine::Native`.
    #[serde(default)]
    pub data_dir: Option<String>,
    /// Active OS sandbox mode when running natively (`sandbox-exec`, `bwrap`, `container`, `none`, or `direct`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<String>,
    /// Explicit bind IP recorded when started with `--bind` (defaults to `127.0.0.1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bind_host: Option<String>,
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
    /// Digests of keys installed on this local node (for additive MCP/API setup).
    #[serde(default)]
    pub api_keys: Vec<LocalKeyRecord>,
}

impl LocalNode {
    pub fn base_url(&self) -> String {
        let host = match self.bind_host.as_deref() {
            Some(h) if !h.is_empty() && h != "0.0.0.0" && h != "::" => h,
            _ => "127.0.0.1",
        };
        if host.contains(':') {
            format!("http://[{}]:{}", host, self.port)
        } else {
            format!("http://{}:{}", host, self.port)
        }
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

/// Key digests recorded for `instance_id` on the local node.
pub fn load_api_keys(instance_id: &str) -> Vec<LocalKeyRecord> {
    match load() {
        Some(node) if node.instance_id == instance_id => node.api_keys,
        _ => Vec::new(),
    }
}

/// Persist the current key digest set for `instance_id`, when `local.json`
/// describes that node.
pub fn save_api_keys(instance_id: &str, keys: Vec<LocalKeyRecord>) -> Result<()> {
    if let Some(mut node) = load() {
        if node.instance_id == instance_id {
            node.api_keys = keys;
            save(&node)?;
        }
    }
    Ok(())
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

/// Pull `tag`, automatically retrying anonymously if a stale/expired `ghcr.io`
/// credential in the user's Docker/Podman config caused GHCR to reject a pull
/// of Kovalent's public image with `denied: denied`.
fn pull_image(rt: ContainerRuntime, tag: &str) -> Result<()> {
    match runtime_streaming(rt, &["pull", tag]) {
        Ok(()) => Ok(()),
        Err(first_err) if tag.starts_with("ghcr.io/kovalentai/") => {
            println!(
                "{} Pull failed (often caused by an expired ghcr.io token); retrying anonymous pull...",
                "Info:".blue()
            );
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let tmp = std::env::temp_dir()
                .join(format!("knaix-anon-pull-{}-{nanos}", std::process::id()));
            let _ = std::fs::create_dir_all(&tmp);
            let cfg_file = tmp.join("config.json");
            let _ = std::fs::write(&cfg_file, "{}\n");
            let mut owned_env: Vec<(&str, String)> = Vec::new();
            match rt {
                ContainerRuntime::Docker => {
                    // Preserve the active Docker context socket (e.g. Docker
                    // Desktop or Colima) before pointing DOCKER_CONFIG at an
                    // empty dir, so `docker pull` does not fall back to a
                    // nonexistent `/var/run/docker.sock`.
                    if std::env::var_os("DOCKER_HOST").is_none() {
                        if let Ok(host) = runtime_cmd(
                            rt,
                            &[
                                "context",
                                "inspect",
                                "--format",
                                "{{.Endpoints.docker.Host}}",
                            ],
                        ) {
                            let host = host.trim();
                            if !host.is_empty() {
                                owned_env.push(("DOCKER_HOST", host.to_string()));
                            }
                        }
                    }
                    owned_env.push(("DOCKER_CONFIG", tmp.to_string_lossy().into_owned()));
                }
                ContainerRuntime::Podman => {
                    owned_env.push((
                        "REGISTRY_AUTH_FILE",
                        cfg_file.to_string_lossy().into_owned(),
                    ));
                }
            }
            let env_refs: Vec<(&str, &str)> =
                owned_env.iter().map(|(k, v)| (*k, v.as_str())).collect();
            let retry = runtime_streaming_with_env(rt, &["pull", tag], &env_refs);
            let _ = std::fs::remove_dir_all(&tmp);
            match retry {
                Ok(()) => Ok(()),
                Err(_) => Err(first_err),
            }
        }
        Err(err) => Err(err),
    }
}

/// Structured launch options for `knaix local up`.
#[derive(Debug, Clone)]
pub struct UpOptions {
    pub port: Option<u16>,
    pub bind: Option<String>,
    pub model_url: Option<String>,
    pub model: Option<String>,
    pub mock: bool,
    pub generation_timeout: Option<u64>,
    pub pull: bool,
    pub mode: LaunchMode,
    pub restart: bool,
    pub foreground: bool,
    pub sandbox: native::SandboxMode,
    pub quiet: bool,
}

impl Default for UpOptions {
    fn default() -> Self {
        Self {
            port: None,
            bind: None,
            model_url: None,
            model: None,
            mock: false,
            generation_timeout: None,
            pull: false,
            mode: LaunchMode::Native,
            restart: false,
            foreground: false,
            sandbox: native::SandboxMode::Auto,
            quiet: false,
        }
    }
}

pub async fn up(
    port: Option<u16>,
    model_url: Option<String>,
    model: Option<String>,
    mock: bool,
    generation_timeout: Option<u64>,
    pull: bool,
    mode: LaunchMode,
) -> Result<()> {
    up_configured(UpOptions {
        port,
        model_url,
        model,
        mock,
        generation_timeout,
        pull,
        mode,
        ..UpOptions::default()
    })
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn up_with_options(
    port: Option<u16>,
    model_url: Option<String>,
    model: Option<String>,
    mock: bool,
    generation_timeout: Option<u64>,
    pull: bool,
    mode: LaunchMode,
    restart: bool,
    quiet: bool,
) -> Result<()> {
    up_configured(UpOptions {
        port,
        model_url,
        model,
        mock,
        generation_timeout,
        pull,
        mode,
        restart,
        quiet,
        ..UpOptions::default()
    })
    .await
}

pub async fn up_configured(opts: UpOptions) -> Result<()> {
    let UpOptions {
        port,
        bind,
        model_url,
        model,
        mock,
        generation_timeout,
        pull,
        mode,
        restart,
        foreground,
        sandbox,
        quiet,
    } = opts;
    let rt = match mode {
        LaunchMode::Native => {
            return up_native(
                port,
                bind,
                model_url,
                model,
                mock,
                generation_timeout,
                restart,
                foreground,
                sandbox,
                quiet,
            )
            .await;
        }
        LaunchMode::Container(choice) => {
            if foreground {
                return Err(anyhow!(
                    "--foreground is supported with the native runtime (--native)."
                ))
                .coded(Code::Usage);
            }
            if bind.is_some() {
                return Err(anyhow!(
                    "--bind is supported with the native runtime (--native); container mode always publishes on 127.0.0.1."
                ))
                .coded(Code::Usage);
            }
            resolve_container_runtime(choice)?
        }
    };
    runtime_available(rt)?;

    // What is running under our name, if it is ours at all. `down` keeps the
    // state file so a stop does not orphan the corpus, which means the name and
    // the state together are not enough -- a container started afterwards would
    // inherit a claim it never earned, and what the claim authorises here is a
    // delete. The image `up` recorded settles it.
    let running = container_state_with(rt).as_deref() == Some("running");
    let ours = if running {
        load().filter(|n| running_image_matches_with(rt, &n.image))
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
        && !published_on_loopback_only(
            &runtime_cmd(rt, &["port", CONTAINER, "8080"]).unwrap_or_default(),
        );
    if exposed || (restart && ours.is_some()) {
        if exposed && !quiet {
            println!(
                "{} This node was published on every network interface, so anyone on your\n  network could read and change its knowledge base without a credential.\n  Restarting it on {} now. Your documents are kept.",
                "Warning:".yellow(),
                LOOPBACK_HOST.cyan()
            );
        }
        let _ = runtime_cmd(rt, &["rm", "-f", CONTAINER]);
    }

    if let (Some(node), false, false) = (&ours, exposed, restart) {
        // The container reads its model configuration once, at startup. Flags
        // passed to a node that is already up are read here and dropped, so an
        // explicit request to change what answers has to say it did not take
        // rather than print the same "already running" line as a bare `up`.
        if !quiet {
            if mock || model_url.is_some() || model.is_some() {
                println!(
                    "{} Local node already running on {}. Model flags only apply at startup, so it keeps its current answer source.\n  Pass {} to recreate in place, run {} then {}, or {} to change it and restart in place.",
                    "Warning:".yellow(),
                    node.base_url().cyan(),
                    "--restart".cyan(),
                    crate::brand::cmd("local down"),
                    crate::brand::cmd("local up"),
                    crate::brand::cmd("local setup")
                );
            } else if generation_timeout.is_some() || port.is_some() {
                println!(
                    "{} Local node already running on {}. Startup flags only apply on launch, so it keeps its current settings.\n  Pass {} to recreate in place, or run {} then {}.",
                    "Warning:".yellow(),
                    node.base_url().cyan(),
                    "--restart".cyan(),
                    crate::brand::cmd("local down"),
                    crate::brand::cmd("local up")
                );
            } else {
                println!(
                    "{} Local node already running on {}.",
                    "Info:".blue(),
                    node.base_url().cyan()
                );
            }
        }
        // A second `up` on a live node is still a chance to grant the shorthand
        // to someone who never set a default.
        if let DefaultOutcome::JustSet = make_local_default_if_unset() {
            if !quiet {
                println!(
                    "  {} Set as your default node, so you can drop {}.",
                    "✓".green(),
                    "-n local".cyan()
                );
            }
        }
        return Ok(());
    }

    let tag = image();
    // Pull only when asked or when the image is not already here, so a normal
    // start stays offline once the image has been fetched once.
    if pull || !image_present_with(rt, &tag) {
        println!(
            "{} Fetching {} (about 380 MB, once).",
            "Info:".blue(),
            tag.cyan()
        );
        if let Err(e) = pull_image(rt, &tag) {
            if !image_present_with(rt, &tag) {
                return Err(anyhow!(
                    "Could not pull {}: {}\n       \
                     Set KNAIX_LOCAL_IMAGE to an image you already have if you are running a local build.\n       \
                     If you have an expired ghcr.io login, run '{} logout ghcr.io' and retry.",
                    tag,
                    e,
                    rt.binary()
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
    if container_state_with(rt).is_some() {
        let _ = runtime_cmd(rt, &["rm", "-f", CONTAINER]);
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
    // Carry the identity, key digests, and any live connection across a restart.
    let (instance_id, prev_remote_id, prev_relay_pid, prev_api_keys) = match saved {
        Some(n) => (n.instance_id, n.remote_id, n.relay_pid, n.api_keys),
        None => (new_instance_id(), None, None, Vec::new()),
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
            let (reachable, rewritten) = reachable_from_container_for(url, rt);
            if rewritten {
                println!(
                    "{} Model URL {} is loopback, which inside the container means the\n  container itself. Using {} so it reaches this machine.",
                    "Info:".blue(),
                    url.cyan(),
                    reachable.cyan()
                );
            }
            // Linux Docker has no host.docker.internal; this maps it. Harmless
            // where Docker Desktop already provides it. Podman maps
            // host.containers.internal automatically without --add-host.
            if rt.needs_add_host() {
                args.push("--add-host".into());
                args.push(format!("{}:host-gateway", rt.host_gateway()));
            }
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
    runtime_cmd(rt, &arg_refs).context("Could not start the local node")?;

    let node = LocalNode {
        port: launch.port,
        instance_id,
        image: tag,
        engine: LocalEngine::Container,
        container_runtime: Some(rt),
        pid: None,
        data_dir: None,
        sandbox: Some(format!("container:{}", rt.binary())),
        bind_host: None,
        model_url: launch.model_url.clone(),
        model: launch.model.clone(),
        remote_id: prev_remote_id,
        relay_pid: prev_relay_pid,
        generation_timeout_secs: launch.generation_timeout_secs,
        api_keys: prev_api_keys,
    };
    save(&node)?;

    wait_until_ready(&node, quiet).await?;
    warm_up(&node, quiet).await;

    if !quiet {
        println!(
            "\n{} Local node ready on {}.",
            "✓".green(),
            node.base_url().cyan()
        );
    }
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
    let Ok(client) = crate::fs_util::http_client(std::time::Duration::from_secs(WARM_TIMEOUT_SECS))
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
async fn warm_up(node: &LocalNode, quiet: bool) {
    if !quiet {
        print!("  Warming the store and model");
        let _ = std::io::Write::flush(&mut std::io::stdout());
    }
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
                if !quiet {
                    print!(".");
                    let _ = std::io::Write::flush(&mut std::io::stdout());
                }
            }
        }
    };

    if quiet {
        return;
    }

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
            if why.to_ascii_lowercase().contains("not reachable") {
                println!(
                    "  Start your local model runtime (for example, {}) or run {} to pick another model.",
                    "ollama serve".cyan(),
                    "knaix local setup".cyan()
                );
            } else {
                println!(
                    "  Questions will fail until this is fixed. {} picks another model.",
                    "knaix local setup".cyan()
                );
            }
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

async fn wait_until_ready(node: &LocalNode, quiet: bool) -> Result<()> {
    let client = crate::fs_util::http_client(std::time::Duration::from_secs(2))?;
    let url = format!("{}/health", node.base_url());

    if !quiet {
        print!("  Waiting for the node to open its store");
        let _ = std::io::Write::flush(&mut std::io::stdout());
    }

    for _ in 0..60 {
        if let Ok(resp) = client.get(&url).send().await {
            if resp.status().is_success() {
                if !quiet {
                    println!();
                }
                return Ok(());
            }
        }
        // A process or container that has already exited will never become
        // ready, and its logs say why; waiting out the timeout would bury them.
        if node.engine == LocalEngine::Native {
            if !native::is_native_running(node) {
                if !quiet {
                    println!();
                }
                let logs = native::read_native_logs(20)
                    .map(|l| l.join("\n"))
                    .unwrap_or_default();
                return Err(anyhow!("The local node stopped while starting:\n{}", logs));
            }
        } else {
            let rt = node
                .container_runtime
                .unwrap_or_else(active_container_runtime);
            if container_state_with(rt).as_deref() != Some("running") {
                if !quiet {
                    println!();
                }
                let logs =
                    runtime_cmd(rt, &["logs", "--tail", "20", CONTAINER]).unwrap_or_default();
                return Err(anyhow!("The local node stopped while starting:\n{}", logs));
            }
        }
        if !quiet {
            print!(".");
            let _ = std::io::Write::flush(&mut std::io::stdout());
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }

    if !quiet {
        println!();
    }
    let logs = if node.engine == LocalEngine::Native {
        native::read_native_logs(20)
            .map(|l| l.join("\n"))
            .unwrap_or_default()
    } else {
        let rt = node
            .container_runtime
            .unwrap_or_else(active_container_runtime);
        runtime_cmd(rt, &["logs", "--tail", "20", CONTAINER]).unwrap_or_default()
    };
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
/// Start the local node natively without Docker (ADR 0017).
#[allow(clippy::too_many_arguments)]
async fn up_native(
    port: Option<u16>,
    bind: Option<String>,
    model_url: Option<String>,
    model: Option<String>,
    mock: bool,
    generation_timeout: Option<u64>,
    restart: bool,
    foreground: bool,
    sandbox: native::SandboxMode,
    quiet: bool,
) -> Result<()> {
    let bind_host = match bind {
        Some(raw) => native::validate_bind_host(&raw)?,
        None => "127.0.0.1".to_string(),
    };
    let saved = load();
    if let Some(existing) = saved.as_ref().filter(|n| native::is_native_running(n)) {
        if restart || foreground {
            if let Some(pid) = existing.pid {
                native::stop_native_pid(pid);
            }
        } else {
            if !quiet {
                if mock || model_url.is_some() || model.is_some() {
                    println!(
                        "{} Local native node already running on {}. Model flags only apply at startup, so it keeps its current answer source.\n  Pass {} to restart in place, or run {} then {}.",
                        "Warning:".yellow(),
                        existing.base_url().cyan(),
                        "--restart".cyan(),
                        crate::brand::cmd("local down"),
                        crate::brand::cmd("local up")
                    );
                } else if generation_timeout.is_some() || port.is_some() {
                    println!(
                        "{} Local native node already running on {}. Startup flags only apply on launch, so it keeps its current settings.\n  Pass {} to restart in place, or run {} then {}.",
                        "Warning:".yellow(),
                        existing.base_url().cyan(),
                        "--restart".cyan(),
                        crate::brand::cmd("local down"),
                        crate::brand::cmd("local up")
                    );
                } else {
                    println!(
                        "{} Local native node already running on {}.",
                        "Info:".blue(),
                        existing.base_url().cyan()
                    );
                }
            }
            if let DefaultOutcome::JustSet = make_local_default_if_unset() {
                if !quiet {
                    println!(
                        "  {} Set as your default node, so you can drop {}.",
                        "✓".green(),
                        "-n local".cyan()
                    );
                }
            }
            return Ok(());
        }
    }

    let layout = match native::discover_runtime() {
        Ok(l) => l,
        Err(err) => {
            // Auto-download when KNAIX_RUNTIME_URL is explicitly configured;
            // otherwise surface the clear install-runtime / container hint.
            if std::env::var("KNAIX_RUNTIME_URL")
                .ok()
                .is_some_and(|u| !u.trim().is_empty())
            {
                installer::install_runtime(&installer::InstallOptions::default()).await?;
                native::discover_runtime()?
            } else {
                return Err(err);
            }
        }
    };
    let data_path = native::data_dir()?;
    let launch = resolve_launch(
        saved.as_ref(),
        port,
        model_url,
        model,
        mock,
        generation_timeout,
    );

    let instance_id = saved
        .as_ref()
        .map(|n| n.instance_id.clone())
        .unwrap_or_else(new_instance_id);
    let prev_remote_id = saved.as_ref().and_then(|n| n.remote_id.clone());
    let prev_relay_pid = saved.as_ref().and_then(|n| n.relay_pid);
    let prev_api_keys = saved
        .as_ref()
        .map(|n| n.api_keys.clone())
        .unwrap_or_default();

    let timeout_ms =
        generation_timeout_ms(launch.model_url.as_deref(), launch.generation_timeout_secs)
            .unwrap_or(DEFAULT_GENERATION_TIMEOUT_SECS * 1000);

    let (mut child, sandbox_mode) = native::spawn_native_configured(
        &layout,
        &native::NativeSpawnConfig {
            port: launch.port,
            bind_host: &bind_host,
            instance_id: &instance_id,
            data_path: &data_path,
            model_url: launch.model_url.as_deref(),
            model: launch.model.as_deref(),
            generation_timeout_ms: timeout_ms,
            sandbox,
            foreground,
        },
    )?;
    let pid = child.id();

    let node = LocalNode {
        port: launch.port,
        instance_id,
        image: "native".to_string(),
        engine: LocalEngine::Native,
        container_runtime: None,
        pid: Some(pid),
        data_dir: Some(data_path.to_string_lossy().into_owned()),
        sandbox: Some(sandbox_mode.to_string()),
        bind_host: if bind_host == "127.0.0.1" {
            None
        } else {
            Some(bind_host.clone())
        },
        model_url: launch.model_url.clone(),
        model: launch.model.clone(),
        remote_id: prev_remote_id,
        relay_pid: prev_relay_pid,
        generation_timeout_secs: launch.generation_timeout_secs,
        api_keys: prev_api_keys,
    };
    save(&node)?;

    if foreground {
        if !quiet && bind_host != "127.0.0.1" {
            eprintln!(
                "{} Binding native local node on {}:{} (sandbox: {}).",
                "Info:".blue(),
                bind_host,
                node.port,
                sandbox_mode
            );
        }
        let mut wait_handle = tokio::task::spawn_blocking(move || child.wait());
        let exit_status = tokio::select! {
            _ = crate::pool::shutdown_signal() => {
                native::stop_native_pid(pid);
                wait_handle.await.ok().and_then(|r| r.ok())
            }
            res = &mut wait_handle => {
                res.ok().and_then(|r| r.ok())
            }
        };
        let mut stopped = node;
        stopped.pid = None;
        let _ = save(&stopped);
        if let Some(status) = exit_status {
            if !status.success() {
                if let Some(code) = status.code() {
                    return Err(anyhow!("Native local node exited with status code {code}."));
                }
            }
        }
        return Ok(());
    }

    if let Err(err) = wait_until_ready(&node, quiet).await {
        // Tear down the spawned child on startup timeout/failure so we never
        // leave an orphaned node process holding the port or PGlite lock.
        native::stop_native_pid(pid);
        let mut stopped = node;
        stopped.pid = None;
        let _ = save(&stopped);
        return Err(err);
    }
    warm_up(&node, quiet).await;

    if !quiet {
        println!(
            "\n{} Local native node ready on {} (no container runtime required).",
            "✓".green(),
            node.base_url().cyan()
        );
        if sandbox_mode == "direct" {
            eprintln!(
                "{} Native sandbox unavailable on this host; running unsandboxed (set KNAIX_DISABLE_SANDBOX=1 to acknowledge).",
                "Warning:".yellow()
            );
        }
    }
    if let DefaultOutcome::JustSet = make_local_default_if_unset() {
        if !quiet {
            println!(
                "  {} Set as your default node, so you can drop {}.",
                "✓".green(),
                "-n local".cyan()
            );
        }
    }
    Ok(())
}

pub async fn reset(yes: bool) -> Result<()> {
    use dialoguer::{theme::ColorfulTheme, Confirm};
    use std::io::IsTerminal;

    let saved = load();
    let engine = saved
        .as_ref()
        .map(|n| n.engine)
        .unwrap_or(LocalEngine::Native);
    let container_rt = saved
        .as_ref()
        .and_then(|n| n.container_runtime)
        .unwrap_or_else(active_container_runtime);
    if engine == LocalEngine::Container {
        runtime_available(container_rt)?;
    }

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

    if engine == LocalEngine::Native {
        if let Some(pid) = saved.as_ref().and_then(|n| n.pid) {
            native::stop_native_pid(pid);
        }
        native::purge_native_data(saved.as_ref())?;
        println!("{} Local store deleted.", "✓".green());
    } else {
        if container_state_with(container_rt).is_some() {
            runtime_cmd(container_rt, &["rm", "-f", CONTAINER])
                .context("Could not stop the node")?;
        }
        match runtime_cmd(container_rt, &["volume", "rm", VOLUME]) {
            Ok(_) => println!("{} Local store deleted.", "✓".green()),
            Err(e)
                if e.to_string().contains("No such volume")
                    || e.to_string().contains("no such volume") => {}
            Err(e) => return Err(anyhow!("Could not delete the local store: {}", e)),
        }
    }

    let (model_url, model) = saved
        .map(|n| (n.model_url, n.model))
        .unwrap_or((None, None));
    let mock = model_url.is_none();
    let mode = match engine {
        LocalEngine::Native => LaunchMode::Native,
        LocalEngine::Container => LaunchMode::Container(ContainerChoice::Runtime(container_rt)),
    };
    up(None, model_url, model, mock, None, false, mode).await
}

pub fn down(purge: bool) -> Result<()> {
    let saved = load();
    if let Some(mut node) = saved.clone().filter(|n| n.engine == LocalEngine::Native) {
        let stopped = node.pid.is_some_and(native::stop_native_pid);
        if stopped {
            println!("{} Local native node stopped.", "✓".green());
        } else {
            println!("{} No local native node is running.", "Info:".blue());
        }
        if purge {
            native::purge_native_data(Some(&node))?;
            println!("{} Local store deleted.", "✓".green());
            clear_state();
        } else {
            if node.pid.is_some() {
                node.pid = None;
                let _ = save(&node);
            }
            if let Some(dir) = node.data_dir.as_deref() {
                println!(
                    "  Its store is kept at {}; {} to delete it.",
                    dir.cyan(),
                    crate::brand::cmd("local down --purge")
                );
            }
        }
        return Ok(());
    }

    // Native-only machine with no saved state and no container runtime installed.
    let rt = saved
        .as_ref()
        .and_then(|n| n.container_runtime)
        .unwrap_or_else(active_container_runtime);
    if saved.is_none() && runtime_available(rt).is_err() {
        println!("{} No local node is running.", "Info:".blue());
        return Ok(());
    }
    runtime_available(rt)?;

    if container_state_with(rt).is_none() {
        println!("{} No local node is running.", "Info:".blue());
    } else {
        runtime_cmd(rt, &["rm", "-f", CONTAINER]).context("Could not stop the node")?;
        println!("{} Local node stopped.", "✓".green());
    }

    if purge {
        // Only on request: the volume is the corpus, and losing it to a stop
        // command would be the expensive kind of surprise.
        match runtime_cmd(rt, &["volume", "rm", VOLUME]) {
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

/// Never fails: a machine without docker simply checks native state.
pub fn summarize() -> LocalSummary {
    let node = load();
    if let Some(n) = &node {
        if n.engine == LocalEngine::Native {
            let state = if native::is_native_running(n) {
                "running".to_string()
            } else {
                "stopped".to_string()
            };
            return LocalSummary {
                state,
                url: Some(n.base_url()),
            };
        }
    }
    let state = container_state().unwrap_or_else(|| "none".to_string());
    let url = node.map(|n| n.base_url());
    LocalSummary { state, url }
}

/// Probe whether the local node is running and answers `GET /health` with 2xx.
///
/// Exits `0` when healthy and `Code::Unavailable` (exit 4) when stopped,
/// unreachable, or still unhealthy after `timeout_secs` (with `--wait`).
pub async fn health(json: bool, wait: bool, timeout_secs: u64) -> Result<()> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    let client = crate::fs_util::http_client(std::time::Duration::from_secs(2))?;

    loop {
        let node = load();
        let healthy = match &node {
            Some(n) => {
                let running = match n.engine {
                    // On Unix we confirm the recorded PID is still alive before probing; on
                    // Windows `device::runner::alive` is unsupported, so fall through to the
                    // live HTTP `/health` check when a native record carries a PID.
                    #[cfg(unix)]
                    LocalEngine::Native => native::is_native_running(n),
                    #[cfg(not(unix))]
                    LocalEngine::Native => n.pid.is_some(),
                    LocalEngine::Container => container_state().as_deref() == Some("running"),
                };
                if running {
                    client
                        .get(format!("{}/health", n.base_url()))
                        .send()
                        .await
                        .map(|r| r.status().is_success())
                        .unwrap_or(false)
                } else {
                    false
                }
            }
            None => false,
        };

        if healthy {
            let n = node.as_ref().expect("healthy implies node exists");
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "healthy": true,
                        "url": n.base_url(),
                        "engine": n.engine,
                        "port": n.port,
                        "instanceId": n.instance_id,
                    }))?
                );
            } else {
                println!("ok ({})", n.base_url());
            }
            return Ok(());
        }

        if !wait || std::time::Instant::now() >= deadline {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "healthy": false,
                        "url": node.as_ref().map(|n| n.base_url()),
                        "engine": node.as_ref().map(|n| n.engine),
                    }))?
                );
            }
            return Err(anyhow!("Local node is not healthy.")).coded(Code::Unavailable);
        }

        tokio::select! {
            _ = crate::pool::shutdown_signal() => {
                return Err(anyhow!("Health wait interrupted before the local node became ready."))
                    .coded(Code::Unavailable);
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => {}
        }
    }
}

pub async fn status(json: bool) -> Result<()> {
    let node = load();
    let is_native = node
        .as_ref()
        .is_some_and(|n| n.engine == LocalEngine::Native);
    let state = if is_native {
        Some(if node.as_ref().is_some_and(native::is_native_running) {
            "running".to_string()
        } else {
            "stopped".to_string()
        })
    } else {
        container_state()
    };
    let running = state.as_deref() == Some("running");

    let healthy = match (&node, running) {
        (Some(n), true) => crate::fs_util::http_client(std::time::Duration::from_secs(2))?
            .get(format!("{}/health", n.base_url()))
            .send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false),
        _ => false,
    };

    let live_pid = if running {
        node.as_ref().and_then(|n| n.pid)
    } else {
        None
    };

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "running": running,
                "healthy": healthy,
                "state": state,
                "engine": node.as_ref().map(|n| n.engine),
                "containerRuntime": node.as_ref().and_then(|n| n.container_runtime),
                "sandbox": node.as_ref().and_then(|n| n.sandbox.clone()),
                "bindHost": node.as_ref().and_then(|n| n.bind_host.clone()),
                "pid": live_pid,
                "dataDir": node.as_ref().and_then(|n| n.data_dir.clone()),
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
            "Engine".dimmed().to_string(),
            match n.engine {
                LocalEngine::Native => match (running, live_pid) {
                    (true, Some(pid)) => format!("native (pid {pid})"),
                    _ => "native".to_string(),
                },
                LocalEngine::Container => {
                    let rt = n.container_runtime.unwrap_or(ContainerRuntime::Docker);
                    format!("container ({})", rt.binary())
                }
            },
        ]);
        if let Some(sb) = &n.sandbox {
            table.add_row(vec![
                "Sandbox".dimmed().to_string(),
                if sb == "direct" {
                    "disabled (direct)".yellow().to_string()
                } else {
                    sb.green().to_string()
                },
            ]);
        }
        table.add_row(vec![
            "URL".dimmed().to_string(),
            n.base_url().cyan().to_string(),
        ]);
        table.add_row(vec![
            "Instance".dimmed().to_string(),
            n.instance_id.dimmed().to_string(),
        ]);
        if let Some(dir) = &n.data_dir {
            table.add_row(vec![
                "Data dir".dimmed().to_string(),
                dir.dimmed().to_string(),
            ]);
        }
        if n.engine == LocalEngine::Container {
            table.add_row(vec![
                "Image".dimmed().to_string(),
                n.image.dimmed().to_string(),
            ]);
        }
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
    if load().is_some_and(|n| n.engine == LocalEngine::Native) {
        let out_lines = native::read_native_logs(lines)?;
        if json {
            let v = serde_json::json!({ "lines": out_lines });
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
        } else {
            println!("{}", out_lines.join("\n"));
        }
        return Ok(());
    }

    let rt = load()
        .and_then(|n| n.container_runtime)
        .unwrap_or_else(active_container_runtime);
    runtime_available(rt)?;
    if container_state_with(rt).is_none() {
        return Err(anyhow!(
            "No local node exists. Start one with 'knaix local up'."
        ));
    }
    let n = lines.to_string();
    let out = runtime_cmd(rt, &["logs", "--tail", &n, CONTAINER])
        .context("Could not read the node's logs")?;
    if json {
        let v = serde_json::json!({ "lines": out.lines().collect::<Vec<_>>() });
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
    } else {
        println!("{}", out);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::should_offer_default;

    /// The case that prompted this: a hosted node holds the default, so setup
    /// ended by telling the user to pass -n local to everything, forever.
    #[test]
    fn a_different_default_is_worth_asking_about() {
        assert_eq!(
            should_offer_default(Some("claude-9aeb349918")),
            Some("claude-9aeb349918".to_string())
        );
    }

    #[test]
    fn nothing_to_ask_when_there_is_no_default_or_it_is_already_local() {
        // up() grants the default when the slot is empty, so setup finds it set.
        assert_eq!(should_offer_default(None), None);
        assert_eq!(should_offer_default(Some("local")), None);
    }

    use super::*;

    #[test]
    fn parse_size_reads_docker_units() {
        assert_eq!(parse_size("512B"), Some(512));
        assert_eq!(
            parse_size("104.9MiB"),
            Some((104.9 * 1024.0 * 1024.0) as u64)
        );
        assert_eq!(parse_size("2GiB"), Some(2 * 1024 * 1024 * 1024));
        // A stopped container reports dashes; do not invent a number.
        assert_eq!(parse_size("--"), None);
        assert_eq!(parse_size(""), None);
        assert_eq!(parse_size("3PiB"), None, "a unit docker does not print");
    }

    #[test]
    fn parse_stats_line_reads_cpu_mem_and_bytes() {
        let (cpu, mem, used) = parse_stats_line("1.23%\t4.50%\t104.9MiB / 1.945GiB");
        assert_eq!(cpu, Some(1.23));
        assert_eq!(mem, Some(4.5));
        assert_eq!(used, Some((104.9 * 1024.0 * 1024.0) as u64));

        // A stopped container yields no numbers rather than zeros.
        assert_eq!(parse_stats_line("--\t--\t-- / --"), (None, None, None));
    }

    #[test]
    fn generated_instance_ids_are_v4_shaped() {
        // The node validates the shape, so a malformed id would be refused at
        // ingest rather than at start, long after it looked like it worked.
        let id = new_instance_id();
        assert_eq!(id.len(), 36);
        assert_eq!(id.chars().filter(|c| *c == '-').count(), 4);
        assert_eq!(&id[14..15], "4", "version nibble");
        assert!("89ab".contains(&id[19..20]), "variant nibble");
        assert_ne!(id, new_instance_id(), "ids must not repeat");
    }

    #[test]
    fn a_loopback_model_url_is_rewritten_to_reach_the_host() {
        // The address someone starts a model server on is exactly the one that
        // cannot work from inside the container.
        for raw in [
            "http://127.0.0.1:8081",
            "http://localhost:8081",
            "http://localhost:8081/v1",
        ] {
            let (out, rewritten) = reachable_from_container(raw);
            assert!(rewritten, "{raw} should be rewritten");
            assert!(out.contains(HOST_GATEWAY), "{raw} -> {out}");
            // The port and path have to survive, or it reaches the host and
            // then asks it for the wrong thing.
            assert!(out.contains("8081"), "{raw} -> {out} lost its port");
        }
        let (path, _) = reachable_from_container("http://localhost:8081/v1");
        assert!(path.ends_with("/v1"), "path must survive: {path}");
    }

    #[test]
    fn a_routable_model_url_is_left_alone() {
        for raw in ["http://192.168.1.50:8081", "https://models.example.com"] {
            let (out, rewritten) = reachable_from_container(raw);
            assert!(!rewritten, "{raw} should not be rewritten");
            assert_eq!(out, raw);
        }
    }

    #[test]
    fn an_unparseable_model_url_is_passed_through_untouched() {
        // Let the node report a bad URL rather than mangling it here.
        let (out, rewritten) = reachable_from_container("not a url");
        assert!(!rewritten);
        assert_eq!(out, "not a url");
    }

    #[test]
    fn the_node_is_published_to_this_machine_only() {
        // The node runs with A2A_AUTH_DISABLED and A2A_ALLOW_PRIVATE_NETWORK,
        // so the host interface in this mapping is the only thing standing
        // between a LAN peer and an unauthenticated corpus. A bare "8080:8080"
        // binds 0.0.0.0.
        for port in [8080u16, 9123] {
            let map = port_mapping(port);
            assert_eq!(map, format!("127.0.0.1:{port}:8080"));
            assert!(
                map.starts_with("127.0.0.1:"),
                "must name a loopback host interface: {map}"
            );
            assert_eq!(map.split(':').count(), 3, "host:host_port:container_port");
        }
    }

    #[test]
    fn a_wide_open_published_port_is_not_taken_for_loopback() {
        // What `docker port knaix-local 8080` prints for a mapping with no host
        // interface. Both families, either alone, and the v6 wildcard.
        for out in [
            "0.0.0.0:8080",
            "[::]:8080",
            "0.0.0.0:8080\n[::]:8080",
            "192.168.1.50:8080",
            // One good line does not redeem the other: the container is still
            // reachable from the segment.
            "127.0.0.1:8080\n0.0.0.0:8080",
            // A line docker never prints proves nothing.
            "127.0.0.1",
        ] {
            assert!(
                !published_on_loopback_only(out),
                "should not read as loopback: {out:?}"
            );
        }
    }

    #[test]
    fn a_loopback_published_port_is_left_alone() {
        // Reading these as exposed would re-create a correctly bound node on
        // every `up`.
        for out in [
            "127.0.0.1:8080",
            "[::1]:8080",
            "127.0.0.1:8080\n[::1]:8080",
            "127.0.1.1:9123",
        ] {
            assert!(
                published_on_loopback_only(out),
                "should be loopback: {out:?}"
            );
        }
    }

    #[test]
    fn a_container_running_another_image_is_not_ours_to_delete() {
        // `down` keeps the state file, so saved state on its own is a claim a
        // later container inherits without earning it. The only thing done with
        // that claim is `docker rm -f`, so it has to be the image that settles
        // ownership rather than the name.
        let ours = "ghcr.io/kovalentai/node-runtime:latest";
        assert!(image_matches(ours, ours));
        assert!(image_matches(
            ours,
            "  ghcr.io/kovalentai/node-runtime:latest\n"
        ));
        assert!(!image_matches(ours, "alpine:latest"));
        // A developer's own build is still theirs, and still not the released
        // tag, so the recorded image is the only thing worth comparing against.
        assert!(!image_matches(ours, "node-runtime:dev"));
        // State that records no image authorises nothing.
        assert!(!image_matches("", "alpine:latest"));
        assert!(!image_matches("  ", ""));
    }

    #[test]
    fn an_answer_docker_could_not_give_is_never_read_as_safe() {
        // `docker port` exits non-zero when the port is not published or the
        // daemon has gone, and the caller turns that into an empty string. The
        // node whose binding cannot be established is the one that must not be
        // left running with its authentication off.
        for out in ["", "\n", "   ", "\n\n"] {
            assert!(
                !published_on_loopback_only(out),
                "silence must not read as loopback: {out:?}"
            );
        }
    }

    #[test]
    fn what_up_publishes_reads_back_as_loopback() {
        // Ties the two halves together: the mapping the CLI writes must be one
        // the upgrade check accepts, or `up` re-creates the node forever.
        let published = port_mapping(8080);
        let host_binding = published.rsplit_once(':').unwrap().0;
        assert!(published_on_loopback_only(host_binding));
    }

    #[test]
    fn the_local_node_is_addressed_on_loopback() {
        let node = saved(9123, None, None);
        assert_eq!(node.base_url(), "http://127.0.0.1:9123");
    }

    #[test]
    fn state_written_under_the_old_llama_keys_still_loads() {
        // Anyone upgrading has a local.json written under the old names.
        // Failing to read it would silently drop them back to the mock.
        let json = r#"{"port":8080,"instance_id":"a","image":"i","llama_url":"http://h:11434","llama_model":"qwen3.5:latest"}"#;
        let node: LocalNode = serde_json::from_str(json).unwrap();
        assert_eq!(node.model.as_deref(), Some("qwen3.5:latest"));
        assert_eq!(node.model_url.as_deref(), Some("http://h:11434"));
    }

    #[test]
    fn the_model_and_its_server_survive_a_round_trip() {
        let node = saved(8080, Some("http://h:11434"), Some("qwen3.5:latest"));
        let json = serde_json::to_string(&node).unwrap();
        let back: LocalNode = serde_json::from_str(&json).unwrap();
        assert_eq!(back.model_url.as_deref(), Some("http://h:11434"));
        assert_eq!(back.model.as_deref(), Some("qwen3.5:latest"));
    }

    #[test]
    fn state_written_before_the_model_url_existed_still_loads() {
        // Someone upgrading has a local.json with no model server in it.
        // Failing to parse would look like the node was never started.
        let old = r#"{"port":8080,"instance_id":"abc","image":"img"}"#;
        let node: LocalNode = serde_json::from_str(old).expect("old state must still parse");
        assert_eq!(node.port, 8080);
        assert_eq!(node.model_url, None);
        assert_eq!(node.model, None);
        assert_eq!(node.remote_id, None);
        assert_eq!(node.relay_pid, None);
    }

    fn saved(port: u16, url: Option<&str>, model: Option<&str>) -> LocalNode {
        LocalNode {
            port,
            instance_id: "x".into(),
            image: "img".into(),
            engine: LocalEngine::Container,
            container_runtime: None,
            pid: None,
            data_dir: None,
            sandbox: None,
            bind_host: None,
            model_url: url.map(String::from),
            model: model.map(String::from),
            remote_id: None,
            relay_pid: None,
            generation_timeout_secs: None,
            api_keys: Vec::new(),
        }
    }

    #[test]
    fn a_bare_up_reuses_the_server_and_its_model() {
        // The model name is half of the choice: reusing the server but
        // dropping the name turns every Ollama question into a 404.
        let node = saved(9000, Some("http://h:11434"), Some("qwen3.5:latest"));
        let launch = resolve_launch(Some(&node), None, None, None, false, None);
        assert_eq!(launch.model_url.as_deref(), Some("http://h:11434"));
        assert_eq!(launch.model.as_deref(), Some("qwen3.5:latest"));
        assert_eq!(launch.port, 9000, "the port is part of what was chosen");
        assert!(launch.remembered);
    }

    #[test]
    fn a_different_server_does_not_inherit_the_old_model_name() {
        // Model names are the server's, not the machine's: qwen3.5:latest
        // means nothing to a vLLM that hosts something else.
        let node = saved(8080, Some("http://h:11434"), Some("qwen3.5:latest"));
        let launch = resolve_launch(
            Some(&node),
            None,
            Some("http://h:8000".into()),
            None,
            false,
            None,
        );
        assert_eq!(launch.model_url.as_deref(), Some("http://h:8000"));
        assert_eq!(launch.model, None);
        assert!(!launch.remembered);
    }

    #[test]
    fn restating_the_same_server_keeps_its_model() {
        let node = saved(8080, Some("http://h:11434"), Some("qwen3.5:latest"));
        let launch = resolve_launch(
            Some(&node),
            None,
            Some("http://h:11434".into()),
            None,
            false,
            None,
        );
        assert_eq!(launch.model.as_deref(), Some("qwen3.5:latest"));
    }

    #[test]
    fn an_explicit_model_beats_the_remembered_one() {
        let node = saved(8080, Some("http://h:11434"), Some("qwen3.5:latest"));
        let launch = resolve_launch(
            Some(&node),
            None,
            None,
            Some("phi4:latest".into()),
            false,
            None,
        );
        assert_eq!(launch.model.as_deref(), Some("phi4:latest"));
        assert_eq!(launch.model_url.as_deref(), Some("http://h:11434"));
    }

    #[test]
    fn mock_clears_the_whole_choice_deliberately() {
        let node = saved(8080, Some("http://h:11434"), Some("qwen3.5:latest"));
        let launch = resolve_launch(Some(&node), None, None, None, true, None);
        assert_eq!(launch.model_url, None);
        assert_eq!(launch.model, None);
        assert!(!launch.remembered, "asked for, not reused");
    }

    #[test]
    fn a_first_start_defaults_quietly() {
        let launch = resolve_launch(None, None, None, None, false, None);
        assert_eq!(launch.port, DEFAULT_PORT);
        assert_eq!(launch.model_url, None);
        assert!(!launch.remembered);
    }

    #[test]
    fn the_image_can_be_overridden_for_local_builds() {
        // Default points at the published image; developers run their own tag.
        assert!(image().contains("node-runtime") || !image().is_empty());
    }

    #[test]
    fn a_refusal_from_the_node_is_quoted_back() {
        // The node fails closed on generation and says why; that sentence is
        // the only thing that tells a broken model from a slow one.
        assert_eq!(
            generation_error_message(
                r#"{"message":"The local model runtime is not reachable.","code":"generation_unavailable"}"#
            )
            .unwrap(),
            "The local model runtime is not reachable."
        );
        assert_eq!(
            generation_error_message(r#"{"error":"Local generation failed."}"#).unwrap(),
            "Local generation failed."
        );
        assert!(generation_error_message("<html>502</html>").is_none());
        assert!(generation_error_message(r#"{"message":"   "}"#).is_none());
    }

    #[test]
    fn a_served_model_always_gets_a_timeout_long_enough_to_reason() {
        // The node's own default is a minute, and the picker offers models that
        // routinely need longer to reach the first word. Left unset, those
        // timed out on every question.
        assert_eq!(
            generation_timeout_ms(Some("http://localhost:11434"), None),
            Some(DEFAULT_GENERATION_TIMEOUT_SECS * 1000)
        );
        // The whole point of the default. Enforced at compile time so lowering
        // it back under the node's own minute cannot build.
        const { assert!(DEFAULT_GENERATION_TIMEOUT_SECS * 1000 > 60_000) };
    }

    #[test]
    fn an_explicit_timeout_still_wins_and_the_mock_needs_none() {
        assert_eq!(
            generation_timeout_ms(Some("http://localhost:11434"), Some(30)),
            Some(30_000)
        );
        // No model server means the mock, which answers from the chunks it
        // already retrieved and has nothing to wait for.
        assert_eq!(generation_timeout_ms(None, None), None);
        // A value from a hand-edited state file is honoured whichever it is.
        assert_eq!(generation_timeout_ms(None, Some(45)), Some(45_000));
    }

    #[test]
    fn an_absurd_timeout_cannot_wrap_into_a_short_one() {
        // Release builds do not check overflow, so a plain multiply turns a
        // request for a long timeout into a sub-second one in silence.
        assert_eq!(
            generation_timeout_ms(Some("http://x"), Some(u64::MAX)),
            Some(u64::MAX)
        );
    }

    fn model(id: &str, gb: Option<u64>) -> crate::model_server::ModelInfo {
        crate::model_server::ModelInfo {
            id: id.to_string(),
            size_bytes: gb.map(|g| g * (1 << 30)),
            local: true,
        }
    }

    #[test]
    fn the_picker_leads_with_what_this_machine_runs_well() {
        let total = 16 * (1 << 30);
        let ordered = order_by_fit(
            vec![
                model("huge", Some(30)),
                model("tight", Some(10)),
                model("small", Some(4)),
            ],
            total,
        );
        let ids: Vec<&str> = ordered.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["small", "tight", "huge"]);
    }

    #[test]
    fn an_unmeasured_model_keeps_its_place_near_the_front() {
        // Most servers report no size. Sinking them below models known to be a
        // poor fit would bury the only choice a non-Ollama user has.
        let total = 16 * (1 << 30);
        let ordered = order_by_fit(
            vec![model("huge", Some(30)), model("unmeasured", None)],
            total,
        );
        assert_eq!(ordered[0].id, "unmeasured");
    }

    #[test]
    fn a_model_line_carries_its_size_and_whether_it_fits() {
        let total = 16 * (1 << 30);
        assert_eq!(
            describe_model(&model("small", Some(4)), total),
            "small  (4.0 GB, fits comfortably)"
        );
        assert_eq!(
            describe_model(&model("huge", Some(30)), total),
            "huge  (30.0 GB, larger than this machine can hold)"
        );
        // Nothing is claimed about a model the server never measured.
        assert_eq!(describe_model(&model("plain", None), total), "plain");
    }

    #[test]
    fn without_a_memory_reading_no_model_is_judged() {
        // total_memory() returning 0 means the probe failed. Every model is
        // then offered plainly rather than all of them being called too large.
        assert_eq!(describe_model(&model("any", Some(30)), 0), "any  (30.0 GB)");
    }

    /// The relay and the login snapshot, against a stand-in docker and a fake
    /// control plane that also plays the node.
    #[cfg(unix)]
    mod relaying {
        use super::*;
        use crate::config::{Config, ScratchHome};
        use crate::nodes::KnaixContext;
        use crate::testing::{args_of, fake_api, fake_tool, FakeApi};
        use serde_json::{json, Value};

        const CONNECT: &str = "POST /api/instances/local/connect";
        const TELEMETRY: &str = "POST /api/instances/c-1/telemetry";

        /// A docker whose node is running, logging two lines, and measured in
        /// whichever format it is asked for.
        const RUNNING: &str = r#"case "$1" in
  info) echo 27.0.0 ;;
  inspect) echo running ;;
  logs) echo "store open"; echo "query answered" ;;
  stats) case "$4" in
      *MemUsage*) printf '12.5%%\t3.0%%\t104.9MiB / 7.6GiB\n' ;;
      *) echo "12.5% 3.0%" ;;
    esac ;;
esac"#;

        fn ctx(api: &str, token: Option<&str>) -> KnaixContext {
            KnaixContext {
                config: Config {
                    token: token.map(String::from),
                    api_url: api.into(),
                    ..Config::default()
                },
                client: reqwest::Client::new(),
                output_format: "text".into(),
                quiet: true,
                verbose: false,
            }
        }

        /// A node served by `api`, which answers its health check.
        fn node_at(api: &FakeApi) -> LocalNode {
            let port = api.url.rsplit(':').next().unwrap().parse().unwrap();
            let mut node = saved(port, None, Some("llama3"));
            node.instance_id = "0b5e8a4c-1d2f-4e3a-9b8c-7d6e5f4a3b2c".into();
            node
        }

        fn pushes(api: &FakeApi) -> Vec<Value> {
            api.calls()
                .into_iter()
                .filter(|c| c.route == TELEMETRY)
                .map(|c| c.body)
                .collect()
        }

        #[tokio::test]
        async fn the_relay_sends_a_sample_and_only_new_log_lines_until_told_to_stop() {
            let home = ScratchHome::new();
            let docker = fake_tool(&home.0, "docker", RUNNING);
            let _docker = UseDocker::new(&docker);
            let api = fake_api(vec![
                ("GET /health", 200, json!({})),
                (TELEMETRY, 500, json!({})),
            ])
            .await;
            let node = node_at(&api);
            let after_two = async {
                while pushes(&api).len() < 2 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };

            let signed_in = ctx(&api.url, Some("sess"));
            let relayed = relay_loop(
                &signed_in,
                &node,
                "c-1",
                Duration::from_millis(10),
                after_two,
            );
            tokio::time::timeout(Duration::from_secs(10), relayed)
                .await
                .unwrap()
                .unwrap();

            let pushed = pushes(&api);
            assert_eq!(pushed.len(), 2, "a refused push does not stop the relay");
            let metrics = &pushed[0]["metrics"];
            assert_eq!(metrics["healthy"], true);
            assert_eq!(metrics["cpuPct"], 12.5);
            assert_eq!(metrics["memPct"], 3.0);
            assert_eq!(metrics["memUsedBytes"], (104.9 * 1024.0 * 1024.0) as u64);
            assert!(metrics["latencyMs"].is_u64());
            assert_eq!(pushed[0]["logs"], json!(["store open", "query answered"]));
            let telemetry = api
                .calls()
                .into_iter()
                .find(|c| c.route == TELEMETRY)
                .unwrap();
            assert_eq!(telemetry.auth.as_deref(), Some("Bearer sess"));
            let logs: Vec<String> = args_of(&docker)
                .into_iter()
                .filter(|a| a.starts_with("logs "))
                .collect();
            assert_eq!(logs[0], "logs --tail 30 knaix-local", "a recent tail first");
            assert!(
                logs[1].starts_with("logs --since "),
                "then only what is new: {logs:?}"
            );
        }

        #[tokio::test]
        async fn a_node_that_cannot_be_measured_or_reached_is_sent_as_such() {
            let home = ScratchHome::new();
            let docker = fake_tool(&home.0, "docker", "exit 1");
            let _docker = UseDocker::new(&docker);
            let api = fake_api(vec![(TELEMETRY, 200, Value::Null)]).await;
            let node = node_at(&api);
            let after_one = async {
                while pushes(&api).is_empty() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };

            let signed_in = ctx(&api.url, Some("sess"));
            let relayed = relay_loop(
                &signed_in,
                &node,
                "c-1",
                Duration::from_millis(10),
                after_one,
            );
            tokio::time::timeout(Duration::from_secs(10), relayed)
                .await
                .unwrap()
                .unwrap();

            let pushed = &pushes(&api)[0];
            assert_eq!(
                pushed["metrics"]["healthy"], false,
                "no health route answers"
            );
            for gone in ["cpuPct", "memPct", "memUsedBytes"] {
                assert_eq!(pushed["metrics"][gone], Value::Null, "{gone}");
            }
            assert_eq!(pushed["logs"], json!([]));
        }

        #[tokio::test]
        async fn after_login_a_running_node_is_registered_and_sends_one_sample() {
            let home = ScratchHome::new();
            let docker = fake_tool(&home.0, "docker", RUNNING);
            let _docker = UseDocker::new(&docker);
            let reply = json!({"data": {"clientId": "c-1"}});
            let api = fake_api(vec![
                (CONNECT, 200, reply),
                (TELEMETRY, 200, Value::Null),
                ("GET /health", 200, json!({})),
            ])
            .await;
            let node = node_at(&api);
            save(&node).unwrap();

            connect_snapshot_inner(&ctx(&api.url, Some("sess"))).await;

            let calls = api.calls();
            let register = calls.iter().find(|c| c.route == CONNECT).unwrap();
            assert_eq!(register.auth.as_deref(), Some("Bearer sess"));
            assert_eq!(register.body["localInstanceId"], node.instance_id);
            assert_eq!(register.body["port"], node.port);
            assert_eq!(register.body["model"], "llama3");
            assert!(register.body["name"]
                .as_str()
                .unwrap()
                .starts_with("Local node"));
            assert_eq!(pushes(&api).len(), 1);
            assert_eq!(
                pushes(&api)[0]["logs"],
                json!(["store open", "query answered"])
            );
            assert!(args_of(&docker).contains(&"logs --tail 30 knaix-local".to_string()));
            assert_eq!(load().unwrap().remote_id.as_deref(), Some("c-1"));
        }

        #[test]
        fn the_readers_for_top_and_reports_ask_docker_and_survive_its_silence() {
            let home = ScratchHome::new();
            assert_eq!(container_usage(), None, "no docker");
            assert!(recent_container_logs(5).is_empty());
            assert!(log_lines(5).is_err());

            let running = fake_tool(&home.0, "docker", RUNNING);
            let docker = UseDocker::new(&running);
            assert_eq!(container_usage(), Some((12.5, 3.0)));
            assert_eq!(log_lines(5).unwrap(), ["store open", "query answered"]);
            assert_eq!(recent_container_logs(5), ["store open", "query answered"]);
            assert!(args_of(&running).contains(&"logs --tail 5 knaix-local".to_string()));
            drop(docker);

            // Running, but measured as dashes and saying nothing when asked.
            let quiet = fake_tool(
                &home.0,
                "docker2",
                r#"case "$1" in info) echo 27 ;; inspect) echo running ;; stats) echo "-- --" ;; esac"#,
            );
            let docker = UseDocker::new(&quiet);
            assert_eq!(container_usage(), None);
            assert_eq!(
                docker_version(Duration::from_secs(5)),
                Probe::Answered("27".into())
            );
            assert_eq!(
                docker_probe(&["logs", "knaix-local"], Duration::from_secs(5)),
                Probe::Absent,
                "an empty answer is no answer"
            );
            drop(docker);

            let stopped = fake_tool(
                &home.0,
                "docker3",
                r#"case "$1" in info) echo 27 ;; *) exit 1 ;; esac"#,
            );
            let _docker = UseDocker::new(&stopped);
            let err = log_lines(5).unwrap_err();
            assert_eq!(
                err.to_string(),
                "No local node exists. Start one with 'knaix local up'."
            );
        }

        #[tokio::test]
        async fn the_login_snapshot_returns_at_once_with_no_node() {
            let _home = ScratchHome::new();
            tokio::time::timeout(Duration::from_secs(5), connect_snapshot())
                .await
                .unwrap();
        }

        #[tokio::test]
        async fn after_login_nothing_is_registered_without_a_running_node_a_session_or_an_id() {
            let home = ScratchHome::new();
            let api = fake_api(vec![
                (CONNECT, 200, json!({"data": {}})),
                (TELEMETRY, 200, Value::Null),
            ])
            .await;
            let signed_in = ctx(&api.url, Some("sess"));

            // No node at all, then one with no docker to ask.
            connect_snapshot_inner(&signed_in).await;
            save(&node_at(&api)).unwrap();
            connect_snapshot_inner(&signed_in).await;
            // Docker, but the node is stopped.
            let stopped = fake_tool(
                &home.0,
                "docker",
                r#"case "$1" in info) echo 27 ;; inspect) echo exited ;; esac"#,
            );
            let docker = UseDocker::new(&stopped);
            connect_snapshot_inner(&signed_in).await;
            assert!(api.calls().is_empty(), "{:?}", api.calls());
            drop(docker);

            let running = fake_tool(&home.0, "docker2", RUNNING);
            let _docker = UseDocker::new(&running);
            connect_snapshot_inner(&ctx(&api.url, None)).await;
            assert!(
                api.calls().is_empty(),
                "no session, nothing to register with"
            );

            // Registered, but the control plane named no node.
            connect_snapshot_inner(&signed_in).await;
            assert_eq!(api.calls().len(), 1);
            assert_eq!(load().unwrap().remote_id, None);

            let refusing = fake_api(vec![(CONNECT, 403, json!({"error": "no"}))]).await;
            save(&node_at(&refusing)).unwrap();
            connect_snapshot_inner(&ctx(&refusing.url, Some("sess"))).await;
            assert_eq!(load().unwrap().remote_id, None);
        }
    }

    /// `local setup` past its terminal check, answered from a script.
    #[cfg(unix)]
    mod choosing {
        use super::*;
        use crate::ask::scripted::{script, Answer::*};
        use crate::config::ScratchHome;
        use crate::model_server::{FoundServer, ModelInfo};
        use crate::testing::{args_of, fake_api, fake_tool, FakeApi};
        use serde_json::json;

        const START: &str = "Start the local node now?";
        const RESTART: &str = "The node is running with the previous choice. Restart it now?";
        const CHAT: &str = "POST /v1/chat/completions";

        /// One server playing both the model server and the node.
        async fn server(chat: u16, reply: serde_json::Value) -> FakeApi {
            fake_api(vec![
                ("GET /v1/models", 200, json!({"data": [{"id": "qwen"}]})),
                (CHAT, chat, reply),
                ("GET /health", 200, json!({})),
                ("POST /api/query/answer", 200, json!({})),
            ])
            .await
        }

        fn port_of(api: &FakeApi) -> u16 {
            api.url.rsplit(':').next().unwrap().parse().unwrap()
        }

        fn found(url: &str, models: Vec<ModelInfo>) -> FoundServer {
            FoundServer {
                url: url.into(),
                label: "Ollama".into(),
                models,
            }
        }

        fn sized(id: &str, bytes: u64) -> ModelInfo {
            ModelInfo {
                id: id.into(),
                size_bytes: Some(bytes),
                local: true,
            }
        }

        /// A docker with a node by our name, `running` or not, that `run`
        /// starts and `rm` removes.
        fn docker(home: &ScratchHome, running: bool) -> String {
            let docker = fake_tool(
                &home.0,
                "docker",
                r#"case "$1" in
  info) echo 27.0.0 ;;
  inspect) [ -e "$0.state" ] || exit 1; cat "$0.state" ;;
  image) exit 0 ;;
  rm) rm -f "$0.state" ;;
  run) echo running > "$0.state" ;;
esac"#,
            );
            if running {
                std::fs::write(format!("{docker}.state"), "running").unwrap();
            }
            docker
        }

        fn default_node() -> Option<String> {
            crate::config::load_stored_config().default_node_id
        }

        fn set_default_node(id: &str) {
            let mut cfg = crate::config::load_stored_config();
            cfg.default_node_id = Some(id.into());
            crate::config::save_config(&cfg).unwrap();
        }

        #[tokio::test]
        async fn backing_out_of_the_first_choice_changes_nothing() {
            let _home = ScratchHome::new();
            let ask = script(vec![Pick(None)]);

            choose(&ask, None, Vec::new()).await.unwrap();

            let asked = &ask.asked.borrow()[0];
            assert_eq!(asked.prompt, "What should answer?");
            assert_eq!(
                asked.items,
                [
                    "A server somewhere else...",
                    "No model: the deterministic mock (retrieval and citations stay real)"
                ]
            );
            assert_eq!((asked.default, asked.fuzzy), (0, false));
            assert!(load().is_none());
        }

        #[tokio::test]
        async fn choosing_the_mock_forgets_the_model_and_can_leave_the_node_as_it_is() {
            let home = ScratchHome::new();
            let docker = docker(&home, true);
            let _docker = UseDocker::new(&docker);
            let before = saved(8080, Some("http://localhost:11434"), Some("llama3"));
            save(&before).unwrap();
            let servers = vec![
                found("http://localhost:1234", Vec::new()),
                found("http://localhost:11434", vec![sized("llama3", 1 << 30)]),
                found("http://localhost:8000", vec![sized("a", 1), sized("b", 1)]),
            ];
            let ask = script(vec![Pick(Some(4)), Confirm(false)]);

            choose(&ask, Some(before), servers).await.unwrap();

            let first = &ask.asked.borrow()[0];
            assert_eq!(first.default, 1, "the cursor starts on what is chosen");
            assert_eq!(
                first.items[0],
                "Ollama at http://localhost:1234 (no models pulled)"
            );
            assert_eq!(first.items[1], "Ollama at http://localhost:11434 (1 model)");
            assert_eq!(first.items[2], "Ollama at http://localhost:8000 (2 models)");
            assert_eq!(ask.prompts()[1], RESTART);
            let node = load().unwrap();
            assert_eq!((node.model_url, node.model), (None, None));
            assert_eq!(node.instance_id, "x", "the store is the same one");
            assert!(
                !args_of(&docker).iter().any(|a| a.starts_with("rm ")),
                "left running"
            );
        }

        #[tokio::test]
        async fn a_found_servers_models_are_offered_by_fit_and_the_one_chosen_is_checked_then_run()
        {
            let home = ScratchHome::new();
            let docker = docker(&home, true);
            let _docker = UseDocker::new(&docker);
            let api = server(200, json!({"choices": []})).await;
            let before = saved(port_of(&api), Some(&api.url), Some("unsized"));
            save(&before).unwrap();
            set_default_node("hosted-1");
            let models = vec![
                sized("huge", u64::MAX / 2),
                ModelInfo {
                    id: "cloud".into(),
                    size_bytes: Some(300),
                    local: false,
                },
                sized("small", 1 << 20),
                ModelInfo::unmeasured("unsized".into()),
            ];
            let ask = script(vec![
                Pick(Some(0)),
                Pick(Some(2)),
                Confirm(true),
                Confirm(true),
            ]);

            choose(&ask, Some(before), vec![found(&api.url, models)])
                .await
                .unwrap();

            let asked = ask.asked.borrow();
            let models = &asked[1];
            assert_eq!(models.prompt, "Which model?");
            assert!(models.fuzzy);
            let ids: Vec<&str> = models
                .items
                .iter()
                .map(|i| i.split_whitespace().next().unwrap())
                .collect();
            assert_eq!(
                ids,
                ["small", "unsized", "huge"],
                "the best fits first; nothing hosted elsewhere"
            );
            assert_eq!(models.default, 1, "the cursor starts on the model in use");
            assert!(
                models.items[2].contains("larger than this machine can hold"),
                "{}",
                models.items[2]
            );
            assert_eq!(asked[2].prompt, RESTART);
            assert_eq!(
                asked[3].prompt,
                "Make local your default node instead of hosted-1?"
            );
            let check = api.calls().into_iter().find(|c| c.route == CHAT).unwrap();
            assert_eq!(check.body["model"], "huge");
            assert_eq!(check.body["max_tokens"], 1);
            let node = load().unwrap();
            assert_eq!(
                (node.model_url.as_deref(), node.model.as_deref()),
                (Some(api.url.as_str()), Some("huge"))
            );
            let calls = args_of(&docker);
            assert!(
                calls.contains(&"rm -f knaix-local".to_string()),
                "{calls:#?}"
            );
            let run = calls.iter().find(|c| c.starts_with("run ")).unwrap();
            assert!(run.contains("-e LLAMA_MODEL_ID=huge "), "{run}");
            assert_eq!(default_node().as_deref(), Some("local"));
        }

        #[tokio::test]
        async fn a_server_typed_in_is_asked_and_a_model_that_will_not_answer_can_be_dropped_or_kept(
        ) {
            let home = ScratchHome::new();
            let api = server(500, json!({"error": {"message": "model not loaded"}})).await;
            let typed = format!("  {}/ ", api.url);

            let ask = script(vec![Pick(Some(0)), Text(typed.clone()), Confirm(false)]);
            choose(&ask, None, Vec::new()).await.unwrap();
            assert_eq!(ask.prompts()[2], "Remember it anyway?");
            assert!(load().is_none(), "dropped");
            let check = api.calls().into_iter().find(|c| c.route == CHAT).unwrap();
            assert_eq!(
                check.body["model"], "qwen",
                "the one model is chosen for them"
            );

            let _docker = UseDocker::new(docker(&home, false));
            let ask = script(vec![
                Pick(Some(0)),
                Text(typed),
                Confirm(true),
                Confirm(false),
            ]);
            choose(&ask, None, Vec::new()).await.unwrap();
            assert_eq!(ask.prompts()[3], START);
            let node = load().unwrap();
            assert_eq!(node.model_url.as_deref(), Some(api.url.as_str()), "trimmed");
            assert_eq!(node.model.as_deref(), Some("qwen"));
            assert_eq!(node.port, DEFAULT_PORT, "never started, so the defaults");
        }

        #[tokio::test]
        async fn a_server_typed_in_that_does_not_answer_can_still_be_remembered() {
            let _home = ScratchHome::new();
            let closed = {
                let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port())
            };

            let ask = script(vec![Pick(Some(0)), Text(closed.clone()), Confirm(false)]);
            choose(&ask, None, Vec::new()).await.unwrap();
            assert_eq!(
                ask.prompts()[2],
                "Nothing answered there. Remember it anyway?"
            );
            assert!(load().is_none());

            for (name, model) in [("", None), ("  qwen ", Some("qwen"))] {
                let ask = script(vec![
                    Pick(Some(0)),
                    Text(closed.clone()),
                    Confirm(true),
                    Text(name.into()),
                    Confirm(false),
                ]);
                choose(&ask, None, Vec::new()).await.unwrap();
                assert!(
                    ask.prompts()[3].starts_with("Model to request"),
                    "{:?}",
                    ask.prompts()
                );
                assert_eq!(
                    ask.prompts()[4],
                    START,
                    "no generation check against a server that is not there"
                );
                let node = load().unwrap();
                assert_eq!(node.model_url.as_deref(), Some(closed.as_str()));
                assert_eq!(node.model.as_deref(), model);
            }
        }

        #[tokio::test]
        async fn a_prompt_that_fails_is_an_error_and_saves_nothing() {
            let _home = ScratchHome::new();
            let closed = "http://127.0.0.1:9";

            let typed = choose(&script(vec![Pick(Some(0)), Broken]), None, Vec::new()).await;
            assert_eq!(typed.unwrap_err().to_string(), "the terminal went away");
            let named = script(vec![
                Pick(Some(0)),
                Text(closed.into()),
                Confirm(true),
                Broken,
            ]);
            assert!(choose(&named, None, Vec::new()).await.is_err());
            assert!(load().is_none());
        }

        #[tokio::test]
        async fn backing_out_of_the_model_list_changes_nothing() {
            let _home = ScratchHome::new();
            let models = vec![sized("a", 1 << 20), sized("b", 1 << 20)];
            let ask = script(vec![Pick(Some(0)), Pick(None)]);

            choose(&ask, None, vec![found("http://localhost:11434", models)])
                .await
                .unwrap();

            assert!(load().is_none());
        }

        #[tokio::test]
        async fn a_node_started_from_setup_can_leave_another_node_the_default() {
            let home = ScratchHome::new();
            let docker = docker(&home, false);
            let _docker = UseDocker::new(&docker);
            let api = server(200, json!({})).await;
            save(&saved(port_of(&api), None, None)).unwrap();
            set_default_node("hosted-1");
            let ask = script(vec![Pick(Some(1)), Confirm(true), Confirm(false)]);

            choose(&ask, load(), Vec::new()).await.unwrap();

            assert_eq!(
                ask.prompts()[1..],
                [
                    START.to_string(),
                    "Make local your default node instead of hosted-1?".into()
                ]
            );
            let run = args_of(&docker)
                .into_iter()
                .find(|c| c.starts_with("run "))
                .unwrap();
            assert!(run.contains("GENERATION_PROVIDER=mock"), "{run}");
            assert!(
                !args_of(&docker).iter().any(|c| c.starts_with("rm ")),
                "nothing to stop"
            );
            assert_eq!(default_node().as_deref(), Some("hosted-1"));

            // Already the default: nothing to offer.
            set_default_node("local");
            std::fs::remove_file(format!("{docker}.state")).unwrap();
            let ask = script(vec![Pick(Some(1)), Confirm(true)]);
            choose(&ask, load(), Vec::new()).await.unwrap();
            assert_eq!(ask.prompts().len(), 2, "{:?}", ask.prompts());
        }

        #[test]
        fn resolve_launch_mode_and_container_runtime_helpers() {
            assert_eq!(
                resolve_launch_mode(false, None, false, false).unwrap(),
                LaunchMode::Native
            );
            assert_eq!(
                resolve_launch_mode(true, None, false, false).unwrap(),
                LaunchMode::Native
            );
            assert_eq!(
                resolve_launch_mode(false, Some("auto"), false, false).unwrap(),
                LaunchMode::Container(ContainerChoice::Auto)
            );
            assert_eq!(
                resolve_launch_mode(false, Some("docker"), false, false).unwrap(),
                LaunchMode::Container(ContainerChoice::Runtime(ContainerRuntime::Docker))
            );
            assert_eq!(
                resolve_launch_mode(false, Some("podman"), false, false).unwrap(),
                LaunchMode::Container(ContainerChoice::Runtime(ContainerRuntime::Podman))
            );
            assert_eq!(
                resolve_launch_mode(false, None, true, false).unwrap(),
                LaunchMode::Container(ContainerChoice::Runtime(ContainerRuntime::Docker))
            );
            assert_eq!(
                resolve_launch_mode(false, None, false, true).unwrap(),
                LaunchMode::Container(ContainerChoice::Runtime(ContainerRuntime::Podman))
            );
            assert!(resolve_launch_mode(false, Some("nerdctl"), false, false).is_err());

            assert_eq!(ContainerRuntime::Docker.binary(), "docker");
            assert_eq!(ContainerRuntime::Podman.binary(), "podman");
            assert_eq!(ContainerRuntime::Docker.label(), "Docker");
            assert_eq!(ContainerRuntime::Podman.label(), "Podman");
            assert!(ContainerRuntime::Docker.needs_add_host());
            assert!(!ContainerRuntime::Podman.needs_add_host());
            assert_eq!(
                reachable_from_container_for("http://127.0.0.1:11434", ContainerRuntime::Podman),
                ("http://host.containers.internal:11434/".to_string(), true)
            );
            assert_eq!(
                reachable_from_container_for("http://127.0.0.1:11434", ContainerRuntime::Docker),
                ("http://host.docker.internal:11434/".to_string(), true)
            );
        }

        #[test]
        fn podman_auto_detection_and_doctor_version_probe() {
            let home = ScratchHome::new();
            let podman_bin = fake_tool(
                &home.0,
                "podman",
                r#"case "$1" in
  --version) echo "podman version 5.2.0" ;;
  info) echo "5.2.0" ;;
  inspect) echo "running" ;;
esac"#,
            );
            let _podman = UsePodman::new(&podman_bin);

            // Docker is absent in unit tests by default, so auto-detect picks Podman.
            assert_eq!(
                resolve_container_runtime(ContainerChoice::Auto).unwrap(),
                ContainerRuntime::Podman
            );
            let (rt, probe) = container_runtime_version(Duration::from_secs(5));
            assert_eq!(rt, ContainerRuntime::Podman);
            assert_eq!(probe, Probe::Answered("5.2.0".to_string()));
            assert_eq!(summarize_within(Duration::from_secs(5)).state, "running");
        }
    }
}
