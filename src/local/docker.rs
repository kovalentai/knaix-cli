use super::*;

/// Supported OCI container engines when running in container mode.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ContainerRuntime {
    Docker,
    Podman,
}

impl ContainerRuntime {
    /// Executable name invoked on PATH.
    pub fn binary(self) -> &'static str {
        match self {
            Self::Docker => "docker",
            Self::Podman => "podman",
        }
    }

    /// Human-readable name for error and status messages.
    pub fn label(self) -> &'static str {
        match self {
            Self::Docker => "Docker",
            Self::Podman => "Podman",
        }
    }

    /// Hostname that resolves to the host machine from inside the container.
    ///
    /// Docker Desktop provides `host.docker.internal` (mapped via `--add-host`
    /// on Linux); Podman provides `host.containers.internal` automatically.
    pub fn host_gateway(self) -> &'static str {
        match self {
            Self::Docker => HOST_GATEWAY,
            Self::Podman => PODMAN_HOST_GATEWAY,
        }
    }

    /// Whether Linux needs `--add-host <gateway>:host-gateway` passed to `run`.
    pub fn needs_add_host(self) -> bool {
        matches!(self, Self::Docker)
    }

    /// Go template passed to `<runtime> info --format` to verify daemon health
    /// and fetch the server/engine version.
    pub fn info_version_format(self) -> &'static str {
        match self {
            Self::Docker => "{{.ServerVersion}}",
            Self::Podman => "{{.Version.Version}}",
        }
    }

    /// Parse a user-supplied runtime name, failing closed on unknown values.
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "docker" => Ok(Self::Docker),
            "podman" => Ok(Self::Podman),
            other => Err(anyhow!(
                "Unsupported container runtime '{}'. Use 'docker' or 'podman'.",
                other
            ))
            .coded(Code::Usage),
        }
    }
}

/// Hostname Docker Desktop resolves to the host, and which `--add-host` below
/// maps on Linux, where it does not exist by default.
pub(super) const HOST_GATEWAY: &str = "host.docker.internal";

/// Hostname Podman resolves to the host automatically (rootless and rootful).
pub(super) const PODMAN_HOST_GATEWAY: &str = "host.containers.internal";

/// Host interface the node is published on.
///
/// Naming it is the whole point. A mapping written `8080:8080` binds every
/// interface, which on a laptop means the coffee-shop Wi-Fi, and the node runs
/// with its authentication disabled on the premise that only this machine can
/// reach it. The premise has to be enforced here or it is not true.
pub(super) const LOOPBACK_HOST: &str = "127.0.0.1";

/// The `-p` argument that publishes the node to this machine and nowhere else.
pub(super) fn port_mapping(port: u16) -> String {
    format!("{}:{}:8080", LOOPBACK_HOST, port)
}

/// Whether a running container is the node the state file describes.
///
/// Saved state alone does not establish it. `down` keeps the file so the corpus
/// and the identity survive a stop, which means a container that later takes the
/// name inherits a claim it never earned -- and the only thing done with that
/// claim is deleting it. The image `up` recorded is what settles it.
pub(super) fn image_matches(recorded: &str, running: &str) -> bool {
    !recorded.trim().is_empty() && recorded.trim() == running.trim()
}

/// Ask the container runtime what the running container was started from.
pub(super) fn running_image_matches_with(rt: ContainerRuntime, recorded: &str) -> bool {
    match runtime_cmd(rt, &["inspect", "--format", "{{.Config.Image}}", CONTAINER]) {
        Ok(running) => image_matches(recorded, &running),
        // No answer is not a licence to delete.
        Err(_) => false,
    }
}

