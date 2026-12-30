//! JSON requests, responses and sequenced events.

use otto_llm::{Item, Role, Usage};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::model::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ClientRole {
    Owner,
    Viewer,
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct TunnelPeer {
    pub device: String,
    pub label: String,
}

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
pub struct ClientHello {
    #[serde(default)]
    pub protocol: u32,
    pub version: String,
    pub client_name: String,
    #[serde(default)]
    pub role: ClientRole,
    pub token: Option<String>,
    pub peer: Option<TunnelPeer>,
}

impl std::fmt::Debug for ClientHello {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientHello")
            .field("protocol", &self.protocol)
            .field("version", &self.version)
            .field("client_name", &self.client_name)
            .field("role", &self.role)
            .field("token", &self.token.as_ref().map(|_| "[REDACTED]"))
            .field("peer", &self.peer)
            .finish()
    }
}

impl ClientHello {
    #[must_use]
    pub fn ours(client_name: &str, role: ClientRole) -> Self {
        Self { protocol: crate::PROTOCOL, version: env!("CARGO_PKG_VERSION").into(), client_name: client_name.into(), role, token: None, peer: None }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct ServerHello {
    pub protocol: u32,
    pub version: String,
    pub server_id: String,
    pub pid: u32,
    pub started_at: i64,
    pub client_id: String,
    /// The daemon user's home directory, for shortening paths.
    #[serde(default)]
    pub home: String,
    /// The Silo home whose server the daemon's silo tools drive (`paths::silo_home`).
    #[serde(default)]
    pub silo_home: String,
    /// The build of the program hosting the daemon (Silo's build id), empty
    /// when it names none: a Silo server replaces a daemon of another build.
    #[serde(default)]
    pub build: String,
    /// Set while the daemon opens its data (a schema migration can take a minute): only `server.*`,
    /// `ping` and `api.*` answer, the rest fail `starting`; `server.starting` events follow, then `server.ready`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub starting: Option<Starting>,
}

/// What a starting daemon is doing; `step` of `steps` (both 0 when unknown).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Starting {
    pub phase: StartPhase,
    #[serde(default)]
    pub step: u32,
    #[serde(default)]
    pub steps: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StartPhase {
    /// Opening the store.
    Opening,
    /// Migrating the store to a new schema.
    Migrating,
    /// Giving the space a migration freed back to the file system.
    Compacting,
    /// Recovering interrupted turns and loading tools.
    Loading,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct ServerInfo {
    pub protocol: u32,
    pub version: String,
    pub server_id: String,
    pub pid: u32,
    pub started_at: i64,
    /// As in [`ServerHello::silo_home`].
    #[serde(default)]
    pub silo_home: String,
    /// As in [`ServerHello::build`].
    #[serde(default)]
    pub build: String,
    /// As in [`ServerHello::starting`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub starting: Option<Starting>,
}

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "method", content = "params")]
pub enum Method {
    #[serde(rename = "server.info")]
    ServerInfo {},
    #[serde(rename = "server.shutdown")]
    ServerShutdown {},
    #[serde(rename = "api.list")]
    ApiList {},
    #[serde(rename = "api.describe")]
    ApiDescribe { method: String },
    #[serde(rename = "ping")]
    Ping {},
    /// A non-empty `root` as given; else `cwd`'s git toplevel (or `cwd`); else the daemon user's home.
    #[serde(rename = "project.open")]
    ProjectOpen {
        #[serde(default)]
        root: String,
        #[serde(default)]
        cwd: Option<String>,
    },
    #[serde(rename = "project.list")]
    ProjectList {},
    #[serde(rename = "session.create")]
    SessionCreate {
        /// Exactly one of project_root and project_id is required by the server.
        project_root: Option<String>,
        project_id: Option<ProjectId>,
        agent: Option<String>,
        approval_mode: Option<crate::model::ApprovalMode>,
        model: Option<String>,
        provider: Option<String>,
        title: Option<String>,
        parent: Option<SessionId>,
        #[serde(default)]
        effort: Option<otto_llm::Effort>,
    },
    #[serde(rename = "session.list")]
    SessionList {
        project_id: Option<ProjectId>,
        #[serde(default)]
        include_archived: bool,
    },
    /// The newest items that fit the reply (`clip::VIEW_BUDGET`), at most `limit`;
    /// with `before_seq`, those stored before that item sequence (a page of older
    /// items: pass the previous reply's `oldest_seq`). `has_older` says more remain.
    #[serde(rename = "session.view")]
    SessionView {
        session_id: SessionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before_seq: Option<i64>,
    },
    #[serde(rename = "session.subscribe")]
    SessionSubscribe { session_id: SessionId, after_seq: Option<i64> },
    #[serde(rename = "session.unsubscribe")]
    SessionUnsubscribe { session_id: SessionId },
    #[serde(rename = "session.fork")]
    SessionFork { session_id: SessionId, at_seq: Option<i64> },
    /// Write the session's transcript, settings and attachments to a new file at `path` (absolute, on the server's host).
    #[serde(rename = "session.export")]
    SessionExport { session_id: SessionId, path: String },
    /// Create a session in `project_id` from a file `session.export` wrote (absolute, on the server's host).
    #[serde(rename = "session.import")]
    SessionImport { path: String, project_id: String },
    #[serde(rename = "session.rename")]
    SessionRename { session_id: SessionId, title: String },
    /// Change the provider, model, agent, effort or folder; given fields only, from the next model request.
    #[serde(rename = "session.update")]
    SessionUpdate {
        session_id: SessionId,
        #[serde(default)]
        provider: Option<String>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        agent: Option<String>,
        #[serde(default)]
        effort: Option<otto_llm::Effort>,
        /// Back to the agent's effort, else the model's default; not with `effort`.
        #[serde(default)]
        reset_effort: bool,
        /// Move the idle session to this folder's project (its git work tree's top, as `project.open`'s `cwd`;
        /// absolute or `~/…`) for its next turn: tools, rules and instructions work there; the model is told.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        folder: Option<String>,
    },
    #[serde(rename = "session.set_mode")]
    SessionSetMode { session_id: SessionId, approval_mode: crate::model::ApprovalMode },
    #[serde(rename = "session.archive")]
    SessionArchive { session_id: SessionId },
    #[serde(rename = "session.prompt")]
    SessionPrompt {
        session_id: SessionId,
        input: Vec<InputPart>,
        #[serde(default)]
        delivery: Delivery,
    },
    /// Store a file for the session's next prompts (`InputPart::Attachment`).
    /// Larger files go in chunks: the first call returns the id, the next
    /// ones pass it as `append_to` (same `name` and `mime`).
    #[serde(rename = "attachment.put")]
    AttachmentPut {
        session_id: SessionId,
        name: String,
        mime: String,
        data_base64: String,
        #[serde(default)]
        append_to: Option<String>,
    },
    /// Read a session attachment (a user's file or generated media): `length` bytes from `offset`
    /// (at most [`crate::model::ATTACHMENT_READ`]; absent: up to that).
    #[serde(rename = "attachment.get")]
    AttachmentGet {
        session_id: SessionId,
        attachment_id: String,
        #[serde(default)]
        offset: u64,
        #[serde(default)]
        length: Option<u64>,
    },
    /// Withdraw a pending input (queued or a steer not yet handed to the model).
    #[serde(rename = "session.queue_remove")]
    SessionQueueRemove { session_id: SessionId, input_id: String },
    /// Change a pending input's delivery: `steer` sends it at the next step,
    /// `queue` waits for the turn to end, `interrupt` cancels the turn and runs it now.
    #[serde(rename = "session.queue_update")]
    SessionQueueUpdate { session_id: SessionId, input_id: String, delivery: Delivery },
    #[serde(rename = "session.cancel")]
    SessionCancel { session_id: SessionId },
    /// Cancel the turn and stop the session's sub-agents, background commands and services, without starting a
    /// turn; answers once they ended. A client waiting on `session.work` sees `stops` go up.
    #[serde(rename = "session.stop")]
    SessionStop { session_id: SessionId },
    /// What the session still has under way beyond a finished turn.
    #[serde(rename = "session.work")]
    SessionWork { session_id: SessionId },
    /// Send a stopped sub-agent's held report to its parent now (`SessionInfo.report_held`).
    #[serde(rename = "session.hand_back")]
    SessionHandBack { session_id: SessionId },
    #[serde(rename = "session.compact")]
    SessionCompact { session_id: SessionId },
    /// Detach the session's running `shell` or `generate_*` call `call_id`: the call returns now
    /// (`Started <job_id>`) and its work runs on as a background job. Named for shells, which came first.
    #[serde(rename = "shell.detach")]
    ShellDetach { session_id: SessionId, call_id: String },
    /// The session's background jobs (shell commands, media generations), running or recently ended.
    #[serde(rename = "job.list")]
    JobList { session_id: SessionId },
    /// Stop one of the session's jobs; its report says it was stopped.
    #[serde(rename = "job.kill")]
    JobKill { session_id: SessionId, job_id: String },
    /// Stop the running jobs of the session and its sub-agents, with `services` only those, and wait for them to end.
    /// Returns them. Unlike `job.kill`, their reports go into the transcript without starting a turn.
    #[serde(rename = "job.stop")]
    JobStop {
        session_id: SessionId,
        #[serde(default)]
        services: bool,
    },
    #[serde(rename = "approval.answer")]
    ApprovalAnswer { session_id: SessionId, approval_id: String, decision: ApprovalDecision, note: Option<String> },
    /// `action` and `content` answer a question with a `form`: `accept` with the fields' values
    /// (checked against the form; an error leaves the question pending), `decline` or `cancel`.
    /// Without them `answer` is the text (for a form: `QuestionForm::text_answer`).
    #[serde(rename = "question.answer")]
    QuestionAnswer {
        session_id: SessionId,
        question_id: String,
        answer: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        action: Option<crate::form::QuestionAction>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<serde_json::Map<String, Value>>,
    },
    #[serde(rename = "model.list")]
    ModelList { provider: Option<String> },
    #[serde(rename = "auth.status")]
    AuthStatus {},
    #[serde(rename = "auth.login")]
    AuthLogin {
        provider: String,
        mode: AuthMode,
        api_key: Option<String>,
        /// Request subscription device authorization instead of browser OAuth.
        #[serde(default)]
        device: bool,
        /// Endpoint of a local or custom provider (`ollama`, `lmstudio`, `custom`);
        /// stored before signing in. Providers with a fixed endpoint reject it.
        #[serde(default)]
        base_url: Option<String>,
        /// Browser sign-in where the user pastes the code the provider shows (for a machine
        /// the browser cannot reach): `Pending` with `accepts_code`, finished by `auth.login_complete`.
        #[serde(default)]
        paste: bool,
        /// The user's own OAuth client, for a provider whose status has a `client_id`; saved before signing in.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client: Option<crate::LoginClient>,
    },
    #[serde(rename = "auth.login_complete")]
    AuthLoginComplete { login_id: String, code: Option<String> },
    #[serde(rename = "auth.login_cancel")]
    AuthLoginCancel { login_id: String },
    #[serde(rename = "auth.logout")]
    AuthLogout { provider: String },
    #[serde(rename = "tools.list")]
    ToolsList { session_id: Option<SessionId> },
    #[serde(rename = "agents.list")]
    AgentsList {},
    /// One agent as discovery resolves it; project definitions need `cwd`.
    #[serde(rename = "agents.get")]
    AgentsGet { name: String, cwd: Option<String> },
    /// Write a user (`<config>/agents/<name>.md`) or project (`<cwd>/.otto/agents/<name>.md`)
    /// definition; a different `previous_name` removes that scope's old file (rename, clone).
    #[serde(rename = "agents.save")]
    AgentsSave { agent: AgentDef, previous_name: Option<String>, cwd: Option<String> },
    /// Remove a user or project definition (resetting an override of a built-in).
    #[serde(rename = "agents.delete")]
    AgentsDelete { name: String, scope: AgentScope, cwd: Option<String> },
    /// Every tool an agent can list: built-ins for the default model's family, extras, and `cwd`'s MCP tools.
    #[serde(rename = "tools.catalog")]
    ToolsCatalog { cwd: Option<String> },
    /// Skills the `skill` tool can load; project skills need `project_root`.
    #[serde(rename = "skills.list")]
    SkillsList { project_root: Option<String> },
    /// Slash commands (`/name arguments`); project commands need `project_root`.
    #[serde(rename = "commands.list")]
    CommandsList { project_root: Option<String> },
    /// Files and folders under `cwd` for an `@` mention, best match first
    /// (`.gitignore` respected; folders end in `/`).
    #[serde(rename = "files.complete")]
    FilesComplete {
        cwd: String,
        #[serde(default)]
        query: String,
        #[serde(default = "file_limit")]
        limit: u32,
    },
    #[serde(rename = "config.get")]
    ConfigGet { key: Option<String> },
    #[serde(rename = "config.set")]
    ConfigSet { key: String, value: Value },
    /// Subscription limits per provider as last reported; one provider or all.
    #[serde(rename = "plan.usage")]
    PlanUsage {
        #[serde(default)]
        provider: Option<String>,
    },
    /// Every session's tokens and costs since `since_ms`, by model, and the last 30 days a day each.
    #[serde(rename = "usage.summary")]
    UsageSummary {
        #[serde(default)]
        since_ms: i64,
        /// The client's offset from UTC (minutes east), where its days start; UTC without one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        utc_offset_minutes: Option<i32>,
    },
    /// MCP servers configured for `project_root` (only the global ones without it) and their status.
    /// Enabled servers that have not started start now; `mcp.status` events follow.
    #[serde(rename = "mcp.list")]
    McpList {
        #[serde(default)]
        project_root: Option<String>,
    },
    /// Add a server to the user's `mcp.json` (`global`) or the project's `.mcp.json` (`project`,
    /// needs `project_root`); a name taken in that scope is refused.
    #[serde(rename = "mcp.add")]
    McpAdd {
        #[serde(default)]
        project_root: Option<String>,
        scope: crate::McpScope,
        name: String,
        transport: crate::McpTransport,
        #[serde(default = "enabled")]
        enabled: bool,
    },
    /// Replace a server's transport (its other keys stay) and/or turn it on or off. Turning a project
    /// server off is remembered in the user's `mcp.json`, leaving the shared `.mcp.json` untouched.
    #[serde(rename = "mcp.update")]
    McpUpdate {
        #[serde(default)]
        project_root: Option<String>,
        scope: crate::McpScope,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transport: Option<crate::McpTransport>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
    },
    /// Remove a server from its scope's file(s).
    #[serde(rename = "mcp.remove")]
    McpRemove {
        #[serde(default)]
        project_root: Option<String>,
        scope: crate::McpScope,
        name: String,
    },
    /// Begin the OAuth sign-in of an HTTP server (as configured for `project_root`); finish with
    /// `mcp.login_complete`. The tokens are kept in otto's credential store.
    #[serde(rename = "mcp.login")]
    McpLogin {
        #[serde(default)]
        project_root: Option<String>,
        name: String,
    },
    /// Wait for the browser to finish the sign-in, or finish it with the pasted callback URL (or code).
    #[serde(rename = "mcp.login_complete")]
    McpLoginComplete {
        login_id: String,
        #[serde(default)]
        code: Option<String>,
    },
    #[serde(rename = "mcp.login_cancel")]
    McpLoginCancel { login_id: String },
    /// Forget an HTTP server's tokens; it then needs sign-in again.
    #[serde(rename = "mcp.logout")]
    McpLogout {
        #[serde(default)]
        project_root: Option<String>,
        name: String,
    },
    /// Tidy dictated text with one short call to the cheapest model of the default provider: punctuation,
    /// casing, the vocabulary's spellings and, by `style`, lists; never new content.
    #[serde(rename = "text.polish")]
    TextPolish {
        text: String,
        #[serde(default)]
        vocabulary: Vec<String>,
        #[serde(default)]
        style: TextStyle,
    },
    /// Media providers (docs/MEDIA.md): their kinds, keys and models, and each kind's default.
    #[serde(rename = "media.status")]
    MediaStatus {},
    /// Set a media provider's own API key; absent or empty removes it (a chat or environment key may still apply).
    #[serde(rename = "media.set_key")]
    MediaSetKey {
        provider: String,
        #[serde(default)]
        api_key: Option<String>,
    },
    /// The provider and model `kind` uses by default; no provider: automatic.
    #[serde(rename = "media.set_default")]
    MediaSetDefault {
        kind: MediaKind,
        #[serde(default)]
        provider: Option<String>,
        #[serde(default)]
        model: Option<String>,
    },
    /// The media catalog `list_media_models` reads: built-in models and live families, connected or not.
    #[serde(rename = "media.models")]
    MediaModels {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<MediaKind>,
        /// Words to match in names, descriptions and modes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        query: Option<String>,
        /// Only models taking this media as input.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<MediaKind>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        /// Fetch the live catalogs again.
        #[serde(default)]
        refresh: bool,
    },
    /// A model's input schema per mode and its media fields (`media_model_schema`'s data).
    #[serde(rename = "media.model_schema")]
    MediaModelSchema {
        /// A handle, `provider/id` or an endpoint id.
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
    },
    /// Run a studio card (docs/STUDIO.md §6.2) with no session: returns at once; the card carries the state.
    #[serde(rename = "studio.run_card")]
    StudioRunCard { cwd: String, canvas: String, node: String },
    /// Stop a card this otto is running (a stale `running` card is marked stopped).
    #[serde(rename = "studio.stop_card")]
    StudioStopCard { cwd: String, canvas: String, node: String },
    /// The request a card compiles to now, and whether each of `models` could make it.
    #[serde(rename = "studio.preview_card")]
    StudioPreviewCard {
        cwd: String,
        canvas: String,
        node: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        models: Vec<String>,
    },
    /// `@` candidates of the studio holding `cwd`: world entities and canvases, best match first; for a
    /// `canvas#text` query, that canvas's titled nodes (frames, cards, notes, documents) matching `text`.
    #[serde(rename = "studio.mentions")]
    StudioMentions {
        cwd: String,
        #[serde(default)]
        query: String,
        #[serde(default = "file_limit")]
        limit: u32,
    },
}

impl std::fmt::Debug for Method {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut value = serde_json::to_value(self).map_err(|_| std::fmt::Error)?;
        match self {
            Self::AuthLogin { client: Some(_), .. } => {
                value["params"]["client"]["client_secret"] = Value::String("[REDACTED]".into());
                if value["params"]["api_key"].is_string() {
                    value["params"]["api_key"] = Value::String("[REDACTED]".into());
                }
            }
            Self::AuthLogin { api_key: Some(_), .. } | Self::MediaSetKey { api_key: Some(_), .. } => {
                value["params"]["api_key"] = Value::String("[REDACTED]".into());
            }
            Self::AuthLoginComplete { code: Some(_), .. } | Self::McpLoginComplete { code: Some(_), .. } => {
                value["params"]["code"] = Value::String("[REDACTED]".into());
            }
            // Environment variables and headers often hold tokens.
            Self::McpAdd { .. } | Self::McpUpdate { .. } => {
                for key in ["env", "headers"] {
                    if let Some(map) = value.pointer_mut(&format!("/params/transport/{key}")).and_then(Value::as_object_mut) {
                        map.values_mut().for_each(|v| *v = Value::String("[REDACTED]".into()));
                    }
                }
                if let Some(secret) = value.pointer_mut("/params/transport/oauth/client_secret").filter(|v| v.is_string()) {
                    *secret = Value::String("[REDACTED]".into());
                }
            }
            Self::AttachmentPut { data_base64, .. } => value["params"]["data_base64"] = Value::String(format!("[{} bytes]", data_base64.len())),
            _ => {}
        }
        f.debug_tuple("Method").field(&value).finish()
    }
}

