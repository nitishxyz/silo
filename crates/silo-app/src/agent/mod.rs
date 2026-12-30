//! Agent block: one otto session shown as a chat (`docs/AGENT_BLOCK.md`).
//!
//! Contract with the workspace wiring: [`AgentPane::new`], [`AgentPane::show`],
//! [`AgentPane::focus_composer`], [`AgentPaneEvent`], `focus`, `block_id`.
//! `focus` tracks the whole pane; the composer and the pane's fields are
//! children of it, so "the pane is focused" is `focus.contains_focused(..)`.
//! ⌘J (with focus in the pane) opens the session switcher.

mod attach;
pub(crate) mod audio;
pub(crate) mod av;
mod branch;
pub(crate) mod client;
pub(crate) mod editor;
mod form_card;
mod header;
mod jobs;
pub(crate) mod markdown;
mod markdown_view;
pub(crate) mod media;
pub(crate) mod media_setup;
pub(crate) mod mention;
mod partial_json;
mod pill_input;
mod plan;
mod relocate;
mod rename;
mod reveal;
pub(crate) mod ring;
mod rows;
mod scroll;
mod select;
pub(crate) mod settings;
mod settings_agents;
mod settings_mcp;
mod signin;
mod skills;
pub(crate) mod studio_link;
mod subagents;
pub(crate) mod svg;
pub(crate) mod transcript;
mod usage;
pub(crate) mod view;
mod viewer;

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    time::{Duration, Instant},
};

use gpui::{
    AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, IntoElement, KeyDownEvent, ListAlignment, ListState, Render,
    Subscription, Task, Window, px,
};
use otto_client::{ClientError, Connection, FollowerState, SessionCreateOptions, SessionFollower};
use otto_proto::{ApprovalDecision, ApprovalMode, Delivery, Effort, InputPart, Method, ProjectInfo, SessionInfo, TurnStatus};
use silo_client::transport::tunnel::TunnelErrCode;

/// A video frame as gpui draws it (the Studio viewer's too).
pub(crate) use crate::media_viewer::surface as video_surface;
use crate::text_field::{FieldEvent, TextField};
use attach::{Attachment, upload};
use client::Catalog;
use editor::{Editor, EditorEvent, Nav};
pub(crate) use markdown_view::MarkdownView;
use signin::SignIn;
pub(crate) use transcript::Summary;
use transcript::{Row, Times, Todo};
pub(crate) use view::provider_name;

/// Turn state of the shown session, reported to the server as `block.report`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentStatus {
    Idle,
    Working,
    /// A pending approval (`permission`) or question (`question`).
    Blocked {
        question: bool,
    },
    /// The turn is over but commands or sub-agents it left running will start the next one: not finished yet.
    Waiting,
    Done,
    Error,
}

pub enum AgentPaneEvent {
    /// Clicked or focused: becomes the active pane.
    Activated,
    /// The user picked or started a session, or its title changed: `agent.set`.
    Session {
        session_id: String,
        title: String,
    },
    /// The user moved the block to another folder (`agent.set` `cwd`): it shows a new session there.
    Project {
        cwd: String,
    },
    /// The shown session moved to another folder (`session.update {folder}`): the block goes along with it.
    Moved {
        cwd: String,
        session_id: String,
        title: String,
    },
    Status(AgentStatus, transcript::Summary),
    /// Jump to a silo block named by a tool call; a parked one is revealed as a float.
    Reveal(String),
    /// Stop a command by closing its block.
    Stop(String),
    /// Show this otto session in its own agent block: the one already showing
    /// it, else a new one split beside this pane (a sub-agent, or its parent).
    OpenSession {
        session_id: String,
        title: String,
    },
    /// [`AgentPane::header_title`] changed: redraw the pane header.
    Header,
    /// Review changes in a Changes block linked to `session` (a turn card's Review, the menu's Review changes).
    Review {
        scope: silo_proto::model::ChangesScope,
        session: String,
    },
    /// Show `canvas` (focusing `node` where it can) in the Studio block of folder `cwd` (a placed result's link).
    OpenCanvas {
        cwd: String,
        canvas: String,
        node: String,
    },
}

/// Entry motion of rows and lines (`docs/AGENT_BLOCK.md` §6).
const ENTER: Duration = Duration::from_millis(320);
/// A finished group stays open this long before it folds.
const FOLD_DELAY: Duration = Duration::from_millis(500);
const FOLD: Duration = Duration::from_millis(320);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Overlay {
    Sessions,
    /// Recent projects, opened from the switcher's project row.
    Projects,
    Models,
    Agents,
    /// Reasoning effort, from the brain.
    Effort,
    Menu,
    /// Slash commands, typed into the composer.
    Slash,
    /// `@` mentions (agents, project paths), typed into the composer.
    Mention,
    /// Limits, context and the session's tokens, from the footer's count or plan ring (`usage.rs`).
    Usage,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlashAct {
    New,
    Sessions,
    Model,
    Agent,
    Effort,
    Mode(ApprovalMode),
    Providers,
    Settings,
    Clear,
    Compact,
    Rename,
}

#[derive(Debug, PartialEq, Eq)]
struct SlashCommand {
    name: &'static str,
    about: &'static str,
    icon: &'static str,
    act: SlashAct,
}

const SLASH: [SlashCommand; 12] = [
    SlashCommand { name: "new", about: "Start a new session", icon: "new-session", act: SlashAct::New },
    SlashCommand { name: "sessions", about: "Switch to another session", icon: "history", act: SlashAct::Sessions },
    SlashCommand { name: "rename", about: "Rename this session (/rename <title>)", icon: "pencil", act: SlashAct::Rename },
    SlashCommand { name: "compact", about: "Summarize the conversation to free context", icon: "unzoom", act: SlashAct::Compact },
    SlashCommand { name: "model", about: "Choose the model", icon: "bot", act: SlashAct::Model },
    SlashCommand { name: "effort", about: "Choose the reasoning effort", icon: "brain", act: SlashAct::Effort },
    SlashCommand { name: "agent", about: "Choose the agent", icon: "agent", act: SlashAct::Agent },
    SlashCommand { name: "mode auto", about: "Run tools without asking", icon: "lock-off", act: SlashAct::Mode(ApprovalMode::Auto) },
    SlashCommand { name: "mode ask", about: "Ask before changes", icon: "lock", act: SlashAct::Mode(ApprovalMode::AskOnEffects) },
    SlashCommand { name: "providers", about: "Connect or disconnect providers", icon: "plug", act: SlashAct::Providers },
    SlashCommand { name: "settings", about: "Otto settings", icon: "settings", act: SlashAct::Settings },
    SlashCommand { name: "clear", about: "Clear the input and start over", icon: "rotate-ccw", act: SlashAct::Clear },
];

/// Why `/compact` can't run now, if it can't: no session yet, a turn running, or one already compacting.
fn compact_refusal(session: bool, running: bool, compacting: bool) -> Option<&'static str> {
    match (session, running, compacting) {
        (false, ..) => Some("Nothing to compact yet"),
        (_, _, true) => Some("Already compacting"),
        (_, true, _) => Some("Can't compact while the agent works"),
        _ => None,
    }
}

/// A row of the `/` menu: a command, or a skill of the session's project (picked as a `/name` chip).
#[derive(Clone, Debug, PartialEq, Eq)]
enum SlashChoice {
    Command(&'static SlashCommand),
    Skill { name: String, about: String },
}

/// What the `/` menu is completing: the `/query`'s range and the query; `commands` for a leading `/` (commands,
/// then skills), else a `/` after whitespace later in the text (skills only, [`skills::query`]).
#[derive(Clone, Debug, PartialEq, Eq)]
struct SlashAt {
    range: std::ops::Range<usize>,
    query: String,
    commands: bool,
}

/// The `/` menu's query in `text` with the caret at `caret`: a leading `/` (not a chip there), else a skill query.
fn slash_at(text: &str, caret: usize, chips: &[mention::Chip]) -> Option<SlashAt> {
    if let Some(query) = slash_query(text).filter(|_| !chips.iter().any(|c| c.range.start == 0)) {
        return Some(SlashAt { range: skills::leading(text), query: query.to_owned(), commands: true });
    }
    skills::query(text, caret, chips).map(|(range, query)| SlashAt { range, query: query.to_owned(), commands: false })
}

/// The `/` menu's rows for `at`: matching commands (leading only), then matching skills.
fn slash_rows(at: &SlashAt, skills: &[otto_proto::SkillInfo]) -> Vec<SlashChoice> {
    let commands = if at.commands { slash_matches(&at.query) } else { Vec::new() };
    let skills =
        skills::matches(skills, &at.query).into_iter().map(|s| SlashChoice::Skill { name: s.name.clone(), about: skills::about(&s.description) });
    commands.into_iter().map(SlashChoice::Command).chain(skills).collect()
}

/// What follows a leading `/` on a single line.
fn slash_query(text: &str) -> Option<&str> {
    text.strip_prefix('/').filter(|q| !q.contains('\n') && !q.starts_with(' '))
}

/// Commands matching `query`, best first (all, in order, for an empty query).
fn slash_matches(query: &str) -> Vec<&'static SlashCommand> {
    let query = query.trim();
    if query.is_empty() {
        return SLASH.iter().collect();
    }
    // `/rename <title>`: the title is its argument.
    if query.strip_prefix("rename").is_some_and(|rest| rest.starts_with(char::is_whitespace)) {
        return SLASH.iter().filter(|c| c.act == SlashAct::Rename).collect();
    }
    let mut hits: Vec<(i32, usize, &SlashCommand)> =
        SLASH.iter().enumerate().filter_map(|(i, c)| crate::commands::fuzzy(query, c.name).map(|(score, _)| (score, i, c))).collect();
    hits.sort_by_key(|(score, i, _)| (std::cmp::Reverse(*score), *i));
    hits.into_iter().map(|(_, _, c)| c).collect()
}

/// The ⋮ menu's rows, in order.
const MENU_ROWS: usize = 7;

/// The effort menu's rows; `None` is the default (the agent's, else the model's).
const EFFORTS: [Option<Effort>; 5] = [None, Some(Effort::Low), Some(Effort::Medium), Some(Effort::High), Some(Effort::Max)];

/// The card above the composer (kept while it animates away).
#[derive(Clone)]
enum Card {
    /// The first pending approval and how many more wait.
    Approval(otto_proto::PendingApproval, usize),
    Question(otto_proto::PendingQuestion),
}

impl Card {
    fn id(&self) -> &str {
        match self {
            Self::Approval(a, _) => &a.approval_id,
            Self::Question(q) => &q.question_id,
        }
    }
}

/// Choices for the session this pane creates next (the shown session
/// changes with `session.update` / `session.set_mode` instead).
#[derive(Clone, Debug, Default)]
struct Choice {
    agent: Option<String>,
    model: Option<(String, String)>,
    mode: ApprovalMode,
    effort: Option<Effort>,
}

/// `session.update`s of the shown session not yet reflected by otto (shown meanwhile).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Update {
    agent: Option<String>,
    model: Option<(String, String)>,
    /// `Some(None)`: back to the default.
    effort: Option<Option<Effort>>,
}

impl Update {
    /// Drop what `info` already shows.
    fn reconcile(&mut self, info: &SessionInfo) {
        self.agent.take_if(|a| *a == info.agent);
        self.model.take_if(|(p, m)| *p == info.provider && *m == info.model);
        self.effort.take_if(|e| *e == info.effort);
    }
}

enum Conn {
    Connecting,
    /// otto is opening its data (a migration can take a minute): ready once `server.ready` comes.
    Starting(otto_proto::Starting),
    Ready,
    Failed(String),
    /// A remote host's otto couldn't be reached (no raw error: [`Failure::copy`]).
    Unreachable(Failure),
}

/// What [`AgentPane::load`] found: everything, or otto still starting (now, and what follows).
enum Loaded {
    Ready(Box<(client::Catalog, ProjectInfo, Vec<SessionInfo>, String)>),
    Starting(otto_proto::Starting, tokio::sync::watch::Receiver<Option<otto_proto::Starting>>),
}

/// Why a remote host's otto couldn't be reached, from the tunnel's refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    /// The host's server has no `otto` service (an older silo).
    NoOtto,
    /// It has one but couldn't start or reach it.
    NotStarted,
    Unreachable,
}

impl Failure {
    pub(crate) fn of(refused: Option<TunnelErrCode>) -> Self {
        match refused {
            Some(TunnelErrCode::NotFound) => Self::NoOtto,
            Some(TunnelErrCode::Unavailable) => Self::NotStarted,
            _ => Self::Unreachable,
        }
    }

    /// What the pane says, and whether Retry shows (there is no update from here).
    pub(crate) fn copy(self, host: &str) -> (String, bool) {
        match self {
            Self::NoOtto => (format!("{host} doesn't have otto yet. Update silo there."), false),
            Self::NotStarted => (format!("Couldn't start otto on {host}"), true),
            Self::Unreachable => (format!("Couldn't reach otto on {host}"), true),
        }
    }
}

/// Whether the reconnect strip shows: a remote pane whose host is down, or
/// whose follower lost otto (`follower`: its `connected`, if it follows a session).
pub(crate) fn reconnecting(remote: bool, host_up: bool, follower: Option<bool>) -> bool {
    remote && (!host_up || follower == Some(false))
}

/// Whether the pane follows the session the server names for its block.
/// A new session isn't on the server until its first prompt creates it, so
/// until then the server still names the one the pane `left` for it:
/// following that would pull the pane back mid-draft.
fn follows_server(shown: Option<&str>, left: Option<&str>, server: Option<&str>) -> bool {
    server.is_some() && shown != server && !(shown.is_none() && left == server)
}

/// The tunnel's refusal of remote host `id`'s otto, probed after a failed connect.
async fn probe_refusal(id: &str) -> Option<TunnelErrCode> {
    let error = match client::dialer(id).await {
        Ok(dialer) => dialer.open_service(client::SERVICE).await.err()?,
        Err(error) => error,
    };
    silo_client::tunnel::refusal(&error)
}

/// A local load's tries before "Can't reach otto", [`LOCAL_RETRY`] apart:
/// this Mac's server and its otto come up a moment after the app.
const LOCAL_TRIES: u32 = 8;
const LOCAL_RETRY: std::time::Duration = std::time::Duration::from_millis(750);

// Pure projection produced off the GPUI thread. The visible list shares its rows
// unless a local prompt needs an optimistic bubble.
struct Projection {
    state: FollowerState,
    times: std::sync::Arc<Times>,
    rows: std::sync::Arc<Vec<Row>>,
    todos: Vec<Todo>,
    needs_media: bool,
    calls: usize,
}

