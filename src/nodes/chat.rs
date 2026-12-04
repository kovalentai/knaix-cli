use super::*;

/// The rerank score a passage must beat to be admitted as context.
///
/// Zero, which means the reranker orders the passages and `k` decides how many
/// there are. Measured rather than guessed: the cross-encoder's scores are
/// bimodal, not calibrated. On a real corpus the top passage scores 0.96 or
/// 0.99 when the reranker is confident and 0.03 or 0.004 when it is not, with
/// everything below it at 0.0007 or less.
///
/// Against the node's own default floor that produces the opposite of what a
/// floor is for. A confident reranker admits exactly one passage, so the answer
/// is thin and the model, handed a single passage numbered [1], numbers its own
/// points [1] [2] [3] and cites passages that do not exist -- which leaves the
/// Grounded in block empty. An unconfident one admits nothing, the starvation
/// fallback re-admits on distance, and the answer gets all of them. The system
/// answered better the less sure the reranker was.
///
/// No absolute threshold fixes that, because the scores are not on a scale a
/// threshold can read. Ranking is what a cross-encoder is good for.
pub(super) const MIN_RERANK_SCORE: f64 = 0.0;

/// The retrieval policy the CLI asks a local node for.
///
/// `rerank` is always on. The cross-encoder runs on the node's own compute,
/// behind the same boundary as everything else, so there is nothing to meter
/// and no reason to withhold the largest quality lever the pipeline has. A
/// hosted node is policed by the control plane, which decides rerank by tier.
///
/// It is not free: the reranker is a real model, so it loads once and re-reads
/// every candidate per question. `knaix local up` warms it with the same policy
/// for that reason, so the cost lands at startup rather than under the first
/// question.
pub(super) fn local_policy(retrieval: &Retrieval) -> serde_json::Value {
    let mut policy = serde_json::json!({
        "k": retrieval.k,
        "rerank": true,
        "min_rerank_score": MIN_RERANK_SCORE,
    });
    // Only when scoping, so an ordinary question's body is unchanged and a node
    // that predates document scoping sees exactly what it always did.
    if !retrieval.document_ids.is_empty() {
        policy["document_ids"] = serde_json::json!(retrieval.document_ids);
    }
    policy
}

/// How long an answer the local node is asked for. The difference is only in
/// the system prompt; retrieval and citations are the same at every level.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub enum Verbosity {
    /// One or two sentences, the essential point only.
    Brief,
    /// A direct answer plus the supporting detail worth having.
    #[default]
    Normal,
    /// Everything the context supports, organized.
    Detailed,
}

/// What the CLI calls a normal answer, and the node's own default ceiling.
pub(super) const NODE_OUTPUT_CEILING: u32 = 1024;

/// The most any level asks for, and what `knaix local up` raises the node's
/// ceiling to.
///
/// The node clamps every answer to its configured ceiling, whose default is the
/// same 1024 as a normal answer. Left alone, a detailed answer was clamped
/// straight back to a normal one and the flag did nothing. Raising the ceiling
/// to the largest ask puts the limiting back in the per-question `max_tokens`,
/// where the flag can reach it. A hosted node is configured by the control
/// plane, so this applies only to the node the CLI starts.
pub const MAX_ANSWER_TOKENS: u32 = NODE_OUTPUT_CEILING * 3;

impl Verbosity {
    /// How many output tokens to ask the node for.
    ///
    /// The system prompt asks for a shape and this makes the ask stick. Without
    /// it a detailed answer is silently cut off at the node's default, which is
    /// one of the two reasons answers come back shorter than they were asked to
    /// be; the prompt alone was the other.
    pub(super) fn max_tokens(self) -> u32 {
        match self {
            Verbosity::Brief => NODE_OUTPUT_CEILING / 4,
            Verbosity::Normal => NODE_OUTPUT_CEILING,
            Verbosity::Detailed => MAX_ANSWER_TOKENS,
        }
    }

    /// The wire name the control plane reads. A hosted node is prompted there,
    /// so the level travels rather than the prompt it produces.
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Verbosity::Brief => "brief",
            Verbosity::Normal => "normal",
            Verbosity::Detailed => "detailed",
        }
    }
}