pub const METHODS: &[(&str, &str)] = &[
    ("server.info", "Server identity and version."),
    ("server.shutdown", "Stop the server."),
    ("api.list", "List supported methods."),
    ("api.describe", "Parameter and result schemas and an example request."),
    ("ping", "Probe server liveness."),
    ("project.open", "Open or register a project: root, else cwd's git root, else home."),
    ("project.list", "List registered projects."),
    ("session.create", "Create a session in a project."),
    ("session.list", "List sessions, optionally including archived sessions."),
    ("session.view", "Snapshot a session and its durable sequence boundary: its newest items that fit, or a page before before_seq."),
    ("session.subscribe", "Replay events after a sequence, then receive live events."),
    ("session.unsubscribe", "Stop receiving this session's events."),
    ("session.fork", "Fork a session at a durable sequence boundary."),
    ("session.export", "Write a session (transcript, settings, attachments) to a file on the server's host."),
    ("session.import", "Create a session from an exported file."),
    ("session.rename", "Change a session title."),
    ("session.update", "Change a session's provider, model, agent, reasoning effort or folder from its next model request."),
    ("session.set_mode", "Change approval mode for subsequent tool calls."),
    ("session.archive", "Archive a session."),
    ("session.prompt", "Submit input: queue, steer at the next step, or interrupt."),
    ("attachment.put", "Store a file for the session's prompts; large files in chunks."),
    ("attachment.get", "Read a session attachment or generated media, in chunks."),
    ("session.queue_remove", "Withdraw a queued input or a pending steer."),
    ("session.queue_update", "Change a pending input's delivery: steer, queue, or interrupt."),
    ("session.cancel", "Cancel the current turn and its children."),
    ("session.stop", "Cancel the turn and stop the session's sub-agents, background commands and services."),
    ("session.work", "What the session still has under way: a turn, sub-agents, background commands."),
    ("session.hand_back", "Hand a stopped sub-agent back: its held report goes to the parent now."),
    ("session.compact", "Compact session history."),
    ("shell.detach", "Detach a running shell or media generation call: it returns now and its work runs on as a background job."),
    ("job.list", "List a session's background jobs (shell commands, media generations)."),
    ("job.kill", "Stop a session's background job."),
    ("job.stop", "Stop a session's background jobs, or only its services, without starting a turn."),
    ("approval.answer", "Resolve a pending tool approval."),
    ("question.answer", "Answer a pending question."),
    ("model.list", "List available provider models."),
    ("auth.status", "List provider authentication status without secrets."),
    ("auth.login", "Store an API key or begin subscription login."),
    ("auth.login_complete", "Complete subscription login."),
    ("auth.login_cancel", "Abandon a pending subscription login."),
    ("auth.logout", "Remove provider credentials."),
    ("tools.list", "List tools available to a session."),
    ("agents.list", "List agent definitions."),
    ("agents.get", "Read an agent definition."),
    ("agents.save", "Write a user or project agent definition; rename or clone with previous_name."),
    ("agents.delete", "Delete a user or project agent definition."),
    ("tools.catalog", "List every tool an agent can be granted."),
    ("skills.list", "List skills."),
    ("commands.list", "List slash commands."),
    ("files.complete", "Complete a project path for an @ mention."),
    ("config.get", "Read a configuration key, or all configuration."),
    ("config.set", "Set a configuration key."),
    ("plan.usage", "Subscription limits per provider, as the last response reported them."),
    ("usage.summary", "Every session's tokens and costs (billed and at API prices) since a time, by model and by day."),
    ("mcp.list", "List MCP servers (global, and a project's) with their status and tool count."),
    ("mcp.add", "Add an MCP server to the global or project configuration."),
    ("mcp.update", "Change an MCP server's transport or turn it on or off."),
    ("mcp.remove", "Remove an MCP server from its configuration."),
    ("mcp.login", "Begin an MCP server's OAuth sign-in."),
    ("mcp.login_complete", "Finish an MCP server's sign-in: wait for the browser, or take the pasted callback URL."),
    ("mcp.login_cancel", "Abandon a pending MCP sign-in."),
    ("mcp.logout", "Forget an MCP server's OAuth tokens."),
    ("text.polish", "Tidy dictated text: punctuation, casing, vocabulary and lists; never new content."),
    ("media.status", "Media providers: kinds, keys, models and each kind's default."),
    ("media.set_key", "Set or remove a media provider's own API key."),
    ("media.set_default", "Choose the provider and model a media kind uses by default."),
    ("media.models", "List media models of the catalog (built-in and live), with modes, inputs, price and connection."),
    ("media.model_schema", "A media model's input schema per mode and its media fields."),
    ("studio.run_card", "Run a studio card without a session; returns at once, the card carries the state."),
    ("studio.stop_card", "Stop a studio card's run."),
    ("studio.preview_card", "The request a studio card compiles to, and which models could make it."),
    ("studio.mentions", "World entities, canvases or a canvas's nodes of a studio for an @ mention."),
];

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(try_from = "RawRequest")]
pub struct Request {
    pub id: u64,
    #[serde(flatten)]
    pub method: Method,
}

