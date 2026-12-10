//! Live debounced directory sync (`knaix watch`).
//!
//! Uses a filtered `WalkDir` snapshot loop rather than OS file-watch handles so
//! `UploadFilter::should_enter` prunes `node_modules`/`.git` before touching
//! them (avoiding Linux `inotify` watch-limit exhaustion), works identically on
//! macOS, Linux, and Windows, and inherits the pre-upload secret guard.

use super::*;
use std::collections::BTreeMap;
use std::time::SystemTime;

#[derive(Debug, Clone)]
pub struct WatchOptions {
    pub upload: UploadOptions,
    pub initial_sync: bool,
    pub replace: bool,
    pub prune: bool,
    pub interval: Duration,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    pub len: u64,
    pub modified: Option<SystemTime>,
}

/// Snapshot eligible files under `root`, respecting `UploadFilter` and the
/// pre-upload secret guard.
pub fn snapshot_dir(
    root: &Path,
    opts: &UploadOptions,
) -> Result<(BTreeMap<PathBuf, FileStamp>, usize)> {
    if !root.exists() {
        return Err(anyhow!("Path not found: {}", root.display())).coded(Code::NotFound);
    }
    if !root.is_dir() {
        return Err(anyhow!(
            "'{}' is not a directory. Pass a folder to `knaix watch`.",
            root.display()
        ))
        .coded(Code::Usage);
    }

    let filter = UploadFilter::new(&opts.include, &opts.exclude, opts.all)?
        .with_allow_secrets(opts.allow_secrets);

    let mut files = BTreeMap::new();
    let mut blocked_secrets = 0usize;

    let walker = WalkDir::new(root).into_iter().filter_entry(|e| {
        if !e.file_type().is_dir() || e.depth() == 0 {
            return true;
        }
        let name = e.file_name().to_str().unwrap_or_default();
        filter.should_enter(name)
    });

    for entry in walker.filter_map(|e| e.ok()) {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let relative = path.strip_prefix(root).unwrap_or(path);
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let len = meta.len();
        match filter.verdict(relative, len) {
            Some(SkipReason::SensitiveFile) => {
                blocked_secrets += 1;
            }
            Some(_) => {}
            None => {
                if !opts.allow_secrets
                    && crate::upload_filter::scan_file_for_secrets(path).is_some()
                {
                    blocked_secrets += 1;
                } else {
                    files.insert(
                        path.to_path_buf(),
                        FileStamp {
                            len,
                            modified: meta.modified().ok(),
                        },
                    );
                }
            }
        }
    }

    Ok((files, blocked_secrets))
}

/// Return paths that were newly added or whose size/mtime changed since `prev`.
pub fn diff_snapshots(
    prev: &BTreeMap<PathBuf, FileStamp>,
    curr: &BTreeMap<PathBuf, FileStamp>,
) -> Vec<PathBuf> {
    curr.iter()
        .filter(|(path, stamp)| prev.get(*path) != Some(*stamp))
        .map(|(path, _)| path.clone())
        .collect()
}

/// Return paths that existed in `prev` and were deleted from `curr`.
pub fn diff_removed(
    prev: &BTreeMap<PathBuf, FileStamp>,
    curr: &BTreeMap<PathBuf, FileStamp>,
) -> Vec<PathBuf> {
    prev.keys()
        .filter(|path| !curr.contains_key(*path))
        .cloned()
        .collect()
}

async fn prune_paths(
    ctx: &KnaixContext,
    target: Option<&Target>,
    root: &Path,
    paths: &[PathBuf],
    dry_run: bool,
) -> usize {
    let mut pruned = 0usize;
    for path in paths {
        let rel = path.strip_prefix(root).unwrap_or(path);
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("document")
            .to_string();

        if dry_run {
            println!("  {} {}", "would prune".dimmed(), rel.display());
            pruned += 1;
            continue;
        }

        let Some(target) = target else {
            continue;
        };
        let ids = superseded_by(ctx, target, &name, true).await;
        if !ids.is_empty() {
            let mut removed = 0usize;
            for id in &ids {
                if super::documents::delete_document_by_id(ctx, target, id)
                    .await
                    .is_ok()
                {
                    removed += 1;
                }
            }
            if removed > 0 {
                ctx.info(&format!("  {} Pruned {}", "✓".green(), rel.display()));
                pruned += 1;
            }
        }
    }
    pruned
}