pub struct AgentPane {
    pub block_id: String,
    pub focus: FocusHandle,
    session_id: Option<String>,
    cwd: Option<String>,
    /// The otto daemon this block's host runs, and the host's name (`None`: this Mac).
    target: client::Otto,
    host: Option<String>,
    /// The host's silo connection is up (this Mac's too: its server can
    /// start after the app, after an update or a cold start).
    host_up: bool,
    /// Failed local loads in a row (see [`LOCAL_TRIES`]).
    load_tries: u32,
    /// The daemon user's home (`hello.home`), for shortening paths.
    home: Option<String>,
    /// A folder this pane moved to that the server hasn't echoed yet.
    moving: Option<String>,
    /// The session the recent projects pick a folder for (`relocate.rs`).
    relocate: Option<relocate::Relocate>,
    /// The session this pane left for a new one, which the server still
    /// names until the new one is created ([`follows_server`]).
    left: Option<String>,
    /// Whether the session's folder is in a git work tree, for the folder
    /// last asked about (the header's Review changes shows only then).
    git_repo: std::cell::RefCell<Option<(String, bool)>>,
    rt: tokio::runtime::Handle,
    epoch: Instant,
    conn: Conn,
    catalog: Option<Catalog>,
    project: Option<ProjectInfo>,
    /// Recent otto projects, most recent first (the project list).
    projects: Vec<ProjectInfo>,
    sessions: Vec<SessionInfo>,
    follower: Option<std::sync::Arc<SessionFollower>>,
    pump: Option<Task<()>>,
    /// Follows otto's start while [`Conn::Starting`].
    start_watch: Option<Task<()>>,
    /// An earlier page is loading (`load_earlier`).
    loading_earlier: bool,
    /// Loading the earlier page failed: the row says so and tries again on a click.
    earlier_error: Option<String>,
    generation: u64,
    state: Option<FollowerState>,
    /// Loading the shown session failed.
    error: Option<String>,
    /// A request failed (prompt, approval, …); shown above the composer.
    notice: Option<String>,
    /// The session `/compact` is summarizing; sending waits until it's done.
    compacting: Option<String>,
    /// A Branch click is forking the shown session.
    branching: bool,
    /// The branch this pane opened, and the original it leads back to (`branch.rs`).
    branched: Option<branch::Branched>,
    /// The composer's text was just put back after a failed send (its change keeps the notice).
    restored: bool,
    rows: std::sync::Arc<Vec<Row>>,
    /// The transcript as otto has it (`rows` adds the optimistic bubble).
    built: std::sync::Arc<Vec<Row>>,
    /// A prompt sent but not yet recorded by otto.
    optimistic: Option<Pending>,
    /// Steers sent but not yet in otto's queue (or landed): the queue bar shows them meanwhile.
    steers: Vec<Pending>,
    /// Queue edits sent but not yet reflected by otto: removed (`None`) or a new delivery.
    queue_edits: HashMap<String, Option<Delivery>>,
    /// Sent at, until the turn is seen running.
    sent_at: Option<Instant>,
    todos: Vec<Todo>,
    times: std::sync::Arc<Times>,
    list: ListState,
    /// The pane's width as last laid out: narrow panes drop secondary items.
    width: std::rc::Rc<std::cell::Cell<f32>>,
    /// The pane's bounds from the last paint (window coordinates), for focus moves between panes.
    bounds: std::rc::Rc<std::cell::Cell<Option<gpui::Bounds<gpui::Pixels>>>>,
    /// The composer column's height as last laid out (0 when hidden), and the one the list was last padded for:
    /// the column floats over the transcript, whose end is padded clear of it.
    composer_h: std::rc::Rc<std::cell::Cell<f32>>,
    /// The card the pane sits on (set by the workspace each frame): frosted, the pane paints no fill of its own.
    surface: crate::pane_surface::PaneSurface,
    /// The next redraw of a running turn ([`view`]'s `ambient`), while one is due.
    ambient_tick: Option<gpui::Task<()>>,
    /// The composer's box (the pill and its halo) from the last paint (window coordinates): its popovers hang
    /// above it, and a press in it leaves the typed ones (slash, `@`) open.
    composer_box: std::rc::Rc<std::cell::Cell<Option<gpui::Bounds<gpui::Pixels>>>>,
    composer_pad: f32,
    /// Something changed below while scrolled up.
    unseen: bool,
    editor: Entity<Editor>,
    filter: Entity<TextField>,
    key_field: Entity<pill_input::PillInput>,
    code_field: Entity<pill_input::PillInput>,
    /// A local or custom provider's address (the connect dialog).
    url_field: Entity<pill_input::PillInput>,
    /// The title field of a rename (`rename.rs`), and the rename it serves.
    rename_field: Entity<Editor>,
    renaming: Option<rename::Renaming>,
    /// A title saved and not yet confirmed by otto's `session.changed` (shown meanwhile).
    retitled: Option<(String, String)>,
    choice: Choice,
    update: Update,
    overlay: Option<Overlay>,
    /// The overlay drawn while it fades out, and its open/close motion.
    overlay_shown: Option<Overlay>,
    overlay_anim: crate::motion::Toggle,
    /// Esc closed the slash menu; it stays closed until the `/` goes.
    slash_dismissed: bool,
    /// The `/` query last seen (its range's start and text): the selection resets when it changes.
    slash_seen: Option<(usize, String)>,
    /// The project's skills (`skills.list`) for the `/` menu, and whether this `/` asked for them already.
    skills: Vec<otto_proto::SkillInfo>,
    skills_asked: bool,
    /// The `@` popup.
    mention: mention::Popup,
    selected: usize,
    /// The composer popovers' list (not the `@` popup's, `mention.scroll`), and whether the next draw scrolls
    /// the selected row into it (a key moved the selection, or the list opened on it).
    pick_scroll: gpui::ScrollHandle,
    reveal_pick: bool,
    /// The popover a press outside just closed: the click that press starts on its trigger (the header's
    /// title or history button) doesn't open it again.
    pressed_out: Option<(Overlay, Instant)>,
    signin: SignIn,
    /// Media providers' status and the Media rows (`media_setup.rs`).
    media_keys: media_setup::Setup,
    /// The shown form question's inputs (an MCP server's elicitation).
    form: Option<form_card::FormState>,
    /// The otto settings, shown instead of the chat (`settings.rs`).
    otto_settings: Option<settings::OttoSettings>,
    status: Option<AgentStatus>,
    title: String,
    /// The header title last announced with [`AgentPaneEvent::Header`].
    header_seen: Option<Option<String>>,
    /// Set once the shown session's first state arrived.
    primed: bool,
    /// Motion bookkeeping, keyed by row and line keys.
    entered: HashMap<String, Instant>,
    live_groups: HashSet<String>,
    fold_at: HashMap<String, Instant>,
    /// Groups the user opened (folded) or closed (live).
    toggled: HashSet<String>,
    details: HashSet<String>,
    /// Edit previews opened as the model wrote them (they close when the call ends, unless the user toggled them).
    previews: HashSet<String>,
    /// Open `›` details' box heights as last laid out (a live window's budget makes room for exactly that).
    detail_h: std::rc::Rc<std::cell::RefCell<HashMap<String, f32>>>,
    /// Long user messages the user expanded (shown whole), by row key.
    users_open: HashSet<String>,
    /// User messages laid out taller than their collapsed height (they get Show more), by row key.
    users_tall: std::rc::Rc<std::cell::RefCell<HashSet<String>>>,
    /// Live groups' windows following their newest line (scrolled up in one, it stays put).
    live_pins: HashMap<String, scroll::Pin>,
    /// Line reveal of streaming text rows, by row key (kept until the last line faded in).
    reveals: HashMap<String, reveal::Reveal>,
    /// Scroll chaining of the boxes inside the transcript (details, code blocks).
    scroll: std::rc::Rc<scroll::Inner>,
    /// Files attached to the next prompt.
    attachments: Vec<Attachment>,
    /// The composer's chip row: its height easing to what it last measured.
    chip_row: (crate::motion::Glide, std::rc::Rc<std::cell::Cell<f32>>),
    /// Thumbnails of the transcript's images by `item#part` (`None` while made).
    thumbs: HashMap<String, Option<std::sync::Arc<gpui::Image>>>,
    /// Generated media fetched for the transcript and the viewer (`media.rs`), and the open viewer (`viewer.rs`).
    media: media::Cache,
    viewer: Option<(Entity<crate::media_viewer::MediaViewer>, Subscription)>,
    /// The generated audio playing, or paused where it was (`audio.rs`).
    audio: Option<audio::Playing>,
    /// Bars above the composer by key: expanded motion, and when each appeared.
    bars: HashMap<&'static str, crate::motion::Toggle>,
    bar_shown: HashMap<&'static str, Instant>,
    /// Subagent calls seen (the session list is refreshed when they change).
    subagent_calls: usize,
    subs: subagents::Subs,
    /// Background shell jobs: detaches in flight.
    shell_jobs: jobs::ShellJobs,
    /// The send circle lights up when there is something to send.
    send_ready: crate::motion::Toggle,
    /// The activity row at the transcript's end (`Thinking…` + Stop).
    activity: crate::motion::Toggle,
    /// The composer area is shown (rises in after sign-in).
    bottom_shown: crate::motion::Toggle,
    card: Option<Card>,
    /// The card is a waiting sub-agent's: its title.
    card_from: Option<String>,
    card_anim: crate::motion::Toggle,
    /// Expand/collapse motion of folded groups (`grp:`) and details (`det:`), with their row's key.
    anims: HashMap<String, (String, crate::motion::Toggle)>,
    /// The `↓ New activity` pill.
    unseen_anim: crate::motion::Toggle,
    /// The pill says New activity (else Jump to bottom); kept while it hides.
    pill_new: std::cell::Cell<bool>,
    /// Last status of each line, when it changed and the one before it (the icons crossfade).
    line_status: HashMap<String, (transcript::Status, Instant, Option<transcript::Status>)>,
    /// Streaming reasoning under a `Thinking` line: eases its height as it grows and when it ends.
    streams: HashMap<String, view::Stream>,
    /// What the body shows (connecting, sign-in, empty, transcript…) and since when.
    body_mode: (u8, Option<Instant>),
    /// When the running turn was first seen (pane ms).
    running_since: Option<u64>,
    running: bool,
    /// The shown session was created by this pane (its steps are timed from the start).
    fresh: bool,
    /// Parsed assistant text by row key (only a streaming text's open block parses again).
    parsed: HashMap<String, markdown::Doc>,
    /// Each provider's subscription usage as otto last reported it (`plan.rs`).
    plans: HashMap<String, otto_llm::PlanUsage>,
    plan_watch: Option<Task<()>>,
    /// The usage card's All sessions section (`usage.rs`), reloaded each time the card opens.
    /// Text selected in the transcript (`select.rs`).
    select: select::Select,
    _subscriptions: Vec<Subscription>,
}

