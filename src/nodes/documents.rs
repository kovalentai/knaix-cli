use super::*;

/// The documents a local node holds.
pub async fn local_documents(
    ctx: &KnaixContext,
    base: &str,
    instance_id: &str,
) -> Result<Vec<NodeDocument>> {
    let resp = ctx
        .client
        .post(format!("{}/api/kb/documents", base))
        .json(&serde_json::json!({ "instance_id": instance_id }))
        .send()
        .await
        .context("Could not reach the local node. Is it running? Try 'knaix local status'.")?;

    if resp.status() == 404 {
        return Err(anyhow!(
            "This node is too old to list its documents. Update it with {}.",
            crate::brand::cmd("local up --pull")
        ))
        .coded(Code::Precondition);
    }
    if !resp.status().is_success() {
        return Err(anyhow!(
            "Could not list the node's documents: HTTP {}",
            resp.status()
        ))
        .coded(Code::for_status(resp.status().as_u16()));
    }

    let body: serde_json::Value = resp.json().await.unwrap_or_default();
    Ok(serde_json::from_value(body["documents"].clone()).unwrap_or_default())
}

/// Resolve what the user typed against the documents the node holds.
///
/// People name a document by its filename, and rarely the whole of it, so an
/// exact match wins and a unique case-insensitive substring is accepted after
/// it. An ambiguous name is refused with the candidates rather than resolved to
/// whichever happened to be first: grounding an answer in the wrong document
/// and saying nothing is the failure this command exists to avoid.
pub fn resolve_document<'a>(
    documents: &'a [NodeDocument],
    wanted: &str,
) -> Result<&'a NodeDocument> {
    if documents.is_empty() {
        return Err(anyhow!("This node holds no documents yet.")).coded(Code::Precondition);
    }
    if let Some(exact) = documents
        .iter()
        .find(|d| d.label().eq_ignore_ascii_case(wanted) || d.document_id == wanted)
    {
        return Ok(exact);
    }

    let needle = wanted.to_lowercase();
    let matches: Vec<&NodeDocument> = documents
        .iter()
        .filter(|d| d.label().to_lowercase().contains(&needle))
        .collect();

    match matches.as_slice() {
        [one] => Ok(one),
        [] => Err(anyhow!(
            "No document matching '{}'. This node holds: {}",
            wanted,
            documents
                .iter()
                .map(|d| d.label().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ))
        .coded(Code::Usage),
        many => Err(anyhow!(
            "'{}' matches {} documents: {}. Name one of them.",
            wanted,
            many.len(),
            many.iter()
                .map(|d| d.label().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ))
        .coded(Code::Usage),
    }
}

/// Turn the document names a caller typed into ids the node will accept.
///
/// Local only: a hosted node's retrieval is the control plane's to decide, and
/// there is no route there to resolve a name against. Saying so beats resolving
/// names that would then be dropped from the request in silence.
pub async fn scope_to_documents(
    ctx: &KnaixContext,
    target: &Target,
    wanted: &[String],
) -> Result<Vec<String>> {
    let Target::Local { base, instance_id } = target else {
        return Err(anyhow!(
            "--doc applies to a local node; a hosted node's retrieval is set by the control plane."
        ))
        .coded(Code::Usage);
    };

    let documents = local_documents(ctx, base, instance_id).await?;
    let mut ids = Vec::new();
    for name in wanted {
        let doc = resolve_document(&documents, name)?;
        if !ids.contains(&doc.document_id) {
            ids.push(doc.document_id.clone());
        }
    }
    Ok(ids)
}

/// Validate a `--k`, or fall back to the node's own default.
///
/// The node clamps silently, so an out-of-range value would come back as an
/// answer built on a depth nobody asked for. Refusing it here is the difference
/// between a typo the user can see and one they cannot.
pub fn checked_k(requested: Option<u32>) -> Result<u32> {
    match requested {
        None => Ok(DEFAULT_K),
        Some(k) if (1..=MAX_K).contains(&k) => Ok(k),
        Some(k) => Err(anyhow!(
            "--k must be between 1 and {}; {} was asked for",
            MAX_K,
            k
        ))
        .coded(Code::Usage),
    }
}

/// Every document a node holds, in one shape whichever kind answered, so the
/// commands acting on a document are written once.
pub async fn documents_of(ctx: &KnaixContext, target: &Target) -> Result<Vec<Document>> {
    match target {
        Target::Local { base, instance_id } => Ok(local_documents(ctx, base, instance_id)
            .await?
            .iter()
            .map(Document::from)
            .collect()),
        Target::Remote { uuid } => {
            let token = ctx.get_token()?;
            let url = format!("{}/api/knowledge/{}/documents", ctx.config.api_url, uuid);
            let resp = ctx
                .client
                .get(&url)
                .header(AUTHORIZATION, format!("Bearer {}", token))
                .send()
                .await
                .context("Could not reach the Kovalent API")?;
            if !resp.status().is_success() {
                return Err(anyhow!("Could not list documents: HTTP {}", resp.status()))
                    .coded(Code::for_status(resp.status().as_u16()));
            }
            let wrapper: serde_json::Value = resp.json().await.unwrap_or_default();
            Ok(serde_json::from_value(wrapper["data"].clone()).unwrap_or_default())
        }
    }
}

/// Remove one document and everything it was chunked into.
pub async fn delete_document(ctx: &KnaixContext, target: &Target, document_id: &str) -> Result<()> {
    match target {
        Target::Local { base, instance_id } => {
            let resp = ctx
                .client
                .post(format!("{}/api/kb/delete", base))
                .json(&serde_json::json!({
                    "instance_id": instance_id,
                    "document_id": document_id,
                }))
                .send()
                .await
                .context("Could not reach the local node. Is it running?")?;
            if !resp.status().is_success() {
                return Err(anyhow!(
                    "Could not remove the document: HTTP {}",
                    resp.status()
                ))
                .coded(Code::for_status(resp.status().as_u16()));
            }
            Ok(())
        }
        Target::Remote { uuid } => {
            let token = ctx.get_token()?;
            let url = format!(
                "{}/api/knowledge/{}/documents/{}",
                ctx.config.api_url, uuid, document_id
            );
            let resp = ctx
                .client
                .delete(&url)
                .header(AUTHORIZATION, format!("Bearer {}", token))
                .send()
                .await
                .context("Could not reach the Kovalent API")?;
            if !resp.status().is_success() {
                return Err(anyhow!(
                    "Could not remove the document: HTTP {}",
                    resp.status()
                ))
                .coded(Code::for_status(resp.status().as_u16()));
            }
            Ok(())
        }
    }
}

/// The documents a name or id picks out, newest first.
///
/// An id matches one document. A name can match several: re-ingesting an edited
/// file files it under the same name as a new document, so a corpus can hold
/// more than one version of the same filename.
pub fn documents_named<'a>(documents: &'a [Document], wanted: &str) -> Vec<&'a Document> {
    if let Some(exact) = documents.iter().find(|d| d.id == wanted) {
        return vec![exact];
    }
    documents
        .iter()
        .filter(|d| {
            d.source
                .as_ref()
                .and_then(|s| s.name.as_deref())
                .is_some_and(|n| n == wanted)
        })
        .collect()
}

