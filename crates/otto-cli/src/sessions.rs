use anyhow::{Result, bail};
use clap::{Args, Subcommand};
use otto_client::{Connection, SessionCreateOptions, SessionFollower, SessionMirror};
use otto_llm::Role;
use otto_proto::{
    ApprovalDecision, Delivery, InputPart, Method, Part, QuestionAction, QuestionForm, SessionInfo, SessionStopped, SessionWork, TurnStatus,
};
use std::{
    collections::{HashMap, HashSet},
    io::{self, IsTerminal, Write},
    time::{Duration, Instant},
};

#[derive(Args)]
pub struct RunArgs {
    #[arg(long, conflicts_with_all = ["session", "resume"])]
    pub model: Option<String>,
    #[arg(long, conflicts_with_all = ["session", "resume"])]
    pub agent: Option<String>,
    #[arg(long, conflicts_with = "resume")]
    pub session: Option<String>,
    #[arg(long = "continue")]
    pub resume: bool,
    /// Approval handling: auto (default), ask (on effects), or ask-all.
    #[arg(long, default_value = "auto", value_parser = ["auto", "ask", "ask-all"])]
    pub approve: String,
    #[arg(long)]
    pub json: bool,
    #[arg(long)]
    pub show_reasoning: bool,
    /// Without a terminal, the model's questions: `wait` for `answer`, or `decline` them
    /// (the default).
    #[arg(long, default_value = "decline", value_parser = ["wait", "decline"])]
    pub questions: String,
    /// How long to wait for background commands and sub-agents after the last turn ended (`90s`, `30m`, `1h30m`);
    /// what still runs then is stopped. Services (dev servers) are never waited for.
    #[arg(long, default_value = "30m", value_parser = duration)]
    pub background_wait: Duration,
    #[arg(allow_hyphen_values = true)]
    pub prompt: Vec<String>,
}
/// `90s`, `30m`, `1h30m`.
fn duration(text: &str) -> std::result::Result<Duration, String> {
    let invalid = || format!("{text:?} is not a duration such as 90s, 30m or 1h30m");
    let (mut total, mut rest) = (0u64, text.trim());
    if rest.is_empty() {
        return Err(invalid());
    }
    while !rest.is_empty() {
        let at = rest.find(|c: char| !c.is_ascii_digit()).ok_or_else(invalid)?;
        let number: u64 = rest[..at].parse().map_err(|_| invalid())?;
        let unit = match rest.as_bytes()[at] {
            b's' => 1,
            b'm' => 60,
            b'h' => 3600,
            _ => return Err(invalid()),
        };
        total = number.checked_mul(unit).and_then(|n| total.checked_add(n)).ok_or_else(invalid)?;
        rest = &rest[at + 1..];
    }
    Ok(Duration::from_secs(total))
}
#[derive(Args)]
pub struct AnswerArgs {
    pub session: String,
    /// The question's id; not needed when only one is pending.
    #[arg(long)]
    pub question: Option<String>,
    /// Decline the question instead of answering it.
    #[arg(long, conflicts_with_all = ["content", "text"])]
    pub decline: bool,
    /// An MCP server's form: its fields as a JSON object.
    #[arg(long, conflicts_with = "text")]
    pub content: Option<String>,
    #[arg(allow_hyphen_values = true)]
    pub text: Vec<String>,
}
#[derive(Args)]
pub struct AttachArgs {
    pub session: String,
    #[arg(long)]
    pub interactive: bool,
    #[arg(long)]
    pub json: bool,
    #[arg(long)]
    pub show_reasoning: bool,
    /// Print the current snapshot and exit instead of watching.
    #[arg(long)]
    pub once: bool,
}
#[derive(Subcommand)]
pub enum SessionCommand {
    /// Set the approval mode: auto (default), ask or ask-all.
    Mode {
        id: String,
        #[arg(value_parser=["auto","ask","ask-all"])]
        mode: String,
    },
    /// Rename a session.
    Rename { id: String, title: String },
    /// Change the model (`provider/model` or a model of the current provider), agent, reasoning effort or folder.
    Update {
        id: String,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        agent: Option<String>,
        /// `default`: back to the agent's effort, else the model's.
        #[arg(long, value_parser = ["default", "none", "minimal", "low", "medium", "high", "xhigh", "max"])]
        effort: Option<String>,
        /// Move the idle session to this folder's project for its next turn.
        #[arg(long)]
        folder: Option<std::path::PathBuf>,
    },
    /// Archive a session and remove its spilled tool output.
    Archive { id: String },
    /// Fork a session, optionally at an event seq.
    Fork {
        id: String,
        #[arg(long)]
        at_seq: Option<i64>,
    },
    /// Write a session (transcript, settings, attachments) to a new file, to import on another machine.
    Export { id: String, file: std::path::PathBuf },
    /// Continue an exported session here, in the current project or --folder's.
    Import {
        file: std::path::PathBuf,
        #[arg(long)]
        folder: Option<std::path::PathBuf>,
    },
}
fn approval_mode(value: &str) -> otto_proto::ApprovalMode {
    match value {
        "ask" => otto_proto::ApprovalMode::AskOnEffects,
        "ask-all" => otto_proto::ApprovalMode::AskAll,
        _ => otto_proto::ApprovalMode::Auto,
    }
}
async fn project(connection: &Connection) -> Result<otto_proto::ProjectInfo> {
    project_of(connection, &std::env::current_dir()?).await
}
async fn project_of(connection: &Connection, folder: &std::path::Path) -> Result<otto_proto::ProjectInfo> {
    let cwd = folder.to_string_lossy().into_owned();
    Ok(connection.call_typed(Method::ProjectOpen { root: String::new(), cwd: Some(cwd) }).await?)
}
pub async fn list(all: bool) -> Result<()> {
    let c = crate::daemon::connect().await?;
    let project_id = if all { None } else { Some(project(&c).await?.id) };
    println!("ID\tSTATUS\tMODE\tAGENT\tMODEL\tTITLE");
    for s in c.session_list(project_id, all).await? {
        println!("{}\t{:?}\t{:?}\t{}\t{}/{}\t{}", s.id, s.status, s.approval_mode, s.agent, s.provider, s.model, s.title);
    }
    Ok(())
}
pub async fn mutate(command: SessionCommand) -> Result<()> {
    let method = match command {
        SessionCommand::Mode { id, mode } => Method::SessionSetMode { session_id: id, approval_mode: approval_mode(&mode) },
        SessionCommand::Rename { id, title } => Method::SessionRename { session_id: id, title },
        SessionCommand::Update { id, model, agent, effort, folder } => {
            let (provider, model) = match model.as_deref().map(|m| m.split_once('/')) {
                Some(Some((p, m))) => (Some(p.to_owned()), Some(m.to_owned())),
                Some(None) => (None, model),
                None => (None, None),
            };
            let reset_effort = effort.as_deref() == Some("default");
            let effort = effort.filter(|_| !reset_effort).map(|e| serde_json::from_value(serde_json::Value::String(e))).transpose()?;
            let folder = folder.map(|f| std::path::absolute(f).map(|f| f.to_string_lossy().into_owned())).transpose()?;
            Method::SessionUpdate { session_id: id, provider, model, agent, effort, reset_effort, folder }
        }
        SessionCommand::Archive { id } => Method::SessionArchive { session_id: id },
        SessionCommand::Fork { id, at_seq } => Method::SessionFork { session_id: id, at_seq },
        SessionCommand::Export { id, file } => {
            Method::SessionExport { session_id: id, path: std::path::absolute(file)?.to_string_lossy().into_owned() }
        }
        SessionCommand::Import { file, folder } => {
            let folder = folder.map_or_else(std::env::current_dir, std::path::absolute)?;
            if !folder.is_dir() {
                bail!("{} is not a folder", folder.display());
            }
            let c = crate::daemon::connect().await?;
            let path = std::path::absolute(file)?.to_string_lossy().into_owned();
            Method::SessionImport { path, project_id: project_of(&c, &folder).await?.id }
        }
    };
    println!("{}", crate::daemon::connect().await?.call(method).await?);
    Ok(())
}
pub async fn cancel(id: &str, turn_only: bool) -> Result<()> {
    let c = crate::daemon::connect().await?;
    if turn_only {
        c.cancel(id).await?;
    } else {
        print_stopped("Stopped:", &c.stop_session(id).await?);
    }
    Ok(())
}
fn print_stopped(title: &str, stopped: &SessionStopped) {
    if stopped.jobs.is_empty() && stopped.subagents.is_empty() {
        return;
    }
    eprintln!("\n{title}");
    for child in &stopped.subagents {
        eprintln!("  sub-agent {}  {}", child.id, child.title);
    }
    for job in &stopped.jobs {
        eprintln!("  {}  {}", job.job_id, job.command);
    }
}
pub async fn answer(args: AnswerArgs) -> Result<()> {
    let c = crate::daemon::connect().await?;
    let pending = c.session_view(&args.session).await?.pending_questions;
    let question = match &args.question {
        Some(id) => pending.iter().find(|q| q.question_id == *id).ok_or_else(|| anyhow::anyhow!("no pending question {id}"))?,
        None => match pending.as_slice() {
            [] => bail!("no pending question"),
            [question] => question,
            many => {
                let list = many.iter().map(|q| format!("  {}  {}", q.question_id, q.question)).collect::<Vec<_>>().join("\n");
                bail!("several questions are pending; pass --question ID:\n{list}");
            }
        },
    };
    let text = args.text.join(" ");
    let content = args.content.as_deref().map(serde_json::from_str).transpose()?;
    let action = if args.decline { QuestionAction::Decline } else { QuestionAction::Accept };
    if !args.decline {
        match &question.form {
            Some(form) if content.is_none() && !form.fields.is_empty() => bail!("this question is a form; pass --content JSON or --decline"),
            None if text.trim().is_empty() => bail!("provide an answer or --decline"),
            _ => {}
        }
    }
    c.question_reply(&args.session, &question.question_id, action, text, content).await?;
    Ok(())
}
/// Ctrl-C, or SIGTERM from whoever started this process. From `new` on, neither ends it by itself.
struct Stop {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
}
impl Stop {
    fn new() -> io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self { interrupt: signal(SignalKind::interrupt())?, terminate: signal(SignalKind::terminate())? })
    }
    async fn requested(&mut self) {
        tokio::select! { _ = self.interrupt.recv() => {}, _ = self.terminate.recv() => {} }
    }
}
/// What a finished turn of `run` still waits for.
struct Background {
    limit: Duration,
    /// How often the session had been stopped when the run began: once more ends it.
    stops: u64,
    /// Sub-agents' open questions, since when.
    asked: HashMap<String, Instant>,
    /// The last turn that ended, and when.
    ended: Option<(i64, Instant)>,
}
impl Background {
    /// How long the main agent, idle again, leaves a sub-agent's question before the run answers it.
    const ASKED: Duration = Duration::from_secs(2);

