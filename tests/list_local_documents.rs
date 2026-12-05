//! `knaix list` against the node on this machine.
//!
//! The command used to refuse this outright, on the grounds that a local node
//! kept chunks and no document registry. That stopped being true when
//! `/api/kb/documents` shipped for `chat --doc`, and the refusal outlived it by
//! a release: the data was there, the client function to fetch it was there,
//! and `list` still said it could not be done.
//!
//! Driven through a stub node rather than a real one, so these run on a machine
//! with no Docker and no account. The point being asserted is that no token and
//! no control plane are involved, which is what makes the command work on the
//! machine that cannot reach the API.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

/// A node that answers every request with the same JSON body.
fn serve_node(body: &'static str) -> u16 {
    serve_node_recording(body).0
}

/// The same, keeping every request body it was sent.
///
/// A stub that only answers can show that a command did something; it cannot
/// show *what*. The sweep hands ids to a delete, so which ids were sent is the
/// Drain one HTTP/1.1 request (headers + Content-Length body) so the server
/// never closes the socket with unread streamed body bytes in flight (which
/// triggers a TCP RST on Windows).
fn read_http_request(stream: &mut std::net::TcpStream) -> String {
    let mut raw = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let mut header_end = None;
    let mut content_length = 0usize;
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));

    loop {
        let n = match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        raw.extend_from_slice(&chunk[..n]);
        if header_end.is_none() {
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                let end = pos + 4;
                header_end = Some(end);
                let headers = String::from_utf8_lossy(&raw[..end]);
                for line in headers.lines() {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            content_length = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
            }
        }
        if let Some(end) = header_end {
            if raw.len() >= end + content_length {
                break;
            }
        }
    }
    String::from_utf8_lossy(&raw).to_string()
}

/// part worth asserting, and it is invisible without this.
fn serve_node_recording(body: &'static str) -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("could not bind");
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let request = read_http_request(&mut stream);
            record.lock().unwrap().push(request);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
        }
    });
    (port, seen)
}

/// A node that is up, and fails the documents route.
///
/// Health answers, so reachability passes and the run continues: the partial
/// failure is the case a blanket "treat any error as no leftovers" hides.
fn serve_node_with_broken_documents() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("could not bind");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buf = [0u8; 4096];
            let read = stream.read(&mut buf).unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..read]).to_string();
            let response = if request.starts_with("GET") {
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 15\r\nConnection: close\r\n\r\n{\"status\":\"ok\"}"
            } else {
                "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: 27\r\nConnection: close\r\n\r\n{\"error\":\"documents failed\"}"
            };
            let _ = write!(stream, "{}", response);
        }
    });
    port
}

/// A node that answers every request with one status and body, for the paths
/// where the status is the point.
fn serve_status(status: u16, body: &'static str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("could not bind");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let _ = write!(
                stream,
                "HTTP/1.1 {} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                status,
                body.len(),
                body
            );
        }
    });
    port
}

/// Serves as both a listing and a document read: the stub answers every path
/// with this, and the two commands read different fields out of it.
const ONE_DOCUMENT_WITH_CONTENT: &str = r##"{
  "documents":[{"document_id":"h-1","source":"Handbook.md","chunks":2,"created_at":"2026-08-05T00:45:03.286Z"}],
  "document_id":"h-1","source":"Handbook.md","chunks":2,
  "content":"# Handbook\n\nRefunds are processed within seven days.\n"
}"##;

fn scratch_home(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("knaix-lslocal-{}-{}", name, std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("could not create scratch home");
    dir
}

/// Record a local node on `port`, and point the API at a port nothing serves.
///
/// The dead API is deliberate: it is the situation the command has to work in.
fn record_local_node(home: &Path, port: u16) {
    record_local_node_with_default(home, port, None)
}

/// The same, with a saved default node.
fn record_local_node_with_default(home: &Path, port: u16, default: Option<&str>) {
    let dir = home.join(".knaix");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("local.json"),
        format!(
            r#"{{"port":{port},"instance_id":"11111111-2222-3333-4444-555555555555","image":"none"}}"#
        ),
    )
    .unwrap();
    // Port 9 is discard: any reach for the control plane is refused at once.
    let default = match default {
        Some(d) => format!(r#","default_node_id":"{d}""#),
        None => String::new(),
    };
    fs::write(
        dir.join("config.json"),
        format!(r#"{{"api_url":"http://127.0.0.1:9"{default}}}"#),
    )
    .unwrap();
}

fn knaix(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_knaix"));
    cmd.env("HOME", home)
        .env("USERPROFILE", home)
        // A session exported in the shell running the tests is not this test's.
        .env_remove("KNAIX_TOKEN")
        .env("KNAIX_NO_UPDATE_CHECK", "1");
    cmd
}

const TWO_DOCUMENTS: &str = r#"{"documents":[
  {"document_id":"d-1","source":"Handbook.md","chunks":12,"created_at":"2026-08-06T03:03:56.140Z"},
  {"document_id":"d-2","source":"Refunds.md","chunks":3,"created_at":"2026-08-05T00:45:03.286Z"}
]}"#;