/// What is already filed under `name`, for removing once the new copy lands.
///
/// Ingest first and delete after. Deleting first turned a refused ingest into a
/// lost document: the old copy was gone, the new one never arrived, and the
/// command that was meant to update it had destroyed it.
pub async fn superseded_by(
    ctx: &KnaixContext,
    target: &Target,
    name: &str,
    replace: bool,
) -> Vec<String> {
    if !replace {
        if already_filed(ctx, target, name).await > 0 {
            ctx.info(&format!(
                "  {} {} is already ingested. This adds another copy; {} updates it instead.",
                "Warning:".yellow(),
                name,
                "--replace".cyan()
            ));
        }
        return Vec::new();
    }
    match documents_of(ctx, target).await {
        Ok(documents) => documents_named(&documents, name)
            .into_iter()
            .map(|d| d.id.clone())
            .collect(),
        // Nothing to supersede that we can name; the ingest still goes ahead.
        Err(_) => Vec::new(),
    }
}

/// Delete a single document by ID without printing replacement commentary
/// (used by `watch --prune`).
pub(super) async fn delete_document_by_id(
    ctx: &KnaixContext,
    target: &Target,
    id: &str,
) -> Result<()> {
    delete_document(ctx, target, id).await
}

/// Remove what the new copy replaced, now it is safely in.
///
/// A failure here leaves a duplicate rather than a hole, which is the side to
/// fail on, so it is reported and not raised.
pub async fn remove_superseded(ctx: &KnaixContext, target: &Target, ids: &[String], name: &str) {
    if ids.is_empty() {
        return;
    }
    let mut removed = 0;
    for id in ids {
        if delete_document(ctx, target, id).await.is_ok() {
            removed += 1;
        }
    }
    if removed > 0 {
        ctx.info(&format!(
            "  {} replaced {} already filed under {}",
            "↻".cyan(),
            plural_count(removed, "copy", "copies"),
            name
        ));
    }
    if removed < ids.len() {
        ctx.info(&format!(
            "  {} {} older {} of {} could not be removed and is still there.",
            "Warning:".yellow(),
            ids.len() - removed,
            plural(ids.len() - removed, "copy", "copies"),
            name
        ));
    }
}