/// The grounding instructions the local node answers under when a command does
/// not supply its own. The direct `/api/query/answer` route applies no default
/// of its own, so without this the model is handed an empty system prompt and
/// tends to return a single terse line. This lives on the CLI because it is the
/// one path that drives the node directly; the hosted path is prompted by the
/// control plane in front of it. The `shape` clause is the only part that moves
/// with verbosity; grounding, citation, and formatting rules are constant.
pub(super) fn answer_system(verbosity: Verbosity) -> String {
    // "Answering questions" was the whole of this, and a model given only that
    // refuses anything that is not a lookup: asked to draw up a quiz from a
    // study guide it had just ingested, it replied that the knowledge base held
    // nothing about administering quizzes, which is true and useless. Grounding
    // is about where the facts come from, not about what may be asked for, so
    // the two are stated separately now.
    // "with their [n] markers" was not explicit enough: against a real model,
    // half of all answers cited by section heading instead -- "[Section 3 --
    // Damage claims]" -- which no bracketed-number parser can resolve, so every
    // passage came back uncited and the Grounded in block silently vanished.
    // Naming the format, forbidding the alternative, and saying what happens to
    // a citation that is neither is what stopped it.
    let grounding = "You are a helpful assistant working from a private knowledge base. \
Base everything you say on the provided context. The passages are numbered [1], [2] and so on; \
cite each claim with that bracketed number and nothing else. Never cite a section heading, a \
document name, or a title: a citation that is not a bracketed number cannot be matched to a \
passage and is dropped, leaving the claim looking unsupported. The request may ask you to do something with that material rather than look \
something up: summarize it, draw questions or exercises from it, outline it, compare parts of \
it. Do what was asked, built only from what the context contains. When the context does not \
hold enough to do it, say so plainly rather than guessing.";
    let shape = match verbosity {
        Verbosity::Brief => "Answer in one or two sentences, the essential point only.",
        Verbosity::Normal => {
            "Lead with a direct answer, then add the supporting detail, conditions, and exceptions the context contains."
        }
        Verbosity::Detailed => {
            "Give a thorough answer: the direct answer, then all the relevant detail, conditions, exceptions, and caveats the context contains, organized clearly."
        }
    };
    let formatting =
        "Keep formatting simple for a terminal: short paragraphs, and at most a single flat \
level of '- ' bullets with no nesting and no indented lines.";
    format!("{grounding} {shape} {formatting}")
}

/// Char budget for the REPL transcript sent as history. Roughly 1500 tokens, so
/// a long session does not grow the request body without bound; the node caps
/// the turn count on its side as well. Whole exchanges are dropped, oldest
/// first, so the model never sees a half a turn.
pub const HISTORY_CHAR_BUDGET: usize = 6000;

pub(super) fn history_chars(history: &[ChatTurn]) -> usize {
    history.iter().map(|t| t.content.len()).sum()
}

/// Drop whole oldest user/assistant pairs until the transcript fits the budget,
/// always keeping at least the most recent exchange so a follow-up still has its
/// immediate context even when a single turn is unusually long.
pub(super) fn trim_history(history: &mut Vec<ChatTurn>, char_budget: usize) {
    while history.len() > 2 && history_chars(history) > char_budget {
        history.drain(0..2);
    }
}

/// Build the body for the local answer route in one place, so the system prompt
/// and history it sends can be checked by a test without a live node.
pub(super) fn build_local_answer_body(
    instance_id: &str,
    message: &str,
    history: &[ChatTurn],
    options: &AnswerOptions,
) -> serde_json::Value {
    serde_json::json!({
        "instance_id": instance_id,
        "query": message,
        "system": answer_system(options.verbosity),
        "history": history,
        "max_tokens": options.verbosity.max_tokens(),
        "policy": local_policy(&options.retrieval),
    })
}

/// Append a finished exchange to a running transcript, then trim the oldest
/// turns so the history stays within `char_budget`.
pub fn record_turn(history: &mut Vec<ChatTurn>, user: &str, assistant: &str, char_budget: usize) {
    history.push(ChatTurn {
        role: "user".to_string(),
        content: user.to_string(),
    });
    history.push(ChatTurn {
        role: "assistant".to_string(),
        content: assistant.to_string(),
    });
    trim_history(history, char_budget);
}