/// Whether `docker port` reports this container published to loopback only.
///
/// Docker prints one line per binding, `<host ip>:<port>`, and publishes to
/// both address families where it can, so a single container can be loopback on
/// one line and wide open on the next.
///
/// Positive rather than negative on purpose. The answer decides whether a node
/// running with its authentication disabled is left up, and docker exits
/// non-zero when it cannot answer -- an unpublished port, a daemon that died
/// since the check above. Reading "no answer" as "safe" would skip the re-create
/// in exactly the case nothing is known, so anything short of docker naming a
/// loopback address counts as not proven and costs a restart.
pub(super) fn published_on_loopback_only(port_output: &str) -> bool {
    let mut saw_binding = false;
    for line in port_output.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        saw_binding = true;
        // Trailing `:<port>`, with the host part left whole: IPv6 keeps its
        // colons and its brackets.
        let host = match line.rsplit_once(':') {
            Some((host, _)) => host.trim(),
            None => return false,
        };
        let host = host.trim_start_matches('[').trim_end_matches(']');
        // The whole 127.0.0.0/8 block is loopback, not just the address this
        // CLI publishes on.
        if !(host.starts_with("127.") || host == "::1") {
            return false;
        }
    }
    saw_binding
}

/// Rewrite a loopback model URL so the node can actually reach it from inside
/// the given container runtime (`host.docker.internal` or
/// `host.containers.internal`).
///
/// The node runs in a container, so `127.0.0.1` is the container itself, not
/// the machine. Someone serving a model on their laptop writes the address they
/// used to start it, which is exactly the address that cannot work from inside.
/// There is no case where a caller means the container's own loopback -- nothing
/// else is listening in there -- so the intent is unambiguous and worth honouring
/// rather than failing on.
///
/// Returns the rewritten URL and whether it changed, so the caller can say so.
pub(super) fn reachable_from_container_for(raw: &str, rt: ContainerRuntime) -> (String, bool) {
    let Ok(mut url) = url::Url::parse(raw) else {
        return (raw.to_string(), false);
    };
    let is_loopback = matches!(
        url.host_str(),
        Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
    );
    if !is_loopback {
        return (raw.to_string(), false);
    }
    if url.set_host(Some(rt.host_gateway())).is_err() {
        return (raw.to_string(), false);
    }
    (url.to_string(), true)
}

#[cfg(test)]
pub(super) fn reachable_from_container(raw: &str) -> (String, bool) {
    reachable_from_container_for(raw, ContainerRuntime::Docker)
}

