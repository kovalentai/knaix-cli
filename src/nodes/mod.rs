use crate::config::load_config;
use crate::exit::{Code, WithCode};
use crate::upload_filter::{SkipReason, UploadFilter};
use anyhow::{anyhow, Context, Result};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use colored::*;
use futures_util::StreamExt;
use indicatif::{ProgressBar, ProgressState, ProgressStyle};
use reqwest::header::AUTHORIZATION;
use reqwest::multipart;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use tokio::fs::File;
use tokio::io::AsyncWriteExt;
use tokio_util::codec::{BytesCodec, FramedRead};
use walkdir::WalkDir;

mod chat;
mod citations;
mod documents;
mod memory;
mod search;
mod upload;
mod watch;

use chat::find_source;
#[cfg(test)]
use chat::{
    answer_system, build_local_answer_body, history_chars, is_mock_answer, read_scope,
    resend_without_conversation, timing_line, waited_label, SseLineReader, NODE_OUTPUT_CEILING,
};
pub use chat::{
    chat, print_answer_footer, print_answer_json, print_answer_timing, print_scope_note,
    record_turn, Verbosity, HISTORY_CHAR_BUDGET, MAX_ANSWER_TOKENS,
};
#[cfg(test)]
use citations::{citation_source_name, referenced_indexes};
use citations::{node_citations, parse_node_citations, retrieval_progress, stamp_cited};
pub use citations::{print_citations, print_source};
#[cfg(test)]
use documents::resolve_document;
pub use documents::{
    cat_document, checked_k, export_all_documents, export_document, local_documents,
    remove_document, remove_superseded, scope_to_documents, superseded_by,
};
#[cfg(test)]
use memory::memory_file_path;
use memory::NOTES_FILE;
pub use memory::{ingest_note, memory_key, save_note, view_memory};
pub use search::{print_search_results, search, SearchOptions};
use upload::stream_local_ingest_body;
#[cfg(test)]
use upload::upload_local;
pub use upload::{
    looks_like_url, plan_to_json, plan_upload, report_plan, report_url_dry_run, upload,
    upload_single_file, upload_url, validate_upload_url, UploadOptions, UploadPlan,
};
pub use watch::{watch, WatchOptions};

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct Node {
    /// The instance UUID. Every knowledge and chat route is keyed by this, so
    /// it is what the CLI resolves to before touching a node's data; the
    /// human-facing `instance_id` and `name` are only ever inputs.
    pub id: Option<String>,
    pub name: String,
    pub state: String,
    pub instance_id: Option<String>,
    pub private_ip: Option<String>,
    pub model: Option<String>,
    pub config: Option<serde_json::Value>,
}

/// A document as the control plane reports it, and the shape `-o json` emits
/// for every kind of node. Serialized as well as deserialized, so a local
/// node's records can be rendered into it rather than into a second spelling.
#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DocumentSource {
    pub r#type: Option<String>,
    pub name: Option<String>,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Document {
    pub id: String,
    pub source: Option<DocumentSource>,
    pub chunk_count: Option<u64>,
    pub created_at: Option<String>,
}

/// An answer and the passages it was grounded in. The two travel together so
/// every surface can show its sources, not just the one-shot command.
#[derive(Debug)]
pub struct ChatAnswer {
    pub text: String,
    pub citations: Vec<Citation>,
    /// The model that produced the answer. A node running the deterministic
    /// mock reports it here, which is the difference between "this model chose
    /// its citations" and "the pipeline cited whatever ranked first".
    pub model: Option<String>,
    /// Milliseconds from sending the question to the first token arriving.
    ///
    /// Everything before that first token is retrieval, reranking, and prompt
    /// assembly; everything after it is generation. Splitting the two is the
    /// only way to tell a slow knowledge base from a slow model, which is what
    /// `knaix bench` reports. Absent when the answer did not stream.
    pub first_token_ms: Option<u128>,
    /// Milliseconds from sending the question to the last token arriving.
    ///
    /// With `first_token_ms` this splits the wait into the part spent finding
    /// things and the part spent writing, which is the difference between a
    /// slow knowledge base and a slow model.
    pub total_ms: Option<u128>,
    /// The thread this answer belongs to, for a hosted node. Sent back with the
    /// next question so the control plane answers it in context. Absent for a
    /// local node, which has no control plane to keep the thread, and absent
    /// when the control plane could not open one.
    pub conversation_id: Option<String>,
    /// For a document-scoped answer: how many of the named documents' passages
    /// reached the model, against how many there were.
    pub scope: Option<(u64, u64)>,
}

/// What one answer stream produced. A struct rather than a tuple because both
/// readers return it and it now carries five things.
struct StreamOutcome {
    text: String,
    citations: Vec<Citation>,
    model: Option<String>,
    first_token_ms: Option<u128>,
    total_ms: Option<u128>,
    conversation_id: Option<String>,
    scope: Option<(u64, u64)>,
}

/// What a caller wants done with the tokens as they arrive.
///
/// A bool could say "print" but not how, which left the REPL choosing between
/// streaming raw and rendering markdown at the end.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Echo {
    /// Accumulate silently; the caller prints the finished answer, or nothing.
    Silent,
    /// Print each token as it arrives. The only shape safe to pipe: no escapes
    /// are added that were not in the answer.
    Raw,
    /// Render markdown progressively, a line or a fenced block at a time.
    Markdown,
}

impl Echo {
    /// Whether anything is printed as the answer arrives.
    fn prints(self) -> bool {
        self != Echo::Silent
    }
}

/// One prior turn of a conversation, sent to the local node so a follow-up
/// ("what about the exceptions?") is answered in the context of what came
/// before rather than as a fresh, contextless question.
#[derive(serde::Serialize, Clone, Debug, PartialEq)]
pub struct ChatTurn {
    pub role: String,
    pub content: String,
}

/// The node's own default retrieval depth, mirrored so `--k` has a default to
/// show and so an unset value asks for exactly what the node would have done.
pub const DEFAULT_K: u32 = 5;

/// The node clamps depth to this. Matched here so an impossible `--k` is
/// refused with a number the user can act on, rather than silently clamped into
/// something they did not ask for.
pub const MAX_K: u32 = 50;

