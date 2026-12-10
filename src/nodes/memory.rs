use super::*;

/// The notes file a `/remember` lands in. One file per node, appended to.
pub(super) const NOTES_FILE: &str = "_knaix_durable_memory.md";

/// Append a fact to the target's notes file under ~/.knaix/memory.
/// Returns the file written, so the caller can say where the note went.
pub async fn save_note(target: &Target, fact: &str) -> Result<PathBuf> {
    let home_dir = home::home_dir().unwrap_or_else(|| Path::new(".").to_path_buf());
    let mem_dir = home_dir
        .join(".knaix")
        .join("memory")
        .join(memory_key(target));
    tokio::fs::create_dir_all(&mem_dir)
        .await
        .context("Failed to create memory directory")?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(&mem_dir, std::fs::Permissions::from_mode(0o700))
            .await
            .ok();
    }

    let file_path = mem_dir.join(NOTES_FILE);
    if !file_path.exists() {
        tokio::fs::write(&file_path, "# Notes saved from the Knaix REPL\n\n").await?;
    }

    let timestamp_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let entry = format!("- [TS {}]: {}\n", timestamp_secs, fact);

    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file_path)
        .await?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o600);
        file.set_permissions(perms).await.ok();
    }

    file.write_all(entry.as_bytes()).await?;
    // Tokio file writes run on a background blocking pool; flush before
    // returning so an immediate metadata().len() + read sees all appended bytes.
    file.flush().await?;
    drop(file);
    Ok(file_path)
}

/// Send the notes file to the node's knowledge base without narrating, so a
/// saved note is retrievable by later questions rather than only sitting on
/// disk. The caller reports the outcome; failing silently would let "saved"
/// mean less than it says.
pub async fn ingest_note(ctx: &KnaixContext, target: &Target, path: &Path) -> Result<()> {
    match target {
        Target::Local { base, instance_id } => {
            let file_size = tokio::fs::metadata(path)
                .await
                .context("Could not read the notes file")?
                .len();
            let file = File::open(path)
                .await
                .context("Could not read the notes file")?;
            let (body, content_length) =
                stream_local_ingest_body(instance_id, NOTES_FILE, file, file_size, None)?;
            let resp = ctx
                .client
                .post(format!("{}/api/kb/ingest", base))
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .header(reqwest::header::CONTENT_LENGTH, content_length)
                .body(body)
                .send()
                .await
                .context("Could not reach the local node")?;
            if resp.status().is_success() {
                Ok(())
            } else {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                let detail = serde_json::from_str::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|v| {
                        v["error"]
                            .as_str()
                            .or_else(|| v["message"].as_str())
                            .map(str::to_string)
                    });
                match detail {
                    Some(msg) if !msg.is_empty() => Err(anyhow!("HTTP {status} - {msg}")),
                    _ => Err(anyhow!("HTTP {status}")),
                }
            }
        }
        Target::Remote { uuid } => {
            upload_single_file_silent(
                ctx.config.clone(),
                uuid.clone(),
                path.to_path_buf(),
                NOTES_FILE.to_string(),
            )
            .await
        }
    }
}

pub async fn upload_single_file_silent(
    config: crate::config::Config,
    node_id: String,
    path: std::path::PathBuf,
    file_name: String,
) -> Result<()> {
    let token = config.token.context("Not logged in")?;
    let file_size = tokio::fs::metadata(&path)
        .await
        .context("Could not read file metadata")?
        .len();

    let file = File::open(&path).await.context("Could not open file")?;
    let raw_stream = FramedRead::new(file, BytesCodec::new());

    let body = reqwest::Body::wrap_stream(raw_stream);
    let part = multipart::Part::stream_with_length(body, file_size)
        .file_name(file_name.clone())
        .mime_str("application/octet-stream")
        .unwrap();

    let form = multipart::Form::new().part("file", part);
    let url = format!("{}/api/knowledge/{}/documents", config.api_url, node_id);
    let client = crate::fs_util::http_client(Duration::from_secs(600))?;

    let resp = client
        .post(&url)
        .header(AUTHORIZATION, format!("Bearer {}", token))
        .multipart(form)
        .send()
        .await?;

    if resp.status().is_success() {
        let data: serde_json::Value = resp.json().await.unwrap_or_default();
        if data["success"].as_bool().unwrap_or(false) {
            Ok(())
        } else {
            Err(anyhow::anyhow!(
                "Upload failed: {}",
                data["error"].as_str().unwrap_or("Unknown")
            ))
        }
    } else {
        Err(anyhow::anyhow!("HTTP {}", resp.status()))
    }
}

