use crate::{
    State,
    connection::{Sink, Subs},
};
use otto_core::CreateSession;
use otto_proto::*;
use serde_json::{Value, json};

pub(crate) fn core_error(error: otto_core::Error) -> RpcError {
    use otto_core::Error as E;
    match error {
        E::Store(otto_store::Error::NotFound(name)) => RpcError::not_found(name),
        E::Store(otto_store::Error::InvalidTransition(message)) => RpcError::bad_request(message),
        E::Invalid(message) if message.starts_with("unknown session") => RpcError::not_found(message),
        E::Invalid(message) if message.contains("busy") => RpcError::busy(message),
        E::Invalid(message) => RpcError::bad_request(message),
        E::Model(error) if error.class == otto_llm::ErrorClass::Auth => RpcError::auth_required(error.to_string()),
        E::Io(error) if error.kind() == std::io::ErrorKind::NotFound => RpcError::not_found(error),
        E::Closed => RpcError::busy("session is stopping"),
        error => RpcError::internal(error),
    }
}

/// The daemon user's home directory.
pub(crate) fn user_home() -> String {
    std::env::var("HOME").unwrap_or_else(|_| "/".into())
}

/// `project.open`: a non-empty `root`; else `cwd`'s git toplevel, else `cwd`; else home.
async fn project_root(root: String, cwd: Option<String>) -> String {
    if !root.is_empty() {
        return root;
    }
    let Some(cwd) = cwd.filter(|c| !c.is_empty()) else { return user_home() };
    let output = tokio::process::Command::new("git")
        .arg("-C")
        .arg(&cwd)
        .args(["rev-parse", "--show-toplevel"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .await;
    match output {
        Ok(output) if output.status.success() => {
            Some(String::from_utf8_lossy(&output.stdout).trim().to_owned()).filter(|r| !r.is_empty()).unwrap_or(cwd)
        }
        _ => cwd,
    }
}

/// What a starting server answers too; the rest fail `starting` until it is ready.
fn server(state: &State, method: Method) -> Result<Value, RpcError> {
    match method {
        Method::ServerInfo {} => Ok(json!(state.info())),
        // Stopping mid-start would leave the daemon opening its data with nothing to serve.
        Method::ServerShutdown {} => state.ready().map(|_| json!({})),
        Method::Ping {} => Ok(json!({})),
        Method::ApiList {} => Ok(json!(
            METHODS
                .iter()
                .map(|(method, description)| ApiMethod { method: (*method).into(), description: (*description).into() })
                .collect::<Vec<_>>()
        )),
        Method::ApiDescribe { method } => Ok(json!(api::describe(&method).ok_or_else(|| RpcError::method_not_found(&method))?)),
        _ => Err(state.not_ready()),
    }
}

pub(crate) async fn dispatch(state: &State, method: Method, sink: &Sink, subs: &Subs) -> Result<Value, RpcError> {
    let Ok(ready) = state.ready() else { return server(state, method) };
    let (runtime, auth) = (&ready.services.runtime, &ready.services.auth);
    match method {
        m @ (Method::ServerInfo {} | Method::ServerShutdown {} | Method::Ping {} | Method::ApiList {} | Method::ApiDescribe { .. }) => {
            server(state, m)
        }
        Method::ProjectOpen { root, cwd } => Ok(json!(runtime.open_project(project_root(root, cwd).await).await.map_err(core_error)?)),
        Method::ProjectList {} => Ok(json!(runtime.recent_projects().await.map_err(core_error)?)),
        Method::SessionCreate { project_root, project_id, agent, approval_mode, model, provider, title, parent, effort } => {
            let project = match (project_root, project_id) {
                (Some(root), None) => runtime.open_project(root).await.map_err(core_error)?,
                (None, Some(id)) => {
                    runtime.list_projects().await.map_err(core_error)?.into_iter().find(|p| p.id == id).ok_or_else(|| RpcError::not_found(id))?
                }
                _ => return Err(RpcError::bad_request("exactly one of project_root and project_id is required")),
            };
            if let Some(parent) = &parent {
                runtime.view(parent).await.map_err(core_error)?;
            }
            let handle = runtime
                .create_session(CreateSession {
                    project_id: project.id,
                    cwd: project.root.into(),
                    parent_id: parent,
                    agent: agent.unwrap_or_default(),
                    approval_mode,
                    provider,
                    model,
                    title: title.unwrap_or_default(),
                    effort,
                    ..Default::default()
                })
                .await
                .map_err(core_error)?;
            Ok(json!(runtime.with_plan(handle.view().await.map_err(core_error)?.info)))
        }
        Method::SessionList { project_id, include_archived } => {
            let projects = match project_id {
                Some(id) => vec![id],
                None => runtime.list_projects().await.map_err(core_error)?.into_iter().map(|p| p.id).collect(),
            };
            let mut sessions = Vec::new();
            for project in projects {
                sessions.extend(runtime.list_sessions(&project, include_archived).await.map_err(core_error)?);
            }
            Ok(json!(sessions.into_iter().map(|info| runtime.with_plan(info)).collect::<Vec<_>>()))
        }
        Method::SessionView { session_id, limit, before_seq } => {
            let window = otto_core::ViewWindow { limit: limit.map(|l| l as usize), before_seq, ..Default::default() };
            Ok(json!(runtime.view_window(&session_id, window).await.map_err(core_error)?))
        }
        Method::SessionSubscribe { session_id, after_seq } => {
            Ok(json!(crate::connection::subscribe(runtime, session_id, after_seq.unwrap_or(0), sink.clone(), subs).await?))
        }
        Method::SessionUnsubscribe { session_id } => {
            if let Some(task) = subs.lock().await.sessions.remove(&session_id) {
                task.abort();
                let _ = task.await;
            }
            Ok(json!({}))
        }
        Method::SessionFork { session_id, at_seq } => {
            let seq = match at_seq {
                Some(seq) => seq,
                None => runtime.view(&session_id).await.map_err(core_error)?.seq,
            };
            let handle = runtime.fork(&session_id, seq).await.map_err(core_error)?;
            Ok(json!(runtime.with_plan(handle.view().await.map_err(core_error)?.info)))
        }
        Method::SessionExport { session_id, path } => Ok(json!(runtime.export(&session_id, &path).await.map_err(core_error)?)),
        Method::SessionImport { path, project_id } => {
            let handle = runtime.import(&path, &project_id).await.map_err(core_error)?;
            Ok(json!(runtime.with_plan(handle.view().await.map_err(core_error)?.info)))
        }
        Method::SessionSetMode { session_id, approval_mode } => {
            runtime.set_approval_mode(&session_id, approval_mode).await.map_err(core_error)?;
            Ok(json!({}))
        }
        Method::SessionRename { session_id, title } => {
            runtime.rename(&session_id, title).await.map_err(core_error)?;
            Ok(json!({}))
        }
        Method::SessionUpdate { session_id, provider, model, agent, effort, reset_effort, folder } => {
            if [&provider, &model, &agent].into_iter().flatten().any(|v| v.trim().is_empty()) {
                return Err(RpcError::bad_request("provider, model and agent must not be empty"));
            }
            if reset_effort && effort.is_some() {
                return Err(RpcError::bad_request("effort and reset_effort are exclusive"));
            }
            // The folder's project as `project.open` finds it; `~` is this host's home.
            let folder = folder.map(|f| match f.trim().strip_prefix('~') {
                Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("{}{rest}", user_home()),
                _ => f.trim().to_owned(),
            });
            if folder.as_ref().is_some_and(|f| !f.starts_with('/')) {
                return Err(RpcError::bad_request("folder must be absolute or ~/…"));
            }
            let project_root = match folder {
                Some(folder) => Some(project_root(String::new(), Some(folder)).await),
                None => None,
            };
            let change = otto_core::Configure { provider, model, agent, effort, reset_effort, project_root };
            Ok(json!(runtime.configure(&session_id, change).await.map_err(core_error)?))
        }
        Method::SessionArchive { session_id } => {
            runtime.archive(&session_id, true).await.map_err(core_error)?;
            Ok(json!({}))
        }
        Method::SessionPrompt { session_id, input, delivery } => {
            if input.is_empty() {
                return Err(RpcError::bad_request("input must not be empty"));
            }
            Ok(json!(PromptAccepted { input_id: runtime.prompt(&session_id, input, delivery).await.map_err(core_error)? }))
        }
        Method::AttachmentPut { session_id, name, mime, data_base64, append_to } => {
            let bytes = otto_core::attachments::decode(&data_base64).map_err(RpcError::bad_request)?;
            Ok(json!(runtime.attachment_put(&session_id, &name, &mime, bytes, append_to.as_deref()).await.map_err(core_error)?))
        }
        Method::AttachmentGet { session_id, attachment_id, offset, length } => {
            Ok(json!(runtime.attachment_get(&session_id, &attachment_id, offset, length).await.map_err(core_error)?))
        }
        Method::SessionQueueRemove { session_id, input_id } => {
            runtime.queue_remove(&session_id, &input_id).await.map_err(core_error)?;
            Ok(json!({}))
        }
        Method::SessionQueueUpdate { session_id, input_id, delivery } => {
            runtime.queue_update(&session_id, &input_id, delivery).await.map_err(core_error)?;
            Ok(json!({}))
        }
        Method::SessionCancel { session_id } => {
            runtime.cancel(&session_id).await.map_err(core_error)?;
            Ok(json!({}))
        }
        Method::SessionStop { session_id } => Ok(json!(runtime.stop_session(&session_id).await.map_err(core_error)?)),
        Method::SessionWork { session_id } => Ok(json!(runtime.session_work(&session_id).await.map_err(core_error)?)),
        Method::SessionHandBack { session_id } => {
            runtime.hand_back(&session_id).await.map_err(core_error)?;
            Ok(json!({}))
        }
        Method::SessionCompact { session_id } => {
            runtime.compact(&session_id).await.map_err(core_error)?;
            Ok(json!({}))
        }
        Method::ShellDetach { session_id, call_id } => {
            runtime.detach_call(&session_id, &call_id).await.map_err(core_error)?;
            Ok(json!({}))
        }
        Method::JobList { session_id } => Ok(json!(runtime.list_jobs(&session_id).await.map_err(core_error)?)),
        Method::JobKill { session_id, job_id } => {
            runtime.kill_job(&session_id, &job_id).await.map_err(core_error)?;
            Ok(json!({}))
        }
        Method::JobStop { session_id, services } => Ok(json!(runtime.stop_jobs(&session_id, services).await.map_err(core_error)?)),
        Method::ApprovalAnswer { session_id, approval_id, decision, note } => {
            runtime.answer_approval_with_note(&session_id, &approval_id, decision, note).await.map_err(core_error)?;
            Ok(json!({}))
        }
        Method::QuestionAnswer { session_id, question_id, answer, action, content } => {
            let reply = otto_core::QuestionReply { answer, action, content };
            runtime.reply_question(&session_id, &question_id, reply).await.map_err(core_error)?;
            Ok(json!({}))
        }
        Method::ModelList { provider } => Ok(json!(auth.list_models(provider).await?)),
        Method::AuthStatus {} => Ok(json!(auth.status().await?)),
        Method::AuthLogin { provider, mode, api_key, device, base_url, paste, client } => {
            if provider.is_empty()
                // Local and custom servers (a `base_url`) may need no key.
                || (mode == AuthMode::ApiKey && base_url.is_none() && api_key.as_deref().is_none_or(str::is_empty))
                || (mode == AuthMode::Subscription && api_key.is_some())
                || ((device || paste) && mode != AuthMode::Subscription)
                || (device && paste)
            {
                return Err(RpcError::bad_request("login requires a provider and credentials matching its mode"));
            }
            if base_url.as_deref().is_some_and(|url| !(url.starts_with("http://") || url.starts_with("https://"))) {
                return Err(RpcError::bad_request("base_url must start with http:// or https://"));
            }
            if let Some(client) = client {
                auth.set_login_client(provider.clone(), client).await?;
            }
            Ok(json!(auth.login(provider, mode, api_key, device, base_url, paste).await?))
        }
        Method::AuthLoginComplete { login_id, code } => Ok(json!(auth.login_complete(login_id, code).await?)),
        Method::AuthLoginCancel { login_id } => {
            auth.login_cancel(login_id).await?;
            Ok(json!({}))
        }
        Method::AuthLogout { provider } => {
            auth.logout(provider).await?;
            Ok(json!({}))
        }
        Method::ToolsList { session_id } => {
            let id = session_id.ok_or_else(|| RpcError::bad_request("tools.list requires session_id to resolve effective tools"))?;
            Ok(json!(runtime.tools(&id).await.map_err(core_error)?))
        }
        Method::AgentsList {} => Ok(json!(runtime.agents(None))),
        Method::AgentsGet { name, cwd } => Ok(json!(runtime.agent(&name, cwd.as_deref().map(std::path::Path::new)).map_err(core_error)?)),
        Method::AgentsSave { agent, previous_name, cwd } => {
            Ok(json!(runtime.save_agent(&agent, previous_name.as_deref(), cwd.as_deref().map(std::path::Path::new)).map_err(core_error)?))
        }
        Method::AgentsDelete { name, scope, cwd } => {
            runtime.delete_agent(&name, scope, cwd.as_deref().map(std::path::Path::new)).map_err(core_error)?;
            Ok(json!({}))
        }
        Method::ToolsCatalog { cwd } => Ok(json!(runtime.tool_catalog(cwd.as_deref().map(std::path::Path::new)).await)),
        Method::SkillsList { project_root } => Ok(json!(runtime.skills(project_root.as_deref().map(std::path::Path::new)))),
        Method::CommandsList { project_root } => Ok(json!(runtime.commands(project_root.as_deref().map(std::path::Path::new)))),
        Method::FilesComplete { cwd, query, limit } => {
            Ok(json!(runtime.complete_files(cwd, query, usize::try_from(limit).unwrap_or(usize::MAX)).await.map_err(core_error)?))
        }
        Method::ConfigGet { key } => {
            let settings = ready.settings.lock().await;
            Ok(json!(ConfigValue { value: key.map_or_else(|| settings.clone(), |key| settings.get(key).cloned().unwrap_or(Value::Null)) }))
        }
        Method::ConfigSet { key, value } => {
            if key.is_empty() {
                return Err(RpcError::bad_request("config key must not be empty"));
            }
            let mut settings = ready.settings.lock().await;
            let mut next = settings.clone();
            next.as_object_mut().ok_or_else(|| RpcError::internal("config must be an object"))?.insert(key, value);
            let next_defaults = defaults(&next)?;
            runtime.set_config(next_defaults).map_err(core_error)?;
            if let Err(error) = save_json(&state.home.join("config.json"), &next).await {
                runtime.set_config(defaults(&settings)?).map_err(core_error)?;
                return Err(error);
            }
            *settings = next;
            Ok(json!({}))
        }
        Method::PlanUsage { provider } => Ok(json!(runtime.plan_usage(provider.as_deref()))),
        m @ (Method::McpList { .. }
        | Method::McpAdd { .. }
        | Method::McpUpdate { .. }
        | Method::McpRemove { .. }
        | Method::McpLogin { .. }
        | Method::McpLoginComplete { .. }
        | Method::McpLoginCancel { .. }
        | Method::McpLogout { .. }) => crate::mcp::dispatch(&ready.services.mcp, m).await,
        Method::UsageSummary { since_ms, utc_offset_minutes } => {
            Ok(json!(runtime.usage_summary(since_ms, utc_offset_minutes.unwrap_or(0)).await.map_err(core_error)?))
        }
        Method::TextPolish { text, vocabulary, style } => {
            Ok(json!(otto_proto::PolishedText { text: runtime.polish(&text, &vocabulary, style).await.map_err(core_error)? }))
        }
        Method::MediaStatus {} => {
            let media = ready.services.media.clone();
            // Stale live catalogs are fetched behind this answer; the next status has them.
            let behind = media.clone();
            tokio::spawn(async move { behind.refresh_catalogs(false).await });
            blocking(move || Ok(json!(media.status()))).await
        }
        Method::MediaSetKey { provider, api_key } => {
            let media = ready.services.media.clone();
            let added = api_key.as_deref().is_some_and(|k| !k.trim().is_empty());
            let (behind, id) = (media.clone(), provider.clone());
            let info = blocking(move || media.set_key(&provider, api_key).map(|info| json!(info)).map_err(media_error)).await?;
            // A new key opens catalogs that need one (Higgsfield's); fetch it now, not at the next start.
            if added {
                tokio::spawn(async move { behind.refresh_catalog(&id).await });
            }
            Ok(info)
        }
        Method::MediaSetDefault { kind, provider, model } => {
            let media = ready.services.media.clone();
            blocking(move || media.set_default(kind, provider, model).map(|status| json!(status)).map_err(media_error)).await
        }
        Method::MediaModels { kind, query, input, provider, refresh } => {
            let media = &ready.services.media;
            Ok(json!(media.models(kind, query.as_deref(), input, provider.as_deref(), refresh).await.map_err(media_error)?))
        }
        Method::MediaModelSchema { model, mode } => Ok(json!(ready.services.media.model_schema(&model, mode.as_deref()).await.map_err(media_error)?)),
        Method::StudioRunCard { cwd, canvas, node } => {
            otto_media::studio::start_card(&ready.services.media, std::path::Path::new(&cwd), &canvas, &node).await.map_err(card_error)?;
            Ok(json!({}))
        }
        Method::StudioStopCard { cwd, canvas, node } => {
            otto_media::studio::stop_card(&ready.services.media, std::path::Path::new(&cwd), &canvas, &node).await.map_err(card_error)?;
            Ok(json!({}))
        }
        Method::StudioPreviewCard { cwd, canvas, node, models } => Ok(json!(
            otto_media::studio::preview_card(&ready.services.media, std::path::Path::new(&cwd), &canvas, &node, &models).await.map_err(card_error)?
        )),
        Method::StudioMentions { cwd, query, limit } => {
            let limit = usize::try_from(limit).unwrap_or(usize::MAX);
            blocking(move || Ok(json!(studio_mentions(std::path::Path::new(&cwd), &query, limit)))).await
        }
    }
}
/// A card problem as an error: `no_provider` keeps its code, with `data: {kind, provider?}` for the media setup card.
fn card_error(p: otto_media::studio::Problem) -> RpcError {
    let mut error = match p.code {
        "not_found" => RpcError::not_found(&p.message),
        "no_silo" => RpcError::new("no_silo", p.message.clone()),
        "no_provider" => RpcError::new("no_provider", p.message.clone()),
        _ => RpcError::bad_request(p.message.clone()),
    };
    if p.code == "no_provider" {
        error.data = Some(json!({"kind": p.kind, "provider": p.provider}));
    }
    error
}
/// `studio.mentions`: the studio's entities and canvases matching `query` (fuzzy, as `files.complete`), or for
/// `canvas#text` that canvas's nodes (canvas mentions of `canvas#node_id`).
fn studio_mentions(cwd: &std::path::Path, query: &str, limit: usize) -> Vec<StudioMention> {
    let Some(root) = otto_tools::studio::root_for(cwd) else { return Vec::new() };
    otto_tools::studio::mentions(&root, query, limit)
        .into_iter()
        .map(|c| StudioMention {
            kind: if c.entity { MentionKind::Entity } else { MentionKind::Canvas },
            target: c.target,
            name: c.name,
            detail: c.detail,
        })
        .collect()
}
async fn blocking(f: impl FnOnce() -> Result<Value, RpcError> + Send + 'static) -> Result<Value, RpcError> {
    tokio::task::spawn_blocking(f).await.map_err(RpcError::internal)?
}
fn media_error(error: otto_media::MediaError) -> RpcError {
    match error.kind {
        otto_media::MediaErrorKind::Invalid => RpcError::bad_request(error.message),
        _ => RpcError::internal(error.message),
    }
}
pub(crate) fn defaults(value: &Value) -> Result<otto_core::SessionDefaults, RpcError> {
    if !value.is_object() {
        return Err(RpcError::bad_request("config must be an object"));
    }
    let string = |key: &str| -> Result<Option<String>, RpcError> {
        match value.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) if !text.trim().is_empty() => Ok(Some(text.clone())),
            _ => Err(RpcError::bad_request(format!("{key} must be a nonempty string or null"))),
        }
    };
    Ok(otto_core::SessionDefaults {
        agent: string("agent")?,
        provider: string("provider")?,
        model: string("model")?,
        approval_mode: match value.get("approval_mode") {
            None | Some(Value::Null) => Some(Default::default()),
            Some(mode) => Some(serde_json::from_value(mode.clone()).map_err(|e| RpcError::bad_request(format!("approval_mode: {e}")))?),
        },
        native_compaction: match value.get("native_compaction") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(on)) => *on,
            _ => return Err(RpcError::bad_request("native_compaction must be a boolean or null")),
        },
        search_engine: match value.get("search_engine") {
            None | Some(Value::Null) => Default::default(),
            Some(Value::String(name)) => name.parse().map_err(|e: String| RpcError::bad_request(format!("search_engine: {e}")))?,
            _ => return Err(RpcError::bad_request("search_engine must be a string or null")),
        },
        effort: match value.get("effort") {
            None | Some(Value::Null) => None,
            Some(effort) => Some(serde_json::from_value(effort.clone()).map_err(|e| RpcError::bad_request(format!("effort: {e}")))?),
        },
        turn_snapshots: match value.get("turn_snapshots") {
            None | Some(Value::Null) => true,
            Some(Value::Bool(on)) => *on,
            _ => return Err(RpcError::bad_request("turn_snapshots must be a boolean or null")),
        },
    })
}
async fn save_json(path: &std::path::Path, value: &Value) -> Result<(), RpcError> {
    let temporary = path.with_extension("json.tmp");
    tokio::fs::write(&temporary, serde_json::to_vec_pretty(value).map_err(RpcError::internal)?).await.map_err(RpcError::internal)?;
    tokio::fs::rename(temporary, path).await.map_err(RpcError::internal)
}
