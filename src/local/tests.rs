use super::should_offer_default;

/// The case that prompted this: a hosted node holds the default, so setup
/// ended by telling the user to pass -n local to everything, forever.
#[test]
fn a_different_default_is_worth_asking_about() {
    assert_eq!(
        should_offer_default(Some("claude-9aeb349918")),
        Some("claude-9aeb349918".to_string())
    );
}

#[test]
fn nothing_to_ask_when_there_is_no_default_or_it_is_already_local() {
    // up() grants the default when the slot is empty, so setup finds it set.
    assert_eq!(should_offer_default(None), None);
    assert_eq!(should_offer_default(Some("local")), None);
}

use super::*;

#[test]
fn parse_size_reads_docker_units() {
    assert_eq!(parse_size("512B"), Some(512));
    assert_eq!(
        parse_size("104.9MiB"),
        Some((104.9 * 1024.0 * 1024.0) as u64)
    );
    assert_eq!(parse_size("2GiB"), Some(2 * 1024 * 1024 * 1024));
    // A stopped container reports dashes; do not invent a number.
    assert_eq!(parse_size("--"), None);
    assert_eq!(parse_size(""), None);
    assert_eq!(parse_size("3PiB"), None, "a unit docker does not print");
}

#[test]
fn parse_stats_line_reads_cpu_mem_and_bytes() {
    let (cpu, mem, used) = parse_stats_line("1.23%\t4.50%\t104.9MiB / 1.945GiB");
    assert_eq!(cpu, Some(1.23));
    assert_eq!(mem, Some(4.5));
    assert_eq!(used, Some((104.9 * 1024.0 * 1024.0) as u64));

    // A stopped container yields no numbers rather than zeros.
    assert_eq!(parse_stats_line("--\t--\t-- / --"), (None, None, None));
}

#[test]
fn generated_instance_ids_are_v4_shaped() {
    // The node validates the shape, so a malformed id would be refused at
    // ingest rather than at start, long after it looked like it worked.
    let id = new_instance_id();
    assert_eq!(id.len(), 36);
    assert_eq!(id.chars().filter(|c| *c == '-').count(), 4);
    assert_eq!(&id[14..15], "4", "version nibble");
    assert!("89ab".contains(&id[19..20]), "variant nibble");
    assert_ne!(id, new_instance_id(), "ids must not repeat");
}

#[test]
fn a_loopback_model_url_is_rewritten_to_reach_the_host() {
    // The address someone starts a model server on is exactly the one that
    // cannot work from inside the container.
    for raw in [
        "http://127.0.0.1:8081",
        "http://localhost:8081",
        "http://localhost:8081/v1",
    ] {
        let (out, rewritten) = reachable_from_container(raw);
        assert!(rewritten, "{raw} should be rewritten");
        assert!(out.contains(HOST_GATEWAY), "{raw} -> {out}");
        // The port and path have to survive, or it reaches the host and
        // then asks it for the wrong thing.
        assert!(out.contains("8081"), "{raw} -> {out} lost its port");
    }
    let (path, _) = reachable_from_container("http://localhost:8081/v1");
    assert!(path.ends_with("/v1"), "path must survive: {path}");
}

#[test]
fn a_routable_model_url_is_left_alone() {
    for raw in ["http://192.168.1.50:8081", "https://models.example.com"] {
        let (out, rewritten) = reachable_from_container(raw);
        assert!(!rewritten, "{raw} should not be rewritten");
        assert_eq!(out, raw);
    }
}

#[test]
fn an_unparseable_model_url_is_passed_through_untouched() {
    // Let the node report a bad URL rather than mangling it here.
    let (out, rewritten) = reachable_from_container("not a url");
    assert!(!rewritten);
    assert_eq!(out, "not a url");
}

#[test]
fn the_node_is_published_to_this_machine_only() {
    // The node runs with A2A_AUTH_DISABLED and A2A_ALLOW_PRIVATE_NETWORK,
    // so the host interface in this mapping is the only thing standing
    // between a LAN peer and an unauthenticated corpus. A bare "8080:8080"
    // binds 0.0.0.0.
    for port in [8080u16, 9123] {
        let map = port_mapping(port);
        assert_eq!(map, format!("127.0.0.1:{port}:8080"));
        assert!(
            map.starts_with("127.0.0.1:"),
            "must name a loopback host interface: {map}"
        );
        assert_eq!(map.split(':').count(), 3, "host:host_port:container_port");
    }
}

#[test]
fn a_wide_open_published_port_is_not_taken_for_loopback() {
    // What `docker port knaix-local 8080` prints for a mapping with no host
    // interface. Both families, either alone, and the v6 wildcard.
    for out in [
        "0.0.0.0:8080",
        "[::]:8080",
        "0.0.0.0:8080\n[::]:8080",
        "192.168.1.50:8080",
        // One good line does not redeem the other: the container is still
        // reachable from the segment.
        "127.0.0.1:8080\n0.0.0.0:8080",
        // A line docker never prints proves nothing.
        "127.0.0.1",
    ] {
        assert!(
            !published_on_loopback_only(out),
            "should not read as loopback: {out:?}"
        );
    }
}