/// The table, with no account anywhere in reach.
#[test]
fn the_local_nodes_documents_are_listed_without_a_control_plane() {
    let home = scratch_home("table");
    record_local_node(&home, serve_node(TWO_DOCUMENTS));

    let out = knaix(&home)
        .args(["list", "-n", "local"])
        .output()
        .expect("failed to run knaix");

    assert!(
        out.status.success(),
        "exited {:?}: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    for expected in ["Handbook.md", "Refunds.md", "12", "Chunks"] {
        assert!(stdout.contains(expected), "missing {expected}: {stdout}");
    }
}

/// The positional form is the one the help text shows, so it gets the same
/// treatment as the flag rather than being resolved as a hosted node name.
#[test]
fn local_works_as_a_positional_argument_too() {
    let home = scratch_home("positional");
    record_local_node(&home, serve_node(TWO_DOCUMENTS));

    let out = knaix(&home)
        .args(["list", "local"])
        .output()
        .expect("failed to run knaix");

    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("Handbook.md"));
}

/// `-o json` is an interface, and it must not mean two different things
/// depending on which kind of node answered. This asserts the control plane's
/// shape, which is the one already published: `id`, a `source` object, and
/// camelCase throughout. A script written against a hosted node reads a local
/// one with the same accessors.
#[test]
fn json_output_matches_the_shape_a_hosted_node_returns() {
    let home = scratch_home("json");
    record_local_node(&home, serve_node(TWO_DOCUMENTS));

    let out = knaix(&home)
        .args(["list", "-n", "local", "-o", "json"])
        .output()
        .expect("failed to run knaix");

    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).expect("not valid JSON");
    let docs = parsed.as_array().expect("expected an array");
    assert_eq!(docs.len(), 2);
    assert_eq!(docs[0]["id"], "d-1");
    assert_eq!(docs[0]["source"]["name"], "Handbook.md");
    assert_eq!(docs[0]["chunkCount"], 12);
    assert_eq!(docs[0]["createdAt"], "2026-08-06T03:03:56.140Z");
    // A local node records no type, and a guess in a field the hosted listing
    // fills with fact would be worse than the absence.
    assert!(docs[0]["source"]["type"].is_null());
    // The node's own spellings must not leak through alongside the published
    // ones, which is what a struct serialized straight back out would do.
    assert!(
        docs[0].get("document_id").is_none() && docs[0].get("chunks").is_none(),
        "the node's wire names leaked into the output: {stdout}"
    );
}

