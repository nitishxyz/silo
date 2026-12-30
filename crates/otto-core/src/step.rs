use crate::{
    Error, Result,
    approvals::Bridge,
    session::{Context, Live},
};
use futures::{FutureExt, StreamExt};
use otto_llm::*;
use otto_proto::{ApprovalDecision, Event, InputPart, QueuedInput};
use otto_store::{Projection, ToolStatus, UsageRecord};
use otto_tools::policy::{Decision, Rule, RuleDecision};
use otto_tools::{ToolCx, ToolOutput};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

pub(crate) fn model_name(live: &Live) -> String {
    if live.row.provider == "anthropic" || live.row.model.starts_with("claude-") { "Claude".into() } else { live.row.model.clone() }
}

pub(crate) fn rejection(live: &Live, reason: &FinishReason, task: &str) -> Result<()> {
    let action = match reason {
        FinishReason::Refusal => "declined",
        FinishReason::ContentFilter => "blocked",
        _ => return Ok(()),
    };
    Err(Error::Invalid(format!("{} {action} {task}.", model_name(live))))
}

pub(crate) async fn run(cx: Arc<Context>, input: QueuedInput, turn: i64, cancel: CancellationToken) -> Result<()> {
    cx.emit(Event::TurnStarted { turn }, Projection::TurnStatus(otto_store::TurnStatus::Running), turn, 0).await?;
    let snapshot = Snapshot::start(&cx, turn);
    let mut result = run_inner(cx.clone(), input, turn, &cancel, &snapshot).await;
    if !cancel.is_cancelled() && !(result.is_ok() && crate::subagents::holds_for_jobs(&cx).await) {
        let error = result.as_ref().err().map(ToString::to_string);
        if let Err(error) = crate::subagents::completed(&cx, turn, if error.is_some() { "error" } else { "done" }, error).await
            && result.is_ok()
        {
            result = Err(error);
        }
    }
    let status = if cancel.is_cancelled() {
        otto_proto::TurnStatus::Cancelled
    } else if result.is_err() {
        otto_proto::TurnStatus::Error
    } else {
        otto_proto::TurnStatus::Done
    };
    if let Err(error) = &result {
        let (class, message, retryable) = match error {
            Error::Model(e) => {
                let provider = cx.live().row.provider.clone();
                let resets_in = if e.class == ErrorClass::QuotaExhausted { plan_reset(&cx, &provider) } else { None };
                let class = serde_json::to_value(e.class)?.as_str().unwrap_or("other").to_owned();
                (class, e.describe(&otto_llm::providers::display_name(&provider), resets_in), e.retryable())
            }
            _ => ("other".into(), error.to_string(), false),
        };
        cx.emit(Event::Error { class, message, retryable }, Projection::None, turn, 0).await?;
    }
    let stored = match status {
        otto_proto::TurnStatus::Cancelled => otto_store::TurnStatus::Cancelled,
        otto_proto::TurnStatus::Error => otto_store::TurnStatus::Error,
        _ => otto_store::TurnStatus::Done,
    };
    let session_id = cx.row.id.clone();
    let usage = cx
        .runtime
        .db(move |s| {
            let mut total = Usage::default();
            for event in s.turn_events(&session_id, turn, &["usage"])? {
                let usage: Usage = serde_json::from_value(event.payload["usage"].clone())?;
                total.input += usage.input;
                total.output += usage.output;
                total.cache_read += usage.cache_read;
                total.cache_write += usage.cache_write;
                total.cache_write_1h += usage.cache_write_1h;
                total.reasoning += usage.reasoning;
            }
            Ok(total)
        })
        .await?;
    let changes = turn_changes(&cx, turn, snapshot).await;
    cx.emit(Event::TurnFinished { turn, status, usage, changes }, Projection::TurnStatus(stored), turn, 0).await?;
    result
}
/// The turn's base snapshot, taken while the first model request already runs: only what can change the work tree
/// waits for it.
struct Snapshot {
    base: futures::future::Shared<futures::future::BoxFuture<'static, Arc<crate::snapshot::Start>>>,
    /// A tool that can change files ran.
    touched: std::sync::atomic::AtomicBool,
}
impl Snapshot {
    fn start(cx: &Arc<Context>, turn: i64) -> Arc<Self> {
        let cx = cx.clone();
        let task = tokio::spawn(async move { turn_snapshot(&cx, turn).await });
        let base = async move { Arc::new(task.await.unwrap_or(crate::snapshot::Start::Off)) }.boxed().shared();
        Arc::new(Self { base, touched: false.into() })
    }
    /// Before tool `spec` runs: a reader goes ahead, anything else after the snapshot.
    async fn before(&self, spec: &otto_tools::ToolSpec) {
        let changes = spec.effects.write || spec.effects.process;
        if changes || spec.name == "changes_show" {
            self.base.clone().await;
        }
        if changes {
            self.touched.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
}
/// The work tree as the turn starts (`snapshot`), its tree id kept as the turn's `base_tree`.
async fn turn_snapshot(cx: &Context, turn: i64) -> crate::snapshot::Start {
    let start = crate::snapshot::start(std::path::Path::new(&cx.cwd()), cx.runtime.defaults().turn_snapshots).await;
    if let crate::snapshot::Start::Git { base: Some(base) } = &start {
        let (id, base) = (cx.row.id.clone(), base.clone());
        if let Err(error) = cx.runtime.db(move |s| Ok(s.set_turn_trees(&id, turn, Some(&base), None)?)).await {
            tracing::warn!(%error, "recording a turn's base tree");
        }
    }
    start
}
/// The work tree as the turn ends, its tree id kept as the turn's `end_tree`, and what the turn changed.
async fn turn_changes(cx: &Context, turn: i64, snapshot: Arc<Snapshot>) -> Option<otto_proto::TurnChanges> {
    let start = snapshot.base.clone().await;
    let (end, changes) = match &*start {
        // Nothing that could change files ran: it ends as it began.
        crate::snapshot::Start::Git { base } if !snapshot.touched.load(std::sync::atomic::Ordering::Relaxed) => (base.clone(), None),
        start => crate::snapshot::finish(std::path::Path::new(&cx.cwd()), &cx.row.id, start).await,
    };
    if let Some(end) = end {
        let id = cx.row.id.clone();
        if let Err(error) = cx.runtime.db(move |s| Ok(s.set_turn_trees(&id, turn, None, Some(&end))?)).await {
            tracing::warn!(%error, "recording a turn's end tree");
        }
    }
    changes
}
/// `changes_show` reviews "this turn" or "this session" from otto's snapshots:
/// the turn's and the session's first `base_tree` go in its input as
/// `turn_base` / `session_base` (added after the input is checked, so the
/// model can't set them). Without a snapshot they are left out and the tool falls back to
/// the work tree against HEAD.
async fn with_snapshots(cx: &Context, name: &str, mut value: serde_json::Value, turn: i64) -> serde_json::Value {
    if name != "changes_show" {
        return value;
    }
    let Some(input) = value.as_object_mut() else { return value };
    input.remove("turn_base");
    input.remove("session_base");
    let id = cx.row.id.clone();
    let trees = cx.runtime.db(move |s| Ok((s.turn_trees(&id, turn)?.0, s.session_base_tree(&id)?))).await;
    match trees {
        Ok((turn_base, session_base)) => {
            for (key, tree) in [("turn_base", turn_base), ("session_base", session_base)] {
                if let Some(tree) = tree {
                    input.insert(key.into(), serde_json::Value::String(tree));
                }
            }
        }
        Err(error) => tracing::warn!(%error, "reading snapshots for changes_show"),
    }
    value
}
/// A retry wait as the `model.retrying` event.
fn retrying(notice: &RetryNotice) -> Event {
    let at_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    Event::ModelRetrying {
        class: serde_json::to_value(notice.class).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_else(|| "other".into()),
        message: notice.message.clone(),
        delay_ms: u64::try_from(notice.delay.as_millis()).unwrap_or(u64::MAX),
        attempt: notice.attempt,
        max_attempts: notice.max_attempts,
        at_ms,
    }
}
/// When `provider`'s spent plan windows reset (the last of them), from its last plan usage.
fn plan_reset(cx: &Context, provider: &str) -> Option<std::time::Duration> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    let now = i64::try_from(now).ok()?;
    let plans = cx.runtime.plan_usage(Some(provider));
    let at = plans.iter().flat_map(|p| &p.usage.windows).filter(|w| w.used >= 0.99).filter_map(|w| w.resets_at).filter(|at| *at > now).max()?;
    Some(std::time::Duration::from_secs(u64::try_from(at - now).ok()?))
}
/// The input as a user item's parts and the `@` mentions in their text.
async fn parts(cx: &Context, input: Vec<InputPart>) -> Result<(Vec<Part>, Vec<Mention>)> {
    let mut parts = Vec::new();
    let mut mentions = Vec::new();
    let mut run = Vec::new();
    for part in input {
        if matches!(part, InputPart::Text { .. } | InputPart::Mention { .. }) {
            run.push(part);
            continue;
        }
        text_run(cx, std::mem::take(&mut run), &mut parts, &mut mentions)?;
        parts.push(match part {
            InputPart::Text { .. } | InputPart::Mention { .. } => continue,
            InputPart::Image { mime, data_base64 } => Part::Image(Media { mime, source: MediaSource::Base64 { data: data_base64 }, name: None }),
            InputPart::File { path } => {
                Part::text(format!("Attached file {path}:\n{}", tokio::fs::read_to_string(std::path::Path::new(&cx.cwd()).join(&path)).await?))
            }
            InputPart::Attachment { id } => {
                parts.extend(attachment(cx, &id).await?);
                continue;
            }
        });
    }
    text_run(cx, run, &mut parts, &mut mentions)?;
    Ok((parts, mentions))
}
/// Text parts in a row: each its own part, or with a mention among them one part with each
/// mention as `@target` (a skill's `/name`), its range in [`Item::text`] noted and checked (an unknown agent,
/// a missing path, no such skill).
fn text_run(cx: &Context, run: Vec<InputPart>, parts: &mut Vec<Part>, mentions: &mut Vec<Mention>) -> Result<()> {
    let user = &cx.runtime.0.config.user_config_dir;
    if !run.iter().any(|p| matches!(p, InputPart::Mention { .. })) {
        for part in run {
            if let InputPart::Text { text } = part {
                parts.push(Part::text(crate::commands::expand(&cx.root(), user, &text)?));
            }
        }
        return Ok(());
    }
    let base: usize = parts.iter().map(|p| if let Part::Text { text, .. } = p { text.len() } else { 0 }).sum();
    let agents: Vec<String> = crate::agents::discover(&cx.root(), user).into_iter().map(|a| a.name).collect();
    // A leading skill reads `/name`: not a command to expand.
    let skill_first = matches!(run.first(), Some(InputPart::Mention { kind: MentionKind::Skill, .. }));
    let skills = std::cell::OnceCell::new();
    let skills = || skills.get_or_init(|| crate::skills::discover(&cx.root(), user).into_iter().map(|s| s.name).collect::<Vec<_>>());
    let models = cx.runtime.mention_models();
    let studio = std::cell::OnceCell::new();
    let studio = || studio.get_or_init(|| otto_tools::studio::root_for(std::path::Path::new(&cx.cwd()))).as_deref();
    let mut text = String::new();
    for part in run {
        match part {
            InputPart::Text { text: t } => text.push_str(&t),
            InputPart::Mention { kind, target } => {
                let start = base + text.len();
                text.push(if kind == MentionKind::Skill { '/' } else { '@' });
                text.push_str(&target);
                let found = match kind {
                    MentionKind::Agent => agents.contains(&target),
                    MentionKind::File => project_path(&cx.cwd(), &target),
                    MentionKind::Model => models.as_ref().is_some_and(|m| m.resolve(&target).is_some()),
                    MentionKind::Entity => studio().is_some_and(|root| otto_tools::studio::mention_target(root, &target).is_some()),
                    MentionKind::Canvas => studio().is_some_and(|root| canvas_node(root, &target).is_some()),
                    MentionKind::Skill => skills().contains(&target),
                };
                mentions.push(Mention { kind, range: [start, base + text.len()], missing: !found, target });
            }
            _ => {}
        }
    }
    parts.push(Part::text(if skill_first { text } else { crate::commands::expand(&cx.root(), user, &text)? }));
    Ok(())
}
/// `target` is a file, or a folder when it ends in `/`, inside `cwd`.
fn project_path(cwd: &str, target: &str) -> bool {
    let relative = std::path::Path::new(target.trim_end_matches('/'));
    let inside = !target.is_empty() && relative.components().all(|c| matches!(c, std::path::Component::Normal(_) | std::path::Component::CurDir));
    inside && std::fs::metadata(std::path::Path::new(cwd).join(relative)).is_ok_and(|m| !target.ends_with('/') || m.is_dir())
}
/// A canvas mention's canvas (`ep01-pilot`) and node (`ep01-pilot#n_3f2a9c`) from `canvas.json`, read only:
/// the canvas, and the node when one is named (`Value::Null` for none).
fn canvas_node(root: &std::path::Path, target: &str) -> Option<(serde_json::Value, serde_json::Value)> {
    let (name, node) = target.split_once('#').map_or((target, None), |(c, n)| (c, Some(n)));
    let canvas = otto_tools::studio::canvas_file(root, name)?;
    let found = match node {
        Some(id) => canvas["nodes"].as_array()?.iter().find(|n| n["id"] == id)?.clone(),
        None => serde_json::Value::Null,
    };
    Some((canvas, found))
}
/// One line on a mentioned canvas or node: its kind, path, prompt and status.
fn canvas_line(target: &str, canvas: &serde_json::Value, node: &serde_json::Value) -> String {
    let short = |s: &str| {
        let s = s.trim().replace('\n', " ");
        if s.chars().count() > 300 { format!("{}…", s.chars().take(300).collect::<String>()) } else { s }
    };
    let name = target.split('#').next().unwrap_or(target);
    if node.is_null() {
        let count = canvas["nodes"].as_array().map_or(0, Vec::len);
        let title = canvas["title"].as_str().unwrap_or(name);
        return format!("- {target}: canvas \"{title}\", {count} nodes; canvas_read {{canvas: \"{name}\"}} shows it.");
    }
    let body = &node["body"];
    let s = |k: &str| body[k].as_str().filter(|v| !v.is_empty());
    let mut parts: Vec<String> = Vec::new();
    match s("kind").unwrap_or("node") {
        "gen" => {
            let makes = s("makes").unwrap_or("image");
            parts.push(format!("{makes} card{}", s("title").map_or_else(String::new, |t| format!(" \"{t}\""))));
            parts.push(format!("status {}", s("status").unwrap_or("draft")));
            if let Some(m) = s("model") {
                parts.push(format!("model {m}"));
            }
            let takes = body["takes"].as_array().cloned().unwrap_or_default();
            let picked = body["pick"].as_u64().and_then(|i| takes.get(usize::try_from(i).ok()?)).or_else(|| takes.last());
            if let Some(path) = picked.and_then(|t| t["path"].as_str()) {
                parts.push(format!("take {path} ({} of {})", body["pick"].as_u64().map_or(takes.len() as u64, |i| i + 1), takes.len()));
            }
            if let Some(p) = s("prompt") {
                parts.push(format!("prompt \"{}\"", short(p)));
            }
            if let Some(e) = s("error") {
                parts.push(format!("error: {}", short(e)));
            }
        }
        "asset" => {
            parts.push(format!("{} asset {}", s("media").unwrap_or("file"), s("path").unwrap_or("?")));
            if let Some(p) = s("prompt") {
                parts.push(format!("prompt \"{}\"", short(p)));
            }
        }
        "note" => parts.push(format!("note \"{}\"", short(s("text").unwrap_or_default()))),
        "entity" => parts.push(format!("world entity {} (its sheet)", s("id").unwrap_or("?"))),
        "frame" => parts.push(format!("{} frame \"{}\"", s("role").unwrap_or("group"), s("title").unwrap_or_default())),
        other => parts.push(other.to_owned()),
    }
    format!("- {target}: {}", parts.join("; "))
}
/// The model's note on a user item's mentions (those found): which skills to load first, which agents to delegate
/// to, which paths to read, which media models to generate with (resolved through `models`), and the studio's
/// entities and canvas nodes (read from the studio holding `cwd`).
pub(crate) fn mention_note(mentions: &[Mention], models: Option<&dyn crate::MentionModels>, cwd: &str) -> Option<String> {
    let named = |kind: MentionKind| {
        let mut names: Vec<&str> = Vec::new();
        for m in mentions.iter().filter(|m| m.kind == kind && !m.missing) {
            if !names.contains(&m.target.as_str()) {
                names.push(&m.target);
            }
        }
        names
    };
    let (agents, files) = (named(MentionKind::Agent), named(MentionKind::File));
    let mut lines = Vec::new();
    match named(MentionKind::Skill).as_slice() {
        [] => {}
        [one] => lines.push(format!(
            "Mentioned skills: {one}. Load it with skill {{name: \"{one}\"}} before you answer, unless it is already loaded in this conversation, and follow it."
        )),
        several => lines.push(format!(
            "Mentioned skills: {}. Load each with skill {{name: \"<name>\"}} before you answer, unless it is already loaded in this conversation, and follow them.",
            several.join(", ")
        )),
    }
    if let [one] = agents.as_slice() {
        lines.push(format!("Mentioned agents: {one}. Delegate the matching part with subagent {{agent:\"{one}\"}}."));
    } else if !agents.is_empty() {
        lines.push(format!("Mentioned agents: {}. Delegate the matching parts with subagent {{agent:\"<name>\"}}.", agents.join(", ")));
    }
    if !files.is_empty() {
        lines.push(format!("Mentioned files: {} (paths relative to the project; read them as needed).", files.join(", ")));
    }
    let media: Vec<String> = named(MentionKind::Model)
        .into_iter()
        .filter_map(|handle| models?.resolve(handle))
        .map(|m| {
            let kind = match m.kind {
                otto_proto::MediaKind::Image => "image",
                otto_proto::MediaKind::Video => "video",
                otto_proto::MediaKind::Audio => "audio",
            };
            format!("{} ({kind}) → generate_media {{model: \"{}\"}}", m.name, m.handle)
        })
        .collect();
    if !media.is_empty() {
        lines.push(format!(
            "Mentioned models: {}. Use them for the matching generation; don't ask which model. Call media_model_schema first if the request needs more than a prompt.",
            media.join("; ")
        ));
    }
    let (entities, canvases) = (named(MentionKind::Entity), named(MentionKind::Canvas));
    if let Some(root) = (!entities.is_empty() || !canvases.is_empty()).then(|| otto_tools::studio::root_for(std::path::Path::new(cwd))).flatten() {
        let found: Vec<String> = entities
            .iter()
            .filter_map(|target| otto_tools::studio::mention_target(&root, target))
            .map(|(e, look)| {
                // One of its named references (`characters/mara#coat`): that file and its job.
                if let Some(look) = look {
                    let mut line = format!("- {}, {} ({} reference {}#{}): {}", e.name, look.name, e.kind(), e.id, look.id, look.path);
                    if let Some(defines) = &look.defines {
                        line.push_str(&format!("; defines {defines}"));
                    }
                    line.push_str(&format!(
                        ". Pass this file as a reference when generating them (a card prompt's @{}#{} wires it and states its job); entity file {}.",
                        e.id, look.id, e.file
                    ));
                    return line;
                }
                let mut line = format!("- {} ({}): {}", e.name, e.kind(), e.file);
                if let Some(sheet) = &e.sheet {
                    line.push_str(&format!("; sheet {sheet}"));
                }
                if !e.refs.is_empty() {
                    line.push_str(&format!("; refs {}", e.refs.join(", ")));
                }
                line.push_str(if e.sheet.is_some() {
                    ". Pass the sheet (and refs that fit) as references when generating them; read the file for details."
                } else {
                    ". No sheet yet; read the file for details."
                });
                line
            })
            .collect();
        if !found.is_empty() {
            lines.push(format!("Mentioned world entities:\n{}", found.join("\n")));
        }
        let nodes: Vec<String> = canvases.iter().filter_map(|t| canvas_node(&root, t).map(|(canvas, node)| canvas_line(t, &canvas, &node))).collect();
        if !nodes.is_empty() {
            lines.push(format!("Mentioned canvases and nodes:\n{}", nodes.join("\n")));
        }
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}
/// User items with mentions get their note after the text, for the model only.
pub(crate) fn noted(models: Option<&dyn crate::MentionModels>, cwd: &str, mut items: Vec<Item>) -> Vec<Item> {
    for item in &mut items {
        if let Some(note) = mention_note(&item.mentions, models, cwd) {
            item.parts.push(Part::text(note));
        }
    }
    items
}
/// An attachment's note, then the image, downscaled, when it is one (kept for the transcript; a model
/// without vision isn't sent it: [`visible`]).
async fn attachment(cx: &Context, id: &str) -> Result<Vec<Part>> {
    let dir = otto_tools::attachments::dir(&cx.runtime.attachments_root(), &cx.row.id);
    let (attachment, path) = otto_tools::attachments::get(&dir, id)?;
    let mut parts = vec![Part::text(attachment.note())];
    let bytes = tokio::fs::read(&path).await?;
    if otto_tools::images::decodable(&bytes) {
        let prepared =
            tokio::task::spawn_blocking(move || otto_tools::images::prepare(&bytes, otto_tools::images::MAX_EDGE, otto_tools::images::QUALITY))
                .await
                .map_err(|e| Error::Invalid(e.to_string()))?;
        if let Ok(image) = prepared {
            let data = otto_tools::attachments::encode(&image.bytes);
            parts.push(Part::Image(Media { mime: image.mime.into(), source: MediaSource::Base64 { data }, name: Some(attachment.name) }));
        }
    }
    Ok(parts)
}
/// `items` with every image within [`otto_tools::images::REQUEST_EDGE`]: a session that took a bigger
/// one before tools were bounded (a retina browser screenshot) works again rather than failing each request.
/// Downscaled ones are remembered by their data, so a session's old image is reworked once, not every step.
pub(crate) fn fitted(mut items: Vec<Item>) -> Vec<Item> {
    use std::{
        collections::HashMap,
        hash::{Hash as _, Hasher as _},
        sync::Mutex,
    };
    type Fits = HashMap<u64, Option<(&'static str, String)>>;
    static DONE: std::sync::LazyLock<Mutex<Fits>> = std::sync::LazyLock::new(Mutex::default);
    let fit = |m: &mut Media| {
        let MediaSource::Base64 { data } = &mut m.source else { return };
        if data.is_empty() {
            return;
        }
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        data.hash(&mut hasher);
        let key = hasher.finish();
        let known = DONE.lock().ok().and_then(|d| d.get(&key).cloned());
        let result = known.unwrap_or_else(|| {
            let r = otto_tools::images::fit_base64(data);
            if let Ok(mut done) = DONE.lock() {
                if done.len() >= 64 {
                    done.clear();
                }
                done.insert(key, r.clone());
            }
            r
        });
        if let Some((mime, new)) = result {
            mime.clone_into(&mut m.mime);
            *data = new;
        }
    };
    for part in items.iter_mut().flat_map(|i| i.parts.iter_mut()) {
        match part {
            Part::Image(m) => fit(m),
            Part::ToolResult { content, .. } => content.iter_mut().for_each(|c| {
                if let ResultPart::Image(m) = c {
                    fit(m);
                }
            }),
            _ => {}
        }
    }
    items
}
/// What a model sees of `items`: one without vision gets a line in place of each image (an
/// attachment's note still says what it is, so `copy_attachment` works).
pub(crate) fn visible(mut items: Vec<Item>, vision: bool) -> Vec<Item> {
    if vision {
        return items;
    }
    let note = |m: &Media| format!("[{} not sent: this model can't view images]", m.name.as_deref().unwrap_or("image"));
    for part in items.iter_mut().flat_map(|i| i.parts.iter_mut()) {
        match part {
            Part::Image(m) => *part = Part::text(note(m)),
            Part::ToolResult { content, .. } => {
                for c in content.iter_mut() {
                    if let ResultPart::Image(m) = c {
                        *c = ResultPart::text(note(m));
                    }
                }
            }
            _ => {}
        }
    }
    items
}
/// Commit a user input unless a UserPromptSubmit hook blocks it (`false`).
async fn input(cx: &Context, input: QueuedInput, turn: i64, step: i64) -> Result<bool> {
    // An outbox wake has no input of its own; the deliveries are the input.
    if input.input.is_empty() {
        return Ok(true);
    }
    let prompt = input
        .input
        .iter()
        .filter_map(|p| match p {
            InputPart::Text { text } => Some(text.clone()),
            InputPart::Mention { target, .. } => Some(format!("@{target}")),
            _ => None,
        })
        .collect::<String>();
    let hook = apply_hook(cx, "UserPromptSubmit", "", serde_json::json!({"prompt":prompt}), turn, step).await?;
    if let Some(reason) = hook.deny.or(hook.stop) {
        cx.emit(
            Event::Error { class: "hook".into(), message: format!("Prompt blocked by a hook: {reason}"), retryable: false },
            Projection::None,
            turn,
            step,
        )
        .await?;
        return Ok(false);
    }
    let (parts, mentions) = parts(cx, input.input).await?;
    let mut item = Item::new(input.id, Role::User, parts);
    item.mentions = mentions;
    cx.item(item, turn, step).await?;
    Ok(true)
}
/// Hand pending steering input to the live model stream, in arrival order.
/// What the model cannot take stays queued for the next step boundary.
async fn hand_off(cx: &Context, session: &dyn ModelSession, built: &mut std::collections::HashMap<String, Item>) -> Result<()> {
    let mut queued = cx.state(|s| std::mem::take(&mut s.steer)).await?.into_iter();
    let mut handed = Vec::new();
    for next in queued.by_ref() {
        let outcome = match parts(cx, next.input.clone()).await {
            Ok((parts, mentions)) => {
                let mut item = Item::new(next.id.clone(), Role::User, parts);
                item.mentions = mentions;
                let shown = noted(cx.runtime.mention_models().as_deref(), &cx.cwd(), vec![item.clone()]).remove(0).parts;
                match session.steer(&next.id, shown).await {
                    Ok(true) => {
                        built.insert(next.id.clone(), item);
                        handed.push(next);
                        continue;
                    }
                    Ok(false) => Ok(()),
                    Err(error) => Err(error.into()),
                }
            }
            Err(error) => Err(error),
        };
        let mut kept = vec![next];
        kept.extend(queued);
        cx.state(move |s| {
            s.native.extend(handed);
            kept.append(&mut s.steer);
            s.steer = kept;
        })
        .await?;
        return outcome;
    }
    cx.state(move |s| s.native.extend(handed)).await
}
/// Steering the stream did not commit goes back to the boundary queue, first.
async fn requeue_native(cx: &Context) -> Result<()> {
    cx.state(|s| {
        let mut native = std::mem::take(&mut s.native);
        native.append(&mut s.steer);
        s.steer = native;
    })
    .await
}
/// Persist a finished assistant item and its usage.
async fn settle(
    cx: &Context,
    live: &Live,
    item: &Item,
    lookup: &std::collections::HashMap<String, Arc<dyn otto_tools::Tool>>,
    usage: &Usage,
    turn: i64,
    step: i64,
) -> Result<()> {
    let mut persisted = item.clone();
    for part in &mut persisted.parts {
        if let Part::ToolCall { name, input, .. } = part {
            if let Some(tool) = lookup.get(name) {
                *input = otto_tools::policy::redact(input, &tool.spec().sensitive);
            }
            *input = crate::prepared::public(input.take());
        }
    }
    cx.item(persisted, turn, step).await?;
    let cost = live.model.info().pricing.as_ref().map(|p| p.cost(usage));
    // At list prices: the live model's, else the catalog's for what the session runs (as read back later).
    let list = live.model.info().list_pricing.clone().or_else(|| otto_llm::catalog::list_pricing(&live.row.provider, &live.row.model));
    let api_cost = list.map(|p| p.cost(usage));
    cx.emit(
        Event::Usage {
            turn,
            step,
            usage: usage.clone(),
            cost_usd: cost,
            api_cost_usd: api_cost,
            provider: Some(live.row.provider.clone()),
            model: Some(live.row.model.clone()),
            // A provider that reported no usage leaves the last known prompt size.
            context: otto_proto::ContextUse {
                used: Some(usage.total_input())
                    .filter(|n| *n > 0)
                    .unwrap_or_else(|| cx.live().row.meta["context"]["used"].as_u64().unwrap_or_default()),
                window: live.model.info().caps.context_window,
            },
        },
        Projection::Usage(UsageRecord {
            provider: live.row.provider.clone(),
            model: live.row.model.clone(),
            usage: usage.clone(),
            cost_usd: cost.unwrap_or_default(),
        }),
        turn,
        step,
    )
    .await?;
    Ok(())
}
async fn run_inner(cx: Arc<Context>, first: QueuedInput, turn: i64, cancel: &CancellationToken, snapshot: &Arc<Snapshot>) -> Result<()> {
    if cx
        .state(|s| {
            let first = !s.started;
            s.started = true;
            first
        })
        .await?
    {
        let source = if cx.row.last_seq == 0 { "startup" } else { "resume" };
        apply_hook(&cx, "SessionStart", source, serde_json::json!({"source":source}), turn, 0).await?;
    }
    let prompt_id = first.id.clone();
    if !input(&cx, first, turn, 0).await? {
        return Ok(());
    }
    let mut stop_continuations = 0;
    let limit = cx.live().row.meta["max_steps"].as_u64().filter(|n| *n > 0).unwrap_or(DEFAULT_MAX_STEPS) as i64;
    let mut continuations = 0;
    let mut overflow = false;
    'steps: for step in 1..=limit {
        // `session.update` takes effect here: one snapshot per model request.
        let live = cx.live();
        let family = live.family();
        let loaded = crate::tools::loaded(&cx).await?;
        // Sources (MCP) are listed every step, so list changes apply at once
        // and providers always get the complete current tool list.
        let mut tools = cx.runtime.builtins(&family);
        tools.extend(cx.runtime.extra_tools());
        tools.extend(cx.runtime.source_tools(&cx.live().project).await);
        let session_tools = crate::tools::tools(cx.clone(), &tools, &loaded);
        tools.extend(session_tools);
        let terminals = crate::tools::has_terminals(&live, &tools);
        let mut defs = Vec::new();
        let mut lookup = std::collections::HashMap::new();
        let mut asynchronous = Vec::new();
        for tool in tools {
            let spec = tool.spec();
            if !crate::tools::granted(&live, spec) {
                continue;
            }
            let presentation = spec.presentation(&family);
            let name = presentation.map_or_else(|| spec.name.clone(), |p| p.name.clone());
            if !crate::tools::behind_loader(&live, spec) || loaded.contains(&spec.name) {
                let kind =
                    presentation.and_then(|p| p.freeform.clone()).map_or(ToolKind::Function, |format| ToolKind::Custom { format: Some(format) });
                if spec.mode == otto_tools::CallMode::Async && matches!(kind, ToolKind::Function | ToolKind::Custom { .. }) {
                    asynchronous.push(name.clone());
                }
                defs.push(ToolDef {
                    name: name.clone(),
                    description: crate::tools::description(spec, &family, terminals),
                    input_schema: presentation.and_then(|p| p.input_schema.clone()).unwrap_or_else(|| spec.input_schema.clone()),
                    kind,
                    defer_loading: false,
                });
            }
            lookup.insert(name, tool);
        }
        let lookup = Arc::new(lookup);
        let offered: Arc<str> = {
            let mut names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
            names.sort_unstable();
            names.join(", ").into()
        };
        if cancel.is_cancelled() {
            return Ok(());
        }
        crate::subagents::deliver(&cx, turn, step).await?;
        let steer = cx.state(|s| std::mem::take(&mut s.steer)).await?;
        if !steer.is_empty() {
            cx.queue_changed(turn, step).await?;
        }
        for queued in steer {
            input(&cx, queued, turn, step).await?;
        }
        let items = visible(
            noted(
                cx.runtime.mention_models().as_deref(),
                &cx.cwd(),
                crate::compaction::trim(cx.items().await?, live.model.info().caps.context_window, &live.row.provider),
            ),
            live.model.info().caps.vision,
        );
        let items = tokio::task::spawn_blocking(move || fitted(items)).await.map_err(|e| Error::Invalid(e.to_string()))?;
        let compaction = crate::compaction::threshold(&live, &items);
        let mut provider = ProviderOptions::default();
        let caps = &live.model.info().caps;
        if caps.async_tools && !asynchronous.is_empty() {
            provider.openai = Some(otto_llm::openai::Options { async_tools: asynchronous, ..Default::default() });
        }
        let request = Request {
            model: live.row.model.clone(),
            system: live.system.clone(),
            items,
            tools: defs.clone(),
            parallel_tools: Some(caps.parallel_tools),
            reasoning: serde_json::from_value::<Effort>(live.row.meta["effort"].clone()).ok().filter(|_| caps.reasoning).map(Reasoning::Effort),
            provider,
            compaction: compaction.clone(),
            // The user comes back after minutes, and a finished job wakes the session: its cache is kept for an hour.
            // A subagent works without such pauses, where the hour's dearer writes don't pay off.
            cache: otto_llm::CacheOptions { long_ttl: !crate::subagents::subagent(&cx.row), ..Default::default() },
            ..Default::default()
        };
        // Waits to retry the request (inside the provider client) are shown as they start.
        let (retry_tx, mut retry_rx) = tokio::sync::mpsc::unbounded_channel::<RetryNotice>();
        let call = CallCx {
            cancel: cancel.clone(),
            session: Some(cx.row.id.clone()),
            retry: Some(RetryHook::new(move |notice| drop(retry_tx.send(notice.clone())))),
            ..CallCx::default()
        };
        let pending = live.model.stream(request, call);
        tokio::pin!(pending);
        let stream = loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(()),
                Some(notice) = retry_rx.recv() => cx.emit(retrying(&notice), Projection::None, turn, step).await.map(drop)?,
                s = &mut pending => break s,
            }
        };
        let mut stream = match stream {
            Ok(s) => s,
            Err(e) if e.class == ErrorClass::ContextOverflow && !overflow => {
                overflow = true;
                crate::compaction::compact(&cx, cancel, turn, "auto").await?;
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        let mut item = Item::new(crate::id(), Role::Assistant, vec![]);
        item.origin = Some(Origin { provider: live.row.provider.as_str().into(), model: live.row.model.clone(), response_id: None });
        cx.emit(Event::ItemStarted { item_id: item.id.clone(), role: Role::Assistant }, Projection::None, turn, step).await?;
        let mut usage = Usage::default();
        let mut reason = FinishReason::Stop;
        let mut deltas = crate::deltas::Deltas::new(&cx.row.id);
        let mut tick = tokio::time::interval(otto_store::Coalescer::MAX_DELAY);
        // Native steering (§7.2): only models whose live session can take it.
        let session = live.model.session().filter(|_| caps.steering);
        let mut steered = std::collections::HashMap::new();
        // Provider threshold compaction inside this response: the journal seq it summarizes through, once it began.
        let mut compacting: Option<i64> = None;
        loop {
            let event = tokio::select! {
                _=cancel.cancelled()=>{
                    deltas.flush(&cx).await?;
                    if compacting.is_some() {
                        crate::compaction::failed(&cx, &item.id, &Error::Closed, true, turn, step).await;
                    }
                    return Ok(())
                },
                _=tick.tick()=>{deltas.flush(&cx).await?;continue},
                _=cx.steer_wake.notified(),if session.is_some()=>{
                    if let Some(session)=session {hand_off(&cx,session,&mut steered).await?;}
                    continue
                },
                event=stream.next()=>event
            };
            let Some(event) = event else { break };
            let event = match event {
                Ok(event) => event,
                Err(error) => {
                    deltas.flush(&cx).await?;
                    if compacting.take().is_some() {
                        crate::compaction::failed(&cx, &item.id, &error, false, turn, step).await;
                    }
                    if error.class == ErrorClass::ContextOverflow && !overflow {
                        overflow = true;
                        requeue_native(&cx).await?;
                        crate::compaction::compact(&cx, cancel, turn, "auto").await?;
                        continue 'steps;
                    }
                    return Err(error.into());
                }
            };
            match event {
                StreamEvent::Start { response_id, .. } => item.origin.as_mut().unwrap().response_id = response_id,
                StreamEvent::PartDone { part } => {
                    if matches!(part, Part::Compaction { .. }) && compacting.is_none() {
                        deltas.flush(&cx).await?;
                        compacting = Some(threshold_started(&cx, &item.id, turn, step).await?);
                    }
                    item.parts.push(part);
                }
                StreamEvent::CompactionDelta { text } => {
                    if compacting.is_none() {
                        deltas.flush(&cx).await?;
                        compacting = Some(threshold_started(&cx, &item.id, turn, step).await?);
                    }
                    crate::compaction::delta(&cx, &item.id, text);
                }
                StreamEvent::TextDelta { text } => {
                    deltas.push(&cx, Event::TextDelta { item_id: item.id.clone(), text }, turn, step).await?;
                }
                StreamEvent::ReasoningDelta { text, summary } => {
                    deltas.push(&cx, Event::ReasoningDelta { item_id: item.id.clone(), text, summary }, turn, step).await?;
                }
                StreamEvent::ToolInputStart { call_id, name } => {
                    cx.emit(Event::ToolInputStart { call_id, name }, Projection::None, turn, step).await?;
                }
                StreamEvent::ToolInputDelta { call_id, delta } => {
                    cx.emit(Event::ToolInputDelta { call_id, delta }, Projection::None, turn, step).await?;
                }
                StreamEvent::Usage(u) => usage = u,
                StreamEvent::PlanUsage(plan) => cx.runtime.record_plan(live.row.provider.as_str(), plan),
                // The provider applied steering input mid-response and goes on
                // in a new response: close this item, then the user input.
                StreamEvent::Steered { ids } => {
                    deltas.flush(&cx).await?;
                    if let Some(through) = compacting.take() {
                        threshold_done(&cx, &item, through, turn, step).await?;
                    }
                    settle(&cx, &live, &item, &lookup, &usage, turn, step).await?;
                    for id in &ids {
                        if let Some(user) = steered.remove(id) {
                            cx.item(user, turn, step).await?;
                        }
                    }
                    cx.state(move |s| s.native.retain(|q| !ids.contains(&q.id))).await?;
                    cx.queue_changed(turn, step).await?;
                    item = Item::new(crate::id(), Role::Assistant, vec![]);
                    item.origin = Some(Origin { provider: live.row.provider.as_str().into(), model: live.row.model.clone(), response_id: None });
                    cx.emit(Event::ItemStarted { item_id: item.id.clone(), role: Role::Assistant }, Projection::None, turn, step).await?;
                    usage = Usage::default();
                    reason = FinishReason::Stop;
                }
                StreamEvent::Finish { reason: r, response_id } => {
                    reason = r;
                    if response_id.is_some() {
                        item.origin.as_mut().unwrap().response_id = response_id;
                    }
                }
                _ => {}
            }
        }
        deltas.flush(&cx).await?;
        drop(stream);
        // Limits a provider reports out of band (Kimi's polled usage), off the turn's path.
        let (model, runtime, provider) = (live.model.clone(), cx.runtime.clone(), live.row.provider.as_str().to_owned());
        tokio::spawn(async move {
            if let Some(plan) = model.plan_usage().await {
                runtime.record_plan(&provider, plan);
            }
        });
        requeue_native(&cx).await?;
        // The checkpoint is in this item: `compaction` first, so the step's usage (the prompt after it) stands.
        if let Some(through) = compacting {
            threshold_done(&cx, &item, through, turn, step).await?;
        }
        settle(&cx, &live, &item, &lookup, &usage, turn, step).await?;
        rejection(&live, &reason, "this request")?;
        if reason == FinishReason::Stop && item.parts.is_empty() {
            return Err(Error::Invalid(format!("{} stopped without returning a response.", model_name(&live))));
        }
        let calls = item.tool_calls().map(|(id, name, value)| (id.to_owned(), name.to_owned(), value.clone())).collect::<Vec<_>>();
        if calls.is_empty() {
            if reason == FinishReason::Other("compaction".into()) && item.parts.iter().any(|p| matches!(p, Part::Compaction { .. })) {
                // Threshold compaction paused after its checkpoint, which drops
                // everything before it (this turn's prompt too): the prompt
                // follows the checkpoint verbatim, then the turn carries on.
                let prompt = cx.items().await?.into_iter().find(|i| i.id == prompt_id && i.role == Role::User);
                if let Some(prompt) = prompt {
                    cx.item(Item::new(crate::id(), Role::User, prompt.parts), turn, step).await?;
                }
                continue;
            }
            if reason == FinishReason::PauseTurn {
                continue;
            }
            if reason == FinishReason::MaxTokens && continuations < 3 {
                continuations += 1;
                cx.item(Item::user_text(crate::id(), "Continue from where you stopped."), turn, step).await?;
                continue;
            }
            if cx.state(|s| !s.steer.is_empty()).await? {
                continue;
            }
            // Stop / SubagentStop hooks may keep the turn going (bounded).
            let event = if crate::subagents::subagent(&cx.row) { "SubagentStop" } else { "Stop" };
            let hook = apply_hook(&cx, event, "", serde_json::json!({"stop_hook_active":stop_continuations > 0}), turn, step).await?;
            if let (Some(reason), None, true) = (hook.deny, hook.stop, stop_continuations < 3) {
                stop_continuations += 1;
                cx.item(Item::user_text(crate::id(), format!("{event} hook: {reason}")), turn, step).await?;
                continue;
            }
            return Ok(());
        }
        let exclusive = calls.iter().any(|(_, name, _)| lookup.get(name).is_some_and(|t| t.spec().exclusive));
        let mut jobs = Vec::new();
        let result_id = crate::id();
        // Calls run side by side but journal `tool.call` in the order the
        // model made them: each waits for the one before it to have.
        let mut before: Option<tokio::sync::oneshot::Receiver<()>> = None;
        for (call_id, name, value) in calls {
            let (called, next) = tokio::sync::oneshot::channel();
            let order = Order { before: before.replace(next), called };
            jobs.push(execute(
                cx.clone(),
                lookup.clone(),
                offered.clone(),
                call_id,
                name,
                value,
                turn,
                step,
                cancel.clone(),
                result_id.clone(),
                order,
                snapshot.clone(),
            ));
        }
        let outputs = if exclusive {
            let mut outputs = Vec::new();
            for job in jobs {
                outputs.push(job.await?)
            }
            outputs
        } else {
            futures::future::try_join_all(jobs).await?
        };
        cx.item(Item::new(result_id, Role::Tool, outputs), turn, step).await?;
        for text in cx.state(|s| std::mem::take(&mut s.after_tools)).await? {
            cx.item(Item::new(crate::id(), Role::System, vec![Part::System { text }]), turn, step).await?;
        }
        if let Some(reason) = cx.state(|s| s.halt.take()).await? {
            cx.emit(
                Event::Error { class: "hook".into(), message: format!("Stopped by a hook: {reason}"), retryable: false },
                Projection::None,
                turn,
                step,
            )
            .await?;
            return Ok(());
        }
        // With provider threshold compaction the provider compacts first.
        let window = caps.context_window;
        if compaction.is_none() && window > 0 && usage.total_input() > window * 85 / 100 {
            crate::compaction::compact(&cx, cancel, turn, "auto").await?;
        }
    }
    Err(Error::Invalid(format!("maximum steps per turn reached ({limit})")))
}
/// Model requests one turn may make when the session sets no `max_steps`.
pub(crate) const DEFAULT_MAX_STEPS: u64 = 999;
/// The provider began compacting inside a step's response (threshold compaction): `compaction.started` under the
/// item's id, which will hold the checkpoint. Returns the seq it summarizes through.
async fn threshold_started(cx: &Context, id: &str, turn: i64, step: i64) -> Result<i64> {
    let through = crate::compaction::last_seq(cx).await?;
    cx.emit(Event::CompactionStarted { id: id.into(), trigger: "auto".into() }, Projection::None, turn, step).await?;
    Ok(through)
}
/// The response that compacted ended: `compaction` with its checkpoint (`item` holds it), or `compaction.failed`.
async fn threshold_done(cx: &Context, item: &Item, through: i64, turn: i64, step: i64) -> Result<()> {
    match item.parts.iter().find_map(|p| if let Part::Compaction { summary, .. } = p { Some(summary.clone()) } else { None }) {
        Some(summary) => {
            let event = Event::Compaction { through_seq: through, summary: summary.filter(|s| !s.is_empty()), id: Some(item.id.clone()) };
            cx.emit(event, Projection::None, turn, step).await?;
        }
        None => crate::compaction::failed(cx, &item.id, &"the provider returned no compaction", false, turn, step).await,
    }
    Ok(())
}
pub(crate) async fn apply_hook(
    cx: &Context,
    event: &str,
    tool: &str,
    input: serde_json::Value,
    turn: i64,
    step: i64,
) -> Result<crate::hooks::Outcome> {
    let outcome = crate::hooks::run(cx, event, tool, input).await?;
    for text in &outcome.context {
        cx.item(Item::new(crate::id(), Role::System, vec![Part::System { text: text.clone() }]), turn, step).await?;
    }
    for message in &outcome.notices {
        cx.emit(Event::Error { class: "hook".into(), message: message.clone(), retryable: false }, Projection::None, turn, step).await?;
    }
    Ok(outcome)
}
/// Hooks run while tools execute: their context waits until the tool result
/// item is committed, so call/result pairs stay adjacent.
async fn tool_hook(cx: &Context, event: &str, tool: &str, fields: serde_json::Value, turn: i64, step: i64) -> Result<crate::hooks::Outcome> {
    let mut outcome = crate::hooks::run(cx, event, tool, fields).await?;
    for message in &outcome.notices {
        cx.emit(Event::Error { class: "hook".into(), message: message.clone(), retryable: false }, Projection::None, turn, step).await?;
    }
    let context = std::mem::take(&mut outcome.context);
    cx.state(move |s| s.after_tools.extend(context)).await?;
    Ok(outcome)
}
/// Where a call's `tool.call` falls among the step's calls: after `before`
/// resolves (sent, or dropped by a call that failed first), then `called`.
struct Order {
    before: Option<tokio::sync::oneshot::Receiver<()>>,
    called: tokio::sync::oneshot::Sender<()>,
}
#[allow(clippy::too_many_arguments)]
async fn execute(
    cx: Arc<Context>,
    lookup: Arc<std::collections::HashMap<String, Arc<dyn otto_tools::Tool>>>,
    offered: Arc<str>,
    call_id: String,
    name: String,
    value: serde_json::Value,
    turn: i64,
    step: i64,
    cancel: CancellationToken,
    result_id: String,
    order: Order,
    snapshot: Arc<Snapshot>,
) -> Result<Part> {
    let original = crate::prepared::public(value);
    let bridge = Arc::new(Bridge { cx: cx.clone(), cancel: cancel.clone(), turn, step });
    let mut tcx = ToolCx::new(&call_id, cx.cwd());
    tcx.cancel = cancel.clone();
    tcx.project_root = cx.root();
    tcx.approver = Some(bridge.clone());
    // MCP tools ask the user through it (elicitation).
    tcx.services = Some({
        let (bridge, call_id) = (bridge.clone(), call_id.clone());
        Arc::new(otto_proto::Elicitor::new(move |elicitation| {
            let (bridge, call_id) = (bridge.clone(), call_id.clone());
            async move { bridge.elicit(&call_id, elicitation).await }
        }))
    });
    tcx.spill_dir = Some(cx.runtime.0.config.state_dir.join("outputs").join(&cx.row.id));
    tcx.attachments = Some(cx.runtime.attachments_root());
    tcx.vision = cx.live().model.info().caps.vision;
    tcx.sessions = crate::mailbox::lineage(&cx.runtime, &cx.row.id).await?;
    tcx.mailbox = Some(Arc::new(crate::mailbox::Mailbox { runtime: cx.runtime.clone(), session: cx.row.id.clone() }));
    tcx.undo = Some(Arc::new(crate::undo::Undo(cx.runtime.clone())));
    tcx.jobs = Some(cx.runtime.jobs());
    let tool = lookup.get(&name).cloned();
    let mut effective = original.clone();
    let mut prepared = None;
    let decision = if let Some(tool) = &tool {
        match crate::prepared::prepare(&cx, tool.clone(), original.clone(), tcx.clone()).await {
            Err(error) => Decision::Deny { reason: error.to_string() },
            Ok(initial) => match tool_hook(
                &cx,
                "PreToolUse",
                &name,
                serde_json::json!({"tool_name":name,"tool_input":crate::prepared::public(initial.input.clone())}),
                turn,
                step,
            )
            .await
            {
                Err(error) => Decision::Deny { reason: error.to_string() },
                Ok(hooks) => {
                    let next = if let Some(updated) = hooks.input {
                        effective = crate::prepared::public(updated);
                        crate::prepared::prepare(&cx, tool.clone(), effective.clone(), tcx.clone()).await
                    } else {
                        Ok(initial)
                    };
                    match next {
                        Err(error) => Decision::Deny { reason: error.to_string() },
                        Ok(p) => {
                            if let Some(reason) = hooks.stop.clone() {
                                cx.state(move |s| s.halt = Some(reason)).await?;
                            }
                            let decision = match (hooks.deny.or(hooks.stop), &p.decision) {
                                (Some(reason), _) => Decision::Deny { reason },
                                (None, Decision::Allow) if hooks.ask => Decision::Ask { summary: format!("A hook asks to confirm {name}") },
                                (None, decision) => decision.clone(),
                            };
                            prepared = Some(p);
                            decision
                        }
                    }
                }
            },
        }
    } else if cx.live().row.meta["grant"].is_array() {
        Decision::Deny { reason: format!("{name} is not among the tools this sub-agent was given. Available tools: {offered}") }
    } else {
        Decision::Deny { reason: format!("unknown tool: {name}. Available tools: {offered}") }
    };
    let redacted = crate::prepared::card(tool.as_ref(), &original, &effective, prepared.as_ref());
    if let Some(before) = order.before {
        let _ = before.await;
    }
    cx.emit(
        Event::ToolCall { call_id: call_id.clone(), name: name.clone(), input: redacted.clone() },
        Projection::ToolIntent { call_id: call_id.clone(), name: name.clone(), input: redacted.clone() },
        turn,
        step,
    )
    .await?;
    let _ = order.called.send(());
    let denied = match decision {
        Decision::Allow => None,
        Decision::Deny { reason } => Some(reason),
        Decision::Ask { summary } => match bridge.gate(&call_id, &name, &summary, redacted.clone()).await? {
            ApprovalDecision::Deny => Some("user denied the tool".into()),
            ApprovalDecision::Allow => None,
            ApprovalDecision::AlwaysAllow => {
                let name = name.clone();
                let path = cx.root().join(".otto/rules.json");
                cx.state(move |s| {
                    s.policy.rules.insert(0, Rule { tool: name, pattern: None, decision: RuleDecision::Allow });
                    s.policy.save(&path)
                })
                .await?
                .map_err(|e| Error::Invalid(e.to_string()))?;
                None
            }
        },
    };
    let output = if let Some(reason) = denied {
        ToolOutput::error(reason)
    } else if let Some(tool) = tool {
        let (progress_tx, mut progress_rx) = tokio::sync::mpsc::unbounded_channel();
        tcx.progress = Some(progress_tx);
        let value = prepared.ok_or_else(|| Error::Invalid("missing prepared tool input".into()))?.input;
        snapshot.before(tool.spec()).await;
        let value = with_snapshots(&cx, &name, value, turn).await;
        let execution = tool.call(value, tcx.clone());
        tokio::pin!(execution);
        loop {
            tokio::select! {
                _=cancel.cancelled()=>break ToolOutput::error("cancelled; outcome may be unknown"),
                result=&mut execution=>break result.unwrap_or_else(|e|ToolOutput::error(e.to_string())),
                Some(progress)=progress_rx.recv()=>{
                    cx.emit(Event::ToolProgress { call_id:call_id.clone(), message:progress.message, output:progress.output.map(serde_json::Value::String) }, Projection::None, turn, step).await?;
                }
            }
        }
    } else {
        ToolOutput::error("unknown tool")
    };
    let mut limited = otto_tools::output::limit(output.joined_text(), &tcx).map_err(|e| Error::Invalid(e.to_string()))?;
    limited.is_error = output.is_error;
    limited.metadata = output.metadata;
    let mut content = vec![ResultPart::text(limited.joined_text())];
    for part in output.content {
        match part {
            otto_tools::OutputPart::Image { mime, data_base64 } => {
                // Within every provider's limits, as stored too (an oversized one fails each later request).
                let fitted = {
                    let data = data_base64.clone();
                    tokio::task::spawn_blocking(move || otto_tools::images::fit_base64(&data)).await.ok().flatten()
                };
                let (mime, data_base64) = fitted.map_or((mime, data_base64), |(m, d)| (m.to_owned(), d));
                content.push(ResultPart::Image(Media { mime: mime.clone(), source: MediaSource::Base64 { data: data_base64.clone() }, name: None }));
                limited.content.push(otto_tools::OutputPart::Image { mime, data_base64 });
            }
            otto_tools::OutputPart::Document { mime, data_base64, name } => {
                let media = Media { mime: mime.clone(), source: MediaSource::Base64 { data: data_base64.clone() }, name: name.clone() };
                let live = cx.live();
                if live.model.info().caps.pdf {
                    content.push(ResultPart::Document(media));
                    limited.content.push(otto_tools::OutputPart::Document { mime, data_base64, name });
                } else {
                    content.push(ResultPart::text(media.unsupported(&format!("{}/{}", live.row.provider, live.row.model))));
                }
            }
            otto_tools::OutputPart::File { path } => {
                content.push(ResultPart::text(format!("Output file: {}", path.display())));
                limited.content.push(otto_tools::OutputPart::File { path });
            }
            _ => {}
        }
    }
    let serialized = serde_json::to_value(&limited)?;
    let hook =
        tool_hook(&cx, "PostToolUse", &name, serde_json::json!({"tool_name":name,"tool_input":effective,"tool_response":serialized}), turn, step)
            .await?;
    let blocked = hook.deny.map(|reason| format!("PostToolUse hook on {name} ({call_id}): {reason}"));
    cx.state(move |s| {
        s.after_tools.extend(blocked);
        if hook.stop.is_some() {
            s.halt = hook.stop;
        }
    })
    .await?;
    cx.emit(
        Event::ToolResult { call_id: call_id.clone(), is_error: output.is_error, output: serialized.clone(), item_id: result_id },
        Projection::ToolOutcome {
            call_id: call_id.clone(),
            status: if output.is_error { ToolStatus::Error } else { ToolStatus::Done },
            output: serialized,
        },
        turn,
        step,
    )
    .await?;
    Ok(Part::ToolResult { call_id, content, is_error: output.is_error })
}

#[cfg(test)]
mod fit_tests {
    use super::*;
    use base64::Engine as _;

    fn png(w: u32, h: u32) -> String {
        let mut out = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(w, h).write_to(&mut out, image::ImageFormat::Png).unwrap();
        base64::engine::general_purpose::STANDARD.encode(out.into_inner())
    }

    fn edge(m: &Media) -> u32 {
        let MediaSource::Base64 { data } = &m.source else { panic!() };
        let img = image::load_from_memory(&base64::engine::general_purpose::STANDARD.decode(data).unwrap()).unwrap();
        img.width().max(img.height())
    }

    /// A session holding a too-big screenshot from before tools were bounded works again: it's sent fitted.
    #[test]
    fn a_sessions_oversized_images_are_sent_fitted() {
        let image = |data: String| Media { mime: "image/png".into(), source: MediaSource::Base64 { data }, name: None };
        let items = vec![
            Item::new("u", otto_llm::Role::User, vec![Part::Image(image(png(3024, 1964))), Part::Image(image(png(800, 600)))]),
            Item::new(
                "t",
                otto_llm::Role::Tool,
                vec![Part::ToolResult { call_id: "c".into(), content: vec![ResultPart::Image(image(png(4000, 2500)))], is_error: false }],
            ),
        ];
        let small = png(800, 600);
        let out = fitted(items);
        let Part::Image(big) = &out[0].parts[0] else { panic!() };
        let Part::Image(kept) = &out[0].parts[1] else { panic!() };
        assert_eq!(edge(big), otto_tools::images::MAX_EDGE);
        assert_eq!(kept.source, MediaSource::Base64 { data: small }, "one within the limit is untouched");
        let Part::ToolResult { content, .. } = &out[1].parts[0] else { panic!() };
        let ResultPart::Image(shot) = &content[0] else { panic!() };
        assert_eq!(edge(shot), otto_tools::images::MAX_EDGE);
    }
}
