//! Direct semantic + reranked search over a node's knowledge base without
//! waiting for LLM synthesis (`knaix search`).

use super::*;

/// Maximum characters shown per passage in default (snippet) mode.
const SNIPPET_CHARS: usize = 280;

#[derive(Debug, Clone)]
pub struct SearchOptions {
    pub retrieval: Retrieval,
    pub min_score: Option<f64>,
    pub rerank: bool,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            retrieval: Retrieval::default(),
            min_score: None,
            rerank: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SearchMatch {
    pub index: usize,
    pub source: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResult {
    pub query: String,
    pub matches: Vec<SearchMatch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reranker: Option<String>,
    pub elapsed_ms: u128,
}

/// Search a local or hosted node's knowledge base directly.
pub async fn search(
    ctx: &KnaixContext,
    target: &Target,
    query: &str,
    options: &SearchOptions,
) -> Result<SearchResult> {
    let query = query.trim();
    if query.is_empty() {
        return Err(anyhow!("Provide a non-empty search query.")).coded(Code::Usage);
    }

    let started = std::time::Instant::now();
    let (mut matches, reranker) = match target {
        Target::Local { base, instance_id } => {
            search_local(ctx, base, instance_id, query, options).await?
        }
        Target::Remote { uuid } => search_remote(ctx, uuid, query, options).await?,
    };

    if let Some(min) = options.min_score {
        matches.retain(|m| m.score.is_some_and(|s| s >= min));
    }
    for (idx, m) in matches.iter_mut().enumerate() {
        m.index = idx + 1;
    }

    Ok(SearchResult {
        query: query.to_string(),
        matches,
        reranker,
        elapsed_ms: started.elapsed().as_millis(),
    })
}

async fn search_remote(
    ctx: &KnaixContext,
    uuid: &str,
    query: &str,
    options: &SearchOptions,
) -> Result<(Vec<SearchMatch>, Option<String>)> {
    let token = ctx.get_token()?;
    let url = format!("{}/api/knowledge/{}/search", ctx.config.api_url, uuid);

    let resp = ctx
        .client
        .post(&url)
        .header(AUTHORIZATION, format!("Bearer {}", token))
        .json(&serde_json::json!({
            "query": query,
            "k": options.retrieval.k,
            "rerank": options.rerank,
        }))
        .send()
        .await
        .context("Could not reach the Kovalent API")
        .coded(Code::Unavailable)?;

    let status = resp.status();
    let body: serde_json::Value = resp.json().await.unwrap_or_default();
    if !status.is_success() {
        let detail = body["error"]
            .as_str()
            .or_else(|| body["message"].as_str())
            .unwrap_or("unknown error");
        return Err(anyhow!("Search failed: HTTP {} - {}", status, detail))
            .coded(Code::for_status(status.as_u16()));
    }

    let data = &body["data"];
    let reranker = data["reranker"].as_str().map(str::to_string);
    let raw_matches = data["matches"].as_array().cloned().unwrap_or_default();

    let mut matches = Vec::with_capacity(raw_matches.len());
    for (idx, item) in raw_matches.iter().enumerate() {
        let meta = &item["metadata"];
        let source = meta["source"]["name"]
            .as_str()
            .or_else(|| meta["source"].as_str())
            .or_else(|| meta["filename"].as_str())
            .or_else(|| meta["name"].as_str())
            .or_else(|| item["source"]["name"].as_str())
            .unwrap_or("unknown source");
        let source = if source == NOTES_FILE {
            "your saved note (/remember)".to_string()
        } else {
            source.to_string()
        };
        let document_id = meta["documentId"]
            .as_str()
            .or_else(|| meta["document_id"].as_str())
            .map(str::to_string);
        if !options.retrieval.document_ids.is_empty()
            && !document_id
                .as_deref()
                .is_some_and(|id| options.retrieval.document_ids.iter().any(|d| d == id))
        {
            continue;
        }
        let score = item["rerankScore"]
            .as_f64()
            .or_else(|| item["rrfScore"].as_f64());
        matches.push(SearchMatch {
            index: idx + 1,
            source,
            content: item["content"].as_str().unwrap_or_default().to_string(),
            score,
            document_id,
        });
    }

    Ok((matches, reranker))
}

/// Retrieve passages from a local node by reading only the initial `meta` SSE
/// frame from `/api/query/answer/stream`, stopping before generation runs.
async fn search_local(
    ctx: &KnaixContext,
    base: &str,
    instance_id: &str,
    query: &str,
    options: &SearchOptions,
) -> Result<(Vec<SearchMatch>, Option<String>)> {
    let mut policy = serde_json::json!({
        "k": options.retrieval.k,
        "rerank": options.rerank,
        "min_rerank_score": 0.0,
    });
    if !options.retrieval.document_ids.is_empty() {
        policy["document_ids"] = serde_json::json!(options.retrieval.document_ids);
    }

    let body = serde_json::json!({
        "instance_id": instance_id,
        "query": query,
        "policy": policy,
        "max_tokens": 1,
    });

    let resp = ctx
        .client
        .post(format!("{}/api/query/answer/stream", base))
        .json(&body)
        .send()
        .await
        .with_context(|| {
            format!(
                "Could not reach the local node at {}. Is it running? Try 'knaix local status'.",
                base
            )
        })
        .coded(Code::Unavailable)?;

    let status = resp.status();
    if !status.is_success() {
        let err_body: serde_json::Value = resp.json().await.unwrap_or_default();
        let detail = err_body["error"]
            .as_str()
            .or_else(|| err_body["message"].as_str())
            .unwrap_or("unknown error");
        return Err(anyhow!("Search failed: HTTP {} - {}", status, detail))
            .coded(Code::for_status(status.as_u16()));
    }

    let mut stream = resp.bytes_stream();
    let mut lines = super::chat::SseLineReader::default();
    let mut event = String::new();

    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("Search stream ended unexpectedly")?;
        lines.push(&chunk);

        while let Some(line) = lines.next_line() {
            if let Some(name) = line.strip_prefix("event: ") {
                event = name.trim().to_string();
                continue;
            }
            let Some(data) = line.strip_prefix("data: ") else {
                continue;
            };
            let Ok(parsed) = serde_json::from_str::<serde_json::Value>(data) else {
                continue;
            };
            if event == "meta" {
                let raw = parsed["citations"].as_array().cloned().unwrap_or_default();
                let matches = raw
                    .iter()
                    .enumerate()
                    .map(|(idx, item)| {
                        let meta = &item["metadata"];
                        let raw_source = meta["source"]["name"]
                            .as_str()
                            .or_else(|| meta["source"].as_str())
                            .or_else(|| meta["filename"].as_str())
                            .or_else(|| item["source"]["name"].as_str())
                            .unwrap_or("unknown source");
                        let source = if raw_source == NOTES_FILE {
                            "your saved note (/remember)".to_string()
                        } else {
                            raw_source.to_string()
                        };
                        let score = item["score"]
                            .as_f64()
                            .or_else(|| meta["rerankScore"].as_f64())
                            .or_else(|| meta["score"].as_f64());
                        let document_id = meta["documentId"]
                            .as_str()
                            .or_else(|| meta["document_id"].as_str())
                            .map(str::to_string);
                        SearchMatch {
                            index: idx + 1,
                            source,
                            content: item["content"].as_str().unwrap_or_default().to_string(),
                            score,
                            document_id,
                        }
                    })
                    .collect();
                // Stop immediately once retrieval lands; drop the stream before
                // waiting for generation tokens.
                return Ok((matches, None));
            }
            if event == "error" {
                let msg = parsed["error"].as_str().unwrap_or("unknown error");
                return Err(anyhow!("Search failed: {msg}"));
            }
        }
    }

    Ok((Vec::new(), None))
}

/// Format a passage as a single compact snippet (UTF-8 safe) unless `full` is set.
pub fn format_snippet(content: &str, full: bool) -> String {
    let trimmed = content.trim();
    if full {
        return trimmed.to_string();
    }
    let collapsed: String = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let taken: String = chars.by_ref().take(SNIPPET_CHARS).collect();
    if chars.next().is_some() {
        format!("{taken}...")
    } else {
        taken
    }
}

/// Render search results in text or JSON format.
pub fn print_search_results(ctx: &KnaixContext, result: &SearchResult, full: bool) -> Result<()> {
    if ctx.output_format == "json" {
        println!("{}", serde_json::to_string_pretty(result)?);
        return Ok(());
    }

    if result.matches.is_empty() {
        println!("{}", "No matching passages found.".dimmed());
        return Ok(());
    }

    println!();
    let mut truncated_source: Option<&str> = None;
    for m in &result.matches {
        let score_tag = m
            .score
            .map(|s| format!(" {}", format!("({s:.3})").dimmed()))
            .unwrap_or_default();
        println!(
            "{} {}{}",
            format!("[{}]", m.index).cyan().bold(),
            m.source.bold(),
            score_tag
        );
        let text = format_snippet(&m.content, full);
        if !full && text.ends_with("...") && truncated_source.is_none() {
            truncated_source = Some(m.source.as_str());
        }
        for line in text.lines() {
            println!("    {}", line);
        }
        println!();
    }

    let noun = if result.matches.len() == 1 {
        "match"
    } else {
        "matches"
    };
    ctx.info(&format!(
        "{}",
        format!(
            "{} {} in {}",
            result.matches.len(),
            noun,
            format_duration_ms(result.elapsed_ms)
        )
        .dimmed()
    ));
    if let Some(src) = truncated_source {
        if src != "your saved note (/remember)" && src != "unknown source" {
            ctx.info(&format!(
                "  {} Pass {} for full passages, or run {} to view the full document.",
                "Tip:".dimmed(),
                "--full".cyan(),
                format!("knaix cat \"{src}\"").cyan()
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::post, Json, Router};

    fn test_ctx(api_url: &str, format: &str) -> KnaixContext {
        KnaixContext {
            config: crate::config::Config {
                token: Some("tok".into()),
                api_url: api_url.to_string(),
                ..crate::config::Config::default()
            },
            client: reqwest::Client::new(),
            output_format: format.to_string(),
            quiet: true,
            verbose: false,
        }
    }

    async fn serve(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        origin
    }

    #[test]
    fn format_snippet_collapses_whitespace_and_truncates_safely() {
        assert_eq!(format_snippet("  hello\n\tworld  ", false), "hello world");
        assert_eq!(format_snippet("line1\nline2", true), "line1\nline2");

        let long = "é".repeat(SNIPPET_CHARS + 10);
        let clipped = format_snippet(&long, false);
        assert!(clipped.ends_with("..."));
        assert_eq!(clipped.chars().count(), SNIPPET_CHARS + 3);
    }

    #[tokio::test]
    async fn empty_query_is_a_usage_error() {
        let ctx = test_ctx("http://127.0.0.1:9", "text");
        let target = Target::Remote { uuid: "n-1".into() };
        let err = search(&ctx, &target, "   ", &SearchOptions::default())
            .await
            .unwrap_err();
        assert_eq!(crate::exit::code_of(&err), Code::Usage);
    }

    #[tokio::test]
    async fn remote_search_parses_matches_applies_min_score_and_doc_scope() {
        let app = Router::new().route(
            "/api/knowledge/n-1/search",
            post(|| async {
                Json(serde_json::json!({
                    "success": true,
                    "data": {
                        "instanceId": "n-1",
                        "reranker": "bge-reranker-v2-m3",
                        "matches": [
                            {
                                "id": "c1",
                                "content": "Refunds are processed within 30 days.",
                                "metadata": { "source": "Policy.md", "documentId": "doc-1" },
                                "rrfScore": 0.03,
                                "rerankScore": 0.92
                            },
                            {
                                "id": "c2",
                                "content": "Low relevance passage.",
                                "metadata": { "source": "Other.md", "documentId": "doc-2" },
                                "rrfScore": 0.01,
                                "rerankScore": 0.15
                            }
                        ]
                    }
                }))
            }),
        );
        let base = serve(app).await;
        let ctx = test_ctx(&base, "json");
        let target = Target::Remote { uuid: "n-1".into() };

        let opts = SearchOptions {
            min_score: Some(0.5),
            ..SearchOptions::default()
        };
        let res = search(&ctx, &target, "refund window", &opts).await.unwrap();
        assert_eq!(res.reranker.as_deref(), Some("bge-reranker-v2-m3"));
        assert_eq!(res.matches.len(), 1);
        assert_eq!(res.matches[0].source, "Policy.md");
        assert_eq!(res.matches[0].score, Some(0.92));
        print_search_results(&ctx, &res, false).unwrap();

        let text_ctx = test_ctx(&base, "text");
        print_search_results(&text_ctx, &res, true).unwrap();
    }

    #[tokio::test]
    async fn local_search_reads_meta_frame_without_waiting_for_generation() {
        let app = Router::new().route(
            "/api/query/answer/stream",
            post(|| async {
                let body = concat!(
                    "event: meta\n",
                    "data: {\"citations\":[{\"index\":1,\"content\":\"Zero-trust mesh overview.\",\"score\":0.88,\"metadata\":{\"source\":\"Architecture.md\",\"documentId\":\"doc-a\"}}]}\n\n",
                    "event: done\n",
                    "data: {}\n\n"
                );
                ([("content-type", "text/event-stream")], body)
            }),
        );
        let base = serve(app).await;
        let ctx = test_ctx(&base, "text");
        let target = Target::Local {
            base,
            instance_id: "inst-1".into(),
        };

        let res = search(&ctx, &target, "mesh", &SearchOptions::default())
            .await
            .unwrap();
        assert_eq!(res.matches.len(), 1);
        assert_eq!(res.matches[0].source, "Architecture.md");
        assert_eq!(res.matches[0].score, Some(0.88));
        assert_eq!(res.matches[0].document_id.as_deref(), Some("doc-a"));
    }

    #[tokio::test]
    async fn search_handles_empty_results_doc_scoping_notes_and_errors() {
        let app = Router::new()
            .route(
                "/api/knowledge/n-ok/search",
                post(|| async {
                    Json(serde_json::json!({
                        "success": true,
                        "data": {
                            "matches": [
                                {
                                    "id": "c1",
                                    "content": "Saved fact",
                                    "metadata": { "source": NOTES_FILE, "document_id": "doc-note" },
                                    "rrfScore": 0.42
                                },
                                {
                                    "id": "c2",
                                    "content": "Other doc",
                                    "metadata": { "filename": "Other.md", "documentId": "doc-other" },
                                    "rrfScore": 0.40
                                }
                            ]
                        }
                    }))
                }),
            )
            .route(
                "/api/knowledge/n-err/search",
                post(|| async {
                    (
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({ "error": "boom" })),
                    )
                }),
            )
            .route(
                "/api/query/answer/stream",
                post(|| async {
                    let body = "event: error\ndata: {\"error\":\"store busy\"}\n\n";
                    ([("content-type", "text/event-stream")], body)
                }),
            );
        let base = serve(app).await;
        let ctx = test_ctx(&base, "text");

        // Doc-scoped remote search keeps only the matching document and renames NOTES_FILE.
        let opts = SearchOptions {
            retrieval: Retrieval {
                k: 5,
                document_ids: vec!["doc-note".into()],
            },
            min_score: None,
            rerank: false,
        };
        let res = search(
            &ctx,
            &Target::Remote {
                uuid: "n-ok".into(),
            },
            "fact",
            &opts,
        )
        .await
        .unwrap();
        assert_eq!(res.matches.len(), 1);
        assert_eq!(res.matches[0].source, "your saved note (/remember)");
        assert_eq!(res.matches[0].score, Some(0.42));

        // Empty results render cleanly in text mode.
        let empty = SearchResult {
            query: "none".into(),
            matches: Vec::new(),
            reranker: None,
            elapsed_ms: 1,
        };
        print_search_results(&ctx, &empty, false).unwrap();

        // Remote HTTP 500 surfaces as an error.
        let err = search(
            &ctx,
            &Target::Remote {
                uuid: "n-err".into(),
            },
            "q",
            &SearchOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("boom"), "{err}");

        // Local SSE `error` event surfaces as an error.
        let err = search(
            &ctx,
            &Target::Local {
                base: base.clone(),
                instance_id: "inst-1".into(),
            },
            "q",
            &opts,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("store busy"), "{err}");

        // Local HTTP 500 surfaces as an error.
        let err_base = serve(Router::new().route(
            "/api/query/answer/stream",
            post(|| async {
                (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    Json(serde_json::json!({ "message": "not ready" })),
                )
            }),
        ))
        .await;
        let err = search(
            &ctx,
            &Target::Local {
                base: err_base,
                instance_id: "inst-1".into(),
            },
            "q",
            &SearchOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("not ready"), "{err}");
    }
}