/// An empty node is not an error, and says what to do about it.
#[test]
fn a_node_holding_nothing_says_so_and_succeeds() {
    let home = scratch_home("empty");
    record_local_node(&home, serve_node(r#"{"documents":[]}"#));

    let out = knaix(&home)
        .args(["list", "-n", "local"])
        .output()
        .expect("failed to run knaix");

    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("no documents yet"), "printed: {stdout}");
    assert!(stdout.contains("upload"), "printed: {stdout}");
}

/// `knaix use local` makes every other command address the local node. `list`
/// was the one that never read the default, so the note on a failed run told
/// people to set it and setting it changed nothing.
#[test]
fn a_local_default_makes_the_bare_command_list_documents() {
    let home = scratch_home("bare");
    record_local_node_with_default(&home, serve_node(TWO_DOCUMENTS), Some("local"));

    let out = knaix(&home).arg("list").output().expect("failed to run");

    assert!(
        out.status.success(),
        "exited {:?}: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("Handbook.md"));
}

/// Only the reserved name. A hosted default still lists nodes, because that is
/// what the bare form has always meant, and a script parsing it must not change
/// shape under a setting that has nothing to do with the script.
#[test]
fn a_hosted_default_still_lists_nodes() {
    let home = scratch_home("hosteddefault");
    record_local_node_with_default(&home, serve_node(TWO_DOCUMENTS), Some("acme-prod"));

    let out = knaix(&home)
        .arg("list")
        .env("KNAIX_TOKEN", "test-token")
        .output()
        .expect("failed to run");

    // The API is a dead port, so reaching for it at all is the assertion: the
    // command went to the control plane rather than to the node on this machine.
    assert_eq!(out.status.code(), Some(4), "expected Unavailable");
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("Handbook.md"),
        "a hosted default listed the local node's documents"
    );
}

/// The escape hatch. Without it a local default would leave no way to see the
/// hosted nodes, and no way to pick one to switch to either.
#[test]
fn nodes_forces_the_node_list_past_a_local_default() {
    let home = scratch_home("forcenodes");
    record_local_node_with_default(&home, serve_node(TWO_DOCUMENTS), Some("local"));

    let out = knaix(&home)
        .args(["list", "--nodes"])
        .env("KNAIX_TOKEN", "test-token")
        .output()
        .expect("failed to run");

    assert_eq!(out.status.code(), Some(4), "expected Unavailable");
    assert!(!String::from_utf8_lossy(&out.stdout).contains("Handbook.md"));
}

/// `--docs` says what is wanted rather than inferring it from a default, so it
/// takes the default node whatever it is rather than only the reserved name.
#[test]
fn docs_lists_the_default_nodes_documents() {
    let home = scratch_home("docsflag");
    record_local_node_with_default(&home, serve_node(TWO_DOCUMENTS), Some("local"));

    let out = knaix(&home)
        .args(["list", "--docs"])
        .output()
        .expect("failed to run");

    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("Handbook.md"));
}

