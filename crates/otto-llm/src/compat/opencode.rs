//! OpenCode: one provider and one API key, billed from OpenCode Go or from the
//! workspace's credits. Which one a key has is asked at sign-in
//! (`GET /inference/go/v1/usage`) and cached in `<state>/opencode.json`; models
//! Go includes then run on the Go route, the others on credits.
use crate::{
    CallCx, ErrorClass, EventStream, LlmError, Model, ModelInfo, Opaque, Part, Request, StreamEvent, anthropic,
    auth::{AuthMode, Credential, CredentialSource},
    google,
    http::{HttpClient, RetryPolicy},
    openai,
};
use futures::StreamExt;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue, USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub const ID: &str = "opencode";
/// The Go route: a catalog section and dialect of its own, never shown as a provider.
pub const GO: &str = "opencode-go";
pub const USAGE_URL: &str = "https://opencode.ai/inference/go/v1/usage";
const FILE: &str = "opencode.json";
const MAX_AGE: Duration = Duration::from_secs(60 * 60);

/// What a key's requests are billed to. OpenCode has no API for the credit balance itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plan {
    Go,
    Credits,
}
impl Plan {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Go => "Go",
            Self::Credits => "Pay as you go",
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Stored {
    /// A digest of the key the answer is for, so another key never inherits it.
    key: String,
    go: bool,
    checked_at: u64,
}

fn digest(key: &str) -> String {
    Sha256::digest(key.as_bytes()).iter().take(16).map(|b| format!("{b:02x}")).collect()
}
fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}
fn stored(dir: &Path, key: &str) -> Option<Stored> {
    let stored: Stored = serde_json::from_slice(&std::fs::read(dir.join(FILE)).ok()?).ok()?;
    (stored.key == digest(key)).then_some(stored)
}

/// The plan last found for `key`; `None` when it was never checked.
#[must_use]
pub fn plan(dir: &Path, key: &str) -> Option<Plan> {
    stored(dir, key).map(|s| if s.go { Plan::Go } else { Plan::Credits })
}

/// `key` was not checked within the last hour.
#[must_use]
pub fn due(dir: &Path, key: &str) -> bool {
    stored(dir, key).is_none_or(|s| now().saturating_sub(s.checked_at) >= MAX_AGE.as_secs())
}

/// # Errors
/// The state dir can't be written.
pub fn save(dir: &Path, key: &str, plan: Plan) -> Result<(), LlmError> {
    let io = |e: std::io::Error| LlmError::new(ErrorClass::Other, format!("OpenCode plan: {e}"));
    let stored = Stored { key: digest(key), go: plan == Plan::Go, checked_at: now() };
    std::fs::create_dir_all(dir).map_err(io)?;
    let temp = dir.join(format!(".opencode-{}.tmp", rand::random::<u64>()));
    std::fs::write(&temp, serde_json::to_vec(&stored).unwrap_or_default()).map_err(io)?;
    std::fs::rename(&temp, dir.join(FILE)).map_err(io)
}

