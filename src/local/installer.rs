//! Download, verify, and install the native local Node Runtime bundle (ADR 0017).
//!
//! Security guarantees:
//! - Archive SHA-256 is verified against `--sha256` or a companion `.sha256`
//!   file before a single file is unpacked.
//! - Archive entries are inspected via `tar -tzf` before extraction; any
//!   absolute path or `..` traversal component is rejected.
//! - Extraction happens in a private staging directory (`0o700`), verified via
//!   `native::verify_manifest`, and swapped into `~/.knaix/runtime/` only after
//!   all checks succeed.

use crate::exit::{Code, WithCode};
use crate::fs_util::{create_private_dir, sha256_file};
use crate::local::native;
use anyhow::{anyhow, Context, Result};
use colored::*;
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Default GitHub releases base for published native Node Runtime bundles.
pub const DEFAULT_RELEASE_BASE: &str =
    "https://github.com/kovalentai/node-runtime/releases/download";

/// Default runtime bundle version matched to this CLI release train.
pub const DEFAULT_RUNTIME_VERSION: &str = "v0.11.0";

/// Options for `knaix local install-runtime`.
#[derive(Default)]
pub struct InstallOptions {
    pub url: Option<String>,
    pub sha256: Option<String>,
    pub version: Option<String>,
    pub force: bool,
}

/// Platform target triple used in native runtime bundle filenames.
pub fn platform_target(os: &str, arch: &str) -> Result<&'static str> {
    match (os, arch) {
        ("macos", "aarch64") => Ok("darwin-arm64"),
        ("macos", "x86_64") => Ok("darwin-x64"),
        ("linux", "x86_64") => Ok("linux-x64"),
        ("linux", "aarch64") => Ok("linux-arm64"),
        ("windows", "x86_64") => Ok("win32-x64"),
        _ => Err(anyhow!(
            "No native Node Runtime bundle is published for {os}/{arch}. \
             Use 'knaix local up --docker' or '--podman' instead."
        ))
        .coded(Code::Precondition),
    }
}

/// Build the default release archive URL for the current platform and version.
pub fn default_archive_url(version: &str) -> Result<String> {
    let target = platform_target(std::env::consts::OS, std::env::consts::ARCH)?;
    let ver = if version.starts_with('v') {
        version.to_string()
    } else {
        format!("v{version}")
    };
    Ok(format!(
        "{DEFAULT_RELEASE_BASE}/{ver}/knaix-node-runtime-{ver}-{target}.tar.gz"
    ))
}

/// Parse a standard `<64-hex>  <filename>` or bare `<64-hex>` SHA-256 string.
pub fn parse_sha256_text(raw: &str) -> Result<String> {
    let token = raw
        .split_whitespace()
        .next()
        .ok_or_else(|| anyhow!("Empty SHA-256 checksum"))?
        .to_ascii_lowercase();
    if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(anyhow!(
            "Invalid SHA-256 checksum '{}': expected 64 hex characters",
            token
        ))
        .coded(Code::Usage);
    }
    Ok(token)
}

/// Validate every entry path inside a tar archive to block zip-slip traversal.
pub fn validate_tar_entries(listing: &str) -> Result<()> {
    for raw in listing.lines() {
        let entry = raw.trim();
        if entry.is_empty() {
            continue;
        }
        if entry.starts_with('/') || entry.starts_with('\\') {
            return Err(anyhow!(
                "Refusing runtime archive containing absolute path '{}'",
                entry
            ));
        }
        for part in entry.split(['/', '\\']) {
            if part == ".." {
                return Err(anyhow!(
                    "Refusing runtime archive containing path traversal '{}'",
                    entry
                ));
            }
        }
    }
    Ok(())
}

