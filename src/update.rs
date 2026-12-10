use crate::config;
use crate::exit::{Code, WithCode};
use crate::nodes::KnaixContext;
use crate::verify::{self, Outcome, Sources};
use anyhow::{anyhow, Context, Result};
use colored::*;
use futures_util::StreamExt;
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const RELEASE_URL: &str = "https://releases.knaix.com/latest-version";
const CHECK_INTERVAL_SECS: u64 = 86400; // 24 hours
/// First release that publishes `.cosign.bundle` alongside every binary.
const FIRST_SIGNED_VERSION: &str = "0.5.0";
/// Generous ceiling for a single CLI binary download so a misbehaving mirror
/// cannot fill the disk before verification runs.
const MAX_BINARY_BYTES: u64 = 256 * 1024 * 1024;

/// Whether the user has opted out of the daily version check.
///
/// The check is the only network request the CLI makes on its own behalf, so
/// it needs a way to turn off for air-gapped installs, CI, and anyone who
/// simply does not want it.
fn update_check_disabled() -> bool {
    std::env::var("KNAIX_NO_UPDATE_CHECK")
        .ok()
        .map(|v| v.trim().to_ascii_lowercase())
        .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes"))
}

pub async fn check_for_update_async() {
    if update_check_disabled() {
        return;
    }

    let Ok(config) = config::try_load_stored_config() else {
        return;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::from_secs(0))
        .as_secs();

    let should_check = match config.last_update_check {
        Some(last_check) => now.saturating_sub(last_check) >= CHECK_INTERVAL_SECS,
        None => true,
    };

    if should_check {
        if let Some(latest) = fetch_latest_version().await {
            // Re-read before writing. The command running alongside this check
            // may have saved a token or a default node while the request was in
            // flight, and writing the copy loaded above would undo it.
            if let Ok(mut config) = config::try_load_stored_config() {
                config.last_update_check = Some(now);
                config.latest_known_version = Some(latest);
                let _ = config::save_config(&config);
            }
        }
    }
}

/// Whether a version string from the release feed is a plain dotted numeric
/// release (e.g. `0.8.0`). Rejects control characters and arbitrary text before
/// anything is cached or printed to a terminal.
fn is_valid_version(version: &str) -> bool {
    if version.is_empty() || version.len() > 32 {
        return false;
    }
    let mut parts = version.split('.');
    let mut count = 0usize;
    for part in &mut parts {
        if part.is_empty() || part.len() > 8 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        count += 1;
    }
    (2..=4).contains(&count)
}

fn normalize_version(raw: &str) -> Result<String> {
    let trimmed = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
    if !is_valid_version(trimmed) {
        return Err(anyhow!(
            "'{raw}' is not a valid release version. Use a dotted version like 0.7.0."
        ))
        .coded(Code::Usage);
    }
    Ok(trimmed.to_string())
}

async fn fetch_latest_version() -> Option<String> {
    let client = crate::fs_util::http_client(Duration::from_millis(1500)).ok()?;

    if let Ok(response) = client.get(RELEASE_URL).send().await {
        if response.status().is_success() {
            if let Ok(latest_version) = response.text().await {
                let latest_version = latest_version.trim().to_string();
                if is_valid_version(&latest_version) {
                    return Some(latest_version);
                }
            }
        }
    }
    None
}

async fn fetch_latest_version_from(releases: &str) -> Result<String> {
    let url = format!("{}/latest-version", releases.trim_end_matches('/'));
    let client = crate::fs_util::http_client(Duration::from_secs(15))?;
    let response = client
        .get(&url)
        .send()
        .await
        .with_context(|| format!("Could not reach {url}"))
        .coded(Code::Unavailable)?;

    if !response.status().is_success() {
        return Err(anyhow!(
            "{url} answered {}. Could not read the latest release version.",
            response.status()
        ))
        .coded(Code::Unavailable);
    }

    let body = response
        .text()
        .await
        .context("Could not read the latest release version")?;
    let latest = body.trim().to_string();
    if !is_valid_version(&latest) {
        return Err(anyhow!(
            "The release feed at {url} returned an invalid version."
        ));
    }
    Ok(latest)
}

