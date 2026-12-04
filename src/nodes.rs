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
const MIN_RERANK_SCORE: f64 = 0.0;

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
fn local_policy(retrieval: &Retrieval) -> serde_json::Value {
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
const NODE_OUTPUT_CEILING: u32 = 1024;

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
    fn max_tokens(self) -> u32 {
        match self {
            Verbosity::Brief => NODE_OUTPUT_CEILING / 4,
            Verbosity::Normal => NODE_OUTPUT_CEILING,
            Verbosity::Detailed => MAX_ANSWER_TOKENS,
        }
    }

    /// The wire name the control plane reads. A hosted node is prompted there,
    /// so the level travels rather than the prompt it produces.
    fn as_str(self) -> &'static str {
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
fn answer_system(verbosity: Verbosity) -> String {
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

fn history_chars(history: &[ChatTurn]) -> usize {
    history.iter().map(|t| t.content.len()).sum()
}

/// Drop whole oldest user/assistant pairs until the transcript fits the budget,
/// always keeping at least the most recent exchange so a follow-up still has its
/// immediate context even when a single turn is unusually long.
fn trim_history(history: &mut Vec<ChatTurn>, char_budget: usize) {
    while history.len() > 2 && history_chars(history) > char_budget {
        history.drain(0..2);
    }
}

/// Build the body for the local answer route in one place, so the system prompt
/// and history it sends can be checked by a test without a live node.
fn build_local_answer_body(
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
async fn already_filed(ctx: &KnaixContext, target: &Target, name: &str) -> usize {
    match documents_of(ctx, target).await {
        Ok(documents) => documents_named(&documents, name).len(),
        // Only decides whether to warn, so a failed listing is not worth
        // failing the ingest over.
        Err(_) => 0,
    }
}

/// "1 copy" / "2 copies", where the number is worth showing.
fn plural_count(n: usize, one: &'static str, many: &'static str) -> String {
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
fn one_document<'a>(documents: &'a [Document], wanted: &str) -> Result<&'a Document> {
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

/// How long a wait has to run before the spinner puts a number on it. Under
/// this, a count is noise on an answer that is about to arrive anyway.
const WAITED_AFTER: Duration = Duration::from_secs(5);

/// How the elapsed wait reads once it is worth showing.
///
/// Written against a duration rather than the progress state so the thresholds
/// can be tested without a live bar.
fn waited_label(elapsed: Duration) -> String {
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
fn chat_spinner(ctx: &KnaixContext) -> ProgressBar {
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
fn resend_without_conversation(status: u16, body: &serde_json::Value, sent_one: bool) -> bool {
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
async fn chat_local(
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
async fn chat_local_blocking(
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
struct SseLineReader {
    buf: Vec<u8>,
}

impl SseLineReader {
    fn push(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }

    fn next_line(&mut self) -> Option<String> {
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
async fn read_local_answer_stream(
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

/// Map the node's citation shape onto the CLI's.
///
/// The node keeps provenance under `metadata`, where its store put it, and does
/// not mark which passages the answer used -- the control plane derives that
/// from its own stream. Answering directly, the only record of what was used is
/// the answer text, so read the `[n]` markers back out of it. A passage the
/// answer never referenced is context the model saw, not a source it cited, and
/// showing the two alike would overstate what the answer rests on.
fn node_citations(raw: &serde_json::Value, answer: &str) -> Vec<Citation> {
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
fn parse_node_citations(raw: &serde_json::Value) -> Vec<Citation> {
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

/// How much of a scoped answer's documents reached the model.
///
/// Absent for an ordinary question, and absent from a node that predates
/// document scoping, which is the same thing as far as the reader is concerned:
/// nothing to say about a scope that was never asked for.
fn read_scope(value: &serde_json::Value) -> Option<(u64, u64)> {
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

/// Mark the passages whose `[n]` markers appear in the finished answer.
fn stamp_cited(citations: &mut [Citation], answer: &str) {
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
fn referenced_indexes(answer: &str) -> Vec<u32> {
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

/// Consume the server-sent event stream, printing tokens as they land.
///
/// The stream carries three kinds of frame: a `meta` event holding the
/// citations, bare `data:` frames holding one token each, and a terminating
/// `done` (or `error`) event. Tokens are printed as they arrive so a long
/// answer feels responsive; the citations are held back and rendered after.
async fn read_chat_stream(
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
fn is_mock_answer(target: &Target, model: Option<&str>) -> bool {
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
const TIMING_SHOWN_AFTER: Duration = WAITED_AFTER;

/// The two halves of a wait worth explaining, or `None` when it is not.
///
/// Separated from the printing so the thresholds, the subtraction and the
/// wording can be tested without capturing stdout.
fn timing_line(answer: &ChatAnswer) -> Option<String> {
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
fn find_source(citations: &[Citation], index: u32) -> Option<&Citation> {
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

/// How a citation names its source in the "Grounded in" list.
///
/// A `/remember` note is stored as a file in the corpus so retrieval can cite
/// it like any document. Shown by its internal filename it means nothing to the
/// reader -- they asked about their README, not a file called
/// `_knaix_durable_memory.md` -- so name it for what it is: their own saved
/// note. The index is left untouched, so the `[n]` the answer refers to still
/// lines up.
fn citation_source_name(citation: &Citation) -> String {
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
const PROGRESS_SOURCES: usize = 2;

/// The progress line shown once retrieval lands and generation begins.
///
/// Both answer streams send the citations before the first token, so the wait
/// for the model is time we can already say something about. Naming the
/// documents turns it into evidence that retrieval found the right ones.
fn retrieval_progress(citations: &[Citation]) -> String {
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

pub async fn upload_single_file(
    ctx: &KnaixContext,
    target: &Target,
    path: &Path,
    file_name: &str,
) -> Result<u64> {
    if let Target::Local { base, instance_id } = target {
        return upload_local(ctx, base, instance_id, path, file_name).await;
    }
    let node_id = &target.label();
    let token = ctx.get_token()?;
    let file_size = tokio::fs::metadata(path)
        .await
        .context("Could not read file metadata")?
        .len();

    ctx.info(&format!(
        "\n  {} {} ({})",
        "Uploading".cyan(),
        file_name.bold().white(),
        format_file_size(file_size).dimmed()
    ));

    let pb = ctx.progress_bar(file_size);
    pb.set_style(
        ProgressStyle::default_bar()
            .template(
                "  {spinner:.cyan} [{bar:40.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec})",
            )
            .unwrap()
            .progress_chars("=>-"),
    );
    pb.enable_steady_tick(Duration::from_millis(100));

    let file = File::open(path).await.context("Could not open file")?;
    let raw_stream = FramedRead::new(file, BytesCodec::new());

    let pb_clone = pb.clone();
    let tracked_stream = raw_stream.map(move |chunk_result| {
        chunk_result.map(|bytes| {
            pb_clone.inc(bytes.len() as u64);
            bytes.freeze()
        })
    });

    let body = reqwest::Body::wrap_stream(tracked_stream);
    let part = multipart::Part::stream_with_length(body, file_size)
        .file_name(file_name.to_string())
        .mime_str("application/octet-stream")
        .unwrap();

    let form = multipart::Form::new().part("file", part);
    // Native ingest: the control plane parses and chunks, and the chunks land
    // in the node's own store rather than a workspace on the node's runtime.
    let url = format!("{}/api/knowledge/{}/documents", ctx.config.api_url, node_id);

    match ctx
        .client
        .post(&url)
        .header(AUTHORIZATION, format!("Bearer {}", token))
        // Sized to the upload, not the default: a large document on a slow
        // link outlasts the 30 seconds that protect quick lookups.
        .timeout(Duration::from_secs(600))
        .multipart(form)
        .send()
        .await
    {
        Ok(resp) => {
            pb.finish_and_clear();
            let status = resp.status();
            let data: serde_json::Value = resp.json().await.unwrap_or_default();

            if status.is_success() && data["success"].as_bool().unwrap_or(false) {
                let chunks = data["data"]["chunkCount"].as_u64().unwrap_or(0);
                ctx.info(&format!(
                    "  {} {} ingested ({} chunk{}).",
                    "✓".green(),
                    file_name.white(),
                    chunks,
                    if chunks == 1 { "" } else { "s" }
                ));
                Ok(chunks)
            } else {
                let err = data["error"].as_str().unwrap_or("Unknown error");
                Err(anyhow!("Upload failed: HTTP {} - {}", status, err))
                    .coded(Code::for_status(status.as_u16()))
            }
        }
        Err(e) => {
            pb.finish_and_clear();
            Err(e).context("Networking error during upload")
        }
    }
}

/// Streams `{"instance_id":...,"filename":...,"content_base64":"<base64>"}`
/// directly from `file` in 48 KiB chunks so peak memory stays ~64 KiB regardless
/// of file size instead of holding raw bytes, base64 text, and serialized JSON
/// simultaneously.
fn stream_local_ingest_body(
    instance_id: &str,
    file_name: &str,
    file: File,
    file_size: u64,
    progress: Option<ProgressBar>,
) -> Result<(reqwest::Body, u64)> {
    use tokio::io::AsyncReadExt;

    let id_json = serde_json::to_string(instance_id)?;
    let name_json = serde_json::to_string(file_name)?;
    let prefix = format!(r#"{{"instance_id":{id_json},"filename":{name_json},"content_base64":""#);
    // Standard padded base64 expands every 3-byte group (rounded up) to 4 bytes,
    // plus 2 bytes for the closing `"}`. Setting Content-Length keeps the body
    // streamed without requiring chunked transfer encoding.
    let content_length = prefix.len() as u64 + file_size.div_ceil(3) * 4 + 2;

    // Divisible by 3 so every non-final chunk encodes without `=` padding.
    const CHUNK_SIZE: usize = 48 * 1024;

    enum State {
        Prefix {
            prefix: String,
            file: File,
            progress: Option<ProgressBar>,
        },
        Body {
            file: File,
            buf: Vec<u8>,
            carry: [u8; 2],
            carry_len: usize,
            progress: Option<ProgressBar>,
        },
        Done,
    }

    let stream = futures_util::stream::unfold(
        State::Prefix {
            prefix,
            file,
            progress,
        },
        |state| async move {
            match state {
                State::Prefix {
                    prefix,
                    file,
                    progress,
                } => Some((
                    Ok::<Vec<u8>, std::io::Error>(prefix.into_bytes()),
                    State::Body {
                        file,
                        buf: vec![0u8; CHUNK_SIZE + 2],
                        carry: [0u8; 2],
                        carry_len: 0,
                        progress,
                    },
                )),
                State::Body {
                    mut file,
                    mut buf,
                    mut carry,
                    mut carry_len,
                    progress,
                } => loop {
                    buf[..carry_len].copy_from_slice(&carry[..carry_len]);
                    match file.read(&mut buf[carry_len..]).await {
                        Ok(0) => {
                            let mut tail = if carry_len > 0 {
                                BASE64.encode(&carry[..carry_len]).into_bytes()
                            } else {
                                Vec::with_capacity(2)
                            };
                            tail.extend_from_slice(br#""}"#);
                            return Some((Ok(tail), State::Done));
                        }
                        Ok(n) => {
                            if let Some(pb) = &progress {
                                pb.inc(n as u64);
                            }
                            let total = carry_len + n;
                            let usable = (total / 3) * 3;
                            let rem = total - usable;
                            carry[..rem].copy_from_slice(&buf[usable..total]);
                            carry_len = rem;
                            if usable == 0 {
                                continue;
                            }
                            let encoded = BASE64.encode(&buf[..usable]).into_bytes();
                            return Some((
                                Ok(encoded),
                                State::Body {
                                    file,
                                    buf,
                                    carry,
                                    carry_len,
                                    progress,
                                },
                            ));
                        }
                        Err(e) => return Some((Err(e), State::Done)),
                    }
                },
                State::Done => None,
            }
        },
    );

    Ok((reqwest::Body::wrap_stream(stream), content_length))
}

/// Send one file to the local node, which parses, chunks and embeds it itself.
///
/// The bytes go as base64 in a JSON body rather than multipart: the node's
/// ingest intent takes one shape for text, a file, or a URL, and a CLI that
/// spoke a second wire format for the same operation would be a second thing to
/// keep in step.
async fn upload_local(
    ctx: &KnaixContext,
    base: &str,
    instance_id: &str,
    path: &Path,
    file_name: &str,
) -> Result<u64> {
    let file_size = tokio::fs::metadata(path)
        .await
        .context("Could not read file metadata")?
        .len();
    ctx.info(&format!(
        "\n  {} {} ({})",
        "Ingesting".cyan(),
        file_name.bold().white(),
        format_file_size(file_size).dimmed()
    ));

    let pb = ctx.progress_bar(file_size);
    pb.set_style(
        ProgressStyle::default_bar()
            .template(
                "  {spinner:.cyan} [{bar:40.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec})",
            )
            .unwrap()
            .progress_chars("=>-"),
    );
    pb.enable_steady_tick(Duration::from_millis(100));

    let file = File::open(path).await.context("Could not read the file")?;
    let (body, content_length) =
        stream_local_ingest_body(instance_id, file_name, file, file_size, Some(pb.clone()))?;

    let resp = match ctx
        .client
        .post(format!("{}/api/kb/ingest", base))
        // Parsing and embedding a large document can outlast the default.
        .timeout(Duration::from_secs(600))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(reqwest::header::CONTENT_LENGTH, content_length)
        .body(body)
        .send()
        .await
    {
        Ok(r) => {
            pb.finish_and_clear();
            r
        }
        Err(e) => {
            pb.finish_and_clear();
            return Err(e).context(
                "Could not reach the local node. Is it running? Try 'knaix local status'.",
            );
        }
    };

    let status = resp.status();
    let body: serde_json::Value = resp.json().await.unwrap_or_default();
    if !status.is_success() {
        let detail = body["message"]
            .as_str()
            .or_else(|| body["error"].as_str())
            .unwrap_or("unknown error");
        return Err(anyhow!("Ingest failed: HTTP {} - {}", status, detail))
            .coded(Code::for_status(status.as_u16()));
    }

    let chunks = body["chunkCount"].as_u64().unwrap_or(0);
    ctx.info(&format!(
        "  {} {} ingested ({} chunk{}), embedded by {}.",
        "\u{2713}".green(),
        file_name.white(),
        chunks,
        if chunks == 1 { "" } else { "s" },
        body["embeddingProvider"]
            .as_str()
            .unwrap_or("the node")
            .dimmed()
    ));
    Ok(chunks)
}

/// What a directory upload did, so the summary can be specific.
#[derive(Default)]
pub struct UploadSummary {
    pub ingested: usize,
    pub chunks: u64,
    pub skipped: Vec<(String, SkipReason)>,
    /// Directories never descended into. Their contents are never walked, so
    /// there is no file count to give -- naming the directories is both cheaper
    /// and more useful than a number.
    pub pruned_dirs: Vec<String>,
    pub failed: Vec<(String, String)>,
}

/// How an upload chooses files. Not whether it sends them: that is decided
/// before this is built, because planning needs no node and sending does.
pub struct UploadOptions {
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub all: bool,
}

/// What an upload would send, worked out without touching the network.
///
/// Separated from sending because deciding which files qualify is entirely
/// local: it reads the directory and the filters and nothing else. Keeping it
/// joined to the send meant `--dry-run` needed a reachable node to answer a
/// question no node is involved in.
pub struct UploadPlan {
    pub queue: Vec<PathBuf>,
    pub summary: UploadSummary,
    /// Set when the caller named one file rather than a directory.
    pub single_file: Option<String>,
}

pub fn plan_upload(
    ctx: &KnaixContext,
    file_path: &str,
    opts: &UploadOptions,
) -> Result<UploadPlan> {
    let base_path = Path::new(file_path);
    if !base_path.exists() {
        return Err(anyhow!("Path not found: {}", file_path)).coded(Code::NotFound);
    }

    let filter = UploadFilter::new(&opts.include, &opts.exclude, opts.all)?;

    if !base_path.is_dir() {
        // A named file is uploaded because it was named. Filters describe how
        // to search a directory, not permission to ignore an explicit request.
        return Ok(UploadPlan {
            queue: vec![base_path.to_path_buf()],
            summary: UploadSummary::default(),
            single_file: Some(file_name_of(base_path)),
        });
    }

    // Said before the walk, not after it. It is the only thing that speaks
    // during a long scan, so printing it once the scan is done makes it a
    // report of the past rather than a sign of life.
    ctx.info(&format!("{} Scanning {}", "Info:".blue(), file_path.bold()));

    let mut queue: Vec<PathBuf> = Vec::new();
    let mut summary = UploadSummary::default();

    let pruned = std::cell::RefCell::new(Vec::new());
    let walker = WalkDir::new(base_path).into_iter().filter_entry(|e| {
        if !e.file_type().is_dir() || e.depth() == 0 {
            return true;
        }
        let name = e.file_name().to_str().unwrap_or_default();
        if filter.should_enter(name) {
            true
        } else {
            pruned.borrow_mut().push(name.to_string());
            false
        }
    });

    for entry in walker.filter_map(|e| e.ok()) {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let relative = path.strip_prefix(base_path).unwrap_or(path);
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);

        match filter.verdict(relative, size) {
            Some(reason) => summary
                .skipped
                .push((relative.display().to_string(), reason)),
            None => queue.push(path.to_path_buf()),
        }
    }

    summary.pruned_dirs = pruned.into_inner();
    summary.pruned_dirs.sort();
    summary.pruned_dirs.dedup();

    Ok(UploadPlan {
        queue,
        summary,
        single_file: None,
    })
}

/// Report a plan without sending anything. Needs no node.
pub fn report_plan(plan: &UploadPlan, file_path: &str) {
    if let Some(name) = &plan.single_file {
        println!("  {} {}", "would ingest".dimmed(), name);
        return;
    }
    report_dry_run(&plan.queue, &plan.summary, Path::new(file_path));
}

/// Send a plan. The plan is made first and separately, so a bad path or a glob
/// that matches nothing is reported before a node is ever resolved: typing a
/// path that does not exist should say so, not ask you to log in.
pub async fn upload(
    ctx: &KnaixContext,
    target: &Target,
    file_path: &str,
    plan: UploadPlan,
    replace: bool,
) -> Result<()> {
    let base_path = Path::new(file_path);

    let UploadPlan {
        queue,
        mut summary,
        single_file,
    } = plan;

    if let Some(file_name) = single_file {
        let superseded = superseded_by(ctx, target, &file_name, replace).await;
        let ingested = upload_single_file(ctx, target, base_path, &file_name).await;
        if ingested.is_ok() {
            remove_superseded(ctx, target, &superseded, &file_name).await;
        }
        return ingested.map(|_| ());
    }

    if queue.is_empty() {
        ctx.info(&format!(
            "{} Nothing to ingest. {} file(s) were skipped; pass {} to see why, or {} to send everything.",
            "Info:".blue(),
            summary.skipped.len(),
            "--dry-run".cyan(),
            "--all".cyan()
        ));
        return Ok(());
    }

    let total = queue.len();
    for (i, path) in queue.iter().enumerate() {
        let file_name = file_name_of(path);
        ctx.info(&format!(
            "  {} {} of {}",
            "[".dimmed(),
            i + 1,
            format!("{}]", total).dimmed()
        ));
        // One bad file must not abandon the rest: a partial ingest that stops
        // wherever it happened to fail is worse than a complete one with a
        // named failure, because nothing says how far it got.
        let superseded = superseded_by(ctx, target, &file_name, replace).await;
        match upload_single_file(ctx, target, path, &file_name).await {
            Ok(chunks) => {
                remove_superseded(ctx, target, &superseded, &file_name).await;
                summary.ingested += 1;
                summary.chunks += chunks;
            }
            Err(e) => {
                println!("  {} {}: {}", "✗".red(), file_name, e);
                summary.failed.push((file_name, e.to_string()));
            }
        }
    }

    if ctx.show_progress() {
        report_summary(&summary);
    }

    if summary.failed.is_empty() {
        Ok(())
    } else {
        Err(anyhow!(
            "{} of {} file(s) failed to ingest",
            summary.failed.len(),
            total
        ))
    }
}

fn file_name_of(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_str()
        .unwrap_or("file")
        .to_string()
}

fn report_dry_run(queue: &[PathBuf], summary: &UploadSummary, base: &Path) {
    println!(
        "\n{}",
        format!("Would ingest {} file(s):", queue.len()).bold()
    );
    for path in queue.iter().take(50) {
        let rel = path.strip_prefix(base).unwrap_or(path);
        println!("  {} {}", "+".green(), rel.display());
    }
    if queue.len() > 50 {
        println!("  {} and {} more", "+".green(), queue.len() - 50);
    }

    if !summary.pruned_dirs.is_empty() {
        println!(
            "\n{} {}",
            "Not descended into:".dimmed(),
            summary.pruned_dirs.join(", ").dimmed()
        );
    }

    if !summary.skipped.is_empty() {
        // Grouped, because a hundred lines of "unsupported type" teaches less
        // than one line saying a hundred were.
        let mut counts: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
        for (_, reason) in &summary.skipped {
            *counts.entry(reason.describe()).or_default() += 1;
        }
        println!(
            "\n{}",
            format!("Skipping {} file(s):", summary.skipped.len()).dimmed()
        );
        for (reason, count) in counts {
            println!("  {} {} ({})", "-".dimmed(), reason.dimmed(), count);
        }
    }
    println!();
}

fn report_summary(summary: &UploadSummary) {
    println!(
        "\n{} Ingested {} file(s), {} chunk(s).",
        "✓".green(),
        summary.ingested,
        summary.chunks
    );
    if !summary.skipped.is_empty() {
        println!(
            "  {} {} skipped (run with {} to see which).",
            "-".dimmed(),
            summary.skipped.len(),
            "--dry-run".cyan()
        );
    }
    for (name, err) in &summary.failed {
        println!("  {} {}: {}", "✗".red(), name, err);
    }
    println!();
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

/// The notes file a `/remember` lands in. One file per node, appended to.
const NOTES_FILE: &str = "_knaix_durable_memory.md";

/// Append a fact to the target's notes file under ~/.knaix/memory.
/// Returns the file written, so the caller can say where the note went.
pub async fn save_note(target: &Target, fact: &str) -> Result<PathBuf> {
    let home_dir = home::home_dir().unwrap_or_else(|| Path::new(".").to_path_buf());
    let mem_dir = home_dir
        .join(".knaix")
        .join("memory")
        .join(memory_key(target));
    tokio::fs::create_dir_all(&mem_dir)
        .await
        .context("Failed to create memory directory")?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(&mem_dir, std::fs::Permissions::from_mode(0o700))
            .await
            .ok();
    }

    let file_path = mem_dir.join(NOTES_FILE);
    if !file_path.exists() {
        tokio::fs::write(&file_path, "# Notes saved from the Knaix REPL\n\n").await?;
    }

    let timestamp_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let entry = format!("- [TS {}]: {}\n", timestamp_secs, fact);

    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file_path)
        .await?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o600);
        file.set_permissions(perms).await.ok();
    }

    file.write_all(entry.as_bytes()).await?;
    Ok(file_path)
}

/// Send the notes file to the node's knowledge base without narrating, so a
/// saved note is retrievable by later questions rather than only sitting on
/// disk. The caller reports the outcome; failing silently would let "saved"
/// mean less than it says.
pub async fn ingest_note(ctx: &KnaixContext, target: &Target, path: &Path) -> Result<()> {
    match target {
        Target::Local { base, instance_id } => {
            let file_size = tokio::fs::metadata(path)
                .await
                .context("Could not read the notes file")?
                .len();
            let file = File::open(path)
                .await
                .context("Could not read the notes file")?;
            let (body, content_length) =
                stream_local_ingest_body(instance_id, NOTES_FILE, file, file_size, None)?;
            let resp = ctx
                .client
                .post(format!("{}/api/kb/ingest", base))
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .header(reqwest::header::CONTENT_LENGTH, content_length)
                .body(body)
                .send()
                .await
                .context("Could not reach the local node")?;
            if resp.status().is_success() {
                Ok(())
            } else {
                Err(anyhow!("HTTP {}", resp.status()))
            }
        }
        Target::Remote { uuid } => {
            upload_single_file_silent(
                ctx.config.clone(),
                uuid.clone(),
                path.to_path_buf(),
                NOTES_FILE.to_string(),
            )
            .await
        }
    }
}

pub async fn upload_single_file_silent(
    config: crate::config::Config,
    node_id: String,
    path: std::path::PathBuf,
    file_name: String,
) -> Result<()> {
    let token = config.token.context("Not logged in")?;
    let file_size = tokio::fs::metadata(&path)
        .await
        .context("Could not read file metadata")?
        .len();

    let file = File::open(&path).await.context("Could not open file")?;
    let raw_stream = FramedRead::new(file, BytesCodec::new());

    let body = reqwest::Body::wrap_stream(raw_stream);
    let part = multipart::Part::stream_with_length(body, file_size)
        .file_name(file_name.clone())
        .mime_str("application/octet-stream")
        .unwrap();

    let form = multipart::Form::new().part("file", part);
    let url = format!("{}/api/knowledge/{}/documents", config.api_url, node_id);
    let client = crate::fs_util::http_client(Duration::from_secs(600))?;

    let resp = client
        .post(&url)
        .header(AUTHORIZATION, format!("Bearer {}", token))
        .multipart(form)
        .send()
        .await?;

    if resp.status().is_success() {
        let data: serde_json::Value = resp.json().await.unwrap_or_default();
        if data["success"].as_bool().unwrap_or(false) {
            Ok(())
        } else {
            Err(anyhow::anyhow!(
                "Upload failed: {}",
                data["error"].as_str().unwrap_or("Unknown")
            ))
        }
    } else {
        Err(anyhow::anyhow!("HTTP {}", resp.status()))
    }
}

/// Directory name a target's memory is filed under.
///
/// Memory has always been local files; the control plane was only ever asked
/// for a name to put on the directory. The local node has a name already.
pub fn memory_key(target: &Target) -> String {
    target.label()
}

/// Where `--file` reads from, given the node's memory directory.
///
/// `join` replaces the directory outright when handed an absolute path, so an
/// unchecked name here reads any file the user can read rather than one of
/// their notes. The listing prints bare file names, and this accepts exactly
/// what that prints.
///
/// Checking the name is not enough on its own. A name that cannot escape can
/// still point somewhere that does: reading follows a symlink, so a link left
/// in the notes directory reads whatever it targets. Both sides are resolved
/// and the file has to still be in the directory afterwards.
fn memory_file_path(memory_dir: &std::path::Path, file_name: &str) -> Result<std::path::PathBuf> {
    let checked = crate::stdin_arg::checked_name("--file", file_name)?;
    let path = memory_dir.join(checked);

    // Only when it resolves. A name that does not exist yet is the caller's
    // "no such note" case, reported below with the listing that fixes it.
    if let (Ok(real), Ok(root)) = (path.canonicalize(), memory_dir.canonicalize()) {
        if real.parent() != Some(root.as_path()) {
            return Err(anyhow!(
                "{} leaves the notes directory for node memory. Only files inside it can be read.",
                file_name
            ))
            .coded(Code::Denied);
        }
    }
    Ok(path)
}

pub async fn view_memory(ctx: &KnaixContext, node_id: &str, file: Option<&str>) -> Result<()> {
    let json = ctx.output_format == "json";
    let home_dir = home::home_dir().unwrap_or_else(|| std::path::Path::new(".").to_path_buf());
    let memory_dir = home_dir.join(".knaix").join("memory").join(node_id);

    if !memory_dir.exists() {
        if json {
            let v = serde_json::json!({ "node": node_id, "files": [] });
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            return Ok(());
        }
        println!(
            "{} No notes saved for node {}. In the REPL, {} saves one.",
            "Info:".blue(),
            node_id.bold(),
            "/remember <fact>".cyan()
        );
        return Ok(());
    }

    if let Some(file_name) = file {
        let file_path = memory_file_path(&memory_dir, file_name)?;

        if !file_path.exists() {
            return Err(anyhow!(
                "No file named {} for node {}. Run 'knaix memory' to list them.",
                file_name,
                node_id
            ));
        }

        let contents = tokio::fs::read_to_string(&file_path)
            .await
            .context("Failed to read memory file")?;

        if json {
            let v = serde_json::json!({ "node": node_id, "file": file_name, "contents": contents });
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            return Ok(());
        }

        println!(
            "\n{} Notes for node {} ({})\n",
            "●".magenta(),
            node_id.bold(),
            file_path.display().to_string().dimmed()
        );

        let skin = termimad::MadSkin::default_dark();
        skin.print_text(&contents);

        println!("\n{}", "--- End ---".dimmed());
    } else {
        if !json {
            println!(
                "\n{} Notes for node {} ({})",
                "●".magenta(),
                node_id.bold(),
                memory_dir.display().to_string().dimmed()
            );
            println!("{}\n", "knaix memory --file <filename> reads one.".dimmed());
        }

        let mut entries = tokio::fs::read_dir(&memory_dir).await?;
        let mut files = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            // `symlink_metadata` does not follow the link, so a link out of the
            // directory is not offered as a note. `is_file` would follow it and
            // list whatever it points at as though it were one.
            let is_plain_file = tokio::fs::symlink_metadata(&path)
                .await
                .map(|m| m.file_type().is_file())
                .unwrap_or(false);
            if is_plain_file {
                if let Some(fname) = path.file_name().and_then(|n| n.to_str()) {
                    files.push(fname.to_string());
                }
            }
        }

        if json {
            files.sort();
            let v = serde_json::json!({ "node": node_id, "files": files });
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            return Ok(());
        }
        if files.is_empty() {
            println!("  No files found.");
        } else {
            files.sort();
            for f in files {
                println!("  {} {}", "-".dimmed(), f.cyan());
            }
        }
        println!();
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