/// How the node should retrieve for one question.
#[derive(Clone, Debug, PartialEq)]
pub struct Retrieval {
    /// How many passages to admit as context.
    pub k: u32,
    /// Ground the answer in these documents rather than in a search of the
    /// whole corpus. Empty keeps the ordinary top-k path.
    pub document_ids: Vec<String>,
}

impl Default for Retrieval {
    fn default() -> Self {
        Self {
            k: DEFAULT_K,
            document_ids: Vec::new(),
        }
    }
}

/// Everything about one question other than the question.
///
/// Bundled because these travel together through every layer, and because a
/// chat call taking eight positional arguments is one nobody can read.
#[derive(Clone, Debug, Default)]
pub struct AnswerOptions {
    pub verbosity: Verbosity,
    pub retrieval: Retrieval,
}

/// One document the node holds, as `/api/kb/documents` reports it.
///
/// The node's own wire shape, which is not what `-o json` emits: a caller
/// listing documents gets the same records whichever kind of node answered.
/// See `Document::from`.
#[derive(Deserialize, Debug, Clone)]
pub struct NodeDocument {
    #[serde(rename = "document_id")]
    pub document_id: String,
    pub source: Option<String>,
    pub chunks: Option<u64>,
    #[serde(rename = "created_at")]
    pub created_at: Option<String>,
}

impl NodeDocument {
    /// What a person would call this document.
    ///
    /// For display only. Matching on this would compare against the document id
    /// wherever a source name is missing, which is not a name anyone typed.
    pub fn label(&self) -> &str {
        self.source.as_deref().unwrap_or(&self.document_id)
    }
}

/// A local node's record in the shape the control plane reports.
///
/// `-o json` is an interface, and it had come to mean two different things:
/// `id` against `document_id`, a source object against a bare string, camelCase
/// against snake_case, decided by which kind of node happened to answer. A
/// script written against one node silently read nothing from the other. The
/// hosted shape wins because it is the one already published.
///
/// `type` has no local equivalent, so it is null rather than guessed at.
impl From<&NodeDocument> for Document {
    fn from(doc: &NodeDocument) -> Self {
        Document {
            id: doc.document_id.clone(),
            source: Some(DocumentSource {
                r#type: None,
                name: doc.source.clone(),
            }),
            chunk_count: doc.chunks,
            created_at: doc.created_at.clone(),
        }
    }
}

/// One grounded passage the node returned alongside an answer.
#[derive(Deserialize, serde::Serialize, Debug, Clone, Default)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct Citation {
    pub index: Option<u32>,
    pub content: Option<String>,
    pub source: Option<DocumentSource>,
    pub cited: Option<bool>,
}

/// Holds the HTTP client and configuration shared by every request a single
/// command makes, so repeated calls reuse one connection pool and TLS session.
#[derive(Clone)]
pub struct KnaixContext {
    pub config: crate::config::Config,
    pub client: reqwest::Client,
    pub output_format: String,
    /// Suppress commentary, keeping results and errors.
    pub quiet: bool,
    /// Print low-level diagnostic detail to stderr for engineers.
    pub verbose: bool,
}

impl KnaixContext {
    pub fn new(output_format: String) -> Self {
        Self::with_flags(output_format, false, false)
    }

    /// Build a runtime context, failing closed if `--context` / `KNAIX_CONTEXT`
    /// names a nonexistent profile or if `KNAIX_CA_CERT` / `config.ca_cert`
    /// cannot be loaded.
    pub fn try_with_flags(output_format: String, quiet: bool, verbose: bool) -> Result<Self> {
        let config = crate::config::try_load_config()?;
        let client =
            crate::fs_util::http_client(Duration::from_secs(30)).coded(Code::Precondition)?;

        Ok(Self {
            config,
            client,
            output_format,
            quiet,
            verbose,
        })
    }

    pub fn with_flags(output_format: String, quiet: bool, verbose: bool) -> Self {
        let config = load_config();
        let client = crate::fs_util::http_client(Duration::from_secs(30))
            .unwrap_or_else(|_| reqwest::Client::new());

        Self {
            config,
            client,
            output_format,
            quiet,
            verbose,
        }
    }

    /// Print engineering detail to stderr when `--verbose` is active.
    ///
    /// Stays silent under `--quiet` and `-o json` so structured output pipes
    /// are never polluted.
    pub fn debug(&self, line: &str) {
        if self.verbose && !self.quiet && self.output_format != "json" {
            eprintln!("{} {}", "[verbose]".dimmed(), line.dimmed());
        }
    }

    /// Print progress or commentary: what a person watching wants and a script
    /// does not.
    ///
    /// Silenced under `--quiet` and `-o json` so machine-readable stdout is
    /// never corrupted by human status lines.
    pub fn info(&self, line: &str) {
        if !self.quiet && self.output_format != "json" {
            println!("{line}");
        }
    }

    /// Whether to draw progress bars and spinners. They are commentary too, and
    /// on a pipe or JSON run they are noise that no reader will ever redraw.
    pub fn show_progress(&self) -> bool {
        !self.quiet && self.output_format != "json"
    }

    /// A spinner that draws nothing when quiet.
    ///
    /// Hidden rather than skipped so callers keep one code path: a caller that
    /// has to branch around the spinner eventually branches around something
    /// else too.
    pub fn spinner(&self) -> ProgressBar {
        self.drawn(ProgressBar::new_spinner())
    }

    /// A progress bar over a known length, hidden when quiet.
    pub fn progress_bar(&self, len: u64) -> ProgressBar {
        self.drawn(ProgressBar::new(len))
    }

    fn drawn(&self, pb: ProgressBar) -> ProgressBar {
        if self.quiet {
            pb.set_draw_target(indicatif::ProgressDrawTarget::hidden());
        }
        pb
    }

    pub fn get_token(&self) -> Result<&String> {
        self.config
            .token
            .as_ref()
            .context("Not logged in. Run 'knaix login' first.")
            .coded(Code::Auth)
    }
}

