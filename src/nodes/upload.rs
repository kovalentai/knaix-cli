use super::*;

pub async fn upload_single_file(
    ctx: &KnaixContext,
    target: &Target,
    path: &Path,
    file_name: &str,
) -> Result<u64> {
    if let Target::Local { base, instance_id } = target {
        return upload_local(ctx, base, instance_id, path, file_name).await;
    }
    let node_id = &target.label();
    let token = ctx.get_token()?;
    let file_size = tokio::fs::metadata(path)
        .await
        .context("Could not read file metadata")?
        .len();

    ctx.info(&format!(
        "\n  {} {} ({})",
        "Uploading".cyan(),
        file_name.bold().white(),
        format_file_size(file_size).dimmed()
    ));

    let pb = ctx.progress_bar(file_size);
    pb.set_style(
        ProgressStyle::default_bar()
            .template(
                "  {spinner:.cyan} [{bar:40.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec})",
            )
            .unwrap()
            .progress_chars("=>-"),
    );
    pb.enable_steady_tick(Duration::from_millis(100));

    let file = File::open(path).await.context("Could not open file")?;
    let raw_stream = FramedRead::new(file, BytesCodec::new());

    let pb_clone = pb.clone();
    let tracked_stream = raw_stream.map(move |chunk_result| {
        chunk_result.map(|bytes| {
            pb_clone.inc(bytes.len() as u64);
            bytes.freeze()
        })
    });

    let body = reqwest::Body::wrap_stream(tracked_stream);
    let part = multipart::Part::stream_with_length(body, file_size)
        .file_name(file_name.to_string())
        .mime_str("application/octet-stream")
        .unwrap();

    let form = multipart::Form::new().part("file", part);
    // Native ingest: the control plane parses and chunks, and the chunks land
    // in the node's own store rather than a workspace on the node's runtime.
    let url = format!("{}/api/knowledge/{}/documents", ctx.config.api_url, node_id);

    match ctx
        .client
        .post(&url)
        .header(AUTHORIZATION, format!("Bearer {}", token))
        // Sized to the upload, not the default: a large document on a slow
        // link outlasts the 30 seconds that protect quick lookups.
        .timeout(Duration::from_secs(600))
        .multipart(form)
        .send()
        .await
    {
        Ok(resp) => {
            pb.finish_and_clear();
            let status = resp.status();
            let data: serde_json::Value = resp.json().await.unwrap_or_default();

            if status.is_success() && data["success"].as_bool().unwrap_or(false) {
                let chunks = data["data"]["chunkCount"].as_u64().unwrap_or(0);
                ctx.info(&format!(
                    "  {} {} ingested ({} chunk{}).",
                    "✓".green(),
                    file_name.white(),
                    chunks,
                    if chunks == 1 { "" } else { "s" }
                ));
                Ok(chunks)
            } else {
                let err = data["error"].as_str().unwrap_or("Unknown error");
                Err(anyhow!("Upload failed: HTTP {} - {}", status, err))
                    .coded(Code::for_status(status.as_u16()))
            }
        }
        Err(e) => {
            pb.finish_and_clear();
            Err(e).context("Networking error during upload")
        }
    }
}