#[cfg(test)]
thread_local! {
    // Set by `UseDocker` / `UsePodman`. Unset, a unit test's binary is a path
    // that does not exist, so no test can inspect or remove a container on the
    // machine running it.
    static TEST_DOCKER: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    static TEST_PODMAN: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// For a unit test: run `docker` as this stand-in until dropped.
#[cfg(all(test, unix))]
pub(crate) struct UseDocker;

#[cfg(all(test, unix))]
impl UseDocker {
    pub(crate) fn new(program: impl Into<PathBuf>) -> Self {
        TEST_DOCKER.with(|d| *d.borrow_mut() = Some(program.into()));
        UseDocker
    }
}

#[cfg(all(test, unix))]
impl Drop for UseDocker {
    fn drop(&mut self) {
        TEST_DOCKER.with(|d| *d.borrow_mut() = None);
    }
}

/// For a unit test: run `podman` as this stand-in until dropped.
#[cfg(all(test, unix))]
pub(crate) struct UsePodman;

#[cfg(all(test, unix))]
impl UsePodman {
    pub(crate) fn new(program: impl Into<PathBuf>) -> Self {
        TEST_PODMAN.with(|d| *d.borrow_mut() = Some(program.into()));
        UsePodman
    }
}

#[cfg(all(test, unix))]
impl Drop for UsePodman {
    fn drop(&mut self) {
        TEST_PODMAN.with(|d| *d.borrow_mut() = None);
    }
}

/// Build a `Command` for the given container runtime (or unit-test stand-in).
pub(super) fn runtime_command(rt: ContainerRuntime) -> Command {
    #[cfg(test)]
    let program = match rt {
        ContainerRuntime::Docker => TEST_DOCKER
            .with(|d| d.borrow().clone())
            .unwrap_or_else(|| PathBuf::from("/nonexistent/docker")),
        ContainerRuntime::Podman => TEST_PODMAN
            .with(|d| d.borrow().clone())
            .unwrap_or_else(|| PathBuf::from("/nonexistent/podman")),
    };
    #[cfg(not(test))]
    let program = rt.binary();
    Command::new(program)
}

/// Parse `KNAIX_CONTAINER_RUNTIME` if set, failing closed on unknown values.
pub(super) fn env_container_runtime() -> Result<Option<ContainerRuntime>> {
    match std::env::var("KNAIX_CONTAINER_RUNTIME") {
        Ok(val) if !val.trim().is_empty() => ContainerRuntime::parse(&val).map(Some),
        _ => Ok(None),
    }
}

/// Resolve the container runtime to use for `knaix local up --container|--docker|--podman`.
pub(super) fn resolve_container_runtime(choice: ContainerChoice) -> Result<ContainerRuntime> {
    if let ContainerChoice::Runtime(rt) = choice {
        return Ok(rt);
    }
    if let Some(rt) = env_container_runtime()? {
        return Ok(rt);
    }
    // Prefer a runtime whose daemon/machine is actively answering.
    for rt in [ContainerRuntime::Docker, ContainerRuntime::Podman] {
        if runtime_cmd(rt, &["info", "--format", rt.info_version_format()]).is_ok() {
            return Ok(rt);
        }
    }
    // Fall back to whichever CLI binary is installed so the availability error
    // tells the user how to start the runtime they already have.
    for rt in [ContainerRuntime::Docker, ContainerRuntime::Podman] {
        if runtime_installed(rt) {
            return Ok(rt);
        }
    }
    Err(anyhow!(
        "No container runtime found. Install Docker Desktop (https://docs.docker.com/get-started/get-docker/) \
         or Podman (https://podman.io/docs/installation), or run natively without containers using 'knaix local up'."
    ))
    .coded(Code::Precondition)
}

/// Check whether the runtime executable exists on PATH (or is overridden in a
/// unit test) without spawning a potentially wedged process.
fn runtime_on_path(rt: ContainerRuntime) -> bool {
    #[cfg(test)]
    {
        match rt {
            ContainerRuntime::Docker => TEST_DOCKER.with(|d| d.borrow().is_some()),
            ContainerRuntime::Podman => TEST_PODMAN.with(|d| d.borrow().is_some()),
        }
    }
    #[cfg(not(test))]
    {
        let bin = rt.binary();
        let Some(paths) = std::env::var_os("PATH") else {
            return false;
        };
        std::env::split_paths(&paths).any(|dir| {
            #[cfg(windows)]
            {
                dir.join(bin).is_file() || dir.join(format!("{bin}.exe")).is_file()
            }
            #[cfg(not(windows))]
            {
                dir.join(bin).is_file()
            }
        })
    }
}

/// Determine which container runtime backs the existing (or ambient) local container.
pub(super) fn active_container_runtime() -> ContainerRuntime {
    if let Some(rt) = load().and_then(|n| n.container_runtime) {
        return rt;
    }
    if let Ok(Some(rt)) = env_container_runtime() {
        return rt;
    }
    if runtime_on_path(ContainerRuntime::Docker) {
        return ContainerRuntime::Docker;
    }
    if runtime_on_path(ContainerRuntime::Podman) {
        return ContainerRuntime::Podman;
    }
    ContainerRuntime::Docker
}

/// Run a container runtime command, returning stdout on success and stderr on failure.
pub(super) fn runtime_cmd(rt: ContainerRuntime, args: &[&str]) -> Result<String> {
    let out = runtime_command(rt)
        .args(args)
        .output()
        .with_context(|| {
            format!(
                "Could not run {}. Is {} installed and running?",
                rt.binary(),
                rt.label()
            )
        })
        .coded(Code::Precondition)?;

    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(anyhow!("{}", String::from_utf8_lossy(&out.stderr).trim()))
    }
}

/// Run a container command against the active runtime.
pub(super) fn docker(args: &[&str]) -> Result<String> {
    runtime_cmd(active_container_runtime(), args)
}

/// Run a container command with its output attached to the terminal.
///
/// Used for `pull` alone. Capturing that one would leave a first run silent for
/// minutes behind a "Pulling..." line while several hundred megabytes download,
/// which is indistinguishable from a hang -- and the first run is exactly when
/// a user has least reason to assume it is working.
pub(super) fn runtime_streaming(rt: ContainerRuntime, args: &[&str]) -> Result<()> {
    runtime_streaming_with_env(rt, args, &[])
}