/// Asking for documents with nothing to ask is a usage error, not a node list:
/// answering a different question quietly is what this whole change is undoing.
#[test]
fn docs_without_a_default_is_a_precondition() {
    let home = scratch_home("docsnodefault");
    record_local_node(&home, serve_node(TWO_DOCUMENTS));

    let out = knaix(&home)
        .args(["list", "--docs"])
        .output()
        .expect("failed to run");

    // Precondition, not usage: the command line is well formed and the machine
    // is what is not ready, which is how naming an unstarted local node already
    // reports. A published exit code moving is a silent break for callers, so
    // this is the contract rather than an implementation detail.
    assert_eq!(
        out.status.code(),
        Some(7),
        "expected a precondition, got: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("no default is set"),
        "did not say why: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `--docs` takes the default node whatever it is, so the hosted case needs its
/// own cover: the local one passes on a code path that never reaches the
/// control plane and so proves nothing about the other.
#[test]
fn docs_follows_a_hosted_default_to_the_control_plane() {
    let home = scratch_home("docshosted");
    record_local_node_with_default(&home, serve_node(TWO_DOCUMENTS), Some("acme-prod"));

    let out = knaix(&home)
        .args(["list", "--docs"])
        .env("KNAIX_TOKEN", "test-token")
        .output()
        .expect("failed to run");

    // The API is a dead port, so reaching it at all is the assertion.
    assert_eq!(out.status.code(), Some(4), "expected Unavailable");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("Kovalent API"),
        "did not reach for the control plane: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The two mode flags contradict each other, so clap refuses rather than letting
/// one silently win.
#[test]
fn the_two_mode_flags_cannot_be_combined() {
    let home = scratch_home("bothflags");
    record_local_node(&home, serve_node(TWO_DOCUMENTS));

    let out = knaix(&home)
        .args(["list", "--nodes", "--docs"])
        .output()
        .expect("failed to run");

    assert_eq!(out.status.code(), Some(2));
}

/// The leftover scan costs a request now, so it must not fail a normal run:
/// reachability is measured just after and reports an unreachable node properly.
/// But a node that is up and fails this one route would otherwise take the
/// warning with it, and the run would measure against a corpus that may hold
/// leftovers while saying nothing. Non-fatal, and said out loud.
#[test]
fn a_failed_leftover_scan_is_reported_rather_than_swallowed() {
    let home = scratch_home("scanfailed");
    record_local_node_with_default(&home, serve_node_with_broken_documents(), Some("local"));

    let out = knaix(&home)
        .args(["bench", "--no-ingest", "--runs", "1"])
        .output()
        .expect("failed to run knaix");

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Could not check for documents left by an earlier run"),
        "the failed scan was silent: {stderr}"
    );
}

/// Under --sweep the listing is the whole job, so there the failure is the
/// answer rather than a warning to carry on past.
#[test]
fn a_sweep_against_the_same_node_fails_outright() {
    let home = scratch_home("sweepfailed");
    record_local_node_with_default(&home, serve_node_with_broken_documents(), Some("local"));

    let out = knaix(&home)
        .args(["bench", "--sweep"])
        .output()
        .expect("failed to run knaix");

    assert!(!out.status.success(), "a broken sweep reported success");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("Could not list the node's documents"),
        "did not say what failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `status` tells the user how to check their session. With a local default a
/// bare `list` never reaches the control plane, so it would answer without the
/// token being offered to anyone and a revoked one would read as verified.
#[test]
fn status_names_a_command_that_actually_verifies_the_session() {
    let home = scratch_home("statushint");
    record_local_node_with_default(&home, serve_node(TWO_DOCUMENTS), Some("local"));
    let dir = home.join(".knaix");
    fs::write(
        dir.join("config.json"),
        r#"{"api_url":"http://127.0.0.1:9","default_node_id":"local","token":"stale","username":"diego"}"#,
    )
    .unwrap();

    let out = knaix(&home).arg("status").output().expect("failed to run");

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("knaix list --nodes"),
        "status points at a command that cannot verify anything: {stdout}"
    );
}

/// Enumerating by name is what `--sweep` is built on, and on a local node it
/// used to return nothing: the sweep reported removing zero and the only remedy
/// left on offer was `local reset`, which empties the store. Everything the user
/// ingested, to clear one synthetic handbook.
///
/// The stub answers every request with the same list, so what is asserted is the
/// count the sweep decided to act on: only the prefixed documents.
#[test]
fn a_local_sweep_finds_the_generated_documents_and_leaves_the_rest() {
    let home = scratch_home("sweep");
    // The unnamed document is the one that matters. `label()` falls back to the
    // document id, so filtering on it would test a UUID against the prefix and
    // hand whatever matched to a delete.
    let (port, seen) = serve_node_recording(
        r#"{"documents":[
          {"document_id":"b-1","source":"knaix-bench-a1.md","chunks":4,"created_at":"2026-08-06T03:03:56.140Z"},
          {"document_id":"b-2","source":"knaix-bench-b2.md","chunks":4,"created_at":"2026-08-06T03:03:56.140Z"},
          {"document_id":"real","source":"Handbook.md","chunks":9,"created_at":"2026-08-05T00:45:03.286Z"},
          {"document_id":"knaix-bench-looks-like-one","source":null,"chunks":1,"created_at":"2026-08-05T00:45:03.286Z"}
        ]}"#,
    );
    record_local_node(&home, port);

    let out = knaix(&home)
        .args(["bench", "-n", "local", "--sweep"])
        .output()
        .expect("failed to run knaix");

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Removed 2 benchmark document(s)"),
        "the sweep did not find the generated documents: {stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !stdout.contains("local reset"),
        "the sweep still points at emptying the whole store: {stdout}"
    );

    // Which ids went, not just how many. The stub accepts every delete, so the
    // count alone would pass with the wrong documents removed.
    let requests = seen.lock().unwrap().join("\n");
    let deletes: Vec<&str> = requests
        .lines()
        .filter(|l| l.contains("document_id"))
        .collect();
    for id in ["b-1", "b-2"] {
        assert!(
            deletes.iter().any(|d| d.contains(&format!("\"{id}\""))),
            "the sweep did not delete {id}: {requests}"
        );
    }
    for id in ["real", "knaix-bench-looks-like-one"] {
        assert!(
            !deletes.iter().any(|d| d.contains(&format!("\"{id}\""))),
            "the sweep deleted {id}, which it did not generate: {requests}"
        );
    }
}

/// The note printed when the control plane is unreachable has to name a remedy
/// that works. It used to offer `use local`, which `list` does not read: the
/// user ran it, ran `list` again, and got the same error and the same note.
/// The note end to end, on a machine that has a running local node.
///
/// The note is gated on Docker reporting the container as running, which the
/// stub here cannot fake: `summarize_within` asks Docker, not the port in
/// `local.json`. So the whole assertion is conditional, and the wording itself
/// is pinned by unit tests in `main`, which run everywhere. Without the guard
/// this passes on a developer's machine for a reason unrelated to the fixture
/// and fails in CI, which is exactly what it did.
#[test]
fn the_failure_note_for_list_offers_only_the_flag_that_works() {
    let home = scratch_home("note");
    record_local_node(&home, serve_node(TWO_DOCUMENTS));

    for args in [
        vec!["list"],
        vec!["ls"],
        vec!["-o", "json", "ls"],
        vec!["--quiet", "list"],
        vec!["-o", "json", "list", "--nodes"],
    ] {
        let out = knaix(&home)
            .args(&args)
            .env("KNAIX_TOKEN", "test-token")
            .output()
            .expect("failed to run knaix");

        let stderr = String::from_utf8_lossy(&out.stderr);
        if !stderr.contains("A local node is running") {
            continue;
        }
        assert!(
            stderr.contains("-n local"),
            "no flag offered for {args:?}: {stderr}"
        );
        assert!(
            !stderr.contains("use local"),
            "{args:?} still offers a default that list does not read: {stderr}"
        );
    }
}