/// Whether `b` is a later release than `a`, comparing dotted parts left to
/// right. A part that will not parse counts as 0, so a version the release feed
/// invents cannot be read as newer than one it did not.
fn is_newer(current: &str, candidate: &str) -> bool {
    let parse = |v: &str| -> Vec<u32> {
        v.split('.')
            .map(|s| s.parse::<u32>().unwrap_or(0))
            .collect()
    };

    let current = parse(current);
    let candidate = parse(candidate);

    for i in 0..std::cmp::max(current.len(), candidate.len()) {
        let c = current.get(i).unwrap_or(&0);
        let l = candidate.get(i).unwrap_or(&0);
        if l > c {
            return true;
        } else if l < c {
            return false;
        }
    }
    false
}

/// Whether this executable lives inside a Homebrew Cellar, where overwriting
/// the binary underneath Homebrew would break package management.
pub fn is_homebrew_path(path: &Path) -> bool {
    path.components()
        .any(|c| matches!(c, Component::Normal(s) if s == "Cellar"))
}

fn canonical_exe(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The newer release the last check found, if there is one.
///
/// Reads what the background check already cached rather than asking the
/// release feed again: this is on the path of `knaix doctor`, and a diagnosis
/// that hangs on a network call is a diagnosis nobody waits for.
pub fn newer_version_available() -> Option<String> {
    if update_check_disabled() {
        return None;
    }
    let latest = config::load_stored_config().latest_known_version?;
    if !is_valid_version(&latest) {
        return None;
    }
    is_newer(env!("CARGO_PKG_VERSION"), &latest).then_some(latest)
}

fn upgrade_command_for(exe: Option<&Path>) -> &'static str {
    if exe.is_some_and(|p| is_homebrew_path(&canonical_exe(p))) {
        "brew upgrade knaix"
    } else {
        "knaix update"
    }
}

pub fn print_update_banner() {
    use std::io::IsTerminal;
    // Never write update banners when stderr is not a terminal, and always use
    // stderr so stdout pipes (`eval "$(knaix api --shell)"`, `knaix cat`, `-o json`)
    // are never corrupted.
    if !std::io::stderr().is_terminal() {
        return;
    }
    let Some(latest) = newer_version_available() else {
        return;
    };

    let current = env!("CARGO_PKG_VERSION");
    let exe = std::env::current_exe().ok();
    let border = "─".repeat(50);
    eprintln!("\n{}", border.dimmed());
    eprintln!(
        "{} {} (current: {})",
        "Info: A new version of Knaix CLI is available:".blue(),
        latest.green().bold(),
        current.dimmed()
    );
    eprintln!("Run: {}", upgrade_command_for(exe.as_deref()).cyan());
    eprintln!("{}\n", border.dimmed());
}

/// Remove a stale `.old` binary left behind by a Windows self-update.
pub fn cleanup_old_binary() {
    if let Ok(exe) = std::env::current_exe() {
        cleanup_old_binary_at(&exe);
    }
}

fn old_binary_path(target: &Path) -> PathBuf {
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(".old");
    target.with_file_name(name)
}

fn cleanup_old_binary_at(exe: &Path) {
    let old = old_binary_path(exe);
    if old.exists() {
        let _ = fs::remove_file(old);
    }
}

/// Probe whether the target directory allows creating and renaming a sibling
/// file before spending bandwidth on a download.
fn check_writable(target: &Path, explicit_version: Option<&str>) -> Result<()> {
    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            anyhow!(
                "Could not determine the directory containing {}",
                target.display()
            )
        })?;
    let probe = dir.join(format!(".knaix-update-probe-{}", std::process::id()));
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe);
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            let cmd = match explicit_version {
                Some(v) => format!("sudo knaix update --version {v}"),
                None => "sudo knaix update".to_string(),
            };
            Err(anyhow!(
                "Cannot write to {} (permission denied). Run `{cmd}` instead.",
                dir.display()
            ))
            .coded(Code::Denied)
        }
        Err(e) => Err(anyhow!(
            "Cannot update {} because {} is not writable ({e}).",
            target.display(),
            dir.display()
        ))
        .coded(Code::Precondition),
    }
}