/// How long a wait has to run before the spinner puts a number on it. Under
/// this, a count is noise on an answer that is about to arrive anyway.
pub(super) const WAITED_AFTER: Duration = Duration::from_secs(5);

/// How the elapsed wait reads once it is worth showing.
///
/// Written against a duration rather than the progress state so the thresholds
/// can be tested without a live bar.
pub(super) fn waited_label(elapsed: Duration) -> String {
    if elapsed < WAITED_AFTER {
        return String::new();
    }
    let secs = elapsed.as_secs();
    if secs < 60 {
        format!("{secs}s ")
    } else {
        format!("{}m{:02}s ", secs / 60, secs % 60)
    }
}

/// The spinner both chat paths run behind.
///
/// A long generation used to sit on one unchanging line, which reads the same
/// whether the model is working or the connection has died. Past a few seconds
/// it counts, so the wait is visibly moving. The count leads the message
/// because `wide_msg` claims the rest of the line.
pub(super) fn chat_spinner(ctx: &KnaixContext) -> ProgressBar {
    let pb = ctx.spinner();
    pb.set_style(
        ProgressStyle::default_spinner()
            .tick_chars(
                "\u{280b}\u{2819}\u{2839}\u{2838}\u{283c}\u{2834}\u{2826}\u{2827}\u{2807}\u{280f}",
            )
            // Wide, so a progress line naming several documents is truncated to
            // the terminal rather than wrapping into the answer below it.
            .template("{spinner:.cyan} {waited}{wide_msg}")
            .unwrap()
            .with_key(
                "waited",
                |state: &ProgressState, w: &mut dyn std::fmt::Write| {
                    let _ = write!(w, "{}", waited_label(state.elapsed()));
                },
            ),
    );
    // Replaced with the retrieved sources as soon as the `meta` frame lands.
    pb.set_message("Searching your documents...");
    pb.enable_steady_tick(Duration::from_millis(100));
    pb
}

/// Whether a failed question is worth asking again without its thread.
///
/// A conversation can go away underneath a session: deleted from the dashboard,
/// or opened against a node the caller has since lost. The control plane answers
/// 404 for that, and it answers 404 for a missing node too, so the body has to
/// distinguish them. Retrying blind would cost a second request on every 404;
/// ending the session on a thread the user never mentioned would be worse.
pub(super) fn resend_without_conversation(
    status: u16,
    body: &serde_json::Value,
    sent_one: bool,
) -> bool {
    if status != 404 || !sent_one {
        return false;
    }
    body["error"]
        .as_str()
        .is_some_and(|e| e.to_ascii_lowercase().contains("conversation"))
}