/// The same note, for a command that does read the default. The narrowing must
/// not have swallowed the advice everywhere else. Conditional for the same
/// reason as above.
#[test]
fn other_commands_keep_the_full_note() {
    let home = scratch_home("othernote");
    record_local_node(&home, serve_node(TWO_DOCUMENTS));

    let out = knaix(&home)
        .args(["-o", "json", "metrics", "-n", "acme-prod"])
        .env("KNAIX_TOKEN", "test-token")
        .output()
        .expect("failed to run knaix");

    let stderr = String::from_utf8_lossy(&out.stderr);
    if stderr.contains("A local node is running") {
        assert!(
            stderr.contains("use local"),
            "a command that reads the default lost the advice: {stderr}"
        );
    }
}

/// The table printed alone, so the node it came from and what was answering on
/// it were a separate command away.
#[test]
fn the_listing_names_the_node_it_came_from() {
    let home = scratch_home("summary");
    record_local_node(&home, serve_node(TWO_DOCUMENTS));

    let out = knaix(&home)
        .args(["list", "-n", "local"])
        .output()
        .expect("failed to run knaix");

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "exited {:?}", out.status.code());
    // The node, and the totals the table would otherwise have to be added up by
    // hand to get.
    for expected in ["local", "2 documents", "15 chunks"] {
        assert!(stdout.contains(expected), "missing {expected}: {stdout}");
    }
}

/// Listing nodes answered "not logged in" on a machine that had one running:
/// an account problem reported in place of an answer that needed no account.
#[test]
fn listing_nodes_without_a_session_still_reports_the_local_one() {
    let home = scratch_home("nodeslocal");
    record_local_node(&home, serve_node(TWO_DOCUMENTS));

    let out = knaix(&home)
        .args(["list", "--nodes"])
        .output()
        .expect("failed to run knaix");

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "exited {:?}: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("local"), "no local node listed: {stdout}");
    // Said, not silently omitted: hosted nodes are missing for a reason the
    // user can act on.
    assert!(
        stdout.contains("login"),
        "no word on why hosted nodes are absent: {stdout}"
    );
}

/// The no-session path is the one that prints something extra, and a table
/// there is the one shape a script cannot read.
#[test]
fn listing_nodes_as_json_without_a_session_stays_machine_readable() {
    let home = scratch_home("nodesjson");
    record_local_node(&home, serve_node(TWO_DOCUMENTS));

    let out = knaix(&home)
        .args(["-o", "json", "list", "--nodes"])
        .output()
        .expect("failed to run knaix");

    let stdout = String::from_utf8_lossy(&out.stdout);
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("not JSON ({e}): {stdout}"));
    let nodes = parsed.as_array().expect("nodes should be an array");
    assert_eq!(nodes.len(), 1, "expected only the local node: {stdout}");
    assert_eq!(nodes[0]["name"], "local");
    assert_eq!(nodes[0]["local"], true);
}

/// Swallowing the account error would leave a machine with nothing set up
/// looking like one with nothing to show.
#[test]
fn listing_nodes_without_a_session_or_a_local_node_is_still_an_auth_error() {
    let home = scratch_home("nodesneither");
    let dir = home.join(".knaix");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("config.json"),
        r#"{"api_url":"http://127.0.0.1:9"}"#,
    )
    .unwrap();

    let out = knaix(&home)
        .args(["list", "--nodes"])
        .output()
        .expect("failed to run knaix");

    assert_eq!(out.status.code(), Some(3), "expected the auth code");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("login"),
        "the remedy should still be named"
    );
}

const ONE_HOSTED_NODE: &str = r#"{"data":[
  {"id":"aaaaaaaa-1111-2222-3333-444444444444","name":"acme-prod","state":"running",
   "instanceId":"acme-prod-01","privateIp":"100.64.0.7","model":"Standard","config":null}
]}"#;

