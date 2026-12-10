//! Local node backup and restore (`knaix local backup` / `knaix local restore`).
//!
//! Creates a verified `.tar.gz` archive of the native local node's PGlite
//! `dataDir` along with `backup-manifest.json` carrying per-file SHA-256
//! checksums and node metadata. Restore validates every archive entry against
//! path-traversal and symlink escapes and verifies every SHA-256 digest before
//! atomically swapping the live store (rolling back on error).

use crate::exit::{Code, WithCode};
use crate::fs_util::{create_private_dir, hex_encode, sha256_file};
use crate::local::{self, native, LocalEngine, LocalNode};
use anyhow::{anyhow, Context, Result};
use colored::*;
use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{IsTerminal, Write};
use std::path::{Component, Path, PathBuf};
use tar::{Archive, Builder, EntryType, Header};
use walkdir::WalkDir;

const MANIFEST_NAME: &str = "backup-manifest.json";

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct BackupManifest {
    pub schema_version: u32,
    pub created_at: String,
    pub cli_version: String,
    pub instance_id: String,
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_timeout_secs: Option<u64>,
    pub files: BTreeMap<String, String>,
}

/// Create a verified `.tar.gz` backup of the local node's persistent store.
///
/// Unless `online` is true, a running native node is stopped cleanly before
/// snapshotting so PGlite flushes its write-ahead log, and is noted in the
/// summary so operators know whether quiescing occurred.
pub async fn backup(out_path: &Path, online: bool, json: bool) -> Result<()> {
    let saved = local::load();
    if let Some(ref node) = saved {
        if node.engine == LocalEngine::Container {
            return Err(anyhow!(
                "Container-backed local nodes store data inside Docker/Podman volume '{}'. \
                 Switch to the native engine or export documents with 'knaix export --all --out <archive.tar.gz>'.",
                local::VOLUME
            ))
            .coded(Code::Precondition);
        }
    }

    let data_dir = saved
        .as_ref()
        .and_then(|n| n.data_dir.as_deref())
        .map(PathBuf::from)
        .unwrap_or(native::data_dir()?);

    if !data_dir.exists() {
        return Err(anyhow!(
            "Local node data directory {} does not exist yet. Start a node with 'knaix local up' first.",
            data_dir.display()
        ))
        .coded(Code::NotFound);
    }

    let mut quiesced = false;
    if !online {
        if let Some(mut node) = saved.clone() {
            if let Some(pid) = node.pid {
                if crate::device::runner::alive(pid) {
                    native::stop_native_pid(pid);
                    node.pid = None;
                    let _ = local::save(&node);
                    quiesced = true;
                }
            }
        }
    }

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let mut files = BTreeMap::new();
    let mut staged_paths: Vec<(String, PathBuf)> = Vec::new();
    for entry in WalkDir::new(&data_dir).follow_links(false) {
        let entry = entry.context("Could not walk local data directory")?;
        if !entry.file_type().is_file() {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(&data_dir)
            .context("Could not compute relative data path")?;
        let posix = rel_to_posix(rel)?;
        let digest = sha256_file(entry.path())?;
        files.insert(posix.clone(), digest);
        staged_paths.push((posix, entry.path().to_path_buf()));
    }

    let instance_id = saved
        .as_ref()
        .map(|n| n.instance_id.clone())
        .unwrap_or_else(local::new_instance_id);
    let manifest = BackupManifest {
        schema_version: 1,
        created_at: crate::keys::format_utc_rfc3339(now_secs),
        cli_version: env!("CARGO_PKG_VERSION").to_string(),
        instance_id: instance_id.clone(),
        port: saved
            .as_ref()
            .map(|n| n.port)
            .unwrap_or(local::DEFAULT_PORT),
        model_url: saved.as_ref().and_then(|n| n.model_url.clone()),
        model: saved.as_ref().and_then(|n| n.model.clone()),
        generation_timeout_secs: saved.as_ref().and_then(|n| n.generation_timeout_secs),
        files: files.clone(),
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;

    if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).context("Could not create backup parent directory")?;
    }

    let tmp = out_path.with_extension(format!("backup.{}.tmp", std::process::id()));
    let write_res = (|| -> Result<u64> {
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts
            .open(&tmp)
            .context("Could not create temporary backup archive")?;
        let gz = GzEncoder::new(file, Compression::default());
        let mut builder = Builder::new(gz);

        let mut m_hdr = Header::new_gnu();
        m_hdr.set_size(manifest_bytes.len() as u64);
        m_hdr.set_mode(0o600);
        m_hdr.set_mtime(now_secs);
        m_hdr.set_cksum();
        builder.append_data(&mut m_hdr, MANIFEST_NAME, manifest_bytes.as_slice())?;

        for (posix, disk_path) in &staged_paths {
            let mut src = File::open(disk_path).context("Could not read file in data directory")?;
            let meta = src.metadata()?;
            let mut hdr = Header::new_gnu();
            hdr.set_size(meta.len());
            hdr.set_mode(0o600);
            hdr.set_mtime(now_secs);
            hdr.set_cksum();
            builder.append_data(&mut hdr, format!("data/{posix}"), &mut src)?;
        }

        let mut gz = builder.into_inner()?;
        gz.flush()?;
        let file = gz.finish()?;
        file.sync_all()?;
        Ok(fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0))
    })();

    let archive_bytes = match write_res {
        Ok(size) => size,
        Err(err) => {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
    };

    fs::rename(&tmp, out_path).context("Could not save backup archive to destination")?;

    let archive_sha256 = sha256_file(out_path)?;

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "archive": out_path.display().to_string(),
                "sha256": archive_sha256,
                "bytes": archive_bytes,
                "files": files.len(),
                "instanceId": instance_id,
                "quiesced": quiesced,
                "online": online,
            }))?
        );
    } else {
        println!(
            "{} Backed up {} file(s) ({} bytes) to {}",
            "✓".green(),
            files.len(),
            archive_bytes,
            out_path.display().to_string().bold()
        );
        println!("  {} {}", "SHA-256:".dimmed(), archive_sha256);
        if quiesced {
            println!(
                "  {} Local node was stopped for a clean snapshot; restart with {}.",
                "Note:".blue(),
                crate::brand::cmd("local up")
            );
        }
    }
    Ok(())
}