pub(super) fn runtime_streaming_with_env(
    rt: ContainerRuntime,
    args: &[&str],
    envs: &[(&str, &str)],
) -> Result<()> {
    let mut cmd = runtime_command(rt);
    cmd.args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let status = cmd
        .status()
        .with_context(|| {
            format!(
                "Could not run {}. Is {} installed and running?",
                rt.binary(),
                rt.label()
            )
        })
        .coded(Code::Precondition)?;

    if status.success() {
        Ok(())
    } else {
        Err(anyhow!(
            "{} {} exited with {}",
            rt.binary(),
            args[0],
            status
        ))
    }
}

/// What asking a container runtime a question produced.
#[derive(Debug, PartialEq)]
pub enum Probe {
    /// The container runtime answered.
    Answered(String),
    /// The runtime is not installed, or the daemon/machine refused.
    Absent,
    /// The runtime accepted the question and did not answer inside the deadline.
    Unresponsive,
}

/// How long to wait on a container runtime before calling it unresponsive.
///
/// A healthy daemon answers `info` in tens of milliseconds. This is generous
/// enough to survive a loaded machine and short enough that a wedged daemon
/// does not hold up the command asking about it.
pub const PROBE_WAIT: Duration = Duration::from_secs(3);

/// Run a container runtime command, giving up if it does not finish in time.
pub fn runtime_probe(rt: ContainerRuntime, args: &[&str], wait: Duration) -> Probe {
    let child = runtime_command(rt)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();

    // Failing to spawn means no binary at all, which is a real answer.
    let Ok(mut child) = child else {
        return Probe::Absent;
    };

    let deadline = Instant::now() + wait;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    // Installed, daemon/machine not listening.
                    return Probe::Absent;
                }
                let mut out = String::new();
                if let Some(mut stdout) = child.stdout.take() {
                    let _ = std::io::Read::read_to_string(&mut stdout, &mut out);
                }
                let out = out.trim().to_string();
                return if out.is_empty() {
                    Probe::Absent
                } else {
                    Probe::Answered(out)
                };
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    // Reap it, or the child outlives the command that asked.
                    let _ = child.kill();
                    let _ = child.wait();
                    return Probe::Unresponsive;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => return Probe::Absent,
        }
    }
}

/// Run a probe against the active container runtime (retained for compatibility).
pub fn docker_probe(args: &[&str], wait: Duration) -> Probe {
    runtime_probe(active_container_runtime(), args, wait)
}

/// The active container runtime's version, within the probe deadline.
///
/// Probes the recorded/configured runtime first; if no runtime is pinned and
/// Docker is absent, falls back to probing Podman so Podman users show green in
/// `knaix doctor`.
pub fn container_runtime_version(wait: Duration) -> (ContainerRuntime, Probe) {
    if let Some(rt) = load().and_then(|n| n.container_runtime) {
        let p = runtime_probe(rt, &["info", "--format", rt.info_version_format()], wait);
        return (rt, p);
    }
    if let Ok(Some(rt)) = env_container_runtime() {
        let p = runtime_probe(rt, &["info", "--format", rt.info_version_format()], wait);
        return (rt, p);
    }
    let docker_p = runtime_probe(
        ContainerRuntime::Docker,
        &[
            "info",
            "--format",
            ContainerRuntime::Docker.info_version_format(),
        ],
        wait,
    );
    match docker_p {
        Probe::Answered(_) | Probe::Unresponsive => (ContainerRuntime::Docker, docker_p),
        Probe::Absent => {
            let podman_p = runtime_probe(
                ContainerRuntime::Podman,
                &[
                    "info",
                    "--format",
                    ContainerRuntime::Podman.info_version_format(),
                ],
                wait,
            );
            match podman_p {
                Probe::Answered(_) | Probe::Unresponsive => (ContainerRuntime::Podman, podman_p),
                Probe::Absent => (ContainerRuntime::Docker, Probe::Absent),
            }
        }
    }
}

/// The container runtime's version, within the probe deadline (test helper).
#[cfg(all(test, unix))]
pub fn docker_version(wait: Duration) -> Probe {
    container_runtime_version(wait).1
}