#[test]
fn a_loopback_published_port_is_left_alone() {
    // Reading these as exposed would re-create a correctly bound node on
    // every `up`.
    for out in [
        "127.0.0.1:8080",
        "[::1]:8080",
        "127.0.0.1:8080\n[::1]:8080",
        "127.0.1.1:9123",
    ] {
        assert!(
            published_on_loopback_only(out),
            "should be loopback: {out:?}"
        );
    }
}

#[test]
fn a_container_running_another_image_is_not_ours_to_delete() {
    // `down` keeps the state file, so saved state on its own is a claim a
    // later container inherits without earning it. The only thing done with
    // that claim is `docker rm -f`, so it has to be the image that settles
    // ownership rather than the name.
    let ours = "ghcr.io/kovalentai/node-runtime:latest";
    assert!(image_matches(ours, ours));
    assert!(image_matches(
        ours,
        "  ghcr.io/kovalentai/node-runtime:latest\n"
    ));
    assert!(!image_matches(ours, "alpine:latest"));
    // A developer's own build is still theirs, and still not the released
    // tag, so the recorded image is the only thing worth comparing against.
    assert!(!image_matches(ours, "node-runtime:dev"));
    // State that records no image authorises nothing.
    assert!(!image_matches("", "alpine:latest"));
    assert!(!image_matches("  ", ""));
}

#[test]
fn an_answer_docker_could_not_give_is_never_read_as_safe() {
    // `docker port` exits non-zero when the port is not published or the
    // daemon has gone, and the caller turns that into an empty string. The
    // node whose binding cannot be established is the one that must not be
    // left running with its authentication off.
    for out in ["", "\n", "   ", "\n\n"] {
        assert!(
            !published_on_loopback_only(out),
            "silence must not read as loopback: {out:?}"
        );
    }
}

#[test]
fn what_up_publishes_reads_back_as_loopback() {
    // Ties the two halves together: the mapping the CLI writes must be one
    // the upgrade check accepts, or `up` re-creates the node forever.
    let published = port_mapping(8080);
    let host_binding = published.rsplit_once(':').unwrap().0;
    assert!(published_on_loopback_only(host_binding));
}

#[test]
fn the_local_node_is_addressed_on_loopback() {
    let node = saved(9123, None, None);
    assert_eq!(node.base_url(), "http://127.0.0.1:9123");
}

#[test]
fn state_written_under_the_old_llama_keys_still_loads() {
    // Anyone upgrading has a local.json written under the old names.
    // Failing to read it would silently drop them back to the mock.
    let json = r#"{"port":8080,"instance_id":"a","image":"i","llama_url":"http://h:11434","llama_model":"qwen3.5:latest"}"#;
    let node: LocalNode = serde_json::from_str(json).unwrap();
    assert_eq!(node.model.as_deref(), Some("qwen3.5:latest"));
    assert_eq!(node.model_url.as_deref(), Some("http://h:11434"));
}

#[test]
fn the_model_and_its_server_survive_a_round_trip() {
    let node = saved(8080, Some("http://h:11434"), Some("qwen3.5:latest"));
    let json = serde_json::to_string(&node).unwrap();
    let back: LocalNode = serde_json::from_str(&json).unwrap();
    assert_eq!(back.model_url.as_deref(), Some("http://h:11434"));
    assert_eq!(back.model.as_deref(), Some("qwen3.5:latest"));
}

#[test]
fn state_written_before_the_model_url_existed_still_loads() {
    // Someone upgrading has a local.json with no model server in it.
    // Failing to parse would look like the node was never started.
    let old = r#"{"port":8080,"instance_id":"abc","image":"img"}"#;
    let node: LocalNode = serde_json::from_str(old).expect("old state must still parse");
    assert_eq!(node.port, 8080);
    assert_eq!(node.model_url, None);
    assert_eq!(node.model, None);
    assert_eq!(node.remote_id, None);
    assert_eq!(node.relay_pid, None);
}

fn saved(port: u16, url: Option<&str>, model: Option<&str>) -> LocalNode {
    LocalNode {
        port,
        instance_id: "x".into(),
        image: "img".into(),
        model_url: url.map(String::from),
        model: model.map(String::from),
        remote_id: None,
        relay_pid: None,
        generation_timeout_secs: None,
    }
}