/// Where a command should send its work.
///
/// The two differ in more than a base URL: the local node exposes the intent
/// routes directly and needs no credential, while a hosted instance is reached
/// through the control plane, which authorizes the caller and holds the node's
/// key. Keeping them one type means every data command decides once, at the
/// edge, instead of threading a flag through the middle.
#[derive(Clone, Debug)]
pub enum Target {
    /// The node running on this machine. No account, no token.
    Local { base: String, instance_id: String },
    /// An instance the control plane provisioned and authorizes access to.
    Remote { uuid: String },
}

impl Target {
    /// Identifier to show a user; the local node has no meaningful UUID to them.
    pub fn label(&self) -> String {
        match self {
            Target::Local { .. } => crate::local::LOCAL_NODE_ID.to_string(),
            Target::Remote { uuid } => uuid.clone(),
        }
    }

    pub fn is_local(&self) -> bool {
        matches!(self, Target::Local { .. })
    }
}

/// Resolve the local node, failing with the command that would start it.
fn local_target() -> Result<Target> {
    let (base, instance_id) = local_address()?;
    Ok(Target::Local { base, instance_id })
}

/// Where the local node answers and the instance its store is keyed by.
fn local_address() -> Result<(String, String)> {
    let node = crate::local::load()
        .ok_or_else(|| {
            anyhow!(
                "No local node has been started. Run '{}' first.",
                "knaix local up"
            )
        })
        .coded(Code::Precondition)?;
    Ok((node.base_url(), node.instance_id))
}

/// Resolve what a command should act on, local or hosted.
pub async fn resolve_target(
    ctx: &KnaixContext,
    manual_id: Option<String>,
) -> Result<Option<Target>> {
    // The reserved name wins wherever it appears, including as the saved
    // default, so `knaix use local` makes every later command local.
    let named = manual_id
        .clone()
        .or_else(|| ctx.config.default_node_id.clone());
    if named.as_deref() == Some(crate::local::LOCAL_NODE_ID) {
        return local_target().map(Some);
    }

    Ok(resolve_node_id(ctx, manual_id)
        .await?
        .map(|uuid| Target::Remote { uuid }))
}

/// True when a node is the one the user named, by UUID, instance id, or name.
/// Users read the last two off `knaix list`; the routes only accept the first.
fn node_matches(node: &Node, wanted: &str) -> bool {
    node.id.as_deref() == Some(wanted)
        || node.instance_id.as_deref() == Some(wanted)
        || node.name == wanted
}

/// Find a named node in a list already in hand.
///
/// For callers that have fetched the node list for their own reasons and would
/// otherwise fetch it again to resolve one name against it. Shares
/// `node_matches` with the fetching resolvers, so what counts as a match cannot
/// drift between the two paths.
pub(crate) fn find_node<'a>(nodes: &'a [Node], wanted: &str) -> Option<&'a Node> {
    nodes.iter().find(|n| node_matches(n, wanted))
}

/// Fetch the caller's nodes once, for resolution and listing alike.
pub(crate) async fn fetch_nodes(ctx: &KnaixContext) -> Result<Vec<Node>> {
    let token = ctx.get_token()?;
    let url = format!("{}/api/instances", ctx.config.api_url);

    let resp = ctx
        .client
        .get(&url)
        .header(AUTHORIZATION, format!("Bearer {}", token))
        .send()
        .await
        .context("Could not reach the Kovalent API")?;

    if !resp.status().is_success() {
        return Err(anyhow!(
            "Failed to fetch nodes: HTTP {}. Are you logged in?",
            resp.status()
        ))
        .coded(Code::for_status(resp.status().as_u16()));
    }

    let wrapper: serde_json::Value = resp.json().await.unwrap_or_default();
    Ok(serde_json::from_value(wrapper["data"].clone()).unwrap_or_default())
}

/// A duration a person can read at a glance.
///
/// Milliseconds below a second, seconds above one. Four or five digits of
/// milliseconds makes the reader divide before they can react to the number,
/// which is the opposite of what a timing readout is for.
pub fn format_duration_ms(ms: u128) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else {
        format!("{:.1} s", ms as f64 / 1000.0)
    }
}

/// The model name as a person should read it.
///
/// The local node namespaces what it reports as `local:<model>`, which is its
/// own bookkeeping and not something the user chose or would recognise. The
/// raw value is what the node said, so it stays in `--json`; only the display
/// drops the prefix.
pub fn display_model(model: &str) -> &str {
    model.strip_prefix("local:").unwrap_or(model)
}

pub fn format_file_size(bytes: u64) -> String {
    if bytes >= 1_073_741_824 {
        format!("{:.1} GB", bytes as f64 / 1_073_741_824.0)
    } else if bytes >= 1_048_576 {
        format!("{:.1} MB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{} B", bytes)
    }
}

/// The documents a local node holds, as a table.
///
/// No account and no control plane are involved: the node on this machine is
/// asked directly. That is the whole point of the command on a machine that
/// cannot reach the API, so nothing here may reach for a token.
///
/// The table omits the Type column a hosted node's listing carries. The node
/// records a document's source name, not a type, and inferring one from the
/// extension would put a guess in a column the hosted listing fills with fact.
async fn list_local_documents(ctx: &KnaixContext) -> Result<()> {
    let (base, instance_id) = local_address()?;

    let documents = local_documents(ctx, &base, &instance_id).await?;

    if ctx.output_format == "json" {
        let records: Vec<Document> = documents.iter().map(Document::from).collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&records).unwrap_or_default()
        );
        return Ok(());
    }

    if documents.is_empty() {
        println!(
            "{} The local node holds no documents yet. {} ingests one.",
            "Info:".blue(),
            crate::brand::cmd("upload -n local <path>")
        );
        return Ok(());
    }

    println!(
        "\n{}",
        "Knowledge Base for the local node:".bold().underline()
    );
    print_local_node_summary(&documents);
    let mut table = comfy_table::Table::new();
    table.load_preset(comfy_table::presets::UTF8_FULL);
    table.apply_modifier(comfy_table::modifiers::UTF8_ROUND_CORNERS);
    table.set_header(vec!["Name", "Chunks", "Ingested"]);

    for doc in &documents {
        table.add_row(vec![
            doc.label().to_string(),
            doc.chunks.unwrap_or(0).to_string(),
            doc.created_at.clone().unwrap_or_else(|| "N/A".to_string()),
        ]);
    }
    println!("{table}\n");

    Ok(())
}

