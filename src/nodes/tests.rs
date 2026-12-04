use super::*;

/// Resolving the node to ask, and asking it, against a fake control plane
/// or a fake local node. Every fallback to the picker here has one node, so
/// nothing prompts even when the tests run in a terminal.
mod answering {
    use super::choosing::ctx;
    use super::*;
    use crate::exit::code_of;
    use crate::testing::fake_api;
    use serde_json::{json, Value};

    const INSTANCES: &str = "GET /api/instances";
    const CHAT: &str = "POST /api/nodes/u-1/native-chat";
    const STREAM: &str = "POST /api/query/answer/stream";
    const BLOCKING: &str = "POST /api/query/answer";

    fn list(nodes: Value) -> (&'static str, u16, Value) {
        (INSTANCES, 200, json!({ "data": nodes }))
    }

    #[tokio::test]
    async fn a_named_node_is_found_by_name_instance_id_or_uuid() {
        let api = fake_api(vec![list(json!([
            {"id": "u-1", "name": "alpha", "state": "running", "instanceId": "i-1"},
            {"id": "u-2", "name": "beta", "state": "stopped"},
        ]))])
        .await;
        let signed_in = ctx(&api.url, Some("sess"), None);
        for (wanted, uuid) in [("beta", "u-2"), ("u-2", "u-2"), ("i-1", "u-1")] {
            let id = resolve_node_id(&signed_in, Some(wanted.into()))
                .await
                .unwrap();
            assert_eq!(id.as_deref(), Some(uuid), "{wanted}");
        }
        let err = resolve_node_id(&signed_in, Some("zeta".into()))
            .await
            .unwrap_err();
        assert_eq!(code_of(&err), Code::NotFound);
        assert_eq!(
            err.to_string(),
            "No node matches 'zeta'. Run 'knaix list' to see your nodes."
        );

        let err = resolve_node_id(&ctx(&api.url, None, Some("alpha")), None)
            .await
            .unwrap_err();
        assert_eq!(code_of(&err), Code::Auth, "no session to resolve against");
    }

    #[tokio::test]
    async fn the_default_is_asked_while_it_runs_and_otherwise_a_node_is_chosen() {
        let both = fake_api(vec![list(json!([
            {"id": "u-1", "name": "alpha", "state": "running"},
            {"id": "u-2", "name": "beta", "state": "stopped"},
        ]))])
        .await;
        let running = resolve_node_id(&ctx(&both.url, Some("sess"), Some("alpha")), None).await;
        assert_eq!(running.unwrap().as_deref(), Some("u-1"));

        let one = fake_api(vec![list(
            json!([{"id": "u-2", "name": "beta", "state": "stopped"}]),
        )])
        .await;
        for default in ["beta", "gone"] {
            let id = resolve_node_id(&ctx(&one.url, Some("sess"), Some(default)), None).await;
            assert_eq!(
                id.unwrap().as_deref(),
                Some("u-2"),
                "{default}: the one there is"
            );
        }
        assert_eq!(
            one.calls().len(),
            4,
            "the default checked, then the choice listed"
        );

        let down = fake_api(vec![(INSTANCES, 503, json!({}))]).await;
        let err = resolve_node_id(&ctx(&down.url, Some("sess"), Some("alpha")), None)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Failed to fetch node list (HTTP 503"),
            "{err}"
        );
    }

    /// An event stream: each frame on its own lines, ended by a blank one.
    fn sse(frames: &[(&str, Value)]) -> Value {
        let mut body = String::new();
        for (event, data) in frames {
            if !event.is_empty() {
                body.push_str(&format!("event: {event}\n"));
            }
            body.push_str(&format!("data: {data}\n\n"));
        }
        Value::String(body)
    }

    fn brief() -> AnswerOptions {
        AnswerOptions {
            verbosity: Verbosity::Brief,
            ..AnswerOptions::default()
        }
    }

    fn hosted_answer() -> Value {
        let mut body = sse(&[
                ("meta", json!({
                    "citations": [
                        {"index": 1, "content": "Receipts are due within 30 days.", "source": {"name": "policy.md"}},
                        {"index": 2, "content": "Cabin class is economy.", "source": {"name": "travel.md"}},
                    ],
                    "model": "gpt-x",
                    "conversationId": "c-9",
                    "scope": {"chunksUsed": 3, "chunksTotal": 10},
                })),
                ("", json!({"token": "Within "})),
            ])
            .as_str()
            .unwrap()
            .to_string();
        // Lines a stream may carry that are not frames: a comment and junk.
        body.push_str(": keep-alive\ndata: not json\n\n");
        body.push_str("data: {\"token\":\"30 days [1].\"}\r\n\r\n");
        body.push_str("event: done\ndata: {\"citedIndexes\":[1]}\n\n");
        Value::String(body)
    }

    #[tokio::test]
    async fn a_hosted_answer_streams_with_the_passages_it_cited_marked() {
        let api = fake_api(vec![(CHAT, 200, hosted_answer())]).await;
        let signed_in = ctx(&api.url, Some("sess"), None);
        let node = Target::Remote { uuid: "u-1".into() };

        for echo in [Echo::Silent, Echo::Raw, Echo::Markdown] {
            let answer = chat(
                &signed_in,
                &node,
                "when are receipts due?",
                echo,
                &[],
                &brief(),
                None,
            )
            .await
            .unwrap();
            assert_eq!(answer.text, "Within 30 days [1].", "{echo:?}");
            let cited: Vec<_> = answer.citations.iter().map(|c| c.cited).collect();
            assert_eq!(cited, [Some(true), Some(false)]);
            assert_eq!(answer.model.as_deref(), Some("gpt-x"));
            assert_eq!(answer.conversation_id.as_deref(), Some("c-9"));
            assert_eq!(answer.scope, Some((3, 10)));
            assert!(answer.first_token_ms.is_some() && answer.total_ms.is_some());
        }
        let asked = &api.calls()[0];
        assert_eq!(asked.auth.as_deref(), Some("Bearer sess"));
        assert_eq!(
            asked.body,
            json!({"message": "when are receipts due?", "stream": true, "verbosity": "brief"})
        );
    }

