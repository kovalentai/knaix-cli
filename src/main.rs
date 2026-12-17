mod api;
mod ask;
mod bench;
mod brand;
mod config;
mod context;
mod device;
mod diagnostics;
mod doctor;
mod exit;
mod fs_util;
mod hardware;
mod keys;
mod local;
mod login;
mod markdown;
mod mcp;
mod model_server;
mod node_enroll;
mod nodes;
mod pool;
mod project;
mod redact;
mod repl;
mod report;
mod selftest;
mod service;
mod shell;
mod start;
mod stdin_arg;
#[cfg(test)]
mod testing;
mod top;
mod trace;
mod update;
mod upload_filter;
mod verify;

use anyhow::{anyhow, Context, Result};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use colored::*;
use exit::WithCode;
use nodes::KnaixContext;
use std::sync::OnceLock;

/// The subcommand this process is running, by its canonical name.
///
/// Recorded once the command line is parsed, so the failure note in `main` can
/// tell which command failed without guessing at an argument position.
static SUBCOMMAND: OnceLock<String> = OnceLock::new();

/// The canonical subcommand on a command line, aliases resolved.
///
/// Asked of clap rather than read off a position, because `-o` and `-q` are
/// global and may come first: taking the second argument reported `knaix -o
/// json ls` as `-o`, which then took the branch meant for other commands.
fn subcommand_of(matches: &clap::ArgMatches) -> Option<String> {
    matches.subcommand_name().map(str::to_string)
}

/// What to suggest when the control plane is out of reach and a local node is up.
///
/// `list` names what to list rather than acting on a default, so offering `use
/// local` there sent people to a command that changes nothing about the one
/// that just failed, and left them running it again to the same error and the
/// same note.
fn local_node_remedy(subcommand: &str) -> String {
    if subcommand == "list" {
        format!("Add {} to list its documents.", "-n local".cyan())
    } else {
        format!(
            "Add {} to reach it, or run {} to make it the default.",
            "-n local".cyan(),
            brand::cmd("use local")
        )
    }
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum OutputFormat {
    Text,
    Json,
}

impl OutputFormat {
    fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Json => "json",
        }
    }
}

#[derive(Parser)]
#[clap(name = "knaix")]
#[clap(about = "The Kovalent command line: ingest documents into a private AI node and ask questions of them, locally or hosted", long_about = None)]
struct Cli {
    /// Output format (text or json)
    #[clap(short = 'o', long = "output", value_enum, default_value_t = OutputFormat::Text, global = true)]
    pub output: OutputFormat,

    /// Suppress progress and commentary; results and errors still print
    #[clap(short = 'q', long, global = true, conflicts_with = "verbose")]
    pub quiet: bool,

    /// Show engineering detail (endpoints, checksums, timings) on stderr
    #[clap(long, global = true)]
    pub verbose: bool,

    /// Override the active named context for this invocation (also KNAIX_CONTEXT)
    #[clap(long, global = true, value_name = "NAME")]
    pub context: Option<String>,

    /// Override the config/state directory instead of ~/.knaix (also KNAIX_CONFIG_DIR)
    #[clap(long, global = true, value_name = "DIR")]
    pub config_dir: Option<std::path::PathBuf>,

    /// Ignore any .knaix.toml project file in this directory or above
    #[clap(long, global = true)]
    pub no_project: bool,

    /// Print version information
    #[clap(short = 'v', short_alias = 'V', long)]
    pub version: bool,