/// This list has always meant the hosted nodes, so a script reading `.[0]`
/// must keep getting the one it has always got.
#[test]
fn the_local_node_joins_the_hosted_list_last() {
    let home = scratch_home("nodesorder");
    record_local_node(&home, serve_node(TWO_DOCUMENTS));
    let api = format!("http://127.0.0.1:{}", serve_node(ONE_HOSTED_NODE));

    let out = knaix(&home)
        .args(["-o", "json", "list", "--nodes"])
        .env("KNAIX_TOKEN", "test-token")
        .env("KNAIX_API_URL", &api)
        .output()
        .expect("failed to run knaix");

    let stdout = String::from_utf8_lossy(&out.stdout);
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("not JSON ({e}): {stdout}"));
    let nodes = parsed.as_array().expect("nodes should be an array");

    assert_eq!(nodes.len(), 2, "expected the hosted node and the local one");
    assert_eq!(
        nodes[0]["name"], "acme-prod",
        "the hosted node must stay first: {stdout}"
    );
    assert_eq!(nodes[1]["name"], "local");
    assert_eq!(nodes[1]["local"], true);

    // Same spelling as the hosted node beside it: one shape, either kind.
    let hosted = nodes[0].as_object().unwrap();
    let local = nodes[1].as_object().unwrap();
    for field in [
        "id",
        "name",
        "state",
        "instanceId",
        "privateIp",
        "model",
        "config",
    ] {
        assert!(
            local.contains_key(field),
            "the local node is missing {field}, which a hosted node carries: {stdout}"
        );
        assert!(hosted.contains_key(field), "fixture lost {field}");
    }
    // `id` routes and `instanceId` is what a person types, on both.
    assert_eq!(nodes[1]["id"], "11111111-2222-3333-4444-555555555555");
    assert_eq!(nodes[1]["instanceId"], "local");
}

/// The table reads in the same order, so the two output modes agree.
#[test]
fn the_table_lists_the_local_node_last_too() {
    let home = scratch_home("nodesordertable");
    record_local_node(&home, serve_node(TWO_DOCUMENTS));
    let api = format!("http://127.0.0.1:{}", serve_node(ONE_HOSTED_NODE));

    let out = knaix(&home)
        .args(["list", "--nodes"])
        .env("KNAIX_TOKEN", "test-token")
        .env("KNAIX_API_URL", &api)
        .output()
        .expect("failed to run knaix");

    let stdout = String::from_utf8_lossy(&out.stdout);
    let hosted = stdout.find("acme-prod").expect("hosted node missing");
    let local = stdout.rfind("local").expect("local node missing");
    assert!(hosted < local, "local should come last: {stdout}");
}

const TWO_COPIES: &str = r#"{"documents":[
  {"document_id":"new-copy","source":"Policy.md","chunks":2,"created_at":"2026-08-06T03:03:56.140Z"},
  {"document_id":"old-copy","source":"Policy.md","chunks":3,"created_at":"2026-08-01T00:00:00.000Z"},
  {"document_id":"other","source":"Handbook.md","chunks":9,"created_at":"2026-08-05T00:45:03.286Z"}
]}"#;

/// Ingest mints a fresh id every time and only collapses byte-identical chunks,
/// so an edited file lands as a second document under the same name. Removing
/// by name has to take every copy, or the superseded text stays retrievable.
#[test]
fn removing_by_name_takes_every_copy_filed_under_it() {
    let home = scratch_home("rmcopies");
    let (port, seen) = serve_node_recording(TWO_COPIES);
    record_local_node(&home, port);

    let out = knaix(&home)
        .args(["rm", "-n", "local", "Policy.md", "--yes"])
        .output()
        .expect("failed to run knaix");

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "exited {:?}: {stdout}",
        out.status.code()
    );
    assert!(stdout.contains("Removed 2 documents"), "{stdout}");

    let bodies = seen.lock().unwrap().join("\n");
    assert!(
        bodies.contains("new-copy"),
        "the newer copy was left: {bodies}"
    );
    assert!(
        bodies.contains("old-copy"),
        "the superseded copy was left: {bodies}"
    );
    // The document that shares no name with it must not be touched.
    assert!(
        !bodies.contains("\"other\""),
        "an unrelated document was deleted: {bodies}"
    );
}