impl AgentPane {
    /// The card this pane is drawn on, from the workspace.
    pub(crate) fn set_card(&mut self, card: crate::adaptive::Chrome, cx: &mut Context<Self>) {
        let surface = crate::pane_surface::PaneSurface(Some(card));
        if self.surface != surface {
            self.surface = surface;
            cx.notify();
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        block_id: String,
        session_id: Option<String>,
        cwd: Option<String>,
        rt: tokio::runtime::Handle,
        target: client::Otto,
        host: Option<String>,
        host_up: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        let editor = cx.new(|cx| {
            let mut e = Editor::new("Ask anything", cx);
            e.animate_growth = true;
            e.files = true;
            e
        });
        let filter = cx.new(|cx| TextField::new("Filter", cx).on_glass());
        let key_field = cx.new(|cx| pill_input::PillInput::new("Paste an API key", "key", cx).masked(cx));
        let code_field = cx.new(|cx| pill_input::PillInput::new("Paste the code", "key", cx));
        let url_field = cx.new(|cx| pill_input::PillInput::new("Server address", "globe", cx));
        let rename_field = cx.new(|cx| {
            let mut e = Editor::new("Session title", cx);
            e.single_line = true;
            e
        });
        let rename_focus = rename_field.read(cx).focus.clone();
        let subscriptions = vec![
            cx.observe(&editor, |_, _, cx| cx.notify()),
            cx.subscribe_in(&editor, window, |this, _, event: &EditorEvent, window, cx| this.editor_event(event, window, cx)),
            cx.subscribe(&key_field, |this, _, event: &pill_input::PillInputEvent, cx| this.dialog_field_event(event, cx)),
            cx.subscribe(&code_field, |this, _, event: &pill_input::PillInputEvent, cx| this.dialog_field_event(event, cx)),
            cx.subscribe(&url_field, |this, _, event: &pill_input::PillInputEvent, cx| this.dialog_field_event(event, cx)),
            cx.subscribe_in(&filter, window, |this, _, event: &FieldEvent, window, cx| this.filter_event(event, window, cx)),
            cx.subscribe_in(&rename_field, window, |this, _, event: &EditorEvent, window, cx| this.rename_event(event, window, cx)),
            cx.on_blur(&rename_focus, window, |this, _, cx| this.rename_blurred(cx)),
            cx.observe_global::<client::AuthChanged>(Self::reload_catalog),
            cx.observe_global::<client::OttoChanged>(|this, cx| {
                if cx.global::<client::OttoChanged>().concerns(&this.target) {
                    this.reload_catalog(cx);
                }
            }),
            cx.on_focus_in(&focus, window, |_, _, cx| cx.emit(AgentPaneEvent::Activated)),
            // The pane itself has nothing to type into: focus lands on the composer.
            cx.on_focus(&focus, window, |this, window, cx| this.focus_composer(window, cx)),
        ];
        // The rows, then the activity row.
        // Bottom: a short thread sits just above the composer and grows upward, like a chat.
        let list = ListState::new(1, ListAlignment::Bottom, px(600.0));
        list.set_follow_mode(gpui::FollowMode::Tail);
        let scroll = scroll::Inner::new(list.clone());
        let mut pane = Self {
            block_id,
            focus,
            session_id,
            cwd,
            target,
            host_up,
            load_tries: 0,
            host,
            home: None,
            moving: None,
            relocate: None,
            left: None,
            git_repo: std::cell::RefCell::new(None),
            rt,
            width: std::rc::Rc::default(),
            bounds: std::rc::Rc::default(),
            composer_h: std::rc::Rc::default(),
            surface: crate::pane_surface::PaneSurface::default(),
            ambient_tick: None,
            composer_box: std::rc::Rc::default(),
            composer_pad: 0.0,
            // A day back, so what started before the pane opened (a turn, a call) still has a time on its clock.
            epoch: Instant::now().checked_sub(Duration::from_secs(86_400)).unwrap_or_else(Instant::now),
            conn: Conn::Connecting,
            catalog: None,
            project: None,
            projects: Vec::new(),
            sessions: Vec::new(),
            follower: None,
            pump: None,
            start_watch: None,
            loading_earlier: false,
            earlier_error: None,
            generation: 0,
            state: None,
            error: None,
            notice: None,
            compacting: None,
            branching: false,
            branched: None,
            restored: false,
            rows: Default::default(),
            built: Default::default(),
            optimistic: None,
            steers: Vec::new(),
            queue_edits: HashMap::new(),
            sent_at: None,
            todos: Vec::new(),
            times: Default::default(),
            list,
            unseen: false,
            editor,
            filter,
            key_field,
            code_field,
            url_field,
            rename_field,
            renaming: None,
            retitled: None,
            choice: Choice::default(),
            update: Update::default(),
            overlay: None,
            overlay_shown: None,
            overlay_anim: crate::motion::Toggle::new(false, crate::motion::UI_FAST),
            slash_dismissed: false,
            slash_seen: None,
            skills: Vec::new(),
            skills_asked: false,
            mention: mention::Popup::default(),
            selected: 0,
            pick_scroll: gpui::ScrollHandle::new(),
            reveal_pick: false,
            pressed_out: None,
            signin: SignIn::default(),
            media_keys: media_setup::Setup::default(),
            form: None,
            otto_settings: None,
            status: None,
            title: String::new(),
            header_seen: None,
            primed: false,
            entered: HashMap::new(),
            live_groups: HashSet::new(),
            fold_at: HashMap::new(),
            toggled: HashSet::new(),
            details: HashSet::new(),
            previews: HashSet::new(),
            live_pins: HashMap::new(),
            detail_h: std::rc::Rc::default(),
            users_open: HashSet::new(),
            users_tall: std::rc::Rc::default(),
            reveals: HashMap::new(),
            scroll,
            attachments: Vec::new(),
            chip_row: (crate::motion::Glide::new(crate::motion::UI), std::rc::Rc::default()),
            thumbs: HashMap::new(),
            media: media::Cache::default(),
            viewer: None,
            audio: None,
            bars: HashMap::new(),
            bar_shown: HashMap::new(),
            subagent_calls: 0,
            subs: subagents::Subs::default(),
            shell_jobs: jobs::ShellJobs::default(),
            send_ready: crate::motion::Toggle::new(false, crate::motion::UI_FAST),
            activity: crate::motion::Toggle::new(false, crate::motion::UI),
            bottom_shown: crate::motion::Toggle::new(false, crate::motion::UI),
            card: None,
            card_from: None,
            card_anim: crate::motion::Toggle::new(false, crate::motion::UI),
            anims: HashMap::new(),
            unseen_anim: crate::motion::Toggle::new(false, crate::motion::UI_FAST),
            pill_new: std::cell::Cell::new(false),
            line_status: HashMap::new(),
            streams: HashMap::new(),
            body_mode: (0, None),
            running_since: None,
            running: false,
            fresh: false,
            parsed: HashMap::new(),
            plans: HashMap::new(),
            plan_watch: None,
            select: select::Select::new(cx.focus_handle()),
            _subscriptions: subscriptions,
        };
        pane.load(cx);
        pane
    }

    /// The host's connection came back (reconnect now, not at the next
    /// retry) or went (the reconnect strip shows).
    pub fn set_host_up(&mut self, up: bool, cx: &mut Context<Self>) {
        if self.host_up == up {
            return;
        }
        self.host_up = up;
        cx.notify();
        if !up {
            return;
        }
        if !matches!(self.conn, Conn::Ready) {
            self.conn = Conn::Connecting;
        }
        self.load(cx);
        let Some(follower) = self.follower.clone().filter(|f| !f.current().connected) else { return };
        let target = self.target.clone();
        self.rt.spawn(async move {
            if let Ok(connection) = client::connection(&target).await {
                let _ = follower.reconnect(connection).await;
            }
        });
    }

    /// The reconnect strip shows: sending waits, the transcript and the text stay.
    fn reconnecting(&self) -> bool {
        reconnecting(self.host.is_some(), self.host_up, self.state.as_ref().map(|s| s.connected))
    }

    /// The server's state changed (another window or device switched sessions).
    pub fn show(&mut self, session_id: Option<String>, cwd: Option<String>, cx: &mut Context<Self>) {
        // State from before this pane's own move.
        if self.moving.is_some() && self.moving != cwd {
            return;
        }
        self.moving = None;
        if self.cwd != cwd {
            // Moved to another folder: its project, and the session the server names (none: a new one).
            self.cwd = cwd;
            self.project = None;
            self.sessions.clear();
            self.left = None;
            if self.session_id != session_id {
                self.forget_sends();
                self.session_id = session_id;
                self.follow(cx);
            }
            self.load(cx);
            return;
        }
        // A session this pane is about to create is not on the server yet.
        if follows_server(self.session_id.as_deref(), self.left.as_deref(), session_id.as_deref()) {
            self.left = None;
            self.session_id = session_id;
            self.follow(cx);
        }
    }

    /// The pane header's title on the chat screen (`New session` before the
    /// first prompt); `None` on sign-in and Providers (no session controls).
    /// The header's parts: `header.rs`.
    /// The otto session shown.
    pub fn session(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    pub fn header_title(&self) -> Option<String> {
        self.composer_visible().then(|| {
            // A rename otto hasn't confirmed yet.
            let retitled = self.retitled.as_ref().filter(|(id, _)| self.session_id.as_ref() == Some(id)).map(|(_, t)| t.clone());
            retitled
                .or_else(|| self.mirror().map(|m| m.info.title.clone()))
                .filter(|t| !t.trim().is_empty())
                .or_else(|| (!self.title.is_empty()).then(|| self.title.clone()))
                // Until otto names it: the first prompt.
                .or_else(|| {
                    self.rows.iter().find_map(|r| {
                        if let Row::User { text, .. } = r { Some(transcript::clip(text.lines().next().unwrap_or(""), 60)) } else { None }
                    })
                })
                .unwrap_or_else(|| "New session".into())
        })
    }

    /// The folder the shown session works in (the header's project label):
    /// the session's own, else the pane's project or folder.
    pub fn project_root(&self) -> Option<String> {
        self.mirror()
            .map(|m| m.info.cwd.clone())
            .filter(|c| !c.is_empty())
            .or_else(|| self.project.as_ref().map(|p| p.root.clone()))
            .or_else(|| self.cwd.clone())
            .filter(|c| !c.is_empty())
    }

    /// The header's title / History button.
    pub fn open_sessions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_overlay(Overlay::Sessions, window, cx);
    }

    /// The header's New Session button.
    pub fn start_new_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.new_session(window, cx);
        cx.notify();
    }

    /// Move the block to `cwd` (a project root or a picked folder): a new session there.
    fn switch_project(&mut self, cwd: String, window: &mut Window, cx: &mut Context<Self>) {
        self.set_overlay(None, cx);
        // The current project (picked from the list) stays as it is.
        if self.cwd.as_deref() != Some(cwd.as_str()) && self.project.as_ref().is_none_or(|p| p.root != cwd) {
            self.forget_sends();
            self.cwd = Some(cwd.clone());
            self.moving = Some(cwd.clone());
            self.project = None;
            self.sessions.clear();
            self.session_id = None;
            self.follow(cx);
            self.load(cx);
            cx.emit(AgentPaneEvent::Project { cwd });
        }
        self.focus_composer(window, cx);
        cx.notify();
    }