    #[clap(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Guided first-run: start a node, ingest a file/folder/URL, and get a cited answer
    Start {
        /// Optional file, folder, or http(s) URL to ingest right away
        #[clap(value_name = "PATH_OR_URL")]
        source: Option<String>,

        /// The node to use (defaults to local, starting it if needed)
        #[clap(short = 'n', long = "node-id", alias = "node")]
        node_id: Option<String>,

        /// Ask this question right after ingestion instead of prompting
        #[clap(long)]
        question: Option<String>,

        /// Allow ingesting files that match sensitive-file or secret rules
        #[clap(long)]
        allow_secrets: bool,

        /// Run the local node natively without Docker or Podman (default)
        #[clap(long, conflicts_with_all = ["container", "docker", "podman"])]
        native: bool,

        /// Run inside a container; use --container, --container=docker, or --container=podman
        #[clap(
            long,
            value_name = "RUNTIME",
            num_args = 0..=1,
            default_missing_value = "auto",
            require_equals = true,
            conflicts_with_all = ["native", "docker", "podman"]
        )]
        container: Option<String>,

        /// Run inside a Docker container (shorthand for --container=docker)
        #[clap(long, conflicts_with_all = ["native", "container", "podman"])]
        docker: bool,

        /// Run inside a Podman container (shorthand for --container=podman)
        #[clap(long, conflicts_with_all = ["native", "container", "docker"])]
        podman: bool,

        /// Automatically analyze hardware and configure the best fitting local model
        #[clap(long)]
        auto_model: bool,

        /// Skip confirmation prompts (for scripts and AWS EC2 user-data)
        #[clap(short = 'y', long)]
        yes: bool,
    },

    /// Log in to your Kovalent account (opens the browser)
    ///
    /// With --no-browser, signs in here instead: username, password, and the
    /// authenticator code if the account has MFA on. For a machine without a
    /// browser, or a dashboard that cannot serve the sign-in page.
    Login {
        /// Sign in in the terminal instead of the browser
        #[clap(long, conflicts_with = "token_stdin")]
        no_browser: bool,
        /// The username to sign in as (asked for when omitted; --no-browser only)
        #[clap(long, short = 'u', requires = "no_browser")]
        username: Option<String>,
        /// Read a session token from standard input for non-interactive CI/automation
        #[clap(long, conflicts_with = "no_browser")]
        token_stdin: bool,
    },

    /// Log out, removing the saved session from this machine
    Logout,

    /// List your hosted nodes, or the documents on one node ('local' works)
    ///
    /// With no node named, lists your hosted nodes. Where the default node is
    /// 'local', lists what that node holds instead: a machine set up for local
    /// work should not have to name it every time.
    #[clap(alias = "ls")]
    List {
        /// A node to list the documents of, instead of listing nodes
        #[clap(name = "NODE_ID")]
        node_id: Option<String>,

        /// The node to list, as a flag for symmetry with chat and upload
        #[clap(
            short = 'n',
            long = "node-id",
            alias = "node",
            conflicts_with = "NODE_ID"
        )]
        node: Option<String>,

        /// List your hosted nodes, whatever the default node is
        #[clap(long, conflicts_with_all = ["NODE_ID", "node", "docs"])]
        nodes: bool,

        /// List documents rather than nodes, on the default node if none is named
        #[clap(long)]
        docs: bool,
    },

    /// Set the default node for later commands ('local' for the local node)
    Use {
        /// The ID of the node to set as default
        node_id: String,
    },

    /// Write a .knaix.toml so this repo remembers its node and what to ingest
    Init {
        /// The node commands in this repo should address
        #[clap(short = 'n', long = "node-id", alias = "node")]
        node_id: Option<String>,

        /// Only ingest files matching these glob patterns (repeatable)
        #[clap(long)]
        include: Vec<String>,

        /// Skip files matching these glob patterns (repeatable)
        #[clap(long)]
        exclude: Vec<String>,

        /// Overwrite an existing .knaix.toml
        #[clap(long)]
        force: bool,
    },

    /// Ask a node one question and print the grounded answer
    Chat {
        /// The node to ask (falls back to the default)
        #[clap(short = 'n', long = "node-id", alias = "node")]
        node_id: Option<String>,

        /// The question to ask, or '-' to read it from standard input
        message: String,

        /// Answer in one or two sentences
        #[clap(long, conflicts_with = "detailed")]
        brief: bool,

        /// Answer thoroughly, with all relevant detail
        #[clap(long)]
        detailed: bool,

        /// How many passages to ground the answer in (local node)
        #[clap(short = 'k', long, value_name = "N")]
        k: Option<u32>,

        /// Ground the answer in this document rather than a search of the whole
        /// corpus, by filename. Repeatable (local node)
        #[clap(short = 'd', long = "doc", value_name = "NAME")]
        doc: Vec<String>,
    },

    /// Search a node's knowledge base directly without waiting for LLM synthesis
    Search {
        /// The search query (or '-' to read from standard input)
        query: String,

        /// The node to search (falls back to the default)
        #[clap(short = 'n', long = "node-id", alias = "node")]
        node_id: Option<String>,

        /// Number of passages to retrieve (1..=50, default 5)
        #[clap(short = 'k', long = "k", value_name = "N")]
        k: Option<u32>,

        /// Limit search to one or more documents (repeatable; name or document id)
        #[clap(short = 'd', long = "doc", value_name = "NAME")]
        docs: Vec<String>,

        /// Only show matches with a score at or above this threshold
        #[clap(long)]
        min_score: Option<f64>,

        /// Print full passage text instead of compact snippets
        #[clap(long)]
        full: bool,

        /// Skip cross-encoder reranking
        #[clap(long)]
        no_rerank: bool,
    },

    /// Ingest one or more files, directories, URLs, or stdin ('-') into a node
    Upload {
        /// The node to ingest into (falls back to the default)
        #[clap(short = 'n', long = "node-id", alias = "node")]
        node_id: Option<String>,

        /// Path(s) to files or directories, http(s) URL(s), or '-' for standard input
        #[clap(value_name = "PATH_OR_URL", required = true)]
        file_paths: Vec<String>,

        /// Name to file piped input or a single URL under (default for '-': stdin.md)
        #[clap(long)]
        name: Option<String>,

        /// Only ingest files matching these glob patterns (repeatable)
        #[clap(long)]
        include: Vec<String>,

        /// Skip files matching these glob patterns (repeatable)
        #[clap(long)]
        exclude: Vec<String>,

        /// Ingest everything, including build directories and unsupported types
        #[clap(long)]
        all: bool,

        /// Allow uploading sensitive filenames (e.g. .env, *.key) and files
        /// whose contents match secret patterns
        #[clap(long)]
        allow_secrets: bool,

        /// Replace what is already filed under the same name, instead of
        /// adding a second copy of it
        #[clap(long)]
        replace: bool,

        /// List what would be ingested without sending anything
        #[clap(long)]
        dry_run: bool,
    },

    /// Watch a directory and automatically sync changed documents into a node
    Watch {
        /// Directory to watch
        dir: String,

        /// The node to sync into (falls back to the default)
        #[clap(short = 'n', long = "node-id", alias = "node")]
        node_id: Option<String>,

        /// Only watch files matching these glob patterns (repeatable)
        #[clap(long)]
        include: Vec<String>,

        /// Skip files matching these glob patterns (repeatable)
        #[clap(long)]
        exclude: Vec<String>,

        /// Watch everything, including build directories and unsupported types
        #[clap(long)]
        all: bool,

        /// Allow syncing sensitive filenames and files whose contents match secret patterns
        #[clap(long)]
        allow_secrets: bool,

        /// Skip the initial sync and only ingest files that change from now on
        #[clap(long)]
        no_initial: bool,

        /// Add new copies instead of replacing existing documents with the same name
        #[clap(long)]
        no_replace: bool,

        /// Remove documents from the node when their local files are deleted while watching
        #[clap(long)]
        prune: bool,

        /// Poll interval in seconds (default 2)
        #[clap(long, default_value_t = 2, value_name = "SECS")]
        interval: u64,

        /// Report changes that would be synced without uploading anything
        #[clap(long)]
        dry_run: bool,
    },

    /// Print a document's contents
    ///
    /// Takes the name shown by 'knaix ls', or a document id. The text is
    /// written as it was ingested, so it pipes into anything.
    #[clap(alias = "show")]
    Cat {
        /// The node to read from (falls back to the default)
        #[clap(short = 'n', long = "node-id", alias = "node")]
        node_id: Option<String>,

        /// The document to print, by name or id
        #[clap(name = "DOCUMENT")]
        document: String,
    },

    /// Write a document (or the entire node corpus with --all) out to disk
    Export {
        /// The node to read from (falls back to the default)
        #[clap(short = 'n', long = "node-id", alias = "node")]
        node_id: Option<String>,

        /// The document to export, by name or id (omit when using --all)
        #[clap(name = "DOCUMENT", required_unless_present = "all")]
        document: Option<String>,

        /// Export every document on the node plus a SHA-256 manifest.json
        #[clap(long, conflicts_with = "DOCUMENT")]
        all: bool,

        /// Destination path (file for single doc; directory or .tar.gz archive for --all)
        #[clap(long, value_name = "PATH")]
        out: Option<String>,
    },

    /// Remove a document from a node's knowledge base
    ///
    /// Takes the name shown by 'knaix ls', or a document id. A name that was
    /// ingested more than once picks out every copy, and the count is stated
    /// before anything is removed.
    #[clap(alias = "remove", alias = "delete")]
    Rm {
        /// The node to remove from (falls back to the default)
        #[clap(short = 'n', long = "node-id", alias = "node")]
        node_id: Option<String>,

        /// The document to remove, by name or id
        #[clap(name = "DOCUMENT")]
        document: String,

        /// Skip the confirmation prompt
        #[clap(short = 'y', long)]
        yes: bool,
    },

    /// Show who is logged in, the default node, and the local node's state
    Status {
        /// Probe node readiness and exit 0 when healthy or 4 when unhealthy
        #[clap(long)]
        check: bool,

        /// With --check, wait until the target node becomes healthy (up to --timeout)
        #[clap(long, requires = "check")]
        wait: bool,

        /// Maximum seconds to wait with --check --wait (default: 30)
        #[clap(long, default_value_t = 30, requires = "check", value_name = "SECS")]
        timeout: u64,
    },

    /// Print CLI version, build target, and supported protocol versions
    Version,

    /// Manage API keys (kvk_) on a local or hosted node
    Keys {
        #[clap(subcommand)]
        action: keys::KeysAction,
    },

    /// Generate or install OS service units (systemd, launchd) and Kubernetes manifests
    Service {
        #[clap(subcommand)]
        action: service::ServiceAction,
    },

    /// Show the active user, context, API URL, and auth source (exits 3 when logged out)
    Whoami,

    /// Manage named environment contexts (prod, staging, local)
    Context {
        #[clap(subcommand)]
        action: ContextAction,
    },

    /// Show or change CLI configuration (API URL and optional custom CA bundle)
    Config {
        /// Set the API URL instead of showing it
        #[clap(long)]
        api_url: Option<String>,

        /// Path to a PEM CA certificate bundle for internal/enterprise PKI
        #[clap(long, conflicts_with = "clear_ca_cert")]
        ca_cert: Option<String>,

        /// Remove the saved custom CA certificate bundle path
        #[clap(long)]
        clear_ca_cert: bool,
    },

    /// Show a node's health and latency
    Metrics {
        /// The node to check (falls back to the default)
        node_id: Option<String>,

        /// The node to check, as a flag for symmetry with chat and upload
        #[clap(
            short = 'n',
            long = "node-id",
            alias = "node",
            conflicts_with = "node_id"
        )]
        node: Option<String>,
    },

    /// Show a node's logs
    Logs {
        /// The node to read (falls back to the default)
        node_id: Option<String>,

        /// The node to read, as a flag for symmetry with chat and upload
        #[clap(
            short = 'n',
            long = "node-id",
            alias = "node",
            conflicts_with = "node_id"
        )]
        node: Option<String>,

        /// Number of lines to retrieve (default: 50)
        #[clap(short, long, default_value = "50")]
        lines: usize,
    },

    /// Inspect or stream live A2A mesh telemetry traces from the control plane
    Trace {
        /// Stream live traces over Server-Sent Events until Ctrl-C
        #[clap(short = 'f', long)]
        follow: bool,

        /// Filter traces involving this node (matches source or target)
        #[clap(short = 'n', long = "node", alias = "node-id")]
        node: Option<String>,

        /// Filter traces by action (substring match)
        #[clap(long)]
        action: Option<String>,

        /// Maximum number of traces to display (default 50 for snapshot)
        #[clap(long, value_name = "N")]
        limit: Option<usize>,

        /// Skip replayed historical traces when streaming with --follow
        #[clap(long)]
        no_replay: bool,

        /// Only show traces at or after this time (e.g. 5m, 2h, 1d, or 2026-12-06T20:00:00Z)
        #[clap(long, value_name = "TIME")]
        since: Option<String>,
    },

    /// Watch every node live: status, load, peers, and the selected node's logs
    Top {
        /// Start with this node selected
        #[clap(short = 'n', long = "node-id", alias = "node")]
        node_id: Option<String>,

        /// Seconds between refreshes
        #[clap(long, default_value = "3")]
        interval: u64,

        /// Log lines to keep in the pane
        #[clap(short, long, default_value = "200")]
        lines: usize,
    },

    /// Start an interactive chat session with a node
    ///
    /// Answers stream as they are written, render as markdown, and list the
    /// passages they were grounded in. The flags below set where the session
    /// starts; the commands change it as you go.
    ///
    /// Session commands:
    ///   /help              Show the commands
    ///   /search <query>    Search the knowledge base without generating an answer
    ///   /source <n>        Print passage [n] from the last answer in full
    ///   /brief /normal /detailed
    ///                      How much detail answers carry
    ///   /k <n>             How many passages an answer is grounded in (local node)
    ///   /doc <name>        Ground answers in one document; /doc alone clears it (local node)
    ///   /remember <fact>   Save a fact to this node's notes and ingest it
    ///   /memory            List the notes saved for this node
    ///   /reset             Start a new conversation
    ///   /exit /quit        End the session (Ctrl-D works too)
    #[clap(verbatim_doc_comment)]
    Repl {
        /// The node to chat with (falls back to the default)
        node_id: Option<String>,

        /// The node to chat with, as a flag for symmetry with chat and upload
        #[clap(
            short = 'n',
            long = "node-id",
            alias = "node",
            conflicts_with = "node_id"
        )]
        node: Option<String>,

        /// Start the session answering in one or two sentences
        #[clap(long, conflicts_with = "detailed")]
        brief: bool,

        /// Start the session answering thoroughly
        #[clap(long)]
        detailed: bool,

        /// How many passages to ground answers in (local node)
        #[clap(short = 'k', long, value_name = "N")]
        k: Option<u32>,

        /// Start the session grounded in this document, by filename.
        /// Repeatable (local node)
        #[clap(short = 'd', long = "doc", value_name = "NAME")]
        doc: Vec<String>,
    },

    /// Provision a hosted node on your Kovalent account
    Up,

    /// Run the whole stack on this machine, with no account and no network
    Local {
        #[clap(subcommand)]
        action: LocalAction,
    },

    /// Lend this machine to a pooled model, and manage your compute devices
    ///
    /// A device runs llama.cpp's rpc-server on loopback, sandboxed, behind a
    /// gateway that admits only the pool's coordinator, with a ticket the
    /// control plane signed for this machine. macOS (Apple silicon) and Linux.
    Device {
        #[clap(subcommand)]
        action: device::DeviceAction,
    },

    /// Account-free LAN compute pooling: split large models across your own machines
    Pool {
        #[clap(subcommand)]
        action: pool::PoolAction,
    },

    /// Enroll and supervise self-hosted EC2, EKS, or Linux nodes non-interactively
    Node {
        #[clap(subcommand)]
        action: node_enroll::NodeAction,
    },

    /// Check everything a command needs, and say what to do about what is wrong
    Doctor {
        /// The node to diagnose (falls back to the default)
        node_id: Option<String>,

        /// The node to diagnose, as a flag for symmetry with chat and upload
        #[clap(
            short = 'n',
            long = "node-id",
            alias = "node",
            conflicts_with = "node_id"
        )]
        node: Option<String>,
    },

    /// Write a diagnostic report you can read, then attach to an issue
    Report {
        /// The node to diagnose (falls back to the default)
        node_id: Option<String>,

        /// The node to diagnose, as a flag for symmetry with chat and upload
        #[clap(
            short = 'n',
            long = "node-id",
            alias = "node",
            conflicts_with = "node_id"
        )]
        node: Option<String>,

        /// Where to write it (default: knaix-report-<time>.json here)
        #[clap(long, value_name = "PATH")]
        out: Option<String>,

        /// Also open a new issue with the environment filled in
        #[clap(long)]
        open: bool,

        /// Forget the recorded failures instead of writing a report
        #[clap(long, conflicts_with_all = ["open", "out"])]
        forget: bool,
    },

    /// Measure how fast a node reaches, ingests, and answers
    Bench {
        /// The node to measure (falls back to the default)
        node_id: Option<String>,

        /// The node to measure, as a flag for symmetry with chat and upload
        #[clap(
            short = 'n',
            long = "node-id",
            alias = "node",
            conflicts_with = "node_id"
        )]
        node: Option<String>,

        /// How many times to run each phase
        #[clap(long, default_value_t = bench::DEFAULT_RUNS)]
        runs: usize,

        /// Measure answering only, against what the node already holds
        #[clap(long)]
        no_ingest: bool,

        /// Leave the generated document on the node instead of removing it
        #[clap(long)]
        keep: bool,

        /// Remove benchmark documents left behind by an earlier interrupted run
        #[clap(long)]
        sweep: bool,

        /// Benchmark the local LAN compute pool instead of a single node
        #[clap(long)]
        pool: bool,

        /// Model label to evaluate when --pool is set
        #[clap(
            short = 'm',
            long,
            default_value = "llama-3.3-70b-q4",
            requires = "pool"
        )]
        model: String,

        /// Model weights size in GiB when --pool is set
        #[clap(long, default_value_t = 42.5, requires = "pool")]
        weights_gib: f64,

        /// Context length in tokens when --pool is set
        #[clap(
            long = "ctx-size",
            alias = "context-length",
            default_value_t = 8192,
            requires = "pool"
        )]
        ctx_size: u64,
    },

    /// Check that a node retrieves and cites correctly, using a bundled corpus
    Selftest {
        /// The node to test (falls back to the default)
        node_id: Option<String>,

        /// The node to test, as a flag for symmetry with chat and upload
        #[clap(
            short = 'n',
            long = "node-id",
            alias = "node",
            conflicts_with = "node_id"
        )]
        node: Option<String>,

        /// Leave the generated documents on the node instead of removing them
        #[clap(long)]
        keep: bool,

        /// Ask a short, balanced subset instead of the full question set
        #[clap(long)]
        quick: bool,

        /// Remove self-test documents left behind by an earlier interrupted run,
        /// without running a test
        #[clap(long, conflicts_with_all = ["keep", "quick"])]
        sweep: bool,
    },

    /// Print the shell integration that paints the knaix wordmark as you type
    ShellInit {
        /// Shell to generate for (defaults to zsh, the only one supported)
        #[clap(value_enum)]
        shell: Option<shell::InitShell>,

        /// Add it to your shell profile, after showing you what will change
        #[clap(long, conflicts_with = "uninstall")]
        install: bool,

        /// Remove a previously installed integration
        #[clap(long)]
        uninstall: bool,

        /// Skip the confirmation prompt when installing in a script
        #[clap(short = 'y', long, requires = "install")]
        yes: bool,
    },

    /// Print a shell completion script (bash, zsh, fish, powershell, elvish)
    Completions {
        /// Shell to generate for (defaults to the shell you are running)
        #[clap(value_enum)]
        shell: Option<clap_complete::Shell>,
    },

    /// List or read the notes saved with /remember in the REPL
    Memory {
        /// The node whose notes to show (falls back to the default)
        node_id: Option<String>,

        /// The node whose notes to show, as a flag
        #[clap(
            short = 'n',
            long = "node-id",
            alias = "node",
            conflicts_with = "node_id"
        )]
        node: Option<String>,

        /// Read a specific notes file instead of listing them
        #[clap(short, long)]
        file: Option<String>,
    },

    /// Check that this binary is the one that was published
    Verify {
        /// A binary to check instead of the running one (needs --version)
        path: Option<String>,

        /// The published release to check against
        #[clap(long)]
        version: Option<String>,

        /// Fail if any check could not run, instead of reporting it as skipped
        #[clap(long)]
        strict: bool,
    },

    /// Update the Knaix CLI to the latest (or a specific) published release
    Update {
        /// Check whether a newer release is available without installing it
        #[clap(long, conflicts_with = "version")]
        check: bool,

        /// Install a specific published version (e.g. 0.7.0)
        #[clap(long)]
        version: Option<String>,
    },

    /// Print OpenAI-compatible API settings (OPENAI_BASE_URL / OPENAI_API_KEY) for a node
    #[clap(args_conflicts_with_subcommands = true)]
    Api {
        #[clap(subcommand)]
        action: Option<api::ApiAction>,

        /// The node to configure for (falls back to the default)
        node_id: Option<String>,

        /// The node to configure for, as a flag for symmetry with chat and upload
        #[clap(
            short = 'n',
            long = "node-id",
            alias = "node",
            conflicts_with = "node_id"
        )]
        node: Option<String>,

        /// Print POSIX shell export lines for `eval "$(knaix api --shell)"`
        #[clap(long, conflicts_with = "dotenv")]
        shell: bool,

        /// Print KEY=VALUE lines suitable for a .env file
        #[clap(long)]
        dotenv: bool,

        /// Revoke other local keys instead of keeping previously wired clients working
        #[clap(long)]
        replace_keys: bool,
    },

    /// Configure an editor or print the MCP client config that points at a node
    #[clap(args_conflicts_with_subcommands = true)]
    Mcp {
        #[clap(subcommand)]
        action: Option<mcp::McpAction>,

        /// The node to configure for (falls back to the default)
        node_id: Option<String>,

        /// The node to configure for, as a flag for symmetry with chat and upload
        #[clap(
            short = 'n',
            long = "node-id",
            alias = "node",
            conflicts_with = "node_id"
        )]
        node: Option<String>,

        /// Revoke other local keys instead of keeping previously wired clients working
        #[clap(long)]
        replace_keys: bool,
    },
}