/// How many documents are already filed under a name.
pub(super) async fn already_filed(ctx: &KnaixContext, target: &Target, name: &str) -> usize {
    match documents_of(ctx, target).await {
        Ok(documents) => documents_named(&documents, name).len(),
        // Only decides whether to warn, so a failed listing is not worth
        // failing the ingest over.
        Err(_) => 0,
    }
}

/// "1 copy" / "2 copies", where the number is worth showing.
pub(super) fn plural_count(n: usize, one: &'static str, many: &'static str) -> String {
    format!("{} {}", n, if n == 1 { one } else { many })
}

/// One document's text, as the node that holds it reassembles it.
///
/// The node does the reassembly because it owns the chunks, and the rule for
/// consuming their overlap belongs beside the chunking.
pub async fn document_content(
    ctx: &KnaixContext,
    target: &Target,
    document_id: &str,
) -> Result<String> {
    match target {
        Target::Local { base, instance_id } => {
            let resp = ctx
                .client
                .post(format!("{}/api/kb/document", base))
                .json(&serde_json::json!({
                    "instance_id": instance_id,
                    "document_id": document_id,
                }))
                .send()
                .await
                .context("Could not reach the local node. Is it running?")?;
            if resp.status() == 404 {
                return Err(anyhow!(
                    "This node is too old to read a document back. Update it with {}.",
                    crate::brand::cmd("local up --pull")
                ))
                .coded(Code::Precondition);
            }
            if !resp.status().is_success() {
                return Err(anyhow!(
                    "Could not read the document: HTTP {}",
                    resp.status()
                ))
                .coded(Code::for_status(resp.status().as_u16()));
            }
            let body: serde_json::Value = resp.json().await.unwrap_or_default();
            Ok(body["content"].as_str().unwrap_or_default().to_string())
        }
        Target::Remote { uuid } => {
            let token = ctx.get_token()?;
            let url = format!(
                "{}/api/knowledge/{}/documents/{}/content",
                ctx.config.api_url, uuid, document_id
            );
            let resp = ctx
                .client
                .get(&url)
                .header(AUTHORIZATION, format!("Bearer {}", token))
                .send()
                .await
                .context("Could not reach the Kovalent API")?;
            if !resp.status().is_success() {
                return Err(anyhow!(
                    "Could not read the document: HTTP {}",
                    resp.status()
                ))
                .coded(Code::for_status(resp.status().as_u16()));
            }
            let body: serde_json::Value = resp.json().await.unwrap_or_default();
            Ok(body["data"]["content"]
                .as_str()
                .unwrap_or_default()
                .to_string())
        }
    }
}

/// The one document a name picks out, or an error naming the ambiguity.
///
/// Ambiguous for reading where it is not for removing: `rm` was asked for every
/// copy, but printing one of several would guess at which version was wanted.
pub(super) fn one_document<'a>(documents: &'a [Document], wanted: &str) -> Result<&'a Document> {
    let matches = documents_named(documents, wanted);
    match matches.len() {
        0 => Err(anyhow!(
            "No document named {}. {} lists what is there.",
            wanted,
            crate::brand::cmd("ls")
        ))
        .coded(Code::NotFound),
        1 => Ok(matches[0]),
        n => {
            let mut lines = format!("{} copies of {} are filed here:\n", n, wanted);
            for d in &matches {
                lines.push_str(&format!(
                    "  {}  ingested {}\n",
                    d.id,
                    d.created_at.as_deref().unwrap_or("unknown")
                ));
            }
            lines.push_str("Name one by its id, or remove the copies you do not want.");
            Err(anyhow!("{}", lines)).coded(Code::Usage)
        }
    }
}

/// Print a document's text.
pub async fn cat_document(ctx: &KnaixContext, target: &Target, wanted: &str) -> Result<()> {
    let documents = documents_of(ctx, target).await?;
    let doc = one_document(&documents, wanted)?;
    let content = document_content(ctx, target, &doc.id).await?;
    // Raw, not rendered: a file's contents are worth more piped than prettied.
    print!("{}", content);
    if !content.ends_with('\n') {
        println!();
    }
    Ok(())
}