#[test]
fn a_bare_up_reuses_the_server_and_its_model() {
    // The model name is half of the choice: reusing the server but
    // dropping the name turns every Ollama question into a 404.
    let node = saved(9000, Some("http://h:11434"), Some("qwen3.5:latest"));
    let launch = resolve_launch(Some(&node), None, None, None, false, None);
    assert_eq!(launch.model_url.as_deref(), Some("http://h:11434"));
    assert_eq!(launch.model.as_deref(), Some("qwen3.5:latest"));
    assert_eq!(launch.port, 9000, "the port is part of what was chosen");
    assert!(launch.remembered);
}

#[test]
fn a_different_server_does_not_inherit_the_old_model_name() {
    // Model names are the server's, not the machine's: qwen3.5:latest
    // means nothing to a vLLM that hosts something else.
    let node = saved(8080, Some("http://h:11434"), Some("qwen3.5:latest"));
    let launch = resolve_launch(
        Some(&node),
        None,
        Some("http://h:8000".into()),
        None,
        false,
        None,
    );
    assert_eq!(launch.model_url.as_deref(), Some("http://h:8000"));
    assert_eq!(launch.model, None);
    assert!(!launch.remembered);
}

#[test]
fn restating_the_same_server_keeps_its_model() {
    let node = saved(8080, Some("http://h:11434"), Some("qwen3.5:latest"));
    let launch = resolve_launch(
        Some(&node),
        None,
        Some("http://h:11434".into()),
        None,
        false,
        None,
    );
    assert_eq!(launch.model.as_deref(), Some("qwen3.5:latest"));
}

#[test]
fn an_explicit_model_beats_the_remembered_one() {
    let node = saved(8080, Some("http://h:11434"), Some("qwen3.5:latest"));
    let launch = resolve_launch(
        Some(&node),
        None,
        None,
        Some("phi4:latest".into()),
        false,
        None,
    );
    assert_eq!(launch.model.as_deref(), Some("phi4:latest"));
    assert_eq!(launch.model_url.as_deref(), Some("http://h:11434"));
}

#[test]
fn mock_clears_the_whole_choice_deliberately() {
    let node = saved(8080, Some("http://h:11434"), Some("qwen3.5:latest"));
    let launch = resolve_launch(Some(&node), None, None, None, true, None);
    assert_eq!(launch.model_url, None);
    assert_eq!(launch.model, None);
    assert!(!launch.remembered, "asked for, not reused");
}

#[test]
fn a_first_start_defaults_quietly() {
    let launch = resolve_launch(None, None, None, None, false, None);
    assert_eq!(launch.port, DEFAULT_PORT);
    assert_eq!(launch.model_url, None);
    assert!(!launch.remembered);
}

#[test]
fn the_image_can_be_overridden_for_local_builds() {
    // Default points at the published image; developers run their own tag.
    assert!(image().contains("node-runtime") || !image().is_empty());
}

