//! Snapshot and input types; timestamps and sequences match the durable journal.

use otto_llm::{Effort, Item, MentionKind, Usage};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub type SessionId = String;
pub type ProjectId = String;

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct ProjectInfo {
    pub id: ProjectId,
    pub root: String,
    pub created_at: i64,
    /// Latest `updated_at` among the project's sessions, else `created_at`.
    #[serde(default)]
    pub updated_at: i64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    #[default]
    Idle,
    Busy,
    WaitingApproval,
    Error,
    Archived,
}

/// Tokens and cost summed over steps: a session's (`SessionInfo.usage`), a turn's or a period's (`usage.summary`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UsageTotals {
    pub usage: Usage,
    /// What was billed: 0 for a subscription's steps and for models without pricing.
    pub cost_usd: f64,
    /// What the same steps cost at the providers' list (API) prices, each step priced by its own model and
    /// prompt size (long-context tiers) with the catalog's current prices, so older steps are priced too. The
    /// sum of the steps whose model has a list price; `None` when none has (and from older servers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_cost_usd: Option<f64>,
    /// Per provider and model, most API-equivalent cost first (additive; absent from older servers).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub by_model: Vec<ModelUsage>,
}

impl UsageTotals {
    /// Add one step's usage: `cost_usd` billed, `api_cost_usd` at list prices (`None`: unknown),
    /// by `provider` and `model`.
    pub fn add_step(&mut self, provider: &str, model: &str, usage: &Usage, cost_usd: f64, api_cost_usd: Option<f64>) {
        add_usage(&mut self.usage, usage);
        self.cost_usd += cost_usd;
        self.api_cost_usd = add_cost(self.api_cost_usd, api_cost_usd);
        let at = match self.by_model.iter().position(|m| m.provider == provider && m.model == model) {
            Some(at) => at,
            None => {
                self.by_model.push(ModelUsage { provider: provider.into(), model: model.into(), ..ModelUsage::default() });
                self.by_model.len() - 1
            }
        };
        let entry = &mut self.by_model[at];
        add_usage(&mut entry.usage, usage);
        entry.cost_usd += cost_usd;
        entry.api_cost_usd = add_cost(entry.api_cost_usd, api_cost_usd);
        entry.steps = entry.steps.saturating_add(1);
    }
    /// `by_model` most API-equivalent cost first (unknown last), then most tokens, then by name.
    pub fn sort_models(&mut self) {
        self.by_model.sort_by(|a, b| {
            b.api_cost_usd
                .unwrap_or(-1.0)
                .total_cmp(&a.api_cost_usd.unwrap_or(-1.0))
                .then_with(|| (b.usage.total_input() + b.usage.output).cmp(&(a.usage.total_input() + a.usage.output)))
                .then_with(|| (&a.provider, &a.model).cmp(&(&b.provider, &b.model)))
        });
    }
}

fn add_usage(total: &mut Usage, usage: &Usage) {
    total.input = total.input.saturating_add(usage.input);
    total.output = total.output.saturating_add(usage.output);
    total.cache_read = total.cache_read.saturating_add(usage.cache_read);
    total.cache_write = total.cache_write.saturating_add(usage.cache_write);
    total.reasoning = total.reasoning.saturating_add(usage.reasoning);
}

/// A sum of known costs: unknown adds nothing, and stays unknown only while nothing is known.
fn add_cost(total: Option<f64>, cost: Option<f64>) -> Option<f64> {
    match (total, cost) {
        (Some(a), Some(b)) => Some(a + b),
        (a, b) => a.or(b),
    }
}

/// One provider and model's share of a [`UsageTotals`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ModelUsage {
    pub provider: String,
    pub model: String,
    pub usage: Usage,
    /// Billed (0 on a subscription).
    pub cost_usd: f64,
    /// At list (API) prices; `None` when the catalog has no price for the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_cost_usd: Option<f64>,
    /// Model requests (steps) counted.
    #[serde(default)]
    pub steps: u32,
}