    /// "Open folder…": the native folder picker, then [`Self::switch_project`].
    fn open_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_overlay(window, cx);
        let paths = cx.prompt_for_paths(gpui::PathPromptOptions { files: false, directories: true, multiple: false, prompt: Some("Open".into()) });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else { return };
            let Some(dir) = paths.into_iter().next().and_then(|p| p.to_str().map(str::to_owned)) else { return };
            let _ = this.update_in(cx, |this, window, cx| this.switch_project(dir, window, cx));
        })
        .detach();
    }

    /// The pane's bounds from the last paint (window coordinates).
    pub fn bounds(&self) -> Option<gpui::Bounds<gpui::Pixels>> {
        self.bounds.get()
    }

    pub fn focus_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.composer_visible() {
            // Still connecting: focus it once it appears (unless sign-in shows instead).
            self.signin.focus_composer = self.catalog.is_none();
            // Meanwhile the pane itself holds focus (its block is the active one).
            if !self.focus.contains_focused(window, cx) {
                window.focus(&self.focus, cx);
            }
            return;
        }
        let focus = self.editor.read(cx).focus.clone();
        window.focus(&focus, cx);
    }

    /// Focus coming to the block (a pane move, an overlay of the window closing): an input of the pane that
    /// already has it keeps it; else the open popover's filter, the title being edited, or the composer.
    pub fn focus_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.holds_focus(window, cx) && !self.focus.is_focused(window) {
            return;
        }
        let field = if self.renaming.is_some() {
            Some(self.rename_field.read(cx).focus.clone())
        } else if matches!(self.overlay, Some(Overlay::Sessions | Overlay::Projects | Overlay::Models)) {
            Some(self.filter.read(cx).focus.clone())
        } else {
            None
        };
        match field {
            Some(focus) => window.focus(&focus, cx),
            None => self.focus_composer(window, cx),
        }
    }

    /// Keyboard focus is in the pane (itself or any of its inputs). What the pane moves on its own (a dialog
    /// settling, the composer appearing) waits for this: focus elsewhere (⌘P, another block) is the user's.
    pub(super) fn holds_focus(&self, window: &Window, cx: &gpui::App) -> bool {
        self.focus.contains_focused(window, cx)
    }

    /// The pane's clock: wall time (ms since the Unix epoch), the clock otto
    /// records in, so live and recorded times are one timeline.
    fn now(&self) -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
    }

    /// A time otto reports (ms since the Unix epoch) on the pane's clock.
    fn pane_ms(at: i64) -> u64 {
        u64::try_from(at).unwrap_or(0)
    }

    /// Run `work` on the shared connection (tokio), then `done` on the pane.
    fn run<T, F, Fut>(&self, cx: &mut Context<Self>, work: F, done: impl FnOnce(&mut Self, Result<T, String>, &mut Context<Self>) + 'static)
    where
        T: Send + 'static,
        F: FnOnce(Connection) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, ClientError>> + Send + 'static,
    {
        let target = self.target.clone();
        let task = self.rt.spawn(async move {
            let connection = client::connection(&target).await?;
            work(connection).await
        });
        cx.spawn(async move |this, cx| {
            let result = match task.await {
                Ok(result) => result.map_err(|e| describe(&e)),
                Err(error) => Err(error.to_string()),
            };
            let _ = this.update(cx, |this, cx| {
                done(this, result, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Connect, then load providers, the project and its sessions.
    fn load(&mut self, cx: &mut Context<Self>) {
        // A remote host that is down: loaded once it is back (`set_host_up`).
        if !self.host_up {
            return;
        }
        let cwd = self.cwd.clone();
        let asked = cwd.clone();
        let target = self.target.clone();
        let task = self.rt.spawn(async move {
            let c = match client::connection(&target).await {
                Ok(c) => c,
                Err(error) => {
                    let refused = match &target {
                        client::Otto::Remote { id } => probe_refusal(id).await,
                        client::Otto::Local => None,
                    };
                    return Err((describe(&error), refused));
                }
            };
            let now = c.starting().borrow().clone();
            if let Some(now) = now {
                return Ok(Loaded::Starting(now, c.starting()));
            }
            async {
                let catalog = client::catalog(&c).await?;
                let project = client::project(&c, cwd.as_deref()).await?;
                let sessions = c.session_list(Some(project.id.clone()), false).await?;
                Ok::<_, ClientError>(Loaded::Ready(Box::new((catalog, project, sessions, c.hello().home.clone()))))
            }
            .await
            .map_err(|e| (describe(&e), None))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await.unwrap_or_else(|error| Err((error.to_string(), None)));
            let _ = this.update(cx, |this, cx| {
                match result {
                    // Moved again meanwhile: the newer load wins.
                    _ if this.cwd != asked => {}
                    Ok(Loaded::Starting(now, starting)) => {
                        this.conn = Conn::Starting(now);
                        this.await_start(starting, cx);
                    }
                    Ok(Loaded::Ready(found)) => {
                        let (catalog, project, sessions, home) = *found;
                        this.load_tries = 0;
                        let first = !matches!(this.conn, Conn::Ready);
                        this.conn = Conn::Ready;
                        this.home = Some(home).filter(|h| !h.is_empty());
                        this.catalog = Some(catalog);
                        this.catalog_loaded(cx);
                        this.project = Some(project);
                        this.sessions = sessions;
                        this.watch_sessions(cx);
                        this.load_plans(cx);
                        this.watch_plans(cx);
                        if first || this.follower.is_none() {
                            this.follow(cx);
                        }
                    }
                    // The host went down meanwhile: the strip says so, and it loads again once back.
                    Err(_) if !this.host_up => {}
                    // This Mac's otto starts with its server (after an update or a
                    // cold start, a moment after the app): ask again before failing.
                    Err(_) if this.host.is_none() && this.load_tries < LOCAL_TRIES => {
                        this.load_tries += 1;
                        cx.spawn(async move |this, cx| {
                            cx.background_executor().timer(LOCAL_RETRY).await;
                            let _ = this.update(cx, |this, cx| {
                                if !matches!(this.conn, Conn::Ready) {
                                    this.load(cx);
                                }
                            });
                        })
                        .detach();
                    }
                    Err((error, refused)) => {
                        this.conn = if this.host.is_some() { Conn::Unreachable(Failure::of(refused)) } else { Conn::Failed(error) };
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Show how otto's start moves on, then load once it is ready (or gone: loading reconnects).
    fn await_start(&mut self, mut starting: tokio::sync::watch::Receiver<Option<otto_proto::Starting>>, cx: &mut Context<Self>) {
        self.start_watch = Some(cx.spawn(async move |this, cx| {
            loop {
                let open = starting.changed().await.is_ok();
                let now = starting.borrow_and_update().clone().filter(|_| open);
                let watching = this.update(cx, |this, cx| match now {
                    Some(now) => {
                        this.conn = Conn::Starting(now);
                        cx.notify();
                        true
                    }
                    None => {
                        this.load(cx);
                        false
                    }
                });
                if !matches!(watching, Ok(true)) {
                    return;
                }
            }
        }));
    }

    fn reload_catalog(&mut self, cx: &mut Context<Self>) {
        self.run(
            cx,
            |c| async move { client::catalog(&c).await },
            |this, result, cx| {
                if let Ok(catalog) = result {
                    this.catalog = Some(catalog);
                }
                // A chat key can be a media provider's key too.
                if this.media_loaded() {
                    this.refresh_media(cx);
                }
            },
        );
    }

    fn refresh_sessions(&mut self, cx: &mut Context<Self>) {
        let Some(project) = self.project.as_ref().map(|p| p.id.clone()) else { return };
        let asked = project.clone();
        self.run(
            cx,
            move |c| async move { c.session_list(Some(project), false).await },
            move |this, result, cx| {
                if let Ok(mut sessions) = result
                    && this.project.as_ref().is_some_and(|p| p.id == asked)
                {
                    sessions.sort_by_key(|s| std::cmp::Reverse(s.updated_at));
                    this.sessions = sessions;
                    this.track_subagents(cx);
                    // The last sub-agent it waited for may be back.
                    if let Some(state) = this.state.take() {
                        let (status, summary) = this.turn_status(&state.mirror);
                        this.state = Some(state);
                        this.set_status(status, summary, cx);
                    }
                    cx.notify();
                }
            },
        );
    }

    /// Follow the shown session, dropping what was shown before.
    fn follow(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        self.follower = None;
        self.pump = None;
        self.loading_earlier = false;
        self.earlier_error = None;
        self.state = None;
        self.error = None;
        self.notice = None;
        self.times = std::sync::Arc::new(if std::mem::take(&mut self.fresh) { Times::live() } else { Times::default() });
        self.rows = Default::default();
        self.built = Default::default();
        self.todos.clear();
        self.list.reset(1);
        self.activity = crate::motion::Toggle::new(false, crate::motion::UI);
        self.list.set_follow_mode(gpui::FollowMode::Tail);
        self.unseen = false;
        self.primed = false;
        self.entered.clear();
        self.live_groups.clear();
        self.fold_at.clear();
        self.live_pins.clear();
        self.toggled.clear();
        self.details.clear();
        self.previews.clear();
        self.detail_h.borrow_mut().clear();
        self.users_open.clear();
        self.users_tall.borrow_mut().clear();
        self.anims.clear();
        self.line_status.clear();
        self.streams.clear();
        self.card = None;
        self.card_anim = crate::motion::Toggle::new(false, crate::motion::UI);
        self.reveals.clear();
        self.scroll.clear();
        self.parsed.clear();
        self.title.clear();
        self.reset_subagents();
        self.reset_jobs();
        self.update = Update::default();
        self.set_running(false, None);
        // A prompt that is creating this session keeps its bubble.
        self.show_rows();
        cx.notify();
        let Some(id) = self.session_id.clone() else {
            self.set_status(AgentStatus::Idle, transcript::Summary::default(), cx);
            return;
        };
        if !matches!(self.conn, Conn::Ready) {
            return;
        }
        let target = self.target.clone();
        let task = self.rt.spawn(async move {
            let connection = client::connection(&target).await?;
            SessionFollower::new(connection, id).await
        });
        self.pump = Some(cx.spawn(async move |this, cx| {
            let follower = match task.await {
                Ok(Ok(follower)) => follower,
                Ok(Err(error)) => {
                    // otto was out of reach (its server restarting, a takeover): try again until it answers.
                    let again = unreachable(&error);
                    let _ = this.update(cx, |this, cx| {
                        if this.generation == generation {
                            this.error = Some(describe(&error));
                            cx.notify();
                        }
                    });
                    if again {
                        cx.background_executor().timer(FOLLOW_RETRY).await;
                        let _ = this.update(cx, |this, cx| {
                            if this.generation == generation && this.error.is_some() {
                                this.follow(cx);
                            }
                        });
                    }
                    return;
                }
                Err(_) => return,
            };
            let mut changes = follower.changes();
            let mut follower = Some(std::sync::Arc::new(follower));
            // One build in flight per pane. Read the latest snapshot only when the
            // worker starts, coalescing updates without queuing obsolete frames.
            loop {
                let Ok(Some((times, cwd, home, media, now))) = this.update(cx, |this, _| {
                    (this.generation == generation)
                        .then(|| (this.times.clone(), this.cwd.clone(), this.home.clone(), this.media_keys.status.clone(), this.now()))
                }) else {
                    return;
                };
                let (receiver, projection) = cx
                    .background_executor()
                    .spawn(async move {
                        let state = changes.borrow_and_update().clone();
                        let projection = Self::project(state, (*times).clone(), cwd, home, media, now);
                        (changes, projection)
                    })
                    .await;
                changes = receiver;
                let current = this.update(cx, |this, cx| {
                    if this.generation != generation {
                        return false;
                    }
                    if let Some(first) = follower.take() {
                        this.follower = Some(first);
                    }
                    this.apply(projection, cx);
                    true
                });
                if !matches!(current, Ok(true)) {
                    return;
                }
                cx.background_executor().timer(Duration::from_millis(16)).await;
                if changes.changed().await.is_err() {
                    return;
                }
            }
        }));
    }

    /// "Load earlier messages": one older page, prepended (`SessionFollower::load_older`); the list keeps
    /// showing what it showed (`sync_rows`).
    fn load_earlier(&mut self, cx: &mut Context<Self>) {
        let Some(follower) = self.follower.clone().filter(|_| !self.loading_earlier) else { return };
        self.loading_earlier = true;
        self.earlier_error = None;
        cx.notify();
        let generation = self.generation;
        let task = self.rt.spawn(async move { follower.load_older().await });
        cx.spawn(async move |this, cx| {
            let result = task.await.map_err(|e| e.to_string()).and_then(|r| r.map_err(|e| describe(&e)));
            let _ = this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.loading_earlier = false;
                this.earlier_error = result.err();
                cx.notify();
            });
        })
        .detach();
    }

    /// What the block reports for `m`, with the rows built from it.
    fn turn_status(&self, m: &otto_client::SessionMirror) -> (AgentStatus, transcript::Summary) {
        let status = transcript::agent_status(m.turn.map(|t| t.1), m.info.status, !m.pending_approvals.is_empty(), !m.pending_questions.is_empty());
        let status = if !self.primed && status == AgentStatus::Done { AgentStatus::Idle } else { status };
        let jobs = jobs::running(&self.built);
        let children = self.sessions.iter().any(|s| subagents::child_of(s, &m.info.id) && s.status == otto_proto::SessionStatus::Busy);
        let status = transcript::with_background(status, jobs.iter().any(|j| j.waiting), !jobs.is_empty() || children);
        let summary =
            transcript::status_summary(status, &m.items, &m.pending_approvals, &m.pending_questions, m.last_error.as_ref().map(|e| e.1.as_str()));
        (status, summary)
    }

    fn set_status(&mut self, status: AgentStatus, summary: transcript::Summary, cx: &mut Context<Self>) {
        if self.status != Some(status) {
            self.status = Some(status);
            cx.emit(AgentPaneEvent::Status(status, summary));
        }
    }

    /// `started`: when otto says the turn started (a turn already running when the session loaded).
    fn set_running(&mut self, running: bool, started: Option<u64>) {
        // A turn this pane started is timed from the send.
        let sent = running && self.sent_at.take().is_some();
        if self.running != running {
            self.running = running;
            self.subs.turn(running, Instant::now());
            if running && !sent {
                self.running_since = Some(started.unwrap_or_else(|| self.now()));
            }
        }
    }

    fn project(
        state: FollowerState,
        mut times: Times,
        fallback: Option<String>,
        home: Option<String>,
        media: Option<otto_proto::MediaStatus>,
        now: u64,
    ) -> Projection {
        let m = &state.mirror;
        let turn = transcript::effective_turn(m.turn.map(|t| t.1), m.info.status);
        let running = turn == Some(TurnStatus::Running);
        let waiting =
            m.pending_approvals.iter().map(|a| (a.call_id.clone(), false)).chain(m.pending_questions.iter().map(|q| (q.call_id.clone(), true)));
        // Calls already running when the session loaded keep otto's start, so their clocks match the parent's.
        let starts: Vec<(String, u64)> = m.tools.iter().filter_map(|(id, t)| t.started_at.map(|at| (id.clone(), Self::pane_ms(at)))).collect();
        times.seed(starts);
        // Steps that ran before the session loaded: otto's recorded times.
        times.record(&m.items, &m.part_times);
        times.observe(&m.items, &m.tools, running, waiting.collect(), now);
        let cwd = if m.info.cwd.is_empty() { fallback } else { Some(m.info.cwd.clone()) };
        // `generate_media` lines name their model from the media catalog.
        let any = |name: &str| name == media::ANY_TOOL;
        let needs_media = m.tools.values().any(|t| any(&t.name)) || m.items.iter().flat_map(otto_llm::Item::tool_calls).any(|(_, name, _)| any(name));
        let rows = transcript::build(&transcript::Input {
            items: &m.items,
            tools: &m.tools,
            turn,
            error: m.last_error.as_ref().map(|e| e.1.as_str()),
            retrying: m.retrying.as_ref(),
            compactions: &m.compactions,
            cwd: cwd.as_deref(),
            home: home.as_deref(),
            times: &times,
            now,
            older: m.has_older,
            turns: &m.turns,
            media: media.as_ref(),
        });
        let mut todos = transcript::todos(&m.items, &m.tools, &times, m.todos.as_ref());
        for todo in &mut todos {
            todo.step = transcript::display(&todo.step, cwd.as_deref(), home.as_deref());
        }
        let calls = m.tools.values().filter(|t| t.name == "subagent").count();
        Projection { state, times: times.into(), rows: rows.into(), todos, needs_media, calls }
    }

    fn apply(&mut self, projection: Projection, cx: &mut Context<Self>) {
        let Projection { state, times, rows, todos, needs_media, calls } = projection;
        self.times = times;
        if needs_media {
            self.want_media(None, cx);
        }
        let m = &state.mirror;
        let turn = transcript::effective_turn(m.turn.map(|t| t.1), m.info.status);
        let running = turn == Some(TurnStatus::Running);
        // Subagents are child sessions: their status comes from the session list
        // (refreshed on otto's `sessions.changed` too).
        if calls != self.subagent_calls || self.running != running {
            self.subagent_calls = calls;
            self.refresh_sessions(cx);
        }
        self.todos = todos;
        self.built = rows;
        self.show_rows();
        self.sync_previews(cx);
        // A turn that ended before it was seen running: its reply is there.
        if self.optimistic.is_none() && !running && !matches!(self.built.last(), Some(Row::User { .. }) | None) {
            self.sent_at = None;
        }
        let (status, summary) = self.turn_status(m);
        self.set_status(status, summary, cx);
        self.set_running(running, m.turn_started_at.map(Self::pane_ms));
        self.update.reconcile(&m.info);
        if !m.info.title.is_empty() && m.info.title != self.title {
            self.title.clone_from(&m.info.title);
            // otto names a session after its first turn: the switcher's row follows at once.
            if let Some(s) = self.sessions.iter_mut().find(|s| s.id == m.info.id) {
                s.title.clone_from(&m.info.title);
            }
            cx.emit(AgentPaneEvent::Session { session_id: m.info.id.clone(), title: self.title.clone() });
        }
        self.retitled.take_if(|(id, title)| *id == m.info.id && *title == m.info.title);
        self.state = Some(state);
        self.primed = true;
        cx.notify();
    }

    fn sync_rows(&mut self, rows: std::sync::Arc<Vec<Row>>) {
        let now = Instant::now();
        let old = std::mem::replace(&mut self.rows, rows);
        // A row that changed in place (a live group's new line) is remeasured: a splice would drop the scroll anchor.
        let change = transcript::list_change(&old, &self.rows);
        let changed = !change.remeasure.is_empty() || change.splice.is_some();
        if !change.remeasure.is_empty() {
            self.list.remeasure_items(change.remeasure);
        }
        // An earlier page came in above: the row at the top stays at the top (the load row's place goes to the
        // first row that was below it).
        let anchor = (change.prepended && matches!(old.first(), Some(Row::Earlier)))
            .then(|| {
                let top = self.list.logical_scroll_top();
                let from = change.splice.as_ref().map_or(0, |(range, _)| range.end);
                let (ix, offset) = if top.item_ix >= from { (top.item_ix, top.offset_in_item) } else { (from, gpui::px(0.0)) };
                old.get(ix).map(|r| (r.key().to_owned(), offset))
            })
            .flatten();
        if let Some((range, count)) = change.splice {
            self.list.splice(range, count);
        }
        if let Some((key, offset)) = anchor
            && let Some(item_ix) = self.rows.iter().position(|r| r.key() == key)
        {
            self.list.scroll_to(gpui::ListOffset { item_ix, offset_in_item: offset });
        }
        // New below only when the user is away from the bottom (not merely between the list's follow updates).
        if changed && !self.tail().at_end && self.primed {
            self.unseen = true;
        }
        let primed = self.primed;
        // A live group taking the activity row's place keeps its header where the row was: it doesn't
        // enter, the row hides at once and only the group's lines ease in below it.
        let handoff = (primed && self.activity.on())
            .then(|| match transcript::last(&self.rows) {
                Some(Row::Group(g)) if g.live && !old.iter().any(|o| o.key() == g.key) => Some(g.key.clone()),
                _ => None,
            })
            .flatten();
        if primed {
            for key in transcript::arrivals(&old, &self.rows, |k| self.entered.contains_key(k)) {
                if handoff.as_ref() != Some(&key) {
                    self.entered.insert(key, now);
                }
            }
        }
        // One indicator at a time: whenever a live group ends the transcript its header is it, the row goes at once.
        if transcript::indicator_is_group(&self.rows) {
            self.activity = crate::motion::Toggle::new(false, crate::motion::UI);
        }
        for row in self.rows.iter() {
            match row {
                Row::Group(g) if g.live => {
                    self.live_groups.insert(g.key.clone());
                }
                Row::Group(g) => {
                    if self.live_groups.remove(&g.key) {
                        // Thinking alone folds at once: its line would only repeat the header ("Thought for 1s").
                        let delay = if transcript::thought(g) { Duration::ZERO } else { FOLD_DELAY };
                        self.fold_at.insert(g.key.clone(), now + delay);
                        // Folded lines never stream again.
                        self.streams.retain(|k, _| !g.lines.iter().any(|l| l.key == *k));
                    }
                }
                // A message streaming before it was seen shows what's there at once.
                Row::Text { key, streaming: true, .. } => {
                    self.reveals.entry(key.clone()).or_insert_with(|| reveal::Reveal::new(!primed, now));
                }
                // A compaction's summary streams in its box the same way.
                Row::Compaction(c) if c.running() => {
                    self.reveals.entry(c.key.clone()).or_insert_with(|| reveal::Reveal::new(!primed, now));
                }
                Row::Text { .. }
                | Row::User { .. }
                | Row::Compaction(_)
                | Row::Report { .. }
                | Row::Earlier
                | Row::Changes { .. }
                | Row::Media(_) => {}
            }
        }
        // Only the last row reveals: one with rows after it settles at once (full height, all shown), so its
        // glide and sweep never fight the newer row's arrival through the list's measuring.
        let open = transcript::revealing(&self.rows).map(str::to_owned);
        let settled: Vec<usize> = (0..self.rows.len())
            .filter(|ix| self.reveals.contains_key(self.rows[*ix].key()) && open.as_deref() != Some(self.rows[*ix].key()))
            .collect();
        self.reveals.retain(|k, _| open.as_deref() == Some(k.as_str()));
        for ix in settled {
            self.list.remeasure_items(ix..ix + 1);
        }
    }

    // ---- actions ----

    /// Whether Review changes has anything to show here: the session's
    /// folder is in a git work tree. A remote host's folder can't be looked
    /// at from here, so it's offered there (the block says when it's not).
    pub(super) fn reviewable(&self) -> bool {
        if self.host.is_some() {
            return true;
        }
        let cwd = self.mirror().map(|m| m.info.cwd.clone()).filter(|c| !c.is_empty()).or_else(|| self.cwd.clone());
        let Some(cwd) = cwd else { return false };
        let mut known = self.git_repo.borrow_mut();
        match &*known {
            Some((dir, repo)) if *dir == cwd => *repo,
            _ => {
                let repo = in_work_tree(std::path::Path::new(&cwd));
                *known = Some((cwd, repo));
                repo
            }
        }
    }

    fn mirror(&self) -> Option<&otto_client::SessionMirror> {
        self.state.as_ref().map(|s| &s.mirror)
    }

    /// Text as shown (`transcript::display`) for the shown session's folder.
    fn shown(&self, text: &str) -> String {
        let cwd = self.mirror().map(|m| m.info.cwd.as_str()).filter(|c| !c.is_empty()).or(self.cwd.as_deref());
        transcript::display(text, cwd, self.home.as_deref())
    }

    fn editor_event(&mut self, event: &EditorEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            EditorEvent::Submit => {
                // `/rename <title>` renames at once; a bare `/rename` edits the header's title.
                if rename::slash_rename(self.editor.read(cx).text()).is_some() {
                    return self.run_slash(SlashAct::Rename, window, cx);
                }
                if matches!(self.overlay, Some(Overlay::Slash | Overlay::Mention | Overlay::Agents | Overlay::Effort | Overlay::Menu))
                    && self.overlay_count(cx) > 0
                {
                    self.activate_choice(self.selected, window, cx);
                } else {
                    self.set_overlay(None, cx);
                    self.submit(window, cx);
                }
            }
            EditorEvent::Escape => {
                if self.overlay == Some(Overlay::Slash) {
                    self.slash_dismissed = true;
                    self.set_overlay(None, cx);
                } else if self.overlay == Some(Overlay::Mention) {
                    self.mention.dismissed = self.mention.at.as_ref().map(|a| a.0.start);
                    self.set_overlay(None, cx);
                } else if self.overlay.is_some() {
                    self.close_overlay(window, cx);
                } else if self.escape_setup(cx) {
                    // Declined the setup card: `Not now`.
                } else if let Some(question) = self.live_form().filter(|_| self.editor.read(cx).text().trim().is_empty()) {
                    self.answer_form(question, otto_proto::QuestionAction::Cancel, "Cancelled".into(), None, cx);
                } else if self.mirror().is_some_and(|m| !m.pending_approvals.is_empty()) {
                    self.answer_approval(ApprovalDecision::Deny, cx);
                } else if self.running && self.editor.read(cx).text().trim().is_empty() && self.attachments.is_empty() {
                    self.stop(cx);
                }
            }
            EditorEvent::Changed => {
                // A draft put back after a failed send keeps the notice saying why.
                if !std::mem::take(&mut self.restored) {
                    self.notice = None;
                }
                self.sync_slash(cx);
                self.sync_mention(cx);
            }
            // The caret moved (keys, a click): the `@` popup and a skill's `/` follow it.
            EditorEvent::Moved => {
                self.sync_slash(cx);
                self.sync_mention(cx);
            }
            EditorEvent::Nav(nav) => {
                let count = self.overlay_count(cx);
                match nav {
                    Nav::Up => self.selected = self.selected.checked_sub(1).unwrap_or(count.saturating_sub(1)),
                    Nav::Down => self.selected = if count == 0 { 0 } else { (self.selected + 1) % count },
                    Nav::Tab if count > 0 => return self.activate_choice(self.selected, window, cx),
                    Nav::Tab => {}
                }
                if self.overlay == Some(Overlay::Mention) {
                    self.mention.scroll.scroll_to_item(mention::child(&self.mention_choices(), self.selected));
                }
                self.reveal_pick = true;
                cx.notify();
            }
            EditorEvent::Files(paths) => self.attach_paths(paths.clone(), cx),
            EditorEvent::Image(png) => {
                let png = png.clone();
                let read = cx.background_executor().spawn(async move { Attachment::new("Pasted image.png".into(), png) });
                cx.spawn(async move |this, cx| {
                    let attachment = read.await;
                    let _ = this.update(cx, |this, cx| this.add_attachments(vec![attachment], cx));
                })
                .detach();
            }
        }
    }

    /// Open, filter or close the slash menu as the composer's text (or, for a skill's `/` later in the text, its
    /// caret) changes. A `/` asks otto for the project's skills once; a skill's `/` opens only when one matches.
    fn sync_slash(&mut self, cx: &mut Context<Self>) {
        let at = self.slash_at(cx).filter(|_| self.mention_query(cx).is_none());
        let Some(at) = at else {
            (self.slash_dismissed, self.skills_asked, self.slash_seen) = (false, false, None);
            if self.overlay == Some(Overlay::Slash) {
                self.set_overlay(None, cx);
            }
            cx.notify();
            return;
        };
        if !std::mem::replace(&mut self.skills_asked, true) {
            self.reload_skills(cx);
        }
        let open = !self.slash_dismissed && self.composer_visible() && (at.commands || !slash_rows(&at, &self.skills).is_empty());
        let seen = Some((at.range.start, at.query.clone()));
        if open {
            let fresh = self.overlay != Some(Overlay::Slash) || self.slash_seen != seen;
            if self.overlay != Some(Overlay::Slash) {
                self.set_overlay(Some(Overlay::Slash), cx);
            }
            if fresh {
                self.selected = 0;
                self.pick_scroll.set_offset(gpui::Point::default());
            }
        } else if self.overlay == Some(Overlay::Slash) {
            self.set_overlay(None, cx);
        }
        self.slash_seen = seen;
        cx.notify();
    }

    /// The `/` query at the composer's caret, if any ([`slash_at`]).
    fn slash_at(&self, cx: &gpui::App) -> Option<SlashAt> {
        let e = self.editor.read(cx);
        slash_at(e.text(), e.caret(), e.chips())
    }

    /// The project whose skills a `/` lists: the shown session's, else the pane's (its root).
    fn skills_root(&self) -> Option<String> {
        let session = self.mirror().and_then(|m| self.projects.iter().find(|p| p.id == m.info.project_id)).map(|p| p.root.clone());
        session.or_else(|| self.project.as_ref().map(|p| p.root.clone())).or_else(|| self.files_cwd())
    }

    /// `skills.list` for [`Self::skills_root`], then the `/` menu again (a skill's `/` may open now).
    fn reload_skills(&mut self, cx: &mut Context<Self>) {
        let root = self.skills_root();
        self.run(
            cx,
            move |c| async move { c.skills_list(root).await },
            |this, result, cx| {
                if let Ok(skills) = result {
                    this.skills = skills;
                }
                if this.skills_asked {
                    this.sync_slash(cx);
                }
            },
        );
    }

    /// The `@query` at the composer's caret, if any.
    fn mention_query(&self, cx: &gpui::App) -> Option<(std::ops::Range<usize>, String)> {
        let e = self.editor.read(cx);
        mention::query(e.text(), e.caret(), e.chips()).map(|(range, query)| (range, query.to_owned()))
    }

    /// Open, filter or close the `@` popup as the composer's text changes; a new query asks otto for paths.
    fn sync_mention(&mut self, cx: &mut Context<Self>) {
        let found = self.mention_query(cx);
        if self.mention.dismissed.is_some() && found.as_ref().map(|f| f.0.start) != self.mention.dismissed {
            self.mention.dismissed = None;
        }
        match found.filter(|_| self.mention.dismissed.is_none() && self.composer_visible()) {
            Some((range, query)) => {
                let fresh = self.mention.at.as_ref().is_none_or(|(_, q)| *q != query);
                // Just opened: no paths yet (the popup shows the agents and a loading row).
                if self.mention.at.is_none() {
                    self.mention.files = None;
                    self.mention.studio.clear();
                }
                self.mention.at = Some((range, query.clone()));
                if self.overlay != Some(Overlay::Mention) {
                    self.set_overlay(Some(Overlay::Mention), cx);
                    // Its media models, fresh each time: a key added since, or a catalog fetched since, shows.
                    self.reload_media(cx);
                }
                if fresh {
                    self.selected = 0;
                    self.mention.scroll.scroll_to_item(0);
                    self.complete_files(query, cx);
                }
            }
            None => {
                self.mention.at = None;
                if self.overlay == Some(Overlay::Mention) {
                    self.set_overlay(None, cx);
                }
            }
        }
    }

    /// The session's folder (paths in mentions are relative to it).
    fn files_cwd(&self) -> Option<String> {
        self.mirror()
            .map(|m| m.info.cwd.clone())
            .filter(|c| !c.is_empty())
            .or_else(|| self.project.as_ref().map(|p| p.root.clone()))
            .or_else(|| self.cwd.clone())
    }

    /// `files.complete` and `studio.mentions` for `query` once typing pauses (a `canvas#…` query: only
    /// `studio.mentions`, for that canvas's nodes, its reply standing for the paths' too); a reply to an older query
    /// is dropped.
    fn complete_files(&mut self, query: String, cx: &mut Context<Self>) {
        let Some(cwd) = self.files_cwd() else {
            self.mention.files = Some(Vec::new());
            self.mention.studio.clear();
            return;
        };
        let nodes = mention::node_query(&query).is_some();
        if nodes {
            self.mention.files = None;
        }
        self.mention.asked += 1;
        let asked = self.mention.asked;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(mention::DEBOUNCE).await;
            let _ = this.update(cx, |this, cx| {
                if this.mention.asked != asked {
                    return;
                }
                // Not a studio (or an otto without it): none, quietly.
                let (studio_cwd, studio_query) = (cwd.clone(), query.clone());
                this.run(
                    cx,
                    move |c| async move { c.studio_mentions(&studio_cwd, &studio_query, mention::STUDIO_ASK).await },
                    move |this, result, cx| {
                        let found = result.unwrap_or_default();
                        cx.default_global::<mention::StudioNames>().add(&found);
                        if this.mention.asked == asked {
                            this.mention.studio = found;
                            if nodes {
                                this.mention.files = Some(Vec::new());
                            }
                        }
                    },
                );
                if nodes {
                    return;
                }
                this.run(
                    cx,
                    move |c| async move { c.files_complete(&cwd, &query, mention::FILES).await },
                    move |this, result, _| {
                        if this.mention.asked == asked {
                            this.mention.files = Some(result.unwrap_or_default());
                        }
                    },
                );
            });
        })
        .detach();
    }

    fn mention_choices(&self) -> Vec<mention::Choice> {
        self.mention
            .at
            .as_ref()
            .map(|(_, query)| {
                mention::choices(&self.agent_choices(), &self.mention.studio, self.media_status(), query, self.mention.files.as_deref())
            })
            .unwrap_or_default()
    }

    fn slash_choices(&self, cx: &gpui::App) -> Vec<SlashChoice> {
        self.slash_at(cx).map(|at| slash_rows(&at, &self.skills)).unwrap_or_default()
    }

    fn run_slash(&mut self, act: SlashAct, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.editor.read(cx).text().to_owned();
        self.editor.update(cx, |e, cx| e.set_text("", cx));
        self.set_overlay(None, cx);
        match act {
            SlashAct::New => self.new_session(window, cx),
            SlashAct::Clear => {
                self.attachments.clear();
                self.new_session(window, cx);
            }
            SlashAct::Sessions => self.open_overlay(Overlay::Sessions, window, cx),
            SlashAct::Model => self.open_overlay(Overlay::Models, window, cx),
            SlashAct::Agent => self.open_overlay(Overlay::Agents, window, cx),
            SlashAct::Effort => self.open_overlay(Overlay::Effort, window, cx),
            SlashAct::Mode(mode) => self.set_mode(mode, cx),
            SlashAct::Providers => self.open_otto_settings(settings::Entry::Providers, window, cx),
            SlashAct::Settings => self.open_otto_settings(settings::Entry::Slash, window, cx),
            SlashAct::Compact => self.compact(cx),
            // `/rename <title>` renames at once; a bare `/rename` edits the header's title.
            SlashAct::Rename => match (rename::slash_rename(&typed).filter(|t| !t.is_empty()), self.session_id.clone()) {
                (Some(title), Some(id)) => {
                    if let Some(title) = rename::rename_to(title, &self.header_title().unwrap_or_default()) {
                        self.rename(id, title, cx);
                    }
                }
                _ => self.rename_shown(window, cx),
            },
        }
        cx.notify();
    }

    /// Whether the shown session is being compacted (`/compact`).
    fn compacting(&self) -> bool {
        self.compacting.is_some() && self.compacting == self.session_id
    }

    /// `/compact`: summarize the shown session's history on its own otto; the transcript shows it as it runs
    /// (otto's `compaction.*` events). Sending waits until it ends.
    fn compact(&mut self, cx: &mut Context<Self>) {
        let session = self.updatable();
        if let Some(why) = compact_refusal(session.is_some(), self.running, self.compacting()) {
            // Clearing `/compact` from the composer keeps it.
            self.notice = Some(why.into());
            self.restored = true;
            return;
        }
        let Some(id) = session else { return };
        self.notice = None;
        self.compacting = Some(id.clone());
        self.run(
            cx,
            move |c| async move { c.compact(&id).await },
            |this, result, cx| {
                this.compacting = None;
                if let Err(error) = result {
                    this.notice = Some(format!("Couldn't compact: {error}"));
                }
                cx.notify();
            },
        );
    }

    /// Agents offered by the picker (name, description).
    fn agent_choices(&self) -> Vec<(String, String)> {
        let agents: Vec<(String, String)> =
            self.catalog.as_ref().map(|c| c.agents.iter().map(|a| (a.name.clone(), a.description.clone())).collect()).unwrap_or_default();
        if agents.is_empty() { vec![("build".into(), String::new())] } else { agents }
    }

    /// Rows of the open overlay, for keyboard selection.
    fn overlay_count(&self, cx: &gpui::App) -> usize {
        match self.overlay {
            Some(Overlay::Sessions) => self.session_choices(cx).len() + 2,
            Some(Overlay::Projects) if self.relocate.as_ref().is_some_and(|r| r.typing) => 1,
            Some(Overlay::Projects) => self.project_choices(cx).len() + 1,
            Some(Overlay::Models) => self.model_choices(cx).len(),
            Some(Overlay::Agents) => self.agent_choices().len(),
            Some(Overlay::Effort) => EFFORTS.len(),
            Some(Overlay::Menu) => MENU_ROWS,
            Some(Overlay::Slash) => self.slash_choices(cx).len(),
            Some(Overlay::Mention) => mention::pickable(&self.mention_choices()),
            Some(Overlay::Usage) | None => 0,
        }
    }

    /// The one way overlays change: the shown one, its motion and the composer's key routing.
    fn set_overlay(&mut self, overlay: Option<Overlay>, cx: &mut Context<Self>) {
        let now = Instant::now();
        let reduce = cx.reduce_motion();
        if let Some(o) = overlay {
            if self.overlay_shown != Some(o) || !self.overlay_anim.on() {
                self.overlay_anim = crate::motion::Toggle::new(false, crate::motion::UI_FAST);
            }
            self.overlay_shown = Some(o);
            self.overlay_anim.set(true, now, reduce);
        } else {
            self.overlay_anim.set(false, now, reduce);
        }
        self.overlay = overlay;
        if overlay != Some(Overlay::Projects) {
            self.relocate = None;
        }
        if overlay != Some(Overlay::Sessions) {
            self.switcher_closed();
        }
        let nav = matches!(overlay, Some(Overlay::Slash | Overlay::Mention | Overlay::Agents | Overlay::Effort | Overlay::Menu));
        self.editor.update(cx, |e, _| e.nav = nav);
        cx.notify();
    }

    /// Change a pending input's delivery (`Some`) or withdraw it (`None`); the
    /// queue bar shows the edit at once and drops it if otto refuses.
    pub(super) fn edit_queued(&mut self, input_id: String, delivery: Option<Delivery>, cx: &mut Context<Self>) {
        let Some(id) = self.session_id.clone() else { return };
        self.queue_edits.insert(input_id.clone(), delivery);
        let key = input_id.clone();
        self.run(
            cx,
            move |c| async move {
                match delivery {
                    Some(delivery) => c.queue_update(&id, &input_id, delivery).await,
                    None => c.queue_remove(&id, &input_id).await,
                }
            },
            move |this, result, _| {
                if let Err(error) = result {
                    this.notice = Some(error);
                    this.queue_edits.remove(&key);
                }
            },
        );
    }

    /// The queue bar's rows: pending steers first (`Next step`), then inputs
    /// waiting for the turn to end (`After turn`), with edits in flight applied.
    pub(super) fn queue_rows(&self) -> Vec<QueueRow> {
        let queue = self.mirror().map(|m| m.queue.as_slice()).unwrap_or_default();
        // A steer otto already lists (by id, or by text before its id is known) shows once, as otto's.
        let mut listed: Vec<String> = queue.iter().map(|q| input_text(&q.input)).collect();
        let mut rows: Vec<QueueRow> = self
            .steers
            .iter()
            .filter(|s| {
                if s.id.as_ref().is_some_and(|id| queue.iter().any(|q| &q.id == id)) {
                    return false;
                }
                let Some(i) = listed.iter().position(|t| t.trim() == s.text) else { return true };
                listed.remove(i);
                false
            })
            .map(|s| QueueRow { id: None, text: s.text.clone(), steer: true })
            .collect();
        if let Some(m) = self.mirror() {
            for q in m.queue.iter().filter(|q| !q.input.is_empty()) {
                let delivery = match self.queue_edits.get(&q.id) {
                    Some(None) => continue,
                    Some(Some(d)) => *d,
                    None => q.delivery,
                };
                rows.push(QueueRow { id: Some(q.id.clone()), text: input_text(&q.input), steer: delivery == Delivery::Steer });
            }
        }
        rows.sort_by_key(|r| !r.steer);
        rows
    }

    /// An input on its way: shown until the session has one more user item with its text.
    fn pending(&self, text: &str, chips: Vec<mention::Chip>) -> Pending {
        let text = text.trim().to_owned();
        let users = user_count(&self.built, &text);
        Pending { text, chips, users, at: Instant::now(), id: None }
    }

    /// The transcript plus the optimistic bubble of a prompt otto hasn't recorded yet.
    fn show_rows(&mut self) {
        let users = |p: &Pending| user_count(&self.built, &p.text) > p.users;
        if let Some(p) = self.optimistic.take_if(|p| users(p)) {
            // The real item takes the bubble's place without fading in again.
            if let Some(Row::User { key, .. }) = self.built.iter().rev().find(|r| matches!(r, Row::User { text, .. } if *text == p.text)) {
                self.entered.remove(OPTIMISTIC);
                self.entered.insert(key.clone(), p.at.checked_sub(ENTER).unwrap_or(p.at));
            }
        }
        let built = &self.built;
        // A steer leaves the pane's list once it landed or otto's queue lists it.
        let queue = self.state.as_ref().map(|s| s.mirror.queue.as_slice()).unwrap_or_default();
        self.steers.retain(|p| user_count(built, &p.text) <= p.users && !p.id.as_ref().is_some_and(|id| queue.iter().any(|q| &q.id == id)));
        self.queue_edits.retain(|id, edit| queue.iter().any(|q| &q.id == id && Some(q.delivery) != *edit));
        let mut rows = self.built.clone();
        if let Some(p) = self.optimistic.as_ref().filter(|p| !p.text.is_empty()) {
            std::sync::Arc::make_mut(&mut rows).push(Row::User {
                key: OPTIMISTIC.to_owned(),
                text: p.text.clone(),
                files: Vec::new(),
                mentions: p.chips.clone(),
            });
        }
        self.sync_rows(rows);
    }

    /// Sent, and the turn hasn't been seen running yet: the activity row shows at once.
    fn awaiting(&self) -> bool {
        self.sent_at.is_some_and(|at| at.elapsed() < AWAIT)
    }

    /// ⏎: sends; while a turn runs it steers (the agent reads it at its next step).
    fn submit(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        // Waiting for the host or a compaction: the text stays until it can go.
        if self.reconnecting() || self.compacting() {
            return;
        }
        let delivery = if self.running { Delivery::Steer } else { Delivery::Queue };
        let (text, chips) = {
            let e = self.editor.read(cx);
            let lead = e.text().len() - e.text().trim_start().len();
            let text = e.text().trim().to_owned();
            let chips = mention::within(e.text(), e.chips(), lead, lead + text.len());
            (text, chips)
        };
        // The composer answers the card's question, a child's too.
        let question = match self.live_card() {
            Some((_, _, Card::Question(q))) => Some(q.question_id),
            _ => None,
        };
        if let (Some(question), false) = (question, text.is_empty()) {
            self.editor.update(cx, |e, cx| e.set_text("", cx));
            self.answer_question(question, text, cx);
            return;
        }
        if text.is_empty() && self.attachments.is_empty() {
            if self.live_form().is_some() {
                self.submit_form(cx);
                return;
            }
            if self.mirror().is_some_and(|m| !m.pending_approvals.is_empty()) {
                self.answer_approval(ApprovalDecision::Allow, cx);
            }
            return;
        }
        if !self.catalog.as_ref().is_some_and(Catalog::any_signed_in) {
            return;
        }
        // A new session needs its project (still loading after a move): the text stays.
        if (self.session_id.is_none() || self.error.is_some()) && self.project.is_none() {
            return;
        }
        self.editor.update(cx, |e, cx| e.set_text("", cx));
        self.list.set_follow_mode(gpui::FollowMode::Tail);
        self.unseen = false;
        // Uploaded to the session first; the prompt names them (kept if the send fails).
        let files = std::mem::take(&mut self.attachments);
        let uploads: Vec<Attachment> = files.clone();
        let words = mention::input(&text, &chips);
        if self.error.is_some() {
            // The shown session can't be opened: this prompt starts a new one.
            self.session_id = None;
        }
        // Feedback at once: a steer waits in the queue bar until it lands; a
        // prompt shows its bubble and the activity row before otto confirms.
        if delivery == Delivery::Steer {
            self.steers.push(self.pending(&text, Vec::new()));
        } else {
            self.optimistic = Some(self.pending(&text, chips.clone()));
            self.entered.insert(OPTIMISTIC.to_owned(), Instant::now());
            self.sent_at = Some(Instant::now());
            self.running_since = Some(self.now());
            self.show_rows();
        }
        if let Some(id) = self.session_id.clone() {
            let steer = delivery == Delivery::Steer;
            let chips = chips.clone();
            self.run(
                cx,
                move |c| async move {
                    let input = upload(&c, &id, uploads, words).await?;
                    c.prompt(&id, input, delivery).await
                },
                move |this, result, cx| match result {
                    // Known by id from now on: it leaves the pane's list once otto's queue has it.
                    Ok(accepted) if steer => {
                        if let Some(p) = this.steers.iter_mut().find(|p| p.text == text && p.id.is_none()) {
                            p.id = Some(accepted.input_id);
                        }
                        this.show_rows();
                    }
                    Ok(_) => {}
                    Err(error) => this.unsend(text, chips, files, error, cx),
                },
            );
            return;
        }
        let Some(project) = self.project.as_ref().map(|p| p.id.clone()) else { return };
        let options = SessionCreateOptions {
            project_id: Some(project),
            agent: self.choice.agent.clone(),
            approval_mode: Some(self.choice.mode),
            provider: self.choice.model.as_ref().map(|m| m.0.clone()),
            model: self.choice.model.as_ref().map(|m| m.1.clone()),
            effort: self.choice.effort,
            ..SessionCreateOptions::default()
        };
        self.run(
            cx,
            move |c| async move {
                let info = c.session_create(options).await?;
                let input = upload(&c, &info.id, uploads, words).await?;
                c.prompt(&info.id, input, Delivery::Queue).await?;
                Ok(info)
            },
            move |this, result, cx| match result {
                Ok(info) => {
                    this.session_id = Some(info.id.clone());
                    this.left = None;
                    this.fresh = true;
                    cx.emit(AgentPaneEvent::Session { session_id: info.id.clone(), title: info.title.clone() });
                    this.follow(cx);
                    this.refresh_sessions(cx);
                }
                Err(error) => this.unsend(text, chips, files, error, cx),
            },
        );
    }

    /// A send failed: its optimistic feedback goes, the draft returns to the
    /// composer with its chips and attachments and the notice says why.
    fn unsend(&mut self, text: String, chips: Vec<mention::Chip>, files: Vec<Attachment>, error: String, cx: &mut Context<Self>) {
        self.steers.retain(|s| s.text != text);
        if self.optimistic.as_ref().is_some_and(|p| p.text == text) {
            self.optimistic = None;
            self.sent_at = None;
            self.show_rows();
        }
        self.notice = Some(error);
        self.restored = true;
        if self.attachments.is_empty() {
            self.attachments = files;
        }
        self.editor.update(cx, |e, cx| e.set_content(text, chips, cx));
    }

    /// Review changes: the whole session's, from its first snapshotted turn to its last.
    fn review_session(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session_id.clone() else {
            self.notice = Some("Nothing to review yet: no session".into());
            return cx.notify();
        };
        let scope = crate::changes_block::session_scope(self.mirror().map(|m| m.turns.as_slice()).unwrap_or_default());
        cx.emit(AgentPaneEvent::Review { scope, session });
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        self.sent_at = None;
        let Some(id) = self.session_id.clone() else { return };
        self.run(
            cx,
            move |c| async move { c.cancel(&id).await },
            |this, result, _| {
                if let Err(error) = result {
                    this.notice = Some(error);
                }
            },
        );
    }

    /// Ask the user message `key` again: its text and mentions (its files aren't sent again).
    fn retry(&mut self, key: &str, cx: &mut Context<Self>) {
        let Some(id) = self.session_id.clone() else { return };
        let Some(input) = self.mirror().and_then(|m| m.items.iter().find(|i| i.id == key)).map(mention::retry_input) else { return };
        if input.is_empty() {
            return;
        }
        self.list.set_follow_mode(gpui::FollowMode::Tail);
        self.run(
            cx,
            move |c| async move { c.prompt(&id, input, Delivery::Queue).await },
            |this, result, _| {
                if let Err(error) = result {
                    this.notice = Some(error);
                }
            },
        );
    }

    /// Answer the card's approval: the shown session's, or a waiting child's (the user's click either way).
    fn answer_approval(&mut self, decision: ApprovalDecision, cx: &mut Context<Self>) {
        let Some((id, _, Card::Approval(a, _))) = self.live_card() else { return };
        let approval = a.approval_id;
        self.subs.waits.iter_mut().filter(|w| w.id == id).for_each(|w| w.approvals.retain(|a| a.approval_id != approval));
        self.run(
            cx,
            move |c| async move { c.approval_answer(&id, &approval, decision, None).await },
            |this, result, _| {
                if let Err(error) = result {
                    this.notice = Some(error);
                }
            },
        );
    }

    /// Answer question `question` of the shown session, or of the waiting child that asked it.
    fn answer_question(&mut self, question: String, answer: String, cx: &mut Context<Self>) {
        let child = self.subs.waits.iter_mut().find(|w| w.questions.iter().any(|q| q.question_id == question)).map(|w| {
            w.questions.retain(|q| q.question_id != question);
            w.id.clone()
        });
        let Some(id) = child.or_else(|| self.session_id.clone()) else { return };
        self.run(
            cx,
            move |c| async move { c.question_answer(&id, &question, answer).await },
            |this, result, _| {
                if let Err(error) = result {
                    this.notice = Some(error);
                }
            },
        );
    }

    fn set_mode(&mut self, mode: ApprovalMode, cx: &mut Context<Self>) {
        self.choice.mode = mode;
        self.set_overlay(None, cx);
        let Some(id) = self.session_id.clone() else { return };
        self.run(
            cx,
            move |c| async move { c.call(Method::SessionSetMode { session_id: id, approval_mode: mode }).await },
            |this, result, _| {
                if let Err(error) = result {
                    this.notice = Some(error);
                }
            },
        );
    }

    /// The shown session, when the pane can change it (else picks go to the next new session).
    fn updatable(&self) -> Option<String> {
        self.session_id.clone().filter(|_| self.error.is_none() && self.state.is_some())
    }

    fn set_model(&mut self, model: (String, String), cx: &mut Context<Self>) {
        if self.updatable().is_none() {
            self.choice.model = Some(model);
            return;
        }
        let (provider, id) = model.clone();
        self.update.model = Some(model);
        self.update_session(otto_client::SessionUpdate { provider: Some(provider), model: Some(id), ..Default::default() }, cx);
    }

    fn set_agent(&mut self, agent: String, cx: &mut Context<Self>) {
        if self.updatable().is_none() {
            self.choice.agent = Some(agent);
            return;
        }
        self.update.agent = Some(agent.clone());
        self.update_session(otto_client::SessionUpdate { agent: Some(agent), ..Default::default() }, cx);
    }

    /// The effort menu: a level, or `None` for the default (the agent's, else the model's).
    pub(super) fn set_effort(&mut self, effort: Option<Effort>, cx: &mut Context<Self>) {
        if self.updatable().is_none() {
            self.choice.effort = effort;
            cx.notify();
            return;
        }
        self.update.effort = Some(effort);
        self.update_session(otto_client::SessionUpdate { effort, reset_effort: effort.is_none(), ..Default::default() }, cx);
    }

    /// `session.update` of the shown session; it shows at once, and otto's
    /// `session.changed` confirms it. A refusal drops it and says why.
    fn update_session(&mut self, update: otto_client::SessionUpdate, cx: &mut Context<Self>) {
        let Some(id) = self.updatable() else { return };
        let generation = self.generation;
        let sent = update.clone();
        self.run(
            cx,
            move |c| async move { c.session_update(&id, update).await },
            move |this, result, _| {
                if this.generation != generation {
                    return;
                }
                match result {
                    // Shown as otto has it until the session's own state catches up.
                    Ok(info) => {
                        if sent.agent.is_some() {
                            this.update.agent = Some(info.agent.clone());
                        }
                        if sent.model.is_some() {
                            this.update.model = Some((info.provider.clone(), info.model.clone()));
                        }
                        if sent.effort.is_some() || sent.reset_effort {
                            this.update.effort = Some(info.effort);
                        }
                        if let Some(state) = &this.state {
                            this.update.reconcile(&state.mirror.info);
                        }
                    }
                    Err(error) => {
                        this.notice = Some(error);
                        if sent.agent.is_some() {
                            this.update.agent = None;
                        }
                        if sent.model.is_some() {
                            this.update.model = None;
                        }
                        if sent.effort.is_some() || sent.reset_effort {
                            this.update.effort = None;
                        }
                    }
                }
            },
        );
        cx.notify();
    }

    /// The shown session's effort (with an update in flight), else the next session's.
    pub(super) fn effort(&self) -> Option<Effort> {
        match self.mirror() {
            Some(m) => self.update.effort.unwrap_or(m.info.effort),
            None => self.choice.effort,
        }
    }

    /// The agent the next prompt runs with.
    pub(super) fn agent_name(&self) -> String {
        self.update
            .agent
            .clone()
            .or_else(|| self.mirror().map(|m| m.info.agent.clone()))
            .or_else(|| self.choice.agent.clone())
            .unwrap_or_else(|| "build".into())
    }

    fn new_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_overlay(None, cx);
        self.forget_sends();
        if let Some(left) = self.session_id.take() {
            self.left = Some(left);
            self.follow(cx);
        }
        self.focus_composer(window, cx);
    }

    fn pick_session(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.set_overlay(None, cx);
        if self.session_id.as_deref() != Some(id.as_str()) {
            self.forget_sends();
            let title = self.sessions.iter().find(|s| s.id == id).map(|s| s.title.clone()).unwrap_or_default();
            self.left = None;
            self.session_id = Some(id.clone());
            self.follow(cx);
            cx.emit(AgentPaneEvent::Session { session_id: id, title });
        }
        self.focus_composer(window, cx);
    }

    /// Leaving the shown session: its in-flight feedback stays with it.
    fn forget_sends(&mut self) {
        self.optimistic = None;
        self.steers.clear();
        self.queue_edits.clear();
        self.sent_at = None;
    }

    fn open_overlay(&mut self, overlay: Overlay, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay == Some(overlay) {
            self.close_overlay(window, cx);
            return;
        }
        if self.pressed_out.take().is_some_and(|(o, at)| reopens(o, at.elapsed(), overlay)) {
            return;
        }
        self.relocate = None;
        self.set_overlay(Some(overlay), cx);
        // The effort menu opens on the current level.
        self.selected =
            if overlay == Overlay::Effort { EFFORTS.iter().position(|e| *e == self.effort()).unwrap_or(0) } else { first_choice(overlay) };
        self.filter.update(cx, |f, cx| f.replace_text("", cx));
        self.pick_scroll.set_offset(gpui::Point::default());
        self.reveal_pick = true;
        match overlay {
            Overlay::Sessions => {
                self.refresh_sessions(cx);
                self.filter.update(cx, |f, cx| f.set_placeholder("Filter sessions", cx));
                let focus = self.filter.read(cx).focus.clone();
                window.focus(&focus, cx);
            }
            Overlay::Projects => {
                self.run(
                    cx,
                    |c| async move { c.project_list().await },
                    |this, result, _| match result {
                        Ok(projects) => this.projects = projects,
                        Err(error) => this.notice = Some(error),
                    },
                );
                self.filter.update(cx, |f, cx| f.set_placeholder("Filter projects", cx));
                let focus = self.filter.read(cx).focus.clone();
                window.focus(&focus, cx);
            }
            Overlay::Models => {
                self.reload_catalog(cx);
                self.filter.update(cx, |f, cx| f.set_placeholder("Filter models", cx));
                let focus = self.filter.read(cx).focus.clone();
                window.focus(&focus, cx);
            }
            Overlay::Usage => self.focus_composer(window, cx),
            Overlay::Agents | Overlay::Effort | Overlay::Menu | Overlay::Slash | Overlay::Mention => self.focus_composer(window, cx),
        }
        cx.notify();
    }

    fn close_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay == Some(Overlay::Slash) {
            self.slash_dismissed = true;
        }
        if self.overlay == Some(Overlay::Mention) {
            self.mention.dismissed = self.mention.at.as_ref().map(|a| a.0.start);
        }
        self.set_overlay(None, cx);
        self.focus_composer(window, cx);
        cx.notify();
    }

    /// A press outside the open popover closes it (as esc would) and leaves focus to what was pressed; only
    /// focus left on the popover's own filter (pressed on bare chrome) comes back to the composer.
    pub(super) fn dismiss_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay == Some(Overlay::Slash) {
            self.slash_dismissed = true;
        }
        if self.overlay == Some(Overlay::Mention) {
            self.mention.dismissed = self.mention.at.as_ref().map(|a| a.0.start);
        }
        self.pressed_out = self.overlay.map(|o| (o, Instant::now()));
        self.set_overlay(None, cx);
        let filter = self.filter.read(cx).focus.clone();
        cx.defer_in(window, move |this, window, cx| {
            if filter.is_focused(window) && this.overlay.is_none() {
                this.focus_composer(window, cx);
            }
        });
    }

    fn filter_event(&mut self, event: &FieldEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(overlay) = self.overlay.filter(|o| matches!(o, Overlay::Sessions | Overlay::Projects | Overlay::Models)) else {
            return;
        };
        let count = self.overlay_count(cx);
        if self.relocate.as_ref().is_some_and(|r| r.typing) && matches!(event, FieldEvent::Submit) {
            return self.submit_path(window, cx);
        }
        match event {
            FieldEvent::Changed(_) => {
                self.selected = first_choice(overlay);
                self.pick_scroll.set_offset(gpui::Point::default());
            }
            FieldEvent::Up => {
                self.selected = self.selected.checked_sub(1).unwrap_or(count.saturating_sub(1));
                self.reveal_pick = true;
            }
            FieldEvent::Down => {
                self.selected = if count == 0 { 0 } else { (self.selected + 1) % count };
                self.reveal_pick = true;
            }
            FieldEvent::Cancel => return self.close_overlay(window, cx),
            FieldEvent::Submit => return self.activate_choice(self.selected, window, cx),
        }
        cx.notify();
    }

    fn activate_choice(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        match self.overlay {
            // The project row, the sessions, then New session.
            Some(Overlay::Sessions) => match index.checked_sub(1) {
                None => self.open_overlay(Overlay::Projects, window, cx),
                Some(i) => match self.session_choices(cx).get(i) {
                    Some(s) => {
                        let id = s.id.clone();
                        self.pick_session(id, window, cx);
                    }
                    None => self.new_session(window, cx),
                },
            },
            // Recent projects, then Open folder… (Choose folder… while moving a session).
            Some(Overlay::Projects) if self.relocate.is_some() => self.pick_folder(index, window, cx),
            Some(Overlay::Projects) => match self.project_choices(cx).get(index) {
                Some(p) => {
                    let root = p.root.clone();
                    self.switch_project(root, window, cx);
                }
                None => self.open_folder(window, cx),
            },
            Some(Overlay::Models) => {
                if let Some(m) = self.model_choices(cx).get(index) {
                    let model = (m.provider.as_str().to_owned(), m.id.clone());
                    self.set_model(model, cx);
                }
                self.close_overlay(window, cx);
            }
            Some(Overlay::Agents) => {
                if let Some((name, _)) = self.agent_choices().into_iter().nth(index) {
                    self.set_agent(name, cx);
                }
                self.close_overlay(window, cx);
            }
            Some(Overlay::Effort) => {
                if let Some(effort) = EFFORTS.get(index) {
                    self.set_effort(*effort, cx);
                }
                self.close_overlay(window, cx);
            }
            Some(Overlay::Menu) => match index {
                0 => self.set_mode(ApprovalMode::Auto, cx),
                1 => self.set_mode(ApprovalMode::AskOnEffects, cx),
                2 => self.new_session(window, cx),
                3 => self.open_overlay(Overlay::Sessions, window, cx),
                4 => {
                    self.close_overlay(window, cx);
                    self.rename_shown(window, cx);
                }
                5 => {
                    self.close_overlay(window, cx);
                    self.review_session(cx);
                }
                _ => self.open_otto_settings(settings::Entry::Providers, window, cx),
            },
            Some(Overlay::Slash) => match (self.slash_choices(cx).into_iter().nth(index), self.slash_at(cx)) {
                (Some(SlashChoice::Command(c)), _) => self.run_slash(c.act, window, cx),
                // The `/query` becomes the skill's chip, the caret after it to type the request.
                (Some(SlashChoice::Skill { name, .. }), Some(at)) => {
                    self.editor.update(cx, |e, cx| e.insert_chip(at.range, otto_proto::MentionKind::Skill, name, cx));
                }
                _ => {}
            },
            Some(Overlay::Mention) => {
                // The `@word` at the caret now (it may have moved since the popup opened).
                if let (Some((kind, target)), Some((range, _))) =
                    (self.mention_choices().get(index).and_then(mention::Choice::mention), self.mention_query(cx))
                {
                    self.editor.update(cx, |e, cx| e.insert_chip(range, kind, target, cx));
                }
            }
            Some(Overlay::Usage) | None => {}
        }
    }

    /// Sessions matching the filter, newest first.
    fn session_choices(&self, cx: &gpui::App) -> Vec<&SessionInfo> {
        switcher_sessions(&self.sessions, &self.filter.read(cx).text)
    }

    /// Recent projects matching the filter (most recent first), the current one included.
    fn project_choices(&self, cx: &gpui::App) -> Vec<&ProjectInfo> {
        let query = self.filter.read(cx).text.clone();
        let names = project_names(self.projects.iter().map(|p| p.root.as_str()));
        let mut list: Vec<(i32, usize, &ProjectInfo)> = self
            .projects
            .iter()
            .zip(&names)
            .enumerate()
            .filter_map(|(i, (p, (name, parent)))| {
                crate::commands::fuzzy(&query, &format!("{name} {}", parent.as_deref().unwrap_or(""))).map(|(score, _)| (score, i, p))
            })
            .collect();
        if !query.trim().is_empty() {
            list.sort_by_key(|(score, i, _)| (std::cmp::Reverse(*score), *i));
        }
        list.into_iter().map(|(_, _, p)| p).collect()
    }

    /// Models matching the filter, grouped by provider (catalog order), best match first within a group.
    fn model_choices(&self, cx: &gpui::App) -> Vec<&otto_proto::ModelInfo> {
        let query = self.filter.read(cx).text.clone();
        let Some(catalog) = &self.catalog else { return Vec::new() };
        let mut providers: Vec<&str> = Vec::new();
        for m in catalog.usable() {
            if !providers.contains(&m.provider.as_str()) {
                providers.push(m.provider.as_str());
            }
        }
        let mut list: Vec<(usize, i32, &otto_proto::ModelInfo)> = catalog
            .usable()
            .filter_map(|m| {
                let group = providers.iter().position(|p| *p == m.provider.as_str()).unwrap_or(0);
                crate::commands::fuzzy(&query, &format!("{} {} {}", m.provider, m.id, m.name)).map(|(score, _)| (group, score, m))
            })
            .collect();
        if query.trim().is_empty() {
            list.sort_by_key(|(group, _, _)| *group);
        } else {
            list.sort_by_key(|(group, score, _)| (*group, std::cmp::Reverse(*score)));
        }
        list.into_iter().map(|(_, _, m)| m).collect()
    }

    /// Pick files for the next prompt.
    fn attach_files(&mut self, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(gpui::PathPromptOptions { files: true, directories: false, multiple: true, prompt: Some("Attach".into()) });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else { return };
            let _ = this.update(cx, |this, cx| this.attach_paths(paths, cx));
        })
        .detach();
    }

    /// Dropped, pasted or picked files for the next prompt (folders are skipped).
    fn attach_paths(&mut self, paths: Vec<std::path::PathBuf>, cx: &mut Context<Self>) {
        let read =
            cx.background_executor().spawn(async move { paths.iter().filter(|p| !p.is_dir()).map(|p| Attachment::read(p)).collect::<Vec<_>>() });
        cx.spawn(async move |this, cx| {
            let read = read.await;
            let _ = this.update(cx, |this, cx| this.add_attachments(read, cx));
        })
        .detach();
    }

    /// Read attachments join the composer; a failed one says why in the notice.
    fn add_attachments(&mut self, read: Vec<Result<Attachment, String>>, cx: &mut Context<Self>) {
        let mut failed = Vec::new();
        for r in read {
            match r {
                Ok(a) => self.attachments.push(a),
                Err(e) => failed.push(e),
            }
        }
        if !failed.is_empty() {
            self.notice = Some(failed.join("; "));
        }
        cx.notify();
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let k = &event.keystroke;
        if k.key == "j" && k.modifiers.platform && !k.modifiers.shift && !k.modifiers.alt && !k.modifiers.control {
            self.open_overlay(Overlay::Sessions, window, cx);
            cx.stop_propagation();
        } else if k.key == "o"
            && k.modifiers.platform
            && !k.modifiers.shift
            && !k.modifiers.alt
            && !k.modifiers.control
            && self.overlay == Some(Overlay::Sessions)
        {
            self.move_highlighted(window, cx);
            cx.stop_propagation();
        } else if k.key == "escape" && self.overlay.is_some() {
            self.close_overlay(window, cx);
            cx.stop_propagation();
        } else if k.key == "escape" && self.signin_escape(window, cx) {
            cx.stop_propagation();
        }
    }
}

/// Key of the optimistic user bubble.
const OPTIMISTIC: &str = "optimistic-user";
/// How long a send shows activity without otto confirming the turn.
const AWAIT: Duration = Duration::from_secs(15);
/// An input sent but not yet in the transcript.
struct Pending {
    text: String,
    /// Its mentions, as the optimistic bubble shows them.
    chips: Vec<mention::Chip>,
    /// User items with this text when it was sent.
    users: usize,
    at: Instant,
    /// otto's input id, once the send is accepted.
    id: Option<String>,
}

/// A row of the queue bar; `id` is `None` for a steer otto hasn't confirmed yet.
pub(super) struct QueueRow {
    pub id: Option<String>,
    pub text: String,
    pub steer: bool,
}

fn user_count(rows: &[Row], text: &str) -> usize {
    rows.iter().filter(|r| matches!(r, Row::User { text: t, .. } if t == text)).count()
}

/// The text of an input, mentions as `@target`.
pub(super) fn input_text(input: &[InputPart]) -> String {
    input
        .iter()
        .filter_map(|p| match p {
            InputPart::Text { text } => Some(text.clone()),
            InputPart::Mention { target, .. } => Some(format!("@{target}")),
            _ => None,
        })
        .collect()
}

fn session_label(s: &SessionInfo) -> String {
    if s.title.trim().is_empty() { "Untitled".to_owned() } else { s.title.clone() }
}

/// The switcher's sessions matching `query`, newest first (best match first while filtering): top-level
/// sessions, forks among them; sub-agents open from their parent instead.
fn switcher_sessions<'a>(sessions: &'a [SessionInfo], query: &str) -> Vec<&'a SessionInfo> {
    let mut list: Vec<(i32, &SessionInfo)> = sessions
        .iter()
        .filter(|s| !s.is_subagent())
        .filter_map(|s| crate::commands::fuzzy(query, &session_label(s)).map(|(score, _)| (score, s)))
        .collect();
    if query.trim().is_empty() {
        list.sort_by_key(|(_, s)| std::cmp::Reverse(s.updated_at));
    } else {
        list.sort_by_key(|(score, s)| (std::cmp::Reverse(*score), std::cmp::Reverse(s.updated_at)));
    }
    list.into_iter().map(|(_, s)| s).collect()
}

/// The row an overlay opens on: the switcher skips its project row.
/// How long after a press outside closed a popover the click it starts can't open it again.
const PRESS_TOGGLE: Duration = Duration::from_millis(800);

/// Whether opening `overlay` is that click: the press closed `closed` `since` ago (it was the trigger again).
fn reopens(closed: Overlay, since: Duration, overlay: Overlay) -> bool {
    closed == overlay && since < PRESS_TOGGLE
}

fn first_choice(overlay: Overlay) -> usize {
    usize::from(overlay == Overlay::Sessions)
}

/// A project's folder name (the UI never shows paths).
pub(crate) fn project_name(root: &str) -> String {
    let root = root.trim_end_matches('/');
    root.rsplit('/').next().filter(|n| !n.is_empty()).unwrap_or("/").to_owned()
}

/// Folder names of `roots`, each with its parent folder's name when another root has the same name.
fn project_names<'a>(roots: impl Iterator<Item = &'a str> + Clone) -> Vec<(String, Option<String>)> {
    let names: Vec<String> = roots.clone().map(project_name).collect();
    roots
        .zip(&names)
        .map(|(root, name)| {
            let shared = names.iter().filter(|n| *n == name).count() > 1;
            let parent = root.trim_end_matches('/').rsplit_once('/').map(|(parent, _)| project_name(parent));
            (name.clone(), parent.filter(|_| shared))
        })
        .collect()
}