    #[tokio::test]
    async fn a_follow_up_whose_thread_is_gone_is_asked_again_without_it() {
        let gone = json!({"error": "Conversation not found"});
        let api = fake_api(vec![(CHAT, 404, gone)]).await;
        let signed_in = ctx(&api.url, Some("sess"), None);
        let node = Target::Remote { uuid: "u-1".into() };

        let err = chat(
            &signed_in,
            &node,
            "and then?",
            Echo::Silent,
            &[],
            &brief(),
            Some("c-1"),
        )
        .await
        .unwrap_err();

        assert_eq!(code_of(&err), Code::NotFound);
        assert_eq!(
            err.to_string(),
            "Chat failed on node: HTTP 404 Not Found - Conversation not found"
        );
        let calls = api.calls();
        assert_eq!(calls.len(), 2, "asked once more, without the thread");
        assert_eq!(calls[0].body["conversationId"], "c-1");
        assert_eq!(calls[1].body.get("conversationId"), None);

        // A 404 about the node, not the thread, is not asked again.
        let missing = fake_api(vec![(CHAT, 404, json!({"error": "Node not found"}))]).await;
        let err = chat(
            &ctx(&missing.url, Some("sess"), None),
            &node,
            "q",
            Echo::Silent,
            &[],
            &brief(),
            Some("c-1"),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().ends_with("Node not found"), "{err}");
        assert_eq!(missing.calls().len(), 1);
    }

    #[tokio::test]
    async fn a_hosted_refusal_error_frame_or_lost_connection_is_an_error() {
        let ask = |api: String| async move {
            let node = Target::Remote { uuid: "u-1".into() };
            let options = brief();
            let signed_in = ctx(&api, Some("sess"), None);
            chat(&signed_in, &node, "q", Echo::Raw, &[], &options, None).await
        };

        let refused = fake_api(vec![(CHAT, 403, json!({"error": "no access"}))]).await;
        let err = ask(refused.url.clone()).await.unwrap_err();
        assert_eq!(code_of(&err), Code::Auth);
        assert_eq!(
            err.to_string(),
            "Chat failed on node: HTTP 403 Forbidden - no access"
        );

        let unsaid = fake_api(vec![(CHAT, 500, Value::Null)]).await;
        let err = ask(unsaid.url.clone()).await.unwrap_err();
        assert!(err.to_string().ends_with("- no detail"), "{err}");

        let failed = sse(&[
            ("", json!({"token": "Par"})),
            ("error", json!({"error": "model overloaded"})),
        ]);
        let broken = fake_api(vec![(CHAT, 200, failed)]).await;
        let err = ask(broken.url.clone()).await.unwrap_err();
        assert_eq!(err.to_string(), "Chat failed on node: model overloaded");

        let err = ask("http://127.0.0.1:9".into()).await.unwrap_err();
        assert_eq!(err.to_string(), "Networking error during chat request");
        let err = chat(
            &ctx("http://127.0.0.1:9", None, None),
            &Target::Remote { uuid: "u-1".into() },
            "q",
            Echo::Raw,
            &[],
            &brief(),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(code_of(&err), Code::Auth);
    }

    fn local(base: &str) -> Target {
        Target::Local {
            base: base.into(),
            instance_id: "inst-1".into(),
        }
    }

    fn local_answer() -> Value {
        sse(&[
            (
                "meta",
                json!({
                    "citations": [
                        {"index": 1, "content": "Pets are welcome.", "metadata": {"source": {"name": "house.md"}}},
                        {"index": 2, "content": "Checkout is at 11.", "metadata": {"source": {"name": "house.md"}}},
                    ],
                    "model": "mock",
                }),
            ),
            ("", json!({"token": "Checkout is at 11 "})),
            ("", json!({"token": "[2]."})),
            ("done", json!({})),
        ])
    }

    #[tokio::test]
    async fn a_local_answer_is_cited_by_the_markers_in_it() {
        let node = fake_api(vec![(STREAM, 200, local_answer())]).await;
        let history = [ChatTurn {
            role: "user".into(),
            content: "hi".into(),
        }];

        for echo in [Echo::Silent, Echo::Raw, Echo::Markdown] {
            let answer = chat(
                &ctx("http://unused", None, None),
                &local(&node.url),
                "when is checkout?",
                echo,
                &history,
                &brief(),
                Some("ignored"),
            )
            .await
            .unwrap();
            assert_eq!(answer.text, "Checkout is at 11 [2].");
            let cited: Vec<_> = answer.citations.iter().map(|c| c.cited).collect();
            assert_eq!(
                cited,
                [Some(false), Some(true)],
                "only [2] is in the answer"
            );
            assert_eq!(answer.model.as_deref(), Some("mock"));
            assert_eq!(answer.conversation_id, None, "a local node keeps no thread");
            assert!(answer.first_token_ms.is_some());
        }
        let asked = &node.calls()[0];
        assert_eq!(asked.auth, None, "nobody to authorize against");
        assert_eq!(asked.body["instance_id"], "inst-1");
        assert_eq!(asked.body["query"], "when is checkout?");
        assert_eq!(asked.body["history"][0]["content"], "hi");
    }

    #[tokio::test]
    async fn an_older_local_node_answers_in_one_piece() {
        let whole = json!({
            "answer": "Pets are welcome [1].",
            "citations": [{"index": 1, "content": "Pets are welcome.", "metadata": {"source": {"name": "house.md"}}}],
            "model": "llama3",
            "scope": {"chunksUsed": 2, "chunksTotal": 2},
        });
        let node = fake_api(vec![(STREAM, 404, Value::Null), (BLOCKING, 200, whole)]).await;

        for echo in [Echo::Silent, Echo::Raw, Echo::Markdown] {
            let answer = chat(
                &ctx("http://unused", None, None),
                &local(&node.url),
                "pets?",
                echo,
                &[],
                &brief(),
                None,
            )
            .await
            .unwrap();
            assert_eq!(answer.text, "Pets are welcome [1].");
            assert_eq!(answer.citations[0].cited, Some(true));
            assert_eq!(
                (answer.first_token_ms, answer.total_ms),
                (None, None),
                "nothing streamed to time"
            );
            assert_eq!(answer.scope, Some((2, 2)));
        }
        let calls = node.calls();
        assert_eq!(calls[1].route, BLOCKING);
        assert_eq!(
            calls[1].body, calls[0].body,
            "the same question, by the older route"
        );
    }

    #[tokio::test]
    async fn a_local_node_that_refuses_fails_mid_answer_or_is_down_says_so() {
        let ask = |base: String| async move {
            chat(
                &ctx("http://unused", None, None),
                &local(&base),
                "q",
                Echo::Raw,
                &[],
                &brief(),
                None,
            )
            .await
        };

        let busy = fake_api(vec![(STREAM, 503, json!({"message": "store is opening"}))]).await;
        let err = ask(busy.url.clone()).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "Local node could not answer: HTTP 503 Service Unavailable - store is opening"
        );

        let old_and_busy = fake_api(vec![
            (STREAM, 405, Value::Null),
            (BLOCKING, 500, json!({"error": "no model"})),
        ])
        .await;
        let err = ask(old_and_busy.url.clone()).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "Local node could not answer: HTTP 500 Internal Server Error - no model"
        );