/// Every session's usage since `since_ms` (`usage.summary`), each step dated by its turn's start.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UsageSummary {
    pub since_ms: i64,
    pub totals: UsageTotals,
    /// Sessions with usage in the period (sub-agents and archived sessions included).
    pub sessions: u32,
    /// The last 30 days' usage, a day each (days without usage left out), oldest first: days at
    /// `utc_offset_minutes` (the request's; UTC without one).
    #[serde(default)]
    pub days: Vec<UsageDay>,
}

/// One day of [`UsageSummary::days`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UsageDay {
    /// The day's start (ms since the Unix epoch).
    pub start_ms: i64,
    pub usage: Usage,
    pub cost_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_cost_usd: Option<f64>,
}

/// How full the context is: the last request's prompt (`input + cache_read +
/// cache_write`, as the provider reported it) out of the model's window
/// (0 when unknown). `used` is 0 after a compaction until the next step.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ContextUse {
    pub used: u64,
    pub window: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalMode {
    #[default]
    Auto,
    AskOnEffects,
    AskAll,
}

/// Where a fork (`session.fork`) came from: its source session and the
/// sequence its history was copied up to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ForkOrigin {
    pub session_id: SessionId,
    pub at_seq: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct SessionInfo {
    pub id: SessionId,
    pub project_id: ProjectId,
    /// A sub-agent's parent, or a fork's source (then `forked_from` is set too).
    pub parent_id: Option<SessionId>,
    /// Set on a fork (`session.fork`): a top-level session of its own, not a
    /// sub-agent, though `parent_id` names its source. Absent from older servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<ForkOrigin>,
    pub agent: String,
    #[serde(default)]
    pub approval_mode: ApprovalMode,
    pub provider: String,
    pub model: String,
    /// Reasoning effort for models that reason; `None` is the model's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    pub title: String,
    pub cwd: String,
    pub status: SessionStatus,
    pub created_at: i64,
    pub updated_at: i64,
    pub last_seq: i64,
    pub usage: UsageTotals,
    #[serde(default)]
    pub context: ContextUse,
    /// A sub-agent the user stopped holds its report for the parent until it
    /// reports: a later turn, `session.hand_back`, or the next otto start.
    #[serde(default)]
    pub report_held: bool,
    /// The provider's subscription limits as last reported (`plan.usage`);
    /// in `session.view`, `session.list` and `session.update` results only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<otto_llm::PlanUsage>,
}

impl SessionInfo {
    /// A sub-agent: it has a parent and is not a fork. (A fork from an older
    /// server, without `forked_from`, reads as one.)
    #[must_use]
    pub fn is_subagent(&self) -> bool {
        self.parent_id.is_some() && self.forked_from.is_none()
    }
}

/// A session's background job (`job.list`): a shell command started with `background`, after waiting for input,
/// or detached (`shell.detach`); or a media generation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct JobInfo {
    pub job_id: String,
    #[serde(default)]
    pub kind: JobKind,
    /// The shell command, or `generate_video: <prompt>`.
    pub command: String,
    /// The call that started it.
    pub call_id: String,
    /// Its terminal block, when it runs in one.
    #[serde(default)]
    pub block_id: Option<String>,
    /// Unix milliseconds.
    pub started_at: i64,
    /// It ended and reported; listed until it expires (five minutes) or its output is read.
    #[serde(default)]
    pub completed: bool,
    /// Its latest progress message (`Generating with xAI… 40 %, 12 s`).
    #[serde(default)]
    pub progress: Option<String>,
    /// Started with `service`: it never exits by itself (a dev server, a watcher), so nothing waits for it.
    #[serde(default)]
    pub service: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    #[default]
    Shell,
    Media,
}

/// A provider's subscription limits as its last response reported them (`plan.usage`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderPlan {
    pub provider: String,
    pub usage: otto_llm::PlanUsage,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InputPart {
    Text {
        text: String,
    },
    Image {
        mime: String,
        data_base64: String,
    },
    File {
        path: String,
    },
    /// A file stored by `attachment.put`: the model gets a note naming it
    /// (`[attachment att_…: name, mime, size]`), and images downscaled.
    Attachment {
        id: String,
    },
    /// `@target` at this point of the text (`/target` for a skill): an agent,
    /// a project path (a folder ends in `/`), a media model, a studio entity,
    /// canvas or canvas node, or a skill. The model gets a note naming them;
    /// the user item keeps them as `Item::mentions`.
    Mention {
        kind: MentionKind,
        target: String,
    },
}