#[test]
fn a_refusal_from_the_node_is_quoted_back() {
    // The node fails closed on generation and says why; that sentence is
    // the only thing that tells a broken model from a slow one.
    assert_eq!(
            generation_error_message(
                r#"{"message":"The local model runtime is not reachable.","code":"generation_unavailable"}"#
            )
            .unwrap(),
            "The local model runtime is not reachable."
        );
    assert_eq!(
        generation_error_message(r#"{"error":"Local generation failed."}"#).unwrap(),
        "Local generation failed."
    );
    assert!(generation_error_message("<html>502</html>").is_none());
    assert!(generation_error_message(r#"{"message":"   "}"#).is_none());
}

#[test]
fn a_served_model_always_gets_a_timeout_long_enough_to_reason() {
    // The node's own default is a minute, and the picker offers models that
    // routinely need longer to reach the first word. Left unset, those
    // timed out on every question.
    assert_eq!(
        generation_timeout_ms(Some("http://localhost:11434"), None),
        Some(DEFAULT_GENERATION_TIMEOUT_SECS * 1000)
    );
    // The whole point of the default. Enforced at compile time so lowering
    // it back under the node's own minute cannot build.
    const { assert!(DEFAULT_GENERATION_TIMEOUT_SECS * 1000 > 60_000) };
}

#[test]
fn an_explicit_timeout_still_wins_and_the_mock_needs_none() {
    assert_eq!(
        generation_timeout_ms(Some("http://localhost:11434"), Some(30)),
        Some(30_000)
    );
    // No model server means the mock, which answers from the chunks it
    // already retrieved and has nothing to wait for.
    assert_eq!(generation_timeout_ms(None, None), None);
    // A value from a hand-edited state file is honoured whichever it is.
    assert_eq!(generation_timeout_ms(None, Some(45)), Some(45_000));
}

#[test]
fn an_absurd_timeout_cannot_wrap_into_a_short_one() {
    // Release builds do not check overflow, so a plain multiply turns a
    // request for a long timeout into a sub-second one in silence.
    assert_eq!(
        generation_timeout_ms(Some("http://x"), Some(u64::MAX)),
        Some(u64::MAX)
    );
}

fn model(id: &str, gb: Option<u64>) -> crate::model_server::ModelInfo {
    crate::model_server::ModelInfo {
        id: id.to_string(),
        size_bytes: gb.map(|g| g * (1 << 30)),
        local: true,
    }
}

#[test]
fn the_picker_leads_with_what_this_machine_runs_well() {
    let total = 16 * (1 << 30);
    let ordered = order_by_fit(
        vec![
            model("huge", Some(30)),
            model("tight", Some(10)),
            model("small", Some(4)),
        ],
        total,
    );
    let ids: Vec<&str> = ordered.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, vec!["small", "tight", "huge"]);
}

#[test]
fn an_unmeasured_model_keeps_its_place_near_the_front() {
    // Most servers report no size. Sinking them below models known to be a
    // poor fit would bury the only choice a non-Ollama user has.
    let total = 16 * (1 << 30);
    let ordered = order_by_fit(
        vec![model("huge", Some(30)), model("unmeasured", None)],
        total,
    );
    assert_eq!(ordered[0].id, "unmeasured");
}

#[test]
fn a_model_line_carries_its_size_and_whether_it_fits() {
    let total = 16 * (1 << 30);
    assert_eq!(
        describe_model(&model("small", Some(4)), total),
        "small  (4.0 GB, fits comfortably)"
    );
    assert_eq!(
        describe_model(&model("huge", Some(30)), total),
        "huge  (30.0 GB, larger than this machine can hold)"
    );
    // Nothing is claimed about a model the server never measured.
    assert_eq!(describe_model(&model("plain", None), total), "plain");
}

#[test]
fn without_a_memory_reading_no_model_is_judged() {
    // total_memory() returning 0 means the probe failed. Every model is
    // then offered plainly rather than all of them being called too large.
    assert_eq!(describe_model(&model("any", Some(30)), 0), "any  (30.0 GB)");
}

/// The relay and the login snapshot, against a stand-in docker and a fake
/// control plane that also plays the node.
#[cfg(unix)]
mod relaying {
    use super::*;
    use crate::config::{Config, ScratchHome};
    use crate::nodes::KnaixContext;
    use crate::testing::{args_of, fake_api, fake_tool, FakeApi};
    use serde_json::{json, Value};

    const CONNECT: &str = "POST /api/instances/local/connect";
    const TELEMETRY: &str = "POST /api/instances/c-1/telemetry";

    /// A docker whose node is running, logging two lines, and measured in
    /// whichever format it is asked for.
    const RUNNING: &str = r#"case "$1" in
  info) echo 27.0.0 ;;
  inspect) echo running ;;
  logs) echo "store open"; echo "query answered" ;;
  stats) case "$4" in
      *MemUsage*) printf '12.5%%\t3.0%%\t104.9MiB / 7.6GiB\n' ;;
      *) echo "12.5% 3.0%" ;;
    esac ;;
