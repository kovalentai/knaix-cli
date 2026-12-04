use super::*;

/// Hostname Docker Desktop resolves to the host, and which `--add-host` below
/// maps on Linux, where it does not exist by default.
pub(super) const HOST_GATEWAY: &str = "host.docker.internal";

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

/// Ask docker what the running container was started from.
pub(super) fn running_image_matches(recorded: &str) -> bool {
    match docker(&["inspect", "--format", "{{.Config.Image}}", CONTAINER]) {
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

/// Rewrite a loopback model URL so the node can actually reach it.
///
/// The node runs in a container, so `127.0.0.1` is the container itself, not
/// the machine. Someone serving a model on their laptop writes the address they
/// used to start it, which is exactly the address that cannot work from inside.
/// There is no case where a caller means the container's own loopback -- nothing
/// else is listening in there -- so the intent is unambiguous and worth honouring
/// rather than failing on.
///
/// Returns the rewritten URL and whether it changed, so the caller can say so.
pub(super) fn reachable_from_container(raw: &str) -> (String, bool) {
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
    if url.set_host(Some(HOST_GATEWAY)).is_err() {
        return (raw.to_string(), false);
    }
    (url.to_string(), true)
}

#[cfg(test)]
thread_local! {
    // Set by `UseDocker`. Unset, a unit test's docker is a path that does not
    // exist, so no test can inspect or remove a container on the machine
    // running it.
    static TEST_DOCKER: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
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

/// `docker`, or in a unit test the stand-in it chose.
pub(super) fn docker_command() -> Command {
    #[cfg(test)]
    let program = TEST_DOCKER
        .with(|d| d.borrow().clone())
        .unwrap_or_else(|| PathBuf::from("/nonexistent/docker"));
    #[cfg(not(test))]
    let program = "docker";
    Command::new(program)
}

/// Run a docker command, returning stdout on success and stderr on failure.
pub(super) fn docker(args: &[&str]) -> Result<String> {
    let out = docker_command()
        .args(args)
        .output()
        .context("Could not run docker. Is Docker installed and running?")
        .coded(Code::Precondition)?;

    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(anyhow!("{}", String::from_utf8_lossy(&out.stderr).trim()))
    }
}

/// Run a docker command with its output attached to the terminal.
///
/// Used for `pull` alone. Capturing that one would leave a first run silent for
/// minutes behind a "Pulling..." line while several hundred megabytes download,
/// which is indistinguishable from a hang -- and the first run is exactly when
/// a user has least reason to assume it is working.
pub(super) fn docker_streaming(args: &[&str]) -> Result<()> {
    let status = docker_command()
        .args(args)
        .status()
        .context("Could not run docker. Is Docker installed and running?")
        .coded(Code::Precondition)?;

    if status.success() {
        Ok(())
    } else {
        Err(anyhow!("docker {} exited with {}", args[0], status))
    }
}

/// What asking docker a question produced.
#[derive(Debug, PartialEq)]
pub enum Probe {
    /// Docker answered.
    Answered(String),
    /// Docker is not installed, or the daemon refused.
    Absent,
    /// Docker accepted the question and did not answer inside the deadline.
    Unresponsive,
}

/// How long to wait on docker before calling it unresponsive.
///
/// A healthy daemon answers `info` in tens of milliseconds. This is generous
/// enough to survive a loaded machine and short enough that a wedged daemon
/// does not hold up the command asking about it.
pub const PROBE_WAIT: Duration = Duration::from_secs(3);

/// Run a docker command, giving up if it does not finish in time.
///
/// `Command::output()` waits forever, which is fine where the docker call *is*
/// the work: `local up` has nothing useful to do without it. It is not fine for
/// a diagnosis, where docker is one question of several and a daemon that has
/// wedged is itself a finding. A wedged daemon is exactly the state a user is
/// in when they reach for `knaix doctor`, so the command that reports it must
/// not be the command that hangs on it.
pub fn docker_probe(args: &[&str], wait: Duration) -> Probe {
    let child = docker_command()
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();

    // Failing to spawn means no docker binary at all, which is a real answer.
    let Ok(mut child) = child else {
        return Probe::Absent;
    };

    let deadline = Instant::now() + wait;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    // Docker ran and said no: installed, daemon not listening.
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

/// The docker daemon's version, within the probe deadline.
///
/// `docker info` rather than `docker --version`, because the binary being on
/// PATH says nothing about whether a daemon is there to answer.
pub fn docker_version(wait: Duration) -> Probe {
    docker_probe(&["info", "--format", "{{.ServerVersion}}"], wait)
}

/// The local node's container state, within the probe deadline.
///
/// `summarize` is the unbounded version, which is right for `knaix status`
/// where the state is the whole answer.
pub fn summarize_within(wait: Duration) -> LocalSummary {
    let state = match docker_probe(
        &["inspect", "--format", "{{.State.Status}}", CONTAINER],
        wait,
    ) {
        Probe::Answered(s) => s,
        Probe::Absent => "none".to_string(),
        // Not "none": docker never said, and reporting no container would be
        // an answer this did not get.
        Probe::Unresponsive => "unknown".to_string(),
    };
    LocalSummary {
        state,
        url: load().map(|n| n.base_url()),
    }
}

/// Whether the docker client exists at all, which the daemon does not answer.
///
/// `docker --version` is served by the binary itself, so it succeeds on a
/// machine where the daemon is stopped and fails only when there is nothing
/// installed to ask.
pub(super) fn docker_installed() -> bool {
    docker_command()
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok()
}

pub(super) fn docker_available() -> Result<()> {
    // Context rather than a rebuilt error: rebuilding drops the code the
    // helper attached, and a missing Docker is the precondition case the exit
    // codes exist for. A daemon that is installed but not running is the same
    // precondition, so it is tagged here too.
    //
    // The two are told apart because the remedies are different, and `knaix
    // local` is the first command someone with no account runs: telling a
    // machine that has never had Docker to "start Docker" describes a state it
    // was never in, and leaves out the one step that would fix it.
    docker(&["info", "--format", "{{.ServerVersion}}"])
        .map(|_| ())
        .context(if docker_installed() {
            "Docker is installed but not running. Start Docker and try again."
        } else {
            "Docker is not installed, and the local node runs as a container. \
             Install Docker Desktop (https://docs.docker.com/get-started/get-docker/), \
             or any drop-in with a docker command such as Colima or Rancher Desktop, then try again."
        })
        .coded(Code::Precondition)
}

/// Container state as docker reports it: running, exited, or absent.
pub fn container_state() -> Option<String> {
    docker(&["inspect", "--format", "{{.State.Status}}", CONTAINER]).ok()
}

/// CPU and memory percentages for the node's container.
///
/// `docker stats` takes a second even with `--no-stream`, because it samples
/// twice to get a rate, so callers should treat this as the slow reading it is
/// and not put it on a per-second tick.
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

/// Parse the pair docker prints, which carries percent signs and can report a
/// dash when a metric is unavailable on the platform.
pub(super) fn parse_usage(out: &str) -> Option<(f64, f64)> {
    let line = out.lines().next()?;
    let (cpu, mem) = line.split_once(char::is_whitespace)?;
    let percent = |raw: &str| raw.trim().trim_end_matches('%').parse::<f64>().ok();
    Some((percent(cpu)?, percent(mem).unwrap_or(0.0)))
}

/// The node's recent log lines, as data rather than printed.
pub fn log_lines(lines: usize) -> Result<Vec<String>> {
    docker_available()?;
    if container_state().is_none() {
        return Err(anyhow!(
            "No local node exists. Start one with 'knaix local up'."
        ));
    }
    let n = lines.to_string();
    // Docker splits the node's output across both streams, so a pane reading
    // only stdout would miss exactly the lines someone is watching for.
    let out =
        docker(&["logs", "--tail", &n, CONTAINER]).context("Could not read the node's logs")?;
    Ok(out.lines().map(str::to_string).collect())
}

pub(super) fn image_present(tag: &str) -> bool {
    docker(&["image", "inspect", tag]).is_ok()
}
