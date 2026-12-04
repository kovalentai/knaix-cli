use super::*;

/// Map the node's citation shape onto the CLI's.
///
/// The node keeps provenance under `metadata`, where its store put it, and does
/// not mark which passages the answer used -- the control plane derives that
/// from its own stream. Answering directly, the only record of what was used is
/// the answer text, so read the `[n]` markers back out of it. A passage the
/// answer never referenced is context the model saw, not a source it cited, and
/// showing the two alike would overstate what the answer rests on.
pub(super) fn node_citations(raw: &serde_json::Value, answer: &str) -> Vec<Citation> {
    let mut citations = parse_node_citations(raw);
    stamp_cited(&mut citations, answer);
    citations
}

/// The passages the node retrieved, before anything is known about which of
/// them the answer used.
///
/// Split out because the `meta` frame arrives before the first token, so the
/// sources can be named while the model is still generating. `cited` stays
/// false until the answer can settle it.
pub(super) fn parse_node_citations(raw: &serde_json::Value) -> Vec<Citation> {
    raw.as_array()
        .map(|items| {
            items
                .iter()
                .map(|c| Citation {
                    index: c["index"].as_u64().map(|n| n as u32),
                    content: c["content"].as_str().map(|s| s.to_string()),
                    source: serde_json::from_value(c["metadata"]["source"].clone()).ok(),
                    cited: Some(false),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Mark the passages whose `[n]` markers appear in the finished answer.
pub(super) fn stamp_cited(citations: &mut [Citation], answer: &str) {
    let referenced = referenced_indexes(answer);
    for citation in citations.iter_mut() {
        citation.cited = Some(
            citation
                .index
                .map(|i| referenced.contains(&i))
                .unwrap_or(false),
        );
    }
}

/// The citation markers an answer actually used, as in "... [1] ... [3]".
pub(super) fn referenced_indexes(answer: &str) -> Vec<u32> {
    let mut found = Vec::new();
    let bytes: Vec<char> = answer.chars().collect();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == '[' {
            let mut j = i + 1;
            let mut digits = String::new();
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                digits.push(bytes[j]);
                j += 1;
            }
            if !digits.is_empty() && j < bytes.len() && bytes[j] == ']' {
                if let Ok(n) = digits.parse::<u32>() {
                    if !found.contains(&n) {
                        found.push(n);
                    }
                }
                i = j;
            }
        }
        i += 1;
    }
    found
}

/// How a citation names its source in the "Grounded in" list.
///
/// A `/remember` note is stored as a file in the corpus so retrieval can cite
/// it like any document. Shown by its internal filename it means nothing to the
/// reader -- they asked about their README, not a file called
/// `_knaix_durable_memory.md` -- so name it for what it is: their own saved
/// note. The index is left untouched, so the `[n]` the answer refers to still
/// lines up.
pub(super) fn citation_source_name(citation: &Citation) -> String {
    let raw = citation
        .source
        .as_ref()
        .and_then(|s| s.name.clone())
        .unwrap_or_else(|| "unknown source".to_string());
    if raw == NOTES_FILE {
        "your saved note (/remember)".to_string()
    } else {
        raw
    }
}

/// How many source names the progress line lists before summarising the rest.
/// Two fits a narrow terminal; past that the names stop being the useful part.
pub(super) const PROGRESS_SOURCES: usize = 2;

/// The progress line shown once retrieval lands and generation begins.
///
/// Both answer streams send the citations before the first token, so the wait
/// for the model is time we can already say something about. Naming the
/// documents turns it into evidence that retrieval found the right ones.
pub(super) fn retrieval_progress(citations: &[Citation]) -> String {
    if citations.is_empty() {
        // Not a failure: the model is told to say it lacks the answer. Saying so
        // now explains an "I don't have that" that is still seconds away.
        return "No matching passages found; answering without context...".to_string();
    }

    let mut names: Vec<String> = Vec::new();
    for citation in citations {
        let name = citation_source_name(citation);
        if !names.contains(&name) {
            names.push(name);
        }
    }

    let passages = if citations.len() == 1 {
        "1 passage".to_string()
    } else {
        format!("{} passages", citations.len())
    };

    let shown = names
        .iter()
        .take(PROGRESS_SOURCES)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    let rest = names.len().saturating_sub(PROGRESS_SOURCES);
    let sources = if rest > 0 {
        format!("{} and {} more", shown, rest)
    } else {
        shown
    };

    format!("Reading {} from {}...", passages, sources)
}

/// Render the passages an answer was grounded in, so a claim can be checked
/// against the node's own corpus rather than taken on trust.
pub fn print_citations(citations: &[Citation]) {
    let cited: Vec<&Citation> = citations
        .iter()
        .filter(|c| c.cited.unwrap_or(false))
        .collect();
    if cited.is_empty() {
        return;
    }

    println!("\n{}", "Grounded in:".dimmed());
    for citation in cited {
        let index = citation.index.unwrap_or(0);
        let name = citation_source_name(citation);
        let snippet = citation.content.clone().unwrap_or_default();
        let snippet = snippet.split_whitespace().collect::<Vec<_>>().join(" ");
        let snippet: String = if snippet.chars().count() > 160 {
            format!("{}...", snippet.chars().take(160).collect::<String>())
        } else {
            snippet
        };
        println!("  {} {}", format!("[{}]", index).cyan(), name.dimmed());
        println!("      {}", snippet);
    }
    println!();
}

/// Print one retrieved passage whole.
///
/// The node returns the full passage and the citation list shows the first 160
/// characters of it, so the evidence behind a claim was arriving and being
/// thrown away at the point of display. A passage that was retrieved but never
/// cited is worth reading too -- it is what the model saw and did not use --
/// so it is reachable here and labelled rather than hidden.
pub fn print_source(citations: &[Citation], index: u32) {
    let Some(citation) = find_source(citations, index) else {
        let known: Vec<String> = citations
            .iter()
            .filter_map(|c| c.index)
            .map(|i| i.to_string())
            .collect();
        if known.is_empty() {
            println!("{} That answer retrieved no passages.", "Info:".blue());
        } else {
            println!(
                "{} No passage [{}] in the last answer. It retrieved {}.",
                "Error:".red(),
                index,
                known.join(", ")
            );
        }
        return;
    };

    println!(
        "\n{} {}",
        format!("[{}]", index).cyan(),
        citation_source_name(citation).bold()
    );
    if !citation.cited.unwrap_or(false) {
        println!(
            "{}",
            "Retrieved for this question, but the answer did not cite it.".dimmed()
        );
    }
    println!();
    match citation.content.as_deref() {
        Some(content) if !content.trim().is_empty() => println!("{}", content.trim()),
        // The node returns a passage without its text when the store holds only
        // the vector; saying so beats printing a blank.
        _ => println!("{}", "The node returned no text for this passage.".dimmed()),
    }
    println!();
}