/// Watch `dir` and sync created/modified files until `Ctrl-C`.
pub async fn watch(
    ctx: &KnaixContext,
    target: Option<&Target>,
    dir: &str,
    opts: &WatchOptions,
) -> Result<usize> {
    watch_until(
        ctx,
        target,
        Path::new(dir),
        opts,
        crate::pool::shutdown_signal(),
    )
    .await
}

async fn sync_paths(
    ctx: &KnaixContext,
    target: Option<&Target>,
    root: &Path,
    paths: &[PathBuf],
    replace: bool,
    dry_run: bool,
) -> usize {
    let mut synced = 0usize;
    for path in paths {
        let rel = path.strip_prefix(root).unwrap_or(path);
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("document")
            .to_string();

        if dry_run {
            println!("  {} {}", "would sync".dimmed(), rel.display());
            synced += 1;
            continue;
        }

        let Some(target) = target else {
            continue;
        };
        let superseded = superseded_by(ctx, target, &name, replace).await;
        match upload_single_file(ctx, target, path, &name).await {
            Ok(_) => {
                remove_superseded(ctx, target, &superseded, &name).await;
                synced += 1;
            }
            Err(err) => {
                eprintln!("  {} Failed to sync {}: {}", "✗".red(), rel.display(), err);
            }
        }
    }
    synced
}

