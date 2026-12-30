use crate::{Error, Result, Runtime, SequencedEvent};
use otto_proto::*;
use otto_store::Projection;
use std::sync::Mutex;
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct SessionHandle {
    pub id: String,
    pub(crate) tx: mpsc::Sender<Command>,
    pub(crate) events: broadcast::Sender<SequencedEvent>,
    deltas: broadcast::Sender<Event>,
    pub(crate) busy: Arc<Mutex<bool>>,
}
pub(crate) enum Command {
    /// `true`: from the user (a client), not from a parent session.
    Prompt(QueuedInput, bool),
    Cancel(bool),
    /// The user hands a stopped child back: report its held turn now (§7.4).
    HandBack(oneshot::Sender<Result<()>>),
    /// A durable outbox entry is waiting: deliver it at the next step boundary,
    /// or start a turn when idle.
    Wake,
    /// Add a system item once no turn runs, without starting one.
    Note(String),
    QueueRemove(String, oneshot::Sender<Result<()>>),
    QueueUpdate(String, Delivery, oneshot::Sender<Result<()>>),
    /// `true`: only while the title is still empty (automatic titles).
    Update(otto_store::SessionUpdate, bool, oneshot::Sender<Result<bool>>),
    Configure(crate::Configure, oneshot::Sender<Result<SessionInfo>>),
    Shutdown(oneshot::Sender<()>),
    /// `None`: every item, unclipped (otto's own use); else what a client is sent.
    View(Option<crate::ViewWindow>, oneshot::Sender<Result<SessionView>>),
    Approval(String, ApprovalDecision, Option<String>, oneshot::Sender<Result<()>>),
    Tools(oneshot::Sender<Result<Vec<ToolInfo>>>),
    SetMode(ApprovalMode, oneshot::Sender<Result<()>>),
    Question(String, QuestionReply, oneshot::Sender<Result<()>>),
    Compact(oneshot::Sender<Result<()>>),
}
impl SessionHandle {
    /// Uncoalesced display deltas. Do not also render durable delta events;
    /// item.done remains authoritative for the complete item.
    pub fn deltas(&self) -> broadcast::Receiver<Event> {
        self.deltas.subscribe()
    }
    pub async fn prompt(&self, input: Vec<InputPart>, delivery: Delivery) -> Result<String> {
        self.submit(input, delivery, true).await
    }
    pub(crate) async fn submit(&self, input: Vec<InputPart>, delivery: Delivery, user: bool) -> Result<String> {
        let id = crate::id();
        let permit = self.tx.reserve().await.map_err(|_| Error::Closed)?;
        let mut busy = self.busy.lock().map_err(|_| Error::Closed)?;
        *busy = true;
        permit.send(Command::Prompt(QueuedInput { id: id.clone(), input, delivery }, user));
        Ok(id)
    }
    pub async fn cancel(&self) -> Result<()> {
        self.stop(true).await
    }
    pub(crate) async fn stop(&self, user: bool) -> Result<()> {
        self.tx.send(Command::Cancel(user)).await.map_err(|_| Error::Closed)
    }
    pub async fn hand_back(&self) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(Command::HandBack(tx)).await.map_err(|_| Error::Closed)?;
        rx.await.map_err(|_| Error::Closed)?
    }
    /// Withdraw a queued input or a steer the model has not been handed yet.
    pub async fn queue_remove(&self, input_id: &str) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(Command::QueueRemove(input_id.into(), tx)).await.map_err(|_| Error::Closed)?;
        rx.await.map_err(|_| Error::Closed)?
    }
    /// Move a pending input between steer (next step), queue (after the turn)
    /// and interrupt (cancel the turn, run it now).
    pub async fn queue_update(&self, input_id: &str, delivery: Delivery) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(Command::QueueUpdate(input_id.into(), delivery, tx)).await.map_err(|_| Error::Closed)?;
        rx.await.map_err(|_| Error::Closed)?
    }
    /// Every item, unclipped.
    pub async fn view(&self) -> Result<SessionView> {
        self.view_with(None).await
    }
    /// What a client is sent: the items `window` selects, clipped (`otto_proto::clip`).
    pub async fn view_window(&self, window: crate::ViewWindow) -> Result<SessionView> {
        self.view_with(Some(window)).await
    }
    async fn view_with(&self, window: Option<crate::ViewWindow>) -> Result<SessionView> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(Command::View(window, tx)).await.map_err(|_| Error::Closed)?;
        rx.await.map_err(|_| Error::Closed)?
    }
    pub async fn answer_approval(&self, id: &str, decision: ApprovalDecision) -> Result<()> {
        self.answer_approval_with_note(id, decision, None).await
    }
    pub async fn answer_approval_with_note(&self, id: &str, decision: ApprovalDecision, note: Option<String>) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(Command::Approval(id.into(), decision, note, tx)).await.map_err(|_| Error::Closed)?;
        rx.await.map_err(|_| Error::Closed)?
    }
    pub async fn answer_question(&self, id: &str, answer: String) -> Result<()> {
        self.reply_question(id, QuestionReply { answer, ..Default::default() }).await
    }
    /// Answer with an action and a form's values (`question.answer` `action`/`content`);
    /// values that do not fit the form are an error and the question stays pending.
    pub async fn reply_question(&self, id: &str, reply: QuestionReply) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(Command::Question(id.into(), reply, tx)).await.map_err(|_| Error::Closed)?;
        rx.await.map_err(|_| Error::Closed)?
    }
    pub async fn compact(&self) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(Command::Compact(tx)).await.map_err(|_| Error::Closed)?;
        rx.await.map_err(|_| Error::Closed)?
    }
}
/// A client's answer to a question (`question.answer`).
#[derive(Clone, Debug, Default)]
pub struct QuestionReply {
    pub answer: String,
    /// `None`: an answer (accept).
    pub action: Option<QuestionAction>,
    /// A form's values; without them a form question takes `answer` as text.
    pub content: Option<serde_json::Map<String, serde_json::Value>>,
}
/// What the asker hears.
#[derive(Debug)]
pub(crate) struct Answered {
    pub action: QuestionAction,
    /// The answer text (for a form: a summary of the values, or `Declined` / `Cancelled`).
    pub text: String,
    pub content: Option<serde_json::Map<String, serde_json::Value>>,
}
/// `reply` to `question`: a form's values checked against it; the problem otherwise.
pub(crate) fn answered(question: &PendingQuestion, reply: QuestionReply) -> std::result::Result<Answered, String> {
    let action = reply.action.unwrap_or_default();
    match (action, &question.form) {
        (QuestionAction::Accept, Some(form)) => {
            let content = match &reply.content {
                Some(content) => form.validate(content)?,
                None => form.text_answer(&reply.answer)?,
            };
            Ok(Answered { action, text: form.summary(&content), content: Some(content) })
        }
        (QuestionAction::Accept, None) => Ok(Answered { action, text: reply.answer, content: None }),
        (action, _) => {
            let text = if reply.answer.trim().is_empty() {
                if action == QuestionAction::Decline { "Declined" } else { "Cancelled" }.to_owned()
            } else {
                reply.answer
            };
            Ok(Answered { action, text, content: None })
        }
    }
}
pub(crate) struct Pending {
    pub approvals: HashMap<String, (PendingApproval, oneshot::Sender<ApprovalDecision>)>,
    pub questions: HashMap<String, (PendingQuestion, oneshot::Sender<Answered>)>,
    pub steer: Vec<QueuedInput>,
    /// Steering input handed to the live model stream and not yet committed by it.
    pub native: Vec<QueuedInput>,
    pub policy: otto_tools::policy::Policy,
    pub started: bool,
    /// Inputs waiting for the current turn to end.
    pub queue: VecDeque<QueuedInput>,
    /// Undelivered outbox entries should start a turn once idle.
    pub wake: bool,
    /// A hook asked to stop the turn (`continue: false`) after this step.
    pub halt: Option<String>,
    /// Hook context produced while tools ran, committed after their results.
    pub after_tools: Vec<String>,
}
impl Pending {
    /// What clients see as pending: steers first (next step), then the queue.
    pub fn snapshot(&self) -> Vec<QueuedInput> {
        self.native.iter().chain(&self.steer).chain(&self.queue).cloned().collect()
    }
    /// Take a pending input out, unless it was already handed to the model.
    fn take(&mut self, id: &str) -> Result<QueuedInput> {
        if self.native.iter().any(|q| q.id == id) {
            return Err(Error::Invalid("input already sent to the model".into()));
        }
        if let Some(index) = self.steer.iter().position(|q| q.id == id) {
            return Ok(self.steer.remove(index));
        }
        let index = self.queue.iter().position(|q| q.id == id).ok_or_else(|| Error::Invalid(format!("input {id} is not pending")))?;
        Ok(self.queue.remove(index).expect("index in range"))
    }
}
pub(crate) struct Context {
    pub runtime: Runtime,
    /// The session as opened: identity and parent. Agent, model, meta and folder
    /// change through `session.update`; read them from [`Context::live`].
    pub row: otto_store::Session,
    live: Mutex<Arc<Live>>,
    pub events: broadcast::Sender<SequencedEvent>,
    pub deltas: broadcast::Sender<Event>,
    /// Wakes a streaming step when steering input arrives.
    pub steer_wake: tokio::sync::Notify,
    state: mpsc::Sender<StateOp>,
    journal: mpsc::Sender<Journal>,
}
/// What a model request is built from; a step takes one snapshot.
/// A session's checkout.
pub(crate) trait Checkout {
    /// Its root: the project's (`project`), or the one a child was started in (`meta.root`, another worktree).
    fn root(&self, project: &std::path::Path) -> std::path::PathBuf;
}
impl Checkout for otto_store::Session {
    fn root(&self, project: &std::path::Path) -> std::path::PathBuf {
        self.meta["root"].as_str().map_or_else(|| project.to_path_buf(), Into::into)
    }
}
pub(crate) struct Live {
    /// The project's folder, whose MCP servers it uses (`root` is another checkout's for a child in a worktree).
    pub project: std::path::PathBuf,
    pub row: otto_store::Session,
    pub model: Arc<dyn otto_llm::Model>,
    pub system: Vec<String>,
    /// The project's root; it and `row.cwd` change when `session.update` moves the session.
    pub root: std::path::PathBuf,
}
impl Live {
    pub fn family(&self) -> String {
        family(self.model.as_ref())
    }
}
type StateOp = Box<dyn FnOnce(&mut Pending) + Send>;
struct Journal {
    event: Event,
    projection: Projection,
    turn: i64,
    step: i64,
    reply: oneshot::Sender<Result<i64>>,
}
impl Context {
    pub fn live(&self) -> Arc<Live> {
        self.live.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }
    fn set_live(&self, live: Live) {
        *self.live.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(live);
    }
    pub(crate) fn set_row(&self, row: otto_store::Session) {
        let live = self.live();
        self.set_live(Live { row, model: live.model.clone(), system: live.system.clone(), root: live.root.clone(), project: live.project.clone() });
    }
    /// The project's root now (`session.update` can move it between turns).
    pub fn root(&self) -> std::path::PathBuf {
        self.live().root.clone()
    }
    /// The session's folder now; see [`Context::root`].
    pub fn cwd(&self) -> String {
        self.live().row.cwd.clone()
    }
    pub async fn state<T: Send + 'static>(&self, f: impl FnOnce(&mut Pending) -> T + Send + 'static) -> Result<T> {
        let (tx, rx) = oneshot::channel();
        self.state
            .send(Box::new(move |state| {
                let _ = tx.send(f(state));
            }))
            .await
            .map_err(|_| Error::Closed)?;
        rx.await.map_err(|_| Error::Closed)
    }
    pub async fn emit(&self, event: Event, projection: Projection, turn: i64, step: i64) -> Result<i64> {
        let (reply, rx) = oneshot::channel();
        self.journal.send(Journal { event, projection, turn, step, reply }).await.map_err(|_| Error::Closed)?;
        rx.await.map_err(|_| Error::Closed)?
    }
    async fn commit(&self, event: Event, projection: Projection, turn: i64, step: i64) -> Result<i64> {
        self.commit_status(event, projection, turn, step, None).await
    }
    async fn commit_status(&self, event: Event, projection: Projection, turn: i64, step: i64, override_status: Option<&str>) -> Result<i64> {
        let record = crate::runtime::record(&event, turn, step)?;
        let id = self.row.id.clone();
        let status = match &event {
            Event::TurnStarted { .. } | Event::ApprovalResolved { .. } | Event::QuestionResolved { .. } => Some("busy"),
            Event::ApprovalRequested { .. } | Event::QuestionAsked { .. } => Some("waiting_approval"),
            Event::TurnFinished { .. } => Some("idle"),
            _ => None,
        }
        .map(String::from);
        let status = override_status.map(String::from).or(status);
        let delivered = match &event {
            Event::ItemDone { item } => item.id.strip_prefix("outbox-").map(String::from),
            _ => None,
        };
        // The context use persists with the session: a step's prompt size, reset by a compaction.
        let context = match &event {
            Event::Usage { context, .. } => Some(*context),
            Event::Compaction { .. } => Some(otto_proto::ContextUse { used: 0, window: self.live().model.info().caps.context_window }),
            _ => None,
        };
        let changed = status.is_some();
        let (seq, meta) = self
            .runtime
            .db(move |s| {
                let meta = match context {
                    Some(context) => {
                        let mut meta = s.session(&id)?.ok_or(Error::Closed)?.meta;
                        if !meta.is_object() {
                            meta = serde_json::json!({});
                        }
                        meta["context"] = serde_json::json!(context);
                        Some(meta)
                    }
                    None => None,
                };
                let update = otto_store::SessionUpdate { status, meta: meta.clone(), ..Default::default() };
                let seq = match delivered {
                    Some(outbox) => s.append_delivering(&id, record, projection, update, &outbox)?,
                    None => s.append_with_session(&id, record, projection, update)?,
                };
                Ok((seq, meta))
            })
            .await?;
        if let Some(meta) = meta {
            let mut row = self.live().row.clone();
            row.meta = meta;
            self.set_row(row);
        }
        if changed {
            self.runtime.changed();
        }
        if !matches!(event, Event::TurnFinished { .. }) {
            let _ = self.events.send((seq, event));
        }
        Ok(seq)
    }
    /// Journal the current pending inputs (`queue.changed`).
    pub async fn queue_changed(&self, turn: i64, step: i64) -> Result<()> {
        let queued = self.state(|s| s.snapshot()).await?;
        self.emit(Event::QueueChanged { queued }, Projection::None, turn, step).await?;
        Ok(())
    }
    pub async fn item(&self, item: otto_llm::Item, turn: i64, step: i64) -> Result<()> {
        self.emit(Event::ItemDone { item: item.clone() }, Projection::PutItem(item), turn, step).await?;
        Ok(())
    }
    pub async fn items(&self) -> Result<Vec<otto_llm::Item>> {
        let id = self.row.id.clone();
        self.runtime.db(move |s| Ok(crate::legacy::items(s.items(&id)?))).await
    }
}
pub(crate) async fn spawn(runtime: Runtime, row: otto_store::Session) -> Result<SessionHandle> {
    // Its history opens whatever became of its model (withdrawn from the plan, signed out).
    let model = runtime.0.config.models.resolve(&row.provider, &row.model).unwrap_or_else(|error| {
        tracing::warn!(session = %row.id, %error, "session model unavailable");
        crate::unavailable::model(&runtime.0.config.models, &row)
    });
    let project = row.project_id.clone();
    let root = runtime.db(move |s| Ok(s.project(&project)?.ok_or(Error::Closed)?.root)).await?;
    let project = std::path::PathBuf::from(root);
    let root = row.root(&project);
    let system = crate::prompt::assemble(
        &root,
        std::path::Path::new(&row.cwd),
        &runtime.0.config.user_config_dir,
        &row.agent,
        crate::subagents::subagent(&row),
    );
    let mode = crate::runtime::policy_mode(crate::runtime::approval_mode(&row.meta));
    let policy = otto_tools::policy::Policy::load(&root.join(".otto/rules.json"), &runtime.0.config.user_config_dir.join("rules.json"), mode)
        .map_err(|e| Error::Invalid(e.to_string()))?;
    let (tx, rx) = mpsc::channel(128);
    let (journal, journal_rx) = mpsc::channel(128);
    let (state, state_rx) = mpsc::channel(128);
    let pending = Pending {
        approvals: HashMap::new(),
        questions: HashMap::new(),
        steer: vec![],
        native: vec![],
        policy,
        started: false,
        queue: VecDeque::new(),
        wake: false,
        halt: None,
        after_tools: vec![],
    };
    let (events, _) = broadcast::channel(4096);
    let (deltas, _) = broadcast::channel(4096);
    let busy = Arc::new(Mutex::new(false));
    let handle = SessionHandle { id: row.id.clone(), tx, events: events.clone(), deltas: deltas.clone(), busy: busy.clone() };
    let live = Mutex::new(Arc::new(Live { row: row.clone(), model, system, root, project }));
    let cx = Arc::new(Context { runtime, row, live, events, deltas, steer_wake: tokio::sync::Notify::new(), state, journal });
    tokio::spawn(actor(cx, rx, journal_rx, state_rx, pending, busy));
    Ok(handle)
}
async fn actor(
    cx: Arc<Context>,
    mut rx: mpsc::Receiver<Command>,
    mut journal: mpsc::Receiver<Journal>,
    mut state_rx: mpsc::Receiver<StateOp>,
    mut state: Pending,
    busy: Arc<Mutex<bool>>,
) {
    let mut active: Option<tokio::task::JoinHandle<Result<()>>> = None;
    let mut cancel = CancellationToken::new();
    let mut turn = cx.row.last_seq;
    let mut wake_pending = false;
    // Noted while a turn ran: its calls' results come first.
    let mut notes: Vec<String> = vec![];
    let mut finished_event = None;
    let mut archived = cx.row.archived;
    let mut titled = false;
    // The user stopped or interrupted the running turn of this subagent.
    let mut user_stopped = false;
    let subagent = crate::subagents::subagent(&cx.row);
    loop {
        {
            let mut flag = busy.lock().expect("busy mutex");
            *flag = active.is_some() || !state.queue.is_empty() || (state.wake && !archived) || !rx.is_empty();
        }
        let next = if active.is_some() || archived {
            None
        } else if let Some(input) = state.queue.pop_front() {
            let _ = cx.commit(Event::QueueChanged { queued: state.snapshot() }, Projection::None, turn + 1, 0).await;
            Some(input)
        } else if std::mem::take(&mut state.wake) {
            // The outbox entries are the input; step::run delivers them.
            Some(QueuedInput { id: crate::id(), input: vec![], delivery: Delivery::Queue })
        } else {
            None
        };
        if let Some(input) = next {
            turn += 1;
            cancel = CancellationToken::new();
            user_stopped = false;
            let c = cx.clone();
            let token = cancel.clone();
            active = Some(tokio::spawn(async move { crate::step::run(c, input, turn, token).await }));
        }
        tokio::select! {
            Some(op)=state_rx.recv()=>op(&mut state),
            Some(entry)=journal.recv()=>{let finish=matches!(entry.event,Event::TurnFinished{..}).then(||entry.event.clone());let result=cx.commit(entry.event,entry.projection,entry.turn,entry.step).await;if let (Some(event),Ok(seq))=(finish,&result){finished_event=Some((*seq,event));}let _=entry.reply.send(result);}
            result=async{match &mut active {Some(task)=>Some(task.await),None=>std::future::pending().await}}=>{
                if let Some(Ok(Err(e)))=&result {tracing::error!(session=%cx.row.id,error=%e,"turn failed");}
                if !titled&&matches!(result,Some(Ok(Ok(()))))&&cx.live().row.title.is_empty()&&cx.runtime.auto_title(){titled=true;let c=cx.clone();tokio::spawn(async move{if let Err(error)=crate::title::name(&c).await{tracing::warn!(session=%c.row.id,%error,"automatic title failed");}});}
                active=None;state.approvals.clear();state.questions.clear();state.halt=None;state.after_tools.clear();
                // TurnFinished goes out before a held report's SessionChanged, which comes after it in the log.
                if let Some(event)=finished_event.take(){let _=cx.events.send(event);}
                for text in notes.drain(..){note(&cx,text,turn).await;}
                if subagent{crate::subagents::turn_ended(&cx,turn,cancel.is_cancelled(),std::mem::take(&mut user_stopped)).await;}
                // Steers the turn never reached run next, after any interrupt that ended it.
                let at=state.queue.iter().take_while(|q|q.delivery==Delivery::Interrupt).count();let leftover:Vec<_>=state.native.drain(..).chain(state.steer.drain(..)).collect();for (i,input) in leftover.into_iter().enumerate(){state.queue.insert(at+i,input);}
                if wake_pending { wake_pending=false;let id=cx.row.id.clone();if cx.runtime.db(move|s|Ok(!s.outbox_pending(&id)?.is_empty())).await.unwrap_or(false){state.wake=true;} }
            }
            command=rx.recv()=>{let Some(command)=command else {cancel.cancel();break};match command {
                Command::Tools(reply)=>{let _=reply.send(crate::tools::infos(cx.clone()).await);}
                Command::SetMode(mode,reply)=>{
                    let id=cx.row.id.clone();
                    let result=cx.runtime.db(move|s|{
                        let mut row=s.session(&id)?.ok_or(Error::Closed)?;
                        if !row.meta.is_object(){row.meta=serde_json::json!({});}
                        row.meta["approval_mode"]=serde_json::to_value(mode)?;
                        let meta=row.meta.clone();let mut info=crate::runtime::info(s,row.clone())?;info.last_seq+=1;
                        let event=Event::SessionChanged{info};
                        let seq=s.append_with_session(&id,crate::runtime::record(&event,turn,0)?,Projection::None,otto_store::SessionUpdate{meta:Some(meta),..Default::default()})?;
                        Ok(((seq,event),row))
                    }).await;
                    let result=result.map(|(event,row)|{cx.set_row(row);state.policy.mode=crate::runtime::policy_mode(mode);let _=cx.events.send(event);cx.runtime.changed();});
                    let _=reply.send(result);
                }
                Command::Configure(change,reply)=>{
                    if change.project_root.is_some()&&(active.is_some()||!state.queue.is_empty()){let _=reply.send(Err(Error::Invalid("cannot move a busy session; wait for its turn to end".into())));continue;}
                    let result=configure(&cx,&mut state,turn,change).await;let _=reply.send(result);
                }
                Command::Update(update, untitled, reply)=>{
                    if update.archived==Some(true)&&(active.is_some()||!state.queue.is_empty()){let _=reply.send(Err(Error::Invalid("cannot archive a busy session; cancel and wait first".into())));continue;}
                    let archive=update.archived;
                    let state_dir=cx.runtime.0.config.state_dir.clone();
                    let id=cx.row.id.clone();
                    let result=cx.runtime.db(move|s|{
                        let mut row=s.session(&id)?.ok_or(Error::Closed)?;
                        if untitled&&!row.title.is_empty(){return Ok(None);}
                        let mut info=crate::runtime::info(s,row.clone())?;
                        if let Some(title)=&update.title{info.title=title.clone();row.title=title.clone();}
                        if let Some(archived)=update.archived{info.status=if archived{SessionStatus::Archived}else{SessionStatus::Idle};row.archived=archived;}
                        info.last_seq+=1;let event=Event::SessionChanged{info};
                        if archive==Some(true){crate::spills::remove(&state_dir,&id)?;}
                        let seq=s.append_with_session(&id,crate::runtime::record(&event,0,0)?,Projection::None,update)?;
                        Ok(Some(((seq,event),row)))
                    }).await;
                    let result=result.map(|applied|{let Some((event,row))=applied else{return false};cx.set_row(row);if let Some(value)=archive{archived=value;}let _=cx.events.send(event);true});
                    if archive==Some(false)&&result.is_ok(){let id=cx.row.id.clone();state.wake|=cx.runtime.db(move|s|Ok(!s.outbox_pending(&id)?.is_empty())).await.unwrap_or(false);}
                    if archive==Some(true)&&result.is_ok(){let c=cx.clone();tokio::spawn(async move{let _=crate::hooks::run(&c,"SessionEnd","archive",serde_json::json!({"reason":"archive"})).await;});}
                    let _=reply.send(result);
                }
                Command::Prompt(input,user)=>{if archived{let _=cx.commit(Event::Error{class:"archived".into(),message:"Unarchive the session before prompting".into(),retryable:false},Projection::None,turn,0).await;continue;}
                    if user&&subagent{let took=input.delivery==Delivery::Interrupt&&active.is_some();user_stopped|=took;crate::subagents::mark(&cx,took).await;}enqueue(&cx,&mut state,&cancel,active.is_some(),input);let _=cx.commit(Event::QueueChanged{queued:state.snapshot()},Projection::None,turn,0).await;}
                Command::QueueRemove(id,reply)=>{let result=state.take(&id).map(|_|());if result.is_ok(){let _=cx.commit(Event::QueueChanged{queued:state.snapshot()},Projection::None,turn,0).await;}let _=reply.send(result);}
                Command::QueueUpdate(id,delivery,reply)=>{let result=state.take(&id).map(|mut input|{input.delivery=delivery;enqueue(&cx,&mut state,&cancel,active.is_some(),input);});if result.is_ok(){if subagent&&delivery==Delivery::Interrupt&&active.is_some(){user_stopped=true;crate::subagents::mark(&cx,true).await;}let _=cx.commit(Event::QueueChanged{queued:state.snapshot()},Projection::None,turn,0).await;}let _=reply.send(result);}
                Command::HandBack(reply)=>{let result=if active.is_some()||!state.queue.is_empty(){Err(Error::Invalid("the sub-agent is running; its turn reports when it ends".into()))}else{crate::subagents::hand_back(&cx).await};let _=reply.send(result);}
                Command::Note(text)=>{if active.is_some(){notes.push(text);}else{note(&cx,text,turn).await;}}
                Command::Wake=>{if active.is_some(){wake_pending=true;}else{state.wake=true;}}
                Command::Shutdown(reply)=>{cancel.cancel();if let Some(mut task)=active.take(){loop{tokio::select!{Some(op)=state_rx.recv()=>op(&mut state),_= &mut task=>break,Some(entry)=journal.recv()=>{let result=cx.commit(entry.event,entry.projection,entry.turn,entry.step).await;let _=entry.reply.send(result);}}}}let _=reply.send(());break;}
                Command::Cancel(user)=>{if user&&subagent&&active.is_some()&&!cancel.is_cancelled(){user_stopped=true;crate::subagents::mark(&cx,true).await;}cancel.cancel();wake_pending=false;state.wake=false;let queued=!state.snapshot().is_empty();state.queue.clear();state.steer.clear();state.native.clear();if queued{let _=cx.commit(Event::QueueChanged{queued:vec![]},Projection::None,turn,0).await;}crate::subagents::cancel_children(&cx).await;}
                Command::View(window,reply)=>{let id=cx.row.id.clone();let pending=&state;let approvals=pending.approvals.values().map(|p|p.0.clone()).collect();let questions=pending.questions.values().map(|p|p.0.clone()).collect();let queued=pending.snapshot();let busy=active.is_some();let waiting=!pending.approvals.is_empty()||!pending.questions.is_empty();let result=cx.runtime.db(move|s|crate::runtime::build_view(s,&id,window,crate::runtime::ViewState{busy,waiting,approvals,questions,queued})).await;let _=reply.send(result);}
                Command::Approval(id,decision,note,reply)=>{if !state.approvals.contains_key(&id){let _=reply.send(Err(Error::Invalid("unknown approval".into())));continue;}else if let Some(note)=note{let item=otto_llm::Item::new(crate::id(),otto_llm::Role::System,vec![otto_llm::Part::System{text:format!("Approval {id} note: {note}")}]);if let Err(error)=cx.commit(Event::ItemDone{item:item.clone()},Projection::PutItem(item),turn,0).await{let _=reply.send(Err(error));continue;}}let pending=state.approvals.remove(&id);let result=if let Some((_,tx))=pending{match cx.commit_status(Event::ApprovalResolved{approval_id:id,decision},Projection::None,turn,0,Some(if state.approvals.is_empty()&&state.questions.is_empty(){"busy"}else{"waiting_approval"})).await{Ok(_)=>{let _=tx.send(decision);Ok(())},Err(e)=>Err(e)}}else{Err(Error::Invalid("unknown approval".into()))};let _=reply.send(result);}
                Command::Question(id,answer,reply)=>{let answered=match state.questions.get(&id){Some((q,_))=>answered(q,answer).map_err(Error::Invalid),None=>Err(Error::Invalid("unknown question".into()))};let result=match answered{Err(e)=>Err(e),Ok(answered)=>{let form=state.questions.remove(&id).map(|(q,tx)|(q.form.is_some(),tx));match form{None=>Err(Error::Invalid("unknown question".into())),Some((form,tx))=>{let action=(form||answered.action!=QuestionAction::Accept).then_some(answered.action);match cx.commit_status(Event::QuestionResolved{question_id:id,answer:answered.text.clone(),action},Projection::None,turn,0,Some(if state.approvals.is_empty()&&state.questions.is_empty(){"busy"}else{"waiting_approval"})).await{Ok(_)=>{let _=tx.send(answered);Ok(())},Err(e)=>Err(e)}}}}};let _=reply.send(result);}
                Command::Compact(reply)=>{*busy.lock().expect("busy mutex")=true;let result=if active.is_some(){Err(Error::Invalid("session busy".into()))}else{{let c=cx.clone();let token=CancellationToken::new();let mut task=tokio::spawn(async move{crate::compaction::compact(&c,&token,turn,"manual").await});loop{tokio::select!{Some(op)=state_rx.recv()=>op(&mut state),result=&mut task=>break result.unwrap_or(Err(Error::Closed)),Some(entry)=journal.recv()=>{let result=cx.commit(entry.event,entry.projection,entry.turn,entry.step).await;let _=entry.reply.send(result);}}}}};let _=reply.send(result);}
            }}
        }
    }
}
async fn note(cx: &Context, text: String, turn: i64) {
    let item = otto_llm::Item::new(crate::id(), otto_llm::Role::System, vec![otto_llm::Part::System { text }]);
    if let Err(error) = cx.commit(Event::ItemDone { item: item.clone() }, Projection::PutItem(item), turn, 0).await {
        tracing::warn!(session = %cx.row.id, %error, "note not recorded");
    }
}
/// Apply `session.update`. A running turn picks it up at its next step; a new
/// model drops the old one's provider-side state (one connection per model).
/// A new agent brings its model (unless one is given), effort and approval mode.
async fn configure(cx: &Context, state: &mut Pending, turn: i64, change: crate::Configure) -> Result<SessionInfo> {
    let live = cx.live();
    let current = &live.row;
    let agent_name = change.agent.unwrap_or_else(|| current.agent.clone());
    let agent_changed = agent_name != current.agent;
    let user = &cx.runtime.0.config.user_config_dir;
    let find = || {
        crate::agents::discover(&cx.root(), user)
            .into_iter()
            .find(|a| a.name == agent_name)
            .ok_or_else(|| Error::Invalid(format!("unknown agent {agent_name}")))
    };
    let new_agent = if agent_changed { Some(find()?) } else { None };
    let agent_model = new_agent.as_ref().and_then(|a| a.model.as_deref()).map(|m| m.split_once('/').map_or((None, m), |(p, m)| (Some(p), m)));
    let (provider, model_id) = match (change.provider, change.model, agent_model) {
        (None, None, Some((provider, model))) => (provider.unwrap_or(&current.provider).to_owned(), model.to_owned()),
        (provider, model, _) => (provider.unwrap_or_else(|| current.provider.clone()), model.unwrap_or_else(|| current.model.clone())),
    };
    let model_changed = provider != current.provider || model_id != current.model;
    // A move: the folder's project (registered as `project.open` would), unless it is the current one.
    let moved = match change.project_root {
        Some(root) if !std::path::Path::new(&root).is_dir() => return Err(Error::Invalid("not a folder".into())),
        Some(root) => Some(cx.runtime.open_project(&root).await?).filter(|p| std::path::Path::new(&p.root) != live.root),
        None => None,
    };
    let models = &cx.runtime.0.config.models;
    let model = if model_changed {
        let listed = models.list();
        if listed.iter().any(|m| m.provider.0 == provider) && !listed.iter().any(|m| m.provider.0 == provider && m.id == model_id) {
            return Err(Error::Invalid(format!("unknown model {provider}/{model_id}")));
        }
        models.resolve(&provider, &model_id).map_err(|e| Error::Invalid(format!("{provider}/{model_id}: {e}")))?
    } else {
        live.model.clone()
    };
    if provider != current.provider {
        tokio::time::timeout(std::time::Duration::from_secs(10), model.prepare_auth())
            .await
            .map_err(|_| Error::Invalid(format!("{provider} sign-in check timed out; provider unchanged")))??;
    }
    let mut meta = if current.meta.is_object() { current.meta.clone() } else { serde_json::json!({}) };
    let mut system = live.system.clone();
    if agent_changed || model_changed || change.reset_effort {
        let agent = match new_agent {
            Some(agent) => agent,
            None => find()?,
        };
        if change.reset_effort {
            meta["effort"] = serde_json::json!(agent.effort);
        }
        let family = crate::session::family(model.as_ref());
        let narrow: Option<Vec<String>> = serde_json::from_value(meta["grant"].clone()).unwrap_or_default();
        let (grant, loadable, denied) = cx.runtime.grants(&agent, &family, current.parent_id.clone(), narrow.as_deref()).await?;
        meta["tools"] = serde_json::json!(grant);
        meta["loadable"] = serde_json::json!(loadable);
        meta["denied_tools"] = serde_json::json!(denied);
        if agent_changed {
            if let Some(effort) = &agent.effort {
                meta["effort"] = serde_json::json!(effort);
            }
            if let Some(mode) = agent.approval_mode {
                meta["approval_mode"] = serde_json::to_value(mode)?;
            }
            system = crate::prompt::assemble(&cx.root(), std::path::Path::new(&current.cwd), user, &agent_name, crate::subagents::subagent(current));
        }
    }
    if let Some(effort) = change.effort {
        meta["effort"] = serde_json::to_value(effort)?;
    }
    if model_changed {
        let used = meta["context"]["used"].as_u64().unwrap_or_default();
        meta["context"] = serde_json::json!(otto_proto::ContextUse { used, window: model.info().caps.context_window });
    }
    let id = cx.row.id.clone();
    let root = moved.as_ref().map_or_else(|| live.root.clone(), |p| p.root.clone().into());
    if let Some(project) = &moved {
        if let Some(meta) = meta.as_object_mut() {
            meta.remove("root");
        }
        system = crate::prompt::assemble(&root, &root, user, &agent_name, crate::subagents::subagent(current));
        state.policy = otto_tools::policy::Policy::load(&root.join(".otto/rules.json"), &user.join("rules.json"), state.policy.mode)
            .map_err(|e| Error::Invalid(e.to_string()))?;
        // Earlier calls and their results name the old folder: the model is told it moved.
        let text = format!("The working folder changed from {} to {}; earlier paths refer to the old one.", current.cwd, project.root);
        let item = otto_llm::Item::new(crate::id(), otto_llm::Role::System, vec![otto_llm::Part::System { text }]);
        cx.commit(Event::ItemDone { item: item.clone() }, Projection::PutItem(item), turn, 0).await?;
    }
    let update = otto_store::SessionUpdate {
        agent: Some(agent_name.clone()),
        provider: Some(provider),
        model: Some(model_id),
        meta: Some(meta),
        cwd: moved.as_ref().map(|p| p.root.clone()),
        project_id: moved.as_ref().map(|p| p.id.clone()),
        ..Default::default()
    };
    let (event, row, info) = cx
        .runtime
        .db(move |s| {
            let mut row = s.session(&id)?.ok_or(Error::Closed)?;
            row.agent = update.agent.clone().unwrap_or_default();
            row.provider = update.provider.clone().unwrap_or_default();
            row.model = update.model.clone().unwrap_or_default();
            row.meta = update.meta.clone().unwrap_or_default();
            if let (Some(cwd), Some(project)) = (&update.cwd, &update.project_id) {
                (row.cwd, row.project_id) = (cwd.clone(), project.clone());
            }
            let mut info = crate::runtime::info(s, row.clone())?;
            info.last_seq += 1;
            let event = Event::SessionChanged { info: info.clone() };
            let seq = s.append_with_session(&id, crate::runtime::record(&event, turn, 0)?, Projection::None, update)?;
            Ok(((seq, event), row, info))
        })
        .await?;
    if agent_changed {
        state.policy.mode = crate::runtime::policy_mode(crate::runtime::approval_mode(&row.meta));
    }
    let project = if moved.is_some() { root.clone() } else { live.project.clone() };
    cx.set_live(Live { row, model, system, root, project });
    let _ = cx.events.send(event);
    cx.runtime.changed();
    Ok(info)
}
pub(crate) fn family(model: &dyn otto_llm::Model) -> String {
    serde_json::to_value(model.info().caps.tool_family).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_else(|| "generic".into())
}
/// Place an input by its delivery: steer joins the running turn at its next
/// step boundary, interrupt cancels the turn and runs first, queue waits.
fn enqueue(cx: &Context, state: &mut Pending, cancel: &CancellationToken, active: bool, input: QueuedInput) {
    match input.delivery {
        Delivery::Steer if active => {
            state.steer.push(input);
            cx.steer_wake.notify_one();
        }
        Delivery::Interrupt => {
            cancel.cancel();
            state.queue.push_front(input);
        }
        _ => state.queue.push_back(input),
    }
}