/// The local node's state, within the probe deadline.
///
/// Checks native process state directly when the recorded engine is Native;
/// otherwise probes the active container runtime without hanging indefinitely.
pub fn summarize_within(wait: Duration) -> LocalSummary {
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
    let rt = active_container_runtime();
    let state = match runtime_probe(
        rt,
        &["inspect", "--format", "{{.State.Status}}", CONTAINER],
        wait,
    ) {
        Probe::Answered(s) => s,
        Probe::Absent => "none".to_string(),
        // Not "none": the runtime never said, and reporting no container would
        // be an answer this did not get.
        Probe::Unresponsive => "unknown".to_string(),
    };
    LocalSummary {
        state,
        url: node.map(|n| n.base_url()),
    }
}

/// Whether the runtime binary exists at all, which the daemon does not answer.
pub(super) fn runtime_installed(rt: ContainerRuntime) -> bool {
    runtime_command(rt)
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok()
}

pub(super) fn runtime_available(rt: ContainerRuntime) -> Result<()> {
    // Context rather than a rebuilt error: rebuilding drops the code the
    // helper attached, and a missing/stopped runtime is the precondition case
    // the exit codes exist for.
    runtime_cmd(rt, &["info", "--format", rt.info_version_format()])
        .map(|_| ())
        .context(match (rt, runtime_installed(rt)) {
            (ContainerRuntime::Docker, true) => {
                "Docker is installed but not running. Start Docker and try again."
            }
            (ContainerRuntime::Docker, false) => {
                "Docker is not installed. Install Docker Desktop \
                 (https://docs.docker.com/get-started/get-docker/), use '--podman' if Podman \
                 is installed, or run natively without containers using 'knaix local up'."
            }
            (ContainerRuntime::Podman, true) => {
                "Podman is installed but not running. Start it (for example 'podman machine start') and try again."
            }
            (ContainerRuntime::Podman, false) => {
                "Podman is not installed. Install Podman (https://podman.io/docs/installation), \
                 use '--docker' if Docker is installed, or run natively without containers using 'knaix local up'."
            }
        })
        .coded(Code::Precondition)
}

/// Container state as the runtime reports it: running, exited, or absent.
pub fn container_state_with(rt: ContainerRuntime) -> Option<String> {
    runtime_cmd(rt, &["inspect", "--format", "{{.State.Status}}", CONTAINER]).ok()
}

/// Container state as the active container runtime reports it.
pub fn container_state() -> Option<String> {
    container_state_with(active_container_runtime())
}

/// CPU and memory percentages for the node's container.
///
/// `stats` takes a second even with `--no-stream`, because it samples twice to
/// get a rate, so callers should treat this as the slow reading it is and not
/// put it on a per-second tick.
pub fn container_usage() -> Option<(f64, f64)> {
    let out = docker(&[
        "stats",
        "--no-stream",
        "--format",
        "{{.CPUPerc}} {{.MemPerc}}",
        CONTAINER,
    ])
    .ok()?;
    parse_usage(&out)
}

/// Parse the pair docker/podman prints, which carries percent signs and can
/// report a dash when a metric is unavailable on the platform.
pub(super) fn parse_usage(out: &str) -> Option<(f64, f64)> {
    let line = out.lines().next()?;
    let (cpu, mem) = line.split_once(char::is_whitespace)?;
    let percent = |raw: &str| raw.trim().trim_end_matches('%').parse::<f64>().ok();
    Some((percent(cpu)?, percent(mem).unwrap_or(0.0)))
}

/// The node's recent log lines, as data rather than printed.
pub fn log_lines(lines: usize) -> Result<Vec<String>> {
    if load().is_some_and(|n| n.engine == LocalEngine::Native) {
        return native::read_native_logs(lines);
    }
    let rt = active_container_runtime();
    runtime_available(rt)?;
    if container_state_with(rt).is_none() {
        return Err(anyhow!(
            "No local node exists. Start one with 'knaix local up'."
        ));
    }
    let n = lines.to_string();
    let out = runtime_cmd(rt, &["logs", "--tail", &n, CONTAINER])
        .context("Could not read the node's logs")?;
    Ok(out.lines().map(str::to_string).collect())
}

pub(super) fn image_present_with(rt: ContainerRuntime, tag: &str) -> bool {
    runtime_cmd(rt, &["image", "inspect", tag]).is_ok()
}