/// Ask OpenCode whether Go covers `key`.
/// # Errors
/// A refused key, or no clear answer (offline, an outage): never guessed, since
/// the wrong guess spends credits.
pub async fn fetch_plan(client: &reqwest::Client, url: &str, key: &str) -> Result<Plan, LlmError> {
    let unclear = |why: String| LlmError::new(ErrorClass::Other, format!("couldn't check the OpenCode key: {why}"));
    let response = client
        .get(url)
        .bearer_auth(key)
        .header("user-agent", concat!("silo/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| unclear(if e.is_timeout() { "it timed out".into() } else { "OpenCode is unreachable".into() }))?;
    let status = response.status();
    let body: Value = response.json().await.unwrap_or_default();
    match status.as_u16() {
        200 if body["usage"].is_object() => Ok(Plan::Go),
        403 if body["error"]["type"] == "EntitlementError" => Ok(Plan::Credits),
        401 => Err(LlmError::new(ErrorClass::Auth, "OpenCode refused this API key")),
        code => Err(unclear(format!("HTTP {code}"))),
    }
}

/// The API OpenCode serves a model on (the catalog's `wire`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wire {
    Chat,
    Messages,
    Responses,
    Interactions,
}
impl Wire {
    /// `listed`, else by family for a model the catalog doesn't know yet.
    #[must_use]
    pub fn of(listed: Option<&str>, model: &str) -> Self {
        let family = |names: &[&str]| names.iter().any(|name| model.starts_with(name));
        match listed {
            Some("chat") => Self::Chat,
            Some("messages") => Self::Messages,
            Some("responses") => Self::Responses,
            Some("interactions") => Self::Interactions,
            _ if family(&["claude-", "qwen"]) => Self::Messages,
            _ if family(&["gpt-", "grok-", "muse-", "subq-"]) => Self::Responses,
            _ if family(&["gemini-"]) => Self::Interactions,
            _ => Self::Chat,
        }
    }
}

pub struct Config {
    /// Named as the provider people see ([`ID`]).
    pub info: ModelInfo,
    /// [`ID`] or [`GO`]: whose efforts and limits apply.
    pub route: &'static str,
    pub wire: Wire,
    /// The route's Chat Completions root (`…/openai/v1`); its siblings serve the other APIs.
    pub base_url: String,
    pub auth: CredentialSource,
    pub http: HttpClient,
    pub retry: RetryPolicy,
    pub idle_timeout: Duration,
}

/// One OpenCode model on its own API, with what makes prompt caching work there: a stable
/// session id, a cache key (Responses) or breakpoints (Messages), and its reasoning replayed.
pub struct OpenCodeModel {
    info: ModelInfo,
    auth: CredentialSource,
    wire: Wire,
    /// The provider id `inner` marks its opaque data with.
    tag: &'static str,
    inner: Arc<dyn Model>,
}

impl OpenCodeModel {
    /// # Errors
    /// An unknown route.
    pub fn new(config: Config) -> Result<Self, LlmError> {
        let Config { info, route, wire, base_url, auth, http, retry, idle_timeout } = config;
        let dialect = super::dialect(route).ok_or_else(|| LlmError::new(ErrorClass::InvalidRequest, "unknown OpenCode route"))?;
        let root = base_url.trim_end_matches('/').trim_end_matches("/openai/v1").to_owned();
        let tag = if wire == Wire::Interactions { google::convert::PROVIDER } else { route };
        let model = ModelInfo { provider: tag.into(), ..info.clone() };
        let inner: Arc<dyn Model> = match wire {
            Wire::Chat => Arc::new(super::CompatModel::new(super::CompatConfig {
                dialect,
                base_url,
                auth: Some(auth.clone()),
                model,
                http,
                retry,
                idle_timeout,
            })),
            Wire::Messages => Arc::new(anthropic::AnthropicModel::new(anthropic::AnthropicConfig {
                base_url: format!("{root}/anthropic/v1"),
                auth: auth.clone(),
                mode: AuthMode::ApiKey,
                model,
                betas: vec![],
                http,
                retry,
                idle_timeout,
            })),
            Wire::Responses => Arc::new(openai::OpenAiModel::new(openai::OpenAiConfig {
                base_url,
                auth: auth.clone(),
                mode: AuthMode::ApiKey,
                model,
                http,
                retry,
                idle_timeout,
                organization: None,
                project: None,
            })),
            Wire::Interactions => Arc::new(google::GoogleModel::new(google::GoogleConfig {
                base_url: format!("{root}/google/v1beta"),
                auth: auth.clone(),
                model,
                http,
                retry,
                idle_timeout,
            })),
        };
        Ok(Self { info, auth, wire, tag, inner })
    }
}

fn opaque(part: &mut Part) -> Option<&mut Option<Opaque>> {
    match part {
        Part::Reasoning { opaque, .. } | Part::ToolCall { opaque, .. } | Part::HostedResult { opaque, .. } | Part::Compaction { opaque, .. } => {
            Some(opaque)
        }
        _ => None,
    }
}

#[async_trait::async_trait]
impl Model for OpenCodeModel {
    fn info(&self) -> &ModelInfo {
        &self.info
    }
    async fn prepare_auth(&self) -> Result<(), LlmError> {
        self.auth.current().await.map(drop)
    }
    async fn stream(&self, mut req: Request, mut cx: CallCx) -> Result<EventStream, LlmError> {
        req.model.clone_from(&self.info.id);
        // Reasoning is only its own model's to read: OpenCode's models sign and encrypt it differently.
        for slot in req.items.iter_mut().flat_map(|item| &mut item.parts).filter_map(opaque) {
            *slot = slot.take().filter(|o| o.matches_provider(ID) && o.model == self.info.id).map(|o| Opaque { provider: self.tag.into(), ..o });
        }
        let session = super::client::session_id(cx.session.as_deref());
        if self.wire == Wire::Responses && req.cache.key.is_none() {
            req.cache.key = Some(session.chars().take(64).collect());
        }
        let (Credential::ApiKey { key } | Credential::OAuth { access: key, .. }) = self.auth.current().await?;
        let invalid = |_| LlmError::new(ErrorClass::Auth, "invalid OpenCode API key");
        let mut bearer = HeaderValue::from_str(&format!("Bearer {key}")).map_err(invalid)?;
        bearer.set_sensitive(true);
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, bearer);
        headers.insert(USER_AGENT, HeaderValue::from_static(concat!("silo/", env!("CARGO_PKG_VERSION"))));
        headers.insert("x-opencode-session", HeaderValue::from_str(&session).map_err(invalid)?);
        cx.headers = headers;
        cx.session = Some(session);
        let model = self.info.id.clone();
        let events = self.inner.stream(req, cx).await?;
        Ok(Box::pin(events.map(move |event| {
            event.map(|mut event| {
                if let StreamEvent::PartDone { part } = &mut event
                    && let Some(Some(o)) = opaque(part)
                {
                    o.provider = ID.into();
                    o.model.clone_from(&model);
                }
                event
            })
        })))
    }
}