/// The node the listing came from, above the listing itself.
///
/// The table printed alone, so which node it came from and what was answering
/// on it were a `local status` away.
fn print_local_node_summary(documents: &[NodeDocument]) {
    let node = crate::local::load();
    let summary = crate::local::summarize();
    let chunks: u64 = documents.iter().map(|d| d.chunks.unwrap_or(0)).sum();

    let state = match summary.state.as_str() {
        "running" => "running".green(),
        "none" => "not started".yellow(),
        other => other.yellow(),
    };
    let where_ = summary
        .url
        .or_else(|| node.as_ref().map(|n| n.base_url()))
        .unwrap_or_else(|| "not started".to_string());

    println!("  {}  {}  {}", "local".bold(), state, where_.dimmed());
    println!(
        "  {}",
        format!(
            "{} {}, {} {}, answered by {}",
            documents.len(),
            plural(documents.len(), "document", "documents"),
            chunks,
            plural(chunks as usize, "chunk", "chunks"),
            answering(node.as_ref())
        )
        .dimmed()
    );
    println!();
}

/// What the node answers with, in the words `local status` uses.
fn answering(node: Option<&crate::local::LocalNode>) -> String {
    match node {
        Some(n) => match (&n.model, &n.model_url) {
            (Some(model), Some(url)) => format!("{model} at {url}"),
            (None, Some(url)) => format!("the model at {url}"),
            _ => "the deterministic mock".to_string(),
        },
        None => "the deterministic mock".to_string(),
    }
}

fn plural(n: usize, one: &'static str, many: &'static str) -> &'static str {
    if n == 1 {
        one
    } else {
        many
    }
}

/// The local node as a row in the nodes table, or None where none was started.
///
/// Built from the saved record rather than the container: a stopped node is
/// still a node worth listing.
fn local_node_row() -> Option<Vec<String>> {
    let node = crate::local::load()?;
    let summary = crate::local::summarize();
    let state = match summary.state.as_str() {
        "running" => "running".green(),
        "none" => "not started".yellow(),
        other => other.to_string().yellow(),
    };
    Some(vec![
        crate::local::LOCAL_NODE_ID.bold().white().to_string(),
        node.instance_id.cyan().to_string(),
        state.to_string(),
        node.base_url().blue().to_string(),
        "LOCAL".green().to_string(),
        // What answers: a server named without a model is still a model.
        match (&node.model, &node.model_url) {
            (Some(m), _) => m.clone().magenta().to_string(),
            (None, Some(url)) => format!("model at {url}").magenta().to_string(),
            (None, None) => "mock".magenta().to_string(),
        },
    ])
}

/// The local node in the shape the control plane reports a hosted one.
///
/// Built through `Node` for the same reason the document records above are:
/// one shape whichever node answered, and going through the struct means the
/// two cannot drift.
///
/// `id` is the UUID routes are keyed by, `instanceId` the name passed to `-n`.
fn local_node_json() -> Option<serde_json::Value> {
    let node = crate::local::load()?;
    let summary = crate::local::summarize();
    let shaped = Node {
        id: Some(node.instance_id.clone()),
        name: crate::local::LOCAL_NODE_ID.to_string(),
        state: if summary.state == "none" {
            "stopped".to_string()
        } else {
            summary.state
        },
        instance_id: Some(crate::local::LOCAL_NODE_ID.to_string()),
        // A hosted node is reached on a mesh address; this one is on loopback.
        private_ip: None,
        model: node.model.clone(),
        config: None,
    };
    let mut value = serde_json::to_value(&shaped).ok()?;
    // Additive: a hosted node has neither.
    if let Some(obj) = value.as_object_mut() {
        obj.insert("local".to_string(), serde_json::Value::Bool(true));
        obj.insert(
            "url".to_string(),
            serde_json::Value::String(node.base_url()),
        );
    }
    Some(value)
}

fn print_node_table(rows: Vec<Vec<String>>) {
    println!("\n{}", "Your Kovalent Nodes:".bold().underline());
    let mut table = comfy_table::Table::new();
    table.load_preset(comfy_table::presets::UTF8_FULL);
    table.apply_modifier(comfy_table::modifiers::UTF8_ROUND_CORNERS);
    table.set_header(vec!["Name", "ID", "State", "IP", "Type", "Model"]);
    for row in rows {
        table.add_row(row);
    }
    println!("{table}\n");
}

