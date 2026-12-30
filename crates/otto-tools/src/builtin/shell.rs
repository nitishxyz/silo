use super::*;
use crate::checks::{Check, Checks, Kind};
use crate::jobs::{Detachable, JobKind, JobState, Jobs, Report, Slot, finish};
use crate::{OutputPart, Tool, ToolErrorKind, ToolOutput, output::Capture};
use std::{
    path::Path,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::AsyncReadExt,
    sync::{Mutex, mpsc, oneshot},
};
use tokio_util::sync::CancellationToken;
/// What every command gets: no pager waits, and a marker that otto runs it.
const ENV: [(&str, &str); 3] = [("PAGER", "cat"), ("GIT_PAGER", "cat"), ("OTTO_SILO", "1")];

/// Runs commands where the user can watch and take them over: silo's
/// parked command blocks (docs/OTTO.md §6.2).
#[async_trait::async_trait]
pub trait Terminals: Send + Sync {
    /// Start `command` as `argv` ([`argv`]) in `cwd` with `env` for the session calling (`cx`);
    /// `None` when no terminal host serves this call (pipes run it).
    async fn start(
        &self,
        command: &str,
        argv: &[String],
        cwd: &Path,
        env: &[(&str, &str)],
        cx: &ToolCx,
    ) -> Result<Option<Arc<dyn Terminal>>, ToolError>;
    /// Block `block` of host `host` (a [`Terminal::host`]), started before a restart: its command, watched again,
    /// when that block is still there. `None` when it is gone or `host` is not this one.
    async fn attach(&self, _block: &str, _host: &str, _cx: &ToolCx) -> Option<Arc<dyn Terminal>> {
        None
    }
}

/// One command running in a terminal host.
#[async_trait::async_trait]
pub trait Terminal: Send + Sync {
    /// Its block.
    fn id(&self) -> &str;
    /// The host running it (silo: its home), kept with its job so a restarted
    /// daemon can re-attach ([`Terminals::attach`]); empty: none can.
    fn host(&self) -> &str {
        ""
    }
    /// Until it exits or, with `prompt`, waits for input; `screen` gets the
    /// screen as it changes.
    async fn wait(&self, prompt: bool, screen: &mut (dyn for<'s> FnMut(&'s str) + Send)) -> Result<Finished, ToolError>;
    /// End it: its text so far.
    async fn stop(&self) -> Result<String, ToolError>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Finished {
    /// Exit code (`None`: killed by a signal) and the final screen and
    /// scrollback as plain text.
    Exited { code: Option<i32>, text: String },
    /// Reads a line and has been quiet: the last screen.
    Waiting { screen: String },
    /// Its block was closed before it ended (the user stopped it).
    Closed,
}

/// How `command` runs in a terminal: through `shell`, `login` when the user's shell environment isn't in its `env`
/// already ([`super::shell_env`]). Unless `interactive`, its stdin is closed: a command that reads it by mistake
/// (`grep x $empty`) ends instead of waiting for someone to type. Programs that ask through the terminal itself
/// (`sudo`, `ssh`) still can.
#[must_use]
pub fn argv(shell: &str, login: bool, command: &str, interactive: bool) -> Vec<String> {
    let mut argv: Vec<String> = Vec::new();
    if !interactive {
        // By /bin/sh, so it works whatever the user's shell is.
        argv.extend(["/bin/sh", "-c", "exec \"$0\" \"$@\" </dev/null"].map(String::from));
    }
    argv.push(shell.to_owned());
    argv.extend(options(shell, login).iter().map(|o| (*o).to_owned()));
    argv.push(command.to_owned());
    argv
}
/// What `shell` takes before a command. zsh drops a whole command over a glob that matches nothing; as in sh and
/// bash, the pattern is passed on instead.
fn options(shell: &str, login: bool) -> &'static [&'static str] {
    match (shell.rsplit('/').next() == Some("zsh"), login) {
        (true, true) => &["-o", "nonomatch", "-lc"],
        (true, false) => &["-o", "nonomatch", "-c"],
        (false, true) => &["-lc"],
        (false, false) => &["-c"],
    }
}