        let failed = sse(&[("error", json!({"message": "generation failed"}))]);
        let broken = fake_api(vec![(STREAM, 200, failed)]).await;
        let err = ask(broken.url.clone()).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "Local node could not answer: generation failed"
        );

        let err = ask("http://127.0.0.1:9".into()).await.unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Could not reach the local node."),
            "{err}"
        );
    }
}

/// Choosing the node to ask, against a fake control plane.
mod choosing {
    use super::*;
    use crate::ask::scripted::{script, Answer::*};
    use crate::config::Config;
    use crate::testing::fake_api;
    use serde_json::json;

    const INSTANCES: &str = "GET /api/instances";

    pub(super) fn ctx(api: &str, token: Option<&str>, default: Option<&str>) -> KnaixContext {
        KnaixContext {
            config: Config {
                token: token.map(String::from),
                api_url: api.into(),
                default_node_id: default.map(String::from),
                ..Config::default()
            },
            client: reqwest::Client::new(),
            output_format: "text".into(),
            quiet: true,
        }
    }

    fn two() -> serde_json::Value {
        json!({"data": [
            {"id": "u-1", "name": "alpha", "state": "running"},
            {"id": "u-2", "name": "beta", "state": "stopped"},
        ]})
    }

    #[tokio::test]
    async fn one_node_is_chosen_for_you_and_none_is_nothing_to_choose() {
        let one = fake_api(vec![(
            INSTANCES,
            200,
            json!({"data": [{"id": "u-1", "name": "alpha", "state": "running"}]}),
        )])
        .await;
        let picked = select_node(&ctx(&one.url, Some("sess"), None), &script(vec![]), true).await;
        assert_eq!(picked.unwrap().as_deref(), Some("u-1"));
        assert_eq!(one.calls()[0].auth.as_deref(), Some("Bearer sess"));

        let none = fake_api(vec![(INSTANCES, 200, json!({"data": []}))]).await;
        let picked = select_node(&ctx(&none.url, Some("sess"), None), &script(vec![]), true).await;
        assert_eq!(picked.unwrap(), None);
    }