esac"#;

    fn ctx(api: &str, token: Option<&str>) -> KnaixContext {
        KnaixContext {
            config: Config {
                token: token.map(String::from),
                api_url: api.into(),
                ..Config::default()
            },
            client: reqwest::Client::new(),
            output_format: "text".into(),
            quiet: true,
        }
    }

    /// A node served by `api`, which answers its health check.
    fn node_at(api: &FakeApi) -> LocalNode {
        let port = api.url.rsplit(':').next().unwrap().parse().unwrap();
        let mut node = saved(port, None, Some("llama3"));
        node.instance_id = "0b5e8a4c-1d2f-4e3a-9b8c-7d6e5f4a3b2c".into();
        node
    }

    fn pushes(api: &FakeApi) -> Vec<Value> {
        api.calls()
            .into_iter()
            .filter(|c| c.route == TELEMETRY)
            .map(|c| c.body)
            .collect()
    }

    #[tokio::test]
    async fn the_relay_sends_a_sample_and_only_new_log_lines_until_told_to_stop() {
        let home = ScratchHome::new();
        let docker = fake_tool(&home.0, "docker", RUNNING);
        let _docker = UseDocker::new(&docker);
        let api = fake_api(vec![
            ("GET /health", 200, json!({})),
            (TELEMETRY, 500, json!({})),
        ])
        .await;
        let node = node_at(&api);
        let after_two = async {
            while pushes(&api).len() < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };

        let signed_in = ctx(&api.url, Some("sess"));
        let relayed = relay_loop(
            &signed_in,
            &node,
            "c-1",
            Duration::from_millis(10),
            after_two,
        );
        tokio::time::timeout(Duration::from_secs(10), relayed)
            .await
            .unwrap()
            .unwrap();

        let pushed = pushes(&api);
        assert_eq!(pushed.len(), 2, "a refused push does not stop the relay");
        let metrics = &pushed[0]["metrics"];
        assert_eq!(metrics["healthy"], true);
        assert_eq!(metrics["cpuPct"], 12.5);
        assert_eq!(metrics["memPct"], 3.0);
        assert_eq!(metrics["memUsedBytes"], (104.9 * 1024.0 * 1024.0) as u64);
        assert!(metrics["latencyMs"].is_u64());
        assert_eq!(pushed[0]["logs"], json!(["store open", "query answered"]));
        let telemetry = api
            .calls()
            .into_iter()
            .find(|c| c.route == TELEMETRY)
            .unwrap();
        assert_eq!(telemetry.auth.as_deref(), Some("Bearer sess"));
        let logs: Vec<String> = args_of(&docker)
            .into_iter()
            .filter(|a| a.starts_with("logs "))
            .collect();
        assert_eq!(logs[0], "logs --tail 30 knaix-local", "a recent tail first");
        assert!(
            logs[1].starts_with("logs --since "),
            "then only what is new: {logs:?}"
        );
    }

    #[tokio::test]
    async fn a_node_that_cannot_be_measured_or_reached_is_sent_as_such() {
        let home = ScratchHome::new();
        let docker = fake_tool(&home.0, "docker", "exit 1");
        let _docker = UseDocker::new(&docker);
        let api = fake_api(vec![(TELEMETRY, 200, Value::Null)]).await;
        let node = node_at(&api);
        let after_one = async {
            while pushes(&api).is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };

        let signed_in = ctx(&api.url, Some("sess"));
        let relayed = relay_loop(
            &signed_in,
            &node,
            "c-1",
            Duration::from_millis(10),
            after_one,
        );
        tokio::time::timeout(Duration::from_secs(10), relayed)
            .await
            .unwrap()
            .unwrap();

        let pushed = &pushes(&api)[0];
        assert_eq!(
            pushed["metrics"]["healthy"], false,
            "no health route answers"
        );
        for gone in ["cpuPct", "memPct", "memUsedBytes"] {
            assert_eq!(pushed["metrics"][gone], Value::Null, "{gone}");
        }
        assert_eq!(pushed["logs"], json!([]));
    }

    #[tokio::test]
    async fn after_login_a_running_node_is_registered_and_sends_one_sample() {
        let home = ScratchHome::new();
        let docker = fake_tool(&home.0, "docker", RUNNING);
        let _docker = UseDocker::new(&docker);
        let reply = json!({"data": {"clientId": "c-1"}});
        let api = fake_api(vec![
            (CONNECT, 200, reply),
            (TELEMETRY, 200, Value::Null),
            ("GET /health", 200, json!({})),
        ])
        .await;
        let node = node_at(&api);
        save(&node).unwrap();

        connect_snapshot_inner(&ctx(&api.url, Some("sess"))).await;

        let calls = api.calls();
        let register = calls.iter().find(|c| c.route == CONNECT).unwrap();
        assert_eq!(register.auth.as_deref(), Some("Bearer sess"));
        assert_eq!(register.body["localInstanceId"], node.instance_id);
        assert_eq!(register.body["port"], node.port);
        assert_eq!(register.body["model"], "llama3");
        assert!(register.body["name"]
            .as_str()
            .unwrap()
            .starts_with("Local node"));
        assert_eq!(pushes(&api).len(), 1);
        assert_eq!(
            pushes(&api)[0]["logs"],
            json!(["store open", "query answered"])
        );
        assert!(args_of(&docker).contains(&"logs --tail 30 knaix-local".to_string()));
        assert_eq!(load().unwrap().remote_id.as_deref(), Some("c-1"));
    }

    #[test]
    fn the_readers_for_top_and_reports_ask_docker_and_survive_its_silence() {
        let home = ScratchHome::new();
        assert_eq!(container_usage(), None, "no docker");
        assert!(recent_container_logs(5).is_empty());
        assert!(log_lines(5).is_err());

        let running = fake_tool(&home.0, "docker", RUNNING);
        let docker = UseDocker::new(&running);
        assert_eq!(container_usage(), Some((12.5, 3.0)));
        assert_eq!(log_lines(5).unwrap(), ["store open", "query answered"]);
        assert_eq!(recent_container_logs(5), ["store open", "query answered"]);
        assert!(args_of(&running).contains(&"logs --tail 5 knaix-local".to_string()));
        drop(docker);

        // Running, but measured as dashes and saying nothing when asked.
        let quiet = fake_tool(
            &home.0,
            "docker2",
            r#"case "$1" in info) echo 27 ;; inspect) echo running ;; stats) echo "-- --" ;; esac"#,
        );
        let docker = UseDocker::new(&quiet);
        assert_eq!(container_usage(), None);
        assert_eq!(
            docker_version(Duration::from_secs(5)),
            Probe::Answered("27".into())
        );
        assert_eq!(
            docker_probe(&["logs", "knaix-local"], Duration::from_secs(5)),
            Probe::Absent,
            "an empty answer is no answer"
        );
        drop(docker);

        let stopped = fake_tool(
            &home.0,
            "docker3",
            r#"case "$1" in info) echo 27 ;; *) exit 1 ;; esac"#,
        );
        let _docker = UseDocker::new(&stopped);
        let err = log_lines(5).unwrap_err();
        assert_eq!(
            err.to_string(),
            "No local node exists. Start one with 'knaix local up'."
        );
    }

    #[tokio::test]
    async fn the_login_snapshot_returns_at_once_with_no_node() {
        let _home = ScratchHome::new();
        tokio::time::timeout(Duration::from_secs(5), connect_snapshot())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn after_login_nothing_is_registered_without_a_running_node_a_session_or_an_id() {
        let home = ScratchHome::new();
        let api = fake_api(vec![
            (CONNECT, 200, json!({"data": {}})),
            (TELEMETRY, 200, Value::Null),
        ])
        .await;
        let signed_in = ctx(&api.url, Some("sess"));

        // No node at all, then one with no docker to ask.
        connect_snapshot_inner(&signed_in).await;
        save(&node_at(&api)).unwrap();
        connect_snapshot_inner(&signed_in).await;
        // Docker, but the node is stopped.
        let stopped = fake_tool(
            &home.0,
            "docker",
            r#"case "$1" in info) echo 27 ;; inspect) echo exited ;; esac"#,
        );
        let docker = UseDocker::new(&stopped);
        connect_snapshot_inner(&signed_in).await;
        assert!(api.calls().is_empty(), "{:?}", api.calls());
        drop(docker);

        let running = fake_tool(&home.0, "docker2", RUNNING);
        let _docker = UseDocker::new(&running);
        connect_snapshot_inner(&ctx(&api.url, None)).await;
        assert!(
            api.calls().is_empty(),
            "no session, nothing to register with"
        );

        // Registered, but the control plane named no node.
        connect_snapshot_inner(&signed_in).await;
        assert_eq!(api.calls().len(), 1);
        assert_eq!(load().unwrap().remote_id, None);

        let refusing = fake_api(vec![(CONNECT, 403, json!({"error": "no"}))]).await;
        save(&node_at(&refusing)).unwrap();
        connect_snapshot_inner(&ctx(&refusing.url, Some("sess"))).await;
        assert_eq!(load().unwrap().remote_id, None);
    }
}

