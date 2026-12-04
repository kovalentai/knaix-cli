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

/// Build an HTTP client with consistent timeout, keepalive, and User-Agent.
pub fn http_client(timeout: Duration) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(timeout)
        .connect_timeout(Duration::from_secs(10))
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_keepalive(Some(Duration::from_secs(15)))
        .user_agent(concat!("knaix/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("Could not start the HTTP client")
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
}