/// Send one message to a node and stream the grounded answer back.
///
/// Talks to the native chat route, where the whole RAG pipeline runs on the
/// node itself: retrieval, rerank and synthesis happen behind the residency
/// boundary and the response carries the passages the answer was grounded in.
pub async fn chat(
    ctx: &KnaixContext,
    target: &Target,
    message: &str,
    echo: Echo,
    history: &[ChatTurn],
    options: &AnswerOptions,
    conversation: Option<&str>,
) -> Result<ChatAnswer> {
    if let Target::Local { base, instance_id } = target {
        // A local node has no control plane to hold a thread, so its context is
        // the history the caller replays.
        let _ = conversation;
        return chat_local(ctx, base, instance_id, message, echo, history, options).await;
    }
    // The control plane holds the thread and replays it into the prompt, so the
    // hosted path sends the conversation id rather than the transcript.
    let _ = history;
    let node_uuid = &target.label();
    let token = ctx.get_token()?;

    let pb = chat_spinner(ctx);

    let url = format!("{}/api/nodes/{}/native-chat", ctx.config.api_url, node_uuid);

    // Timed from before the request leaves, so time-to-first-token covers the
    // whole wait a person actually sits through, not just the node's share.
    let asked_at = std::time::Instant::now();

    // Sent with the question, and dropped once if the control plane no longer
    // knows the thread. See `resend_without_conversation`.
    let mut thread = conversation.map(|s| s.to_string());
    let resp = loop {
        let mut payload = serde_json::json!({
            "message": message,
            "stream": true,
            // The level, not a prompt: a hosted node is prompted by the control
            // plane, which maps this to both a shape and a cap.
            "verbosity": options.verbosity.as_str(),
        });
        if let Some(id) = &thread {
            payload["conversationId"] = serde_json::json!(id);
        }

        let resp = ctx
            .client
            .post(&url)
            .header(AUTHORIZATION, format!("Bearer {}", token))
            // An answer takes as long as the model takes; the client default
            // that protects quick lookups would cut off a long generation
            // mid-stream.
            .timeout(Duration::from_secs(300))
            .json(&payload)
            .send()
            .await
            .inspect_err(|_| pb.finish_and_clear())
            .context("Networking error during chat request")?;

        if resp.status().is_success() {
            break resp;
        }

        let status = resp.status();
        let body: serde_json::Value = resp.json().await.unwrap_or_default();
        if resend_without_conversation(status.as_u16(), &body, thread.is_some()) {
            thread = None;
            continue;
        }

        pb.finish_and_clear();
        let detail = body["error"].as_str().unwrap_or("no detail");
        return Err(anyhow!("Chat failed on node: HTTP {} - {}", status, detail))
            .coded(Code::for_status(status.as_u16()));
    };

    let StreamOutcome {
        text,
        citations,
        model,
        first_token_ms,
        total_ms,
        conversation_id,
        scope,
    } = read_chat_stream(resp, &pb, echo, asked_at).await?;

    if echo.prints() {
        print_citations(&citations);
    }

    Ok(ChatAnswer {
        text,
        citations,
        model,
        first_token_ms,
        total_ms,
        conversation_id,
        scope,
    })
}

/// Ask the local node directly.
///
/// It answers as one JSON body rather than a stream, so there is nothing to
/// print progressively; the spinner covers the wait and the answer arrives
/// whole. No token is sent because there is no one to authorize against -- the
/// node is on loopback and belongs to whoever is running it.
pub(super) async fn chat_local(
    ctx: &KnaixContext,
    base: &str,
    instance_id: &str,
    message: &str,
    echo: Echo,
    history: &[ChatTurn],
    options: &AnswerOptions,
) -> Result<ChatAnswer> {
    let pb = chat_spinner(ctx);

    let body = build_local_answer_body(instance_id, message, history, options);

    // Timed from before the request leaves, so time-to-first-token covers the
    // whole wait a person actually sits through, not just the node's share.
    let asked_at = std::time::Instant::now();
    let resp = ctx
        .client
        .post(format!("{}/api/query/answer/stream", base))
        // First question after a start can include a model server loading its
        // weights, which routinely outlasts the client's default timeout.
        .timeout(Duration::from_secs(300))
        .json(&body)
        .send()
        .await
        .inspect_err(|_| pb.finish_and_clear())
        .context("Could not reach the local node. Is it running? Try 'knaix local status'.")?;

    // A node image built before streaming has no such route. Rather than fail
    // against an older local node, answer through the blocking endpoint it does
    // have: the reserved `local` node upgrades on its own schedule, not the CLI's.
    if matches!(resp.status().as_u16(), 404 | 405) {
        return chat_local_blocking(ctx, base, &body, &pb, echo).await;
    }

    // Any other non-2xx never reaches the event stream: it is a normal JSON body.
    if !resp.status().is_success() {
        pb.finish_and_clear();
        let status = resp.status();
        let body: serde_json::Value = resp.json().await.unwrap_or_default();
        let detail = body["message"]
            .as_str()
            .or_else(|| body["error"].as_str())
            .unwrap_or("no detail");
        return Err(anyhow!(
            "Local node could not answer: HTTP {} - {}",
            status,
            detail
        ))
        .coded(Code::for_status(status.as_u16()));
    }

    let outcome = read_local_answer_stream(resp, &pb, echo, asked_at).await?;

    Ok(ChatAnswer {
        text: outcome.text,
        citations: outcome.citations,
        model: outcome.model,
        first_token_ms: outcome.first_token_ms,
        total_ms: outcome.total_ms,
        conversation_id: None,
        scope: outcome.scope,
    })
}