#[derive(Deserialize)]
struct RawRequest {
    id: u64,
    method: String,
    #[serde(default)]
    params: Option<Value>,
}

impl TryFrom<RawRequest> for Request {
    type Error = String;

    fn try_from(raw: RawRequest) -> Result<Self, Self::Error> {
        let params = raw.params.unwrap_or_else(|| serde_json::json!({}));
        let method = serde_json::from_value(serde_json::json!({"method": raw.method, "params": params})).map_err(|e| e.to_string())?;
        Ok(Self { id: raw.id, method })
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct Empty {}

fn file_limit() -> u32 {
    50
}

fn enabled() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct ApiMethod {
    pub method: String,
    pub description: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct MethodDescription {
    pub description: String,
    pub params_schema: Value,
    pub result_schema: Value,
    pub example: Value,
}

/// Subscription is installed before this acknowledgement. Events may precede it.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct Subscribed {
    pub session_id: SessionId,
    pub seq: i64,
}

/// What a session still has under way (`session.work`). With nothing left, no turn starts by itself any more.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct SessionWork {
    /// A turn runs or is about to start (an input or a report waits).
    pub busy: bool,
    /// Running background jobs of the session and its sub-agents, without services.
    pub jobs: Vec<JobInfo>,
    /// Sub-agents that work, or wait for an approval or an answer (`status`).
    pub subagents: Vec<SessionInfo>,
    /// How often the session was stopped (`session.stop`) since the server started.
    pub stops: u64,
    /// The session's last event: a client behind it has not seen everything yet.
    pub last_seq: i64,
}

/// What `session.stop` ended.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct SessionStopped {
    pub jobs: Vec<JobInfo>,
    pub subagents: Vec<SessionInfo>,
}