pub async fn list_nodes(ctx: &KnaixContext, node_id: Option<&str>) -> Result<()> {
    // Answered before the token is read, because neither a session nor the
    // control plane has anything to do with it. Reaching for them first is what
    // made this report a DNS failure on a machine that was working fine.
    if node_id == Some(crate::local::LOCAL_NODE_ID) {
        return list_local_documents(ctx).await;
    }

    if let Some(nid) = node_id {
        let token = ctx.get_token()?;
        // The knowledge base of one node. Resolve first: the route is keyed by
        // the instance UUID, but users pass whatever `knaix list` showed them.
        let uuid = resolve_node_uuid(ctx, nid).await?;
        let url = format!("{}/api/knowledge/{}/documents", ctx.config.api_url, uuid);
        let resp = ctx
            .client
            .get(&url)
            .header(AUTHORIZATION, format!("Bearer {}", token))
            .send()
            .await
            .context("Could not reach the Kovalent API")?;

        if resp.status().is_success() {
            let wrapper: serde_json::Value = resp.json().await.unwrap_or_default();
            let docs_val = &wrapper["data"];

            if ctx.output_format == "json" {
                let json_data = serde_json::to_string_pretty(docs_val).unwrap_or_default();
                println!("{}", json_data);
                return Ok(());
            }

            let docs: Vec<Document> = serde_json::from_value(docs_val.clone()).unwrap_or_default();

            if docs.is_empty() {
                println!("{} No documents found in knowledge base.", "Info:".blue());
            } else {
                println!(
                    "\n{}",
                    format!("Knowledge Base for Node {}:", nid)
                        .bold()
                        .underline()
                );
                let mut table = comfy_table::Table::new();
                table.load_preset(comfy_table::presets::UTF8_FULL);
                table.apply_modifier(comfy_table::modifiers::UTF8_ROUND_CORNERS);
                table.set_header(vec!["Name", "Type", "Chunks", "Ingested"]);

                for doc in docs {
                    let source = doc.source.unwrap_or(DocumentSource {
                        r#type: None,
                        name: None,
                    });
                    table.add_row(vec![
                        source.name.unwrap_or_else(|| "N/A".to_string()),
                        source.r#type.unwrap_or_else(|| "N/A".to_string()),
                        doc.chunk_count.unwrap_or(0).to_string(),
                        doc.created_at.unwrap_or_else(|| "N/A".to_string()),
                    ]);
                }
                println!("{table}\n");
            }
        } else {
            return Err(anyhow!("Failed to fetch documents: HTTP {}", resp.status()))
                .coded(Code::for_status(resp.status().as_u16()));
        }
        return Ok(());
    }

    // A local node is a node. An account is what hosted nodes need, not what
    // makes the question answerable, so this one is reported either way.
    let local = local_node_row();
    let token = match ctx.get_token() {
        Ok(token) => token,
        Err(no_session) => {
            if local.is_none() {
                return Err(no_session);
            }
            // Still an array: a table is the one shape a script cannot read.
            if ctx.output_format == "json" {
                let all: Vec<serde_json::Value> = local_node_json().into_iter().collect();
                println!("{}", serde_json::to_string_pretty(&all).unwrap_or_default());
                return Ok(());
            }
            print_node_table(local.into_iter().collect());
            println!(
                "  {}",
                format!(
                    "Hosted nodes are not listed: no session on this machine. {} signs in.",
                    crate::brand::cmd("login")
                )
                .dimmed()
            );
            return Ok(());
        }
    };

    // List Nodes (default behavior)
    let url = format!("{}/api/instances", ctx.config.api_url);

    let resp = ctx
        .client
        .get(&url)
        .header(AUTHORIZATION, format!("Bearer {}", token))
        .send()
        .await
        .context("Could not reach the Kovalent API")?;

    if resp.status().is_success() {
        let wrapper: serde_json::Value = resp.json().await.unwrap_or_default();
        let nodes_val = &wrapper["data"];

        if ctx.output_format == "json" {
            // Last, not first: this list has always been the hosted nodes, and
            // a script reading `.[0]` would otherwise start getting another.
            let mut all = nodes_val.as_array().cloned().unwrap_or_default();
            if let Some(local) = local_node_json() {
                all.push(local);
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::Value::Array(all)).unwrap_or_default()
            );
            return Ok(());
        }

        let nodes: Vec<Node> = serde_json::from_value(nodes_val.clone()).unwrap_or_default();

        if nodes.is_empty() && local.is_none() {
            println!(
                "{} No hosted nodes yet. {} provisions one on your account; {} runs one on this machine with no account.",
                "Info:".blue(),
                crate::brand::cmd("up"),
                crate::brand::cmd("local up")
            );
        } else {
            let mut rows: Vec<Vec<String>> = Vec::new();
            for node in nodes {
                let status = if node.state == "running" {
                    node.state.green()
                } else {
                    node.state.yellow()
                };
                let id_display = node
                    .instance_id
                    .clone()
                    .unwrap_or_else(|| "N/A".to_string());
                let ip_display = node.private_ip.clone().unwrap_or_else(|| "N/A".to_string());

                let mut node_type = "MANAGED".cyan();
                if let Some(cfg) = &node.config {
                    if cfg.get("isByot").and_then(|v| v.as_bool()).unwrap_or(false) {
                        node_type = "BYO TAILNET".yellow();
                    }
                }

                let model = node
                    .model
                    .clone()
                    .unwrap_or_else(|| "Standard".to_string())
                    .magenta();

                rows.push(vec![
                    node.name.bold().white().to_string(),
                    id_display.cyan().to_string(),
                    status.to_string(),
                    ip_display.blue().to_string(),
                    node_type.to_string(),
                    model.to_string(),
                ]);
            }
            // Last, so the table reads in the same order as `-o json`.
            if let Some(local) = local {
                rows.push(local);
            }
            print_node_table(rows);
        }
    } else {
        return Err(anyhow!("Failed to fetch nodes: HTTP {}", resp.status()))
            .coded(Code::for_status(resp.status().as_u16()));
    }
    Ok(())
}

/// Ask which node to act on: one is chosen for you, several are offered in a
/// picker, and with no terminal to show it on, the caller is told how to name one.
pub async fn select_node_interactively(ctx: &KnaixContext) -> Result<Option<String>> {
    use std::io::IsTerminal;
    let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    select_node(ctx, &crate::ask::Terminal, interactive).await
}