/// Core watch loop with an injectable stop future so tests can drive it
/// deterministically without sending OS signals.
async fn watch_until(
    ctx: &KnaixContext,
    target: Option<&Target>,
    root: &Path,
    opts: &WatchOptions,
    stop: impl std::future::Future<Output = ()>,
) -> Result<usize> {
    if opts.interval.is_zero() {
        return Err(anyhow!("--interval must be at least 1 second.")).coded(Code::Usage);
    }

    let (mut baseline, mut prev_blocked) = snapshot_dir(root, &opts.upload)?;
    ctx.info(&format!(
        "{} Watching {} ({} file{}, polling every {}s). Press Ctrl-C to stop.",
        "Info:".blue(),
        root.display().to_string().bold(),
        baseline.len(),
        if baseline.len() == 1 { "" } else { "s" },
        opts.interval.as_secs()
    ));
    if prev_blocked > 0 {
        ctx.info(&format!(
            "  {} Skipped {} sensitive/secret file{} (pass {} to override).",
            "Note:".yellow(),
            prev_blocked,
            if prev_blocked == 1 { "" } else { "s" },
            "--allow-secrets".cyan()
        ));
    }

    let mut total_synced = 0usize;
    let mut total_pruned = 0usize;
    if opts.initial_sync && !baseline.is_empty() {
        let initial: Vec<PathBuf> = baseline.keys().cloned().collect();
        total_synced += sync_paths(ctx, target, root, &initial, opts.replace, opts.dry_run).await;
    }

    tokio::pin!(stop);
    let mut ticker = tokio::time::interval(opts.interval);
    // First tick fires immediately; consume it so we wait one full interval.
    ticker.tick().await;

    loop {
        tokio::select! {
            _ = &mut stop => break,
            _ = ticker.tick() => {
                let Ok((current, blocked_now)) = snapshot_dir(root, &opts.upload) else {
                    continue;
                };
                if blocked_now > prev_blocked {
                    let newly_blocked = blocked_now - prev_blocked;
                    ctx.info(&format!(
                        "  {} Skipped {} newly detected sensitive/secret file{} (pass {} to override).",
                        "Note:".yellow(),
                        newly_blocked,
                        if newly_blocked == 1 { "" } else { "s" },
                        "--allow-secrets".cyan()
                    ));
                }
                prev_blocked = blocked_now;

                let changed = diff_snapshots(&baseline, &current);
                if !changed.is_empty() {
                    total_synced +=
                        sync_paths(ctx, target, root, &changed, opts.replace, opts.dry_run).await;
                }
                if opts.prune {
                    let removed = diff_removed(&baseline, &current);
                    if !removed.is_empty() {
                        total_pruned +=
                            prune_paths(ctx, target, root, &removed, opts.dry_run).await;
                    }
                }
                baseline = current;
            }
        }
    }

    let prune_note = if total_pruned > 0 {
        format!(
            ", pruned {} deleted file{}",
            total_pruned,
            if total_pruned == 1 { "" } else { "s" }
        )
    } else {
        String::new()
    };
    ctx.info(&format!(
        "\n{} Stopped watching. Synced {} file{}{}.",
        "Info:".blue(),
        total_synced,
        if total_synced == 1 { "" } else { "s" },
        prune_note
    ));
    Ok(total_synced)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::post, Json, Router};
    use std::sync::{Arc, Mutex};

    fn default_upload_opts() -> UploadOptions {
        UploadOptions {
            include: vec![],
            exclude: vec![],
            all: false,
            allow_secrets: false,
        }
    }

    fn test_ctx() -> KnaixContext {
        KnaixContext {
            config: crate::config::Config::default(),
            client: reqwest::Client::new(),
            output_format: "text".into(),
            quiet: true,
            verbose: false,
        }
    }

    #[test]
    fn snapshot_and_diff_track_changes_and_skip_secrets() {
        let home = crate::config::ScratchHome::new();
        let dir = home.0.join("docs");
        std::fs::create_dir_all(dir.join("node_modules")).unwrap();
        let a = dir.join("guide.md");
        let env = dir.join(".env");
        let secret = dir.join("leaked.md");
        let ignored = dir.join("node_modules/pkg.md");
        std::fs::write(&a, "v1").unwrap();
        std::fs::write(&env, "SECRET=1").unwrap();
        std::fs::write(
            &secret,
            concat!("key = ghp_", "000000000000000000000000000000000000"),
        )
        .unwrap();
        std::fs::write(&ignored, "skip me").unwrap();

        let (snap1, blocked) = snapshot_dir(&dir, &default_upload_opts()).unwrap();
        assert_eq!(snap1.len(), 1);
        assert!(snap1.contains_key(&a));
        assert_eq!(blocked, 2);
        assert!(diff_snapshots(&snap1, &snap1).is_empty());

        // Modify `a` (different length) and add `b`
        let b = dir.join("new.md");
        std::fs::write(&a, "v2-longer").unwrap();
        std::fs::write(&b, "brand new").unwrap();
        let (snap2, _) = snapshot_dir(&dir, &default_upload_opts()).unwrap();
        let changed = diff_snapshots(&snap1, &snap2);
        assert_eq!(changed, vec![a, b]);
    }

    #[test]
    fn snapshot_rejects_missing_or_non_directory_paths() {
        let home = crate::config::ScratchHome::new();
        let missing = home.0.join("nope");
        assert_eq!(
            crate::exit::code_of(&snapshot_dir(&missing, &default_upload_opts()).unwrap_err()),
            Code::NotFound
        );

        let file = home.0.join("single.md");
        std::fs::write(&file, "hi").unwrap();
        assert_eq!(
            crate::exit::code_of(&snapshot_dir(&file, &default_upload_opts()).unwrap_err()),
            Code::Usage
        );
    }

    #[tokio::test]
    async fn watch_until_syncs_initial_and_modified_files_to_local_node() {
        let ingested = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = ingested.clone();
        let app = Router::new()
            .route(
                "/api/kb/documents",
                post(|| async { Json(serde_json::json!({ "documents": [] })) }),
            )
            .route(
                "/api/kb/ingest",
                post(move |Json(v): Json<serde_json::Value>| async move {
                    if let Some(name) = v["filename"].as_str() {
                        sink.lock().unwrap().push(name.to_string());
                    }
                    Json(serde_json::json!({ "chunkCount": 1, "embeddingProvider": "local" }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let home = crate::config::ScratchHome::new();
        let dir = home.0.join("watched");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("first.md"), "hello").unwrap();

        let dir_for_writer = dir.clone();
        let stop = async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            std::fs::write(dir_for_writer.join("second.md"), "world").unwrap();
            tokio::time::sleep(Duration::from_millis(120)).await;
        };

        let target = Target::Local {
            base,
            instance_id: "inst-1".into(),
        };
        let opts = WatchOptions {
            upload: default_upload_opts(),
            initial_sync: true,
            replace: true,
            prune: false,
            interval: Duration::from_millis(40),
            dry_run: false,
        };
        let count = watch_until(&test_ctx(), Some(&target), &dir, &opts, stop)
            .await
            .unwrap();
        assert_eq!(count, 2);
        let seen = ingested.lock().unwrap().clone();
        assert!(seen.contains(&"first.md".to_string()), "{seen:?}");
        assert!(seen.contains(&"second.md".to_string()), "{seen:?}");
    }

    #[tokio::test]
    async fn watch_prune_tracks_and_removes_deleted_files_and_reports_new_secrets() {
        let home = crate::config::ScratchHome::new();
        let dir = home.0.join("prune-dir");
        std::fs::create_dir_all(&dir).unwrap();
        let doomed = dir.join("old.md");
        std::fs::write(&doomed, "initial content").unwrap();

        let (snap1, _) = snapshot_dir(&dir, &default_upload_opts()).unwrap();
        std::fs::remove_file(&doomed).unwrap();
        let (snap2, _) = snapshot_dir(&dir, &default_upload_opts()).unwrap();
        assert_eq!(diff_removed(&snap1, &snap2), vec![doomed.clone()]);

        // Live dry-run prune + newly added secret file during watch loop.
        std::fs::write(&doomed, "initial content").unwrap();
        let dir_for_writer = dir.clone();
        let stop = async move {
            tokio::time::sleep(Duration::from_millis(35)).await;
            std::fs::remove_file(dir_for_writer.join("old.md")).unwrap();
            std::fs::write(dir_for_writer.join(".env"), "TOKEN=secret").unwrap();
            tokio::time::sleep(Duration::from_millis(80)).await;
        };
        let opts = WatchOptions {
            upload: default_upload_opts(),
            initial_sync: true,
            replace: true,
            prune: true,
            interval: Duration::from_millis(25),
            dry_run: true,
        };
        let synced = watch_until(&test_ctx(), None, &dir, &opts, stop)
            .await
            .unwrap();
        assert_eq!(synced, 1);

        // Live non-dry-run prune calls DELETE /api/kb/document for matching document IDs.
        let deleted = Arc::new(Mutex::new(Vec::<String>::new()));
        let del_sink = deleted.clone();
        let app = Router::new()
            .route(
                "/api/kb/documents",
                post(|| async {
                    Json(serde_json::json!({
                        "documents": [{
                            "document_id": "doc-old-1",
                            "source": "old.md",
                            "chunks": 1
                        }]
                    }))
                }),
            )
            .route(
                "/api/kb/delete",
                post(move |Json(v): Json<serde_json::Value>| async move {
                    if let Some(id) = v["document_id"].as_str() {
                        del_sink.lock().unwrap().push(id.to_string());
                    }
                    Json(serde_json::json!({ "deleted": 1 }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let target = Target::Local {
            base,
            instance_id: "inst-prune".into(),
        };
        let pruned = prune_paths(
            &test_ctx(),
            Some(&target),
            &dir,
            std::slice::from_ref(&doomed),
            false,
        )
        .await;
        assert_eq!(pruned, 1);
        assert_eq!(deleted.lock().unwrap().as_slice(), &["doc-old-1"]);
        srv.abort();
    }

    #[tokio::test]
    async fn watch_dry_run_and_zero_interval_validation() {
        let home = crate::config::ScratchHome::new();
        let dir = home.0.join("dry");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("doc.md"), "content").unwrap();

        let zero = WatchOptions {
            upload: default_upload_opts(),
            initial_sync: true,
            replace: true,
            prune: false,
            interval: Duration::ZERO,
            dry_run: true,
        };
        let err = watch_until(&test_ctx(), None, &dir, &zero, async {})
            .await
            .unwrap_err();
        assert_eq!(crate::exit::code_of(&err), Code::Usage);

        let dry = WatchOptions {
            interval: Duration::from_millis(20),
            ..zero
        };
        let synced = watch_until(&test_ctx(), None, &dir, &dry, async {})
            .await
            .unwrap();
        assert_eq!(synced, 1);
    }
}