/// A `files.complete` match: a path relative to `cwd`, folders ending in `/`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileMatch {
    pub path: String,
    pub dir: bool,
}

/// A file the user attached to a session (`attachment.put`); kept until the
/// session is archived.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AttachmentInfo {
    pub id: String,
    pub name: String,
    pub mime: String,
    pub size: u64,
}

/// The most bytes one `attachment.get` returns.
pub const ATTACHMENT_READ: u64 = 4 * 1024 * 1024;

/// Part of an attachment's bytes (`attachment.get`): user files and generated media alike.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AttachmentData {
    pub id: String,
    pub name: String,
    pub mime: String,
    /// The whole file's size.
    pub size: u64,
    /// Where `data_base64` starts in the file.
    pub offset: u64,
    pub data_base64: String,
}

/// What a media provider makes (docs/MEDIA.md).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Image,
    Video,
    Audio,
}

/// Where a media provider's key comes from (docs/MEDIA.md §2.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MediaKeySource {
    /// Its own media key (`media.set_key`).
    Media,
    /// The chat provider's API key of the same id.
    Chat,
    /// An environment variable.
    Env,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MediaModel {
    pub id: String,
    pub kind: MediaKind,
    /// As people say it (`GPT Image 2.5 Flare`).
    pub name: String,
    /// Its `@` mention handle, unique across providers (`gpt-image-2.5-flare`).
    #[serde(default)]
    pub handle: String,
    /// The provider's default for `kind`.
    #[serde(default)]
    pub default: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MediaProviderInfo {
    pub id: String,
    pub name: String,
    pub kinds: Vec<MediaKind>,
    pub connected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<MediaKeySource>,
    #[serde(default)]
    pub models: Vec<MediaModel>,
}

/// `media.models`: one model of the catalog `list_media_models` reads (built-in models, then live families).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MediaModelInfo {
    /// What `model` takes everywhere (`seedance-2.5`).
    pub handle: String,
    /// The built-in model's id, else the family's key.
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub about: String,
    pub kind: MediaKind,
    pub provider: String,
    pub provider_name: String,
    pub connected: bool,
    /// The provider's default for `kind`.
    #[serde(default)]
    pub default: bool,
    /// The kind's chosen default (`media.set_default`).
    #[serde(default)]
    pub chosen: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price: Option<String>,
    /// A built-in model's inputs as listed (`text`, `reference images`, `first/last frame`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<String>,
    /// The media its fields take, any mode: `image`, `video`, `audio`, `file`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub takes: Vec<String>,
    /// Live modes; none: it runs through the quick tool (`generate_image`, …) alone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modes: Vec<MediaModeInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MediaModeInfo {
    /// `text-to-video`, `reference-to-video`, …; empty when the family has one unnamed endpoint.
    pub mode: String,
    pub endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price: Option<String>,
    /// Known when its schema is cached.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub takes: Vec<String>,
}

/// `media.model_schema`: what `media_model_schema` shows, per mode.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MediaModelSchema {
    pub handle: String,
    pub name: String,
    pub kind: MediaKind,
    pub provider: String,
    pub connected: bool,
    /// One with `mode` empty and `endpoint` none for a model run by its quick tool.
    pub modes: Vec<MediaModeSchema>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MediaModeSchema {
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price: Option<String>,
    /// Trimmed JSON Schema of its input (for a quick model: the quick tool's, routing fields left out).
    pub schema: Value,
    pub fields: Vec<MediaFieldInfo>,
}

/// A media field of an input schema (docs/MEDIA.md §3.2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MediaFieldInfo {
    /// `image_urls`, `elements[].frontal_image_url`.
    pub name: String,
    /// `image`, `video`, `audio`, `file`.
    pub media: String,
    #[serde(default)]
    pub many: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<u64>,
    #[serde(default)]
    pub required: bool,
    /// The studio card port it serves (`first_frame`, `reference`, `video`, …), when a run fills it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<String>,
}