/// `select_node_interactively`, given how to ask and whether anyone can answer.
async fn select_node(
    ctx: &KnaixContext,
    ask: &dyn crate::ask::Ask,
    interactive: bool,
) -> Result<Option<String>> {
    let token = ctx.get_token()?;

    // Show spinner while fetching nodes
    let pb = ctx.spinner();
    pb.set_style(
        ProgressStyle::default_spinner()
            .tick_chars("⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏")
            .template("{spinner:.cyan} {msg}")
            .unwrap(),
    );
    pb.set_message("Fetching available nodes...");
    pb.enable_steady_tick(Duration::from_millis(100));

    let url = format!("{}/api/instances", ctx.config.api_url);

    let resp = ctx
        .client
        .get(&url)
        .header(AUTHORIZATION, format!("Bearer {}", token))
        .send()
        .await
        .context("Could not reach the Kovalent API")?;

    if !resp.status().is_success() {
        pb.finish_and_clear();
        return Err(anyhow!(
            "Failed to fetch node list (HTTP {}). Are you logged in?",
            resp.status()
        ))
        .coded(Code::for_status(resp.status().as_u16()));
    }

    let wrapper: serde_json::Value = resp.json().await.unwrap_or_default();
    let nodes_val = &wrapper["data"];
    let nodes = serde_json::from_value::<Vec<Node>>(nodes_val.clone())
        .context("Failed to parse node list from API")?;

    pb.finish_and_clear();

    if nodes.is_empty() {
        ctx.info(&format!(
            "{} No hosted nodes yet. {} provisions one on your account; {} runs one on this machine with no account.",
            "Info:".blue(),
            crate::brand::cmd("up"),
            crate::brand::cmd("local up")
        ));
        return Ok(None);
    }

    // Auto-select if only one node exists. Report the friendly name but return
    // the UUID, which is what every data route is keyed by.
    if nodes.len() == 1 {
        ctx.info(&format!(
            "{} Auto-selected node: {}",
            "Info:".blue(),
            nodes[0].name.cyan()
        ));
        return node_uuid(&nodes[0]).map(Some);
    }

    // Several, and nobody to ask: a picker here would wait for keys that never
    // come, so say how to choose instead.
    if !interactive {
        let names: Vec<&str> = nodes.iter().map(|n| n.name.as_str()).collect();
        return Err(anyhow!(
            "Choose a node to ask: you have {} ({}). Pass -n <name>, or run 'knaix use <name>' to make one the default.",
            nodes.len(),
            names.join(", ")
        ))
        .coded(Code::Usage);
    }

    let items: Vec<String> = nodes
        .iter()
        .map(|n| {
            let status = if n.state == "running" {
                n.state.green().to_string()
            } else {
                n.state.yellow().to_string()
            };
            format!("{} ({})", n.name, status)
        })
        .collect();

    if let Some(index) = ask.pick("Select a node", &items, 0, true) {
        return node_uuid(&nodes[index]).map(Some);
    }

    Ok(None)
}

/// The UUID a node's data routes are keyed by, or an error naming the node.
pub(crate) fn node_uuid(node: &Node) -> Result<String> {
    let id = node.id.clone().ok_or_else(|| {
        anyhow!(
            "Node {} has no instance UUID; the control plane is too old for this CLI.",
            node.name
        )
    })?;
    // The id names the node's notes directory and goes into request paths, so
    // one the server sent as `../..` would file a note outside ~/.knaix/memory.
    if crate::stdin_arg::checked_name("id", &id).is_err() {
        return Err(anyhow!(
            "Node {} has an id that is not a plain name: {:?}",
            node.name,
            id
        ));
    }
    Ok(id)
}

/// Turn anything the user can read off `knaix list` -- UUID, instance id, or
/// name -- into the instance UUID the knowledge and chat routes require.
pub async fn resolve_node_uuid(ctx: &KnaixContext, wanted: &str) -> Result<String> {
    let nodes = fetch_nodes(ctx).await?;
    match nodes.iter().find(|n| node_matches(n, wanted)) {
        Some(node) => node_uuid(node),
        None => Err(anyhow!(
            "No node matches '{}'. Run 'knaix list' to see your nodes.",
            wanted
        ))
        .coded(Code::NotFound),
    }
}

/// Resolves the node to act on, always as an instance UUID.
/// 1. If `manual_id` is Some, resolve exactly that (no failover).
/// 2. Otherwise try the default node from config.
/// 3. If there is no default, or it is gone or not running, offer selection.
pub async fn resolve_node_id(
    ctx: &KnaixContext,
    manual_id: Option<String>,
) -> Result<Option<String>> {
    if let Some(id) = manual_id {
        return resolve_node_uuid(ctx, &id).await.map(Some);
    }

    // Signed out, the default cannot be checked and the selection below
    // reports the missing session.
    if let Some(ref def_id) = ctx.config.default_node_id {
        // Validate the default before committing to it, so a stopped or
        // deleted node prompts instead of failing mid-command.
        if let Ok(nodes) = fetch_nodes(ctx).await {
            match nodes.iter().find(|n| node_matches(n, def_id)) {
                Some(node) if node.state == "running" => return node_uuid(node).map(Some),
                Some(node) => ctx.info(&format!(
                    "{} Default node [{}] is {}, falling back to selection...",
                    "Info:".blue(),
                    def_id.cyan(),
                    node.state.yellow()
                )),
                None => ctx.info(&format!(
                    "{} Default node [{}] no longer exists, falling back to selection...",
                    "Info:".blue(),
                    def_id.cyan()
                )),
            }
        }
    }

    // Fallback: full interactive selector
    select_node_interactively(ctx).await
}

/// Health and latency for the local node, measured against it directly.
///
/// The control plane's metrics route reports what *it* can see of a hosted
/// node. There is no control plane here, and the node is one hop away on
/// loopback, so the honest number is the one measured from this machine.
async fn get_local_metrics(ctx: &KnaixContext, base: &str) -> Result<()> {
    let url = format!("{}/health", base);
    let started = std::time::Instant::now();
    let resp = ctx.client.get(&url).send().await.with_context(|| {
        format!(
            "Could not reach the local node at {}. Is it running? Try 'knaix local status'.",
            base
        )
    })?;
    let latency = started.elapsed().as_millis();

    let healthy = resp.status().is_success();
    let body: serde_json::Value = resp.json().await.unwrap_or_default();

    if ctx.output_format == "json" {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "node": crate::local::LOCAL_NODE_ID,
                "url": base,
                "healthy": healthy,
                "latencyMs": latency,
                "ready": body["ready"],
                "binding": body["binding"],
                "tier": body["tier"],
                "peers": body["peers"],
            }))?
        );
        return Ok(());
    }

    println!("\n{}", "Local node health:".bold().underline());
    let mut table = comfy_table::Table::new();
    table.load_preset(comfy_table::presets::UTF8_FULL);
    table.apply_modifier(comfy_table::modifiers::UTF8_ROUND_CORNERS);
    table.set_header(vec!["Metric", "Value"]);
    table.add_row(vec![
        "Status".dimmed().to_string(),
        if healthy && body["ready"].as_bool().unwrap_or(false) {
            "HEALTHY".green().to_string()
        } else {
            "NOT READY".yellow().to_string()
        },
    ]);
    table.add_row(vec!["URL".dimmed().to_string(), base.cyan().to_string()]);
    table.add_row(vec![
        "Latency".dimmed().to_string(),
        format!("{}ms", latency).blue().to_string(),
    ]);
    table.add_row(vec![
        "Binding".dimmed().to_string(),
        body["binding"].as_str().unwrap_or("unknown").to_string(),
    ]);
    table.add_row(vec![
        "Tier".dimmed().to_string(),
        body["tier"].as_str().unwrap_or("unknown").to_string(),
    ]);
    table.add_row(vec![
        "Peers".dimmed().to_string(),
        body["peers"]
            .as_array()
            .map(|a| a.len())
            .unwrap_or(0)
            .to_string(),
    ]);
    println!("{table}\n");
    Ok(())
}