async fn download_binary(releases: &str, version: &str, artifact: &str, dest: &Path) -> Result<()> {
    let url = format!("{}/v{version}/{artifact}", releases.trim_end_matches('/'));
    let client = crate::fs_util::http_client(Duration::from_secs(300))?;
    let response = client
        .get(&url)
        .send()
        .await
        .with_context(|| format!("Could not download {url}"))
        .coded(Code::Unavailable)?;

    if response.status() == reqwest::StatusCode::FORBIDDEN
        || response.status() == reqwest::StatusCode::NOT_FOUND
    {
        return Err(anyhow!(
            "No published build of v{version} for this platform ({artifact})."
        ))
        .coded(Code::NotFound);
    }
    if !response.status().is_success() {
        return Err(anyhow!("Downloading {url} failed: {}", response.status()))
            .coded(Code::Unavailable);
    }

    let mut file =
        fs::File::create(dest).with_context(|| format!("Could not create {}", dest.display()))?;
    let mut written: u64 = 0;
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("The download was interrupted")?;
        written = written.saturating_add(chunk.len() as u64);
        if written > MAX_BINARY_BYTES {
            drop(file);
            let _ = fs::remove_file(dest);
            return Err(anyhow!(
                "{artifact} exceeded the maximum allowed binary size. Update aborted."
            ))
            .coded(Code::Denied);
        }
        file.write_all(&chunk)?;
    }
    file.sync_all()?;
    Ok(())
}

/// Verify a staged binary through `knaix verify`'s pipeline before replacing
/// the running executable. On v0.5.0+, a missing signature bundle is fatal to
/// prevent downgrade attacks to checksum-only verification.
async fn verify_staged(
    staged: &Path,
    version: &str,
    artifact: &str,
    src: &Sources<'_>,
) -> Result<Vec<verify::Check>> {
    let checks = verify::run_checks(staged, version, artifact, src).await?;
    let require_signature_bundle = !is_newer(version, FIRST_SIGNED_VERSION);

    for check in &checks {
        if let Outcome::Failed(reason) = &check.outcome {
            return Err(anyhow!(
                "Verification failed ({}): {reason}. The installed binary was left untouched.",
                check.name
            ))
            .coded(Code::Denied);
        }
        if require_signature_bundle && check.name == "signature" {
            if let Outcome::Skipped(reason) = &check.outcome {
                if reason.contains("does not publish a signature") {
                    return Err(anyhow!(
                        "Refusing to install v{version}: {reason}. Releases from v{FIRST_SIGNED_VERSION} onward must publish a signature bundle."
                    ))
                    .coded(Code::Denied);
                }
            }
        }
    }
    Ok(checks)
}

/// Atomically replace `target` with the verified binary at `staged`.
fn install_atomic(staged: &Path, target: &Path) -> Result<()> {
    let dir = target
        .parent()
        .ok_or_else(|| anyhow!("Target path has no parent directory"))?;
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("knaix");
    let tmp = dir.join(format!(".{name}.update.{}.tmp", std::process::id()));

    let write_res = (|| -> Result<()> {
        let mut src = fs::File::open(staged)
            .with_context(|| format!("Could not open staged binary {}", staged.display()))?;
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o755);
        }
        let mut dst = options
            .open(&tmp)
            .with_context(|| format!("Could not stage replacement at {}", tmp.display()))?;
        std::io::copy(&mut src, &mut dst)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            dst.set_permissions(fs::Permissions::from_mode(0o755))?;
        }
        dst.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }

    #[cfg(windows)]
    {
        let backup = old_binary_path(target);
        let _ = fs::remove_file(&backup);
        if target.exists() {
            if let Err(err) = fs::rename(target, &backup) {
                let _ = fs::remove_file(&tmp);
                return Err(err).with_context(|| {
                    format!("Could not move {} aside before updating", target.display())
                });
            }
        }
        if let Err(err) = fs::rename(&tmp, target) {
            let _ = fs::remove_file(&tmp);
            let _ = fs::rename(&backup, target);
            return Err(err)
                .with_context(|| format!("Could not move new binary into {}", target.display()));
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        if let Err(err) = fs::rename(&tmp, target) {
            let _ = fs::remove_file(&tmp);
            return Err(err).with_context(|| format!("Could not replace {}", target.display()));
        }
        Ok(())
    }
}