    /// What is left of the limit, counted from the end of `turn`.
    fn left(&mut self, turn: i64) -> Duration {
        let ended = match self.ended {
            Some((last, at)) if last == turn => at,
            _ => self.ended.insert((turn, Instant::now())).1,
        };
        self.limit.saturating_sub(ended.elapsed())
    }
}
/// Decide `approval` of session `id`: by `--approve auto`, on the terminal, or denied without one.
async fn decide(c: &Connection, id: &str, approval: &otto_proto::PendingApproval, approve: &str) -> Result<()> {
    let (decision, note) = if approve == "auto" {
        (ApprovalDecision::Allow, None)
    } else if io::stdin().is_terminal() {
        approval_reply(&crate::prompt(&format!("{} [y/n/a=always; optional ': note']", approval.summary), false).await?)
    } else {
        eprintln!("Denied {}: approval requires a TTY; use --approve auto to allow", approval.tool);
        (ApprovalDecision::Deny, None)
    };
    c.approval_answer(id, &approval.approval_id, decision, note).await?;
    Ok(())
}
/// Answer `question` of session `id` on the terminal; without one, leave it open for `answer` (`wait`) or decline it.
async fn reply(c: &Connection, id: &str, question: &otto_proto::PendingQuestion, wait: bool) -> Result<()> {
    if wait && !io::stdin().is_terminal() {
        eprintln!("Waiting for an answer: {}\nAnswer with `otto-silo answer {id} --question {} TEXT`", question.question, question.question_id);
        return Ok(());
    }
    if let Some(form) = &question.form {
        let server = question.server.as_deref().unwrap_or("An MCP server");
        let (action, content) = if io::stdin().is_terminal() {
            fill_form(server, &question.question, form).await?
        } else {
            eprintln!("Declined {server}'s question (answering needs a TTY): {}", question.question);
            (QuestionAction::Decline, None)
        };
        c.question_reply(id, &question.question_id, action, String::new(), content).await?;
        return Ok(());
    }
    let answer = if io::stdin().is_terminal() {
        crate::prompt(&format!("{} {}", question.question, question.options.join(" / ")), false).await?
    } else {
        eprintln!("Cannot answer question without a TTY: {}", question.question);
        "No interactive user is available.".into()
    };
    c.question_answer(id, &question.question_id, answer).await?;
    Ok(())
}
/// Answer what sub-agents wait for once the main agent is idle, as the run answers its own: approvals only a user
/// can give, and questions the main agent was told of and left open.
async fn unblock(
    c: &Connection,
    work: &SessionWork,
    background: &mut Background,
    answered: &mut HashSet<String>,
    approve: &str,
    wait: bool,
) -> Result<()> {
    if work.busy {
        return Ok(());
    }
    for child in work.subagents.iter().filter(|s| s.status == otto_proto::SessionStatus::WaitingApproval) {
        let view = c.session_view(&child.id).await?;
        for approval in &view.pending_approvals {
            if answered.insert(approval.approval_id.clone())
                && let Err(error) = decide(c, &child.id, approval, approve).await
            {
                eprintln!("Sub-agent {}: {error}", child.id);
            }
        }
        for question in &view.pending_questions {
            let since = background.asked.entry(question.question_id.clone()).or_insert_with(Instant::now);
            if since.elapsed() >= Background::ASKED
                && answered.insert(question.question_id.clone())
                && let Err(error) = reply(c, &child.id, question, wait).await
            {
                eprintln!("Sub-agent {}: {error}", child.id);
            }
        }
    }
    Ok(())
}
pub async fn hand_back(id: &str) -> Result<()> {
    crate::daemon::connect().await?.hand_back(id).await?;
    Ok(())
}