pub async fn get_metrics_for(ctx: &KnaixContext, target: &Target) -> Result<()> {
    match target {
        Target::Local { base, .. } => get_local_metrics(ctx, base).await,
        Target::Remote { uuid } => get_metrics(ctx, uuid).await,
    }
}

pub async fn get_metrics(ctx: &KnaixContext, node_id: &str) -> Result<()> {
    let token = ctx.get_token()?;

    let pb = ctx.spinner();
    pb.set_style(
        ProgressStyle::default_spinner()
            .tick_chars("⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏")
            .template("{spinner:.cyan} {msg}")
            .unwrap(),
    );
    pb.set_message(format!("Fetching metrics for {}...", node_id.cyan()));
    pb.enable_steady_tick(Duration::from_millis(100));

    let url = format!("{}/api/nodes/{}/health", ctx.config.api_url, node_id);

    match ctx
        .client
        .get(&url)
        .header(AUTHORIZATION, format!("Bearer {}", token))
        .send()
        .await
    {
        Ok(resp) => {
            if resp.status().is_success() {
                let data: serde_json::Value = resp.json().await.unwrap_or_default();

                if ctx.output_format == "json" {
                    pb.finish_and_clear();
                    let json_data = serde_json::to_string_pretty(&data).unwrap_or_default();
                    println!("{}", json_data);
                    return Ok(());
                }

                pb.finish_and_clear();
                println!("\n{}", "Node Health & Metrics:".bold().underline());

                let mut table = comfy_table::Table::new();
                table.load_preset(comfy_table::presets::UTF8_FULL);
                table.apply_modifier(comfy_table::modifiers::UTF8_ROUND_CORNERS);
                table.set_header(vec!["Metric", "Value"]);

                table.add_row(vec![
                    "Node ID".dimmed().to_string(),
                    data["nodeId"]
                        .as_str()
                        .unwrap_or(node_id)
                        .white()
                        .to_string(),
                ]);
                table.add_row(vec![
                    "Name".dimmed().to_string(),
                    data["nodeName"]
                        .as_str()
                        .unwrap_or("Unknown")
                        .cyan()
                        .to_string(),
                ]);

                let healthy = data["healthy"].as_bool().unwrap_or(false);
                let status_str = if healthy {
                    "HEALTHY".green()
                } else {
                    "UNHEALTHY".red()
                };
                table.add_row(vec!["Status".dimmed().to_string(), status_str.to_string()]);

                if let Some(latency) = data["latencyMs"].as_f64() {
                    table.add_row(vec![
                        "Latency".dimmed().to_string(),
                        format!("{}ms", latency).blue().to_string(),
                    ]);
                }

                table.add_row(vec![
                    "Checked".dimmed().to_string(),
                    data["checkedAt"]
                        .as_str()
                        .unwrap_or("N/A")
                        .dimmed()
                        .to_string(),
                ]);

                println!("{table}\n");
                Ok(())
            } else {
                pb.finish_and_clear();
                Err(anyhow!("Failed to fetch metrics: HTTP {}", resp.status()))
                    .coded(Code::for_status(resp.status().as_u16()))
            }
        }
        Err(e) => {
            pb.finish_and_clear();
            Err(e).context("Networking error during metrics request")
        }
    }
}

pub async fn get_logs_for(ctx: &KnaixContext, target: &Target, lines: usize) -> Result<()> {
    match target {
        // The node is a container on this machine; its logs are docker's, and
        // going through a control plane to reach them would be absurd.
        Target::Local { .. } => crate::local::logs(lines, ctx.output_format == "json"),
        Target::Remote { uuid } => get_logs(ctx, uuid, lines).await,
    }
}

pub async fn get_logs(ctx: &KnaixContext, node_id: &str, lines: usize) -> Result<()> {
    let token = ctx.get_token()?;

    let pb = ctx.spinner();
    pb.set_style(
        ProgressStyle::default_spinner()
            .tick_chars("⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏")
            .template("{spinner:.cyan} {msg}")
            .unwrap(),
    );
    pb.set_message(format!(
        "Fetching last {} lines from {}...",
        lines,
        node_id.cyan()
    ));
    pb.enable_steady_tick(Duration::from_millis(100));

    let url = format!(
        "{}/api/nodes/{}/logs?limit={}",
        ctx.config.api_url, node_id, lines
    );

    match ctx
        .client
        .get(&url)
        .header(AUTHORIZATION, format!("Bearer {}", token))
        .send()
        .await
    {
        Ok(resp) => {
            pb.finish_and_clear();
            if resp.status().is_success() {
                let data: serde_json::Value = resp.json().await.unwrap_or_default();

                if ctx.output_format == "json" {
                    let lines: Vec<&str> = match &data["logs"] {
                        serde_json::Value::Array(rows) => {
                            rows.iter().filter_map(|r| r.as_str()).collect()
                        }
                        serde_json::Value::String(s) => s.lines().collect(),
                        _ => Vec::new(),
                    };
                    let v = serde_json::json!({ "lines": lines });
                    println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
                    return Ok(());
                }
                println!(
                    "\n{}",
                    format!("--- Logs: {} (last {}) ---", node_id, lines).dimmed()
                );
                if let Some(rows) = data["logs"].as_array() {
                    for row in rows {
                        if let Some(msg) = row.as_str() {
                            println!("{}", msg);
                        }
                    }
                } else if let Some(msg) = data["logs"].as_str() {
                    println!("{}", msg);
                } else {
                    println!("{}", "No logs available.".yellow());
                }

                println!("{}", "--- End ---".dimmed());
                Ok(())
            } else {
                Err(anyhow!("Failed to fetch logs: HTTP {}", resp.status()))
                    .coded(Code::for_status(resp.status().as_u16()))
            }
        }
        Err(e) => {
            pb.finish_and_clear();
            Err(e).context("Networking error during logs request")
        }
    }
}