/// Write a document out to a file, or to stdout where none is named.
pub async fn export_document(
    ctx: &KnaixContext,
    target: &Target,
    wanted: &str,
    out: Option<&str>,
) -> Result<()> {
    let documents = documents_of(ctx, target).await?;
    let doc = one_document(&documents, wanted)?;
    let content = document_content(ctx, target, &doc.id).await?;

    let Some(out) = out else {
        print!("{}", content);
        if !content.ends_with('\n') {
            println!();
        }
        return Ok(());
    };

    let path = Path::new(out);
    // The named file is one the user already has, and cannot be got back.
    if path.exists() {
        return Err(anyhow!(
            "{} already exists. Move it, or pass a different --out.",
            path.display()
        ))
        .coded(Code::Denied);
    }
    // Ending on a newline, like `cat` does. Ingest trimmed the document's own,
    // so without this the file written is a byte short of the one ingested and
    // the two commands disagree about the same document.
    let mut content = content;
    if !content.ends_with('\n') {
        content.push('\n');
    }
    std::fs::write(path, &content)
        .with_context(|| format!("Could not write {}", path.display()))?;
    ctx.info(&format!(
        "{} Wrote {} ({} bytes) to {}",
        "✓".green(),
        doc.source
            .as_ref()
            .and_then(|s| s.name.as_deref())
            .unwrap_or(&doc.id),
        content.len(),
        path.display().to_string().bold()
    ));
    Ok(())
}

/// Sanitize a document label into a safe relative filename inside `documents/`.
fn safe_export_filename(raw: &str, seen: &mut std::collections::HashMap<String, usize>) -> String {
    let base: String = raw
        .replace('\\', "/")
        .split('/')
        .filter(|seg| !seg.is_empty() && *seg != "." && *seg != "..")
        .collect::<Vec<_>>()
        .join("_");
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let candidate = if cleaned.is_empty() || cleaned.starts_with('.') {
        format!("document_{cleaned}")
    } else {
        cleaned
    };

    let count = seen.entry(candidate.to_lowercase()).or_insert(0);
    *count += 1;
    if *count == 1 {
        candidate
    } else if let Some((stem, ext)) = candidate.rsplit_once('.') {
        format!("{stem}__{}.{ext}", *count)
    } else {
        format!("{candidate}__{}", *count)
    }
}

/// Export every document on a node (plus a SHA-256 `manifest.json`) to either a
/// directory or a gzipped tar archive (when `out_path` ends with `.tar.gz` or `.tgz`).
pub async fn export_all_documents(
    ctx: &KnaixContext,
    target: &Target,
    out_path: &str,
) -> Result<()> {
    use flate2::{write::GzEncoder, Compression};
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use std::io::Write;
    use std::path::Path;

    let documents = documents_of(ctx, target).await?;
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut entries: Vec<(String, Vec<u8>, serde_json::Value)> =
        Vec::with_capacity(documents.len());

    for doc in &documents {
        let content = document_content(ctx, target, &doc.id).await?;
        let raw_name = doc
            .source
            .as_ref()
            .and_then(|s| s.name.as_deref())
            .unwrap_or(&doc.id);
        let file_name = safe_export_filename(raw_name, &mut seen);
        let rel_path = format!("documents/{file_name}");
        let bytes = content.into_bytes();
        let digest = crate::fs_util::hex_encode(&Sha256::digest(&bytes));
        let meta = serde_json::json!({
            "id": doc.id,
            "name": raw_name,
            "file": rel_path,
            "bytes": bytes.len(),
            "sha256": digest,
            "chunkCount": doc.chunk_count,
            "createdAt": doc.created_at,
        });
        entries.push((rel_path, bytes, meta));
    }

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let manifest = serde_json::json!({
        "schemaVersion": 1,
        "exportedAt": crate::keys::format_utc_rfc3339(now_secs),
        "cliVersion": env!("CARGO_PKG_VERSION"),
        "target": target.label(),
        "documentCount": entries.len(),
        "documents": entries.iter().map(|(_, _, m)| m.clone()).collect::<Vec<_>>(),
    });
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;

    let out = Path::new(out_path);
    let lower = out_path.to_ascii_lowercase();
    let is_archive = lower.ends_with(".tar.gz") || lower.ends_with(".tgz");

    if is_archive {
        if let Some(parent) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("Could not create {}", parent.display()))?;
        }
        let tmp = out.with_extension(format!("export.{}.tmp", std::process::id()));
        let write_result = (|| -> Result<()> {
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let file = opts
                .open(&tmp)
                .with_context(|| format!("Could not create {}", tmp.display()))?;
            let gz = GzEncoder::new(file, Compression::default());
            let mut tar = tar::Builder::new(gz);

            let mut m_hdr = tar::Header::new_gnu();
            m_hdr.set_size(manifest_bytes.len() as u64);
            m_hdr.set_mode(0o600);
            m_hdr.set_mtime(now_secs);
            m_hdr.set_cksum();
            tar.append_data(&mut m_hdr, "manifest.json", manifest_bytes.as_slice())?;

            for (rel_path, bytes, _) in &entries {
                let mut hdr = tar::Header::new_gnu();
                hdr.set_size(bytes.len() as u64);
                hdr.set_mode(0o600);
                hdr.set_mtime(now_secs);
                hdr.set_cksum();
                tar.append_data(&mut hdr, rel_path, bytes.as_slice())?;
            }
            let mut gz = tar.into_inner()?;
            gz.flush()?;
            let file = gz.finish()?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(err) = write_result {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
        std::fs::rename(&tmp, out)
            .with_context(|| format!("Could not move export archive to {}", out.display()))?;
    } else {
        let docs_dir = out.join("documents");
        std::fs::create_dir_all(&docs_dir)
            .with_context(|| format!("Could not create {}", docs_dir.display()))?;
        crate::fs_util::write_private(&out.join("manifest.json"), &manifest_bytes)?;
        for (rel_path, bytes, _) in &entries {
            crate::fs_util::write_private(&out.join(rel_path), bytes)?;
        }
    }

    let total_bytes: usize = entries.iter().map(|(_, b, _)| b.len()).sum();
    if ctx.output_format == "json" {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "exported": entries.len(),
                "bytes": total_bytes,
                "out": out.display().to_string(),
                "archive": is_archive,
                "target": target.label(),
            }))?
        );
    } else {
        ctx.info(&format!(
            "{} Exported {} {} ({} bytes) to {}",
            "✓".green(),
            entries.len(),
            plural(entries.len(), "document", "documents"),
            total_bytes,
            out.display().to_string().bold()
        ));
    }
    Ok(())
}