/// What `session.export` wrote.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct SessionExported {
    pub path: String,
    pub items: u64,
    pub attachments: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct PromptAccepted {
    pub input_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum LoginResult {
    SignedIn {
        auth: AuthStatus,
    },
    Pending {
        url: String,
        login_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user_code: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        verification_uri: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        interval_secs: Option<u64>,
        /// The provider shows a code to paste into `auth.login_complete`; otherwise
        /// `auth.login_complete` without a code waits for the browser or device approval.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        needs_code: bool,
        /// The loopback the provider redirects the browser to; a remote client forwards it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        callback: Option<LoginCallback>,
        /// A browser login that also completes with `auth.login_complete` given the pasted
        /// callback URL (or code), instead of waiting: for when the loopback can't be reached.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        accepts_code: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LoginCallback {
    pub port: u16,
    pub path: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct ConfigValue {
    pub value: Value,
}

/// Where polished text goes (`text.polish`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TextStyle {
    /// One line (a terminal): no line breaks.
    Line,
    /// Paragraphs, no lists.
    #[default]
    Prose,
    /// Paragraphs and Markdown lists.
    Markdown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PolishedText {
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RpcError {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    pub const BAD_REQUEST: &str = "bad_request";
    pub const NOT_FOUND: &str = "not_found";
    pub const FORBIDDEN: &str = "forbidden";
    pub const INTERNAL: &str = "internal";
    pub const BUSY: &str = "busy";
    pub const METHOD_NOT_FOUND: &str = "method_not_found";
    pub const INCOMPATIBLE: &str = "incompatible";
    pub const AUTH_REQUIRED: &str = "auth_required";
    /// The reply would not fit in a frame (`MAX_FRAME`); the connection stays open.
    pub const TOO_LARGE: &str = "too_large";
    /// The daemon is still opening its data (`ServerHello::starting`); `data` is its [`Starting`].
    pub const STARTING: &str = "starting";

    #[must_use]
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self { code: code.into(), message: message.into(), data: None }
    }
    #[must_use]
    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
    #[must_use]
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(Self::BAD_REQUEST, message)
    }
    #[must_use]
    pub fn not_found(what: impl std::fmt::Display) -> Self {
        Self::new(Self::NOT_FOUND, format!("{what} not found"))
    }
    #[must_use]
    pub fn internal(message: impl std::fmt::Display) -> Self {
        Self::new(Self::INTERNAL, message.to_string())
    }
    #[must_use]
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(Self::FORBIDDEN, message)
    }
    #[must_use]
    pub fn busy(message: impl Into<String>) -> Self {
        Self::new(Self::BUSY, message)
    }
    #[must_use]
    pub fn method_not_found(method: &str) -> Self {
        Self::new(Self::METHOD_NOT_FOUND, format!("{method} is not supported by this server"))
    }
    #[must_use]
    pub fn incompatible(message: impl Into<String>) -> Self {
        Self::new(Self::INCOMPATIBLE, message)
    }
    #[must_use]
    pub fn starting(starting: &Starting) -> Self {
        Self::new(Self::STARTING, "otto is starting").with_data(serde_json::to_value(starting).unwrap_or_default())
    }
    #[must_use]
    pub fn too_large(message: impl Into<String>) -> Self {
        Self::new(Self::TOO_LARGE, message)
    }
    #[must_use]
    pub fn auth_required(message: impl Into<String>) -> Self {
        Self::new(Self::AUTH_REQUIRED, message)
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}
impl std::error::Error for RpcError {}

#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum ServerMessage {
    /// Ephemeral overlay, never a journal event. `id: 0` lets older clients
    /// ignore this as an unsolicited response. Send with `live: true`.
    Live { live: bool, id: u64, session_id: SessionId, after_seq: i64, event: Box<Event> },
    /// Unknown or malformed ephemeral payload; never advance the journal cursor.
    LiveUnknown { session_id: SessionId, after_seq: i64, event: String },
    Response {
        id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<RpcError>,
    },
    Event {
        /// Per-session journal sequence when session_id is set; global index sequence otherwise.
        seq: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<SessionId>,
        #[serde(flatten)]
        event: Box<Event>,
    },
    /// An unknown event from a newer peer; safe to skip.
    UnknownEvent { seq: i64, session_id: Option<SessionId> },
    /// A known event failed to decode; re-fetch the affected snapshot.
    MalformedEvent { seq: i64, session_id: Option<SessionId>, event: String, error: String },
}

impl<'de> Deserialize<'de> for ServerMessage {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Response {
            id: u64,
            #[serde(default)]
            result: Option<Value>,
            #[serde(default)]
            error: Option<RpcError>,
        }
        let mut value = Value::deserialize(deserializer)?;
        if value.get("live").is_some_and(|live| live != &Value::Bool(true)) {
            return Err(serde::de::Error::custom("invalid live marker"));
        }
        if value.get("live") == Some(&Value::Bool(true)) {
            let session_id = serde_json::from_value(value["session_id"].clone()).map_err(serde::de::Error::custom)?;
            let after_seq = value["after_seq"].as_i64().filter(|seq| *seq >= 0).ok_or_else(|| serde::de::Error::custom("invalid live anchor"))?;
            if value.get("id").and_then(Value::as_u64) != Some(0) || value.get("seq").is_some() {
                return Err(serde::de::Error::custom("invalid live envelope"));
            }
            let name = value["event"]["event"].as_str().unwrap_or_default().to_owned();
            return Ok(match serde_json::from_value::<Event>(value["event"].clone()) {
                Ok(event) if event.is_live_delta() => Self::Live { live: true, id: 0, session_id, after_seq, event: Box::new(event) },
                _ => Self::LiveUnknown { session_id, after_seq, event: name },
            });
        }
        if let Some(seq) = value.as_object_mut().and_then(|o| o.remove("seq")) {
            let seq = seq.as_i64().ok_or_else(|| serde::de::Error::custom("seq is not an i64"))?;
            let session_id = serde_json::from_value(value.as_object_mut().and_then(|o| o.remove("session_id")).unwrap_or(Value::Null))
                .map_err(serde::de::Error::custom)?;
            let name = value.get("event").and_then(Value::as_str).unwrap_or_default().to_owned();
            if !EVENTS.contains(&name.as_str()) {
                return Ok(Self::UnknownEvent { seq, session_id });
            }
            return Ok(match serde_json::from_value::<Event>(value) {
                Ok(event) => Self::Event { seq, session_id, event: Box::new(event) },
                Err(error) => Self::MalformedEvent { seq, session_id, event: name, error: error.to_string() },
            });
        }
        let Response { id, result, error } = serde_json::from_value(value).map_err(serde::de::Error::custom)?;
        Ok(Self::Response { id, result, error })
    }
}