/// The pre-streaming path: one blocking request that returns the whole answer.
///
/// Kept for a local node whose image predates the streaming route, so a CLI
/// ahead of the node still answers. The request body is identical; only the
/// endpoint and the one-shot parse differ.
pub(super) async fn chat_local_blocking(
    ctx: &KnaixContext,
    base: &str,
    body: &serde_json::Value,
    pb: &ProgressBar,
    echo: Echo,
) -> Result<ChatAnswer> {
    let resp = ctx
        .client
        .post(format!("{}/api/query/answer", base))
        .timeout(Duration::from_secs(300))
        .json(body)
        .send()
        .await
        .inspect_err(|_| pb.finish_and_clear())
        .context("Could not reach the local node. Is it running? Try 'knaix local status'.")?;

    pb.finish_and_clear();

    if !resp.status().is_success() {
        let status = resp.status();
        let body: serde_json::Value = resp.json().await.unwrap_or_default();
        let detail = body["message"]
            .as_str()
            .or_else(|| body["error"].as_str())
            .unwrap_or("no detail");
        return Err(anyhow!(
            "Local node could not answer: HTTP {} - {}",
            status,
            detail
        ))
        .coded(Code::for_status(status.as_u16()));
    }

    let body: serde_json::Value = resp.json().await.unwrap_or_default();
    let text = body["answer"].as_str().unwrap_or_default().to_string();
    let citations = node_citations(&body["citations"], &text);
    let model = body["model"].as_str().map(|s| s.to_string());
    let scope = read_scope(&body);

    // Nothing streamed, so there is no progressive rendering to do; the answer
    // is printed the way this echo mode would have assembled it.
    match echo {
        Echo::Markdown => {
            let mut md = crate::markdown::MarkdownStream::new();
            md.push(&text);
            md.finish();
        }
        Echo::Raw => println!("{} {}", "AI:".cyan().bold(), text),
        Echo::Silent => {}
    }
    if echo.prints() {
        print_citations(&citations);
    }

    Ok(ChatAnswer {
        text,
        citations,
        model,
        // Nothing streamed, so there was no first token to time. Reporting the
        // whole wait here would read as an instant answer that then took
        // seconds to finish, which is the opposite of what happened.
        first_token_ms: None,
        total_ms: None,
        conversation_id: None,
        scope,
    })
}

/// Buffers raw bytes from an SSE stream and yields complete newline-delimited
/// lines as UTF-8, so multi-byte characters split across network chunks are
/// never corrupted by per-chunk `from_utf8_lossy`.
#[derive(Default)]
pub(super) struct SseLineReader {
    buf: Vec<u8>,
}

impl SseLineReader {
    pub(super) fn push(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }

    pub(super) fn next_line(&mut self) -> Option<String> {
        let newline = self.buf.iter().position(|&b| b == b'\n')?;
        let raw = &self.buf[..newline];
        let trimmed = raw.strip_suffix(b"\r").unwrap_or(raw);
        let line = String::from_utf8_lossy(trimmed).into_owned();
        self.buf.drain(..=newline);
        Some(line)
    }
}