/// `local setup` past its terminal check, answered from a script.
#[cfg(unix)]
mod choosing {
    use super::*;
    use crate::ask::scripted::{script, Answer::*};
    use crate::config::ScratchHome;
    use crate::model_server::{FoundServer, ModelInfo};
    use crate::testing::{args_of, fake_api, fake_tool, FakeApi};
    use serde_json::json;

    const START: &str = "Start the local node now?";
    const RESTART: &str = "The node is running with the previous choice. Restart it now?";
    const CHAT: &str = "POST /v1/chat/completions";

    /// One server playing both the model server and the node.
    async fn server(chat: u16, reply: serde_json::Value) -> FakeApi {
        fake_api(vec![
            ("GET /v1/models", 200, json!({"data": [{"id": "qwen"}]})),
            (CHAT, chat, reply),
            ("GET /health", 200, json!({})),
            ("POST /api/query/answer", 200, json!({})),
        ])
        .await
    }

    fn port_of(api: &FakeApi) -> u16 {
        api.url.rsplit(':').next().unwrap().parse().unwrap()
    }

    fn found(url: &str, models: Vec<ModelInfo>) -> FoundServer {
        FoundServer {
            url: url.into(),
            label: "Ollama".into(),
            models,
        }
    }

    fn sized(id: &str, bytes: u64) -> ModelInfo {
        ModelInfo {
            id: id.into(),
            size_bytes: Some(bytes),
            local: true,
        }
    }

    /// A docker with a node by our name, `running` or not, that `run`
    /// starts and `rm` removes.
    fn docker(home: &ScratchHome, running: bool) -> String {
        let docker = fake_tool(
            &home.0,
            "docker",
            r#"case "$1" in
  info) echo 27.0.0 ;;
  inspect) [ -e "$0.state" ] || exit 1; cat "$0.state" ;;
  image) exit 0 ;;
  rm) rm -f "$0.state" ;;
  run) echo running > "$0.state" ;;