#[derive(Subcommand)]
enum ContextAction {
    /// List saved contexts
    #[clap(alias = "ls")]
    List,

    /// Print the active context name
    Current,

    /// Add or update a named context
    Add {
        /// Context name (letters, digits, '.', '_' or '-')
        name: String,

        /// Control plane API URL for this context
        #[clap(long)]
        api_url: Option<String>,

        /// Default node for this context
        #[clap(short = 'n', long = "node", alias = "node-id")]
        node: Option<String>,

        /// Custom PEM CA certificate bundle path for this context
        #[clap(long)]
        ca_cert: Option<String>,

        /// Switch to this context immediately after saving
        #[clap(long = "use")]
        activate: bool,
    },

    /// Switch to a saved context
    Use {
        /// Context name to activate
        name: String,
    },

    /// Remove a saved context
    #[clap(alias = "delete")]
    Rm {
        /// Context name to remove
        name: String,
    },
}

#[derive(Subcommand)]
enum LocalAction {
    /// Start the local node (native by default; or --docker / --podman / --container)
    Up {
        /// Host port to publish the node on
        #[clap(long)]
        port: Option<u16>,

        /// Answer with a model served at this URL instead of the mock; any
        /// OpenAI-compatible server (Ollama, LM Studio, vLLM, llama-server)
        #[clap(long, alias = "llama-url", value_name = "URL")]
        model_url: Option<String>,

        /// Model to ask that server for, e.g. an Ollama model name
        #[clap(short = 'm', long, alias = "llama-model", value_name = "NAME")]
        model: Option<String>,

        /// Ignore any remembered model server and use the deterministic mock
        #[clap(long, conflicts_with = "model_url")]
        mock: bool,

        /// Seconds the node may spend on one answer before giving up; raise it
        /// for a large or reasoning model. Remembered like the model
        ///
        /// Bounded here rather than where it is used: the value is multiplied
        /// into milliseconds, and an unbounded u64 overflows that. Release
        /// builds do not check overflow, so the wrap was silent and produced a
        /// sub-second timeout from a request for a long one.
        #[clap(long, value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(1..=86_400))]
        generation_timeout: Option<u64>,

        /// Re-pull the image even if it is already present (container engine only)
        #[clap(long)]
        pull: bool,

        /// Run the local node natively without Docker or Podman (default)
        #[clap(long, conflicts_with_all = ["container", "docker", "podman"])]
        native: bool,

        /// Run inside a container; auto-detects docker or podman, or accepts docker|podman
        #[clap(
            long,
            value_name = "RUNTIME",
            num_args = 0..=1,
            default_missing_value = "auto",
            conflicts_with_all = ["native", "docker", "podman"]
        )]
        container: Option<String>,

        /// Run inside a Docker container (shorthand for --container=docker)
        #[clap(long, conflicts_with_all = ["native", "container", "podman"])]
        docker: bool,

        /// Run inside a Podman container (shorthand for --container=podman)
        #[clap(long, conflicts_with_all = ["native", "container", "docker"])]
        podman: bool,

        /// Restart the local node in place if it is already running (applies new startup flags)
        #[clap(long)]
        restart: bool,

        /// Bind IP address for native mode (default: 127.0.0.1; use 0.0.0.0 inside containers/EKS)
        #[clap(long, value_name = "IP")]
        bind: Option<String>,

        /// Run the native Node Runtime in the foreground (PID 1 / systemd / Kubernetes mode)
        #[clap(long)]
        foreground: bool,

        /// Native OS sandbox policy (auto, native, container, or none)
        #[clap(long, value_enum, default_value_t = local::native::SandboxMode::Auto)]
        sandbox: local::native::SandboxMode,
    },

    /// Pick the model that answers, or auto-configure the best model for this machine's hardware
    Setup {
        /// Automatically analyze hardware, choose the best fitting model, and configure it
        #[clap(long)]
        auto: bool,

        /// Skip confirmation prompts (for scripts and AWS EC2 user-data)
        #[clap(short = 'y', long)]
        yes: bool,

        /// Never pull a new model; only reuse a running model server (fails closed if none found)
        #[clap(long)]
        no_pull: bool,

        /// Analyze hardware and print the recommended model plan without making changes
        #[clap(long)]
        dry_run: bool,

        /// Override the auto-selected Ollama model tag (for example qwen2.5:7b)
        #[clap(short = 'm', long, value_name = "TAG")]
        model: Option<String>,
    },

    /// Download, verify (SHA-256), and install the native local Node Runtime bundle
    InstallRuntime {
        /// Archive URL or local file:// path (defaults to the published release for this platform)
        #[clap(long, value_name = "URL")]
        url: Option<String>,

        /// Expected SHA-256 hex digest (defaults to the companion .sha256 checksum file)
        #[clap(long, value_name = "HEX")]
        sha256: Option<String>,

        /// Release version tag to download (for example v0.11.0)
        #[clap(long, value_name = "VERSION")]
        version: Option<String>,

        /// Reinstall even if a native runtime bundle is already present
        #[clap(long)]
        force: bool,
    },

    /// Empty the store and start fresh, keeping your model choice
    Reset {
        /// Skip the confirmation prompt
        #[clap(short = 'y', long)]
        yes: bool,
    },

    /// Stop the local node
    Down {
        /// Also delete its store, discarding everything ingested
        #[clap(long)]
        purge: bool,
    },

    /// Show whether the local node is running and healthy
    Status,

    /// Probe local node health and exit 0 when healthy or 4 when unavailable
    Health {
        /// Poll until the local node answers /health or --timeout expires
        #[clap(long)]
        wait: bool,

        /// Maximum seconds to wait when --wait is set (default: 30)
        #[clap(long, default_value_t = 30, value_name = "SECS")]
        timeout: u64,
    },

    /// Create a verified .tar.gz backup of the local node store
    Backup {
        /// Destination .tar.gz archive path
        #[clap(long, value_name = "ARCHIVE")]
        out: std::path::PathBuf,

        /// Snapshot without stopping a running native node first
        #[clap(long)]
        online: bool,
    },

    /// Atomically restore the local node store from a verified backup archive
    Restore {
        /// Path to a backup .tar.gz created by 'knaix local backup'
        #[clap(value_name = "ARCHIVE")]
        archive: std::path::PathBuf,

        /// Skip the confirmation prompt
        #[clap(short = 'y', long)]
        yes: bool,
    },

    /// Show the local node's logs
    Logs {
        /// Number of lines to show
        #[clap(short = 'l', short_alias = 'n', long, default_value = "50")]
        lines: usize,
    },

    /// Connect a running local node to your account and stream its metrics and logs
    Connect {
        /// Keep relaying in the background after the command returns
        #[clap(long)]
        daemon: bool,

        /// Internal: run the detached relay loop (used by --daemon)
        #[clap(long, hide = true)]
        worker: bool,
    },

    /// Stop relaying and mark the local node offline in your account
    Disconnect,
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    // Before anything can write: a closed pipe must end the process, not raise
    // an error the print macros panic on.
    restore_sigpipe();

    // A panic is always our bug, and until now it printed Rust's default and
    // was gone the moment the terminal scrolled. Recording it first means
    // `knaix report` can carry it, which is the difference between a crash
    // somebody can act on and one they can only describe.
    install_panic_hook();

    // The device bridge runs inside rpc-server's sandbox, with no network and
    // an empty home. It must not read the configuration or check for updates,
    // so it is taken before anything else in the CLI starts.
    let argv: Vec<String> = std::env::args().collect();
    if device::bridge::is_bridge(&argv) {
        return device::bridge::entry(argv).await;
    }

    match run().await {
        Ok(()) => std::process::ExitCode::from(exit::Code::Ok.as_u8()),
        Err(e) => {
            // anyhow used to render this via Termination's Debug formatting.
            // Taking the exit code back means rendering it here, so the causes
            // are printed in the house style rather than anyhow's numbered
            // "Caused by:" block.
            eprintln!("{} {}", "Error:".red(), e);
            for cause in e.chain().skip(1) {
                eprintln!("  {} {}", "caused by:".dimmed(), cause);
            }

            let code = exit::code_of(&e);
            diagnostics::record_failure(&e, code.as_u8());

            // Only where a diagnosis would help. A usage error already names
            // the problem, and pointing at another command would be noise. And
            // never to someone who just ran the diagnosis: doctor and report
            // both end in the checks this would be suggesting they run.
            let subcommand = SUBCOMMAND.get().map(String::as_str).unwrap_or_default();
            let already_diagnosed = subcommand == "doctor" || subcommand == "report";
            if !already_diagnosed
                && matches!(
                    code,
                    exit::Code::Unavailable | exit::Code::Auth | exit::Code::Precondition
                )
            {
                // A running local node is the more useful thing to say than
                // "run doctor", because it is an answer rather than another
                // diagnosis: the command that just failed to reach the control
                // plane would have worked against the node on this machine.
                // Probed with a short deadline, since this is the error path and
                // nothing here is worth hanging on.
                //
                // Auth as well as Unavailable: a machine with a node already
                // running was being told to go and make an account.
                let already_targeting_local = argv
                    .iter()
                    .any(|a| a == "local" || a == "-n=local" || a == "--node-id=local")
                    || config::load_config().default_node_id.as_deref() == Some("local");
                let worth_pointing_local =
                    matches!(code, exit::Code::Unavailable | exit::Code::Auth)
                        && !already_targeting_local
                        && !matches!(
                            subcommand,
                            "login" | "trace" | "device" | "node" | "up" | "whoami"
                        );
                // The URL, not just the state: the container is machine-wide but
                // the record addressing it is per-user, so a home that lost its
                // record was pointed at `-n local`, which then refuses.
                let local = local::summarize_within(std::time::Duration::from_millis(400));
                let local_up =
                    worth_pointing_local && local.state == "running" && local.url.is_some();
                if local_up {
                    eprintln!(
                        "\n  {} A local node is running on this machine.",
                        "Note:".blue()
                    );
                    eprintln!("        {}", local_node_remedy(subcommand));
                } else if worth_pointing_local && code == exit::Code::Auth {
                    // The first run. Being told only to log in sent people off
                    // to make an account for a product that does not need one.
                    eprintln!("\n  {} Kovalent runs without an account.", "Note:".blue());
                    eprintln!(
                        "        {} starts a node on this machine, with nothing to sign up for.",
                        brand::cmd("local up")
                    );
                } else if subcommand == "login" && code == exit::Code::Unavailable {
                    // Signing in is the one command a local node cannot stand in
                    // for, which is why it is excluded above. But the bare error
                    // left the reader to work out two things on their own: that
                    // hosted nodes are a private beta whose control plane is not
                    // always running, and that nothing they came to do needs it.
                    // Said here rather than in the error itself, which has to
                    // stay true for someone pointed at their own control plane.
                    eprintln!(
                        "\n  {} Hosted nodes are in a private beta, and signing in needs its control plane to be up.",
                        "Note:".blue()
                    );
                    eprintln!(
                        "        {} starts a node on this machine, with nothing to sign in to.",
                        brand::cmd("local up")
                    );
                }
                eprintln!(
                    "\n  {} checks everything a command needs and says what to fix.",
                    brand::cmd("doctor")
                );
            }

            std::process::ExitCode::from(code.as_u8())
        }
    }
}