/// Restore a local node's store atomically from a verified backup archive.
pub async fn restore(archive_path: &Path, yes: bool, json: bool) -> Result<()> {
    if !archive_path.is_file() {
        return Err(anyhow!(
            "Backup archive {} does not exist.",
            archive_path.display()
        ))
        .coded(Code::NotFound);
    }

    if !yes {
        if !std::io::stdin().is_terminal() {
            return Err(anyhow!(
                "Refusing to overwrite local node data without confirmation. Pass --yes in a script."
            ))
            .coded(Code::Denied);
        }
        let go = dialoguer::Confirm::with_theme(&dialoguer::theme::ColorfulTheme::default())
            .with_prompt(format!(
                "Replace the local node store with {}?",
                archive_path.display()
            ))
            .default(false)
            .interact()
            .unwrap_or(false);
        if !go {
            if !json {
                println!("{} Restore cancelled.", "Info:".blue());
            }
            return Ok(());
        }
    }

    let data_dir = native::data_dir()?;
    let parent = data_dir
        .parent()
        .context("Local data directory has no parent")?;
    create_private_dir(parent)?;

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let stage = parent.join(format!(".restore-stage-{}-{stamp}", std::process::id()));
    let stage_data = stage.join("data");
    create_private_dir(&stage_data)?;

    let unpack_result = unpack_and_verify(archive_path, &stage_data);
    let manifest = match unpack_result {
        Ok(m) => m,
        Err(err) => {
            let _ = fs::remove_dir_all(&stage);
            return Err(err);
        }
    };

    // Stop any running local node before swapping the store.
    if let Some(mut node) = local::load() {
        if let Some(pid) = node.pid {
            if crate::device::runner::alive(pid) {
                native::stop_native_pid(pid);
            }
            node.pid = None;
            let _ = local::save(&node);
        }
    }

    let backup_dir = parent.join(format!(".restore-prev-{}-{stamp}", std::process::id()));
    let had_existing = data_dir.exists();
    if had_existing {
        fs::rename(&data_dir, &backup_dir)
            .context("Could not move existing data directory aside")?;
    }

    if let Err(err) = fs::rename(&stage_data, &data_dir) {
        if had_existing {
            let _ = fs::rename(&backup_dir, &data_dir);
        }
        let _ = fs::remove_dir_all(&stage);
        return Err(err).context("Could not move restored data directory into place");
    }

    let _ = fs::remove_dir_all(&stage);
    if had_existing {
        let _ = fs::remove_dir_all(&backup_dir);
    }

    let existing = local::load();
    let restored_node = LocalNode {
        port: manifest.port,
        instance_id: manifest.instance_id.clone(),
        image: existing
            .as_ref()
            .map(|n| n.image.clone())
            .unwrap_or("native".to_string()),
        engine: LocalEngine::Native,
        container_runtime: None,
        pid: None,
        data_dir: Some(data_dir.to_string_lossy().into_owned()),
        sandbox: None,
        bind_host: None,
        model_url: manifest.model_url.clone(),
        model: manifest.model.clone(),
        remote_id: existing.as_ref().and_then(|n| n.remote_id.clone()),
        relay_pid: None,
        generation_timeout_secs: manifest.generation_timeout_secs,
        api_keys: existing.map(|n| n.api_keys).unwrap_or_default(),
    };
    local::save(&restored_node)?;

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "restored": true,
                "archive": archive_path.display().to_string(),
                "files": manifest.files.len(),
                "instanceId": manifest.instance_id,
                "dataDir": data_dir.display().to_string(),
            }))?
        );
    } else {
        println!(
            "{} Restored {} file(s) for instance {} into {}.",
            "✓".green(),
            manifest.files.len(),
            manifest.instance_id.cyan(),
            data_dir.display().to_string().bold()
        );
        println!(
            "  {} Start the restored node with {}.",
            "Next:".blue(),
            crate::brand::cmd("local up")
        );
    }
    Ok(())
}