/// `studio.preview_card`: the request a card compiles to now, without running it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CardPreview {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compiled: Option<CompiledCard>,
    /// Why it can't run now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<CardProblem>,
    /// Wired cards still queued or running (a run waits for them).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting: Vec<String>,
    /// The ports the chosen (or automatically picked) model takes, as wired now.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<String>,
    /// One per model asked about (`models`), in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fits: Vec<ModelFit>,
}

/// A compiled card: exactly a call of `tool` with `input`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CompiledCard {
    /// `generate_image`, `generate_video`, `generate_audio` or `generate_media`.
    pub tool: String,
    pub input: Value,
    /// The model's handle; empty when the provider picks (audio on Automatic).
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub model_name: String,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    pub prompt: String,
    /// Wired files by port, numbered within each (`reference` 1 is "image 1").
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<CardFile>,
    /// Sizes it couldn't take as asked, options left out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CardFile {
    pub port: String,
    /// From 1, within its port.
    pub index: u32,
    /// Root-relative.
    pub path: String,
    pub label: String,
    /// The request field it fills (`references`, `first_frame`, `video_url`).
    pub field: String,
}

/// Why a card can't run. `code`: `no_provider` (connect a `kind` provider, then run again), `input` (a wire's
/// problem: `Run Keyframe 3 first`, wrong media), `model` (the chosen model can't take what is wired, or is
/// unknown), `invalid` (no prompt, a bad option).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CardProblem {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<MediaKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

/// Whether a model can make a card as wired.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ModelFit {
    /// As asked.
    pub model: String,
    /// The mode it would use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    pub fits: bool,
    /// Why not: `no video input`, `takes 1 reference, 3 wired`, `not connected`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// `studio.mentions`: an `@` candidate of a studio (an entity, a canvas, or, for a `canvas#…` query, one of
/// that canvas's nodes).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StudioMention {
    pub kind: MentionKind,
    /// `characters/mara`, `ep01-pilot`, `ep01-pilot#n_3f2a9c`.
    pub target: String,
    /// `Mara Venn`, `Pilot`, a node's title (a note's first line, a document's file name).
    pub name: String,
    /// The entity's section singular (`Character`, `Place`); `Canvas · Ep 1` for an episode, else `Canvas`; a
    /// node's kind and the frame it sits in (`Video card · Pass 3A`, `Shot`, `Note`, `Document`).
    pub detail: String,
}

/// The provider and model a kind uses by default; `None` fields: automatic (the first connected provider, its default).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MediaChoice {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// `media.status`: every media provider, and each kind's default.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MediaStatus {
    pub providers: Vec<MediaProviderInfo>,
    #[serde(default)]
    pub defaults: std::collections::BTreeMap<MediaKind, MediaChoice>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    #[default]
    Queue,
    Steer,
    Interrupt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Allow,
    Deny,
    AlwaysAllow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Running,
    Done,
    Cancelled,
    Interrupted,
    Error,
}

/// What a turn changed in its session's folder (additive, on `turn.finished` and `SessionView.turns`).
/// In a git work tree `base_tree` and `end_tree` are the `git write-tree` snapshots taken at the turn's start and
/// end (reachable from nothing, so `git gc` may prune them after its grace period), and the counts come from
/// `git diff --numstat` between them. Outside git both are absent and `files` holds the paths otto's edit tools
/// wrote in the turn, with counts of their line changes (a `shell` command's changes aren't seen there).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TurnChanges {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_tree: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_tree: Option<String>,
    /// Changed paths, relative to the repo's top level (else the session's folder), at most
    /// [`TurnChanges::MAX_FILES`]; `more` counts the rest.
    #[serde(default)]
    pub files: Vec<String>,
    /// Changed files beyond `files`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub more: u32,
    /// Lines added and removed in every changed file (binary files count none).
    #[serde(default)]
    pub added: u64,
    #[serde(default)]
    pub removed: u64,
}
impl TurnChanges {
    /// Paths listed in `files`.
    pub const MAX_FILES: usize = 50;
    /// Every changed file: `files` and `more`.
    #[must_use]
    pub fn file_count(&self) -> usize {
        self.files.len() + self.more as usize
    }
}
#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// A finished turn that changed files, in `SessionView.turns` (additive).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TurnSummary {
    pub turn: i64,
    /// The turn's last assistant item, the reply its changes show under; absent when it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    pub changes: TurnChanges,
}