/// Hand SIGPIPE back to the kernel, so a closed pipe ends the process quietly.
///
/// Rust ignores SIGPIPE on startup, which turns writing to a closed pipe into
/// an ordinary error, and the print macros panic on it. `knaix top | head` and
/// `knaix chat | head` therefore ended in a Rust panic and an invitation to
/// file a crash report, for doing the most ordinary thing anyone does with a
/// stream. Restoring the default gets the behaviour every other tool in the
/// pipeline already has: the reader leaves, the writer stops.
///
/// Only stdout and stderr are affected. Sockets are already exempt: the standard
/// library asks the kernel not to raise SIGPIPE on them, with `MSG_NOSIGNAL` on
/// Linux and `SO_NOSIGPIPE` on macOS, so a request against a peer that hangs up
/// still returns an error rather than ending the process. Nothing here writes to
/// a child's stdin either; every child this CLI starts is given a null one.
///
/// Done before any output can be written, and only on unix, where SIGPIPE is
/// what closing a pipe means. Windows has no equivalent and needs none.
#[cfg(unix)]
fn restore_sigpipe() {
    // The runtime is already up by the time this runs, so this is a signal
    // disposition being set with threads alive. That is fine for what it does:
    // the kernel keeps one disposition per process, and this assigns the value
    // every other signal already starts with. It happens before any output, so
    // nothing can have written to a pipe yet.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

#[cfg(not(unix))]
fn restore_sigpipe() {}

/// Record a panic before the default hook prints it.
///
/// The default hook still runs, so the user sees exactly what they saw before.
/// This only adds the part that survives the terminal.
fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        diagnostics::record_panic(info);
        eprintln!(
            "\n  {} packages this up so it can be reported.",
            brand::cmd("report")
        );
        previous(info);
    }));
}

/// Which node a command addresses: an explicit flag, then the project file,
/// then whatever `resolve_target` falls back to.
///
/// The flag wins because it was typed for this one command. The project file
/// beats the machine's saved default because it is the more specific statement:
/// the repo says which node its documents belong to.
fn project_node(flag: Option<String>, project: Option<&project::Project>) -> Option<String> {
    flag.or_else(|| project.and_then(|p| p.node.clone()))
}

/// Globs replace rather than merge. Adding to a project's list would leave no
/// way to narrow it for one command, and narrowing is the reason to pass them.
fn project_globs(flags: Vec<String>, from_project: Option<&Vec<String>>) -> Vec<String> {
    if !flags.is_empty() {
        return flags;
    }
    from_project.cloned().unwrap_or_default()
}