/// Directory name a target's memory is filed under.
///
/// Memory has always been local files; the control plane was only ever asked
/// for a name to put on the directory. The local node has a name already.
pub fn memory_key(target: &Target) -> String {
    target.label()
}

/// Where `--file` reads from, given the node's memory directory.
///
/// `join` replaces the directory outright when handed an absolute path, so an
/// unchecked name here reads any file the user can read rather than one of
/// their notes. The listing prints bare file names, and this accepts exactly
/// what that prints.
///
/// Checking the name is not enough on its own. A name that cannot escape can
/// still point somewhere that does: reading follows a symlink, so a link left
/// in the notes directory reads whatever it targets. Both sides are resolved
/// and the file has to still be in the directory afterwards.
pub(super) fn memory_file_path(
    memory_dir: &std::path::Path,
    file_name: &str,
) -> Result<std::path::PathBuf> {
    let checked = crate::stdin_arg::checked_name("--file", file_name)?;
    let path = memory_dir.join(checked);

    // Only when it resolves. A name that does not exist yet is the caller's
    // "no such note" case, reported below with the listing that fixes it.
    if let (Ok(real), Ok(root)) = (path.canonicalize(), memory_dir.canonicalize()) {
        if real.parent() != Some(root.as_path()) {
            return Err(anyhow!(
                "{} leaves the notes directory for node memory. Only files inside it can be read.",
                file_name
            ))
            .coded(Code::Denied);
        }
    }
    Ok(path)
}

pub async fn view_memory(ctx: &KnaixContext, node_id: &str, file: Option<&str>) -> Result<()> {
    let json = ctx.output_format == "json";
    let home_dir = home::home_dir().unwrap_or_else(|| std::path::Path::new(".").to_path_buf());
    let memory_dir = home_dir.join(".knaix").join("memory").join(node_id);

    if !memory_dir.exists() {
        if json {
            let v = serde_json::json!({ "node": node_id, "files": [] });
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            return Ok(());
        }
        println!(
            "{} No notes saved for node {}. In the REPL, {} saves one.",
            "Info:".blue(),
            node_id.bold(),
            "/remember <fact>".cyan()
        );
        return Ok(());
    }

    if let Some(file_name) = file {
        let file_path = memory_file_path(&memory_dir, file_name)?;

        if !file_path.exists() {
            return Err(anyhow!(
                "No file named {} for node {}. Run 'knaix memory' to list them.",
                file_name,
                node_id
            ));
        }

        let contents = tokio::fs::read_to_string(&file_path)
            .await
            .context("Failed to read memory file")?;

        if json {
            let v = serde_json::json!({ "node": node_id, "file": file_name, "contents": contents });
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            return Ok(());
        }

        println!(
            "\n{} Notes for node {} ({})\n",
            "●".magenta(),
            node_id.bold(),
            file_path.display().to_string().dimmed()
        );

        let skin = termimad::MadSkin::default_dark();
        skin.print_text(&contents);

        println!("\n{}", "--- End ---".dimmed());
    } else {
        if !json {
            println!(
                "\n{} Notes for node {} ({})",
                "●".magenta(),
                node_id.bold(),
                memory_dir.display().to_string().dimmed()
            );
            println!("{}\n", "knaix memory --file <filename> reads one.".dimmed());
        }

        let mut entries = tokio::fs::read_dir(&memory_dir).await?;
        let mut files = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            // `symlink_metadata` does not follow the link, so a link out of the
            // directory is not offered as a note. `is_file` would follow it and
            // list whatever it points at as though it were one.
            let is_plain_file = tokio::fs::symlink_metadata(&path)
                .await
                .map(|m| m.file_type().is_file())
                .unwrap_or(false);
            if is_plain_file {
                if let Some(fname) = path.file_name().and_then(|n| n.to_str()) {
                    files.push(fname.to_string());
                }
            }
        }

        if json {
            files.sort();
            let v = serde_json::json!({ "node": node_id, "files": files });
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            return Ok(());
        }
        if files.is_empty() {
            println!("  No files found.");
        } else {
            files.sort();
            for f in files {
                println!("  {} {}", "-".dimmed(), f.cyan());
            }
        }
        println!();
    }

    Ok(())
}