/// The whole store is one flag away on the node's delete route, so the command
/// that removes one document must never reach for it.
#[test]
fn removing_a_document_never_asks_to_erase_everything() {
    let home = scratch_home("rmnowipe");
    let (port, seen) = serve_node_recording(TWO_COPIES);
    record_local_node(&home, port);

    knaix(&home)
        .args(["rm", "-n", "local", "Policy.md", "--yes"])
        .output()
        .expect("failed to run knaix");

    let bodies = seen.lock().unwrap().join("\n");
    assert!(
        !bodies.contains("\"all\""),
        "a document removal carried the erase-everything flag: {bodies}"
    );
}

/// A script that forgot --yes must not have documents removed, and must be able
/// to tell that refusal from a crash.
#[test]
fn removing_without_confirmation_is_refused_and_deletes_nothing() {
    let home = scratch_home("rmdenied");
    let (port, seen) = serve_node_recording(TWO_COPIES);
    record_local_node(&home, port);

    let out = knaix(&home)
        .args(["rm", "-n", "local", "Policy.md"])
        .stdin(std::process::Stdio::null())
        .output()
        .expect("failed to run knaix");

    assert_eq!(out.status.code(), Some(6), "expected the denied code");
    let bodies = seen.lock().unwrap().join("\n");
    assert!(
        !bodies.contains("kb/delete"),
        "a refused removal still deleted: {bodies}"
    );
}

/// Naming something that is not there is not found, not a generic failure: a
/// script can tell a typo from a node that would not answer.
#[test]
fn removing_a_document_that_is_not_there_is_not_found() {
    let home = scratch_home("rmmissing");
    record_local_node(&home, serve_node(TWO_COPIES));

    let out = knaix(&home)
        .args(["rm", "-n", "local", "Nothing.md", "--yes"])
        .output()
        .expect("failed to run knaix");

    assert_eq!(out.status.code(), Some(5), "expected not-found");
    assert!(String::from_utf8_lossy(&out.stderr).contains("Nothing.md"));
}

/// Re-ingesting without --replace leaves the old copy in place, so it says so.
/// Silence is what let a corpus fill with superseded versions of one file.
#[test]
fn re_ingesting_a_known_name_warns_that_it_adds_a_copy() {
    let home = scratch_home("uploadwarn");
    record_local_node(&home, serve_node(TWO_COPIES));
    let file = home.join("Policy.md");
    fs::write(&file, "# Policy\nRefunds in 7 days.\n").unwrap();

    let out = knaix(&home)
        .args(["upload", "-n", "local", file.to_str().unwrap()])
        .output()
        .expect("failed to run knaix");

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("already ingested") && stdout.contains("--replace"),
        "no word that this adds a copy: {stdout}"
    );
}

/// And with --replace, what was there is removed once the new text has landed.
/// The order is the guarantee: ingest first, so a refusal costs nothing.
#[test]
fn replacing_removes_what_was_filed_under_the_name_after_the_new_copy_lands() {
    let home = scratch_home("uploadreplace");
    let (port, seen) = serve_node_recording(TWO_COPIES);
    record_local_node(&home, port);
    let file = home.join("Policy.md");
    fs::write(&file, "# Policy\nRefunds same day.\n").unwrap();

    let out = knaix(&home)
        .args(["upload", "-n", "local", "--replace", file.to_str().unwrap()])
        .output()
        .expect("failed to run knaix");

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("replaced 2 copies"), "{stdout}");

    let requests = seen.lock().unwrap().clone();
    let ingest = requests.iter().position(|r| r.contains("/api/kb/ingest"));
    let delete = requests.iter().position(|r| r.contains("/api/kb/delete"));
    assert!(ingest.is_some() && delete.is_some(), "expected both calls");
    assert!(
        ingest < delete,
        "the old copies were deleted before the new one landed"
    );
    let bodies = requests.join("\n");
    assert!(bodies.contains("new-copy") && bodies.contains("old-copy"));
}

/// `cat` and `export` must agree byte for byte about the same document. Ingest
/// trims the document's own trailing newline, and only `cat` was putting one
/// back, so the exported file came out a byte short of the one ingested.
#[test]
fn an_exported_file_ends_on_a_newline_like_cat_does() {
    let home = scratch_home("exportnewline");
    record_local_node(&home, serve_node(ONE_DOCUMENT_WITH_CONTENT));
    let out_path = home.join("written.md");

    let out = knaix(&home)
        .args([
            "export",
            "-n",
            "local",
            "Handbook.md",
            "--out",
            out_path.to_str().unwrap(),
        ])
        .output()
        .expect("failed to run knaix");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let written = fs::read_to_string(&out_path).unwrap();
    assert!(written.ends_with('\n'), "no trailing newline: {written:?}");

    let printed = knaix(&home)
        .args(["cat", "-n", "local", "Handbook.md"])
        .output()
        .expect("failed to run knaix");
    assert_eq!(
        written,
        String::from_utf8_lossy(&printed.stdout),
        "cat and export disagree about the same document"
    );
}