/// Consume the local node's SSE answer stream.
///
/// The stream carries a `meta` frame with the citations and model, then a
/// `data:` frame per token, then a terminating `done` (or `error`). Tokens
/// print as they arrive when `print` is set, so a long answer feels responsive;
/// the REPL passes `print` false and accumulates the whole answer to render as
/// markdown. Citations are mapped from the node's shape at the end, and which
/// ones the answer used is read back out of its `[n]` markers, exactly as the
/// non-streamed local path did.
pub(super) async fn read_local_answer_stream(
    resp: reqwest::Response,
    pb: &ProgressBar,
    echo: Echo,
    asked_at: std::time::Instant,
) -> Result<StreamOutcome> {
    let mut stream = resp.bytes_stream();
    let mut lines = SseLineReader::default();
    let mut answer = String::new();
    let mut citations: Vec<Citation> = Vec::new();
    let mut model: Option<String> = None;
    let mut markdown = (echo == Echo::Markdown).then(crate::markdown::MarkdownStream::new);
    let mut scope: Option<(u64, u64)> = None;
    let mut event = String::new();
    let mut first_token = true;
    let mut first_token_ms: Option<u128> = None;
    let mut stream_error: Option<String> = None;

    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("Answer stream ended unexpectedly")?;
        lines.push(&chunk);

        while let Some(line) = lines.next_line() {
            if let Some(name) = line.strip_prefix("event: ") {
                event = name.trim().to_string();
                continue;
            }
            let Some(data) = line.strip_prefix("data: ") else {
                continue;
            };
            let parsed: serde_json::Value = match serde_json::from_str(data) {
                Ok(v) => v,
                Err(_) => continue,
            };

            match event.as_str() {
                "meta" => {
                    // Parsed here rather than at the end so the sources can be
                    // named while the model is still generating; which of them
                    // the answer used is stamped on once it is complete.
                    citations = parse_node_citations(&parsed["citations"]);
                    scope = read_scope(&parsed);
                    model = parsed["model"].as_str().map(|s| s.to_string());
                    pb.set_message(retrieval_progress(&citations));
                }
                "error" => {
                    stream_error = Some(
                        parsed["message"]
                            .as_str()
                            .or_else(|| parsed["error"].as_str())
                            .unwrap_or("unknown error")
                            .to_string(),
                    );
                }
                "done" => {}
                _ => {
                    if let Some(token) = parsed["token"].as_str() {
                        // Clear the spinner only once the first token is in
                        // hand, so the line it occupied is reused.
                        if first_token && echo.prints() {
                            pb.finish_and_clear();
                            // The markdown renderer owns whole lines, so a
                            // prefix on the first one would only misalign the
                            // rest of the answer under it.
                            if echo == Echo::Raw {
                                print!("{} ", "AI:".cyan().bold());
                            }
                        }
                        match &mut markdown {
                            Some(md) => md.push(token),
                            None if echo == Echo::Raw => {
                                print!("{}", token);
                                let _ = std::io::Write::flush(&mut std::io::stdout());
                            }
                            None => {}
                        }
                        if first_token {
                            first_token_ms = Some(asked_at.elapsed().as_millis());
                        }
                        first_token = false;
                        answer.push_str(token);
                    }
                }
            }
            // Each frame carries its whole payload on one `data:` line, so the
            // event ends with it; leaving the name set would misread the next.
            event.clear();
        }
    }

    // Sampled here, where the last token actually landed. Everything below is
    // rendering, and billing that to the model would overstate what it spent.
    let total_ms = (!first_token).then(|| asked_at.elapsed().as_millis());

    pb.finish_and_clear();
    if let Some(md) = &mut markdown {
        md.finish();
    } else if echo == Echo::Raw && !first_token {
        println!();
    }

    if let Some(code) = stream_error {
        return Err(anyhow!("Local node could not answer: {}", code));
    }

    stamp_cited(&mut citations, &answer);
    if echo.prints() {
        print_citations(&citations);
    }
    Ok(StreamOutcome {
        text: answer,
        citations,
        model,
        first_token_ms,
        total_ms,
        conversation_id: None,
        scope,
    })
}

/// How much of a scoped answer's documents reached the model.
///
/// Absent for an ordinary question, and absent from a node that predates
/// document scoping, which is the same thing as far as the reader is concerned:
/// nothing to say about a scope that was never asked for.
pub(super) fn read_scope(value: &serde_json::Value) -> Option<(u64, u64)> {
    let scope = value.get("scope")?;
    Some((
        scope["chunksUsed"].as_u64()?,
        scope["chunksTotal"].as_u64()?,
    ))
}

/// One dim line when a scoped answer saw only part of what it was pointed at.
///
/// Silent when the whole of it fitted. The point of scoping is to stop a
/// confident answer resting on an arbitrary sliver, so an answer that still
/// rests on part of the material has to say which part it is missing, or the
/// same failure returns wearing a different flag.
pub fn print_scope_note(answer: &ChatAnswer) {
    let Some((used, total)) = answer.scope else {
        return;
    };
    if used >= total || total == 0 {
        return;
    }
    println!(
        "{}",
        format!(
            "Grounded in the first {} of {} passages; the rest did not fit.",
            used, total
        )
        .dimmed()
    );
}