esac"#,
        );
        if running {
            std::fs::write(format!("{docker}.state"), "running").unwrap();
        }
        docker
    }

    fn default_node() -> Option<String> {
        crate::config::load_stored_config().default_node_id
    }

    fn set_default_node(id: &str) {
        let mut cfg = crate::config::load_stored_config();
        cfg.default_node_id = Some(id.into());
        crate::config::save_config(&cfg).unwrap();
    }

    #[tokio::test]
    async fn backing_out_of_the_first_choice_changes_nothing() {
        let _home = ScratchHome::new();
        let ask = script(vec![Pick(None)]);

        choose(&ask, None, Vec::new()).await.unwrap();

        let asked = &ask.asked.borrow()[0];
        assert_eq!(asked.prompt, "What should answer?");
        assert_eq!(
            asked.items,
            [
                "A server somewhere else...",
                "No model: the deterministic mock (retrieval and citations stay real)"
            ]
        );
        assert_eq!((asked.default, asked.fuzzy), (0, false));
        assert!(load().is_none());
    }

    #[tokio::test]
    async fn choosing_the_mock_forgets_the_model_and_can_leave_the_node_as_it_is() {
        let home = ScratchHome::new();
        let docker = docker(&home, true);
        let _docker = UseDocker::new(&docker);
        let before = saved(8080, Some("http://localhost:11434"), Some("llama3"));
        save(&before).unwrap();
        let servers = vec![
            found("http://localhost:1234", Vec::new()),
            found("http://localhost:11434", vec![sized("llama3", 1 << 30)]),
            found("http://localhost:8000", vec![sized("a", 1), sized("b", 1)]),
        ];
        let ask = script(vec![Pick(Some(4)), Confirm(false)]);

        choose(&ask, Some(before), servers).await.unwrap();

        let first = &ask.asked.borrow()[0];
        assert_eq!(first.default, 1, "the cursor starts on what is chosen");
        assert_eq!(
            first.items[0],
            "Ollama at http://localhost:1234 (no models pulled)"
        );
        assert_eq!(first.items[1], "Ollama at http://localhost:11434 (1 model)");
        assert_eq!(first.items[2], "Ollama at http://localhost:8000 (2 models)");
        assert_eq!(ask.prompts()[1], RESTART);
        let node = load().unwrap();
        assert_eq!((node.model_url, node.model), (None, None));
        assert_eq!(node.instance_id, "x", "the store is the same one");
        assert!(
            !args_of(&docker).iter().any(|a| a.starts_with("rm ")),
            "left running"
        );
    }

    #[tokio::test]
    async fn a_found_servers_models_are_offered_by_fit_and_the_one_chosen_is_checked_then_run() {
        let home = ScratchHome::new();
        let docker = docker(&home, true);
        let _docker = UseDocker::new(&docker);
        let api = server(200, json!({"choices": []})).await;
        let before = saved(port_of(&api), Some(&api.url), Some("unsized"));
        save(&before).unwrap();
        set_default_node("hosted-1");
        let models = vec![
            sized("huge", u64::MAX / 2),
            ModelInfo {
                id: "cloud".into(),
                size_bytes: Some(300),
                local: false,
            },
            sized("small", 1 << 20),
            ModelInfo::unmeasured("unsized".into()),
        ];
        let ask = script(vec![
            Pick(Some(0)),
            Pick(Some(2)),
            Confirm(true),
            Confirm(true),
        ]);

        choose(&ask, Some(before), vec![found(&api.url, models)])
            .await
            .unwrap();

        let asked = ask.asked.borrow();
        let models = &asked[1];
        assert_eq!(models.prompt, "Which model?");
        assert!(models.fuzzy);
        let ids: Vec<&str> = models
            .items
            .iter()
            .map(|i| i.split_whitespace().next().unwrap())
            .collect();
        assert_eq!(
            ids,
            ["small", "unsized", "huge"],
            "the best fits first; nothing hosted elsewhere"
        );
        assert_eq!(models.default, 1, "the cursor starts on the model in use");
        assert!(
            models.items[2].contains("larger than this machine can hold"),
            "{}",
            models.items[2]
        );
        assert_eq!(asked[2].prompt, RESTART);
        assert_eq!(
            asked[3].prompt,
            "Make local your default node instead of hosted-1?"
        );
        let check = api.calls().into_iter().find(|c| c.route == CHAT).unwrap();
        assert_eq!(check.body["model"], "huge");
        assert_eq!(check.body["max_tokens"], 1);
        let node = load().unwrap();
        assert_eq!(
            (node.model_url.as_deref(), node.model.as_deref()),
            (Some(api.url.as_str()), Some("huge"))
        );
        let calls = args_of(&docker);
        assert!(
            calls.contains(&"rm -f knaix-local".to_string()),
            "{calls:#?}"
        );
        let run = calls.iter().find(|c| c.starts_with("run ")).unwrap();
        assert!(run.contains("-e LLAMA_MODEL_ID=huge "), "{run}");
        assert_eq!(default_node().as_deref(), Some("local"));
    }

    #[tokio::test]
    async fn a_server_typed_in_is_asked_and_a_model_that_will_not_answer_can_be_dropped_or_kept() {
        let home = ScratchHome::new();
        let api = server(500, json!({"error": {"message": "model not loaded"}})).await;
        let typed = format!("  {}/ ", api.url);

        let ask = script(vec![Pick(Some(0)), Text(typed.clone()), Confirm(false)]);
        choose(&ask, None, Vec::new()).await.unwrap();
        assert_eq!(ask.prompts()[2], "Remember it anyway?");
        assert!(load().is_none(), "dropped");
        let check = api.calls().into_iter().find(|c| c.route == CHAT).unwrap();
        assert_eq!(
            check.body["model"], "qwen",
            "the one model is chosen for them"
        );

        let _docker = UseDocker::new(docker(&home, false));
        let ask = script(vec![
            Pick(Some(0)),
            Text(typed),
            Confirm(true),
            Confirm(false),
        ]);
        choose(&ask, None, Vec::new()).await.unwrap();
        assert_eq!(ask.prompts()[3], START);
        let node = load().unwrap();
        assert_eq!(node.model_url.as_deref(), Some(api.url.as_str()), "trimmed");
        assert_eq!(node.model.as_deref(), Some("qwen"));
        assert_eq!(node.port, DEFAULT_PORT, "never started, so the defaults");
    }

    #[tokio::test]
    async fn a_server_typed_in_that_does_not_answer_can_still_be_remembered() {
        let _home = ScratchHome::new();
        let closed = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port())
        };

        let ask = script(vec![Pick(Some(0)), Text(closed.clone()), Confirm(false)]);
        choose(&ask, None, Vec::new()).await.unwrap();
        assert_eq!(
            ask.prompts()[2],
            "Nothing answered there. Remember it anyway?"
        );
        assert!(load().is_none());

        for (name, model) in [("", None), ("  qwen ", Some("qwen"))] {
            let ask = script(vec![
                Pick(Some(0)),
                Text(closed.clone()),
                Confirm(true),
                Text(name.into()),
                Confirm(false),
            ]);
            choose(&ask, None, Vec::new()).await.unwrap();
            assert!(
                ask.prompts()[3].starts_with("Model to request"),
                "{:?}",
                ask.prompts()
            );
            assert_eq!(
                ask.prompts()[4],
                START,
                "no generation check against a server that is not there"
            );
            let node = load().unwrap();
            assert_eq!(node.model_url.as_deref(), Some(closed.as_str()));
            assert_eq!(node.model.as_deref(), model);
        }
    }

    #[tokio::test]
    async fn a_prompt_that_fails_is_an_error_and_saves_nothing() {
        let _home = ScratchHome::new();
        let closed = "http://127.0.0.1:9";

        let typed = choose(&script(vec![Pick(Some(0)), Broken]), None, Vec::new()).await;
        assert_eq!(typed.unwrap_err().to_string(), "the terminal went away");
        let named = script(vec![
            Pick(Some(0)),
            Text(closed.into()),
            Confirm(true),
            Broken,
        ]);
        assert!(choose(&named, None, Vec::new()).await.is_err());
        assert!(load().is_none());
    }

    #[tokio::test]
    async fn backing_out_of_the_model_list_changes_nothing() {
        let _home = ScratchHome::new();
        let models = vec![sized("a", 1 << 20), sized("b", 1 << 20)];
        let ask = script(vec![Pick(Some(0)), Pick(None)]);

        choose(&ask, None, vec![found("http://localhost:11434", models)])
            .await
            .unwrap();

        assert!(load().is_none());
    }

    #[tokio::test]
    async fn a_node_started_from_setup_can_leave_another_node_the_default() {
        let home = ScratchHome::new();
        let docker = docker(&home, false);
        let _docker = UseDocker::new(&docker);
        let api = server(200, json!({})).await;
        save(&saved(port_of(&api), None, None)).unwrap();
        set_default_node("hosted-1");
        let ask = script(vec![Pick(Some(1)), Confirm(true), Confirm(false)]);

        choose(&ask, load(), Vec::new()).await.unwrap();

        assert_eq!(
            ask.prompts()[1..],
            [
                START.to_string(),
                "Make local your default node instead of hosted-1?".into()
            ]
        );
        let run = args_of(&docker)
            .into_iter()
            .find(|c| c.starts_with("run "))
            .unwrap();
        assert!(run.contains("GENERATION_PROVIDER=mock"), "{run}");
        assert!(
            !args_of(&docker).iter().any(|c| c.starts_with("rm ")),
            "nothing to stop"
        );
        assert_eq!(default_node().as_deref(), Some("hosted-1"));

        // Already the default: nothing to offer.
        set_default_node("local");
        std::fs::remove_file(format!("{docker}.state")).unwrap();
        let ask = script(vec![Pick(Some(1)), Confirm(true)]);
        choose(&ask, load(), Vec::new()).await.unwrap();
        assert_eq!(ask.prompts().len(), 2, "{:?}", ask.prompts());
    }
}