/// How soon a session that couldn't reach otto tries again.
const FOLLOW_RETRY: Duration = Duration::from_secs(2);

/// Whether `error` is otto being out of reach for now (worth retrying), not
/// a refusal such as a deleted session.
pub(crate) fn unreachable(error: &ClientError) -> bool {
    // `too_large` is an answer: otto is there, the reply wasn't sent. `starting`: it will answer soon.
    matches!(error, ClientError::Io { .. } | ClientError::Closed | ClientError::Timeout)
        || matches!(error, ClientError::Rpc(e) if e.code == otto_proto::RpcError::STARTING)
}

/// The text [`describe`] gives an [`unreachable`] error.
pub(crate) const UNREACHABLE: &str = "Can't reach otto";

/// What the pane says while otto (on `host`, else this Mac's) starts, and how far it got.
pub(crate) fn starting_copy(starting: &otto_proto::Starting, host: Option<&str>) -> (String, Option<String>) {
    use otto_proto::StartPhase;
    let on = host.map(|h| format!(" on {h}")).unwrap_or_default();
    match starting.phase {
        StartPhase::Opening | StartPhase::Loading => (format!("Starting otto{on}…"), None),
        StartPhase::Migrating => {
            let step = (starting.steps > 0).then(|| format!("Step {} of {}", (starting.step + 1).min(starting.steps), starting.steps));
            (format!("Updating otto's data{on}…"), step)
        }
        StartPhase::Compacting => (format!("Updating otto's data{on}…"), Some("Freeing space".to_owned())),
    }
}