pub async fn run(args: RunArgs) -> Result<()> {
    let c = crate::daemon::connect().await?;
    let mut text = args.prompt.join(" ");
    if text == "-" {
        text = crate::stdin_text().await?;
    } else if !io::stdin().is_terminal() {
        let input = crate::stdin_text().await?;
        if !input.is_empty() {
            text.push('\n');
            text.push_str(&input);
        }
    }
    if text.trim().is_empty() {
        bail!("provide a prompt or pipe text on stdin");
    }
    let project = project(&c).await?;
    let mode = approval_mode(&args.approve);
    let existing = args.session.is_some() || args.resume;
    let mut session = if let Some(id) = args.session {
        c.session_view(&id).await?.info
    } else if args.resume {
        c.session_list(Some(project.id.clone()), false)
            .await?
            .into_iter()
            .max_by_key(|s| s.updated_at)
            .ok_or_else(|| anyhow::anyhow!("no session to continue"))?
    } else {
        let (provider, model) = args
            .model
            .as_deref()
            .map(|s| s.split_once('/').ok_or_else(|| anyhow::anyhow!("--model must be provider/model")))
            .transpose()?
            .map_or((None, None), |(p, m)| (Some(p.into()), Some(m.into())));
        c.session_create(SessionCreateOptions {
            project_id: Some(project.id),
            provider,
            model,
            agent: args.agent,
            approval_mode: Some(mode),
            title: Some(text.chars().take(80).collect()),
            ..Default::default()
        })
        .await?
    };
    if existing {
        c.call(Method::SessionSetMode { session_id: session.id.clone(), approval_mode: mode }).await?;
        session = c.session_view(&session.id).await?.info;
    }
    eprintln!("Session: {} (mode: {:?})", session.id, session.approval_mode);
    let follower = SessionFollower::new(c.clone(), &session.id).await?;
    let baseline = follower.current().mirror.last_seq;
    let events = c.events();
    let mut renderer = Renderer::default();
    renderer.seed(&follower.current().mirror);
    let stops = c.session_work(&session.id).await?.stops;
    let background = Background { limit: args.background_wait, stops, asked: HashMap::new(), ended: None };
    // Before the prompt: a stop from here on cancels the turn it starts.
    let mut stop = Stop::new()?;
    c.prompt(&session.id, vec![InputPart::Text { text }], Delivery::Queue).await?;
    let wait = args.questions == "wait";
    let watch = watch(
        &c,
        &session,
        follower,
        events,
        renderer,
        Watch {
            json: args.json,
            reasoning: args.show_reasoning,
            interactive: true,
            approve: args.approve,
            wait,
            stop_after: Some((baseline, background)),
            once: false,
        },
    );
    tokio::select! {
        result = watch => result,
        () = stop.requested() => {
            let _ = tokio::time::timeout(Duration::from_secs(12), c.stop_session(&session.id)).await;
            Err(otto_llm::LlmError::new(otto_llm::ErrorClass::Cancelled, "interrupted").into())
        }
    }
}
pub async fn attach(args: AttachArgs) -> Result<()> {
    let c = crate::daemon::connect().await?;
    let events = c.events();
    let follower = SessionFollower::new(c.clone(), &args.session).await?;
    let session = follower.current().mirror.info;
    let mut stop = Stop::new()?;
    tokio::select! {
        result = watch(&c, &session, follower, events, Renderer::default(), Watch { json: args.json, reasoning: args.show_reasoning, interactive: args.interactive, approve: "ask".into(), wait: false, stop_after: None, once: args.once }) => result,
        () = stop.requested() => {
            if args.interactive { let _ = c.cancel(&session.id).await; }
            Err(otto_llm::LlmError::new(otto_llm::ErrorClass::Cancelled, "interrupted").into())
        }
    }
}
struct Watch {
    json: bool,
    reasoning: bool,
    interactive: bool,
    approve: String,
    /// Without a terminal, leave questions open for `answer`.
    wait: bool,
    /// End with the first turn after this seq, and what it leaves in the background.
    stop_after: Option<(i64, Background)>,
    once: bool,
}
async fn watch(
    c: &Connection,
    session: &SessionInfo,
    follower: SessionFollower,
    mut events: otto_client::Events,
    mut renderer: Renderer,
    mut options: Watch,
) -> Result<()> {
    let mut changes = follower.changes();
    let mut answered = HashSet::new();
    let mut status = crate::silo_status::Reporter::default();
    let mut waiting = false;
    loop {
        let state = changes.borrow_and_update().clone();
        if options.interactive {
            status.report(&state.mirror);
        }
        if !options.json {
            renderer.render(&state.mirror, options.reasoning)?;
        }
        if options.once {
            if options.json {
                println!("{}", serde_json::to_string(&c.session_view(&session.id).await?)?);
            }
            return Ok(());
        }
        if options.interactive {
            for approval in &state.mirror.pending_approvals {
                if !answered.insert(approval.approval_id.clone()) {
                    continue;
                }
                decide(c, &session.id, approval, &options.approve).await?;
            }
            for question in &state.mirror.pending_questions {
                if !answered.insert(question.question_id.clone()) {
                    continue;
                }
                reply(c, &session.id, question, options.wait).await?;
            }
        }
        if let Some((baseline, background)) = &mut options.stop_after
            && state.mirror.last_seq > *baseline
            && let Some((turn, status)) = state.mirror.turn
            && status != TurnStatus::Running
        {
            // Background commands and sub-agents still work: their reports start the turn that finishes the job.
            let work = if status == TurnStatus::Done { c.session_work(&session.id).await.unwrap_or_default() } else { SessionWork::default() };
            // Someone stopped the session (`cancel`).
            let status = if work.stops > background.stops { TurnStatus::Cancelled } else { status };
            let outside = !work.jobs.is_empty() || !work.subagents.is_empty();
            let pending = status == TurnStatus::Done && (work.busy || outside || state.mirror.last_seq < work.last_seq);
            let left = background.left(turn);
            if pending && !left.is_zero() {
                if outside && !waiting {
                    let what = match (work.jobs.is_empty(), work.subagents.is_empty()) {
                        (false, false) => "background commands and sub-agents",
                        (true, _) => "sub-agents",
                        _ => "background commands",
                    };
                    eprintln!("\nWaiting for {what}…");
                    waiting = true;
                }
                unblock(c, &work, background, &mut answered, &options.approve, options.wait).await?;
                // Otherwise the next turn is about to start, or the last one's end to arrive.
                let poll = Duration::from_millis(if outside { 1000 } else { 50 });
                tokio::select! {
                    changed = changes.changed() => { changed?; },
                    event = events.recv(), if options.json => { print_wire(&event??, &session.id)?; },
                    () = tokio::time::sleep(left.min(poll)) => {},
                }
                continue;
            }
            // Nothing outlives the run: its services, or all that runs when the wait ran out or the turn failed.
            let stopped = if status == TurnStatus::Done && !pending {
                c.stop_jobs(&session.id, true).await.map(|jobs| SessionStopped { jobs, subagents: vec![] })
            } else {
                c.stop_session(&session.id).await
            };
            let stopped = stopped.unwrap_or_else(|error| {
                eprintln!("Background work not stopped: {error}");
                SessionStopped::default()
            });
            let limit = pending && !(stopped.jobs.is_empty() && stopped.subagents.is_empty());
            if limit {
                print_stopped(&format!("Stopped after waiting {}s:", background.limit.as_secs()), &stopped);
            } else {
                print_stopped("Stopped with the run:", &stopped);
            }
            if options.json {
                while let Ok(Ok(message)) = events.try_recv() {
                    print_wire(&message, &session.id)?;
                }
                if limit {
                    // From this command, not the session's journal: without a seq, and marked `live` as all such lines are.
                    let subagents: Vec<_> = stopped.subagents.iter().map(|s| serde_json::json!({"session_id": s.id, "title": s.title})).collect();
                    let data = serde_json::json!({"wait_seconds": background.limit.as_secs(), "jobs": stopped.jobs, "subagents": subagents});
                    println!("{}", serde_json::json!({"live": true, "session_id": session.id, "event": "background.stopped", "data": data}));
                }
            }
            if !options.json {
                println!();
            }
            return match status {
                TurnStatus::Done => Ok(()),
                TurnStatus::Cancelled | TurnStatus::Interrupted => {
                    Err(otto_llm::LlmError::new(otto_llm::ErrorClass::Cancelled, "turn cancelled").into())
                }
                _ => {
                    let (class, message, _) = state.mirror.last_error.unwrap_or(("other".into(), "turn failed".into(), false));
                    if class == "auth" {
                        Err(otto_llm::LlmError::new(otto_llm::ErrorClass::Auth, message).into())
                    } else {
                        Err(anyhow::anyhow!(message))
                    }
                }
            };
        }
        tokio::select! {
            changed = changes.changed() => { changed?; },
            event = events.recv(), if options.json => { print_wire(&event??, &session.id)?; },
        }
    }
}
/// An MCP server's form on the terminal: accept, decline or cancel, then one prompt per
/// field (Enter keeps the default), asked again until the values fit.
async fn fill_form(server: &str, message: &str, form: &QuestionForm) -> Result<(QuestionAction, Option<serde_json::Map<String, serde_json::Value>>)> {
    eprintln!("{server} asks: {message}");
    let verb = if form.fields.is_empty() { "a=accept" } else { "a=answer" };
    let action = match crate::prompt(&format!("[{verb} / d=decline / c=cancel]"), false).await?.to_ascii_lowercase().as_str() {
        "a" | "y" | "yes" | "accept" | "answer" | "" => QuestionAction::Accept,
        "d" | "n" | "no" | "decline" => QuestionAction::Decline,
        _ => QuestionAction::Cancel,
    };
    if action != QuestionAction::Accept {
        return Ok((action, None));
    }
    loop {
        let mut content = serde_json::Map::new();
        for field in &form.fields {
            let mut label = field.label().to_owned();
            if let Some(description) = &field.description {
                label.push_str(&format!(" ({description})"));
            }
            if !field.choices.is_empty() {
                label.push_str(&format!(" [{}]", field.choices.iter().map(|c| c.label()).collect::<Vec<_>>().join(" / ")));
            } else if field.kind == otto_proto::FieldKind::Boolean {
                label.push_str(" [yes / no]");
            }
            let default = field.default_text();
            if !default.is_empty() {
                label.push_str(&format!(" (default {default})"));
            }
            if field.required {
                label.push('*');
            }
            loop {
                let typed = crate::prompt(&label, false).await?;
                let typed = if typed.is_empty() { default.clone() } else { typed };
                match field.parse(&typed) {
                    Ok(value) => {
                        if let Some(value) = value {
                            content.insert(field.name.clone(), value);
                        }
                        break;
                    }
                    Err(problem) => eprintln!("{problem}"),
                }
            }
        }
        match form.validate(&content) {
            Ok(content) => return Ok((action, Some(content))),
            Err(problem) => eprintln!("{problem}"),
        }
    }
}
fn print_wire(message: &otto_proto::ServerMessage, session: &str) -> Result<()> {
    let value = serde_json::to_value(message)?;
    if value.get("session_id").and_then(|v| v.as_str()) == Some(session) {
        println!("{}", serde_json::to_string(message)?);
    }
    Ok(())
}
fn approval_reply(reply: &str) -> (ApprovalDecision, Option<String>) {
    let (answer, note) = reply.split_once(':').map_or((reply, None), |(answer, note)| (answer, Some(note.trim())));
    let decision = match answer.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => ApprovalDecision::Allow,
        "a" => ApprovalDecision::AlwaysAllow,
        _ => ApprovalDecision::Deny,
    };
    (decision, note.filter(|note| !note.is_empty()).map(str::to_owned))
}

