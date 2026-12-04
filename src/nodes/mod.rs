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
#[cfg(test)]
mod tests;
mod upload;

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
    cat_document, checked_k, export_document, local_documents, remove_document, remove_superseded,
    scope_to_documents, superseded_by,
};
#[cfg(test)]
use memory::memory_file_path;
use memory::NOTES_FILE;
pub use memory::{ingest_note, memory_key, save_note, view_memory};
use upload::stream_local_ingest_body;
#[cfg(test)]
use upload::upload_local;
pub use upload::{plan_upload, report_plan, upload, upload_single_file, UploadOptions};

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
}

impl KnaixContext {
    pub fn new(output_format: String) -> Self {
        Self::with_quiet(output_format, false)
    }

    pub fn with_quiet(output_format: String, quiet: bool) -> Self {
        let config = load_config();
        let client = crate::fs_util::http_client(Duration::from_secs(30))
            .unwrap_or_else(|_| reqwest::Client::new());

        Self {
            config,
            client,
            output_format,
            quiet,
        }
    }

    /// Print progress or commentary: what a person watching wants and a script
    /// does not.
    ///
    /// Only this is silenced. Results still print and errors still reach
    /// stderr, because a quiet flag that could hide a failure would make every
    /// script using it less safe than one that did not.
    pub fn info(&self, line: &str) {
        if !self.quiet {
            println!("{line}");
        }
    }

    /// Whether to draw progress bars and spinners. They are commentary too, and
    /// on a pipe they are noise that no reader will ever redraw.
    pub fn show_progress(&self) -> bool {
        !self.quiet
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
        println!(
            "{} No hosted nodes yet. {} provisions one on your account; {} runs one on this machine with no account.",
            "Info:".blue(),
            crate::brand::cmd("up"),
            crate::brand::cmd("local up")
        );
        return Ok(None);
    }

    // Auto-select if only one node exists. Report the friendly name but return
    // the UUID, which is what every data route is keyed by.
    if nodes.len() == 1 {
        println!(
            "{} Auto-selected node: {}",
            "Info:".blue(),
            nodes[0].name.cyan()
        );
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
                Some(node) => println!(
                    "{} Default node [{}] is {}, falling back to selection...",
                    "Info:".blue(),
                    def_id.cyan(),
                    node.state.yellow()
                ),
                None => println!(
                    "{} Default node [{}] no longer exists, falling back to selection...",
                    "Info:".blue(),
                    def_id.cyan()
                ),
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