/// Download (or copy from local path / `file://`) an archive, verify its
/// SHA-256, unpack into a private staging directory, verify `manifest.json`,
/// and atomically install into `~/.knaix/runtime/`.
pub async fn install_runtime(opts: &InstallOptions) -> Result<PathBuf> {
    let dest = native::runtime_dir();
    if !opts.force && (dest.join("dist/server.js").is_file() || dest.join("server.js").is_file()) {
        println!(
            "{} Native Node Runtime is already installed at {}. Pass {} to reinstall.",
            "Info:".blue(),
            dest.display().to_string().cyan(),
            "--force".cyan()
        );
        return Ok(dest);
    }

    let source = opts
        .url
        .clone()
        .or_else(|| {
            std::env::var("KNAIX_RUNTIME_URL")
                .ok()
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| {
            let ver = opts.version.as_deref().unwrap_or(DEFAULT_RUNTIME_VERSION);
            default_archive_url(ver).unwrap_or_default()
        });
    if source.is_empty() {
        return Err(anyhow!(
            "No native Node Runtime archive URL available for this platform."
        ))
        .coded(Code::Precondition);
    }

    let root = native::knaix_root();
    create_private_dir(&root)?;
    let tmp_archive = root.join(format!(".runtime-download-{}.tar.gz", std::process::id()));
    let staging = root.join(format!(".runtime-staging-{}", std::process::id()));

    let result = install_inner(
        &source,
        opts.sha256.as_deref(),
        &tmp_archive,
        &staging,
        &dest,
    )
    .await;
    let _ = fs::remove_file(&tmp_archive);
    let _ = fs::remove_dir_all(&staging);
    result
}

async fn install_inner(
    source: &str,
    expected_sha: Option<&str>,
    tmp_archive: &Path,
    staging: &Path,
    dest: &Path,
) -> Result<PathBuf> {
    let (actual_sha, expected_hex) =
        if source.starts_with("http://") || source.starts_with("https://") {
            println!(
                "{} Downloading native Node Runtime from {}...",
                "Info:".blue(),
                source.cyan()
            );
            let expected = match expected_sha {
                Some(h) => parse_sha256_text(h)?,
                None => fetch_companion_sha256(source).await?,
            };
            let actual = download_and_hash(source, tmp_archive).await?;
            (actual, expected)
        } else {
            let local_path = source.strip_prefix("file://").unwrap_or(source);
            let p = Path::new(local_path);
            if !p.is_file() {
                return Err(anyhow!("Runtime archive not found at {}", p.display()))
                    .coded(Code::NotFound);
            }
            let expected = match expected_sha {
                Some(h) => parse_sha256_text(h)?,
                None => {
                    let sidecar = PathBuf::from(format!("{local_path}.sha256"));
                    let raw = fs::read_to_string(&sidecar).with_context(|| {
                        format!(
                            "No --sha256 supplied and companion checksum file {} was not found",
                            sidecar.display()
                        )
                    })?;
                    parse_sha256_text(&raw)?
                }
            };
            fs::copy(p, tmp_archive).context("Could not copy local runtime archive")?;
            let actual = sha256_file(tmp_archive)?;
            (actual, expected)
        };

    if actual_sha != expected_hex {
        return Err(anyhow!(
            "Runtime archive SHA-256 mismatch (expected {expected_hex}, got {actual_sha}). Refusing to unpack."
        ))
        .coded(Code::Precondition);
    }

    // Inspect archive entries before unpacking to block path traversal.
    let list_out = Command::new("tar")
        .arg("-tzf")
        .arg(tmp_archive)
        .output()
        .context("Could not inspect archive with `tar`")?;
    if !list_out.status.success() {
        return Err(anyhow!(
            "Runtime archive is not a valid .tar.gz: {}",
            String::from_utf8_lossy(&list_out.stderr).trim()
        ));
    }
    validate_tar_entries(&String::from_utf8_lossy(&list_out.stdout))?;

    let _ = fs::remove_dir_all(staging);
    create_private_dir(staging)?;

    let unpack = Command::new("tar")
        .arg("-xzf")
        .arg(tmp_archive)
        .arg("-C")
        .arg(staging)
        .output()
        .context("Could not extract runtime archive with `tar`")?;
    if !unpack.status.success() {
        return Err(anyhow!(
            "Failed to unpack runtime archive: {}",
            String::from_utf8_lossy(&unpack.stderr).trim()
        ));
    }

    if !staging.join("dist/server.js").is_file() && !staging.join("server.js").is_file() {
        return Err(anyhow!(
            "Unpacked runtime archive does not contain dist/server.js or server.js"
        ));
    }
    let manifest_version = native::verify_manifest(staging)?;

    // Swap staging into place atomically so a failed rename never leaves the
    // machine without its previous working runtime.
    if let Some(parent) = dest.parent() {
        create_private_dir(parent)?;
    }
    let backup = dest.with_extension(format!("bak-{}", std::process::id()));
    let _ = fs::remove_dir_all(&backup);
    let had_previous = dest.exists();
    if had_previous {
        fs::rename(dest, &backup).context("Could not back up existing runtime directory")?;
    }
    if let Err(err) = fs::rename(staging, dest) {
        if had_previous {
            let _ = fs::rename(&backup, dest);
        }
        return Err(err).context("Could not move runtime into destination directory");
    }
    if had_previous {
        let _ = fs::remove_dir_all(&backup);
    }

    let ver_note = manifest_version
        .map(|v| format!(" ({v})"))
        .unwrap_or_default();
    println!(
        "{} Native Node Runtime{} installed and verified at {}.",
        "✓".green(),
        ver_note,
        dest.display().to_string().cyan()
    );
    Ok(dest.to_path_buf())
}

async fn fetch_companion_sha256(archive_url: &str) -> Result<String> {
    let sha_url = format!("{archive_url}.sha256");
    let client = crate::fs_util::http_client(std::time::Duration::from_secs(30))?;
    let resp = client
        .get(&sha_url)
        .send()
        .await
        .context("Could not fetch runtime checksum file")
        .coded(Code::Unavailable)?;
    if !resp.status().is_success() {
        return Err(anyhow!(
            "Checksum file {sha_url} returned HTTP {}. Pass --sha256 explicitly if using a custom mirror.",
            resp.status()
        ))
        .coded(Code::Unavailable);
    }
    let text = resp.text().await?;
    parse_sha256_text(&text)
}

async fn download_and_hash(url: &str, dest: &Path) -> Result<String> {
    let client = crate::fs_util::http_client(std::time::Duration::from_secs(300))?;
    let resp = client
        .get(url)
        .send()
        .await
        .context("Could not download runtime archive")
        .coded(Code::Unavailable)?;
    if !resp.status().is_success() {
        return Err(anyhow!(
            "Download of {url} failed with HTTP {}",
            resp.status()
        ))
        .coded(Code::Unavailable);
    }
    let mut file = fs::File::create(dest)?;
    let mut hasher = Sha256::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.context("Download interrupted")?;
        hasher.update(&bytes);
        file.write_all(&bytes)?;
    }
    file.flush()?;
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::config::ScratchHome;
    #[cfg(unix)]
    use axum::{routing::get, Router};
    #[cfg(unix)]
    use std::collections::BTreeMap;

    #[test]
    fn platform_target_and_sha_parsing_and_tar_traversal_guard() {
        assert_eq!(platform_target("macos", "aarch64").unwrap(), "darwin-arm64");
        assert_eq!(platform_target("macos", "x86_64").unwrap(), "darwin-x64");
        assert_eq!(platform_target("linux", "x86_64").unwrap(), "linux-x64");
        assert_eq!(platform_target("linux", "aarch64").unwrap(), "linux-arm64");
        assert_eq!(platform_target("windows", "x86_64").unwrap(), "win32-x64");
        assert!(platform_target("freebsd", "riscv64").is_err());

        let url_v = default_archive_url("0.11.0").unwrap();
        assert!(url_v.contains("/v0.11.0/knaix-node-runtime-v0.11.0-"));
        assert!(url_v.ends_with(".tar.gz"));
        let url_v2 = default_archive_url("v0.11.0").unwrap();
        assert_eq!(url_v, url_v2);

        let valid = "a".repeat(64);
        assert_eq!(
            parse_sha256_text(&format!("{}  bundle.tar.gz\n", valid.to_uppercase())).unwrap(),
            valid
        );
        assert!(parse_sha256_text("not-a-sha").is_err());
        assert!(parse_sha256_text("").is_err());

        assert!(validate_tar_entries("dist/server.js\nmanifest.json\n").is_ok());
        assert!(validate_tar_entries("/etc/passwd\n").is_err());
        assert!(validate_tar_entries("dist/../../evil.sh\n").is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn installs_verifies_and_rejects_tampered_native_bundle() {
        let home = ScratchHome::new();
        let src_dir = home.0.join("bundle-src");
        fs::create_dir_all(src_dir.join("dist")).unwrap();
        fs::write(src_dir.join("dist/server.js"), "console.log('ok');\n").unwrap();
        let entry_sha = sha256_file(&src_dir.join("dist/server.js")).unwrap();
        let mut files = BTreeMap::new();
        files.insert("dist/server.js".to_string(), entry_sha);
        let manifest = native::RuntimeManifest {
            version: "v0.11.0-test".to_string(),
            files,
        };
        fs::write(
            src_dir.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let archive = home.0.join("knaix-runtime.tar.gz");
        let status = Command::new("tar")
            .args(["-czf"])
            .arg(&archive)
            .args(["-C"])
            .arg(&src_dir)
            .args(["dist/server.js", "manifest.json"])
            .status()
            .unwrap();
        assert!(status.success());

        let archive_bytes = fs::read(&archive).unwrap();
        let archive_sha = sha256_file(&archive).unwrap();

        // Serve both the tarball and its companion .sha256 over loopback HTTP.
        let bytes_for_srv = archive_bytes.clone();
        let sha_for_srv = format!("{archive_sha}  knaix-runtime.tar.gz\n");
        let app = Router::new()
            .route(
                "/runtime.tar.gz",
                get(move || {
                    let b = bytes_for_srv.clone();
                    async move { b }
                }),
            )
            .route(
                "/runtime.tar.gz.sha256",
                get(move || {
                    let s = sha_for_srv.clone();
                    async move { s }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let url = format!("http://127.0.0.1:{port}/runtime.tar.gz");

        // Wrong explicit SHA-256 fails closed before unpacking.
        let bad = install_runtime(&InstallOptions {
            url: Some(url.clone()),
            sha256: Some("0".repeat(64)),
            version: None,
            force: true,
        })
        .await;
        assert!(bad.is_err());
        assert!(!native::runtime_dir().join("dist/server.js").exists());

        // Valid download with companion .sha256 succeeds and verifies manifest.
        let installed = install_runtime(&InstallOptions {
            url: Some(url.clone()),
            sha256: None,
            version: None,
            force: false,
        })
        .await
        .unwrap();
        assert!(installed.join("dist/server.js").is_file());
        assert_eq!(
            native::verify_manifest(&installed).unwrap().as_deref(),
            Some("v0.11.0-test")
        );

        // Local file:// install with --force also works offline.
        fs::write(
            format!("{}.sha256", archive.display()),
            format!("{archive_sha}  knaix-runtime.tar.gz\n"),
        )
        .unwrap();
        let reinstalled = install_runtime(&InstallOptions {
            url: Some(format!("file://{}", archive.display())),
            sha256: None,
            version: None,
            force: true,
        })
        .await
        .unwrap();
        assert!(reinstalled.join("dist/server.js").is_file());

        // Without --force, an already-installed runtime short-circuits cleanly.
        let skipped = install_runtime(&InstallOptions {
            url: Some("file:///nonexistent.tar.gz".to_string()),
            sha256: None,
            version: None,
            force: false,
        })
        .await
        .unwrap();
        assert_eq!(skipped, reinstalled);

        // Missing local archive returns Code::NotFound.
        let missing = install_runtime(&InstallOptions {
            url: Some(format!("file://{}/does-not-exist.tar.gz", home.0.display())),
            sha256: Some(archive_sha.clone()),
            version: None,
            force: true,
        })
        .await
        .unwrap_err();
        assert_eq!(crate::exit::code_of(&missing), Code::NotFound);

        // Missing HTTP companion .sha256 returns Code::Unavailable.
        let missing_sha = install_runtime(&InstallOptions {
            url: Some(format!("http://127.0.0.1:{port}/404.tar.gz")),
            sha256: None,
            version: None,
            force: true,
        })
        .await
        .unwrap_err();
        assert_eq!(crate::exit::code_of(&missing_sha), Code::Unavailable);

        // Missing local sidecar .sha256 fails cleanly when --sha256 is omitted.
        let no_sidecar = home.0.join("no-sidecar.tar.gz");
        fs::copy(&archive, &no_sidecar).unwrap();
        assert!(install_runtime(&InstallOptions {
            url: Some(format!("file://{}", no_sidecar.display())),
            sha256: None,
            version: None,
            force: true,
        })
        .await
        .is_err());

        // Invalid tar archive (corrupted bytes matching explicit SHA-256) fails cleanly.
        let corrupt = home.0.join("corrupt.tar.gz");
        fs::write(&corrupt, b"not a gzip tar archive").unwrap();
        let corrupt_sha = sha256_file(&corrupt).unwrap();
        assert!(install_runtime(&InstallOptions {
            url: Some(format!("file://{}", corrupt.display())),
            sha256: Some(corrupt_sha),
            version: None,
            force: true,
        })
        .await
        .is_err());

        // Valid tar archive missing dist/server.js fails cleanly before swap.
        let empty_src = home.0.join("empty-src");
        fs::create_dir_all(&empty_src).unwrap();
        fs::write(empty_src.join("README.txt"), "no server here").unwrap();
        let no_entry = home.0.join("no-entry.tar.gz");
        assert!(Command::new("tar")
            .args(["-czf"])
            .arg(&no_entry)
            .args(["-C"])
            .arg(&empty_src)
            .arg("README.txt")
            .status()
            .unwrap()
            .success());
        let no_entry_sha = sha256_file(&no_entry).unwrap();
        assert!(install_runtime(&InstallOptions {
            url: Some(format!("file://{}", no_entry.display())),
            sha256: Some(no_entry_sha),
            version: None,
            force: true,
        })
        .await
        .is_err());
    }
}