/// Where the model's summary ends in otto's own checkpoint (`Part::Compaction`
/// summary): what follows is the newest context and the user's instructions,
/// verbatim, for the model rather than for display.
pub const COMPACTION_CONTEXT: &str = "\nMost recent context (verbatim, truncated):\n";

pub const EVENTS: &[&str] = &[
    "sessions.changed",
    "session.changed",
    "turn.started",
    "turn.finished",
    "item.started",
    "item.done",
    "text.delta",
    "reasoning.delta",
    "tool.input_start",
    "tool.input_delta",
    "tool.call",
    "tool.progress",
    "tool.result",
    "approval.requested",
    "approval.resolved",
    "question.asked",
    "question.resolved",
    "usage",
    "compaction.started",
    "compaction.delta",
    "compaction",
    "compaction.failed",
    "subagent.changed",
    "queue.changed",
    "error",
    "model.retrying",
    "plan.usage",
    "auth.changed",
    "server.starting",
    "server.ready",
    "mcp.status",
    "mcp.changed",
];

// `session.changed` carries a whole `SessionInfo` (its usage by model); events are built, sent and
// dropped, so its size is not worth boxing every constructor and match for.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "event", content = "data")]
pub enum Event {
    #[serde(rename = "sessions.changed")]
    SessionsChanged {},
    #[serde(rename = "session.changed")]
    SessionChanged { info: SessionInfo },
    #[serde(rename = "turn.started")]
    TurnStarted { turn: i64 },
    #[serde(rename = "turn.finished")]
    /// `changes` (additive): what the turn changed in the session's folder, absent when nothing changed or
    /// nothing could tell (no snapshot, `turn_snapshots` off).
    TurnFinished {
        turn: i64,
        status: TurnStatus,
        usage: Usage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        changes: Option<TurnChanges>,
    },
    #[serde(rename = "item.started")]
    ItemStarted { item_id: String, role: Role },
    #[serde(rename = "item.done")]
    ItemDone { item: Item },
    #[serde(rename = "text.delta")]
    TextDelta { item_id: String, text: String },
    #[serde(rename = "reasoning.delta")]
    ReasoningDelta { item_id: String, text: String, summary: bool },
    /// The model began a tool call: its name is known, its input streams next
    /// (`tool.input_delta`, none for a call without arguments), then `tool.call`.
    #[serde(rename = "tool.input_start")]
    ToolInputStart { call_id: String, name: String },
    #[serde(rename = "tool.input_delta")]
    ToolInputDelta { call_id: String, delta: String },
    #[serde(rename = "tool.call")]
    ToolCall { call_id: String, name: String, input: Value },
    #[serde(rename = "tool.progress")]
    ToolProgress { call_id: String, message: Option<String>, output: Option<Value> },
    #[serde(rename = "tool.result")]
    ToolResult { call_id: String, is_error: bool, output: Value, item_id: String },
    #[serde(rename = "approval.requested")]
    ApprovalRequested { approval_id: String, call_id: String, tool: String, summary: String, input: Value, effects: Vec<String> },
    #[serde(rename = "approval.resolved")]
    ApprovalResolved { approval_id: String, decision: ApprovalDecision },
    /// `server` and `form` (additive): an MCP server's elicitation, as on [`PendingQuestion`].
    #[serde(rename = "question.asked")]
    QuestionAsked {
        question_id: String,
        call_id: String,
        question: String,
        options: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        server: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        form: Option<crate::form::QuestionForm>,
    },
    /// `action` (additive): how a form question was answered, or a declined or cancelled question.
    #[serde(rename = "question.resolved")]
    QuestionResolved {
        question_id: String,
        answer: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        action: Option<crate::form::QuestionAction>,
    },
    #[serde(rename = "usage")]
    /// `context` is the session's [`SessionInfo::context`] after this step. `api_cost_usd` (additive): the step at
    /// its model's list (API) price, `None` when unknown; `provider` and `model` (additive) the model it ran on.
    Usage {
        turn: i64,
        step: i64,
        usage: Usage,
        cost_usd: Option<f64>,
        #[serde(default)]
        context: ContextUse,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        api_cost_usd: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    /// Otto began compacting the history (additive). `trigger` is `manual`
    /// (`session.compact`) or `auto` (the context filled up mid-turn, or the
    /// provider compacted at its threshold). `id` names this compaction in
    /// `compaction.delta`, `compaction` and `compaction.failed`, and is the id
    /// of the item that will hold its `Part::Compaction`.
    #[serde(rename = "compaction.started")]
    CompactionStarted { id: String, trigger: String },
    /// Summary text as the model writes it (additive, live only: never
    /// journaled; the summary in `compaction` and the stored item are
    /// authoritative).
    #[serde(rename = "compaction.delta")]
    CompactionDelta { id: String, text: String },
    /// The history through `through_seq` was replaced by a checkpoint. `id`
    /// (additive) is the `compaction.started` id, absent from older servers.
    #[serde(rename = "compaction")]
    Compaction {
        through_seq: i64,
        summary: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// A compaction ended without a checkpoint (additive): the history is
    /// unchanged. `cancelled`: the turn was stopped, not a failure.
    #[serde(rename = "compaction.failed")]
    CompactionFailed {
        id: String,
        message: String,
        #[serde(default)]
        cancelled: bool,
    },
    #[serde(rename = "subagent.changed")]
    SubagentChanged { parent: SessionId, child: SessionId, status: SessionStatus },
    #[serde(rename = "queue.changed")]
    QueueChanged { queued: Vec<QueuedInput> },
    #[serde(rename = "error")]
    Error { class: String, message: String, retryable: bool },
    /// The model request failed with `class` and is retried after `delay_ms`
    /// (from `at_ms`, ms since the Unix epoch) as attempt `attempt` of
    /// `max_attempts`; the turn is still running. The next stream event ends it.
    #[serde(rename = "model.retrying")]
    ModelRetrying { class: String, message: String, delay_ms: u64, attempt: u32, max_attempts: u32, at_ms: i64 },
    /// A response reported `provider`'s subscription limits (global, not journaled).
    #[serde(rename = "plan.usage")]
    PlanUsage { provider: String, usage: otto_llm::PlanUsage },
    /// The stored sign-ins changed, possibly by another process (global): reread `auth.status`.
    #[serde(rename = "auth.changed")]
    AuthChanged {},
    /// The daemon's start moved on (global, not journaled): [`ServerHello::starting`].
    #[serde(rename = "server.starting")]
    ServerStarting { starting: Starting },
    /// The daemon finished starting (global): every method answers now.
    #[serde(rename = "server.ready")]
    ServerReady {},
    /// An MCP server's status or tool count changed (global): update `mcp.list`'s row of that name.
    #[serde(rename = "mcp.status")]
    McpStatus { name: String, status: crate::McpStatus, tools: u32 },
    /// MCP servers were added, changed or removed (global): reread `mcp.list`.
    #[serde(rename = "mcp.changed")]
    McpChanged {},
}

impl Event {
    #[must_use]
    pub fn is_live_delta(&self) -> bool {
        matches!(
            self,
            Self::TextDelta { .. }
                | Self::ReasoningDelta { .. }
                | Self::ToolInputDelta { .. }
                | Self::ToolProgress { .. }
                | Self::CompactionDelta { .. }
        )
    }
    /// Append a text or reasoning delta to the parts of the item it streams into.
    pub fn append_delta(&self, parts: &mut Vec<otto_llm::Part>) {
        use otto_llm::Part;
        match self {
            Self::TextDelta { text, .. } => {
                if let Some(Part::Text { text: existing, .. }) = parts.last_mut() {
                    existing.push_str(text);
                } else {
                    parts.push(Part::text(text));
                }
            }
            Self::ReasoningDelta { text, summary, .. } => {
                if !matches!(parts.last(), Some(Part::Reasoning { .. })) {
                    parts.push(Part::Reasoning { summary: None, text: None, opaque: None });
                }
                if let Some(Part::Reasoning { summary: s, text: t, .. }) = parts.last_mut() {
                    if *summary { s } else { t }.get_or_insert_default().push_str(text);
                }
            }
            _ => {}
        }
    }
}