/// Streams `{"instance_id":...,"filename":...,"content_base64":"<base64>"}`
/// directly from `file` in 48 KiB chunks so peak memory stays ~64 KiB regardless
/// of file size instead of holding raw bytes, base64 text, and serialized JSON
/// simultaneously.
pub(super) fn stream_local_ingest_body(
    instance_id: &str,
    file_name: &str,
    file: File,
    file_size: u64,
    progress: Option<ProgressBar>,
) -> Result<(reqwest::Body, u64)> {
    use tokio::io::AsyncReadExt;

    let id_json = serde_json::to_string(instance_id)?;
    let name_json = serde_json::to_string(file_name)?;
    let prefix = format!(r#"{{"instance_id":{id_json},"filename":{name_json},"content_base64":""#);
    // Standard padded base64 expands every 3-byte group (rounded up) to 4 bytes,
    // plus 2 bytes for the closing `"}`. Setting Content-Length keeps the body
    // streamed without requiring chunked transfer encoding.
    let content_length = prefix.len() as u64 + file_size.div_ceil(3) * 4 + 2;

    // Divisible by 3 so every non-final chunk encodes without `=` padding.
    const CHUNK_SIZE: usize = 48 * 1024;

    enum State {
        Prefix {
            prefix: String,
            file: File,
            progress: Option<ProgressBar>,
        },
        Body {
            file: File,
            buf: Vec<u8>,
            carry: [u8; 2],
            carry_len: usize,
            progress: Option<ProgressBar>,
        },
        Done,
    }

    let stream = futures_util::stream::unfold(
        State::Prefix {
            prefix,
            file,
            progress,
        },
        |state| async move {
            match state {
                State::Prefix {
                    prefix,
                    file,
                    progress,
                } => Some((
                    Ok::<Vec<u8>, std::io::Error>(prefix.into_bytes()),
                    State::Body {
                        file,
                        buf: vec![0u8; CHUNK_SIZE + 2],
                        carry: [0u8; 2],
                        carry_len: 0,
                        progress,
                    },
                )),
                State::Body {
                    mut file,
                    mut buf,
                    mut carry,
                    mut carry_len,
                    progress,
                } => loop {
                    buf[..carry_len].copy_from_slice(&carry[..carry_len]);
                    match file.read(&mut buf[carry_len..]).await {
                        Ok(0) => {
                            let mut tail = if carry_len > 0 {
                                BASE64.encode(&carry[..carry_len]).into_bytes()
                            } else {
                                Vec::with_capacity(2)
                            };
                            tail.extend_from_slice(br#""}"#);
                            return Some((Ok(tail), State::Done));
                        }
                        Ok(n) => {
                            if let Some(pb) = &progress {
                                pb.inc(n as u64);
                            }
                            let total = carry_len + n;
                            let usable = (total / 3) * 3;
                            let rem = total - usable;
                            carry[..rem].copy_from_slice(&buf[usable..total]);
                            carry_len = rem;
                            if usable == 0 {
                                continue;
                            }
                            let encoded = BASE64.encode(&buf[..usable]).into_bytes();
                            return Some((
                                Ok(encoded),
                                State::Body {
                                    file,
                                    buf,
                                    carry,
                                    carry_len,
                                    progress,
                                },
                            ));
                        }
                        Err(e) => return Some((Err(e), State::Done)),
                    }
                },
                State::Done => None,
            }
        },
    );

    Ok((reqwest::Body::wrap_stream(stream), content_length))
}

/// Send one file to the local node, which parses, chunks and embeds it itself.
///
/// The bytes go as base64 in a JSON body rather than multipart: the node's
/// ingest intent takes one shape for text, a file, or a URL, and a CLI that
/// spoke a second wire format for the same operation would be a second thing to
/// keep in step.
pub(super) async fn upload_local(
    ctx: &KnaixContext,
    base: &str,
    instance_id: &str,
    path: &Path,
    file_name: &str,
) -> Result<u64> {
    let file_size = tokio::fs::metadata(path)
        .await
        .context("Could not read file metadata")?
        .len();
    ctx.info(&format!(
        "\n  {} {} ({})",
        "Ingesting".cyan(),
        file_name.bold().white(),
        format_file_size(file_size).dimmed()
    ));

    let pb = ctx.progress_bar(file_size);
    pb.set_style(
        ProgressStyle::default_bar()
            .template(
                "  {spinner:.cyan} [{bar:40.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec})",
            )
            .unwrap()
            .progress_chars("=>-"),
    );
    pb.enable_steady_tick(Duration::from_millis(100));

    let file = File::open(path).await.context("Could not read the file")?;
    let (body, content_length) =
        stream_local_ingest_body(instance_id, file_name, file, file_size, Some(pb.clone()))?;

    let resp = match ctx
        .client
        .post(format!("{}/api/kb/ingest", base))
        // Parsing and embedding a large document can outlast the default.
        .timeout(Duration::from_secs(600))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(reqwest::header::CONTENT_LENGTH, content_length)
        .body(body)
        .send()
        .await
    {
        Ok(r) => {
            pb.finish_and_clear();
            r
        }
        Err(e) => {
            pb.finish_and_clear();
            return Err(e).context(
                "Could not reach the local node. Is it running? Try 'knaix local status'.",
            );
        }
    };

    let status = resp.status();
    let body: serde_json::Value = resp.json().await.unwrap_or_default();
    if !status.is_success() {
        let detail = body["message"]
            .as_str()
            .or_else(|| body["error"].as_str())
            .unwrap_or("unknown error");
        return Err(anyhow!("Ingest failed: HTTP {} - {}", status, detail))
            .coded(Code::for_status(status.as_u16()));
    }

    let chunks = body["chunkCount"].as_u64().unwrap_or(0);
    ctx.info(&format!(
        "  {} {} ingested ({} chunk{}), embedded by {}.",
        "\u{2713}".green(),
        file_name.white(),
        chunks,
        if chunks == 1 { "" } else { "s" },
        body["embeddingProvider"]
            .as_str()
            .unwrap_or("the node")
            .dimmed()
    ));
    Ok(chunks)
}

/// What a directory upload did, so the summary can be specific.
#[derive(Default)]
pub struct UploadSummary {
    pub ingested: usize,
    pub chunks: u64,
    pub skipped: Vec<(String, SkipReason)>,
    /// Directories never descended into. Their contents are never walked, so
    /// there is no file count to give -- naming the directories is both cheaper
    /// and more useful than a number.
    pub pruned_dirs: Vec<String>,
    pub failed: Vec<(String, String)>,
}

/// How an upload chooses files. Not whether it sends them: that is decided
/// before this is built, because planning needs no node and sending does.
#[derive(Debug, Clone)]
pub struct UploadOptions {
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub all: bool,
    pub allow_secrets: bool,
}

/// What an upload would send, worked out without touching the network.
///
/// Separated from sending because deciding which files qualify is entirely
/// local: it reads the directory and the filters and nothing else. Keeping it
/// joined to the send meant `--dry-run` needed a reachable node to answer a
/// question no node is involved in.
pub struct UploadPlan {
    pub queue: Vec<PathBuf>,
    pub summary: UploadSummary,
    /// Set when the caller named one file rather than a directory.
    pub single_file: Option<String>,
}

pub fn plan_upload(
    ctx: &KnaixContext,
    file_path: &str,
    opts: &UploadOptions,
) -> Result<UploadPlan> {
    let base_path = Path::new(file_path);
    if !base_path.exists() {
        return Err(anyhow!("Path not found: {}", file_path)).coded(Code::NotFound);
    }

    let filter = UploadFilter::new(&opts.include, &opts.exclude, opts.all)?
        .with_allow_secrets(opts.allow_secrets);

    if !base_path.is_dir() {
        let name = file_name_of(base_path);
        if !opts.allow_secrets {
            if crate::upload_filter::is_sensitive_filename(base_path) {
                return Err(anyhow!(
                    "Refusing to upload sensitive file '{name}'. Pass --allow-secrets to override."
                ))
                .coded(Code::Denied);
            }
            if let Some(kind) = crate::upload_filter::scan_file_for_secrets(base_path) {
                return Err(anyhow!(
                    "Refusing to upload '{name}': appears to contain {kind}. Pass --allow-secrets to override."
                ))
                .coded(Code::Denied);
            }
        }
        // A named file is uploaded because it was named. Filters describe how
        // to search a directory, not permission to ignore an explicit request.
        return Ok(UploadPlan {
            queue: vec![base_path.to_path_buf()],
            summary: UploadSummary::default(),
            single_file: Some(name),
        });
    }

    // Said before the walk, not after it. It is the only thing that speaks
    // during a long scan, so printing it once the scan is done makes it a
    // report of the past rather than a sign of life.
    ctx.info(&format!("{} Scanning {}", "Info:".blue(), file_path.bold()));

    let mut queue: Vec<PathBuf> = Vec::new();
    let mut summary = UploadSummary::default();

    let pruned = std::cell::RefCell::new(Vec::new());
    let walker = WalkDir::new(base_path).into_iter().filter_entry(|e| {
        if !e.file_type().is_dir() || e.depth() == 0 {
            return true;
        }
        let name = e.file_name().to_str().unwrap_or_default();
        if filter.should_enter(name) {
            true
        } else {
            pruned.borrow_mut().push(name.to_string());
            false
        }
    });

    for entry in walker.filter_map(|e| e.ok()) {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let relative = path.strip_prefix(base_path).unwrap_or(path);
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);

        match filter.verdict(relative, size) {
            Some(reason) => summary
                .skipped
                .push((relative.display().to_string(), reason)),
            None => {
                if !opts.allow_secrets
                    && crate::upload_filter::scan_file_for_secrets(path).is_some()
                {
                    summary
                        .skipped
                        .push((relative.display().to_string(), SkipReason::ContainsSecret));
                } else {
                    queue.push(path.to_path_buf());
                }
            }
        }
    }

    summary.pruned_dirs = pruned.into_inner();
    summary.pruned_dirs.sort();
    summary.pruned_dirs.dedup();

    Ok(UploadPlan {
        queue,
        summary,
        single_file: None,
    })
}

/// Report a plan without sending anything. Needs no node.
pub fn report_plan(plan: &UploadPlan, file_path: &str) {
    if let Some(name) = &plan.single_file {
        println!("  {} {}", "would ingest".dimmed(), name);
        return;
    }
    report_dry_run(&plan.queue, &plan.summary, Path::new(file_path));
}

/// Send a plan. The plan is made first and separately, so a bad path or a glob
/// that matches nothing is reported before a node is ever resolved: typing a
/// path that does not exist should say so, not ask you to log in.
pub async fn upload(
    ctx: &KnaixContext,
    target: &Target,
    file_path: &str,
    plan: UploadPlan,
    replace: bool,
) -> Result<()> {
    let base_path = Path::new(file_path);

    let UploadPlan {
        queue,
        mut summary,
        single_file,
    } = plan;

    if let Some(file_name) = single_file {
        let superseded = superseded_by(ctx, target, &file_name, replace).await;
        let ingested = upload_single_file(ctx, target, base_path, &file_name).await;
        if ingested.is_ok() {
            remove_superseded(ctx, target, &superseded, &file_name).await;
        }
        return ingested.map(|_| ());
    }

    if queue.is_empty() {
        ctx.info(&format!(
            "{} Nothing to ingest. {} file(s) were skipped; pass {} to see why, or {} to send everything.",
            "Info:".blue(),
            summary.skipped.len(),
            "--dry-run".cyan(),
            "--all".cyan()
        ));
        return Ok(());
    }

    let total = queue.len();
    for (i, path) in queue.iter().enumerate() {
        let file_name = file_name_of(path);
        ctx.info(&format!(
            "  {} {} of {}",
            "[".dimmed(),
            i + 1,
            format!("{}]", total).dimmed()
        ));
        // One bad file must not abandon the rest: a partial ingest that stops
        // wherever it happened to fail is worse than a complete one with a
        // named failure, because nothing says how far it got.
        let superseded = superseded_by(ctx, target, &file_name, replace).await;
        match upload_single_file(ctx, target, path, &file_name).await {
            Ok(chunks) => {
                remove_superseded(ctx, target, &superseded, &file_name).await;
                summary.ingested += 1;
                summary.chunks += chunks;
            }
            Err(e) => {
                println!("  {} {}: {}", "✗".red(), file_name, e);
                summary.failed.push((file_name, e.to_string()));
            }
        }
    }

    if ctx.show_progress() {
        report_summary(&summary);
    }

    if summary.failed.is_empty() {
        Ok(())
    } else {
        Err(anyhow!(
            "{} of {} file(s) failed to ingest",
            summary.failed.len(),
            total
        ))
    }
}

pub(super) fn file_name_of(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_str()
        .unwrap_or("file")
        .to_string()
}

/// Serialize a dry-run upload plan as machine-readable JSON for `-o json`.
pub fn plan_to_json(plan: &UploadPlan, raw: &str) -> serde_json::Value {
    let base = Path::new(raw);
    let files: Vec<String> = plan
        .queue
        .iter()
        .map(|p| {
            if plan.single_file.is_some() {
                p.display().to_string()
            } else {
                p.strip_prefix(base).unwrap_or(p).display().to_string()
            }
        })
        .collect();
    let skipped: Vec<serde_json::Value> = plan
        .summary
        .skipped
        .iter()
        .map(|(p, reason)| {
            let rel = Path::new(p).strip_prefix(base).unwrap_or(Path::new(p));
            serde_json::json!({
                "path": rel.display().to_string(),
                "reason": reason.describe(),
            })
        })
        .collect();
    serde_json::json!({
        "target": raw,
        "wouldIngest": files,
        "prunedDirs": plan.summary.pruned_dirs,
        "skipped": skipped,
    })
}

pub(super) fn report_dry_run(queue: &[PathBuf], summary: &UploadSummary, base: &Path) {
    println!(
        "\n{}",
        format!("Would ingest {} file(s):", queue.len()).bold()
    );
    for path in queue.iter().take(50) {
        let rel = path.strip_prefix(base).unwrap_or(path);
        println!("  {} {}", "+".green(), rel.display());
    }
    if queue.len() > 50 {
        println!("  {} and {} more", "+".green(), queue.len() - 50);
    }

    if !summary.pruned_dirs.is_empty() {
        println!(
            "\n{} {}",
            "Not descended into:".dimmed(),
            summary.pruned_dirs.join(", ").dimmed()
        );
    }

    if !summary.skipped.is_empty() {
        // Grouped, because a hundred lines of "unsupported type" teaches less
        // than one line saying a hundred were.
        let mut counts: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
        for (_, reason) in &summary.skipped {
            *counts.entry(reason.describe()).or_default() += 1;
        }
        println!(
            "\n{}",
            format!("Skipping {} file(s):", summary.skipped.len()).dimmed()
        );
        for (reason, count) in counts {
            println!("  {} {} ({})", "-".dimmed(), reason.dimmed(), count);
        }
    }
    println!();
}

/// True when `input` looks like an HTTP(S) URL rather than a local path.
pub fn looks_like_url(input: &str) -> bool {
    let lower = input.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

/// Validate a URL for ingestion.
///
/// Refuses malformed URLs with `Code::Usage` and refuses URLs that embed
/// credentials (`https://user:pass@host/...`) with `Code::Denied` unless
/// `allow_secrets` is set, because the URL itself becomes the stored document
/// source label.
pub fn validate_upload_url(raw: &str, allow_secrets: bool) -> Result<String> {
    let parsed = url::Url::parse(raw)
        .map_err(|e| anyhow!("Invalid URL '{}': {}", raw, e))
        .coded(Code::Usage)?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(anyhow!(
            "Unsupported URL scheme '{}' (expected http or https).",
            parsed.scheme()
        ))
        .coded(Code::Usage);
    }
    if parsed.host_str().is_none() {
        return Err(anyhow!("Invalid URL '{}': missing host.", raw)).coded(Code::Usage);
    }
    if !allow_secrets && (!parsed.username().is_empty() || parsed.password().is_some()) {
        return Err(anyhow!(
            "Refusing to ingest URL with embedded credentials. Remove the user/password from the URL or pass --allow-secrets to override."
        ))
        .coded(Code::Denied);
    }
    Ok(parsed.to_string())
}

/// Report a URL dry-run without touching the network.
pub fn report_url_dry_run(url: &str, custom_name: Option<&str>) {
    match custom_name {
        Some(name) => println!("  {} {} (as {})", "would ingest".dimmed(), url, name),
        None => println!("  {} {}", "would ingest".dimmed(), url),
    }
}

/// Ingest a web page or document URL into a local or hosted node.
///
/// SSRF checks run on the node (local) or control plane (hosted). When
/// `replace` is set, any previously ingested document under the same label is
/// removed only after the new ingest succeeds.
pub async fn upload_url(
    ctx: &KnaixContext,
    target: &Target,
    raw_url: &str,
    custom_name: Option<&str>,
    replace: bool,
) -> Result<u64> {
    let source_label = custom_name.unwrap_or(raw_url);
    let superseded = superseded_by(ctx, target, source_label, replace).await;

    let result = match target {
        Target::Local { base, instance_id } => {
            upload_url_local(ctx, base, instance_id, raw_url, custom_name).await
        }
        Target::Remote { uuid } => upload_url_remote(ctx, uuid, raw_url).await,
    };

    if result.is_ok() {
        remove_superseded(ctx, target, &superseded, source_label).await;
    }
    result
}

async fn upload_url_local(
    ctx: &KnaixContext,
    base: &str,
    instance_id: &str,
    raw_url: &str,
    custom_name: Option<&str>,
) -> Result<u64> {
    ctx.info(&format!(
        "\n  {} {}",
        "Ingesting".cyan(),
        raw_url.bold().white()
    ));

    let mut payload = serde_json::json!({
        "instance_id": instance_id,
        "url": raw_url,
    });
    if let Some(name) = custom_name {
        payload["filename"] = serde_json::Value::String(name.to_string());
    }

    let resp = ctx
        .client
        .post(format!("{}/api/kb/ingest", base))
        .timeout(Duration::from_secs(180))
        .json(&payload)
        .send()
        .await
        .context("Could not reach the local node. Is it running? Try 'knaix local status'.")?;

    let status = resp.status();
    let body: serde_json::Value = resp.json().await.unwrap_or_default();
    if !status.is_success() {
        let detail = body["message"]
            .as_str()
            .or_else(|| body["error"].as_str())
            .unwrap_or("unknown error");
        return Err(anyhow!("URL ingest failed: HTTP {} - {}", status, detail))
            .coded(Code::for_status(status.as_u16()));
    }

    let chunks = body["chunkCount"].as_u64().unwrap_or(0);
    let label = custom_name
        .or_else(|| body["source"].as_str())
        .unwrap_or(raw_url);
    ctx.info(&format!(
        "  {} {} ingested ({} chunk{}), embedded by {}.",
        "\u{2713}".green(),
        label.white(),
        chunks,
        if chunks == 1 { "" } else { "s" },
        body["embeddingProvider"]
            .as_str()
            .unwrap_or("the node")
            .dimmed()
    ));
    Ok(chunks)
}

async fn upload_url_remote(ctx: &KnaixContext, uuid: &str, raw_url: &str) -> Result<u64> {
    let token = ctx.get_token()?;
    ctx.info(&format!(
        "\n  {} {}",
        "Ingesting".cyan(),
        raw_url.bold().white()
    ));

    let endpoint = format!("{}/api/knowledge/{}/documents", ctx.config.api_url, uuid);
    let resp = ctx
        .client
        .post(&endpoint)
        .header(AUTHORIZATION, format!("Bearer {}", token))
        .timeout(Duration::from_secs(180))
        .json(&serde_json::json!({ "url": raw_url }))
        .send()
        .await
        .context("Networking error during URL upload")?;

    let status = resp.status();
    let data: serde_json::Value = resp.json().await.unwrap_or_default();
    if status.is_success() && data["success"].as_bool().unwrap_or(false) {
        let chunks = data["data"]["chunkCount"].as_u64().unwrap_or(0);
        let label = data["data"]["source"]["name"].as_str().unwrap_or(raw_url);
        ctx.info(&format!(
            "  {} {} ingested ({} chunk{}).",
            "\u{2713}".green(),
            label.white(),
            chunks,
            if chunks == 1 { "" } else { "s" }
        ));
        Ok(chunks)
    } else {
        let err = data["error"]
            .as_str()
            .or_else(|| data["message"].as_str())
            .unwrap_or("Unknown error");
        Err(anyhow!("URL upload failed: HTTP {} - {}", status, err))
            .coded(Code::for_status(status.as_u16()))
    }
}

pub(super) fn report_summary(summary: &UploadSummary) {
    println!(
        "\n{} Ingested {} file(s), {} chunk(s).",
        "✓".green(),
        summary.ingested,
        summary.chunks
    );
    if !summary.skipped.is_empty() {
        println!(
            "  {} {} skipped (run with {} to see which).",
            "-".dimmed(),
            summary.skipped.len(),
            "--dry-run".cyan()
        );
    }
    for (name, err) in &summary.failed {
        println!("  {} {}: {}", "✗".red(), name, err);
    }
    println!();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_and_validates_http_urls() {
        assert!(looks_like_url("https://example.com/docs"));
        assert!(looks_like_url("HTTP://example.com"));
        assert!(!looks_like_url("./docs"));
        assert!(!looks_like_url("-"));

        assert_eq!(
            validate_upload_url("https://example.com/spec.md", false).unwrap(),
            "https://example.com/spec.md"
        );

        let bad = validate_upload_url("http://", false).unwrap_err();
        assert_eq!(crate::exit::code_of(&bad), Code::Usage);

        let bad_scheme = validate_upload_url("file:///etc/passwd", false).unwrap_err();
        assert_eq!(crate::exit::code_of(&bad_scheme), Code::Usage);

        let creds = validate_upload_url("https://alice:secret@example.com/doc", false).unwrap_err();
        assert_eq!(crate::exit::code_of(&creds), Code::Denied);

        assert!(validate_upload_url("https://alice:secret@example.com/doc", true).is_ok());

        // Dry run formatters stay panic-free.
        report_url_dry_run("https://example.com/doc", None);
        report_url_dry_run("https://example.com/doc", Some("spec.md"));
    }

    #[tokio::test]
    async fn uploads_url_to_local_node_with_optional_name_and_error_mapping() {
        let api = crate::testing::fake_api(vec![(
            "POST /api/kb/ingest",
            200,
            serde_json::json!({
                "chunkCount": 7,
                "embeddingProvider": "onnx:arctic-embed-s",
                "source": "spec.md"
            }),
        )])
        .await;

        let ctx = KnaixContext::new("text".to_string());
        let target = Target::Local {
            base: api.url.clone(),
            instance_id: "inst-1".to_string(),
        };
        let chunks = upload_url(
            &ctx,
            &target,
            "https://example.com/spec.md",
            Some("spec.md"),
            false,
        )
        .await
        .unwrap();
        assert_eq!(chunks, 7);

        let post_calls: Vec<_> = api
            .calls()
            .into_iter()
            .filter(|c| c.route == "POST /api/kb/ingest")
            .collect();
        assert_eq!(post_calls.len(), 1);
        assert_eq!(post_calls[0].body["instance_id"], "inst-1");
        assert_eq!(post_calls[0].body["url"], "https://example.com/spec.md");
        assert_eq!(post_calls[0].body["filename"], "spec.md");

        // Error response maps cleanly to the matching exit code.
        let failing = crate::testing::fake_api(vec![(
            "POST /api/kb/ingest",
            403,
            serde_json::json!({ "error": "ssrf_blocked", "message": "private address blocked" }),
        )])
        .await;
        let fail_target = Target::Local {
            base: failing.url.clone(),
            instance_id: "inst-1".to_string(),
        };
        let err = upload_url(&ctx, &fail_target, "http://169.254.169.254", None, false)
            .await
            .unwrap_err();
        assert_eq!(crate::exit::code_of(&err), Code::for_status(403));
        assert!(err.to_string().contains("private address blocked"));
    }

    #[tokio::test]
    async fn uploads_url_to_hosted_node_and_handles_failure() {
        let uuid = "22222222-2222-4222-8222-222222222222";
        let api = crate::testing::fake_api(vec![(
            "POST /api/knowledge/22222222-2222-4222-8222-222222222222/documents",
            200,
            serde_json::json!({
                "success": true,
                "data": { "chunkCount": 4, "source": { "name": "https://example.com/a" } }
            }),
        )])
        .await;

        let mut ctx = KnaixContext::new("text".to_string());
        ctx.config.api_url = api.url.clone();
        ctx.config.token = Some("tok-123".to_string());

        let target = Target::Remote {
            uuid: uuid.to_string(),
        };
        let chunks = upload_url(&ctx, &target, "https://example.com/a", None, false)
            .await
            .unwrap();
        assert_eq!(chunks, 4);
        let post = api
            .calls()
            .into_iter()
            .find(|c| {
                c.route == "POST /api/knowledge/22222222-2222-4222-8222-222222222222/documents"
            })
            .expect("expected POST document ingest call");
        assert_eq!(post.body["url"], "https://example.com/a");
        assert_eq!(post.auth.as_deref(), Some("Bearer tok-123"));

        let failing = crate::testing::fake_api(vec![(
            "POST /api/knowledge/22222222-2222-4222-8222-222222222222/documents",
            400,
            serde_json::json!({ "success": false, "error": "No extractable text" }),
        )])
        .await;
        ctx.config.api_url = failing.url.clone();
        let err = upload_url(&ctx, &target, "https://example.com/empty", None, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("No extractable text"));
    }

    #[test]
    fn plan_to_json_covers_single_file_and_directory_skips() {
        let single = UploadPlan {
            queue: vec![PathBuf::from("/tmp/a.md")],
            summary: UploadSummary::default(),
            single_file: Some("a.md".into()),
        };
        let single_json = plan_to_json(&single, "/tmp/a.md");
        assert_eq!(single_json["wouldIngest"][0], "/tmp/a.md");

        let mut summary = UploadSummary::default();
        summary
            .skipped
            .push(("/tmp/docs/.env".into(), SkipReason::SensitiveFile));
        summary.pruned_dirs.push("node_modules".into());
        let dir_plan = UploadPlan {
            queue: vec![PathBuf::from("/tmp/docs/travel.md")],
            summary,
            single_file: None,
        };
        let dir_json = plan_to_json(&dir_plan, "/tmp/docs");
        assert_eq!(dir_json["wouldIngest"][0], "travel.md");
        assert_eq!(dir_json["skipped"][0]["path"], ".env");
        assert_eq!(dir_json["prunedDirs"][0], "node_modules");
    }
}
