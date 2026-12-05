//! Shared private-file, hashing, encoding, and HTTP client helpers.

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Create `dir` (and any missing parents) and restrict `dir` to `0o700` on Unix.
pub fn create_private_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("Could not create {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// Write a file readable only by its owner (`0o600` on Unix from creation, no
/// umask window) and atomically rename it into place. A unique per-call temp
/// file avoids races between concurrent `knaix` processes, and any failure
/// removes the temp file before returning.
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("The path has no parent directory")?;
    fs::create_dir_all(dir)?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{name}.{}.{seq}.tmp", std::process::id()));

    let write_result = (|| -> Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&tmp)
            .with_context(|| format!("Could not create temp file at {}", tmp.display()))?;
        file.write_all(bytes)
            .with_context(|| format!("Failed to write {}", tmp.display()))?;
        file.sync_all()
            .with_context(|| format!("Failed to flush {}", tmp.display()))?;
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err)
            .with_context(|| format!("Failed to move {} to {}", tmp.display(), path.display()));
    }
    Ok(())
}

/// Lowercase hexadecimal encoding of raw bytes.
pub fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Streaming SHA-256 of a file, returned as 64 lowercase hex characters.
pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file =
        fs::File::open(path).with_context(|| format!("Could not read {}", path.display()))?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)
        .with_context(|| format!("Could not read {}", path.display()))?;
    Ok(hex_encode(&hasher.finalize()))
}

/// Parse one or more PEM-encoded root CA certificates from `path`.
/// Fails closed if the file is unreadable, empty, or contains invalid PEM.
pub fn load_extra_ca_certs(path: &Path) -> Result<Vec<reqwest::Certificate>> {
    let pem = fs::read(path)
        .with_context(|| format!("Could not read CA certificate bundle at {}", path.display()))?;
    let certs = reqwest::Certificate::from_pem_bundle(&pem).with_context(|| {
        format!(
            "CA certificate bundle at {} is not valid PEM",
            path.display()
        )
    })?;
    if certs.is_empty() {
        anyhow::bail!(
            "CA certificate bundle at {} contains no certificates",
            path.display()
        );
    }
    Ok(certs)
}

/// Build an HTTP client with consistent timeout, keepalive, User-Agent, and an
/// optional custom PEM CA bundle (from `KNAIX_CA_CERT` or `config.json`).
pub fn http_client(timeout: Duration) -> Result<reqwest::Client> {
    let ca = crate::config::load_config().ca_cert;
    http_client_with_ca(timeout, ca.as_deref().map(Path::new))
}

/// Build an HTTP client with an explicit optional CA certificate bundle path.
pub fn http_client_with_ca(timeout: Duration, ca_cert: Option<&Path>) -> Result<reqwest::Client> {
    http_client_builder(Some(timeout), ca_cert)?
        .build()
        .context("Could not start the HTTP client")
}

/// Build an HTTP client for long-lived SSE streams (no whole-request timeout,
/// keeps connect timeout, TCP keepalive, User-Agent, and custom CA support).
pub fn http_client_streaming() -> Result<reqwest::Client> {
    let ca = crate::config::load_config().ca_cert;
    http_client_builder(None, ca.as_deref().map(Path::new))?
        .build()
        .context("Could not start the HTTP client")
}

fn http_client_builder(
    timeout: Option<Duration>,
    ca_cert: Option<&Path>,
) -> Result<reqwest::ClientBuilder> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_keepalive(Some(Duration::from_secs(15)))
        .user_agent(concat!("knaix/", env!("CARGO_PKG_VERSION")));

    if let Some(t) = timeout {
        builder = builder.timeout(t);
    }

    if let Some(path) = ca_cert {
        for cert in load_extra_ca_certs(path)? {
            builder = builder.add_root_certificate(cert);
        }
    }

    Ok(builder)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ScratchHome;

    #[test]
    fn write_private_sets_owner_only_mode_and_cleans_up_on_rename_error() {
        let home = ScratchHome::new();
        let target = home.0.join("secret.json");
        write_private(&target, b"top-secret").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "top-secret");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Renaming onto a non-empty directory fails and must not leave a temp file behind.
        let blocked = home.0.join("dir");
        fs::create_dir_all(blocked.join("child")).unwrap();
        assert!(write_private(&blocked, b"nope").is_err());
        let leftovers: Vec<_> = fs::read_dir(&home.0)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp file was left behind: {leftovers:?}"
        );
    }

    #[test]
    fn hex_encode_and_sha256_file_match_known_values() {
        assert_eq!(hex_encode(&[0x00, 0x0a, 0xff]), "000aff");
        let home = ScratchHome::new();
        let file = home.0.join("empty");
        fs::write(&file, b"").unwrap();
        assert_eq!(
            sha256_file(&file).unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn http_client_with_ca_fails_closed_on_missing_empty_or_invalid_pem() {
        let home = ScratchHome::new();
        let missing = home.0.join("does-not-exist.pem");
        assert!(http_client_with_ca(Duration::from_secs(5), Some(&missing)).is_err());

        let empty = home.0.join("empty.pem");
        fs::write(&empty, b"").unwrap();
        assert!(http_client_with_ca(Duration::from_secs(5), Some(&empty)).is_err());

        let invalid = home.0.join("bad.pem");
        fs::write(&invalid, b"not a pem certificate").unwrap();
        assert!(http_client_with_ca(Duration::from_secs(5), Some(&invalid)).is_err());

        // Without a custom CA path, client builds normally.
        assert!(http_client_with_ca(Duration::from_secs(5), None).is_ok());
    }
}