/// Consume the server-sent event stream, printing tokens as they land.
///
/// The stream carries three kinds of frame: a `meta` event holding the
/// citations, bare `data:` frames holding one token each, and a terminating
/// `done` (or `error`) event. Tokens are printed as they arrive so a long
/// answer feels responsive; the citations are held back and rendered after.
pub(super) async fn read_chat_stream(
    resp: reqwest::Response,
    pb: &ProgressBar,
    echo: Echo,
    asked_at: std::time::Instant,
) -> Result<StreamOutcome> {
    let mut stream = resp.bytes_stream();
    let mut lines = SseLineReader::default();
    let mut answer = String::new();
    let mut citations: Vec<Citation> = Vec::new();
    let mut model: Option<String> = None;
    let mut markdown = (echo == Echo::Markdown).then(crate::markdown::MarkdownStream::new);
    let mut scope: Option<(u64, u64)> = None;
    // Which citations the answer actually referenced. It arrives at the end, in
    // the `done` frame, rather than on the citations themselves.
    let mut cited_indexes: Vec<u32> = Vec::new();
    let mut conversation_id: Option<String> = None;
    let mut event = String::new();
    let mut first_token = true;
    let mut first_token_ms: Option<u128> = None;
    let mut stream_error: Option<String> = None;

    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("Chat stream ended unexpectedly")?;
        lines.push(&chunk);

        while let Some(line) = lines.next_line() {
            if let Some(name) = line.strip_prefix("event: ") {
                event = name.trim().to_string();
                continue;
            }
            let Some(data) = line.strip_prefix("data: ") else {
                continue;
            };
            let parsed: serde_json::Value = match serde_json::from_str(data) {
                Ok(v) => v,
                Err(_) => continue,
            };

            match event.as_str() {
                "meta" => {
                    citations =
                        serde_json::from_value(parsed["citations"].clone()).unwrap_or_default();
                    model = parsed["model"].as_str().map(|s| s.to_string());
                    // Null when the control plane could not open a thread, so a
                    // failure to persist is not read as a thread called "null".
                    conversation_id = parsed["conversationId"].as_str().map(|s| s.to_string());
                    scope = read_scope(&parsed);
                    // Retrieval is done; the rest of the wait is the model. Say
                    // what it found rather than leaving "Thinking..." up.
                    pb.set_message(retrieval_progress(&citations));
                }
                "error" => {
                    stream_error = Some(
                        parsed["error"]
                            .as_str()
                            .unwrap_or("unknown error")
                            .to_string(),
                    );
                }
                "done" => {
                    cited_indexes = parsed["citedIndexes"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_u64().map(|n| n as u32))
                                .collect()
                        })
                        .unwrap_or_default();
                }
                _ => {
                    if let Some(token) = parsed["token"].as_str() {
                        // Clear the spinner only once the first token is in
                        // hand, so the line it occupied is reused.
                        if first_token && echo.prints() {
                            pb.finish_and_clear();
                            // The markdown renderer owns whole lines, so a
                            // prefix on the first one would only misalign the
                            // rest of the answer under it.
                            if echo == Echo::Raw {
                                print!("{} ", "AI:".cyan().bold());
                            }
                        }
                        match &mut markdown {
                            Some(md) => md.push(token),
                            None if echo == Echo::Raw => {
                                print!("{}", token);
                                let _ = std::io::Write::flush(&mut std::io::stdout());
                            }
                            None => {}
                        }
                        if first_token {
                            first_token_ms = Some(asked_at.elapsed().as_millis());
                        }
                        first_token = false;
                        answer.push_str(token);
                    }
                }
            }
            // Every frame here carries its whole payload on one `data:` line, so
            // the event ends with it. Leaving the name set would make the next
            // token frame read as another `meta`.
            event.clear();
        }
    }

    // Sampled here, where the last token actually landed. Everything below is
    // rendering, and billing that to the model would overstate what it spent.
    let total_ms = (!first_token).then(|| asked_at.elapsed().as_millis());

    pb.finish_and_clear();
    if let Some(md) = &mut markdown {
        md.finish();
    } else if echo == Echo::Raw && !first_token {
        println!();
    }

    if let Some(code) = stream_error {
        return Err(anyhow!("Chat failed on node: {}", code));
    }

    // Retrieval returns candidates; only some end up referenced. Mark the ones
    // the answer actually used, so the CLI shows sources rather than every
    // passage the node happened to consider.
    for citation in citations.iter_mut() {
        let referenced = citation
            .index
            .map(|i| cited_indexes.contains(&i))
            .unwrap_or(false);
        citation.cited = Some(referenced);
    }

    Ok(StreamOutcome {
        text: answer,
        citations,
        model,
        first_token_ms,
        total_ms,
        conversation_id,
        scope,
    })
}