/// A turn's tokens summed over its steps, in `SessionView.turn_usage` (additive).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TurnUsage {
    pub turn: i64,
    /// The turn's last assistant item, the reply its usage shows under; absent when it has none yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    pub usage: Usage,
    /// What its steps cost, 0 when the model has no pricing.
    #[serde(default)]
    pub cost_usd: f64,
    /// Its steps at list (API) prices, as [`UsageTotals::api_cost_usd`] (additive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_cost_usd: Option<f64>,
    /// Per provider and model, as [`UsageTotals::by_model`] (additive).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub by_model: Vec<ModelUsage>,
}

impl TurnUsage {
    /// Add one step, as [`UsageTotals::add_step`].
    pub fn add_step(&mut self, provider: &str, model: &str, usage: &Usage, cost_usd: f64, api_cost_usd: Option<f64>) {
        let mut totals = UsageTotals {
            usage: std::mem::take(&mut self.usage),
            cost_usd: self.cost_usd,
            api_cost_usd: self.api_cost_usd,
            by_model: std::mem::take(&mut self.by_model),
        };
        totals.add_step(provider, model, usage, cost_usd, api_cost_usd);
        self.set_totals(totals);
    }
    /// Take `totals`' tokens, costs and models.
    pub fn set_totals(&mut self, totals: UsageTotals) {
        self.usage = totals.usage;
        self.cost_usd = totals.cost_usd;
        self.api_cost_usd = totals.api_cost_usd;
        self.by_model = totals.by_model;
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct PendingApproval {
    pub approval_id: String,
    pub call_id: String,
    pub tool: String,
    pub summary: String,
    /// Redacted before crossing the wire.
    pub input: Value,
    pub effects: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct PendingQuestion {
    pub question_id: String,
    pub call_id: String,
    pub question: String,
    pub options: Vec<String>,
    /// Who asks when it is not the model: the MCP server's name (elicitation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// Fields to fill in; answered with `question.answer` `action` and `content`.
    /// Clients without forms answer with text (see `QuestionForm::text_answer`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub form: Option<crate::form::QuestionForm>,
}

/// A pending input. `queue.changed` and `SessionView.queue` list pending steers
/// first (`delivery: steer`, delivered at the next step boundary), then inputs
/// waiting for the turn to end (`queue`, `interrupt`).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct QueuedInput {
    pub id: String,
    pub input: Vec<InputPart>,
    pub delivery: Delivery,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct RunningToolCall {
    pub call_id: String,
    pub name: String,
    /// Redacted before crossing the wire.
    pub input: Value,
    /// When the call started (ms since the Unix epoch).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
}

/// A tool call the model is still writing: named (`tool.input_start`), its input as far as it streamed.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct StreamingToolCall {
    pub call_id: String,
    pub name: String,
    /// The raw input text so far (an incomplete JSON object, or a custom tool's text).
    pub input_delta: String,
}

/// Snapshot at `seq`; subscribe with `after_seq = seq` to continue it.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct SessionView {
    pub info: SessionInfo,
    pub items: Vec<Item>,
    pub pending_approvals: Vec<PendingApproval>,
    pub pending_questions: Vec<PendingQuestion>,
    pub queue: Vec<QueuedInput>,
    pub running_tool_calls: Vec<RunningToolCall>,
    /// Calls whose input still streams (not yet `tool.call`), so a view taken mid-call shows them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub streaming_tool_calls: Vec<StreamingToolCall>,
    pub seq: i64,
    /// When the running turn started (ms since the Unix epoch); `None` when idle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_started_at: Option<i64>,
    /// When the items' reasoning parts and tool calls ran, from the journal
    /// (`timing::part_times`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub part_times: Vec<crate::timing::PartTime>,
    /// Older items are stored than `items` holds: page back with `session.view`
    /// `before_seq: oldest_seq`. Absent from older servers (they send every item).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_older: bool,
    /// The item sequence of the oldest stored item in `items`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_seq: Option<i64>,
    /// With `has_older`: the input of the latest `update_todos` call when it is
    /// older than `items`, so the session's todo list is complete from the newest window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub todos: Option<Value>,
    /// The finished turns among `items` that changed files (a turn is listed when its reply, `item_id`, is
    /// in `items`), oldest first, so a reopened thread shows their changes. Absent from older servers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub turns: Vec<TurnSummary>,
    /// Each turn's usage among `items` (its reply, `item_id`, is in `items`), and the session's latest turn,
    /// oldest first. Absent from older servers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub turn_usage: Vec<TurnUsage>,
    /// The sequence each stored item in `items` was last written at (its latest version), by item id:
    /// `session.fork` at an item's sequence keeps the history through it. Items still being written
    /// have none. Absent from older servers.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub item_seqs: std::collections::BTreeMap<String, i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct ToolInfo {
    pub name: String,
    pub description: String,
    pub source: String,
    pub effects: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    ApiKey,
    Subscription,
}

/// An OAuth client the user gives to sign in with (`auth.login`). No `Debug`: it holds a secret.
#[derive(Clone, Serialize, Deserialize, JsonSchema)]
pub struct LoginClient {
    pub client_id: String,
    /// Empty keeps the saved one of the same id.
    #[serde(default)]
    pub client_secret: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct AuthStatus {
    pub provider: String,
    pub mode: AuthMode,
    pub signed_in: bool,
    pub expires_at: Option<i64>,
    pub account: Option<String>,
    /// Sign-in modes this provider supports, independent of the current state.
    #[serde(default)]
    pub modes: Vec<AuthMode>,
    /// Set on the provider new sessions default to: the model they use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    /// The endpoint of a local or custom provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Subscription plan label (`Pro`, `Max`, `Plus`, `Team`, …) when the sign-in reports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// The signed-in account's email, when the sign-in names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// Signing in needs the user's own OAuth client (`auth.login`'s `client`): the saved one's id, empty when none is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct SkillInfo {
    pub name: String,
    pub description: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct CommandInfo {
    /// Typed as `/name arguments`.
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argument_hint: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct AgentInfo {
    pub name: String,
    pub description: String,
    pub model: Option<String>,
    pub provider: Option<String>,
    #[serde(default)]
    pub scope: AgentScope,
}

/// Where an agent definition comes from: built in, the user's `agents/`, or the
/// project's `.otto/agents/` (and `.claude/agents/`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgentScope {
    #[default]
    Builtin,
    User,
    Project,
}

/// An agent definition (`agents.get` / `agents.save`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentDef {
    pub name: String,
    pub description: String,
    /// `provider/model` or a model id; `None` inherits.
    pub model: Option<String>,
    pub effort: Option<String>,
    pub approval_mode: Option<ApprovalMode>,
    pub prompt: String,
    /// Tools shown to the model: names and `prefix*` patterns. With `loadable`
    /// also empty, every tool, each with its own default loading.
    #[serde(default)]
    pub tools: Vec<String>,
    /// Tools granted behind `load_tools`.
    #[serde(default)]
    pub loadable: Vec<String>,
    /// Removed from the grant (`disallowedTools`).
    #[serde(default)]
    pub disallowed: Vec<String>,
    pub scope: AgentScope,
    /// A user or project definition named like a built-in.
    #[serde(default)]
    pub overrides_builtin: bool,
}

/// A tool an agent can list (`tools.catalog`).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct ToolCatalogEntry {
    pub name: String,
    /// The first sentence of its description.
    pub description: String,
    /// `builtin`, `silo`, `mcp:<server>` or `ext:<plugin>`.
    pub source: String,
    /// The tool's own default: `default` (shown) or `deferred` (behind `load_tools`).
    pub loading: String,
    pub effects: Vec<String>,
}