fn rel_to_posix(rel: &Path) -> Result<String> {
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg
                    .to_str()
                    .context("Non-UTF-8 path in local data directory")?;
                parts.push(s);
            }
            _ => {
                return Err(anyhow!("Unexpected path component in local data directory"));
            }
        }
    }
    if parts.is_empty() {
        return Err(anyhow!("Empty relative path"));
    }
    Ok(parts.join("/"))
}

fn validate_relative_path(path: &Path) -> Result<PathBuf> {
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(anyhow!(
                    "Refusing unsafe path '{}' inside backup archive.",
                    path.display()
                ))
                .coded(Code::Denied);
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(anyhow!("Refusing empty path inside backup archive.")).coded(Code::Denied);
    }
    Ok(clean)
}

fn unpack_and_verify(archive_path: &Path, stage_data: &Path) -> Result<BackupManifest> {
    let file = File::open(archive_path).context("Could not open backup archive")?;
    let gz = GzDecoder::new(file);
    let mut archive = Archive::new(gz);

    let mut manifest: Option<BackupManifest> = None;
    let mut extracted_digests: BTreeMap<String, String> = BTreeMap::new();

    for entry_res in archive.entries().context("Invalid tar.gz backup archive")? {
        let mut entry = entry_res.context("Corrupt entry in backup archive")?;
        let kind = entry.header().entry_type();
        if !matches!(kind, EntryType::Regular | EntryType::Directory) {
            return Err(anyhow!(
                "Refusing unsupported entry type ({kind:?}) in backup archive."
            ))
            .coded(Code::Denied);
        }
        let raw_path = entry
            .path()
            .context("Could not read entry path in backup archive")?
            .into_owned();
        let rel = validate_relative_path(&raw_path)?;

        if rel == Path::new(MANIFEST_NAME) {
            let mut buf = Vec::new();
            std::io::Read::read_to_end(&mut entry, &mut buf)?;
            let parsed: BackupManifest =
                serde_json::from_slice(&buf).context("Invalid backup-manifest.json in archive")?;
            if parsed.schema_version != 1 {
                return Err(anyhow!(
                    "Unsupported backup schema version {}.",
                    parsed.schema_version
                ))
                .coded(Code::Precondition);
            }
            manifest = Some(parsed);
            continue;
        }

        if kind == EntryType::Directory {
            continue;
        }

        let stripped = rel
            .strip_prefix("data")
            .map_err(|_| {
                anyhow!(
                    "Unexpected file '{}' outside data/ in backup archive.",
                    rel.display()
                )
            })
            .coded(Code::Denied)?;
        let clean_sub = validate_relative_path(stripped)?;
        let posix = rel_to_posix(&clean_sub)?;
        let dest = stage_data.join(&clean_sub);
        if let Some(p) = dest.parent() {
            create_private_dir(p)?;
        }

        let mut buf = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut buf)?;
        let digest = hex_encode(&Sha256::digest(&buf));
        crate::fs_util::write_private(&dest, &buf)?;
        extracted_digests.insert(posix, digest);
    }

    let manifest = manifest
        .ok_or_else(|| anyhow!("Backup archive is missing '{MANIFEST_NAME}'."))
        .coded(Code::Precondition)?;

    if manifest.files.len() != extracted_digests.len() {
        return Err(anyhow!(
            "Backup archive file count mismatch (manifest lists {}, archive contains {}).",
            manifest.files.len(),
            extracted_digests.len()
        ))
        .coded(Code::Denied);
    }

    for (path, expected_sha) in &manifest.files {
        let actual = extracted_digests
            .get(path)
            .ok_or_else(|| anyhow!("Backup archive is missing file '{path}' listed in manifest."))
            .coded(Code::Denied)?;
        if actual != &expected_sha.to_ascii_lowercase() {
            return Err(anyhow!(
                "Checksum mismatch for '{path}' in backup archive (expected {expected_sha}, got {actual})."
            ))
            .coded(Code::Denied);
        }
    }

    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ScratchHome;

    #[tokio::test]
    async fn backup_and_restore_round_trip_and_reject_tampering() {
        let home = ScratchHome::new();
        let data = native::data_dir().unwrap();
        fs::create_dir_all(data.join("pg")).unwrap();
        fs::write(data.join("pg/state.bin"), b"original-store-bytes").unwrap();
        fs::write(data.join("meta.json"), b"{\"ok\":true}").unwrap();

        let node = LocalNode {
            port: 8080,
            instance_id: "inst-backup-1".into(),
            image: "native".into(),
            engine: LocalEngine::Native,
            container_runtime: None,
            pid: None,
            data_dir: Some(data.to_string_lossy().into_owned()),
            sandbox: None,
            bind_host: None,
            model_url: Some("http://127.0.0.1:11434/v1".into()),
            model: Some("qwen2.5:14b".into()),
            remote_id: None,
            relay_pid: None,
            generation_timeout_secs: Some(180),
            api_keys: vec![],
        };
        local::save(&node).unwrap();

        let archive = home.0.join("local-backup.tar.gz");
        backup(&archive, true, true).await.unwrap();
        assert!(archive.is_file());

        // Overwrite live store, then restore and verify original contents return.
        fs::write(data.join("pg/state.bin"), b"corrupted").unwrap();
        restore(&archive, true, true).await.unwrap();
        assert_eq!(
            fs::read(data.join("pg/state.bin")).unwrap(),
            b"original-store-bytes"
        );
        let restored = local::load().unwrap();
        assert_eq!(restored.instance_id, "inst-backup-1");
        assert_eq!(restored.model.as_deref(), Some("qwen2.5:14b"));

        // Verify path-traversal archive is refused with Code::Denied.
        let evil = home.0.join("evil.tar.gz");
        {
            let f = File::create(&evil).unwrap();
            let gz = GzEncoder::new(f, Compression::default());
            let mut b = Builder::new(gz);
            let mut h = Header::new_gnu();
            let payload = b"evil";
            h.set_size(payload.len() as u64);
            h.set_mode(0o600);
            let _ = b.append_data(&mut h, "data/ok.txt", &payload[..]);
            // Verify validate_relative_path catches parent dir traversal directly.
            assert_eq!(
                crate::exit::code_of(
                    &validate_relative_path(Path::new("../escape.txt")).unwrap_err()
                ),
                Code::Denied
            );
            let gz = b.into_inner().unwrap();
            gz.finish().unwrap();
        }
        // Archive without manifest fails closed.
        let err = restore(&evil, true, true).await.unwrap_err();
        assert_eq!(crate::exit::code_of(&err), Code::Precondition);

        // Missing archive fails with NotFound.
        let missing = restore(&home.0.join("missing.tar.gz"), true, true)
            .await
            .unwrap_err();
        assert_eq!(crate::exit::code_of(&missing), Code::NotFound);

        // Archive with wrong checksum fails closed with Code::Denied.
        let bad_sha = home.0.join("bad-sha.tar.gz");
        {
            let f = File::create(&bad_sha).unwrap();
            let gz = GzEncoder::new(f, Compression::default());
            let mut b = Builder::new(gz);
            let mut manifest_files = BTreeMap::new();
            manifest_files.insert("a.bin".to_string(), "0".repeat(64));
            let m = BackupManifest {
                schema_version: 1,
                created_at: "2026-12-09T00:00:00Z".into(),
                cli_version: "0.11.0".into(),
                instance_id: "inst-1".into(),
                port: 8080,
                model_url: None,
                model: None,
                generation_timeout_secs: None,
                files: manifest_files,
            };
            let mb = serde_json::to_vec(&m).unwrap();
            let mut mh = Header::new_gnu();
            mh.set_size(mb.len() as u64);
            mh.set_mode(0o600);
            b.append_data(&mut mh, MANIFEST_NAME, mb.as_slice())
                .unwrap();

            let payload = b"tampered-bytes";
            let mut fh = Header::new_gnu();
            fh.set_size(payload.len() as u64);
            fh.set_mode(0o600);
            b.append_data(&mut fh, "data/a.bin", &payload[..]).unwrap();
            let gz = b.into_inner().unwrap();
            gz.finish().unwrap();
        }
        let sha_err = restore(&bad_sha, true, false).await.unwrap_err();
        assert_eq!(crate::exit::code_of(&sha_err), Code::Denied);

        // Archive with file outside data/ fails with Code::Denied.
        let outside = home.0.join("outside.tar.gz");
        {
            let f = File::create(&outside).unwrap();
            let gz = GzEncoder::new(f, Compression::default());
            let mut b = Builder::new(gz);
            let payload = b"stray";
            let mut fh = Header::new_gnu();
            fh.set_size(payload.len() as u64);
            fh.set_mode(0o600);
            b.append_data(&mut fh, "other/a.bin", &payload[..]).unwrap();
            let gz = b.into_inner().unwrap();
            gz.finish().unwrap();
        }
        let outside_err = restore(&outside, true, false).await.unwrap_err();
        assert_eq!(crate::exit::code_of(&outside_err), Code::Denied);

        // Archive with unsupported schema_version fails with Precondition.
        let bad_ver = home.0.join("bad-ver.tar.gz");
        {
            let f = File::create(&bad_ver).unwrap();
            let gz = GzEncoder::new(f, Compression::default());
            let mut b = Builder::new(gz);
            let mb = serde_json::to_vec(&serde_json::json!({
                "schema_version": 99,
                "created_at": "2026-12-09T00:00:00Z",
                "cli_version": "0.11.0",
                "instance_id": "inst-1",
                "port": 8080,
                "files": {}
            }))
            .unwrap();
            let mut mh = Header::new_gnu();
            mh.set_size(mb.len() as u64);
            mh.set_mode(0o600);
            b.append_data(&mut mh, MANIFEST_NAME, mb.as_slice())
                .unwrap();
            let gz = b.into_inner().unwrap();
            gz.finish().unwrap();
        }
        let ver_err = restore(&bad_ver, true, false).await.unwrap_err();
        assert_eq!(crate::exit::code_of(&ver_err), Code::Precondition);

        // Container-backed node backup fails with Precondition.
        let mut container_node = node;
        container_node.engine = LocalEngine::Container;
        local::save(&container_node).unwrap();
        let cont_err = backup(&home.0.join("c.tar.gz"), false, false)
            .await
            .unwrap_err();
        assert_eq!(crate::exit::code_of(&cont_err), Code::Precondition);
    }
}