/// True when the deterministic mock wrote the answer.
///
/// The local node reports the mock explicitly or omits the model entirely; a
/// hosted node that omits it is merely not saying, which must not be read as
/// "mock".
pub(super) fn is_mock_answer(target: &Target, model: Option<&str>) -> bool {
    match model {
        Some("mock") => true,
        None => target.is_local(),
        Some(_) => false,
    }
}

/// One dim line under an answer whose wording came from the mock, so a
/// transcript never reads as a model's work. Retrieval and citations are real
/// either way; only the prose is synthetic.
pub fn print_answer_footer(target: &Target, answer: &ChatAnswer) {
    if !is_mock_answer(target, answer.model.as_deref()) {
        return;
    }
    let hint = if target.is_local() {
        "'knaix local setup' connects a model."
    } else {
        "No model is configured on this node."
    };
    println!(
        "{}",
        format!(
            "Mock answer: the wording is synthetic; retrieval and citations are real. {}",
            hint
        )
        .dimmed()
    );
}

/// A wait worth explaining. Under this, the split is noise on an answer that
/// arrived promptly; the same threshold the spinner counts from.
pub(super) const TIMING_SHOWN_AFTER: Duration = WAITED_AFTER;

/// The two halves of a wait worth explaining, or `None` when it is not.
///
/// Separated from the printing so the thresholds, the subtraction and the
/// wording can be tested without capturing stdout.
pub(super) fn timing_line(answer: &ChatAnswer) -> Option<String> {
    let (first, total) = (answer.first_token_ms?, answer.total_ms?);
    if total < TIMING_SHOWN_AFTER.as_millis() {
        return None;
    }
    // Saturating because the two are sampled separately; a total below the
    // first token would otherwise wrap into an enormous generation time.
    Some(format!(
        "{} to the first word, {} writing.",
        format_duration_ms(first),
        format_duration_ms(total.saturating_sub(first))
    ))
}

/// The passage carrying a given `[n]` marker, if the last answer had one.
pub(super) fn find_source(citations: &[Citation], index: u32) -> Option<&Citation> {
    citations.iter().find(|c| c.index == Some(index))
}

/// One dim line splitting a slow answer into finding and writing.
///
/// Both numbers are already measured on every answer and were read only by
/// `knaix bench`. Everything before the first token is retrieval, reranking and
/// prompt assembly; everything after it is the model. Someone whose answers are
/// slow cannot act until they know which half to blame, and the whole point of
/// bringing a model of your own is that both halves are yours to change.
///
/// Silent on a quick answer, and silent when nothing streamed, since there is
/// then no first token to have timed.
pub fn print_answer_timing(answer: &ChatAnswer) {
    if let Some(line) = timing_line(answer) {
        println!("{}", line.dimmed());
    }
}

/// The answer as one JSON object, for scripting. Citations carry their
/// `cited` flag rather than being pre-filtered, so a consumer can choose
/// between "what the answer used" and "what the node considered".
pub fn print_answer_json(answer: &ChatAnswer) -> Result<()> {
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "answer": answer.text,
            "model": answer.model,
            "citations": answer.citations,
            // Measured on every answer; absent when nothing streamed.
            "firstTokenMs": answer.first_token_ms,
            "totalMs": answer.total_ms,
            // Present only for a document-scoped answer.
            "scope": answer.scope.map(|(used, total)| serde_json::json!({
                "chunksUsed": used,
                "chunksTotal": total,
            })),
            // Null for a local node, and for a hosted one that could not open a
            // thread. A script that wants a follow-up answered in context sends
            // this back; there is nothing else to correlate two questions by.
            "conversationId": answer.conversation_id,
        }))?
    );
    Ok(())
}