/// Remove a document from a node's knowledge base, by name or by id.
///
/// Not undoable, so it confirms unless told not to, and states the count first:
/// "remove widget.md" meaning three removals is the surprise worth a line.
pub async fn remove_document(
    ctx: &KnaixContext,
    target: &Target,
    wanted: &str,
    yes: bool,
) -> Result<()> {
    use dialoguer::{theme::ColorfulTheme, Confirm};
    use std::io::IsTerminal;

    let documents = documents_of(ctx, target).await?;
    let matches = documents_named(&documents, wanted);

    if matches.is_empty() {
        return Err(anyhow!(
            "No document named {} on {}. {} lists what is there.",
            wanted,
            target.label(),
            crate::brand::cmd("ls")
        ))
        .coded(Code::NotFound);
    }

    let chunks: u64 = matches.iter().map(|d| d.chunk_count.unwrap_or(0)).sum();
    println!(
        "\n{} {} {} ({} {}) from {}:",
        "Removing".bold(),
        matches.len(),
        plural(matches.len(), "document", "documents"),
        chunks,
        plural(chunks as usize, "chunk", "chunks"),
        target.label().cyan()
    );
    for d in &matches {
        println!(
            "  - {}  {}",
            d.source
                .as_ref()
                .and_then(|s| s.name.as_deref())
                .unwrap_or(&d.id),
            format!("ingested {}", d.created_at.as_deref().unwrap_or("unknown")).dimmed()
        );
    }

    if !yes {
        if !std::io::stdin().is_terminal() {
            return Err(anyhow!(
                "Refusing to remove a document without confirmation. Pass --yes to remove it in a script."
            ))
            .coded(Code::Denied);
        }
        let go = Confirm::with_theme(&ColorfulTheme::default())
            .with_prompt("Remove it? This cannot be undone")
            .default(false)
            .interact()
            .unwrap_or(false);
        if !go {
            println!("{} Nothing removed.", "Info:".blue());
            return Ok(());
        }
    }

    // One failure must not hide the rest, or the corpus ends in a state the
    // command cannot describe.
    let mut removed = 0usize;
    let mut failed: Vec<(String, String)> = Vec::new();
    for d in &matches {
        let name = d
            .source
            .as_ref()
            .and_then(|s| s.name.clone())
            .unwrap_or_else(|| d.id.clone());
        match delete_document(ctx, target, &d.id).await {
            Ok(()) => removed += 1,
            Err(e) => failed.push((name, e.to_string())),
        }
    }

    for (name, why) in &failed {
        println!("  {} {}: {}", "✗".red(), name, why);
    }
    println!(
        "\n{} Removed {} {}.",
        "✓".green(),
        removed,
        plural(removed, "document", "documents")
    );
    if !failed.is_empty() {
        return Err(anyhow!(
            "{} of {} could not be removed.",
            failed.len(),
            matches.len()
        ));
    }
    Ok(())
}