/// What shells share: background jobs, and the terminal host commands run
/// in when there is one.
#[derive(Clone, Default)]
pub struct Host {
    pub jobs: Arc<Jobs>,
    pub terminals: Option<Arc<dyn Terminals>>,
    pub checks: Arc<Checks>,
}
pub struct Shell {
    spec: ToolSpec,
    host: Host,
    background_after: Duration,
}
pub struct Job {
    spec: ToolSpec,
    jobs: Arc<Jobs>,
}
impl Default for Shell {
    fn default() -> Self {
        Self::new(Arc::new(Jobs::default()))
    }
}
impl Shell {
    pub fn new(jobs: Arc<Jobs>) -> Self {
        Self::with(Host { jobs, ..Host::default() })
    }
    pub fn with(host: Host) -> Self {
        let spec = spec(
            "shell",
            "Run a command through $SHELL with the environment of the user's own terminal (their PATH; fallback /bin/sh -c) and return its exit code and output. For running programs: git, builds, tests, scripts. Not for working on files: read with read, look for text or files with search and glob, change files with the edit tools (they take absolute paths too, so also in another checkout or worktree) rather than sed -i, heredocs or python scripts; a script is right only for a mechanical change across many files. It starts in the working directory (or cwd): use paths relative to it and don't cd into it; to run elsewhere, pass cwd. Stdin is closed; interactive:true gives it a terminal's when it must ask on stdin (a y/N question): it then returns waiting_for_input with the screen and a job_id; answer with terminal_send to its block_id or let the user type. sudo and ssh passwords work without it. A command still running after 30 s moves to the background by itself: the call returns `Started <job_id>` and the result arrives as a message when it exits, starting a turn if you are idle. Use background:true to skip that wait when you know it takes long: test suites, builds, installs, deploys, and waiting for something (`gh run watch`, a loop polling until a server answers). Meanwhile do other work, or end your turn when nothing else is left; never wait for it with sleep, a polling loop or job, and don't run it again. The user can also detach a command. timeout_ms kills it after that long, in the background too (default: 30 minutes once moved to the background, none with background:true). What a command leaves running when it exits is stopped: no nohup or &. For tests, typechecks and lints set check: targeted for what covers your change (a file, a filter, one package), full for a whole suite; full ones wait their turn (two run at once on this machine), and one that already passed on exactly the same files, in any session, returns that result instead of running (rerun:true runs it). Not for commands whose effects or built files you need. Use service:true for what never exits on its own (dev servers, file watchers). Long output keeps its head and tail; the full text goes to a file.",
            json!({"command":{"type":"string"},"cwd":{"type":"string","description":"Relative to the working directory; default: the working directory"},"timeout_ms":{"type":"integer","minimum":1},"background":{"type":"boolean"},"service":{"type":"boolean","description":"It never exits by itself (a dev server, a watcher): it runs in the background until it is stopped, and nothing waits for it"},"interactive":{"type":"boolean","description":"Keep stdin open, for a command that asks on it"},"check":{"type":"string","enum":["targeted","full"],"description":"It is a check: only whether it passes matters"},"rerun":{"type":"boolean","description":"Run a check again though it passed on the same files"}}),
            &["command"],
            Effects::PROCESS,
        );
        Self { host, spec, background_after: BACKGROUND_AFTER }
    }
    /// How long a foreground command keeps its call waiting before it moves to the background.
    #[must_use]
    pub fn background_after(mut self, after: Duration) -> Self {
        self.background_after = after;
        self
    }
    /// Until the user detaches the call (`true`), or it has run long enough to move to the background by itself
    /// (`false`): only with a mailbox its result can arrive through.
    async fn moved(&self, detach: &CancellationToken, cx: &ToolCx) -> bool {
        tokio::select! {
            biased;
            () = detach.cancelled() => true,
            () = tokio::time::sleep(self.background_after), if cx.mailbox.is_some() => false,
        }
    }
}
impl Job {
    pub fn new(jobs: Arc<Jobs>) -> Self {
        Self {
            jobs,
            spec: spec(
                "job",
                "Inspect or stop a background job: a shell command or a media generation (its result also arrives as a message when it ends). status reports completion (and a generation's progress) reports completion; output returns bounded output plus a full spill path; kill stops it. Completed jobs expire after five minutes and are removed when output is read. At most 64 jobs are retained.",
                json!({"job_id":{"type":"string"},"operation":{"type":"string","enum":["status","output","kill"]}}),
                &["job_id", "operation"],
                Effects::PROCESS,
            ),
        }
    }
}
/// Short read-only commands (`git status`, `ls`, `cat`): pipes run them even
/// with a terminal host, where a block costs more than they take (§6.2).
#[must_use]
pub fn quick(command: &str) -> bool {
    if command.contains(['>', '`', '\n', '\\']) || command.contains("$(") || command.trim().is_empty() {
        return false;
    }
    command.split(['|', ';', '&']).map(str::trim).filter(|s| !s.is_empty()).all(|segment| {
        let mut words = segment.split_whitespace();
        match words.next().unwrap_or_default() {
            "git" => matches!(
                words.next(),
                Some("status" | "diff" | "log" | "show" | "branch" | "rev-parse" | "ls-files" | "grep" | "blame" | "describe" | "shortlog")
            ),
            "find" => !["-exec", "-delete", "-ok", "-fprint"].iter().any(|a| segment.contains(a)),
            "sed" => !segment.contains("-i"),
            "tail" => !segment.contains(" -f") && !segment.contains(" -F"),
            "ls" | "cat" | "head" | "wc" | "pwd" | "echo" | "printf" | "rg" | "grep" | "which" | "file" | "stat" | "date" | "whoami" | "uname"
            | "basename" | "dirname" | "realpath" | "readlink" | "tree" | "du" | "df" | "cut" | "sort" | "uniq" | "tr" | "nl" | "diff" | "cmp"
            | "jq" | "true" | "false" | "test" | "[" => true,
            _ => false,
        }
    })
}
#[async_trait::async_trait]
impl Tool for Shell {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }
    async fn call(&self, input: Value, cx: ToolCx) -> Result<ToolOutput, ToolError> {
        crate::policy::validate_prepared(&input, &cx)?;
        let command = string(&input, "command")?.to_owned();
        let service = input.get("service").and_then(Value::as_bool).unwrap_or(false);
        let mut check = None;
        if let Some(kind) = Kind::of(&input)? {
            if service {
                return Err(ToolError::invalid("a check exits by itself: give check or service, not both"));
            }
            let slot = if kind == Kind::Full { self.host.checks.slot() } else { None };
            let queued = kind == Kind::Full && slot.is_none();
            let mut begun = self.host.begin(&input, &command, &cx).await?;
            if let Some(output) = begun.reused().filter(|_| !rerun(&input)) {
                return Ok(output);
            }
            begun.slot = slot;
            if queued && cx.mailbox.is_some() {
                return self.queue(input, command, cx).await;
            }
            if queued {
                begun.slot = Some(self.host.checks.wait().await?);
            }
            check = Some(begun);
        }
        let full = check.as_ref().is_some_and(|c| c.slot.is_some());
        let terminal = self.host.terminal(&input, &command, &cx, &mut check).await?;
        // Clients show the block (`block:<id>`) while the call runs.
        if let Some(terminal) = &terminal {
            cx.progress(Some(format!("block:{}", terminal.id())), None);
        }
        if service || input.get("background").and_then(Value::as_bool).unwrap_or(false) {
            // A full check gives its slot back some time.
            let explicit = input.get("timeout_ms").and_then(Value::as_u64).map(Duration::from_millis).or(full.then_some(CHECK_TIMEOUT));
            let block = terminal.as_ref().map(|t| t.id().to_owned());
            let host = terminal.as_ref().map_or(String::new(), |t| t.host().to_owned());
            let id = self
                .spawn_job(command, cx.clone(), terminal.clone(), move |cx, state| async move {
                    match terminal {
                        Some(terminal) => watch(terminal.as_ref(), &cx, explicit, true).await,
                        None => run(input, cx, Some(state), Opts { timeout: explicit, check, ..Opts::default() }).await,
                    }
                })
                .await?;
            let mut metadata = json!({"job_id": id, "background": true});
            if service {
                self.host.jobs.mark_service(&id).await;
                metadata["service"] = json!(true);
            }
            let place = block.as_ref().map(|b| format!(" in block {b}")).unwrap_or_default();
            if let Some(block) = block {
                metadata["block_id"] = json!(block);
            }
            let text = if service {
                format!("Started {id}{place}; it runs until it is stopped (job kill). A message arrives only if it exits by itself.")
            } else {
                format!("Started {id}{place}; its result arrives as a message when it exits.")
            };
            return Ok(hosted(ToolOutput::text(text).with_metadata(metadata), &host));
        }
        // Until it returns, the user can detach it (`Jobs::detach`): it runs on as a job.
        let detach = Detachable::new(&self.host.jobs, &cx);
        let Some(terminal) = terminal else { return self.foreground(input, command, cx, detach, check).await };
        let explicit = input.get("timeout_ms").and_then(Value::as_u64).map(Duration::from_millis);
        let timeout = explicit.unwrap_or(DEFAULT_TIMEOUT);
        let started = Instant::now();
        let mut sent = 0;
        let mut last = String::new();
        let progress = cx.clone();
        let mut screen = move |s: &str| progress_screen(&progress, &mut last, &mut sent, s);
        let finished = tokio::select! {
            () = cx.cancel.cancelled() => return stopped(terminal.as_ref(), &cx, ToolErrorKind::Cancelled).await,
            () = tokio::time::sleep(timeout) => return stopped(terminal.as_ref(), &cx, ToolErrorKind::Timeout).await,
            by_user = self.moved(&detach.token, &cx) => {
                drop(detach);
                // An explicit timeout still applies to what is left of it; the default one does not.
                let left = explicit.map(|t| t.saturating_sub(started.elapsed())).or_else(|| (!by_user).then_some(BACKGROUND_TIMEOUT));
                let block = terminal.id().to_owned();
                let host = terminal.host().to_owned();
                let id = self
                    .spawn_job(command, cx.clone(), Some(terminal.clone()), move |cx, _| async move { watch(terminal.as_ref(), &cx, left, true).await })
                    .await?;
                return Ok(hosted(detached(&id, Some(&block), by_user), &host));
            }
            finished = terminal.wait(true, &mut screen) => finished?,
        };
        drop(detach);
        match finished {
            Finished::Exited { code, text } => exited(terminal.id(), code, &text, &cx).await,
            Finished::Closed => closed(terminal.id(), &cx).await,
            Finished::Waiting { screen } => {
                // The user (or terminal_send) answers; the result arrives later.
                let block = terminal.id().to_owned();
                let host = terminal.host().to_owned();
                let id =
                    self.spawn_job(command, cx.clone(), Some(terminal.clone()), move |cx, _| async move {
                        watch(terminal.as_ref(), &cx, None, false).await
                    })
                    .await?;
                let text = format!(
                    "waiting_for_input: the command waits for input (job {id}). Answer with terminal_send to block {block}, or ask the user to open it and type; its result arrives as a message when it exits.\n{screen}"
                );
                Ok(hosted(ToolOutput::text(text).with_metadata(json!({"status":"waiting_for_input","job_id":id,"block_id":block})), &host))
            }
        }
    }
}
impl Shell {
    /// A full check while the slots are taken: a job that waits for one, then runs it.
    async fn queue(&self, input: Value, command: String, cx: ToolCx) -> Result<ToolOutput, ToolError> {
        let (host, text) = (self.host.clone(), command.clone());
        let id = self
            .spawn_job(command, cx, None, move |cx, state| async move {
                cx.progress(Some("Waiting for other full checks".into()), None);
                let slot = tokio::select! {
                    () = cx.cancel.cancelled() => return Ok(mark(ToolOutput::text(""), json!(ToolErrorKind::Cancelled))),
                    slot = host.checks.wait() => slot?,
                };
                // The files as they are now; another session may have run it on them meanwhile.
                let mut check = host.begin(&input, &text, &cx).await?;
                if let Some(output) = check.reused().filter(|_| !rerun(&input)) {
                    return Ok(output);
                }
                check.slot = Some(slot);
                cx.progress(Some("Running".into()), None);
                let mut check = Some(check);
                let timeout = Some(input.get("timeout_ms").and_then(Value::as_u64).map_or(CHECK_TIMEOUT, Duration::from_millis));
                match host.terminal(&input, &text, &cx, &mut check).await? {
                    Some(terminal) => {
                        state.lock().await.set_block(terminal.id());
                        watch(terminal.as_ref(), &cx, timeout, true).await
                    }
                    None => run(input, cx, Some(state), Opts { timeout, check, ..Opts::default() }).await,
                }
            })
            .await?;
        let text = format!(
            "Queued {id}: other full checks are running, so it waits its turn. Its result arrives as a message when it exits; don't wait for it or run it again. Do other work, or end your turn if nothing else is left."
        );
        Ok(ToolOutput::text(text).with_metadata(json!({"job_id": id, "background": true, "queued": true})))
    }
    /// Register a job running `work`, whose result is delivered to the
    /// calling session when it ends.
    async fn spawn_job<F, Fut>(&self, command: String, cx: ToolCx, terminal: Option<Arc<dyn Terminal>>, work: F) -> Result<String, ToolError>
    where
        F: FnOnce(ToolCx, Arc<Mutex<JobState>>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<ToolOutput, ToolError>> + Send + 'static,
    {
        let id = self.host.jobs.next_id();
        self.host.spawn(id.clone(), None, command, cx, terminal, work).await?;
        Ok(id)
    }
}
/// A shell job's report ([`report`]).
fn reporter(command: String, block: Option<String>) -> Report {
    Box::new(move |id, result| report(id, &command, block.as_deref(), result))
}
/// A terminal job started before a restart (from its call: id, block and host in its metadata).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resumed {
    pub job_id: String,
    pub command: String,
    pub block_id: String,
    pub host: String,
    /// Unix milliseconds.
    pub started_at: i64,
    /// What is left of an explicit timeout.
    pub timeout: Option<Duration>,
    /// Report a prompt once (it was not `waiting_for_input` already).
    pub prompt: bool,
    /// It was started with `service`.
    pub service: bool,
}
/// What the description says about commands that never exit, and what it says where `terminal_open` is offered.
const SERVICES: &str = "Use service:true for what never exits on its own (dev servers, file watchers).";
const TERMINALS: &str = "Use terminal_open for what never exits on its own (dev servers, file watchers) or what you drive interactively.";
/// The tool's `description` where `terminal_open` is offered too.
#[must_use]
pub fn with_terminals(description: &str) -> String {
    description.replace(SERVICES, TERMINALS)
}
fn rerun(input: &Value) -> bool {
    input.get("rerun").and_then(Value::as_bool).unwrap_or(false)
}
/// Where the command of `input` runs.
fn place(input: &Value, cx: &ToolCx) -> Result<std::path::PathBuf, ToolError> {
    Ok(crate::policy::resolve_path(&cx.cwd, &cx.project_root, input.get("cwd").and_then(Value::as_str).unwrap_or("."))?.path)
}
/// A check in a terminal: it gives back its slot, and a pass is remembered, as soon as it exits.
struct Checked {
    terminal: Arc<dyn Terminal>,
    check: std::sync::Mutex<Option<Check>>,
}
impl Checked {
    fn take(&self) -> Option<Check> {
        self.check.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
    }
}
#[async_trait::async_trait]
impl Terminal for Checked {
    fn id(&self) -> &str {
        self.terminal.id()
    }
    fn host(&self) -> &str {
        self.terminal.host()
    }
    async fn wait(&self, prompt: bool, screen: &mut (dyn for<'s> FnMut(&'s str) + Send)) -> Result<Finished, ToolError> {
        let finished = self.terminal.wait(prompt, screen).await;
        if let Ok(Finished::Exited { code: Some(0), text }) = &finished {
            if let Some(check) = self.take() {
                check.passed(text);
            }
        } else if !matches!(finished, Ok(Finished::Waiting { .. })) {
            self.take();
        }
        finished
    }
    async fn stop(&self) -> Result<String, ToolError> {
        let text = self.terminal.stop().await;
        self.take();
        text
    }
}
impl Host {
    /// `command` as a check on the files as they are now.
    async fn begin(&self, input: &Value, command: &str, cx: &ToolCx) -> Result<Check, ToolError> {
        Ok(self.checks.begin(command, &place(input, cx)?).await)
    }
    /// Start `command` in the terminal host, which then holds `check`; `None`: pipes run it.
    async fn terminal(&self, input: &Value, command: &str, cx: &ToolCx, check: &mut Option<Check>) -> Result<Option<Arc<dyn Terminal>>, ToolError> {
        let interactive = input.get("interactive").and_then(Value::as_bool).unwrap_or(false);
        let Some(terminals) = self.terminals.as_ref().filter(|_| interactive || !quick(command)) else { return Ok(None) };
        let cwd = place(input, cx)?;
        let user = super::shell_env::user_env().await;
        let env: Vec<(&str, &str)> = user.iter().flat_map(|u| u.iter().map(|(k, v)| (k.as_str(), v.as_str()))).chain(ENV).collect();
        let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/sh".into());
        let terminal = terminals.start(command, &argv(&shell, user.is_none(), command, interactive), &cwd, &env, cx).await?;
        Ok(terminal.map(|terminal| match check.take() {
            Some(check) => Arc::new(Checked { terminal, check: std::sync::Mutex::new(Some(check)) }) as Arc<dyn Terminal>,
            None => terminal,
        }))
    }
    /// Watch `job` again when its block is still there ([`Terminals::attach`]): it is listed again and reports
    /// through `cx`'s mailbox as usual. `false` when its block is gone or no terminal host runs here.
    pub async fn resume(&self, job: Resumed, cx: ToolCx) -> Result<bool, ToolError> {
        let Some(terminals) = &self.terminals else { return Ok(false) };
        let Some(terminal) = terminals.attach(&job.block_id, &job.host, &cx).await else { return Ok(false) };
        let (watched, timeout, prompt) = (terminal.clone(), job.timeout, job.prompt);
        let work = move |cx: ToolCx, _| async move { watch(watched.as_ref(), &cx, timeout, prompt).await };
        let id = job.job_id.clone();
        self.spawn(job.job_id, Some(job.started_at), job.command, cx, Some(terminal), work).await?;
        if job.service {
            self.jobs.mark_service(&id).await;
        }
        Ok(true)
    }
    /// Register job `id` running `work`, whose result is delivered to the calling session when it ends.
    async fn spawn<F, Fut>(
        &self,
        id: String,
        started_at: Option<i64>,
        command: String,
        cx: ToolCx,
        terminal: Option<Arc<dyn Terminal>>,
        work: F,
    ) -> Result<(), ToolError>
    where
        F: FnOnce(ToolCx, Arc<Mutex<JobState>>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<ToolOutput, ToolError>> + Send + 'static,
    {
        let block = terminal.as_deref().map(|t| t.id().to_owned());
        let report = reporter(command.clone(), block.clone());
        self.jobs.spawn(id, started_at, &command, JobKind::Shell, block, cx, work, report).await
    }
}
/// `output` with the host its terminal runs in (`metadata.host`), when one can re-attach.
fn hosted(mut output: ToolOutput, host: &str) -> ToolOutput {
    if !host.is_empty() {
        output.metadata["host"] = json!(host);
    }
    output
}
impl Shell {
    /// A foreground command through pipes. It runs in its own task so that
    /// detaching it leaves it running: the call then returns and the task
    /// reports as a job. Until then a cancelled turn, the timeout, or the call
    /// being dropped stops it.
    async fn foreground(&self, input: Value, command: String, cx: ToolCx, detach: Detachable, check: Option<Check>) -> Result<ToolOutput, ToolError> {
        let explicit = input.get("timeout_ms").and_then(Value::as_u64).map(Duration::from_millis);
        let stop = CancellationToken::new();
        let expired = CancellationToken::new();
        let quiet = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(JobState::new(stop.clone(), &command, JobKind::Shell, &cx, None)));
        let (tx, mut rx) = oneshot::channel();
        // The job id once detached; until then the result goes back to the call.
        let slot: Arc<std::sync::Mutex<Slot>> = Arc::new(std::sync::Mutex::new(Slot { job: None, tx: Some(tx) }));
        let mut run_cx = cx.clone();
        run_cx.cancel = stop.clone();
        let opts = Opts { timeout: explicit, expired: Some(expired.clone()), quiet: Some(quiet.clone()), check };
        let (task_slot, task_state, registry, mailbox) = (slot.clone(), state.clone(), Arc::downgrade(&self.host.jobs), cx.mailbox.clone());
        let task_command = command.clone();
        tokio::spawn(async move {
            let result = run(input, run_cx, Some(task_state.clone()), opts).await;
            let id = {
                let mut slot = task_slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                match slot.job.clone() {
                    Some(id) => id,
                    None => {
                        if let Some(tx) = slot.tx.take() {
                            let _ = tx.send(result);
                        }
                        return;
                    }
                }
            };
            finish(registry, id, mailbox.as_deref(), task_state, result, reporter(task_command, None)).await;
        });
        // The call dropped (its turn ended) before it returned: the command stops too.
        let guard = stop.clone().drop_guard();
        let deadline = async {
            match explicit {
                // `run` keeps an explicit timeout, detached or not.
                Some(_) => std::future::pending().await,
                None => tokio::time::sleep(DEFAULT_TIMEOUT).await,
            }
        };
        tokio::pin!(deadline);
        let gone = || ToolError::failed("The command's task ended without a result");
        tokio::select! {
            result = &mut rx => {
                guard.disarm();
                result.map_err(|_| gone())?
            }
            () = cx.cancel.cancelled() => {
                stop.cancel();
                guard.disarm();
                rx.await.map_err(|_| gone())?
            }
            () = &mut deadline => {
                expired.cancel();
                guard.disarm();
                rx.await.map_err(|_| gone())?
            }
            by_user = self.moved(&detach.token, &cx) => {
                let id = self.host.jobs.next_id();
                if let Err(error) = self.host.jobs.insert(&id, state.clone()).await {
                    // No room: it stays in the foreground.
                    cx.progress(None, Some(format!("\n[not detached: {}]\n", error.message)));
                    detach.forget();
                    let result = tokio::select! {
                        result = &mut rx => result,
                        () = cx.cancel.cancelled() => { stop.cancel(); rx.await }
                        () = &mut deadline => { expired.cancel(); rx.await }
                    };
                    guard.disarm();
                    return result.map_err(|_| gone())?;
                }
                let finished = {
                    let mut slot = slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    match rx.try_recv() {
                        Ok(result) => Some(result),
                        Err(_) => {
                            slot.job = Some(id.clone());
                            None
                        }
                    }
                };
                guard.disarm();
                if let Some(result) = finished {
                    // It ended as it was detached: an ordinary result.
                    self.host.jobs.jobs.lock().await.remove(&id);
                    return result;
                }
                quiet.store(true, Ordering::Relaxed);
                if !by_user && explicit.is_none() {
                    tokio::spawn(async move {
                        tokio::time::sleep(BACKGROUND_TIMEOUT).await;
                        expired.cancel();
                    });
                }
                Ok(detached(&id, None, by_user))
            }
        }
    }
}
/// A foreground command that can't move to the background (no mailbox) is stopped after this.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
/// A foreground command moves to the background after this.
const BACKGROUND_AFTER: Duration = Duration::from_secs(30);
/// One that moved by itself, without its own timeout, is stopped after this: nobody chose to leave it running.
const BACKGROUND_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// A full check in the background, without its own timeout, is stopped after this.
const CHECK_TIMEOUT: Duration = Duration::from_secs(60 * 60);
/// What a call returns when its command moved to the background, `by_user` or by itself.
fn detached(id: &str, block: Option<&str>, by_user: bool) -> ToolOutput {
    let place = block.map(|b| format!(" in block {b}")).unwrap_or_default();
    let why =
        if by_user { "the user detached this command and it runs on in the background" } else { "still running, so it moved to the background" };
    let text = format!(
        "Started {id}{place}: {why}. Its result arrives as a message when it exits; don't wait for it or run it again. Do other work, or end your turn if nothing else is left."
    );
    let mut metadata = json!({"job_id": id, "background": true, "detached": by_user});
    if let Some(block) = block {
        metadata["block_id"] = json!(block);
    }
    ToolOutput::text(text).with_metadata(metadata)
}
/// The message a finished job delivers.
fn report(id: &str, command: &str, block: Option<&str>, result: &Result<ToolOutput, ToolError>) -> String {
    let short: String = command.chars().take(120).collect();
    match result {
        Ok(output) => {
            let status = match (&output.metadata["exit_code"], output.metadata["termination"].as_str()) {
                (_, Some(stop)) => format!("was stopped ({stop})"),
                (Value::Number(code), _) => format!("exited with code {code}"),
                _ => "was killed by a signal".into(),
            };
            let block = block.map(|b| format!(" in block {b}")).unwrap_or_default();
            format!("Background shell {id} (`{short}`){block} {status}.\n{}", output.joined_text())
        }
        Err(error) => format!("Background shell {id} (`{short}`) failed: {}", error.message),
    }
}
/// Send screen changes as progress: appended text, else the last line.
fn progress_screen(cx: &ToolCx, last: &mut String, sent: &mut usize, screen: &str) {
    if *sent >= 64 {
        return;
    }
    let delta = match screen.strip_prefix(last.as_str()) {
        Some(added) => added.to_owned(),
        None => format!("\n{}", screen.lines().last().unwrap_or_default()),
    };
    screen.clone_into(last);
    if !delta.trim().is_empty() {
        let mut end = delta.len().min(8192);
        while !delta.is_char_boundary(end) {
            end -= 1;
        }
        cx.progress(None, Some(delta[..end].to_owned()));
        *sent += 1;
    }
}
/// A background or answered command in a terminal: until it exits, is
/// stopped (`cx.cancel`) or times out; a prompt (with `prompt`) is delivered
/// as a notice once, then it waits on.
async fn watch(terminal: &dyn Terminal, cx: &ToolCx, timeout: Option<Duration>, mut prompt: bool) -> Result<ToolOutput, ToolError> {
    let deadline = async {
        match timeout {
            Some(timeout) => tokio::time::sleep(timeout).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(deadline);
    let mut ignore = |_: &str| {};
    loop {
        let finished = tokio::select! {
            () = cx.cancel.cancelled() => return stopped(terminal, cx, ToolErrorKind::Cancelled).await,
            () = &mut deadline => return stopped(terminal, cx, ToolErrorKind::Timeout).await,
            finished = terminal.wait(prompt, &mut ignore) => finished?,
        };
        match finished {
            Finished::Exited { code, text } => return exited(terminal.id(), code, &text, cx).await,
            Finished::Closed => return closed(terminal.id(), cx).await,
            Finished::Waiting { screen } => {
                prompt = false;
                if let Some(mailbox) = &cx.mailbox {
                    mailbox.deliver(format!(
                        "A background command in block {} waits for input; answer with terminal_send or ask the user to open it.\n{screen}",
                        terminal.id()
                    ));
                }
            }
        }
    }
}
/// The result of a command that ran in terminal block `block`: the same
/// shape as through pipes.
async fn exited(block: &str, code: Option<i32>, text: &str, cx: &ToolCx) -> Result<ToolOutput, ToolError> {
    let mut capture = Capture::new(cx)?;
    capture.push(text).await?;
    let mut result = capture.finish(cx).await?;
    result.metadata["block_id"] = json!(block);
    result.metadata["exit_code"] = json!(code);
    result.is_error = code != Some(0);
    if result.is_error {
        result.content.retain(|p| !matches!(p, OutputPart::Text { text } if text.is_empty()));
        result.content.push(OutputPart::Text { text: code.map_or_else(|| "[killed by signal]".into(), |c| format!("[exit code {c}]")) });
    }
    Ok(result)
}
/// Stop a command in a terminal: its text so far, marked like pipes'.
async fn stopped(terminal: &dyn Terminal, cx: &ToolCx, kind: ToolErrorKind) -> Result<ToolOutput, ToolError> {
    let text = terminal.stop().await?;
    Ok(mark(exited(terminal.id(), None, &text, cx).await?, json!(kind)))
}
/// A command whose block the user closed.
async fn closed(block: &str, cx: &ToolCx) -> Result<ToolOutput, ToolError> {
    Ok(mark(exited(block, None, "", cx).await?, json!("closed")))
}
fn mark(mut result: ToolOutput, termination: Value) -> ToolOutput {
    result.metadata["termination"] = termination;
    result.content.pop();
    result.content.push(OutputPart::Text { text: format!("[stopped: {}]", result.metadata["termination"].as_str().unwrap_or("stopped")) });
    result
}
#[async_trait::async_trait]
impl Tool for Job {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }
    async fn call(&self, input: Value, _cx: ToolCx) -> Result<ToolOutput, ToolError> {
        let id = string(&input, "job_id")?;
        let state = self.jobs.jobs.lock().await.get(id).cloned().ok_or_else(|| ToolError::new(ToolErrorKind::NotFound, "Unknown job_id"))?;
        let state = state.lock().await;
        match string(&input, "operation")? {
            "kill" => {
                state.cancel.cancel();
                drop(state);
                self.jobs.jobs.lock().await.remove(id);
                Ok(ToolOutput::text("Cancellation requested"))
            }
            "output" => {
                let completed = state.result.is_some();
                let output = state.result.clone().unwrap_or_else(|| Ok(state.output.clone()));
                drop(state);
                if completed {
                    self.jobs.jobs.lock().await.remove(id);
                }
                output
            }
            "status" => {
                let progress = state.progress().filter(|_| state.result.is_none());
                let text = progress
                    .as_ref()
                    .map_or_else(|| (if state.result.is_some() { "completed" } else { "running" }).to_owned(), |p| format!("running: {p}"));
                let mut metadata = json!({"job_id":id,"completed":state.result.is_some(),"result":state.result.as_ref().map(|r|match r{Ok(o)=>json!({"is_error":o.is_error,"metadata":o.metadata}),Err(e)=>json!({"error":e})})});
                if let Some(progress) = progress {
                    metadata["progress"] = json!(progress);
                }
                Ok(ToolOutput::text(text).with_metadata(metadata))
            }
            _ => Err(ToolError::invalid("operation must be status, output, or kill")),
        }
    }
}
struct Group(u32);
impl Group {
    fn kill(&self) {
        unsafe {
            libc::kill(-(self.0 as i32), libc::SIGKILL);
        }
    }
}
impl Drop for Group {
    fn drop(&mut self) {
        self.kill();
    }
}
#[derive(Default)]
struct Decoder {
    pending: Vec<u8>,
}
impl Decoder {
    fn decode(&mut self, bytes: &[u8], eof: bool) -> String {
        self.pending.extend_from_slice(bytes);
        let mut output = String::new();
        let mut consumed = 0;
        while consumed < self.pending.len() {
            match std::str::from_utf8(&self.pending[consumed..]) {
                Ok(text) => {
                    output.push_str(text);
                    consumed = self.pending.len();
                }
                Err(error) => {
                    let end = consumed + error.valid_up_to();
                    output.push_str(std::str::from_utf8(&self.pending[consumed..end]).expect("valid UTF-8 prefix"));
                    consumed = end;
                    if let Some(len) = error.error_len() {
                        output.push('\u{fffd}');
                        consumed += len;
                    } else if eof {
                        output.push('\u{fffd}');
                        consumed = self.pending.len();
                    } else {
                        break;
                    }
                }
            }
        }
        self.pending.drain(..consumed);
        output
    }
}
async fn pump<R: tokio::io::AsyncRead + Unpin>(mut reader: R, tx: mpsc::Sender<String>) {
    let mut buf = [0; 8192];
    let mut decoder = Decoder::default();
    loop {
        let n = reader.read(&mut buf).await.unwrap_or(0);
        let text = decoder.decode(&buf[..n], n == 0);
        if !text.is_empty() && tx.send(text).await.is_err() {
            break;
        }
        if n == 0 {
            break;
        }
    }
}
/// How long a finished command's pipes may stay open without output before they are given up on.
const DRAIN_QUIET: Duration = Duration::from_millis(300);
/// And with output (a program it left behind keeps printing).
const DRAIN_LIMIT: Duration = Duration::from_secs(3);
/// How `run` ends besides the command exiting.
#[derive(Default)]
struct Opts {
    /// Killed after this long (`None`: runs until it ends or is cancelled).
    timeout: Option<Duration>,
    /// Killed as timed out when this is cancelled (the foreground default timeout).
    expired: Option<CancellationToken>,
    /// No more progress once set (the call was detached and has returned).
    quiet: Option<Arc<AtomicBool>>,
    /// It is a check: a pass is remembered.
    check: Option<Check>,
}
async fn run(input: Value, cx: ToolCx, job: Option<Arc<Mutex<JobState>>>, opts: Opts) -> Result<ToolOutput, ToolError> {
    crate::policy::validate_prepared(&input, &cx)?;
    let mut capture = Capture::new(&cx)?;
    let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty());
    // The user's interactive setup (their PATH above all), resolved once; without it, their login files.
    let user = super::shell_env::user_env().await;
    let mut cmd = tokio::process::Command::new(shell.as_deref().unwrap_or("/bin/sh"));
    cmd.args(options(shell.as_deref().unwrap_or("/bin/sh"), shell.is_some() && user.is_none())).arg(string(&input, "command")?);
    if let Some(user) = &user {
        cmd.envs(user.iter().map(|(k, v)| (k, v)));
    }
    let cwd = crate::policy::resolve_path(&cx.cwd, &cx.project_root, input.get("cwd").and_then(Value::as_str).unwrap_or("."))?.path;
    cmd.current_dir(cwd).envs(ENV).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    // A terminal's program resume token (OSC 7577) that otto inherited is
    // not for the commands an agent runs: they could register a command the
    // terminal later runs as the user.
    cmd.env_remove("OSC7577_TOKEN");
    cmd.process_group(0);
    let mut child = cmd.spawn().map_err(io)?;
    let group = Group(child.id().ok_or_else(|| ToolError::failed("Missing process id"))?);
    let (tx, mut rx) = mpsc::channel(8);
    let stdout = child.stdout.take().ok_or_else(|| ToolError::failed("Missing stdout"))?;
    let stderr = child.stderr.take().ok_or_else(|| ToolError::failed("Missing stderr"))?;
    let out = tokio::spawn(pump(stdout, tx.clone()));
    let err = tokio::spawn(pump(stderr, tx));
    let timeout = async {
        match opts.timeout {
            Some(timeout) => tokio::time::sleep(timeout).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(timeout);
    let expired = opts.expired.unwrap_or_default();
    let quiet = opts.quiet.unwrap_or_default();
    let mut status = None;
    let mut streams_done = false;
    let mut stopped = None;
    // Once it exits, what it printed is read out; a program it left behind that holds the pipes open is not waited for.
    let mut exited_at: Option<Instant> = None;
    let mut last_output = Instant::now();
    let mut left_behind = false;
    let mut last_progress = Instant::now().checked_sub(Duration::from_secs(1)).expect("clock");
    let mut progress_count = 0;
    while status.is_none() || !streams_done {
        tokio::select! {
            () = cx.cancel.cancelled() => { stopped = Some(ToolErrorKind::Cancelled); break; },
            () = &mut timeout => { stopped = Some(ToolErrorKind::Timeout); break; },
            () = expired.cancelled() => { stopped = Some(ToolErrorKind::Timeout); break; },
            result = child.wait(), if status.is_none() => { status = Some(result.map_err(io)?); exited_at = Some(Instant::now()); },
            () = tokio::time::sleep(Duration::from_millis(50)), if exited_at.is_some() => {
                if last_output.max(exited_at.expect("set")).elapsed() >= DRAIN_QUIET || exited_at.expect("set").elapsed() >= DRAIN_LIMIT {
                    left_behind = true;
                    break;
                }
            }
            chunk = rx.recv(), if !streams_done => {
                if let Some(chunk) = chunk {
                    last_output = Instant::now();
                    capture.push(&chunk).await?;
                    if last_progress.elapsed() >= Duration::from_millis(100) {
                        if progress_count < 64 && !quiet.load(Ordering::Relaxed) {
                            let mut end = chunk.len().min(8192); while !chunk.is_char_boundary(end) { end -= 1; }
                            cx.progress(None,Some(chunk[..end].to_owned())); progress_count += 1;
                        }
                        if let Some(job) = &job { job.lock().await.output = capture.snapshot(&cx)?; }
                        last_progress = Instant::now();
                    }
                } else { streams_done = true; }
            }
        }
    }
    if stopped.is_some() {
        group.kill();
        let _ = child.wait().await;
        let drain = async {
            while let Some(chunk) = rx.recv().await {
                capture.push(&chunk).await?;
            }
            Ok::<_, ToolError>(())
        };
        if let Ok(result) = tokio::time::timeout(Duration::from_secs(1), drain).await {
            result?;
        }
    }
    out.abort();
    err.abort();
    let mut result = capture.finish(&cx).await?;
    result.metadata["progress_chunks"] = json!(progress_count);
    let note = if let Some(kind) = stopped {
        result.is_error = true;
        result.metadata["exit_code"] = Value::Null;
        result.metadata["termination"] = json!(kind);
        Some(format!("[stopped: {}]", result.metadata["termination"].as_str().unwrap_or("stopped")))
    } else {
        let status = status.ok_or_else(|| ToolError::failed("Missing exit status"))?;
        result.is_error = !status.success();
        result.metadata["exit_code"] = json!(status.code());
        if left_behind {
            result.content.push(OutputPart::Text {
                text: "[it left a program running, which was stopped; run that with background:true, or service:true if it never exits]".into(),
            });
        }
        if let Some(check) = opts.check.filter(|_| status.success()) {
            check.passed(&result.joined_text());
        }
        result.is_error.then(|| status.code().map_or_else(|| "[killed by signal]".into(), |c| format!("[exit code {c}]")))
    };
    if let Some(note) = note {
        result.content.retain(|p| !matches!(p, OutputPart::Text { text } if text.is_empty()));
        result.content.push(OutputPart::Text { text: note });
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::{MAX_JOBS, expire};
    #[tokio::test]
    async fn job_cap_expiration_and_kill_removal() {
        let jobs = Arc::new(Jobs::default());
        for i in 0..MAX_JOBS {
            jobs.jobs.lock().await.insert(
                format!("retained-{i}"),
                Arc::new(Mutex::new(JobState::new(CancellationToken::new(), "true", JobKind::Shell, &ToolCx::new("c", "."), None))),
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let cx = ToolCx::new("cap", dir.path());
        let shell = Shell::new(jobs.clone());
        assert!(shell.call(json!({"command":"true","background":true}), cx.clone()).await.unwrap_err().message.contains("Job limit"));
        expire(Arc::downgrade(&jobs), "retained-0".into(), Duration::from_millis(1)).await;
        assert_eq!(jobs.jobs.lock().await.len(), MAX_JOBS - 1);
        let job = Job::new(jobs.clone());
        job.call(json!({"job_id":"retained-1","operation":"kill"}), cx).await.unwrap();
        assert_eq!(jobs.jobs.lock().await.len(), MAX_JOBS - 2);
        // A finished job gives its place to a new one.
        jobs.jobs.lock().await.get("retained-2").unwrap().lock().await.result = Some(Ok(ToolOutput::text("done")));
        for i in 0..3 {
            jobs.insert(
                &format!("new-{i}"),
                Arc::new(Mutex::new(JobState::new(CancellationToken::new(), "x", JobKind::Shell, &ToolCx::new("c", "."), None))),
            )
            .await
            .unwrap();
        }
        assert!(!jobs.jobs.lock().await.contains_key("retained-2"));
    }
    #[test]
    fn decoder_retains_only_incomplete_suffix() {
        let mut decoder = Decoder::default();
        assert_eq!(decoder.decode(&[0xe2], false), "");
        assert_eq!(decoder.pending.len(), 1);
        assert_eq!(decoder.decode(&[0x82, 0xac], false), "€");
        assert!(decoder.pending.is_empty());
        assert_eq!(decoder.decode(&[0xff, b'a', 0xf0], false), "�a");
        assert_eq!(decoder.pending.len(), 1);
        assert_eq!(decoder.decode(&[], true), "�");
        assert!(decoder.pending.is_empty());
    }
    #[test]
    fn quick_read_only_commands_skip_blocks() {
        for command in ["git status", "git diff --stat && git log -3", "ls -la src | head", "rg -n foo crates", "cat a; wc -l b", "find . -name x"] {
            assert!(quick(command), "{command}");
        }
        for command in
            ["cargo test", "git commit -m x", "echo hi > f", "sudo ls", "find . -delete", "sed -i s/a/b/ f", "tail -f log", "ls $(pwd)", "npm i", ""]
        {
            assert!(!quick(command), "{command}");
        }
    }
    #[test]
    fn commands_run_with_stdin_closed_unless_interactive() {
        assert_eq!(argv("/bin/zsh", false, "ls", true), ["/bin/zsh", "-o", "nonomatch", "-c", "ls"]);
        assert_eq!(argv("/bin/bash", true, "ls", true), ["/bin/bash", "-lc", "ls"]);
        for shell in ["/bin/sh", "/bin/zsh", "/bin/bash"].into_iter().filter(|s| std::path::Path::new(s).exists()) {
            let argv = argv(shell, false, "cat; echo \"$1|done\" /nothing-here-*", false);
            // Even with an open stdin of its own.
            let out = std::process::Command::new(&argv[0]).args(&argv[1..]).stdin(Stdio::piped()).output().unwrap();
            assert_eq!(String::from_utf8_lossy(&out.stdout), "|done /nothing-here-*\n", "{shell}");
        }
    }
    #[test]
    fn reports_say_how_a_job_ended() {
        let mut output = ToolOutput::text("ok").with_metadata(json!({"exit_code": 0}));
        assert_eq!(
            report("job-1", "cargo test", Some("b1"), &Ok(output.clone())),
            "Background shell job-1 (`cargo test`) in block b1 exited with code 0.\nok"
        );
        output.metadata["termination"] = json!("cancelled");
        assert!(report("job-1", "x", None, &Ok(output)).contains("was stopped (cancelled)"));
        assert!(report("job-2", "x", None, &Err(ToolError::failed("boom"))).ends_with("failed: boom"));
    }
}