#[test]
fn durations() {
    assert_eq!(duration("1h30m"), Ok(Duration::from_secs(5400)));
    assert_eq!(duration("0s"), Ok(Duration::ZERO));
    for bad in ["", "30", "m", "5d", "1h30", "-1s", "99999999999999999999h"] {
        assert!(duration(bad).is_err(), "{bad}");
    }
}
#[test]
fn approval_notes() {
    assert_eq!(approval_reply("n: unsafe path"), (ApprovalDecision::Deny, Some("unsafe path".into())));
    assert_eq!(approval_reply(" Y : reviewed: safe "), (ApprovalDecision::Allow, Some("reviewed: safe".into())));
    assert_eq!(approval_reply("a:"), (ApprovalDecision::AlwaysAllow, None));
    assert_eq!(approval_reply(""), (ApprovalDecision::Deny, None));
}
#[derive(Default)]
struct Renderer {
    text: HashMap<String, String>,
    reasoning: HashMap<String, String>,
    tools: HashMap<String, String>,
}
impl Renderer {
    fn seed(&mut self, mirror: &SessionMirror) {
        for item in &mirror.items {
            self.text.insert(item.id.clone(), item.text());
            for part in &item.parts {
                if let Part::ToolResult { call_id, content, .. } = part {
                    self.tools.insert(format!("result:{call_id}"), serde_json::to_string(content).unwrap_or_default());
                }
            }
        }
        for (id, tool) in &mirror.tools {
            self.tools.insert(id.clone(), format!("{} {:?}", tool.name, tool.status));
        }
    }
    fn render(&mut self, mirror: &SessionMirror, show_reasoning: bool) -> Result<()> {
        for item in &mirror.items {
            if item.role == Role::Assistant {
                let text = item.text();
                let old = self.text.entry(item.id.clone()).or_default();
                if let Some(delta) = text.strip_prefix(old.as_str()) {
                    print!("{delta}");
                }
                *old = text;
                if show_reasoning {
                    let text: String = item
                        .parts
                        .iter()
                        .filter_map(|p| match p {
                            Part::Reasoning { summary, text, .. } => summary.as_ref().or(text.as_ref()),
                            _ => None,
                        })
                        .cloned()
                        .collect();
                    let old = self.reasoning.entry(item.id.clone()).or_default();
                    if let Some(delta) = text.strip_prefix(old.as_str()) {
                        if io::stderr().is_terminal() {
                            eprint!("\x1b[2m{delta}\x1b[0m");
                        } else {
                            eprint!("{delta}");
                        }
                    }
                    *old = text;
                }
            }
            for part in &item.parts {
                if let Part::ToolResult { call_id, content, is_error } = part {
                    let value = serde_json::to_string(content)?;
                    if self.tools.insert(format!("result:{call_id}"), value.clone()).as_ref() != Some(&value) {
                        eprintln!("tool {call_id} {}: {}", if *is_error { "error" } else { "done" }, value.chars().take(400).collect::<String>());
                    }
                }
            }
        }
        for (id, tool) in &mirror.tools {
            let value = format!("{} {:?}", tool.name, tool.status);
            if self.tools.insert(id.clone(), value.clone()).as_ref() != Some(&value) {
                eprintln!("tool {id}: {value}");
            }
        }
        io::stdout().flush()?;
        Ok(())
    }
}