    #[tokio::test]
    async fn of_several_the_one_picked_is_asked_and_backing_out_asks_nothing() {
        let api = fake_api(vec![(INSTANCES, 200, two())]).await;
        let signed_in = ctx(&api.url, Some("sess"), None);

        let ask = script(vec![Pick(Some(1))]);
        assert_eq!(
            select_node(&signed_in, &ask, true)
                .await
                .unwrap()
                .as_deref(),
            Some("u-2")
        );
        {
            let asked = &ask.asked.borrow()[0];
            assert_eq!(asked.prompt, "Select a node");
            assert!(asked.fuzzy);
            assert_eq!(asked.default, 0);
            assert!(
                asked.items[0].starts_with("alpha (") && asked.items[0].contains("running"),
                "{:?}",
                asked.items
            );
            assert!(
                asked.items[1].starts_with("beta (") && asked.items[1].contains("stopped"),
                "{:?}",
                asked.items
            );
        }

        let ask = script(vec![Pick(None)]);
        assert_eq!(select_node(&signed_in, &ask, true).await.unwrap(), None);

        let err = select_node(&signed_in, &script(vec![]), false)
            .await
            .unwrap_err();
        assert_eq!(crate::exit::code_of(&err), Code::Usage);
        assert!(
            err.to_string().contains("you have 2 (alpha, beta)"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_node_without_a_uuid_is_an_error_not_a_silent_nothing() {
        let one = fake_api(vec![(
            INSTANCES,
            200,
            json!({"data": [{"name": "old", "state": "running"}]}),
        )])
        .await;
        let err = select_node(&ctx(&one.url, Some("sess"), None), &script(vec![]), true)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("Node old has no instance UUID"),
            "{err}"
        );

        let api = fake_api(vec![(INSTANCES, 200, json!({"data": [{"name": "old", "state": "running"}, {"id": "u-2", "name": "beta", "state": "running"}]}))]).await;
        let err = select_node(
            &ctx(&api.url, Some("sess"), None),
            &script(vec![Pick(Some(0))]),
            true,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("Node old has no instance UUID"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn the_list_failing_or_unreadable_or_no_session_is_an_error() {
        let down = fake_api(vec![(INSTANCES, 503, json!({}))]).await;
        let err = select_node(&ctx(&down.url, Some("sess"), None), &script(vec![]), true)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Failed to fetch node list (HTTP 503"),
            "{err}"
        );

        let odd = fake_api(vec![(INSTANCES, 200, json!({"data": "nodes"}))]).await;
        let err = select_node(&ctx(&odd.url, Some("sess"), None), &script(vec![]), true)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "Failed to parse node list from API");

        let err = select_node(&ctx(&odd.url, None, None), &script(vec![]), true)
            .await
            .unwrap_err();
        assert_eq!(crate::exit::code_of(&err), Code::Auth);
        assert_eq!(odd.calls().len(), 1, "no session, nothing asked");
    }
}

#[test]
fn file_sizes_read_in_the_largest_unit_they_fill() {
    assert_eq!(format_file_size(1023), "1023 B");
    assert_eq!(format_file_size(1024), "1.0 KB");
    assert_eq!(format_file_size(1_572_864), "1.5 MB");
    assert_eq!(format_file_size(1_073_741_824), "1.0 GB");
}

/// Four or five digits of milliseconds is a number the reader has to divide
/// before they can react to it, which is the opposite of what a timing
/// readout is for.
#[test]
fn long_durations_are_read_in_seconds() {
    assert_eq!(format_duration_ms(0), "0 ms");
    assert_eq!(format_duration_ms(737), "737 ms");
    assert_eq!(format_duration_ms(999), "999 ms");
    assert_eq!(format_duration_ms(1000), "1.0 s");
    assert_eq!(format_duration_ms(13796), "13.8 s");
}

/// `local:` is the node's own bookkeeping. It is not something the user
/// chose, and it is not in the name they would type at Ollama.
#[test]
fn the_nodes_model_prefix_is_not_shown_to_the_user() {
    assert_eq!(display_model("local:gemma4:latest"), "gemma4:latest");
    // A hosted model name is left exactly as the node reported it.
    assert_eq!(display_model("claude-sonnet-4"), "claude-sonnet-4");
    // Only a leading prefix, so a model that merely contains the word is
    // untouched.
    assert_eq!(display_model("acme/local:v2"), "acme/local:v2");
}

#[test]
fn the_local_answer_body_carries_the_system_prompt_and_history() {
    // The route applies no default system prompt, so an empty one is what
    // makes the model answer in a single terse line. The body must always
    // carry grounding instructions and the turns so far.
    let history = vec![
        ChatTurn {
            role: "user".into(),
            content: "when are receipts due?".into(),
        },
        ChatTurn {
            role: "assistant".into(),
            content: "Within 30 days [1].".into(),
        },
    ];
    let body = build_local_answer_body(
        "abc",
        "and cabin class?",
        &history,
        &AnswerOptions::default(),
    );
    assert_eq!(body["instance_id"], "abc");
    assert_eq!(body["query"], "and cabin class?");
    let system = body["system"].as_str().unwrap();
    assert!(!system.is_empty(), "system prompt must not be empty");
    assert!(
        system.contains("cite"),
        "the prompt should ask the model to cite: {system}"
    );
    assert_eq!(body["history"].as_array().unwrap().len(), 2);
    assert_eq!(body["history"][0]["role"], "user");
    assert_eq!(body["history"][1]["content"], "Within 30 days [1].");
}

fn citation_named(name: &str) -> Citation {
    Citation {
        source: Some(DocumentSource {
            r#type: None,
            name: Some(name.to_string()),
        }),
        ..Default::default()
    }
}

#[test]
fn a_remember_note_is_named_as_the_readers_own_note() {
    // Shown by its internal filename, a saved note reads as noise the user
    // never uploaded; it should be named for what it is instead.
    let note = citation_named(NOTES_FILE);
    assert_eq!(citation_source_name(&note), "your saved note (/remember)");
}

#[test]
fn an_uploaded_documents_name_is_left_alone() {
    let doc = citation_named("README.md");
    assert_eq!(citation_source_name(&doc), "README.md");
}

#[test]
fn a_sourceless_citation_falls_back_to_a_label() {
    assert_eq!(citation_source_name(&Citation::default()), "unknown source");
}

/// The leading text two prompts agree on, byte for byte.
fn common_prefix(a: &str, b: &str) -> String {
    a.chars()
        .zip(b.chars())
        .take_while(|(x, y)| x == y)
        .map(|(x, _)| x)
        .collect()
}

#[test]
fn verbosity_changes_the_prompt_but_never_the_grounding_rules() {
    let brief = answer_system(Verbosity::Brief);
    let normal = answer_system(Verbosity::Normal);
    let detailed = answer_system(Verbosity::Detailed);
    // The three differ in the length instruction.
    assert!(brief.contains("one or two sentences"));
    assert!(detailed.contains("thorough"));
    assert_ne!(brief, normal);
    assert_ne!(normal, detailed);
    // But every level still grounds and cites. Asserted on the shared
    // prefix rather than on a chosen phrase: the wording of the grounding
    // clause is allowed to change, its being identical across the three is
    // what this protects. A phrase match broke on the first rewording and
    // said nothing about the invariant.
    let shared = common_prefix(&common_prefix(&brief, &normal), &detailed);
    // On the word rather than the marker format: the format is a detail the
    // prompt is allowed to reword, and pinning it here is what broke when it
    // was reworded to stop a real model citing section headings instead.
    assert!(
        shared.contains("cite"),
        "every level must ask for citations: {shared}"
    );
    assert!(
        shared.contains("context"),
        "every level must ground in the context: {shared}"
    );
}

#[test]
fn record_turn_drops_whole_oldest_pairs_to_fit_the_budget() {
    let mut history = Vec::new();
    // Each turn is 10 chars of content; a 45-char budget holds two pairs
    // (four turns, 40 chars) but not three.
    for i in 0..10 {
        record_turn(
            &mut history,
            &format!("qqqqq{i:04}"),
            &format!("aaaaa{i:04}"),
            45,
        );
    }
    assert!(history_chars(&history) <= 45, "stays within budget");
    assert_eq!(history.len(), 4, "two whole pairs kept");
    assert_eq!(history[0].role, "user", "a pair opens on a user turn");
    assert_eq!(history.last().unwrap().content, "aaaaa0009", "recent kept");
}

#[test]
fn record_turn_keeps_the_last_exchange_even_when_it_exceeds_the_budget() {
    // A single very long turn must not trim itself to nothing, or a
    // follow-up loses the context it was actually about.
    let mut history = Vec::new();
    record_turn(&mut history, &"x".repeat(500), &"y".repeat(500), 10);
    assert_eq!(history.len(), 2, "the most recent pair is always kept");
}

#[test]
fn citation_markers_are_read_out_of_the_answer() {
    // Answering the node directly, the text is the only record of which
    // passages were actually used.
    assert_eq!(referenced_indexes("Grounded in [1] and [3]."), vec![1, 3]);
    assert_eq!(referenced_indexes("no markers here"), Vec::<u32>::new());
    // Repeats collapse; a passage cited twice is still one source.
    assert_eq!(referenced_indexes("[2] then [2] again"), vec![2]);
    // Not a marker.
    assert_eq!(referenced_indexes("[abc] [ 1 ] [1"), Vec::<u32>::new());
}

#[test]
fn node_citations_hoist_source_and_mark_only_what_was_used() {
    let raw = serde_json::json!([
        { "index": 1, "content": "used passage",
          "metadata": { "source": { "name": "a.md", "type": "text" } } },
        { "index": 2, "content": "unused passage",
          "metadata": { "source": { "name": "b.md", "type": "text" } } }
    ]);
    let cites = node_citations(&raw, "Answer grounded in [1].");

    assert_eq!(cites.len(), 2);
    // Provenance lives under metadata on the node; the CLI reads it flat.
    assert_eq!(
        cites[0].source.as_ref().unwrap().name.as_deref(),
        Some("a.md")
    );
    assert_eq!(cites[0].cited, Some(true));
    // Retrieved but never referenced: context, not a source.
    assert_eq!(cites[1].cited, Some(false));
}

/// The progress line is built from the `meta` frame, which lands before a
/// single token of the answer does. Nothing may be claimed there that is
/// only knowable afterwards -- above all not which passages were cited.
#[test]
fn sources_are_named_from_meta_before_the_answer_exists() {
    let raw = serde_json::json!([
        { "index": 1, "content": "p", "metadata": { "source": { "name": "a.md" } } },
        { "index": 2, "content": "q", "metadata": { "source": { "name": "b.md" } } }
    ]);
    let parsed = parse_node_citations(&raw);

    assert_eq!(parsed.len(), 2);
    assert_eq!(
        parsed[0].source.as_ref().unwrap().name.as_deref(),
        Some("a.md")
    );
    // Unknowable this early, so claimed for nothing.
    assert!(parsed.iter().all(|c| c.cited == Some(false)));
}

/// Parsing early and stamping late has to land where parsing late did, or
/// the local path's citations would differ from the blocking path's.
#[test]
fn parsing_early_and_stamping_late_matches_doing_both_at_the_end() {
    let raw = serde_json::json!([
        { "index": 1, "content": "p", "metadata": { "source": { "name": "a.md" } } },
        { "index": 2, "content": "q", "metadata": { "source": { "name": "b.md" } } }
    ]);
    let answer = "Grounded in [2].";

    let mut split = parse_node_citations(&raw);
    stamp_cited(&mut split, answer);
    let at_once = node_citations(&raw, answer);

    let flags = |cs: &[Citation]| cs.iter().map(|c| c.cited).collect::<Vec<_>>();
    assert_eq!(flags(&split), flags(&at_once));
    assert_eq!(flags(&split), vec![Some(false), Some(true)]);
}

/// The prompt asks for a shape; this is what makes the ask stick. Without a
/// cap, a detailed answer is cut off at the node's default.
#[test]
fn a_detailed_answer_is_given_more_room_than_a_brief_one() {
    assert!(Verbosity::Brief.max_tokens() < Verbosity::Normal.max_tokens());
    assert!(Verbosity::Detailed.max_tokens() > Verbosity::Normal.max_tokens());
}

/// Normal has to stay exactly the node's own default, so a user who passes
/// no flag gets the length they always got.
#[test]
fn normal_asks_for_the_nodes_own_ceiling() {
    assert_eq!(Verbosity::Normal.max_tokens(), NODE_OUTPUT_CEILING);
}

/// The node clamps to the ceiling `local up` gives it, so a level asking for
/// more than that is clamped back and the flag does nothing. This is the
/// pairing that keeps detailed reachable.
#[test]
fn no_level_asks_for_more_than_the_node_is_started_with() {
    for level in [Verbosity::Brief, Verbosity::Normal, Verbosity::Detailed] {
        assert!(
            level.max_tokens() <= MAX_ANSWER_TOKENS,
            "{level:?} asks past the ceiling local up sets"
        );
    }
}

#[test]
fn the_local_body_carries_the_cap_alongside_the_prompt() {
    let body = build_local_answer_body(
        "abc",
        "why?",
        &[],
        &AnswerOptions {
            verbosity: Verbosity::Detailed,
            ..Default::default()
        },
    );
    assert_eq!(
        body["max_tokens"].as_u64(),
        Some(Verbosity::Detailed.max_tokens() as u64)
    );
    // Both halves travel: the cap does not replace the shape.
    assert!(body["system"].as_str().unwrap().contains("thorough answer"));
}

/// The control plane matches on these exact strings, and anything it does
/// not recognise silently becomes normal, so a typo here is invisible.
#[test]
fn the_wire_names_are_the_ones_the_control_plane_reads() {
    assert_eq!(Verbosity::Brief.as_str(), "brief");
    assert_eq!(Verbosity::Normal.as_str(), "normal");
    assert_eq!(Verbosity::Detailed.as_str(), "detailed");
}

fn timed(first: Option<u128>, total: Option<u128>) -> ChatAnswer {
    ChatAnswer {
        text: "a".into(),
        citations: vec![],
        model: None,
        first_token_ms: first,
        total_ms: total,
        conversation_id: None,
        scope: None,
    }
}

/// The split is only worth printing once the wait was long enough to want
/// explaining, and only when there was a first token to have timed.
#[test]
fn timing_is_shown_for_a_slow_answer_and_not_a_quick_one() {
    assert_eq!(timing_line(&timed(Some(100), Some(4_999))), None);
    assert_eq!(
        timing_line(&timed(Some(800), Some(5_000))).as_deref(),
        Some("800 ms to the first word, 4.2 s writing.")
    );
    // Nothing streamed: no first token, so no split to report.
    assert_eq!(timing_line(&timed(None, Some(9_000))), None);
    assert_eq!(timing_line(&timed(Some(2_000), None)), None);
}

/// The two are sampled separately, so a total under the first token is
/// possible; subtracting must not wrap into an enormous generation time.
#[test]
fn a_total_below_the_first_token_does_not_wrap() {
    assert_eq!(
        timing_line(&timed(Some(9_000), Some(8_000))).as_deref(),
        Some("9.0 s to the first word, 0 ms writing.")
    );
}

fn citation_at(index: u32, name: &str, cited: bool) -> Citation {
    Citation {
        index: Some(index),
        content: Some(format!("full text of {name}")),
        source: Some(DocumentSource {
            r#type: None,
            name: Some(name.to_string()),
        }),
        cited: Some(cited),
    }
}

/// A passage the answer never cited is what the model saw and did not use,
/// which is worth reading; it must be reachable rather than hidden.
#[test]
fn a_source_is_found_whether_or_not_the_answer_cited_it() {
    let cites = vec![citation_at(1, "a.md", true), citation_at(2, "b.md", false)];
    assert!(find_source(&cites, 1).is_some());
    assert!(find_source(&cites, 2).is_some());
    assert!(find_source(&cites, 3).is_none());
}

fn doc(id: &str, source: &str) -> NodeDocument {
    NodeDocument {
        document_id: id.to_string(),
        source: Some(source.to_string()),
        chunks: Some(3),
        created_at: Some("2026-08-07T00:00:00.000Z".to_string()),
    }
}

#[test]
fn a_document_resolves_by_its_whole_name_whatever_the_case() {
    let docs = vec![doc("id-1", "Handbook.md"), doc("id-2", "Refunds.md")];
    assert_eq!(
        resolve_document(&docs, "handbook.md").unwrap().document_id,
        "id-1"
    );
    assert_eq!(
        resolve_document(&docs, "Refunds.md").unwrap().document_id,
        "id-2"
    );
    // The id itself works, for anything that already has one.
    assert_eq!(resolve_document(&docs, "id-2").unwrap().document_id, "id-2");
}

/// People rarely type a whole filename.
#[test]
fn a_unique_partial_name_is_enough() {
    let docs = vec![
        doc("id-1", "Employee Handbook 2026.pdf"),
        doc("id-2", "Refunds.md"),
    ];
    assert_eq!(
        resolve_document(&docs, "handbook").unwrap().document_id,
        "id-1"
    );
}

/// Grounding an answer in the wrong document and saying nothing is the
/// failure this command exists to avoid, so ambiguity is refused.
#[test]
fn an_ambiguous_name_is_refused_with_the_candidates() {
    let docs = vec![
        doc("id-1", "Handbook 2025.pdf"),
        doc("id-2", "Handbook 2026.pdf"),
    ];
    let err = resolve_document(&docs, "handbook").unwrap_err().to_string();
    assert!(err.contains("Handbook 2025.pdf"), "{err}");
    assert!(err.contains("Handbook 2026.pdf"), "{err}");
}

#[test]
fn an_unknown_name_lists_what_the_node_does_hold() {
    let docs = vec![doc("id-1", "Handbook.md")];
    let err = resolve_document(&docs, "invoices").unwrap_err().to_string();
    assert!(err.contains("Handbook.md"), "{err}");
}

/// An ordinary question's body must be unchanged, so a node predating
/// document scoping sees exactly what it always did.
#[test]
fn an_unscoped_question_carries_no_document_ids() {
    let body = build_local_answer_body("abc", "why?", &[], &AnswerOptions::default());
    assert!(body["policy"].get("document_ids").is_none());
}

#[test]
fn a_scoped_question_names_its_documents() {
    let options = AnswerOptions {
        retrieval: Retrieval {
            document_ids: vec!["id-1".into(), "id-2".into()],
            ..Default::default()
        },
        ..Default::default()
    };
    let body = build_local_answer_body("abc", "summarize", &[], &options);
    assert_eq!(
        body["policy"]["document_ids"],
        serde_json::json!(["id-1", "id-2"])
    );
}

/// A scoped answer that saw all of its documents has nothing to confess.
#[test]
fn the_scope_note_is_only_for_a_partial_answer() {
    assert_eq!(read_scope(&serde_json::json!({})), None);
    assert_eq!(
        read_scope(&serde_json::json!({"scope": {"chunksUsed": 12, "chunksTotal": 40}})),
        Some((12, 40))
    );
}

/// The whole point of the change: a local node reranks every question.
#[test]
fn a_local_question_always_asks_for_the_reranker() {
    let body = build_local_answer_body("abc", "why?", &[], &AnswerOptions::default());
    assert_eq!(body["policy"]["rerank"].as_bool(), Some(true));
}

#[test]
fn the_depth_asked_for_is_the_depth_sent() {
    let body = build_local_answer_body(
        "abc",
        "why?",
        &[],
        &AnswerOptions {
            retrieval: Retrieval {
                k: 12,
                ..Default::default()
            },
            ..Default::default()
        },
    );
    assert_eq!(body["policy"]["k"].as_u64(), Some(12));
}

/// Unset means the node's own default, so a question asked without --k is
/// retrieved exactly as it was before the flag existed.
#[test]
fn no_flag_asks_for_the_nodes_own_depth() {
    assert_eq!(checked_k(None).unwrap(), DEFAULT_K);
    assert_eq!(AnswerOptions::default().retrieval.k, DEFAULT_K);
}

/// The node clamps silently, so an out-of-range depth would come back as an
/// answer built on something nobody asked for.
#[test]
fn an_impossible_depth_is_refused_rather_than_clamped() {
    assert!(checked_k(Some(0)).is_err());
    assert!(checked_k(Some(MAX_K + 1)).is_err());
    assert_eq!(checked_k(Some(1)).unwrap(), 1);
    assert_eq!(checked_k(Some(MAX_K)).unwrap(), MAX_K);
}

/// A fast answer must not pick up a counter it never needed.
#[test]
fn a_short_wait_is_not_counted() {
    assert_eq!(waited_label(Duration::from_secs(0)), "");
    assert_eq!(waited_label(Duration::from_millis(4_999)), "");
}

/// Past the threshold the wait is visibly moving, which is the difference
/// between a model working and a connection that has died.
#[test]
fn a_long_wait_is_counted_in_seconds() {
    assert_eq!(waited_label(Duration::from_secs(5)), "5s ");
    assert_eq!(waited_label(Duration::from_secs(59)), "59s ");
}

/// Three digits of seconds is a number the reader has to divide before they
/// can react to it.
#[test]
fn a_wait_past_a_minute_reads_as_minutes() {
    assert_eq!(waited_label(Duration::from_secs(60)), "1m00s ");
    assert_eq!(waited_label(Duration::from_secs(125)), "2m05s ");
    assert_eq!(waited_label(Duration::from_secs(3_600)), "60m00s ");
}

#[test]
fn the_progress_line_names_the_documents_retrieval_found() {
    let cites = vec![citation_named("Handbook.md"), citation_named("Refunds.md")];
    assert_eq!(
        retrieval_progress(&cites),
        "Reading 2 passages from Handbook.md, Refunds.md..."
    );
}

#[test]
fn one_passage_is_not_pluralised() {
    assert_eq!(
        retrieval_progress(&[citation_named("Handbook.md")]),
        "Reading 1 passage from Handbook.md..."
    );
}

/// Several passages from one document are one source to a reader.
#[test]
fn repeated_sources_are_named_once() {
    let cites = vec![citation_named("Handbook.md"), citation_named("Handbook.md")];
    assert_eq!(
        retrieval_progress(&cites),
        "Reading 2 passages from Handbook.md..."
    );
}

/// A long list would push the spinner past the width of a terminal, and the
/// names stop being the useful part well before that.
#[test]
fn a_long_source_list_is_summarised() {
    let cites = vec![
        citation_named("a.md"),
        citation_named("b.md"),
        citation_named("c.md"),
        citation_named("d.md"),
    ];
    assert_eq!(
        retrieval_progress(&cites),
        "Reading 4 passages from a.md, b.md and 2 more..."
    );
}

/// Retrieval finding nothing is not an error, but it does decide the answer
/// that is still seconds away; saying so early explains it.
#[test]
fn an_empty_retrieval_says_so_rather_than_naming_nothing() {
    assert_eq!(
        retrieval_progress(&[]),
        "No matching passages found; answering without context..."
    );
}

/// A thread deleted underneath a session must not end it. The question is
/// asked again without the id, and the control plane opens a new thread.
#[test]
fn a_vanished_conversation_is_asked_again_without_it() {
    let body = serde_json::json!({ "error": "Conversation not found" });
    assert!(resend_without_conversation(404, &body, true));
}

/// A 404 for the node itself is the caller's real error. Retrying it would
/// spend a second request to arrive at the same failure.
#[test]
fn a_404_that_is_not_about_the_thread_is_not_retried() {
    let body = serde_json::json!({ "error": "Node not found" });
    assert!(!resend_without_conversation(404, &body, true));
    assert!(!resend_without_conversation(
        404,
        &serde_json::json!({}),
        true
    ));
}

/// Nothing to drop, so nothing to retry: a second identical request would
/// only ask the same question twice.
#[test]
fn a_first_question_is_never_retried() {
    let body = serde_json::json!({ "error": "Conversation not found" });
    assert!(!resend_without_conversation(404, &body, false));
}

/// Only 404 means the thread is gone. A 500 is the control plane's problem
/// and asking again would double a question that may already have run.
#[test]
fn other_statuses_are_left_alone() {
    let body = serde_json::json!({ "error": "Conversation not found" });
    for status in [400, 401, 403, 429, 500, 503] {
        assert!(
            !resend_without_conversation(status, &body, true),
            "status {status}"
        );
    }
}

/// The progress line goes through the same naming as the citation list, so
/// a saved note is not shown by its internal filename here either.
#[test]
fn a_remember_note_is_named_the_same_way_in_progress() {
    let cites = vec![citation_named(NOTES_FILE)];
    assert_eq!(
        retrieval_progress(&cites),
        "Reading 1 passage from your saved note (/remember)..."
    );
}

#[test]
fn mock_detection_reads_the_model_field_conservatively() {
    let local = Target::Local {
        base: "http://127.0.0.1:8080".into(),
        instance_id: "a".into(),
    };
    let remote = Target::Remote { uuid: "u".into() };
    // The node names the mock explicitly.
    assert!(is_mock_answer(&local, Some("mock")));
    assert!(is_mock_answer(&remote, Some("mock")));
    // A local node that says nothing is running the mock; a hosted node
    // that says nothing is merely not saying, and must not be accused.
    assert!(is_mock_answer(&local, None));
    assert!(!is_mock_answer(&remote, None));
    assert!(!is_mock_answer(&local, Some("qwen3.5:latest")));
}

#[test]
fn a_local_target_is_addressed_directly_and_labelled_local() {
    let t = Target::Local {
        base: "http://127.0.0.1:8080".into(),
        instance_id: "abc".into(),
    };
    assert!(t.is_local());
    assert_eq!(t.label(), "local");

    let r = Target::Remote { uuid: "u-1".into() };
    assert!(!r.is_local());
    assert_eq!(r.label(), "u-1");
}

/// `--file` names one note, so a path never reaches the filesystem. An
/// absolute one is the case that matters: `join` would drop the memory
/// directory and read whatever was named.
#[test]
fn a_memory_file_that_is_a_path_is_refused() {
    let dir = std::path::Path::new("/home/u/.knaix/memory/local");
    for bad in [
        "/etc/passwd",
        "../../../../../etc/passwd",
        "../escape.md",
        "docs/notes.md",
        "..",
        ".",
        "",
    ] {
        let e = memory_file_path(dir, bad).unwrap_err();
        assert_eq!(
            crate::exit::code_of(&e),
            Code::Usage,
            "{bad:?} should be refused"
        );
    }
}

#[test]
fn a_memory_file_that_is_a_name_resolves_inside_the_directory() {
    let dir = std::path::Path::new("/home/u/.knaix/memory/local");
    assert_eq!(
        memory_file_path(dir, "_knaix_durable_memory.md").unwrap(),
        dir.join("_knaix_durable_memory.md")
    );
}

/// A name that cannot escape can still point somewhere that does. Reading
/// follows the link, so the check has to be on where it lands.
#[cfg(unix)]
#[test]
fn a_note_that_is_a_symlink_out_of_the_directory_is_refused() {
    // Cleared first, not just afterwards. A failing assertion skips the
    // cleanup below, and `symlink` refuses a path that already exists, so a
    // run that leaves this behind would fail every later run on the same
    // pid for a reason that has nothing to do with the code under test.
    let root = std::env::temp_dir().join(format!("knaix-memlink-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join("memory");
    std::fs::create_dir_all(&dir).unwrap();
    let outside = root.join("secret.txt");
    std::fs::write(&outside, b"not a note").unwrap();

    std::os::unix::fs::symlink(&outside, dir.join("innocent.md")).unwrap();
    let e = memory_file_path(&dir, "innocent.md").unwrap_err();
    assert_eq!(crate::exit::code_of(&e), Code::Denied);

    // A real note beside it still reads.
    std::fs::write(dir.join("real.md"), b"a note").unwrap();
    assert!(memory_file_path(&dir, "real.md").is_ok());

    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(test)]
mod target_tests {
    use super::*;

    fn local() -> Target {
        Target::Local {
            base: "http://127.0.0.1:8080".into(),
            instance_id: "11111111-2222-4333-8444-555555555555".into(),
        }
    }

    #[test]
    fn memory_is_filed_under_a_name_that_needs_no_control_plane() {
        // Memory is local files. Resolving a UUID through the API just to name
        // a directory is what made `knaix memory` fail with a DNS error on a
        // machine that has no control plane.
        assert_eq!(memory_key(&local()), crate::local::LOCAL_NODE_ID);
        assert_eq!(
            memory_key(&Target::Remote {
                uuid: "abc-123".into()
            }),
            "abc-123"
        );
    }

    #[test]
    fn a_local_target_is_recognisable_without_a_network_call() {
        assert!(local().is_local());
        assert!(!Target::Remote { uuid: "x".into() }.is_local());
    }

    #[test]
    fn the_local_label_is_the_reserved_name_users_type() {
        // `knaix use local` writes this, and every command has to route on it.
        assert_eq!(local().label(), "local");
    }

    #[test]
    fn sse_line_reader_preserves_multibyte_utf8_split_across_chunks() {
        let mut reader = SseLineReader::default();
        // "café — ok\r\n" split right in the middle of both 'é' (C3 A9) and '—' (E2 80 94).
        let full = "data: café — ok\r\n".as_bytes();
        let split_e = full.iter().position(|&b| b == 0xC3).unwrap() + 1;
        let split_dash = full.iter().position(|&b| b == 0xE2).unwrap() + 1;

        reader.push(&full[..split_e]);
        assert_eq!(reader.next_line(), None);
        reader.push(&full[split_e..split_dash]);
        assert_eq!(reader.next_line(), None);
        reader.push(&full[split_dash..]);
        assert_eq!(reader.next_line().as_deref(), Some("data: café — ok"));
        assert_eq!(reader.next_line(), None);
    }

    #[tokio::test]
    async fn stream_local_ingest_body_encodes_all_sizes_and_escapes_fields() {
        use axum::{routing::post, Router};
        use std::sync::{Arc, Mutex};

        let received = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let sink = received.clone();
        let app = Router::new().route(
            "/api/kb/ingest",
            post(
                move |axum::Json(v): axum::Json<serde_json::Value>| async move {
                    sink.lock().unwrap().push(v);
                    axum::Json(serde_json::json!({ "chunkCount": 1, "embeddingProvider": "local" }))
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let home = crate::config::ScratchHome::new();
        let ctx = KnaixContext {
            config: crate::config::Config::default(),
            client: reqwest::Client::new(),
            output_format: "text".into(),
            quiet: true,
        };

        for (idx, len) in [0usize, 1, 2, 3, 4, 120_001].into_iter().enumerate() {
            let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let path = home.0.join(format!("doc-{idx}.bin"));
            std::fs::write(&path, &data).unwrap();
            let name = format!("quote\"slash\\doc-{idx}.bin");
            upload_local(&ctx, &base, "inst\"1", &path, &name)
                .await
                .unwrap();

            let captured = received.lock().unwrap().pop().unwrap();
            assert_eq!(captured["instance_id"], "inst\"1");
            assert_eq!(captured["filename"], name);
            let b64 = captured["content_base64"].as_str().unwrap();
            let decoded = BASE64.decode(b64).unwrap();
            assert_eq!(decoded, data, "mismatch for len={len}");
        }
    }
}