/// A short, user-facing reason.
pub(crate) fn describe(error: &ClientError) -> String {
    match error {
        ClientError::Io { kind: std::io::ErrorKind::NotFound, .. } => "otto is not available".to_owned(),
        ClientError::Io { .. } | ClientError::Closed | ClientError::Timeout => UNREACHABLE.to_owned(),
        ClientError::Incompatible { .. } => "This otto is incompatible".to_owned(),
        // otto's hint names its CLI; in the app the way is the Providers view.
        ClientError::Rpc(e) if e.message.starts_with("Auth:") => "Its provider isn't connected. Connect it with /providers.".to_owned(),
        // otto answered, but what was asked for doesn't fit in one message: not a lost connection.
        ClientError::Rpc(e) if e.code == otto_proto::RpcError::TOO_LARGE => match e.data.as_ref().and_then(|d| d["bytes"].as_u64()) {
            Some(bytes) => format!("Too large for otto to send ({})", otto_proto::clip::size_label(bytes)),
            None => "Too large for otto to send".to_owned(),
        },
        ClientError::Rpc(e) => e.message.clone(),
        other => other.to_string(),
    }
}

impl EventEmitter<AgentPaneEvent> for AgentPane {}

impl Focusable for AgentPane {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for AgentPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        use gpui::{ParentElement as _, Styled as _, prelude::*};
        // Files dropped anywhere on the pane attach to the next prompt.
        let drop = gpui::div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .drag_over::<gpui::ExternalPaths>(|s, _, _, _| s.bg(gpui::rgb(crate::theme::accent()).opacity(0.06)))
            .on_drop(cx.listener(|this, paths: &gpui::ExternalPaths, window, cx| {
                let focus = this.editor.read(cx).focus.clone();
                focus.focus(window, cx);
                this.attach_paths(paths.paths().to_vec(), cx);
            }));
        gpui::div().relative().size_full().child(self.render_pane(window, cx)).child(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_press_that_closed_a_popover_on_its_trigger_does_not_reopen_it() {
        let soon = Duration::from_millis(120);
        assert!(reopens(Overlay::Sessions, soon, Overlay::Sessions));
        // Another trigger opens its own; a later click on the same one opens it again.
        assert!(!reopens(Overlay::Sessions, soon, Overlay::Models));
        assert!(!reopens(Overlay::Sessions, PRESS_TOGGLE, Overlay::Sessions));
    }

    #[test]
    fn a_new_session_is_not_pulled_back_to_the_one_it_left() {
        // New session from `a`: the server still names `a` until the first prompt.
        assert!(!follows_server(None, Some("a"), Some("a")));
        // Another window or device switched the block to `b`: followed.
        assert!(follows_server(None, Some("a"), Some("b")));
        assert!(follows_server(Some("a"), None, Some("b")));
        assert!(follows_server(None, None, Some("a")), "a pane opening on its block's session");
        // Nothing to switch to, or already there.
        assert!(!follows_server(Some("a"), None, None));
        assert!(!follows_server(Some("a"), None, Some("a")));
    }

    #[test]
    fn a_starting_otto_says_what_it_does_without_paths() {
        use otto_proto::{StartPhase, Starting};
        let at = |phase, step, steps| Starting { phase, step, steps };
        assert_eq!(starting_copy(&at(StartPhase::Opening, 0, 0), None), ("Starting otto…".into(), None));
        assert_eq!(starting_copy(&at(StartPhase::Loading, 0, 0), Some("mini")), ("Starting otto on mini…".into(), None));
        let migrating = starting_copy(&at(StartPhase::Migrating, 2, 6), None);
        assert_eq!(migrating, ("Updating otto's data…".into(), Some("Step 3 of 6".into())));
        assert_eq!(starting_copy(&at(StartPhase::Migrating, 6, 6), None).1.as_deref(), Some("Step 6 of 6"));
        assert_eq!(starting_copy(&at(StartPhase::Migrating, 0, 0), None).1, None);
        assert_eq!(starting_copy(&at(StartPhase::Compacting, 0, 0), Some("mini")).0, "Updating otto's data on mini…");
    }

    #[test]
    fn otto_out_of_reach_is_retried_and_refusals_are_not() {
        let io = |kind| ClientError::Io { kind, message: "x".into() };
        for error in [
            io(std::io::ErrorKind::ConnectionRefused),
            io(std::io::ErrorKind::NotFound),
            io(std::io::ErrorKind::Other),
            ClientError::Closed,
            ClientError::Timeout,
            ClientError::Rpc(otto_proto::RpcError::starting(&otto_proto::Starting { phase: otto_proto::StartPhase::Opening, step: 0, steps: 0 })),
        ] {
            assert!(unreachable(&error), "{error:?} is retried");
        }
        assert_eq!(describe(&ClientError::Closed), UNREACHABLE);
        let gone = ClientError::Rpc(otto_proto::control::RpcError { code: "not_found".into(), message: "session not found".into(), data: None });
        assert!(!unreachable(&gone), "a deleted session is not retried");
        assert!(!unreachable(&ClientError::Incompatible { expected: 1, got: None }));
        // A reply too large to send is otto's answer: said plainly, never "Can't reach otto".
        let large = otto_proto::RpcError::too_large("The reply (25.0 MB is larger than a frame (16.0 MB))")
            .with_data(serde_json::json!({"bytes": 25 * 1024 * 1024, "max": otto_proto::MAX_FRAME}));
        assert!(!unreachable(&ClientError::Rpc(large.clone())));
        assert_eq!(describe(&ClientError::Rpc(large)), "Too large for otto to send (25.0 MB)");
        assert_eq!(describe(&ClientError::Rpc(otto_proto::RpcError::too_large("x"))), "Too large for otto to send");
    }

    #[test]
    fn slash_menu_filters_commands() {
        assert_eq!(slash_query("/mo"), Some("mo"));
        assert_eq!(slash_query("/"), Some(""));
        assert_eq!(slash_query("hi /new"), None);
        assert_eq!(slash_query("/new\nmore"), None);
        assert_eq!(slash_query("/ x"), None);
        assert_eq!(slash_matches("").len(), SLASH.len());
        let names = |q: &str| slash_matches(q).into_iter().map(|c| c.name).collect::<Vec<_>>();
        assert_eq!(names("new")[0], "new");
        assert!(names("mode").iter().all(|n| n.starts_with("mode") || n.starts_with("model")));
        assert_eq!(names("mode ask")[0], "mode ask");
        assert!(!SLASH.iter().any(|c| c.name.contains("plan")), "plan mode is gone");
        assert!(names("zzz").is_empty());
        let act = |name: &str| SLASH.iter().find(|c| c.name == name).map(|c| c.act);
        assert_eq!((act("settings"), act("providers")), (Some(SlashAct::Settings), Some(SlashAct::Providers)), "both open the otto settings");
        assert_eq!(names("comp")[0], "compact");
        assert_eq!(act("compact"), Some(SlashAct::Compact));
        assert_eq!((names("ren")[0], act("rename")), ("rename", Some(SlashAct::Rename)));
        assert_eq!(names("rename Fix the login"), ["rename"], "its title doesn't filter it away");
        for c in &SLASH {
            assert!(crate::assets::has_icon(c.icon), "{}", c.icon);
        }
    }

    #[test]
    fn the_slash_menu_lists_skills_after_commands() {
        let skill = |name: &str, about: &str| otto_proto::SkillInfo { name: name.into(), description: about.into() };
        let skills = [skill("action-choreography", "Stage fights"), skill("mode-sheet", "Model sheets"), skill("shot-listing", "Shots")];
        let rows = |text: &str, caret: usize, chips: &[mention::Chip]| slash_at(text, caret, chips).map(|at| (at.clone(), slash_rows(&at, &skills)));
        let named = |rows: &[SlashChoice]| {
            rows.iter()
                .map(|r| match r {
                    SlashChoice::Command(c) => c.name.to_owned(),
                    SlashChoice::Skill { name, .. } => format!("skill {name}"),
                })
                .collect::<Vec<_>>()
        };
        // A leading `/`: commands, then skills, both filtered; a skill row carries its description.
        let (at, all) = rows("/", 1, &[]).unwrap();
        assert_eq!((at.range, at.commands), (0..1, true));
        assert_eq!(all.len(), SLASH.len() + skills.len());
        assert_eq!(all[SLASH.len()], SlashChoice::Skill { name: "action-choreography".into(), about: "Stage fights".into() });
        let (at, mode) = rows("/mode", 5, &[]).unwrap();
        assert_eq!(at.range, 0..5);
        let mode = named(&mode);
        assert!(mode.iter().position(|n| n == "skill mode-sheet") > mode.iter().position(|n| n == "mode ask"), "{mode:?}");
        // `/mode auto`: a command's argument, no skills; the range is the first word, the query the line.
        let (at, auto) = rows("/mode auto", 10, &[]).unwrap();
        assert_eq!((at.range, at.query.as_str()), (0..5, "mode auto"));
        assert!(named(&auto).iter().all(|n| !n.starts_with("skill")));
        // Mid-text, after whitespace: skills only, filtered.
        let (at, mid) = rows("then /shot", 10, &[]).unwrap();
        assert_eq!((at.range, at.commands), (5..10, false));
        assert_eq!(named(&mid), ["skill shot-listing"]);
        // A path matches nothing (the menu stays closed), past its first segment it isn't a query.
        assert!(rows("cat /tmp", 8, &[]).unwrap().1.is_empty());
        assert!(rows("cat /tmp/x", 10, &[]).is_none());
        // A skill chip at the start isn't the `/` menu again.
        let chip = [mention::Chip::new(0, otto_proto::MentionKind::Skill, "shot-listing".into())];
        assert!(rows("/shot-listing do it", 19, &chip).is_none());
        assert!(rows("/shot-listing do it /act", 24, &chip).is_some_and(|(_, r)| named(&r) == ["skill action-choreography"]));
    }

    #[test]
    fn compact_needs_an_idle_session() {
        assert_eq!(compact_refusal(true, false, false), None);
        assert_eq!(compact_refusal(false, false, false), Some("Nothing to compact yet"));
        assert_eq!(compact_refusal(false, true, true), Some("Nothing to compact yet"), "no session wins");
        assert_eq!(compact_refusal(true, true, false), Some("Can't compact while the agent works"), "never queued");
        assert_eq!(compact_refusal(true, false, true), Some("Already compacting"));
    }

    #[test]
    fn remote_failures_say_why_without_raw_errors() {
        let copy = |code| Failure::of(code).copy("mini");
        assert_eq!(copy(Some(TunnelErrCode::NotFound)), ("mini doesn't have otto yet. Update silo there.".to_owned(), false));
        assert_eq!(copy(Some(TunnelErrCode::Unavailable)), ("Couldn't start otto on mini".to_owned(), true));
        for other in [None, Some(TunnelErrCode::Busy), Some(TunnelErrCode::Unauthorized), Some(TunnelErrCode::Unknown)] {
            assert_eq!(copy(other), ("Couldn't reach otto on mini".to_owned(), true), "{other:?}");
        }
    }

    #[test]
    fn the_reconnect_strip_shows_while_a_remote_host_or_its_otto_is_away() {
        // Remote: the host down, or the follower disconnected.
        assert!(reconnecting(true, false, None));
        assert!(reconnecting(true, false, Some(true)));
        assert!(reconnecting(true, true, Some(false)));
        assert!(!reconnecting(true, true, Some(true)));
        assert!(!reconnecting(true, true, None), "no session followed, the host up");
        // This Mac keeps today's behaviour.
        for (up, follower) in [(true, Some(false)), (false, None), (true, None)] {
            assert!(!reconnecting(false, up, follower));
        }
    }

    #[test]
    fn projects_show_folder_names_and_parents_only_for_duplicates() {
        assert_eq!(project_name("/Users/me/dev/term"), "term");
        assert_eq!(project_name("/Users/me/dev/term/"), "term");
        assert_eq!(project_name("/"), "/");
        let roots = ["/Users/me/dev/term", "/Users/me/work/app", "/Users/me/old/app", "/srv"];
        assert_eq!(
            project_names(roots.iter().copied()),
            [
                ("term".to_owned(), None),
                ("app".to_owned(), Some("work".to_owned())),
                ("app".to_owned(), Some("old".to_owned())),
                ("srv".to_owned(), None)
            ]
        );
        // The switcher opens on its first session (the project row is above it); other lists on their first row.
        assert_eq!((first_choice(Overlay::Sessions), first_choice(Overlay::Projects), first_choice(Overlay::Models)), (1, 0, 0));
    }
}

/// Whether `dir` is in a git work tree: it or a parent holds `.git` (a
/// folder, or a worktree's or submodule's file).
fn in_work_tree(dir: &std::path::Path) -> bool {
    dir.ancestors().any(|d| d.join(".git").exists())
}

#[cfg(test)]
mod work_tree_tests {
    #[test]
    fn review_changes_shows_in_git_work_trees_only() {
        let root = std::env::temp_dir().join(format!("silo-worktree-{}", std::process::id()));
        let (repo, plain) = (root.join("repo"), root.join("plain"));
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("src/deep")).unwrap();
        std::fs::create_dir_all(&plain).unwrap();
        assert!(super::in_work_tree(&repo.join("src/deep")), "a folder inside a repo");
        assert!(!super::in_work_tree(&plain), "not a repo");
        // A worktree or submodule has a .git file.
        std::fs::write(plain.join(".git"), "gitdir: ../repo/.git").unwrap();
        assert!(super::in_work_tree(&plain));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