fn record_checked_version(version: &str) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::from_secs(0))
        .as_secs();
    if let Ok(mut cfg) = config::try_load_stored_config() {
        cfg.last_update_check = Some(now);
        cfg.latest_known_version = Some(version.to_string());
        let _ = config::save_config(&cfg);
    }
}

pub async fn run(ctx: &KnaixContext, check: bool, version: Option<String>) -> Result<()> {
    let exe = std::env::current_exe().context("Could not locate the running binary")?;
    run_with(
        ctx,
        check,
        version,
        env!("CARGO_PKG_VERSION"),
        &exe,
        std::env::consts::OS,
        std::env::consts::ARCH,
        &verify::PUBLISHED,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_with(
    ctx: &KnaixContext,
    check: bool,
    explicit_version: Option<String>,
    current: &str,
    exe: &Path,
    os: &str,
    arch: &str,
    src: &Sources<'_>,
) -> Result<()> {
    let json = ctx.output_format == "json";

    if check {
        let latest = fetch_latest_version_from(src.releases).await?;
        record_checked_version(&latest);
        let available = is_newer(current, &latest);
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "current": current,
                    "latest": latest,
                    "updateAvailable": available,
                }))?
            );
        } else if available {
            println!(
                "Update available: {} -> {}",
                current.dimmed(),
                latest.green().bold()
            );
        } else {
            println!("knaix {} is up to date.", current.green());
        }
        if available {
            return Err(anyhow!(
                "A newer version ({latest}) is available (current: {current})."
            ))
            .coded(Code::Error);
        }
        return Ok(());
    }

    let target = match &explicit_version {
        Some(v) => normalize_version(v)?,
        None => {
            let latest = fetch_latest_version_from(src.releases).await?;
            record_checked_version(&latest);
            latest
        }
    };

    if target == current {
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "current": current,
                    "target": target,
                    "updated": false,
                    "reason": "already_current",
                }))?
            );
        } else {
            println!("knaix {} is already up to date.", current.green());
        }
        return Ok(());
    }

    if is_newer(&target, current) {
        if explicit_version.is_some() {
            return Err(anyhow!(
                "Refusing to downgrade from v{current} to v{target}."
            ))
            .coded(Code::Precondition);
        }
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "current": current,
                    "target": target,
                    "updated": false,
                    "reason": "newer_than_latest",
                }))?
            );
        } else {
            println!(
                "knaix {} is ahead of the latest published release ({}).",
                current.green(),
                target.dimmed()
            );
        }
        return Ok(());
    }

    let resolved_exe = canonical_exe(exe);
    if is_homebrew_path(&resolved_exe) {
        return Err(anyhow!(
            "This copy of knaix is managed by Homebrew ({}). Run `brew upgrade knaix` instead.",
            resolved_exe.display()
        ))
        .coded(Code::Precondition);
    }

    check_writable(&resolved_exe, explicit_version.as_deref())?;

    let slug = verify::platform_slug(os, arch)?;
    let artifact = verify::artifact_name(&slug);

    if !json {
        ctx.info(&format!(
            "{} knaix {} -> {} ({artifact})",
            "Updating".blue(),
            current.dimmed(),
            target.green().bold()
        ));
    }

    let staging = verify::staging_dir()?;
    let staged_binary = staging.join(&artifact);

    let outcome = async {
        download_binary(src.releases, &target, &artifact, &staged_binary).await?;
        let checks = verify_staged(&staged_binary, &target, &artifact, src).await?;
        install_atomic(&staged_binary, &resolved_exe)?;
        Ok::<_, anyhow::Error>(checks)
    }
    .await;

    let _ = fs::remove_dir_all(&staging);
    let checks = outcome?;
    record_checked_version(&target);

    if json {
        let verified_with: Vec<&str> = checks
            .iter()
            .filter(|c| matches!(c.outcome, Outcome::Passed(_)))
            .map(|c| c.name)
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "from": current,
                "to": target,
                "updated": true,
                "path": resolved_exe.display().to_string(),
                "verified": verified_with,
            }))?
        );
    } else {
        println!(
            "{} Updated knaix {} -> {} at {}",
            "✓".green(),
            current.dimmed(),
            target.green().bold(),
            resolved_exe.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ScratchHome;
    use crate::exit::code_of;
    use axum::{routing::get, Router};
    use sha2::{Digest, Sha256};

    fn ctx(format: &str) -> KnaixContext {
        KnaixContext {
            config: config::Config::default(),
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

    fn release_server(
        latest: &'static str,
        version: &'static str,
        artifact: &'static str,
        binary: Vec<u8>,
        digest_override: Option<String>,
        bundle: Option<Vec<u8>>,
    ) -> Router {
        let digest = digest_override.unwrap_or_else(|| {
            format!(
                "{}  {artifact}\n",
                crate::fs_util::hex_encode(&Sha256::digest(&binary))
            )
        });
        let bin_path = format!("/v{version}/{artifact}");
        let sha_path = format!("/v{version}/{artifact}.sha256");
        let bundle_path = format!("/v{version}/{artifact}.cosign.bundle");

        let mut app = Router::new()
            .route("/latest-version", get(move || async move { latest }))
            .route(&bin_path, get(move || async move { binary.clone() }))
            .route(&sha_path, get(move || async move { digest.clone() }));
        if let Some(b) = bundle {
            app = app.route(&bundle_path, get(move || async move { b.clone() }));
        }
        app
    }

    #[test]
    fn a_later_release_is_newer() {
        assert!(is_newer("0.4.5", "0.4.6"));
        assert!(is_newer("0.4.5", "0.5.0"));
        assert!(is_newer("0.9.9", "1.0.0"));
    }

    #[test]
    fn the_same_or_older_is_not() {
        assert!(!is_newer("0.4.5", "0.4.5"));
        assert!(!is_newer("0.4.5", "0.4.4"));
        // A build ahead of the feed, which happens to anyone running from
        // source. Telling them to downgrade would be worse than saying nothing.
        assert!(!is_newer("0.5.0", "0.4.9"));
    }

    /// The major number decides even when the minor is smaller, which the
    /// digit-by-digit string comparison this replaced got wrong.
    #[test]
    fn a_leading_part_outranks_the_rest() {
        assert!(is_newer("0.10.0", "1.2.0"));
        assert!(!is_newer("1.2.0", "0.10.0"));
    }

    #[test]
    fn malformed_or_escape_bearing_versions_are_rejected() {
        assert!(is_valid_version("0.8.0"));
        assert!(is_valid_version("1.2.3.4"));
        assert!(!is_valid_version(""));
        assert!(!is_valid_version("99"));
        assert!(!is_valid_version("99.0.0\x1b[31m"));
        assert!(!is_valid_version("0.8.0-rc1"));
        assert!(!is_valid_version("v0.8.0"));
        assert_eq!(normalize_version("v0.8.0").unwrap(), "0.8.0");
        assert_eq!(
            code_of(&normalize_version("bad-ver").unwrap_err()),
            Code::Usage
        );
    }

    #[test]
    fn homebrew_paths_and_banner_commands_are_detected() {
        assert!(is_homebrew_path(Path::new(
            "/opt/homebrew/Cellar/knaix/0.7.0/bin/knaix"
        )));
        assert!(is_homebrew_path(Path::new(
            "/usr/local/Cellar/knaix/0.7.0/bin/knaix"
        )));
        assert!(!is_homebrew_path(Path::new("/usr/local/bin/knaix")));
        assert_eq!(
            upgrade_command_for(Some(Path::new(
                "/opt/homebrew/Cellar/knaix/0.7.0/bin/knaix"
            ))),
            "brew upgrade knaix"
        );
        assert_eq!(
            upgrade_command_for(Some(Path::new("/usr/local/bin/knaix"))),
            "knaix update"
        );
    }

    #[test]
    fn old_binary_cleanup_removes_stale_backup() {
        let home = ScratchHome::new();
        let exe = home.0.join("knaix.exe");
        let old = old_binary_path(&exe);
        fs::write(&exe, b"new").unwrap();
        fs::write(&old, b"old").unwrap();
        cleanup_old_binary_at(&exe);
        assert!(!old.exists());
        assert!(exe.exists());
    }

    #[tokio::test]
    async fn check_mode_exits_zero_when_current_and_nonzero_when_behind() {
        let _home = ScratchHome::new();
        let base = serve(release_server(
            "0.8.0",
            "0.8.0",
            "knaix-darwin-arm64",
            b"bin".to_vec(),
            None,
            Some(b"bundle".to_vec()),
        ))
        .await;
        let src = Sources {
            releases: &base,
            cosign: "no-such-cosign-tool",
            gh: "no-such-gh-tool",
        };
        let exe = _home.0.join("knaix");
        fs::write(&exe, b"old").unwrap();

        // Behind -> error with Code::Error, binary untouched.
        let err = run_with(
            &ctx("json"),
            true,
            None,
            "0.7.0",
            &exe,
            "macos",
            "aarch64",
            &src,
        )
        .await
        .unwrap_err();
        assert_eq!(code_of(&err), Code::Error);
        assert_eq!(fs::read(&exe).unwrap(), b"old");

        // Current -> Ok(()).
        run_with(
            &ctx("text"),
            true,
            None,
            "0.8.0",
            &exe,
            "macos",
            "aarch64",
            &src,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn update_downloads_verifies_and_replaces_binary_atomically() {
        let home = ScratchHome::new();
        let payload = b"#!/bin/sh\necho knaix-0.8.0\n".to_vec();
        let base = serve(release_server(
            "0.8.0",
            "0.8.0",
            "knaix-darwin-arm64",
            payload.clone(),
            None,
            Some(b"bundle-bytes".to_vec()),
        ))
        .await;
        let src = Sources {
            releases: &base,
            cosign: "no-such-cosign-tool",
            gh: "no-such-gh-tool",
        };
        let exe = home.0.join("knaix");
        fs::write(&exe, b"old-binary").unwrap();

        run_with(
            &ctx("text"),
            false,
            None,
            "0.7.0",
            &exe,
            "macos",
            "aarch64",
            &src,
        )
        .await
        .unwrap();

        assert_eq!(fs::read(&exe).unwrap(), payload);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&exe).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755);
        }
    }

    #[tokio::test]
    async fn update_refuses_missing_signature_bundle_on_v0_5_plus_and_leaves_binary_intact() {
        let home = ScratchHome::new();
        let base = serve(release_server(
            "0.8.0",
            "0.8.0",
            "knaix-darwin-arm64",
            b"new-binary".to_vec(),
            None,
            None, // missing .cosign.bundle
        ))
        .await;
        let src = Sources {
            releases: &base,
            cosign: "no-such-cosign-tool",
            gh: "no-such-gh-tool",
        };
        let exe = home.0.join("knaix");
        fs::write(&exe, b"original").unwrap();

        let err = run_with(
            &ctx("text"),
            false,
            None,
            "0.7.0",
            &exe,
            "macos",
            "aarch64",
            &src,
        )
        .await
        .unwrap_err();
        assert_eq!(code_of(&err), Code::Denied);
        assert!(err.to_string().contains("signature"), "{err}");
        assert_eq!(fs::read(&exe).unwrap(), b"original");
    }

    #[tokio::test]
    async fn update_refuses_checksum_mismatch_and_leaves_binary_intact() {
        let home = ScratchHome::new();
        let base = serve(release_server(
            "0.8.0",
            "0.8.0",
            "knaix-darwin-arm64",
            b"tampered".to_vec(),
            Some(format!("{}  knaix-darwin-arm64\n", "0".repeat(64))),
            Some(b"bundle".to_vec()),
        ))
        .await;
        let src = Sources {
            releases: &base,
            cosign: "no-such-cosign-tool",
            gh: "no-such-gh-tool",
        };
        let exe = home.0.join("knaix");
        fs::write(&exe, b"original").unwrap();

        let err = run_with(
            &ctx("text"),
            false,
            None,
            "0.7.0",
            &exe,
            "macos",
            "aarch64",
            &src,
        )
        .await
        .unwrap_err();
        assert_eq!(code_of(&err), Code::Denied);
        assert!(err.to_string().contains("Verification failed"), "{err}");
        assert_eq!(fs::read(&exe).unwrap(), b"original");
    }

    #[tokio::test]
    async fn update_refuses_homebrew_already_current_and_downgrades() {
        let home = ScratchHome::new();
        let base = serve(release_server(
            "0.8.0",
            "0.8.0",
            "knaix-darwin-arm64",
            b"bin".to_vec(),
            None,
            Some(b"bundle".to_vec()),
        ))
        .await;
        let src = Sources {
            releases: &base,
            cosign: "no-such-cosign-tool",
            gh: "no-such-gh-tool",
        };

        // Already current -> Ok(())
        let exe = home.0.join("knaix");
        fs::write(&exe, b"same").unwrap();
        run_with(
            &ctx("json"),
            false,
            None,
            "0.8.0",
            &exe,
            "macos",
            "aarch64",
            &src,
        )
        .await
        .unwrap();

        // Running from source (ahead of latest) -> Ok(())
        run_with(
            &ctx("text"),
            false,
            None,
            "0.9.0",
            &exe,
            "macos",
            "aarch64",
            &src,
        )
        .await
        .unwrap();

        // Explicit --version older than current -> Precondition error
        let err = run_with(
            &ctx("text"),
            false,
            Some("0.6.0".into()),
            "0.7.0",
            &exe,
            "macos",
            "aarch64",
            &src,
        )
        .await
        .unwrap_err();
        assert_eq!(code_of(&err), Code::Precondition);

        // Homebrew install -> Precondition error telling user to run brew upgrade knaix
        let brew_dir = home.0.join("Cellar/knaix/0.7.0/bin");
        fs::create_dir_all(&brew_dir).unwrap();
        let brew_exe = brew_dir.join("knaix");
        fs::write(&brew_exe, b"brew").unwrap();
        let err = run_with(
            &ctx("text"),
            false,
            None,
            "0.7.0",
            &brew_exe,
            "macos",
            "aarch64",
            &src,
        )
        .await
        .unwrap_err();
        assert_eq!(code_of(&err), Code::Precondition);
        assert!(err.to_string().contains("brew upgrade knaix"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn update_refuses_unwritable_directory_with_sudo_instruction() {
        use std::os::unix::fs::PermissionsExt;
        let home = ScratchHome::new();
        let ro_dir = home.0.join("readonly");
        fs::create_dir_all(&ro_dir).unwrap();
        let exe = ro_dir.join("knaix");
        fs::write(&exe, b"old").unwrap();
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).unwrap();

        let result = check_writable(&exe, Some("0.8.0"));
        // Restore permissions before asserting so ScratchHome Drop cleans up.
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o755)).unwrap();

        let err = result.unwrap_err();
        assert_eq!(code_of(&err), Code::Denied);
        assert!(
            err.to_string()
                .contains("sudo knaix update --version 0.8.0"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn update_json_output_and_error_paths_are_covered() {
        let home = ScratchHome::new();
        let payload = b"#!/bin/sh\necho knaix-0.8.1\n".to_vec();
        let base = serve(release_server(
            "0.8.1",
            "0.8.1",
            "knaix-linux-x86_64",
            payload.clone(),
            None,
            Some(b"bundle".to_vec()),
        ))
        .await;
        let src = Sources {
            releases: &base,
            cosign: "no-such-cosign-tool",
            gh: "no-such-gh-tool",
        };
        let exe = home.0.join("knaix");
        fs::write(&exe, b"old").unwrap();

        let err = run_with(
            &ctx("text"),
            true,
            None,
            "0.7.0",
            &exe,
            "linux",
            "x86_64",
            &src,
        )
        .await
        .unwrap_err();
        assert_eq!(code_of(&err), Code::Error);

        run_with(
            &ctx("json"),
            false,
            Some("v0.8.1".into()),
            "0.7.0",
            &exe,
            "linux",
            "x86_64",
            &src,
        )
        .await
        .unwrap();
        assert_eq!(fs::read(&exe).unwrap(), payload);

        let err = download_binary(&base, "0.9.9", "knaix-linux-x86_64", &home.0.join("nope"))
            .await
            .unwrap_err();
        assert_eq!(code_of(&err), Code::NotFound);

        let bad_feed =
            serve(Router::new().route("/latest-version", get(|| async { "not-a-ver" }))).await;
        assert!(fetch_latest_version_from(&bad_feed).await.is_err());

        let err = fetch_latest_version_from("http://127.0.0.1:9")
            .await
            .unwrap_err();
        assert_eq!(code_of(&err), Code::Unavailable);
    }
}