pub async fn up(ctx: &KnaixContext) -> Result<()> {
    let token = ctx.get_token()?;

    let pb = ctx.spinner();
    pb.set_style(
        ProgressStyle::default_spinner()
            .tick_chars("⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏")
            .template("{spinner:.cyan} {msg}")
            .unwrap(),
    );
    pb.set_message("Requesting compute...");
    pb.enable_steady_tick(Duration::from_millis(100));

    let url = format!("{}/api/instances", ctx.config.api_url);
    // Send no tier or deployment mode: the control plane derives both from the
    // caller's subscription, and a hardcoded tier here would silently ask for
    // the wrong placement on any account that is not Community.
    let payload = serde_json::json!({});

    match ctx
        .client
        .post(&url)
        .header(AUTHORIZATION, format!("Bearer {}", token))
        // Provisioning pulls an image and boots a container, which routinely
        // outlasts the client's default timeout. Timing out here abandons a
        // request the control plane is still working on, so the node appears
        // minutes later with no sign the command created it.
        .timeout(Duration::from_secs(300))
        .json(&payload)
        .send()
        .await
    {
        Ok(resp) => {
            if resp.status().is_success() {
                let data: serde_json::Value = resp.json().await.unwrap_or_default();

                // The provisioning response reports status, not an identifier,
                // so name the node only when one actually came back rather than
                // inventing a placeholder and telling the user to look it up.
                let instance_id = data
                    .get("data")
                    .and_then(|d| d.get("instanceId"))
                    .and_then(|i| i.as_str());

                match instance_id {
                    Some(id) => pb.finish_with_message(format!(
                        "{} Node {} requested.",
                        "✓".green(),
                        id.cyan()
                    )),
                    None => pb.finish_with_message(format!("{} Node requested.", "✓".green())),
                }
                match instance_id {
                    Some(id) => println!(
                        "  Boot takes a few minutes. Check on it with {} or {}.",
                        crate::brand::cmd("list"),
                        crate::brand::cmd(&format!("metrics {}", id))
                    ),
                    None => println!(
                        "  Boot takes a few minutes. Run {} to see it come up.",
                        crate::brand::cmd("list")
                    ),
                }
            } else {
                let status = resp.status();
                pb.finish_and_clear();
                let err_msg = resp.json::<serde_json::Value>().await.unwrap_or_default();
                let err_str = err_msg["error"].as_str().unwrap_or("Unknown error");
                return Err(anyhow!(
                    "Failed to provision node: HTTP {} - {}",
                    status,
                    err_str
                ))
                .coded(Code::for_status(status.as_u16()));
            }
        }
        Err(e) => {
            pb.finish_and_clear();
            return Err(e).context("Networking error during provisioning request");
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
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
                verbose: false,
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
            let picked =
                select_node(&ctx(&one.url, Some("sess"), None), &script(vec![]), true).await;
            assert_eq!(picked.unwrap().as_deref(), Some("u-1"));
            assert_eq!(one.calls()[0].auth.as_deref(), Some("Bearer sess"));

            let none = fake_api(vec![(INSTANCES, 200, json!({"data": []}))]).await;
            let picked =
                select_node(&ctx(&none.url, Some("sess"), None), &script(vec![]), true).await;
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
            verbose: false,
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

    #[test]
    fn plan_upload_blocks_sensitive_files_and_secrets_unless_allowed() {
        let home = crate::config::ScratchHome::new();
        let dir = home.0.join("corpus");
        std::fs::create_dir_all(&dir).unwrap();
        let clean = dir.join("readme.md");
        let env_file = dir.join(".env");
        let leaked = dir.join("notes.md");
        std::fs::write(&clean, "hello world").unwrap();
        std::fs::write(&env_file, "DATABASE_URL=postgres://localhost").unwrap();
        std::fs::write(
            &leaked,
            concat!("token = ghp_", "000000000000000000000000000000000000"),
        )
        .unwrap();

        let ctx = KnaixContext {
            config: crate::config::Config::default(),
            client: reqwest::Client::new(),
            output_format: "text".into(),
            quiet: true,
            verbose: false,
        };
        let strict = UploadOptions {
            include: vec![],
            exclude: vec![],
            all: false,
            allow_secrets: false,
        };

        // Single sensitive file -> Code::Denied
        let err = plan_upload(&ctx, env_file.to_str().unwrap(), &strict)
            .err()
            .unwrap();
        assert_eq!(crate::exit::code_of(&err), Code::Denied);

        // Single file containing secret -> Code::Denied
        let err = plan_upload(&ctx, leaked.to_str().unwrap(), &strict)
            .err()
            .unwrap();
        assert_eq!(crate::exit::code_of(&err), Code::Denied);

        // Directory scan skips both sensitive file and secret-bearing file
        let plan = plan_upload(&ctx, dir.to_str().unwrap(), &strict).unwrap();
        assert_eq!(plan.queue, vec![clean.clone()]);
        assert!(plan
            .summary
            .skipped
            .iter()
            .any(|(n, r)| n == ".env" && *r == SkipReason::SensitiveFile));
        assert!(plan
            .summary
            .skipped
            .iter()
            .any(|(n, r)| n == "notes.md" && *r == SkipReason::ContainsSecret));

        // --allow-secrets overrides both checks
        let permissive = UploadOptions {
            include: vec![],
            exclude: vec![],
            all: true,
            allow_secrets: true,
        };
        assert!(plan_upload(&ctx, env_file.to_str().unwrap(), &permissive).is_ok());
        assert!(plan_upload(&ctx, leaked.to_str().unwrap(), &permissive).is_ok());
        let plan = plan_upload(&ctx, dir.to_str().unwrap(), &permissive).unwrap();
        assert_eq!(plan.queue.len(), 3);
    }
}