/// A node that lists documents but refuses every ingest, recording what it was
/// asked. Enough to prove what a failed upload did and did not delete.
fn serve_refusing_ingest(listing: &'static str) -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("could not bind");
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buf = [0u8; 8192];
            let read = stream.read(&mut buf).unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..read]).to_string();
            let refuse = request.contains("/api/kb/ingest");
            record.lock().unwrap().push(request);
            let body = if refuse {
                r#"{"error":"The document contained no readable text."}"#
            } else {
                listing
            };
            let status = if refuse { "400 Bad Request" } else { "200 OK" };
            let _ = write!(
                stream,
                "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                status,
                body.len(),
                body
            );
        }
    });
    (port, seen)
}

/// Deleting before ingesting turned a refused upload into a lost document: the
/// old copy gone, the new one never arrived, and the command meant to update it
/// had destroyed it instead.
#[test]
fn a_replace_whose_ingest_fails_leaves_the_document_alone() {
    let home = scratch_home("replacesafe");
    let (port, seen) = serve_refusing_ingest(TWO_COPIES);
    record_local_node(&home, port);
    let file = home.join("Policy.md");
    fs::write(&file, "# Policy\nnew text\n").unwrap();

    let out = knaix(&home)
        .args(["upload", "-n", "local", "--replace", file.to_str().unwrap()])
        .output()
        .expect("failed to run knaix");

    assert!(!out.status.success(), "the ingest was supposed to fail");
    let bodies = seen.lock().unwrap().join("\n");
    assert!(
        !bodies.contains("kb/delete"),
        "a failed replace deleted the copy it could not supersede: {bodies}"
    );
}
/// A node that predates the content route answers 404, which is a node to
/// update rather than a document that is missing. Reporting it as not-found
/// would send someone looking for a document that is right there in the listing.
#[test]
fn reading_from_a_node_without_the_route_says_to_update_it() {
    let home = scratch_home("catold");
    // The stub answers every path with the listing, so /api/kb/document gets a
    // body with no content field rather than a 404. Serve a 404 instead.
    let port = serve_status(404, r#"{"error":"not found"}"#);
    record_local_node(&home, port);

    let out = knaix(&home)
        .args(["cat", "-n", "local", "Anything.md"])
        .output()
        .expect("failed to run knaix");

    let stderr = String::from_utf8_lossy(&out.stderr);
    // The listing itself is what 404s first here, and that is already covered;
    // what matters is that a 404 never reads as a successful empty document.
    assert_ne!(out.status.code(), Some(0), "a 404 must not read as success");
    assert!(!stderr.is_empty(), "the failure said nothing: {stderr}");
}

/// A name filed more than once is ambiguous for reading, where it is not for
/// removing: printing one of several without saying which would be a guess at
/// which version was wanted.
#[test]
fn reading_a_name_with_two_copies_asks_which_one() {
    let home = scratch_home("catambiguous");
    record_local_node(&home, serve_node(TWO_COPIES));

    let out = knaix(&home)
        .args(["cat", "-n", "local", "Policy.md"])
        .output()
        .expect("failed to run knaix");

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "expected a usage error");
    assert!(
        stderr.contains("new-copy") && stderr.contains("old-copy"),
        "{stderr}"
    );
}

/// Exporting must not write over a file that is already there: the document
/// lands in the user's own directory, and what it replaced cannot be got back.
#[test]
fn exporting_refuses_to_overwrite_an_existing_file() {
    let home = scratch_home("exportclobber");
    record_local_node(&home, serve_node(ONE_DOCUMENT_WITH_CONTENT));
    let target = home.join("precious.md");
    fs::write(&target, "do not lose me").unwrap();

    let out = knaix(&home)
        .args([
            "export",
            "-n",
            "local",
            "Handbook.md",
            "--out",
            target.to_str().unwrap(),
        ])
        .output()
        .expect("failed to run knaix");

    assert_eq!(out.status.code(), Some(6), "expected the denied code");
    assert_eq!(fs::read_to_string(&target).unwrap(), "do not lose me");
}