async fn run() -> Result<()> {
    // Parse CLI flags before touching the filesystem or spawning background
    // update checks so `--version`, `--help`, and `completions` work cleanly
    // inside read-only containers (e.g. EKS pods with readOnlyRootFilesystem).
    let matches = Cli::command().get_matches();
    if let Some(name) = subcommand_of(&matches) {
        let _ = SUBCOMMAND.set(name);
    }
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());

    if let Some(dir) = cli.config_dir {
        config::set_config_dir_override(dir);
    }
    if let Some(ctx_name) = cli.context {
        config::set_context_override(ctx_name);
    }

    if cli.version {
        if cli.output == OutputFormat::Json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "version": env!("CARGO_PKG_VERSION"),
                    "os": std::env::consts::OS,
                    "arch": std::env::consts::ARCH,
                }))?
            );
        } else {
            println!("{} {}", brand::wordmark(), env!("CARGO_PKG_VERSION"));
        }
        return Ok(());
    }

    let command = match cli.command {
        Some(cmd) => cmd,
        None => {
            use clap::CommandFactory;
            let mut cmd = Cli::command();
            let _ = cmd.print_help();
            // Matches what clap exits with for a bad argument.
            std::process::exit(exit::Code::Usage.as_u8() as i32);
        }
    };

    // Version and completions print directly to stdout and need neither
    // config I/O nor background network checks.
    if let Commands::Version = command {
        let target = option_env!("KNAIX_TARGET").unwrap_or("unknown");
        let profile = option_env!("KNAIX_PROFILE").unwrap_or("unknown");
        if cli.output == OutputFormat::Json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "version": env!("CARGO_PKG_VERSION"),
                    "os": std::env::consts::OS,
                    "arch": std::env::consts::ARCH,
                    "target": target,
                    "profile": profile,
                    "protocols": {
                        "a2a": 1,
                        "kvrpc": 1,
                        "nodeRuntime": format!("v{}", env!("CARGO_PKG_VERSION")),
                    }
                }))?
            );
        } else {
            println!("{} {}", brand::wordmark(), env!("CARGO_PKG_VERSION"));
            println!(
                "  Target:   {} ({}/{})",
                target,
                std::env::consts::OS,
                std::env::consts::ARCH
            );
            println!("  Profile:  {}", profile);
            println!(
                "  Protocol: a2a=1, kvrpc=1, nodeRuntime=v{}",
                env!("CARGO_PKG_VERSION")
            );
        }
        return Ok(());
    }

    if let Commands::Completions { shell } = command {
        let shell = match shell.or_else(clap_complete::Shell::from_env) {
            Some(s) => s,
            None => {
                return Err(anyhow::anyhow!(
                    "Could not tell which shell you are running. Name one: knaix completions <bash|zsh|fish|powershell|elvish>"
                ))
                .coded(exit::Code::Usage);
            }
        };
        use clap::CommandFactory;
        let mut cmd = Cli::command();
        let name = cmd.get_name().to_string();
        clap_complete::generate(shell, &mut cmd, name, &mut std::io::stdout());
        return Ok(());
    }

    update::cleanup_old_binary();
    let update_task = tokio::spawn(async {
        update::check_for_update_async().await;
    });

    let ctx =
        KnaixContext::try_with_flags(cli.output.as_str().to_string(), cli.quiet, cli.verbose)?;

    // Only load `.knaix.toml` for commands that act on project/node workflows
    // (unless `--no-project` is passed), so a malformed project file never
    // blocks `login`, `config`, `context`, `local`, `pool`, `device`, or `init`.
    let needs_project = !cli.no_project
        && matches!(
            command,
            Commands::Start { .. }
                | Commands::List { .. }
                | Commands::Chat { .. }
                | Commands::Search { .. }
                | Commands::Upload { .. }
                | Commands::Watch { .. }
                | Commands::Cat { .. }
                | Commands::Export { .. }
                | Commands::Rm { .. }
                | Commands::Status { .. }
                | Commands::Whoami
                | Commands::Keys { .. }
                | Commands::Metrics { .. }
                | Commands::Logs { .. }
                | Commands::Top { .. }
                | Commands::Repl { .. }
                | Commands::Bench { .. }
                | Commands::Selftest { .. }
                | Commands::Memory { .. }
                | Commands::Api { .. }
                | Commands::Mcp { .. }
        );
    let project = if needs_project {
        project::current()?
    } else {
        None
    };

    // `doctor` reports the version as one of its own checks, so the banner
    // below would be the same news a second time.
    let reports_its_own_version =
        matches!(command, Commands::Doctor { .. } | Commands::Update { .. });

    match command {
        Commands::Start {
            source,
            node_id,
            question,
            allow_secrets,
            native,
            container,
            docker,
            podman,
            auto_model,
            yes,
        } => {
            let launch_mode = if native || container.is_some() || docker || podman {
                Some(local::resolve_launch_mode(
                    native,
                    container.as_deref(),
                    docker,
                    podman,
                )?)
            } else {
                None
            };
            start::run(
                &ctx,
                start::StartOptions {
                    node_id: project_node(node_id, project.as_ref()),
                    source,
                    question,
                    allow_secrets,
                    launch_mode,
                    auto_model,
                    yes,
                },
            )
            .await?;
        }
        Commands::Login {
            no_browser,
            username,
            token_stdin,
        } => {
            if token_stdin {
                login::login_with_token_stdin(&ctx).await?;
            } else if no_browser {
                login::login_in_terminal(username).await?;
            } else {
                login::login().await?;
            }
            // If a local node is running, connect it so it shows up right away.
            if !token_stdin {
                local::connect_snapshot().await;
            }
        }
        Commands::Logout => {
            // Best-effort disconnect while the token is still on disk.
            let _ = local::disconnect_quiet().await;
            let mut had_token = false;
            config::update_active_config(|profile| {
                if profile.token.is_some() {
                    had_token = true;
                    profile.token = None;
                    profile.username = None;
                }
            })?;
            if ctx.output_format == "json" {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({ "loggedOut": had_token }))?
                );
            } else if !had_token {
                ctx.info(&format!(
                    "{} No session is stored on this machine.",
                    "Info:".blue()
                ));
            } else {
                println!(
                    "{} Logged out. The saved session token has been removed.",
                    "✓".green()
                );
            }
            if std::env::var("KNAIX_TOKEN")
                .ok()
                .is_some_and(|v| !v.trim().is_empty())
                && ctx.output_format != "json"
            {
                println!(
                    "{} KNAIX_TOKEN is set in this shell and still authenticates requests.",
                    "Note:".blue()
                );
            }
        }
        Commands::List {
            node_id,
            node,
            nodes: only_nodes,
            docs,
        } => {
            // One command, two kinds of result, and until now the only way to
            // say which was whether an argument happened to be present. The two
            // flags make it sayable; the fallbacks keep the bare form working as
            // it always has.
            let named = if only_nodes {
                None
            } else if let Some(named) = node.or(node_id) {
                Some(named)
            } else if docs {
                // Asked for documents without naming a node, so the default is
                // the node meant, hosted or local. Listing nodes here would
                // answer a question that was not the one put.
                Some(
                    ctx.config
                        .default_node_id
                        .clone()
                        .ok_or_else(|| {
                            anyhow!(
                                "--docs lists the documents on the default node, and no default is set.\n  Name one, or run {} to set it.",
                                brand::cmd("use <node-id>")
                            )
                        })
                        // Not a usage error: the command line is well formed and
                        // the machine is the thing that is not ready, which is
                        // what the precondition code is for and what naming a
                        // local node that was never started already reports.
                        .coded(exit::Code::Precondition)?,
                )
            } else {
                // `use local` makes every other command address the local node,
                // and list was the one that did not read the default at all: the
                // note on a failed run told people to set it, and setting it
                // changed nothing.
                //
                // Only the reserved name is honoured here. A hosted default
                // still lists nodes, because that is what the bare form has
                // always meant and a script parsing it would otherwise change
                // shape under a setting that has nothing to do with the script.
                ctx.config
                    .default_node_id
                    .clone()
                    .filter(|d| d == local::LOCAL_NODE_ID)
            };
            nodes::list_nodes(&ctx, named.as_deref()).await?;
        }
        Commands::Use { node_id } => {
            config::update_active_config(|profile| {
                profile.default_node_id = Some(node_id.clone());
            })?;
            if ctx.output_format == "json" {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({ "defaultNodeId": node_id }))?
                );
            } else {
                ctx.info(&format!(
                    "{} Set default node to {}",
                    "Info:".blue(),
                    node_id.bold()
                ));
            }
        }
        Commands::Chat {
            node_id,
            message,
            brief,
            detailed,
            k,
            doc,
        } => {
            let verbosity = if brief {
                nodes::Verbosity::Brief
            } else if detailed {
                nodes::Verbosity::Detailed
            } else {
                nodes::Verbosity::Normal
            };
            let mut options = nodes::AnswerOptions {
                verbosity,
                retrieval: nodes::Retrieval {
                    k: nodes::checked_k(k)?,
                    document_ids: Vec::new(),
                },
            };
            let message = if stdin_arg::is_stdin(&message) {
                stdin_arg::read_text("the question")?
            } else {
                message
            };
            let node_id = project_node(node_id, project.as_ref());
            if let Some(target) = nodes::resolve_target(&ctx, node_id.clone()).await? {
                // Retrieval depth is the CLI's to set only when it drives the
                // node directly. A hosted node is policed by the control plane,
                // so say the flag had no effect rather than dropping it in
                // silence -- which is what --brief and --detailed used to do.
                // Names are resolved against the node that will answer, so a
                // typo is caught here with the candidates rather than becoming
                // an answer grounded in nothing.
                if !doc.is_empty() {
                    match nodes::scope_to_documents(&ctx, &target, &doc).await {
                        Ok(ids) => options.retrieval.document_ids = ids,
                        Err(e) => return Err(e),
                    }
                }
                // Scoping reads the named documents whole, so depth has
                // nothing to select from. Third time a flag would have gone
                // quietly nowhere.
                if k.is_some() && !doc.is_empty() && ctx.output_format != "json" && !ctx.quiet {
                    println!(
                        "{} {} has no effect with {}: a scoped answer reads the named documents rather than the closest passages.",
                        "Note:".blue(),
                        "--k".cyan(),
                        "--doc".cyan()
                    );
                }
                if k.is_some() && !target.is_local() && ctx.output_format != "json" && !ctx.quiet {
                    println!(
                        "{} {} applies to a local node; a hosted node's retrieval is set by the control plane.",
                        "Note:".blue(),
                        "--k".cyan()
                    );
                }
                if ctx.output_format == "json" {
                    let answer = nodes::chat(
                        &ctx,
                        &target,
                        &message,
                        nodes::Echo::Silent,
                        &[],
                        &options,
                        None,
                    )
                    .await?;
                    nodes::print_answer_json(&answer)?;
                } else {
                    // Raw rather than markdown: this is the output people pipe,
                    // and it must stay the text the node sent.
                    let answer = nodes::chat(
                        &ctx,
                        &target,
                        &message,
                        nodes::Echo::Raw,
                        &[],
                        &options,
                        None,
                    )
                    .await?;
                    nodes::print_scope_note(&answer);
                    nodes::print_answer_timing(&answer);
                    nodes::print_answer_footer(&target, &answer);
                }
            }
        }
        Commands::Search {
            query,
            node_id,
            k,
            docs,
            min_score,
            full,
            no_rerank,
        } => {
            let query = if stdin_arg::is_stdin(&query) {
                stdin_arg::read_text("the search query")?
            } else {
                query
            };
            let k = nodes::checked_k(k)?;
            let node_id = project_node(node_id, project.as_ref());
            if let Some(target) = nodes::resolve_target(&ctx, node_id).await? {
                let document_ids = if docs.is_empty() {
                    Vec::new()
                } else {
                    nodes::scope_to_documents(&ctx, &target, &docs).await?
                };
                let opts = nodes::SearchOptions {
                    retrieval: nodes::Retrieval { k, document_ids },
                    min_score,
                    rerank: !no_rerank,
                };
                let result = nodes::search(&ctx, &target, &query, &opts).await?;
                nodes::print_search_results(&ctx, &result, full)?;
            }
        }
        Commands::Upload {
            node_id,
            file_paths,
            name,
            include,
            exclude,
            all,
            allow_secrets,
            replace,
            dry_run,
        } => {
            let node_id = project_node(node_id, project.as_ref());
            let opts = nodes::UploadOptions {
                include: project_globs(include, project.as_ref().map(|p| &p.upload.include)),
                exclude: project_globs(exclude, project.as_ref().map(|p| &p.upload.exclude)),
                all,
                allow_secrets,
            };

            let has_stdin = file_paths.iter().any(|p| stdin_arg::is_stdin(p));
            if has_stdin && file_paths.len() > 1 {
                return Err(anyhow!(
                    "Standard input ('-') cannot be combined with other upload paths."
                ))
                .coded(exit::Code::Usage);
            }
            if name.is_some() && file_paths.len() > 1 {
                return Err(anyhow!(
                    "--name applies to a single piped input ('-') or a single URL."
                ))
                .coded(exit::Code::Usage);
            }

            if has_stdin {
                // The name is checked before anything is read, so a bad one
                // fails on the argument rather than after consuming the pipe.
                let raw_name = name.as_deref().unwrap_or("stdin.md");
                let checked = stdin_arg::checked_name("--name", raw_name)?.to_string();
                if dry_run {
                    println!("  {} {}", "would ingest".dimmed(), checked);
                } else {
                    // Staged to a real file so piped content goes through the
                    // same upload path as a named one, rather than a second
                    // code path that would drift from it.
                    let bytes = stdin_arg::read_bytes("the document")?;
                    if !allow_secrets {
                        if let Some(kind) = upload_filter::detect_secret_in_bytes(&bytes) {
                            return Err(anyhow!(
                                "Refusing to upload piped input '{checked}': appears to contain {kind}. Pass --allow-secrets to override."
                            ))
                            .coded(exit::Code::Denied);
                        }
                    }
                    let staged = stdin_arg::TempFile::write(&checked, &bytes)?;
                    if let Some(target) = nodes::resolve_target(&ctx, node_id.clone()).await? {
                        // Same order as a file: what is there goes only once the
                        // piped copy has landed.
                        let superseded =
                            nodes::superseded_by(&ctx, &target, &checked, replace).await;
                        nodes::upload_single_file(&ctx, &target, staged.path(), &checked).await?;
                        nodes::remove_superseded(&ctx, &target, &superseded, &checked).await;
                    }
                }
            } else {
                // Validate every target locally before resolving a node, so a
                // bad path, bad URL, or credential-bearing URL fails fast and
                // --dry-run needs no network or session.
                let checked_name = match name.as_deref() {
                    Some(n) => Some(stdin_arg::checked_name("--name", n)?.to_string()),
                    None => None,
                };
                enum PlannedItem {
                    Url(String),
                    Path(String, nodes::UploadPlan),
                }
                let mut items = Vec::with_capacity(file_paths.len());
                for raw in &file_paths {
                    if nodes::looks_like_url(raw) {
                        let valid = nodes::validate_upload_url(raw, allow_secrets)?;
                        items.push(PlannedItem::Url(valid));
                    } else {
                        let plan = nodes::plan_upload(&ctx, raw, &opts)?;
                        items.push(PlannedItem::Path(raw.clone(), plan));
                    }
                }

                if dry_run {
                    if ctx.output_format == "json" {
                        let json_items: Vec<serde_json::Value> = items
                            .iter()
                            .map(|item| match item {
                                PlannedItem::Url(u) => serde_json::json!({
                                    "target": u,
                                    "type": "url",
                                    "name": checked_name,
                                    "wouldIngest": [u],
                                    "prunedDirs": [],
                                    "skipped": [],
                                }),
                                PlannedItem::Path(raw, plan) => nodes::plan_to_json(plan, raw),
                            })
                            .collect();
                        println!("{}", serde_json::to_string_pretty(&json_items)?);
                    } else {
                        for item in &items {
                            match item {
                                PlannedItem::Url(u) => {
                                    nodes::report_url_dry_run(u, checked_name.as_deref());
                                }
                                PlannedItem::Path(raw, plan) => {
                                    nodes::report_plan(plan, raw);
                                }
                            }
                        }
                    }
                } else if let Some(target) = nodes::resolve_target(&ctx, node_id.clone()).await? {
                    for item in items {
                        match item {
                            PlannedItem::Url(u) => {
                                nodes::upload_url(
                                    &ctx,
                                    &target,
                                    &u,
                                    checked_name.as_deref(),
                                    replace,
                                )
                                .await?;
                            }
                            PlannedItem::Path(raw, plan) => {
                                nodes::upload(&ctx, &target, &raw, plan, replace).await?;
                            }
                        }
                    }
                }
            }
        }
        Commands::Watch {
            dir,
            node_id,
            include,
            exclude,
            all,
            allow_secrets,
            no_initial,
            no_replace,
            prune,
            interval,
            dry_run,
        } => {
            let node_id = project_node(node_id, project.as_ref());
            let opts = nodes::WatchOptions {
                upload: nodes::UploadOptions {
                    include: project_globs(include, project.as_ref().map(|p| &p.upload.include)),
                    exclude: project_globs(exclude, project.as_ref().map(|p| &p.upload.exclude)),
                    all,
                    allow_secrets,
                },
                initial_sync: !no_initial,
                replace: !no_replace,
                prune,
                interval: std::time::Duration::from_secs(interval),
                dry_run,
            };
            if dry_run {
                nodes::watch(&ctx, None, &dir, &opts).await?;
            } else if let Some(target) = nodes::resolve_target(&ctx, node_id).await? {
                nodes::watch(&ctx, Some(&target), &dir, &opts).await?;
            }
        }
        Commands::Init {
            node_id,
            include,
            exclude,
            force,
        } => {
            // Written where the command was run, not at a discovered root: the
            // point is to mark this directory as the project.
            let path = std::env::current_dir()
                .context("Could not read the current directory")?
                .join(project::FILE_NAME);

            // Fall back to the saved default so the common case needs no flag,
            // and the file records the node rather than leaving it implicit.
            let node = node_id.or_else(|| ctx.config.default_node_id.clone());
            let settings = project::Project {
                node,
                upload: project::Upload { include, exclude },
            };
            project::write(&path, &settings, force)?;

            // The file is what init produces. Saying so is for the person
            // watching, so it goes when they ask for quiet.
            ctx.info(&format!(
                "{} Wrote {}",
                "✓".green(),
                path.display().to_string().bold()
            ));
            match &settings.node {
                Some(node) => ctx.info(&format!("  Commands run here address {}.", node.cyan())),
                None => ctx.info(&format!(
                    "  No node recorded. Set one with {}, or edit the file.",
                    brand::cmd("init --node-id <NODE>").as_str()
                )),
            }
        }
        Commands::Cat { node_id, document } => {
            let node_id = project_node(node_id, project.as_ref());
            if let Some(target) = nodes::resolve_target(&ctx, node_id).await? {
                nodes::cat_document(&ctx, &target, &document).await?;
            }
        }
        Commands::Export {
            node_id,
            document,
            all,
            out,
        } => {
            let node_id = project_node(node_id, project.as_ref());
            if let Some(target) = nodes::resolve_target(&ctx, node_id).await? {
                if all {
                    let Some(dest) = out.as_deref() else {
                        return Err(anyhow!("--all requires --out <dir|archive.tar.gz>."))
                            .coded(exit::Code::Usage);
                    };
                    nodes::export_all_documents(&ctx, &target, dest).await?;
                } else {
                    let doc = document
                        .ok_or_else(|| {
                            anyhow!("Name a document to export, or pass --all --out <path>.")
                        })
                        .coded(exit::Code::Usage)?;
                    nodes::export_document(&ctx, &target, &doc, out.as_deref()).await?;
                }
            }
        }
        Commands::Rm {
            node_id,
            document,
            yes,
        } => {
            let node_id = project_node(node_id, project.as_ref());
            if let Some(target) = nodes::resolve_target(&ctx, node_id).await? {
                nodes::remove_document(&ctx, &target, &document, yes).await?;
            }
        }
        Commands::Status {
            check,
            wait,
            timeout,
        } => {
            if check {
                let target_id = project_node(None, project.as_ref());
                let resolved = nodes::resolve_target(&ctx, target_id).await?;
                match resolved {
                    Some(nodes::Target::Local { .. }) | None => {
                        local::health(ctx.output_format == "json", wait, timeout).await?;
                    }
                    Some(nodes::Target::Remote { uuid }) => {
                        let token = ctx.get_token()?;
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(timeout);
                        let url = format!("{}/api/instances/{}/health", ctx.config.api_url, uuid);
                        loop {
                            let healthy = ctx
                                .client
                                .get(&url)
                                .bearer_auth(token)
                                .send()
                                .await
                                .map(|r| r.status().is_success())
                                .unwrap_or(false);
                            if healthy {
                                if ctx.output_format == "json" {
                                    println!(
                                        "{}",
                                        serde_json::to_string_pretty(&serde_json::json!({
                                            "healthy": true,
                                            "nodeId": uuid,
                                        }))?
                                    );
                                } else {
                                    println!("ok ({uuid})");
                                }
                                break;
                            }
                            if !wait || std::time::Instant::now() >= deadline {
                                if ctx.output_format == "json" {
                                    println!(
                                        "{}",
                                        serde_json::to_string_pretty(&serde_json::json!({
                                            "healthy": false,
                                            "nodeId": uuid,
                                        }))?
                                    );
                                }
                                return Err(anyhow!("Node {uuid} is not healthy."))
                                    .coded(exit::Code::Unavailable);
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                        }
                    }
                }
                return Ok(());
            }
            let config = ctx.config.clone();
            let local = local::summarize();
            ctx.debug(&format!(
                "config={} context={} api_url={} ca_cert={} local_state={}",
                config::get_config_path().display(),
                config.active_context.as_deref().unwrap_or("default"),
                config.api_url,
                config.ca_cert.as_deref().unwrap_or("none"),
                local.state
            ));

            if ctx.output_format == "json" {
                let status_json = serde_json::json!({
                    "username": config.username,
                    "defaultNodeId": config.default_node_id,
                    "apiUrl": config.api_url,
                    "authenticated": config.token.is_some(),
                    "localNode": { "state": local.state, "url": local.url }
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&status_json).unwrap_or_default()
                );
                return Ok(());
            }

            println!("\n{}", "Knaix CLI Configuration:".bold().underline());
            let mut table = comfy_table::Table::new();
            table.load_preset(comfy_table::presets::UTF8_FULL);
            table.apply_modifier(comfy_table::modifiers::UTF8_ROUND_CORNERS);
            table.set_header(vec!["Setting", "Value"]);

            table.add_row(vec![
                "Username".dimmed().to_string(),
                config
                    .username
                    .as_deref()
                    .unwrap_or("Not logged in")
                    .cyan()
                    .to_string(),
            ]);
            table.add_row(vec![
                "Default Node".dimmed().to_string(),
                config
                    .default_node_id
                    .as_deref()
                    .unwrap_or("None set (use 'knaix use <node-id>')")
                    .blue()
                    .to_string(),
            ]);
            table.add_row(vec![
                "API URL".dimmed().to_string(),
                config.api_url.dimmed().to_string(),
            ]);
            table.add_row(vec![
                "Local Node".dimmed().to_string(),
                match (local.state.as_str(), &local.url) {
                    ("running", Some(url)) => format!("running on {}", url).green().to_string(),
                    ("running", None) => "running".green().to_string(),
                    ("none", _) => "none (start one with 'knaix local up')"
                        .dimmed()
                        .to_string(),
                    (state, _) => state.yellow().to_string(),
                },
            ]);

            // A stored token is all this command can vouch for; whether the
            // control plane still honours it is only knowable by asking it.
            //
            // Named with the flag: a bare `knaix list` where the default node is
            // local never reaches the control plane, so it would answer without
            // the token being offered to anyone, and a revoked one would read
            // here as verified.
            if config.token.is_some() {
                table.add_row(vec![
                    "Auth".dimmed().to_string(),
                    "Session token saved ('knaix list --nodes' verifies it)"
                        .green()
                        .to_string(),
                ]);
            } else {
                table.add_row(vec![
                    "Auth".dimmed().to_string(),
                    "Not logged in (run 'knaix login')".red().to_string(),
                ]);
            }
            println!("{table}\n");
        }
        Commands::Whoami => {
            context::whoami(&ctx, project.as_ref().and_then(|p| p.node.as_deref()))?;
        }
        Commands::Context { action } => match action {
            ContextAction::List => context::list(&ctx)?,
            ContextAction::Current => context::current(&ctx)?,
            ContextAction::Add {
                name,
                api_url,
                node,
                ca_cert,
                activate,
            } => context::add(&ctx, &name, api_url, node, ca_cert, activate)?,
            ContextAction::Use { name } => context::use_context(&ctx, &name)?,
            ContextAction::Rm { name } => context::remove(&ctx, &name)?,
        },
        Commands::Config {
            api_url,
            ca_cert,
            clear_ca_cert,
        } => {
            if api_url.is_some() || ca_cert.is_some() || clear_ca_cert {
                if let Some(ref path) = ca_cert {
                    crate::fs_util::load_extra_ca_certs(std::path::Path::new(path))
                        .coded(exit::Code::Precondition)?;
                }
                let updated = config::update_active_config(|profile| {
                    if let Some(ref url) = api_url {
                        profile.api_url = url.clone();
                    }
                    if let Some(ref path) = ca_cert {
                        profile.ca_cert = Some(path.clone());
                    }
                    if clear_ca_cert {
                        profile.ca_cert = None;
                    }
                })?;
                if ctx.output_format == "json" {
                    let mut v = serde_json::json!({ "apiUrl": updated.api_url });
                    if let Some(ref ca) = updated.ca_cert {
                        v["caCert"] = serde_json::Value::String(ca.clone());
                    }
                    println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
                } else {
                    if let Some(ref url) = api_url {
                        ctx.info(&format!(
                            "{} Updated API URL to {}",
                            "Info:".blue(),
                            url.bold()
                        ));
                    }
                    if let Some(ref path) = ca_cert {
                        ctx.info(&format!(
                            "{} Updated CA certificate bundle to {}",
                            "Info:".blue(),
                            path.bold()
                        ));
                    }
                    if clear_ca_cert {
                        ctx.info(&format!(
                            "{} Cleared custom CA certificate bundle.",
                            "Info:".blue()
                        ));
                    }
                }
            } else {
                // Report the URL and CA bundle requests actually go to, overrides included.
                let config = ctx.config.clone();
                if ctx.output_format == "json" {
                    let mut v = serde_json::json!({ "apiUrl": config.api_url });
                    if let Some(ref ca) = config.ca_cert {
                        v["caCert"] = serde_json::Value::String(ca.clone());
                    }
                    println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
                } else {
                    println!("\n{}", "Current Configuration:".bold().underline());
                    println!("  API URL: {}", config.api_url.cyan());
                    if let Some(ref ca) = config.ca_cert {
                        println!("  CA Cert: {}", ca.cyan());
                    }
                }
            }
        }
        Commands::Metrics { node_id, node } => {
            let node_id = project_node(node.or(node_id), project.as_ref());
            if let Some(target) = nodes::resolve_target(&ctx, node_id.clone()).await? {
                nodes::get_metrics_for(&ctx, &target).await?;
            }
        }
        Commands::Logs {
            node_id,
            node,
            lines,
        } => {
            let node_id = project_node(node.or(node_id), project.as_ref());
            if let Some(target) = nodes::resolve_target(&ctx, node_id.clone()).await? {
                nodes::get_logs_for(&ctx, &target, lines).await?;
            }
        }
        Commands::Trace {
            follow,
            node,
            action,
            limit,
            no_replay,
            since,
        } => {
            let opts = trace::TraceOptions {
                follow,
                node,
                action,
                limit,
                no_replay,
                since,
            };
            trace::run(&ctx, &opts).await?;
        }
        Commands::Top {
            node_id,
            interval,
            lines,
        } => {
            let node_id = project_node(node_id, project.as_ref());
            top::run(
                &ctx,
                top::Options {
                    node_id,
                    interval: std::time::Duration::from_secs(interval),
                    log_lines: lines,
                },
            )
            .await?;
        }
        Commands::Repl {
            node_id,
            node,
            brief,
            detailed,
            k,
            doc,
        } => {
            let node_id = project_node(node.or(node_id), project.as_ref());
            if let Some(target) = nodes::resolve_target(&ctx, node_id.clone()).await? {
                // The same options `chat` takes, resolved once here so the
                // session starts where it was asked to rather than needing a
                // command typed before the first question.
                let mut options = nodes::AnswerOptions {
                    verbosity: if brief {
                        nodes::Verbosity::Brief
                    } else if detailed {
                        nodes::Verbosity::Detailed
                    } else {
                        nodes::Verbosity::Normal
                    },
                    retrieval: nodes::Retrieval {
                        k: nodes::checked_k(k)?,
                        document_ids: Vec::new(),
                    },
                };
                if !doc.is_empty() {
                    options.retrieval.document_ids =
                        nodes::scope_to_documents(&ctx, &target, &doc).await?;
                }
                if k.is_some() && !target.is_local() {
                    println!(
                        "{} {} applies to a local node; a hosted node's retrieval is set by the control plane.",
                        "Note:".blue(),
                        "--k".cyan()
                    );
                }
                repl::run(&ctx, &target, options).await?;
            }
        }
        Commands::Version => unreachable!("handled before config load"),
        Commands::Keys { action } => {
            keys::dispatch(&ctx, action, project.as_ref().and_then(|p| p.node.clone())).await?;
        }
        Commands::Service { action } => {
            service::dispatch(action, ctx.output_format == "json")?;
        }
        Commands::Local { action } => match action {
            LocalAction::Up {
                port,
                model_url,
                model,
                mock,
                generation_timeout,
                pull,
                native,
                container,
                docker,
                podman,
                restart,
                bind,
                foreground,
                sandbox,
            } => {
                let mode =
                    local::resolve_launch_mode(native, container.as_deref(), docker, podman)?;
                local::up_configured(local::UpOptions {
                    port,
                    bind,
                    model_url,
                    model,
                    mock,
                    generation_timeout,
                    pull,
                    mode,
                    restart,
                    foreground,
                    sandbox,
                    quiet: ctx.quiet || ctx.output_format == "json",
                })
                .await?
            }
            LocalAction::Setup {
                auto,
                yes,
                no_pull,
                dry_run,
                model,
            } => {
                local::setup(
                    auto,
                    local::AutoSetupOptions {
                        yes,
                        no_pull,
                        dry_run,
                        model,
                        json: ctx.output_format == "json",
                        apply_node: true,
                    },
                )
                .await?
            }
            LocalAction::InstallRuntime {
                url,
                sha256,
                version,
                force,
            } => {
                local::installer::install_runtime(&local::installer::InstallOptions {
                    url,
                    sha256,
                    version,
                    force,
                })
                .await?;
            }
            LocalAction::Reset { yes } => local::reset(yes).await?,
            LocalAction::Down { purge } => local::down(purge)?,
            LocalAction::Status => local::status(ctx.output_format == "json").await?,
            LocalAction::Health { wait, timeout } => {
                local::health(ctx.output_format == "json", wait, timeout).await?
            }
            LocalAction::Backup { out, online } => {
                local::backup::backup(&out, online, ctx.output_format == "json").await?
            }
            LocalAction::Restore { archive, yes } => {
                local::backup::restore(&archive, yes, ctx.output_format == "json").await?
            }
            LocalAction::Logs { lines } => local::logs(lines, ctx.output_format == "json")?,
            LocalAction::Connect { daemon, worker } => local::connect(daemon, worker).await?,
            LocalAction::Disconnect => local::disconnect().await?,
        },
        Commands::Device { action } => device::dispatch(&ctx, action).await?,
        Commands::Pool { action } => pool::dispatch(&ctx, action).await?,
        Commands::Node { action } => node_enroll::dispatch(&ctx, action).await?,
        Commands::Up => {
            nodes::up(&ctx).await?;
        }
        Commands::Doctor { node_id, node } => {
            // No project fallback here: doctor reads the file itself, so that a
            // file which will not parse is a finding rather than a crash.
            doctor::run(&ctx, node.or(node_id)).await?;
        }
        Commands::Report {
            node_id,
            node,
            out,
            open,
            forget,
        } => {
            if forget {
                // Counted before clearing, so the confirmation says what
                // actually happened. Reporting a clearance when the file was
                // already empty is a small lie about the user's own disk.
                let had = diagnostics::recent().len();
                diagnostics::clear().context("Could not clear the recorded failures")?;
                ctx.info(&match had {
                    0 => format!("{} Nothing was recorded, so nothing to clear.", "✓".green()),
                    1 => format!("{} 1 recorded failure cleared.", "✓".green()),
                    n => format!("{} {n} recorded failures cleared.", "✓".green()),
                });
            } else {
                // No project fallback, for the same reason as doctor: report
                // reads the file itself so a broken one is a finding.
                report::run(&ctx, node.or(node_id), out, open).await?;
            }
        }
        Commands::Bench {
            node_id,
            node,
            runs,
            no_ingest,
            keep,
            sweep,
            pool,
            model,
            weights_gib,
            ctx_size,
        } => {
            if pool {
                pool::bench::run_pool_bench(
                    &model,
                    weights_gib,
                    ctx_size,
                    ctx.output_format == "json",
                )
                .await?;
            } else {
                let node_id = project_node(node.or(node_id), project.as_ref());
                if let Some(target) = nodes::resolve_target(&ctx, node_id.clone()).await? {
                    bench::run(&ctx, &target, runs, no_ingest, keep, sweep).await?;
                }
            }
        }
        Commands::Selftest {
            node_id,
            node,
            keep,
            quick,
            sweep,
        } => {
            let node_id = project_node(node.or(node_id), project.as_ref());
            if let Some(target) = nodes::resolve_target(&ctx, node_id.clone()).await? {
                selftest::run(&ctx, &target, keep, quick, sweep).await?;
            }
        }
        Commands::ShellInit {
            shell: init_shell,
            install,
            uninstall,
            yes,
        } => {
            // One shell is supported, so requiring it named was a required
            // argument with a single legal value. Naming it still works.
            let init_shell = init_shell.unwrap_or(shell::InitShell::Zsh);
            if uninstall {
                shell::uninstall(init_shell)?;
            } else if install {
                shell::install(init_shell, yes)?;
            } else {
                // Straight to stdout so `eval "$(knaix shell-init zsh)"` works;
                // anything else here would be evaluated as shell code.
                print!("{}", shell::init_script(init_shell)?);
            }
            return Ok(());
        }

        Commands::Completions { .. } => unreachable!("handled before config/update setup"),
        Commands::Api {
            action,
            node_id,
            node,
            shell,
            dotenv,
            replace_keys,
        } => {
            let fallback = project_node(None, project.as_ref());
            match action {
                Some(act) => api::dispatch(&ctx, act, fallback).await?,
                None => {
                    api::run(
                        &ctx,
                        project_node(node_id.or(node), project.as_ref()),
                        shell,
                        dotenv,
                        replace_keys,
                    )
                    .await?;
                }
            }
        }

        Commands::Mcp {
            action,
            node_id,
            node,
            replace_keys,
        } => {
            let fallback = project_node(None, project.as_ref());
            match action {
                Some(act) => mcp::dispatch(&ctx, act, fallback).await?,
                None => {
                    mcp::run(
                        &ctx,
                        project_node(node_id.or(node), project.as_ref()),
                        replace_keys,
                    )
                    .await?;
                }
            }
        }

        Commands::Verify {
            path,
            version,
            strict,
        } => {
            verify::run(&ctx, path, version, strict).await?;
        }

        Commands::Update { check, version } => {
            update::run(&ctx, check, version).await?;
        }

        Commands::Memory {
            node_id,
            node,
            file,
        } => {
            let node_id = project_node(node.or(node_id), project.as_ref());
            if let Some(target) = nodes::resolve_target(&ctx, node_id.clone()).await? {
                let key = nodes::memory_key(&target);
                nodes::view_memory(&ctx, &key, file.as_deref()).await?;
            }
        }
    }

    let _ = tokio::time::timeout(std::time::Duration::from_millis(50), update_task).await;

    // The banner is commentary, and it goes to stdout after whatever the
    // command printed. On a JSON run that lands after the document and makes it
    // unparseable, which turns an available upgrade into a broken pipeline for
    // anyone who scripted the command. Quiet suppresses it for the same reason
    // it suppresses every other aside.
    if ctx.output_format != "json" && !ctx.quiet && !reports_its_own_version {
        update::print_update_banner();
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{local_node_remedy, subcommand_of, Cli};
    use clap::CommandFactory;

    /// Parse a command line the way `run` does, and name its subcommand.
    fn subcommand_from(args: &[&str]) -> Option<String> {
        let matches = Cli::command().try_get_matches_from(args).ok()?;
        subcommand_of(&matches)
    }

    /// The note is chosen by the command that failed, and the command is not at
    /// a fixed position: `-o` and `-q` are global. Reading it off the argument
    /// list put `knaix -o json ls` on the branch meant for other commands, so
    /// the advice this release removed came back in the form a script uses.
    ///
    /// Covered here rather than end to end because the note itself only prints
    /// when Docker reports a running container, so an end-to-end test of it
    /// passes or fails on whether the machine happens to have one.
    #[test]
    fn the_subcommand_is_found_whatever_the_argument_order() {
        for args in [
            vec!["knaix", "list"],
            vec!["knaix", "ls"],
            vec!["knaix", "-o", "json", "ls"],
            vec!["knaix", "--output", "json", "list"],
            vec!["knaix", "--quiet", "ls"],
            vec!["knaix", "-o", "json", "list", "--nodes"],
        ] {
            assert_eq!(
                subcommand_from(&args).as_deref(),
                Some("list"),
                "{args:?} did not resolve to the list command"
            );
        }
    }

    /// Aliases resolve to the canonical name, so only one has to be matched on.
    #[test]
    fn other_commands_keep_their_own_names() {
        assert_eq!(
            subcommand_from(&["knaix", "doctor"]).as_deref(),
            Some("doctor")
        );
        assert_eq!(
            subcommand_from(&["knaix", "-q", "metrics"]).as_deref(),
            Some("metrics")
        );
        assert_eq!(subcommand_from(&["knaix"]), None);
        assert_eq!(subcommand_from(&["knaix", "--no-such-flag"]), None);
    }

    #[test]
    fn the_remedy_matches_the_command_that_failed() {
        let listing = local_node_remedy("list");
        assert!(listing.contains("-n local"), "{listing}");
        assert!(
            !listing.contains("use local"),
            "list was offered a default it does not read: {listing}"
        );

        // Everything else does read the default, so it keeps both remedies.
        for other in ["chat", "upload", "metrics", "doctor", ""] {
            let remedy = local_node_remedy(other);
            assert!(remedy.contains("-n local"), "{other}: {remedy}");
            assert!(remedy.contains("use local"), "{other}: {remedy}");
        }
    }

    #[test]
    fn cli_command_tree_passes_clap_debug_assert() {
        Cli::command().debug_assert();
    }
}
