//! The app window: one session of one host, its windows as tabs, and the
//! active window's split layout of terminal panes. The titlebar session
//! pill switches sessions and hosts (see `switcher.rs`).

use std::{
    collections::HashMap,
    path::PathBuf,
    time::{Duration, Instant},
};

use gpui::{
    AnyElement, App, Bounds, Context, Entity, FocusHandle, IntoElement, Render, Subscription, Task, Window, actions, div, point, prelude::*, px, rgb,
    size,
};
use silo_client::Control;
use silo_proto::{
    control::{ClientIds, Created, Event, Method, SpawnSpec},
    model::{Axis, BlockInfo, BlockKind, Layout, Lifecycle, SessionSummary, SessionView, TermSize, WindowInfo},
};

use crate::{
    add_host::AddHostSheet,
    cache::{self, CacheWriter, CachedTree},
    conn::ConnEvent,
    hosts::{self, AppState, HostState},
    hosts_state::{HostEntry, HostEvent, HostsState},
    motion::{self, Motion, PaneGhost, TabGhost},
    pane::{Pane, PaneEvent},
    status::{Status, StatusKind},
    switcher::Switcher,
    theme,
};

actions!(
    silo,
    [SelectWindow1, SelectWindow2, SelectWindow3, SelectWindow4, SelectWindow5, SelectWindow6, SelectWindow7, SelectWindow8, SelectWindow9]
);

pub const TITLEBAR_HEIGHT: f32 = 46.0;

/// Status while the shown content is the last known (cached) state.
const OFFLINE: &str = "Offline";
/// Status while the local server is stopped.
pub(crate) const SERVER_STOPPED: &str = "Server stopped · ⌘P to start";

pub struct Workspace {
    pub(crate) rt: tokio::runtime::Handle,
    pub(crate) home: PathBuf,
    /// The process's hosts (shared by every window).
    pub(crate) shared: Entity<HostsState>,
    /// This window's snapshot of `shared`'s hosts, synced on its changes.
    pub(crate) hosts: Vec<HostEntry>,
    pub(crate) active_host: usize,
    pub(crate) status: Option<Status>,
    /// The `flash` message still showing; connecting keeps it.
    pub(crate) flashing: Option<Status>,
    /// Upgrade Server is running (see `upgrade_server`).
    pub(crate) upgrading: bool,
    /// Shown in the status bar once the upgraded server connects.
    pub(crate) notice: Option<String>,
    pub(crate) view: Option<SessionView>,
    /// Revision an optimistic local layout change was applied on top of;
    /// snapshots up to it are stale and ignored. See `call_optimistic`.
    pub(crate) ahead_of: Option<u64>,
    /// Terminal blocks laid out before the server made them (feature
    /// `instant_blocks`): their panes wait for the creation's ticket.
    pub(crate) pending_blocks: std::collections::HashSet<String>,
    /// Requests about a pending block, sent once the server made it.
    pub(crate) after_created: std::collections::HashMap<String, Vec<AfterCreated>>,
    /// Split ratios applied locally but not yet sent (window, path, ratio);
    /// `ratio_flush` sends them once resizing pauses.
    pub(crate) pending_ratios: Vec<crate::palette::PendingRatio>,
    pub(crate) ratio_flush: Option<Task<()>>,
    /// The divider being dragged, from mouse-down to mouse-up.
    pub(crate) divider_drag: Option<crate::layout::DividerDrag>,
    /// Session to show once the host connects (restored or requested).
    pub(crate) wanted_session: Option<String>,
    /// Block to focus once the host connects (a clicked notification).
    wanted_block: Option<String>,
    /// Sessions this window showed and when last (host, session), most
    /// recent last: a notification for a session no window shows any more
    /// opens in the window that showed it last (`hosts_state::reveal`).
    pub(crate) shown: Vec<(usize, String, Instant)>,
    /// Every block's pane, of every kind (`blocks.rs`).
    pub(crate) blocks: crate::blocks::Blocks,
    /// The server's focused block of the active window, as last applied.
    pub(crate) server_focus: Option<String>,
    /// A block focus this client sent (a click, a pane move) and when, until a view shows it: views sent
    /// before the server saw it don't pull focus back (`blocks::follow_focus`).
    focus_asked: Option<(String, Option<String>, Instant)>,
    /// A blank browser this client created: its address bar gets focus
    /// once its pane exists.
    pub(crate) address_pending: Option<String>,
    /// A new agent this client created: its composer gets focus once its
    /// pane exists.
    pub(crate) composer_pending: Option<String>,
    /// That new agent opens on its otto settings (Otto Settings).
    pub(crate) otto_settings_pending: bool,
    pub(crate) focus: FocusHandle,
    pub(crate) switcher: Option<Switcher>,
    pub(crate) add_host: Option<AddHostSheet>,
    pub(crate) share: Option<crate::share::ShareSheet>,
    pub(crate) palette: Option<crate::palette::Palette>,
    /// Key modes entered in this window (`modes.rs`).
    pub(crate) modes: crate::modes::Modes,
    pub(crate) picker: Option<crate::window_picker::WindowPicker>,
    /// Asking before a close that would end running programs.
    pub(crate) close_confirm: Option<crate::close_confirm::CloseConfirm>,
    /// Save / Don't Save / Cancel before a close loses Files edits.
    pub(crate) unsaved: Option<crate::files_block::UnsavedConfirm>,
    /// Asking before a Changes block discards changes.
    pub(crate) revert: Option<crate::changes_block::RevertConfirm>,
    pub(crate) motion: Motion,
    pub(crate) appearance_menu: crate::appearance::AppearanceMenu,
    /// The titlebar's background-blocks menu.
    pub(crate) background: crate::background::BackgroundMenu,
    pub(crate) launcher: crate::launcher::Launcher,
    pub(crate) settings: Option<crate::settings::SettingsModal>,
    pub(crate) pairing: crate::settings::Pairing,
    /// Silo Server's privacy permissions, for Settings › Permissions.
    pub(crate) permissions: Option<Result<silo_proto::permissions::Permissions, String>>,
    /// Last fullscreen state the titlebar was laid out for.
    pub(crate) last_fullscreen: std::cell::Cell<Option<bool>>,
    /// The titlebar's horizontally scrolling tab strip.
    pub(crate) tab_scroll: gpui::ScrollHandle,
    /// The width left after the tab strip last frame (its spacer's): the
    /// strip only overflows (and fades its edges) once that is gone.
    pub(crate) tab_room: std::rc::Rc<std::cell::Cell<f32>>,
    /// Where the tabs were last rendered and their active tab, and a pending
    /// scroll-into-view of the active tab (window id, frames left).
    pub(crate) tab_last_active: std::cell::RefCell<Option<(hosts::TabPosition, String)>>,
    pub(crate) tab_reveal: std::cell::RefCell<Option<(String, u16)>>,
    /// The tab strip keeps the active tab in view as its layout changes (a
    /// hovered tab growing its close button, titles loading, the strip
    /// narrowing), until the user scrolls it; a newly active tab resumes it.
    pub(crate) tab_follow: std::cell::Cell<bool>,
    /// The active tab's span, its strip's length and scroll range when last
    /// checked: a change asks for one more frame to check the new layout.
    pub(crate) tab_seen: std::cell::Cell<Option<[f32; 4]>>,
    /// Side tabs: the sidebar's scrolling list, the height left below it
    /// last frame (as `tab_room`), whether this window hides the sidebar,
    /// and, while its edge is dragged, where on it the press was and its
    /// width (saved on release).
    pub(crate) sidebar_scroll: gpui::ScrollHandle,
    pub(crate) sidebar_room: std::rc::Rc<std::cell::Cell<f32>>,
    pub(crate) sidebar_hidden: bool,
    /// The sidebar sliding in and out as it's shown and hidden.
    pub(crate) sidebar_shown: crate::motion::Toggle,
    pub(crate) sidebar_resize: Option<(f32, f32)>,
    /// Where a dragged tab would drop: between tabs, or onto one to merge.
    pub(crate) tab_drop: Option<crate::titlebar::TabDrop>,
    /// The tab being dragged (window id), while its drag lasts.
    pub(crate) tab_dragging: Option<String>,
    /// The pane being dragged by its header (block id), while its drag
    /// lasts: the tabs then take it as a drop too (feature `tab_moves`).
    pub(crate) block_dragging: Option<String>,
    pub(crate) float_drag: Option<crate::floats::FloatDrag>,
    /// The pane a dragged pane hovers and where on it the drop lands.
    pub(crate) pane_drop: Option<(String, crate::layout::PaneDrop)>,
    /// Where the last press on a float's grab landed: a drag starts past
    /// gpui's threshold, and the float keeps the point first pressed.
    pub(crate) float_press: std::rc::Rc<std::cell::Cell<gpui::Point<gpui::Pixels>>>,
    /// Floats filling the body (double-clicked header): the rect each had.
    pub(crate) float_restore: HashMap<String, silo_proto::model::FloatRect>,
    /// The minimized floats' stack: fanned out (hovered) or not, since when.
    pub(crate) minimized_fan: (bool, Instant),
    /// A press on empty titlebar space that moves the window once dragged.
    pub(crate) titlebar_move: bool,
    /// The window surface easing toward the focused block's backdrop, the
    /// theme background it started from, and this frame's chrome colours.
    blend: crate::adaptive::Blend,
    blend_theme: u32,
    /// The tiled block the window last took its colour from: a float in
    /// focus leaves the colour to the panes beneath it.
    tinted_by: Option<String>,
    pub(crate) chrome: crate::adaptive::Chrome,
    /// System › Reduce transparency, kept current by `_transparency`.
    reduce_transparency: bool,
    _transparency: Task<()>,
    /// The window background appearance last applied (blurred or not).
    blurred: Option<bool>,
    /// This window's snapshot of the app preferences (see `sync_hosts`).
    pub(crate) state: AppState,
    _checkpoints: Task<()>,
    /// When each block was last checkpointed.
    checkpointed: HashMap<String, Instant>,
    _quit: Subscription,
    /// Window bounds and activation.
    _window: [Subscription; 2],
    /// `shared`'s changes, connection events and offer events.
    _hosts: [Subscription; 3],
    /// The process's updater, and its changes and check outcomes.
    pub(crate) updater: Entity<crate::updater::Updater>,
    _updater: [Subscription; 2],
    /// The focused block with unseen results, since when, and whether its
    /// records were marked seen (see `seen_tick`).
    seen: Option<SeenWatch>,
    _seen: Task<()>,
    _link_probe: Task<()>,
    /// What the session pill shows of the connection while
    /// `state.show_link` (None: not measured yet).
    pub(crate) link: Option<Link>,
    /// Voice typing (Fn), its pill and its dictation.
    pub(crate) voice: crate::voice::Voice,
}

/// A focused block with done/error records being watched for 1 s.
struct SeenWatch {
    block: String,
    since: Instant,
    /// The done/error records (id, updated) showing when it started.
    records: Vec<(String, u64)>,
    sent: bool,
}

/// How long a block must be focused in the key window for its done/error
/// records to count as seen, and how often that is checked.
const SEEN_AFTER: Duration = Duration::from_secs(1);
const SEEN_TICK: Duration = Duration::from_millis(200);
/// How long a focus this client asked for outranks views that don't show it yet.
const FOCUS_ASK_TTL: Duration = Duration::from_secs(2);

impl Workspace {
    /// A window on the process's hosts, showing `session` (host index,
    /// session id) or, without one, the last session of this Mac.
    pub fn new(shared: Entity<HostsState>, session: Option<(usize, String)>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (rt, home) = (shared.read(cx).rt.clone(), shared.read(cx).home.clone());
        let state = shared.read(cx).app_state().clone();
        let last = || std::env::var("SILO_SESSION").ok().filter(|s| !s.is_empty()).or_else(|| state.last_session.clone());
        let requested = session.as_ref().map(|(_, id)| id.clone());
        let (active_host, wanted_session) = session.map_or_else(|| (0, last()), |(host, id)| (host, Some(id)));
        let checkpoints = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(cache::CHECKPOINT_TICK).await;
                if this.update(cx, |this, cx| this.checkpoint_next(cx)).is_err() {
                    return;
                }
            }
        });
        // `HostsState` flushes the caches after every window's checkpoints.
        let quit = cx.on_app_quit(|this, cx| {
            this.checkpoint_all(cx);
            async {}
        });
        // A window closed mid theme preview must not leave it installed.
        cx.on_release(|this, cx| this.release_preview(cx)).detach();
        // A closed window's browsers run on off screen.
        cx.on_release(|this, cx| _ = this.hand_back_browsers(cx)).detach();
        let hosts_changed = cx.observe(&shared, |this, _, cx| {
            let before = this.state.clone();
            this.sync_hosts(cx);
            // A setting lands here a beat after Settings asked for it: show it now, not on the next click.
            if this.state != before {
                let message = this.settings.as_ref().and_then(|m| m.panel.read(cx).message());
                this.refresh_settings(message, cx);
            }
            cx.notify();
        });
        let host_events = cx.subscribe_in(&shared, window, |this, _, event: &HostEvent, window, cx| this.host_event(event, window, cx));
        let offer_events =
            cx.subscribe_in(&shared, window, |this, _, event: &crate::offers::OfferEvent, window, cx| this.offer_event(event, window, cx));
        let updater = crate::updater::Updater::global(cx);
        let updater_subscriptions = [
            cx.observe(&updater, |_, _, cx| cx.notify()),
            cx.subscribe(&updater, |this, _, status: &crate::updater::UpdateStatus, cx| {
                if status.requester == cx.entity_id() {
                    match status.status.kind {
                        // Until the outcome replaces it.
                        StatusKind::Progress => this.hold(status.status.clone(), cx),
                        StatusKind::Warning | StatusKind::Error => this.flash_for(status.status.clone(), Duration::from_secs(10), cx),
                        StatusKind::Info | StatusKind::Success => this.flash(status.status.clone(), cx),
                    }
                }
            }),
        ];
        let seen = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(SEEN_TICK).await;
                if this.update_in(cx, |this, window, cx| this.seen_tick(window, cx)).is_err() {
                    return;
                }
            }
        });
        let link_probe = cx.spawn(async move |this, cx| {
            loop {
                if Self::probe_link(&this, cx).await.is_err() {
                    return;
                }
                cx.background_executor().timer(LINK_TICK).await;
            }
        });
        let mut reduce = crate::material::watch();
        let reduce_transparency = *reduce.borrow_and_update();
        let transparency = cx.spawn(async move |this, cx| {
            while reduce.changed().await.is_ok() {
                let value = *reduce.borrow_and_update();
                tracing::debug!(reduce = value, "reduce transparency");
                if this
                    .update(cx, |this, cx| {
                        this.reduce_transparency = value;
                        this.refresh_settings(None, cx);
                        cx.notify();
                    })
                    .is_err()
                {
                    return;
                }
            }
        });
        let voice = crate::voice::Voice::new(window, cx);
        let mut this = Self {
            voice,
            rt,
            home: home.clone(),
            shared,
            hosts: Vec::new(),
            active_host,
            status: Some(Status::progress("Connecting to server…")),
            flashing: None,
            upgrading: false,
            notice: None,
            view: None,
            ahead_of: None,
            pending_blocks: std::collections::HashSet::new(),
            after_created: std::collections::HashMap::new(),
            pending_ratios: Vec::new(),
            ratio_flush: None,
            divider_drag: None,
            wanted_session,
            wanted_block: None,
            shown: Vec::new(),
            blocks: crate::blocks::Blocks::default(),
            server_focus: None,
            focus_asked: None,
            address_pending: None,
            composer_pending: None,
            otto_settings_pending: false,
            focus: cx.focus_handle(),
            switcher: None,
            add_host: None,
            share: None,
            palette: None,
            modes: crate::modes::Modes::default(),
            picker: None,
            close_confirm: None,
            unsaved: None,
            revert: None,
            motion: Motion::default(),
            appearance_menu: crate::appearance::AppearanceMenu::new(window, cx),
            background: crate::background::BackgroundMenu::new(window, cx),
            launcher: crate::launcher::Launcher::default(),
            settings: None,
            pairing: crate::settings::Pairing::default(),
            permissions: None,
            last_fullscreen: std::cell::Cell::new(None),
            tab_scroll: gpui::ScrollHandle::new(),
            tab_room: std::rc::Rc::default(),
            tab_last_active: std::cell::RefCell::new(None),
            tab_reveal: std::cell::RefCell::new(None),
            tab_follow: std::cell::Cell::new(true),
            tab_seen: std::cell::Cell::new(None),
            sidebar_scroll: gpui::ScrollHandle::new(),
            sidebar_room: std::rc::Rc::default(),
            sidebar_hidden: false,
            sidebar_shown: crate::motion::Toggle::new(true, crate::motion::UI),
            sidebar_resize: None,
            tab_drop: None,
            tab_dragging: None,
            block_dragging: None,
            float_drag: None,
            pane_drop: None,
            float_press: std::rc::Rc::default(),
            float_restore: HashMap::new(),
            minimized_fan: (false, Instant::now()),
            titlebar_move: false,
            blend: crate::adaptive::Blend::new(theme::background()),
            blend_theme: theme::background(),
            tinted_by: None,
            chrome: crate::adaptive::Chrome::on(theme::background()),
            reduce_transparency,
            _transparency: transparency,
            blurred: None,
            state,
            _checkpoints: checkpoints,
            checkpointed: HashMap::new(),
            _quit: quit,
            // Fullscreen changes the titlebar inset; re-render at once.
            _window: [
                cx.observe_window_bounds(window, |_, _, cx| cx.notify()),
                // A remote write held while the app was in the background
                // lands once the user is back at its focused block.
                cx.observe_window_activation(window, |this, window, cx| {
                    let Some(pane) = this.focused_pane(window, cx).filter(|_| window.is_window_active()) else { return };
                    let (block, host) = (pane.read(cx).block_id.clone(), pane.read(cx).host.clone());
                    let change = crate::clipboard::change_count();
                    if let Some(text) = crate::clipboard::writes(|w| w.take(&block, change, Instant::now())) {
                        this.copied(text, host, cx);
                    }
                }),
            ],
            _hosts: [hosts_changed, host_events, offer_events],
            updater,
            _updater: updater_subscriptions,
            seen: None,
            _seen: seen,
            _link_probe: link_probe,
            link: None,
        };
        this.sync_hosts(cx);
        // Paint the cached tree until the server answers (unless another
        // session was asked for).
        let cached = this.shared.read(cx).tree(this.active_host).map(|t| t.view.session.id.clone());
        if requested.is_none() || requested == cached {
            this.show_cached(window, cx);
        }
        if let Some(control) = this.control() {
            this.connected(this.active_host, control, window, cx);
        }
        this
    }

    /// Copy the shared hosts and app preferences into this window's
    /// snapshot.
    pub(crate) fn sync_hosts(&mut self, cx: &mut Context<Self>) {
        let shared = self.shared.read(cx);
        self.hosts = shared.entries().to_vec();
        self.state.clone_from(shared.app_state());
    }

    /// Cache of the shown (active) host.
    fn active_cache(&self, cx: &App) -> Option<CacheWriter> {
        self.shared.read(cx).cache(self.active_host)
    }

    /// Checkpoint one changed pane of the shown host, the one saved
    /// longest ago, at most every `CHECKPOINT_INTERVAL` per block. Capture
    /// encodes the snapshot here on the UI thread; the write is queued to
    /// the host's cache worker.
    fn checkpoint_next(&mut self, cx: &mut Context<Self>) {
        if self.active_cache(cx).is_none() {
            return;
        }
        let terminals: Vec<String> = self.blocks.terminals().map(|(id, _)| id.clone()).collect();
        self.checkpointed.retain(|id, _| terminals.contains(id));
        let now = Instant::now();
        let due = self
            .blocks
            .terminals()
            .filter(|(id, pane)| {
                self.checkpointed.get(*id).is_none_or(|t| now - *t >= cache::CHECKPOINT_INTERVAL) && pane.read(cx).needs_checkpoint()
            })
            .min_by_key(|(id, _)| self.checkpointed.get(*id).copied())
            .map(|(id, _)| id.clone());
        if let Some(id) = due {
            self.checkpoint_block(&id, cx);
        }
    }

    /// Checkpoint every changed pane (app quit, leaving the host).
    fn checkpoint_all(&mut self, cx: &mut Context<Self>) {
        let ids: Vec<String> = self.blocks.terminals().map(|(id, _)| id.clone()).collect();
        for id in ids {
            self.checkpoint_block(&id, cx);
        }
    }

    fn checkpoint_block(&mut self, id: &str, cx: &mut Context<Self>) {
        let (Some(writer), Some(pane)) = (self.active_cache(cx), self.blocks.terminal(id)) else {
            return;
        };
        if let Some(checkpoint) = pane.update(cx, |pane, _| pane.checkpoint()) {
            writer.save_block(id.to_owned(), checkpoint);
            self.checkpointed.insert(id.to_owned(), Instant::now());
        }
    }

    /// Remember the shown host's live tree (in memory and its cache).
    fn save_tree(&mut self, cx: &mut Context<Self>) {
        let Some(view) = &self.view else { return };
        let entry = &self.hosts[self.active_host];
        if entry.control.is_none() {
            return;
        }
        let tree = CachedTree { sessions: entry.sessions.clone(), view: view.clone() };
        let host = self.active_host;
        self.shared.update(cx, |shared, _| shared.save_tree(host, tree));
    }

    /// Paint the active host's last known tree until its server answers.
    fn show_cached(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tree) = self.shared.read(cx).tree(self.active_host).cloned() else {
            return;
        };
        self.status = Some(self.away());
        self.set_view(tree.view, window, cx);
    }

    /// The status while the active host's last known content shows: what its server is going through, else offline.
    fn away(&self) -> Status {
        let Some(host) = self.hosts.get(self.active_host) else { return Status::warning(OFFLINE) };
        match (host.busy, &host.state) {
            (Some(busy), _) => Status::progress(busy.text((!host.info.local).then_some(host.info.name.as_str()))),
            (None, HostState::Connecting) => Status::progress(format!("Connecting to {}…", host.info.name)),
            _ => Status::warning(OFFLINE),
        }
    }

    pub(crate) fn control(&self) -> Option<Control> {
        self.hosts.get(self.active_host).and_then(|h| h.control.clone())
    }

    pub(crate) fn block_info(&self, block: &str) -> Option<&silo_proto::model::BlockInfo> {
        self.view.as_ref()?.blocks.iter().find(|b| b.id == block)
    }

    /// What block `block`'s programs report, if anything.
    pub(crate) fn block_status(&self, block: &str) -> Option<&silo_proto::model::BlockStatus> {
        self.view.as_ref()?.status.iter().find(|s| s.block_id == block)
    }

    /// The trusted label program text of `block` is shown under.
    pub(crate) fn status_label(&self, block: &str, cx: &App) -> String {
        let host = self.hosts.get(self.active_host).map(|h| h.info.name.clone()).unwrap_or_default();
        let session = self.view.as_ref().map(|v| v.session.name.clone()).unwrap_or_default();
        let title = self
            .blocks
            .terminal(block)
            .map(|p| p.read(cx).title())
            .or_else(|| self.block_info(block).map(crate::pane::block_title))
            .unwrap_or_default();
        crate::block_status::trusted_label(&host, &session, &title)
    }

    /// A focused block's done/error records count as seen once it has been
    /// focused in the key window for [`SEEN_AFTER`]: `block.status_seen`,
    /// which clears them on every device.
    fn seen_tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let now = Instant::now();
        let unseen = |status: &silo_proto::model::BlockStatus| -> Vec<(String, u64)> {
            status
                .records
                .iter()
                .filter(|r| matches!(r.state, silo_proto::model::StatusState::Done | silo_proto::model::StatusState::Error))
                .map(|r| (r.id.clone(), r.updated_at))
                .collect()
        };
        let focused = window.is_window_active().then(|| self.focused_block(window, cx)).flatten();
        let current = focused.and_then(|b| Some((self.block_status(&b).map(unseen).filter(|r| !r.is_empty())?, b)));
        let Some((records, block)) = current else {
            self.seen = None;
            return;
        };
        match &mut self.seen {
            Some(watch) if watch.block == block => {
                // Marked seen: what shows next (newer records) starts over.
                if watch.sent && records != watch.records {
                    *watch = SeenWatch { block, since: now, records, sent: false };
                    return;
                }
                if watch.sent || now - watch.since < SEEN_AFTER {
                    return;
                }
                // Only what was showing all along; a newer record waits.
                let ids: Vec<String> = watch.records.iter().filter(|r| records.contains(r)).map(|(id, _)| id.clone()).collect();
                if ids.is_empty() {
                    *watch = SeenWatch { block, since: now, records, sent: false };
                    return;
                }
                watch.sent = true;
                if !self.host_supports(silo_proto::compat::feature::STATUS) {
                    return;
                }
                tracing::debug!(block, ?ids, "status seen");
                self.call(Method::BlockStatusSeen { block_id: block, ids: Some(ids) });
            }
            _ => self.seen = Some(SeenWatch { block, since: now, records, sent: false }),
        }
    }

    /// Show `block` (a clicked notification, a picked space or block): its
    /// host and session, its tab, and focus on it. Another session than this
    /// window's that another window shows opens there instead: the frontmost
    /// such window comes forward and this one keeps its session.
    pub(crate) fn reveal_block(&mut self, host: usize, session: Option<String>, block: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        tracing::info!(host, ?session, ?block, "reveal");
        if let Some(id) = session.as_deref()
            && !(host == self.active_host && self.view.as_ref().is_some_and(|v| v.session.id == id))
        {
            let others = self.window_sessions(window, cx);
            let shown: Vec<_> = others.iter().map(|(_, s)| s.clone()).collect();
            if let Some(i) = crate::hosts_state::window_showing(&shown, host, Some(id)) {
                tracing::info!(host, session = id, "reveal in the window showing it");
                return bring_forward(others[i].0, block.map(|b| (host, id.to_owned(), b)), cx);
            }
        }
        match session {
            Some(session) => self.open_session(host, session, window, cx),
            None => self.switch_host(host, window, cx),
        }
        if let Some(block) = block {
            if self.control().is_none() {
                // Not connected: focused once it is (`connected`).
                self.wanted_block = Some(block);
            } else {
                // The server makes it its tab's focused block and that tab
                // the session's; the view that follows focuses it here.
                self.server_focus = None;
                self.call(Method::BlockFocus { block_id: block.clone() });
                self.focus_block(&block, window, cx);
            }
        }
        cx.notify();
    }

    /// Whether this window's host has `feature` (see `silo_proto::compat`);
    /// assumed while it is not connected.
    pub(crate) fn host_supports(&self, feature: &str) -> bool {
        self.control().is_none_or(|c| c.peer_supports(feature))
    }

    /// What this window's host cannot do, said once.
    pub(crate) fn not_supported(&self) -> String {
        format!("Not supported by {}", self.hosts[self.active_host].info.name)
    }

    /// The status for a failed request: an older host's missing method
    /// says so, anything else is `what`.
    pub(crate) fn failed(&self, error: &anyhow::Error, what: &str) -> Status {
        if error.is::<silo_client::NotSupported>() { Status::warning(self.not_supported()) } else { Status::error(what) }
    }

    /// A connection event, already applied to the shared hosts.
    fn host_event(&mut self, event: &HostEvent, window: &mut Window, cx: &mut Context<Self>) {
        let host = event.host;
        let active = host == self.active_host;
        // This window's last view of the host, before the event.
        let old = self.hosts.get(host).map(|h| h.state.clone());
        self.sync_hosts(cx);
        match &event.event {
            ConnEvent::Connected(control) => self.connected(host, control.clone(), window, cx),
            ConnEvent::Disconnected(reason) => {
                // Retries repeat the same failure; only a change refreshes
                // the settings panel (which would reset its confirmations).
                if !matches!(&old, Some(HostState::Unreachable(old)) if old == reason) {
                    self.refresh_settings(None, cx);
                }
                self.agents_host_up(host, false, cx);
                if active {
                    self.motion.reset();
                    self.status = Some(if self.hosts[host].paused.load(std::sync::atomic::Ordering::Acquire) {
                        Status::warning(SERVER_STOPPED)
                    } else if reason == crate::share::ENDED {
                        Status::warning(crate::share::ENDED)
                    } else if self.view.is_some() {
                        self.away()
                    } else {
                        Status::error(format!("Server unavailable: {reason}"))
                    });
                }
            }
            // An incompatible server's card says what there is to say.
            ConnEvent::Busy(_) if active && self.hosts[host].incompatible.is_none() => {
                if self.hosts[host].busy.is_none() && self.control().is_some() {
                    self.clear_status();
                } else {
                    self.status = Some(self.away());
                }
            }
            ConnEvent::Busy(_) | ConnEvent::Quit | ConnEvent::Addr(_) => {}
            ConnEvent::Relayed(path, advice) if active => {
                let name = self.hosts.get(host).map_or("This host", |h| h.info.name.as_str());
                let hint = silo_client::direct::relay_hint(name, path, advice);
                self.flash_for(Status::warning(hint), RELAY_NOTICE, cx);
            }
            ConnEvent::Relayed(..) => {}
            ConnEvent::NotPaired | ConnEvent::Incompatible | ConnEvent::IncompatibleServer(_) => {
                self.refresh_settings(None, cx);
                if active {
                    // A different build keeps the last content painted,
                    // read-only, under the card.
                    self.motion.reset();
                    self.status = None;
                }
            }
            ConnEvent::Event(Event::SessionsChanged { .. }) => self.save_tree(cx),
            ConnEvent::Resync if active => {
                let shown = self.view.as_ref().map(|v| v.session.id.clone());
                self.choose_session(shown, window, cx);
            }
            ConnEvent::Resync => {}
            ConnEvent::Event(Event::AppRequest { request_id, request, .. }) => self.app_request(host, request_id, request, window, cx),
            ConnEvent::Event(_) if !active => {}
            ConnEvent::Event(Event::SessionChanged { view }) => {
                let stale = self.ahead_of.is_some_and(|base| view.session.revision <= base);
                if !stale && self.view.as_ref().is_some_and(|v| v.session.id == view.session.id) {
                    let view = self.with_pending_ratios(view.clone());
                    self.set_view(view, window, cx);
                }
            }
            ConnEvent::Event(Event::SessionClosed { session_id }) => {
                if self.view.as_ref().is_some_and(|v| v.session.id == *session_id) {
                    // Its blocks are gone with it: nothing to disown.
                    self.blocks.clear();
                    self.view = None;
                    self.server_focus = None;
                    self.address_pending = None;
                    self.composer_pending = None;
                    self.motion.reset();
                    self.focus.focus(window, cx);
                    self.choose_session(None, window, cx);
                }
            }
            ConnEvent::Event(Event::BlockChanged { block }) => {
                if let Some(pane) = self.block_pane(&block.id) {
                    pane.set_info(block.clone(), cx);
                }
                if let Some(view) = self.view.as_mut()
                    && let Some(info) = view.blocks.iter_mut().find(|b| b.id == block.id)
                {
                    *info = block.clone();
                }
            }
            ConnEvent::Event(Event::OpenSession { session_id }) => {
                window.activate_window();
                cx.activate(true);
                self.open_session(host, session_id.clone(), window, cx);
            }
            ConnEvent::Event(Event::SessionWatchers { session_id, watchers }) => {
                if let Some(view) = self.view.as_mut().filter(|v| v.session.id == *session_id) {
                    view.watchers.clone_from(watchers);
                }
            }
            // No files view yet (docs/FILES_BLOCK.md §6 step 3).
            ConnEvent::Event(Event::FilesChanged { block_id, paths, truncated }) => self.files_changed(block_id, paths, *truncated, cx),
            ConnEvent::Event(Event::ChangesChanged { block_id }) => self.changes_changed(block_id, cx),
            ConnEvent::Event(Event::ChangesProgress { block_id, text, .. }) => self.changes_progress(block_id, text.clone(), cx),
            ConnEvent::Event(Event::StudioChanged { block_id, what, name, rev }) => self.studio_changed(block_id, *what, name.clone(), *rev, cx),
            ConnEvent::Event(Event::BrowserCommand { block_id, command }) => {
                if let Some(pane) = self.blocks.browser(block_id) {
                    pane.update(cx, |pane, cx| pane.apply_command(command, cx));
                }
            }
            ConnEvent::Event(Event::BlockStatus { status }) => {
                if let Some(view) = self.view.as_mut()
                    && view.blocks.iter().any(|b| b.id == status.block_id)
                {
                    view.status.retain(|s| s.block_id != status.block_id);
                    if !(status.records.is_empty() && status.progress.is_none() && status.busy.is_none()) {
                        view.status.push(status.clone());
                    }
                }
            }
            ConnEvent::Event(Event::CommandFinished { block_id, record, .. }) => {
                if let Some(pane) = self.blocks.terminal(block_id) {
                    pane.update(cx, |pane, cx| pane.command_finished(record.clone(), cx));
                }
            }
            // Notifications and approval cards live in `HostsState`; the
            // bell stays ignored.
            ConnEvent::Event(
                Event::BlockBell { .. }
                | Event::HostOffered { .. }
                | Event::GrantsChanged { .. }
                | Event::ApprovalRequested { .. }
                | Event::ApprovalResolved { .. }
                | Event::BlockAttention { .. }
                // Provided tools are the agents' business (`silo-tools`).
                | Event::ToolsChanged {}
                | Event::ToolRequest(_)
                // `HostsState` fetches the new config (`config.rs`).
                | Event::ConfigChanged { .. },
            ) => {}
        }
        cx.notify();
    }

    /// `host` connected (or was already connected when this window opened).
    fn connected(&mut self, host: usize, control: Control, window: &mut Window, cx: &mut Context<Self>) {
        self.upgrading = false;
        self.refresh_settings(None, cx);
        if let Some(reason) = control.hello().server.remote_error.as_deref().filter(|_| host == 0) {
            tracing::warn!("server remote access unavailable: {reason}");
        }
        if host == 0 && self.settings.is_some() {
            self.refresh_devices(cx);
        }
        if host != self.active_host {
            return;
        }
        // The view after a reconnect only records ids.
        self.motion.reset();
        self.clear_status();
        self.upgrade_connected(cx);
        let panes: Vec<crate::blocks::BlockPane> = self.blocks.iter().map(|(_, p)| p.clone()).collect();
        for pane in panes {
            pane.set_control(&control, cx);
        }
        // Agent panes reconnect now rather than at their next retry.
        self.agents_host_up(host, true, cx);
        let preferred = self.view.as_ref().map(|v| v.session.id.clone()).or_else(|| self.wanted_session.take());
        if let Some(block) = self.wanted_block.take() {
            self.server_focus = None;
            self.call(Method::BlockFocus { block_id: block });
        }
        self.choose_session(preferred, window, cx);
    }

    /// Show `session_id` on `host`, detaching the current session's blocks.
    pub(crate) fn open_session(&mut self, host: usize, session_id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.wanted_block = None;
        if host == self.active_host && self.view.as_ref().is_some_and(|v| v.session.id == session_id) {
            return;
        }
        if host != self.active_host {
            self.leave_host(cx);
        }
        self.detach_view(cx);
        self.active_host = host;
        if self.control().is_none() {
            let cached = self.shared.read(cx).tree(host).is_some_and(|t| t.view.session.id == session_id);
            self.wanted_session = Some(session_id);
            if cached {
                self.show_cached(window, cx);
            } else {
                self.status = Some(Status::warning(format!("{} is not connected", self.hosts[host].info.name)));
            }
            cx.notify();
            return;
        }
        self.choose_session(Some(session_id), window, cx);
    }

    /// Show `host` (its cached tree until it connects, then its last or
    /// newest session).
    pub(crate) fn switch_host(&mut self, host: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.wanted_block = None;
        if host == self.active_host {
            return;
        }
        self.leave_host(cx);
        self.detach_view(cx);
        self.active_host = host;
        self.wanted_session = self.shared.read(cx).tree(host).map(|t| t.view.session.id.clone());
        self.status = Some(Status::progress(format!("Connecting to {}…", self.hosts[host].info.name)));
        self.show_cached(window, cx);
        if self.control().is_some() {
            let wanted = self.wanted_session.take();
            self.choose_session(wanted, window, cx);
        }
        cx.notify();
    }

    /// Before switching hosts: checkpoint the shown panes and keep their
    /// mirrors in memory, so coming back paints at once.
    fn leave_host(&mut self, cx: &mut Context<Self>) {
        self.checkpoint_all(cx);
        self.checkpointed.clear();
        let mirrors: Vec<(String, silo_client::Mirror)> =
            self.blocks.terminals().map(|(id, pane)| (id.clone(), pane.update(cx, |pane, _| pane.take_mirror()))).collect();
        let host = self.active_host;
        self.shared.update(cx, |shared, _| shared.put_restored(host, mirrors));
    }

    /// Drop every pane (closing its data stream) and give up ownership; this
    /// Mac's browsers go on in the off-screen host.
    pub(crate) fn detach_view(&mut self, cx: &mut Context<Self>) {
        let mut blocks: Vec<String> = self.blocks.terminals().map(|(id, _)| id.clone()).collect();
        blocks.extend(self.hand_back_browsers(cx));
        self.stash_files(cx);
        self.blocks.clear();
        self.view = None;
        self.server_focus = None;
        self.address_pending = None;
        self.composer_pending = None;
        self.motion.reset();
        if !blocks.is_empty() {
            self.call(Method::DisownBlock { block_ids: blocks });
        }
    }

    /// Give the browser panes to the off-screen host; the blocks it does not
    /// take (remote hosts').
    fn hand_back_browsers(&mut self, cx: &mut App) -> Vec<String> {
        let ids: Vec<String> = self.blocks.browsers().map(|(id, _)| id.clone()).collect();
        let panes = ids.iter().filter_map(|id| self.blocks.remove(id)?.into_browser()).collect();
        crate::browser_host::BrowserHost::keep(panes, cx)
    }

    /// Create a session on this window's host (named, or numbered by the
    /// server) and show it, in the focused block's directory, else the
    /// server's home.
    pub(crate) fn create_session(&mut self, name: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let host = self.active_host;
        let Some(control) = self.control() else {
            return;
        };
        let cwd = self.new_block_folder(window, cx);
        let task = self.rt.spawn(async move {
            control
                .call::<Created>(Method::SessionCreate {
                    name,
                    spawn: SpawnSpec { cwd, command: Vec::new(), size: None },
                    kind: BlockKind::Terminal,
                    url: None,
                })
                .await
        });
        cx.spawn_in(window, async move |this, cx| match task.await {
            Ok(Ok(created)) => {
                let _ = this.update_in(cx, |this, window, cx| this.open_session(host, created.session_id, window, cx));
            }
            Ok(Err(error)) => {
                let _ = this.update(cx, |this, cx| {
                    tracing::warn!("create session: {error:#}");
                    this.status = Some(this.failed(&error, "Couldn't create the session"));
                    cx.notify();
                });
            }
            Err(_) => {}
        })
        .detach();
    }

    pub(crate) fn rename_session(&mut self, session_id: String, name: String) {
        self.call(Method::SessionRename { session_id, name });
    }

    /// Attach to `preferred`, else the newest session, else a new one (a
    /// host is never shown without a session, like servers keep one).
    pub(crate) fn choose_session(&mut self, preferred: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(control) = self.control() else {
            return;
        };
        let task = self.rt.spawn(async move {
            if let Some(block) = crate::share::shared_block(&control) {
                return crate::share::block_view(&control, block).await;
            }
            let sessions: Vec<SessionSummary> = control.call(Method::SessionList {}).await?;
            let pick = preferred
                .and_then(|p| sessions.iter().find(|s| s.id == p || s.name == p))
                .or_else(|| sessions.iter().max_by_key(|s| s.created_at))
                .map(|s| s.id.clone());
            let id = match pick {
                Some(id) => id,
                // A link's session is gone with its link.
                None if control.hello().granted.is_some() => anyhow::bail!("nothing is shared"),
                None => {
                    let spawn = SpawnSpec { cwd: None, command: Vec::new(), size: None };
                    let created: Created = control.call(Method::SessionCreate { name: None, spawn, kind: BlockKind::Terminal, url: None }).await?;
                    created.session_id
                }
            };
            control.call::<SessionView>(Method::SessionView { session_id: id }).await
        });
        cx.spawn_in(window, async move |this, cx| {
            let view = match task.await {
                Ok(Ok(view)) => view,
                Ok(Err(error)) => {
                    let _ = this.update(cx, |this, cx| {
                        tracing::warn!("open session: {error:#}");
                        this.status = Some(this.failed(&error, "Couldn't open the session"));
                        cx.notify();
                    });
                    return;
                }
                Err(_) => return,
            };
            let _ = this.update_in(cx, |this, window, cx| {
                if this.view.as_ref().is_some_and(|v| v.session.id != view.session.id) {
                    this.detach_view(cx);
                }
                this.server_focus = None;
                this.clear_status();
                this.set_view(view, window, cx);
                this.upgrade_connected(cx);
            });
        })
        .detach();
    }

    /// Whether `handle` is the window this workspace is the root of, from a
    /// callback in `window`. Compare this, never window ids: gpui gives an
    /// entity the window that last read it while drawing, so a callback's
    /// `window` can be another one, and reading or updating "another"
    /// window that is really this one panics (the entity is leased).
    pub(crate) fn is_own_window(&self, handle: gpui::AnyWindowHandle, window: &Window, cx: &Context<Self>) -> bool {
        is_root_window::<Self>(handle, window, cx.entity_id(), cx)
    }

    /// The other Silo windows, front to back, with the host and session each
    /// shows (`None` while unreadable). This window is left out: it is never
    /// read through its handle (`is_own_window`). Not while drawing (see
    /// `other_windows`).
    pub(crate) fn window_sessions(&self, window: &Window, cx: &Context<Self>) -> Vec<(gpui::AnyWindowHandle, crate::hosts_state::WindowShows)> {
        workspace_windows(cx)
            .into_iter()
            .map(|w| w.into())
            .filter(|w: &gpui::AnyWindowHandle| !self.is_own_window(*w, window, cx))
            .map(|w| {
                let shown = w.downcast::<Self>().and_then(|h| h.read(cx).ok()).map(|ws| (ws.active_host, ws.shown_session()));
                (w, shown)
            })
            .collect()
    }

    /// The session this window shows: its view's, else (connecting, its
    /// view not there yet) the one it is about to show.
    pub(crate) fn shown_session(&self) -> Option<String> {
        self.view.as_ref().map(|v| v.session.id.clone()).or_else(|| self.wanted_session.clone())
    }

    pub(crate) fn active_window(&self) -> Option<&WindowInfo> {
        let view = self.view.as_ref()?;
        view.session.windows.iter().find(|w| w.id == view.session.active_window).or_else(|| view.session.windows.first())
    }

    /// The terminal pane of `block`, created on first sight.
    fn ensure_terminal(&mut self, block: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.blocks.contains(block) {
            return;
        }
        let control = self.control();
        let rt = self.rt.clone();
        let id = block.to_owned();
        let host = self.active_host;
        let host_name = Some(&self.hosts[host].info).filter(|h| !h.local).map(|h| h.name.clone());
        let restored = self.shared.update(cx, |shared, _| shared.take_restored(host, block));
        let pending = self.pending_blocks.contains(block);
        let pane = cx.new(|cx| Pane::new(id, host_name, rt, control, restored, pending, window, cx));
        let subscription = cx.subscribe_in(&pane, window, |this, pane, event: &PaneEvent, window, cx| match event {
            PaneEvent::Activated => {
                let block = pane.read(cx).block_id.clone();
                let change = crate::clipboard::change_count();
                if let Some(text) = crate::clipboard::writes(|w| w.take(&block, change, Instant::now())) {
                    this.copied(text, pane.read(cx).host.clone(), cx);
                }
                this.pane_activated(block);
                cx.notify();
            }
            PaneEvent::NewShell => {
                let block = pane.read(cx).block_id.clone();
                this.new_shell(block, cx);
            }
            PaneEvent::ClipboardWrite(text) => {
                let (block, host) = (pane.read(cx).block_id.clone(), pane.read(cx).host.clone());
                // A remote host writes only while the user sees the block; else on its next focus.
                let shown = window.is_window_active() && this.active_window().is_some_and(|w| crate::floats::window_blocks(w).contains(&block));
                let now = Instant::now();
                if host.is_none() || shown {
                    if crate::clipboard::writes(|w| w.apply(&block, text, now)) {
                        this.copied(text.clone(), host, cx);
                    }
                } else {
                    let change = crate::clipboard::change_count();
                    crate::clipboard::writes(|w| w.defer(&block, text.clone(), change, now));
                }
            }
            PaneEvent::Notice(message) => {
                this.flash(message.clone(), cx);
                cx.notify();
            }
            PaneEvent::Backdrop => cx.notify(),
            PaneEvent::OpenLink { url, external } => {
                // `open_file` / `open_url` of `init.lua` first (`config.rs`).
                let block = pane.read(cx).block_id.clone();
                this.open_terminal_link(block, url.clone(), *external, window, cx);
            }
        });
        self.blocks.insert(block.to_owned(), crate::blocks::BlockPane::Terminal(pane), subscription);
    }

    pub(crate) fn set_view(&mut self, view: SessionView, window: &mut Window, cx: &mut Context<Self>) {
        self.ahead_of = None;
        if self.view.as_ref().is_none_or(|old| old.session.id != view.session.id) {
            tracing::info!(session = %view.session.id, windows = view.session.windows.len(), "session shown");
        }
        window.set_window_title(&format!("{} — silo", view.session.name));
        if self.active_host == 0 {
            let id = view.session.id.clone();
            self.shared.update(cx, |shared, cx| shared.update_state(|s| s.last_session = Some(id), cx));
        }
        remember_shown(&mut self.shown, self.active_host, &view.session.id, Instant::now());
        self.track_motion(&view, window, cx);
        let live = self.control().is_some();
        if live && let Some(old) = &self.view {
            let (host, closed) = (self.active_host, cache::closed_blocks(old, &view));
            self.shared.update(cx, |shared, _| shared.forget_blocks(host, closed));
        }
        self.view = Some(view);
        let view = self.view.clone().expect("view");
        // Panes for every block of the active window; keep panes of other
        // windows that are still alive, drop the rest.
        let all: Vec<String> = view.session.windows.iter().flat_map(crate::floats::window_blocks).collect();
        // A browser leaving every window but still alive (parked) runs on
        // in the off-screen host: same page, no reload.
        let parked: Vec<String> =
            self.blocks.browsers().map(|(id, _)| id).filter(|id| !all.contains(id) && view.blocks.iter().any(|b| &b.id == *id)).cloned().collect();
        if !parked.is_empty() {
            let panes = parked.iter().filter_map(|id| self.blocks.remove(id)?.into_browser()).collect();
            let left = crate::browser_host::BrowserHost::keep(panes, cx);
            if !left.is_empty() {
                self.call(Method::DisownBlock { block_ids: left });
            }
        }
        self.blocks.retain(|id, _| all.iter().any(|a| a == id));
        let active = self.active_window().cloned();
        // A pane for every block of the active window, by its kind.
        let agents_here = self.agents_on(self.active_host);
        if let Some(active) = &active {
            for block in crate::floats::window_blocks(active) {
                match self.block_kind(&block) {
                    crate::blocks::Kind::Terminal => self.ensure_terminal(&block, window, cx),
                    crate::blocks::Kind::Browser => self.ensure_browser(&block, window, cx),
                    crate::blocks::Kind::Agent if agents_here => self.ensure_agent(&block, window, cx),
                    crate::blocks::Kind::Files => self.ensure_files(&block, window, cx),
                    crate::blocks::Kind::Changes if self.host_supports(silo_proto::compat::feature::CHANGES) => {
                        self.ensure_changes(&block, window, cx)
                    }
                    crate::blocks::Kind::Studio if self.host_supports(silo_proto::compat::feature::STUDIO) => self.ensure_studio(&block, window, cx),
                    // No pane: its card says why (`render_cell`).
                    crate::blocks::Kind::Agent | crate::blocks::Kind::Changes | crate::blocks::Kind::Studio | crate::blocks::Kind::Unsupported => {}
                }
            }
        }
        // Browsers in tabs not shown render slowly (still painting: screenshots and timers work).
        let shown: Vec<String> = active.as_ref().map(crate::floats::window_blocks).unwrap_or_default();
        for (id, pane) in self.blocks.browsers() {
            pane.update(cx, |pane, _| pane.set_hidden(!shown.contains(id)));
        }
        let infos = view.blocks.clone();
        for info in infos {
            if let Some(pane) = self.block_pane(&info.id) {
                pane.set_info(info, cx);
            }
        }
        // Follow the server's focus when it changed (split, new window,
        // another client); otherwise keep the local focus.
        // Never out of an overlay that owns focus (⌘P while an agent retitles its session).
        if let Some(active) = active {
            let focused = active.focused.clone();
            let shown = crate::floats::window_blocks(&active);
            self.focus_asked
                .take_if(|(b, before, at)| *b == focused || before.as_ref() != Some(&focused) || !shown.contains(b) || at.elapsed() > FOCUS_ASK_TTL);
            let asked = self.focus_asked.as_ref().map(|(b, before, _)| (b.as_str(), before.as_deref()));
            let holder = self.block_with_focus(window, cx);
            let local = holder.is_some();
            let overlay = self.overlay_owns_focus();
            if crate::blocks::follow_focus(&focused, self.server_focus.as_deref(), asked, local, overlay) == crate::blocks::Follow::Focus {
                self.server_focus = Some(focused.clone());
                // Already in that block (its finder, address bar, a popover's
                // filter): stay there; focusing the block would take it back to
                // its main view.
                if holder.as_deref() != Some(focused.as_str()) {
                    self.focus_block(&focused, window, cx);
                }
            }
        }
        self.focus_new_browser(window, cx);
        self.focus_new_agent(window, cx);
        self.save_tree(cx);
        cx.notify();
    }

    /// Start entry/exit motion for windows and blocks that appeared or
    /// disappeared since the last view of this session. Runs before the
    /// new view replaces the old one, so closed panes can leave a ghost.
    fn track_motion(&mut self, view: &SessionView, window: &Window, cx: &mut Context<Self>) {
        let now = Instant::now();
        let scope = view.session.id.clone();
        let windows = self.motion.windows.sync(&scope, view.session.windows.iter().map(|w| w.id.clone()).collect());
        let blocks = self.motion.blocks.sync(&scope, view.session.windows.iter().flat_map(|w| w.layout.blocks()).collect());
        // Closing panes' slots, before they are forgotten.
        let slots: std::collections::HashMap<String, Bounds<gpui::Pixels>> = {
            let cells = self.motion.measured.cells.borrow();
            blocks.removed.iter().filter_map(|id| Some((id.clone(), *cells.get(id)?))).collect()
        };
        self.motion.forget_blocks(&blocks.removed);
        if !(windows.added.is_empty() && windows.removed.is_empty() && blocks.added.is_empty() && blocks.removed.is_empty()) {
            tracing::debug!(?windows, ?blocks, reduce_motion = cx.reduce_motion(), "motion");
        }
        if cx.reduce_motion() {
            return;
        }
        let mut tab_ghosts = Vec::new();
        if let Some(old) = &self.view {
            for id in &windows.removed {
                if let Some(index) = old.session.windows.iter().position(|w| &w.id == id) {
                    let title = self.window_title(&old.session.windows[index], cx);
                    let icon = self.tab_icon(&old.session.windows[index]);
                    // The strip's children were its tabs (no ghost yet): the
                    // closed tab is child `index`. Side tabs collapse in height.
                    let width = (self.motion.tab_ghosts.is_empty() && self.state.tabs == hosts::TabPosition::Top)
                        .then(|| self.tab_scroll.bounds_for_item(index))
                        .flatten()
                        .map(|b| f32::from(b.size.width));
                    tab_ghosts.push(TabGhost { id: id.clone(), title, icon, index, width, started: now });
                }
            }
        }
        self.motion.tab_ghosts.extend(tab_ghosts);
        for id in &windows.added {
            self.motion.tab_enter.insert(id.clone(), now);
        }
        let new_active = view.session.windows.iter().find(|w| w.id == view.session.active_window).or_else(|| view.session.windows.first());
        // Zoom and unzoom grow the pane over its siblings and back.
        if let (Some(old), Some(new)) = (self.active_window(), new_active)
            && old.id == new.id
            && old.zoomed != new.zoomed
        {
            let block = if new.zoomed { new.focused.clone() } else { old.focused.clone() };
            let blocks = new.layout.blocks();
            if blocks.len() > 1 && blocks.contains(&block) {
                tracing::debug!(%block, zoomed = new.zoomed, "zoom motion");
                let settle = if self.frosted() { crate::motion::ZOOM_SETTLE } else { std::time::Duration::ZERO };
                self.motion.start_zoom(block, new.zoomed, settle, now);
            }
        }
        // A float leaving the window it stays in (closed, parked, moved to
        // another tab) recedes where it was drawn, zoomed or not.
        if let (Some(old), Some(new)) = (self.active_window().cloned(), new_active)
            && old.id == new.id
        {
            for id in crate::floats::floats_leaving(&old, new) {
                let Some(slot) = self.motion.measured.floats.borrow_mut().remove(&id) else { continue };
                let alive = view.blocks.iter().any(|b| b.id == id);
                let body = self.exit_body(&id, alive, cx);
                let fill = self.card_fill(&id, cx);
                let title = (self.header_mode(&id) != crate::pane_header::HeaderMode::Hidden).then(|| self.header_label(&id, fill, cx));
                tracing::debug!(block = %id, alive, "float ghost");
                let icon = self.block_icon(&id);
                self.motion.pane_ghosts.push(PaneGhost { body, slot, edge: motion::Edge::Bottom, float: true, icon, title, fill, started: now });
            }
            self.motion.measured.floats.borrow_mut().retain(|id, _| crate::floats::is_float(new, id));
        }
        // Pane motion only inside a window that stays active and unzoomed;
        // tab motion covers whole windows coming and going.
        let old_active = self.active_window().filter(|w| !w.zoomed).cloned();
        let (Some(old_active), Some(new_active)) = (old_active, new_active) else {
            return;
        };
        if old_active.id != new_active.id || new_active.zoomed {
            return;
        }
        let viewport = window.viewport_size();
        let left = px(self.tab_sidebar_width(window).unwrap_or(0.0));
        let body = Bounds::new(point(left, px(TITLEBAR_HEIGHT)), size(viewport.width - left, viewport.height - px(TITLEBAR_HEIGHT)));
        let (leaving, entering) = motion::pane_moves(&old_active.layout, &new_active.layout, &blocks);
        for id in leaving {
            // The whole card's slot (header and outline), as last laid out.
            let Some(slot) = slots.get(&id).copied() else { continue };
            let alive = view.blocks.iter().any(|b| b.id == id);
            let body_of = self.exit_body(&id, alive, cx);
            let fill = self.card_fill(&id, cx);
            let mode = self.header_mode(&id);
            let title = (mode != crate::pane_header::HeaderMode::Hidden).then(|| self.header_label(&id, fill, cx));
            // Away from the sibling that takes over the space; geometry
            // decides when the block was not a direct split child.
            let edge = crate::layout::sibling_side(&old_active.layout, &id).unwrap_or_else(|| motion::exit_edge(slot, body));
            tracing::debug!(block = %id, ?edge, alive, "pane ghost");
            let icon = self.block_icon(&id);
            self.motion.pane_ghosts.push(PaneGhost { body: body_of, slot, edge, float: false, icon, title, fill, started: now });
        }
        for (id, edge) in entering {
            self.motion.pane_enter.insert(id, (now, edge));
        }
    }

    /// Return keyboard focus to the focused block (any kind) after closing an overlay.
    pub(crate) fn refocus_block(&self, window: &mut Window, cx: &mut Context<Self>) {
        match self.active_window().map(|w| w.focused.clone()).filter(|b| self.has_pane(b)) {
            Some(block) => self.focus_block(&block, window, cx),
            // No terminal (server stopped, no session): keep key bindings
            // working by focusing the workspace itself.
            None => self.focus.focus(window, cx),
        }
    }

    fn copied(&mut self, text: String, host: Option<String>, cx: &mut Context<Self>) {
        let current = if host.is_some() { cx.read_from_clipboard().and_then(|item| item.text()) } else { None };
        if !crate::clipboard::lands(&text, host.is_some(), current.as_deref()) {
            return;
        }
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
        self.flash(Status::success(crate::clipboard::copied_label(host.as_deref())), cx);
        cx.notify();
    }

    pub(crate) fn pane_activated(&mut self, block: String) {
        if self.server_focus.as_deref() == Some(&block) {
            return;
        }
        let before = self.server_focus.replace(block.clone());
        self.focus_asked = Some((block.clone(), before, Instant::now()));
        self.call(Method::BlockFocus { block_id: block });
    }

    /// A window overlay (⌘P, the switcher, a dialog, a menu) is open and owns keyboard focus: nothing moves
    /// focus to a block meanwhile; closing it does (`refocus_block`).
    pub(crate) fn overlay_owns_focus(&self) -> bool {
        self.switcher.is_some()
            || self.palette.is_some()
            || self.picker.is_some()
            || self.settings.is_some()
            || self.add_host.is_some()
            || self.share.is_some()
            || self.close_confirm.is_some()
            || self.unsaved.is_some()
            || self.appearance_menu.open
            || self.background_shown()
            || self.launcher.is_open()
    }

    pub(crate) fn call(&self, method: Method) {
        let Some(control) = self.control() else {
            return;
        };
        self.rt.spawn(async move {
            if let Err(error) = control.call_value(method).await {
                tracing::warn!("request failed: {error:#}");
            }
        });
    }

    /// Sends a layout change already applied to the local view. Older
    /// snapshots are ignored until the server's confirms it; if the call
    /// fails, `revert` undoes it (unless a newer snapshot replaced it).
    pub(crate) fn call_optimistic(
        &mut self,
        method: Method,
        failure: &'static str,
        revert: impl FnOnce(&mut Self) + 'static,
        cx: &mut Context<Self>,
    ) {
        let Some(control) = self.control() else {
            return revert(self);
        };
        let base = self.view.as_ref().map(|v| v.session.revision);
        self.ahead_of = base;
        let task = self.rt.spawn(async move { control.call_value(method).await });
        cx.spawn(async move |this, cx| {
            let error = match task.await {
                Ok(Ok(_)) => return,
                Ok(Err(error)) => error,
                Err(error) => error.into(),
            };
            let _ = this.update(cx, |this, cx| {
                if this.ahead_of.is_some() && this.ahead_of == base {
                    this.ahead_of = None;
                    revert(this);
                }
                this.flash(this.failed(&error, failure), cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn focused_block(&self, window: &Window, cx: &gpui::App) -> Option<String> {
        self.block_with_focus(window, cx).or_else(|| self.active_window().map(|w| w.focused.clone()))
    }

    pub(crate) fn focused_pane(&self, window: &Window, cx: &gpui::App) -> Option<Entity<Pane>> {
        let block = self.focused_block(window, cx)?;
        self.blocks.terminal(&block).cloned()
    }

    /// The folder a new block opened from `block` (split off it, or a tab
    /// opened while it has focus) starts in: its own, else the session's
    /// ([`session_folder`]). A page or an empty block has no folder of its
    /// own, so a new agent there works in the session's project, not `~`.
    pub(crate) fn cwd_of(&self, block: &str, cx: &gpui::App) -> Option<String> {
        self.own_folder(block, cx).or_else(|| self.session_folder(Some(block), cx))
    }

    /// The folder for a new block in this session: the focused block's,
    /// else the session's.
    pub(crate) fn new_block_folder(&self, window: &Window, cx: &gpui::App) -> Option<String> {
        match self.focused_block(window, cx) {
            Some(block) => self.cwd_of(&block, cx),
            None => self.session_folder(None, cx),
        }
    }

    /// The folder block `block` works in, if its kind has one.
    fn own_folder(&self, block: &str, cx: &gpui::App) -> Option<String> {
        if !self.block_kind(block).has_folder() {
            return None;
        }
        // A terminal's pane hears of a new cwd before the view does.
        let cwd = match self.blocks.terminal(block) {
            Some(p) => p.read(cx).info.as_ref().and_then(|i| i.cwd.clone()),
            None => self.block_info(block).and_then(|i| i.cwd.clone()),
        };
        cwd.filter(|c| !c.is_empty())
    }

    /// The session's folder, as [`session_folder`] picks it among its blocks.
    fn session_folder(&self, from: Option<&str>, cx: &gpui::App) -> Option<String> {
        let view = self.view.as_ref()?;
        let active = self.active_window();
        let windows = active.into_iter().chain(view.session.windows.iter().filter(|w| Some(w.id.as_str()) != active.map(|a| a.id.as_str())));
        let mut order: Vec<String> = from.map(str::to_owned).into_iter().collect();
        for w in windows {
            order.push(w.focused.clone());
            order.extend(w.blocks());
        }
        order.extend(view.session.parked.iter().map(|p| p.id.clone()));
        let candidates: Vec<(String, bool)> = order
            .iter()
            .filter_map(|b| {
                let folder = self.own_folder(b, cx).map(|c| (c, true));
                folder.or_else(|| self.block_info(b).and_then(|i| i.cwd.clone()).map(|c| (c, false)))
            })
            .collect();
        session_folder(&candidates)
    }

    pub(crate) fn new_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = &self.view else { return };
        let session_id = view.session.id.clone();
        let cwd = self.new_block_folder(window, cx);
        let spawn = SpawnSpec { cwd, command: Vec::new(), size: None };
        let method = Method::WindowCreate { session_id, spawn, kind: BlockKind::Terminal, url: None, background: false, ids: None };
        if let Err(method) = self.instant_block(method, window, cx) {
            self.call(method);
        }
    }

    pub(crate) fn split(&mut self, axis: Axis, window: &mut Window, cx: &mut Context<Self>) {
        let Some(block) = self.focused_block(window, cx) else {
            return;
        };
        self.split_block(block, axis, window, cx);
    }

    /// Split `block` (not necessarily the focused one, e.g. from its header).
    pub(crate) fn split_block(&mut self, block: String, axis: Axis, window: &mut Window, cx: &mut Context<Self>) {
        let cwd = self.cwd_of(&block, cx);
        tracing::debug!(%block, ?axis, "split block");
        let spawn = SpawnSpec { cwd, command: Vec::new(), size: None };
        let method = Method::BlockSplit { block_id: block, axis, spawn, kind: BlockKind::Terminal, url: None, agent: None, ids: None };
        if let Err(method) = self.instant_block(method, window, cx) {
            self.call(method);
        }
    }

    /// A new block (a split or a tab of a terminal or an agent) shown at
    /// once: laid out here with ids chosen here, then made on the server
    /// (feature `instant_blocks`), whose answer brings a terminal the
    /// ticket it attaches with. Nothing waits on the network to appear.
    /// `Ok(block id)`, or the method back (untouched) where the host
    /// can't, for other kinds, or a block in a float: the caller sends it
    /// the old way.
    #[allow(clippy::result_large_err)] // the method handed back as is, on a cold path
    pub(crate) fn instant_block(&mut self, method: Method, window: &mut Window, cx: &mut Context<Self>) -> Result<String, Method> {
        let kind = match &method {
            Method::BlockSplit { kind, ids: None, .. } | Method::WindowCreate { kind, ids: None, background: false, .. } => *kind,
            _ => return Err(method),
        };
        if !matches!(kind, BlockKind::Terminal | BlockKind::Agent) || !self.host_supports(silo_proto::compat::feature::INSTANT_BLOCKS) {
            return Err(method);
        }
        let (Some(control), Some(old)) = (self.control(), self.view.clone()) else { return Err(method) };
        let block_id = fresh_id('b');
        let mut view = old.clone();
        let session_id = view.session.id.clone();
        let method = match method {
            Method::BlockSplit { block_id: anchor, axis, spawn, kind, url, agent, .. } => {
                let Some(w) = view.session.windows.iter_mut().find(|w| w.layout.contains(&anchor)) else {
                    return Err(Method::BlockSplit { block_id: anchor, axis, spawn, kind, url, agent, ids: None });
                };
                w.layout.split(&anchor, block_id.clone(), axis);
                w.zoomed = false;
                w.focused.clone_from(&block_id);
                let ids = ClientIds { block_id: block_id.clone(), window_id: None };
                Method::BlockSplit { block_id: anchor, axis, spawn, kind, url, agent, ids: Some(ids) }
            }
            Method::WindowCreate { session_id: sid, spawn, kind, url, background, .. } => {
                let window_id = fresh_id('w');
                view.session.windows.push(WindowInfo {
                    id: window_id.clone(),
                    name: None,
                    layout: Layout::block(block_id.clone()),
                    focused: block_id.clone(),
                    zoomed: false,
                    floats: Vec::new(),
                });
                view.session.active_window.clone_from(&window_id);
                let ids = ClientIds { block_id: block_id.clone(), window_id: Some(window_id) };
                Method::WindowCreate { session_id: sid, spawn, kind, url, background, ids: Some(ids) }
            }
            other => return Err(other),
        };
        let (cwd, agent) = match &method {
            Method::BlockSplit { spawn, agent, .. } => (spawn.cwd.clone(), agent.clone()),
            Method::WindowCreate { spawn, .. } => (spawn.cwd.clone(), None),
            _ => (None, None),
        };
        let mut info = placeholder_info(&block_id, &session_id, cwd);
        info.kind = kind;
        if kind == BlockKind::Agent {
            info.agent = Some(agent.unwrap_or_default());
            // Its composer takes focus as soon as the pane exists (below).
            self.composer_pending = Some(block_id.clone());
        }
        view.blocks.push(info);
        let base = old.session.revision;
        self.pending_blocks.insert(block_id.clone());
        self.set_view(view, window, cx);
        // Snapshots up to `base` predate the block; the server's next one has it.
        self.ahead_of = Some(base);
        cx.notify();
        // Split off a block the server hasn't made yet: sent once it has.
        let anchor = match &method {
            Method::BlockSplit { block_id, .. } if self.pending_blocks.contains(block_id) => Some(block_id.clone()),
            _ => None,
        };
        let id = block_id.clone();
        let send =
            move |this: &mut Self, window: &mut Window, cx: &mut Context<Self>| this.send_create(id, kind, method, control, old, base, window, cx);
        match anchor {
            Some(anchor) => self.after_created.entry(anchor).or_default().push(Box::new(send)),
            None => send(self, window, cx),
        }
        Ok(block_id)
    }

    /// Make block `id` on the server (laid out already by
    /// [`Self::instant_block`]): attach a terminal with the ticket, then
    /// send what waited on it; undo the layout if it fails.
    #[allow(clippy::too_many_arguments)]
    fn send_create(
        &mut self,
        id: String,
        kind: BlockKind,
        method: Method,
        control: Control,
        old: SessionView,
        base: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let task = self.rt.spawn(async move { control.call::<Created>(method).await });
        cx.spawn_in(window, async move |this, cx| {
            let created = task.await.map_err(anyhow::Error::from).and_then(|r| r);
            let _ = this.update_in(cx, |this, window, cx| {
                this.pending_blocks.remove(&id);
                let deferred = this.after_created.remove(&id).unwrap_or_default();
                match created {
                    Ok(created) => {
                        if let Some(pane) = this.blocks.terminal(&id).cloned() {
                            pane.update(cx, |pane, cx| pane.attach_created(created.ticket.map(|t| t.ticket), cx));
                        }
                        for then in deferred {
                            then(this, window, cx);
                        }
                    }
                    Err(error) => {
                        tracing::warn!("new block: {error:#}");
                        // What waited on it is moot: it never existed.
                        drop(deferred);
                        // Undo, unless a newer snapshot replaced the guess already.
                        if this.ahead_of == Some(base) && this.view.as_ref().is_some_and(|v| v.session.id == old.session.id) {
                            this.set_view(old, window, cx);
                        }
                        let what = if kind == BlockKind::Agent { "Couldn't open an agent" } else { "Couldn't open a new terminal" };
                        this.flash(this.failed(&error, what), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// `method` about `block`, held until the server has made it if it is
    /// still pending ([`Self::instant_block`]): sent at once otherwise.
    pub(crate) fn call_for(&mut self, block: &str, method: Method) {
        if self.pending_blocks.contains(block) {
            self.after_created.entry(block.to_owned()).or_default().push(Box::new(move |this, _, _| this.call(method)));
        } else {
            self.call(method);
        }
    }

    pub(crate) fn close_block(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(block) = self.focused_block(window, cx) {
            self.close_block_id(block, window, cx);
        }
    }

    pub(crate) fn close_block_id(&mut self, block: String, window: &mut Window, cx: &mut Context<Self>) {
        tracing::debug!(%block, "close block");
        self.close(crate::close_confirm::CloseTarget::Pane(block), window, cx);
    }

    /// Replace a block without a process by a fresh shell in its slot:
    /// split it, then close it so the new block takes the whole slot. A
    /// float can't be split, so its window's first tiled block is, and the
    /// new block is floated where the old one was.
    pub(crate) fn new_shell(&mut self, block: String, cx: &mut Context<Self>) {
        let Some(control) = self.control() else {
            return;
        };
        let Some(view) = &self.view else { return };
        let Some(w) = view.session.windows.iter().find(|w| crate::floats::window_blocks(w).contains(&block)) else {
            return;
        };
        // A float splits in place where the host can; else the window's first tiled block does.
        let float = w.float_of(&block).map(|f| f.rect).filter(|_| !self.host_supports(silo_proto::compat::feature::FLOAT_PANES));
        let Some(anchor) = (if float.is_some() { w.layout.blocks().into_iter().next() } else { Some(block.clone()) }) else {
            return;
        };
        let cwd = self.cwd_of(&block, cx);
        let task = self.rt.spawn(async move {
            let spawn = SpawnSpec { cwd, command: Vec::new(), size: None };
            let created: Created = control
                .call(Method::BlockSplit {
                    block_id: anchor,
                    axis: Axis::Horizontal,
                    spawn,
                    kind: BlockKind::Terminal,
                    url: None,
                    agent: None,
                    ids: None,
                })
                .await?;
            if let Some(rect) = float {
                control.call_value(Method::BlockFloat { block_id: created.block_id, rect: Some(rect) }).await?;
            }
            control.call_value(Method::BlockClose { block_id: block, force: false }).await?;
            anyhow::Ok(())
        });
        cx.spawn(async move |this, cx| {
            let error = match task.await {
                Ok(Ok(())) => return,
                Ok(Err(error)) => format!("{error:#}"),
                Err(error) => error.to_string(),
            };
            tracing::warn!("new shell: {error}");
            let _ = this.update(cx, |this, cx| {
                this.flash(Status::error("Couldn't start a new shell"), cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Zoom `block` (the server also focuses it), or unzoom the window.
    pub(crate) fn zoom_block(&mut self, block: String) {
        let zoomed = self.active_window().is_some_and(|w| w.zoomed);
        tracing::debug!(%block, zoomed = !zoomed, "zoom block");
        self.call(Method::BlockZoom { block_id: block, zoomed: !zoomed });
    }

    pub(crate) fn density(&self) -> hosts::Density {
        self.state.density
    }

    pub(crate) fn pane_headers(&self) -> crate::pane_header::PaneHeaders {
        self.state.pane_headers
    }

    /// How much of block `id`'s header shows: its type's setting.
    pub(crate) fn header_mode(&self, id: &str) -> crate::pane_header::HeaderMode {
        crate::pane_header::header_mode(self.block_kind(id), self.pane_headers())
    }

    pub(crate) fn set_density(&mut self, density: hosts::Density, cx: &mut Context<Self>) {
        tracing::debug!(?density, "appearance");
        self.shared.update(cx, |shared, cx| shared.update_state(|s| s.density = density, cx));
    }

    /// ⌘⌥L: the session pill shows the connection, or stops.
    pub(crate) fn toggle_link(&mut self, cx: &mut Context<Self>) {
        let show = !self.state.show_link;
        tracing::debug!(show, "connection info");
        self.link = None;
        self.shared.update(cx, |shared, cx| shared.update_state(|s| s.show_link = show, cx));
        cx.notify();
    }

    /// One reading of the active host's connection while it is shown: a
    /// remote host's selected path (QUIC's smoothed round trip, no extra
    /// traffic), this Mac's `ping` round trip, or down.
    async fn probe_link(this: &gpui::WeakEntity<Self>, cx: &mut gpui::AsyncApp) -> anyhow::Result<()> {
        let (control, rt) = this
            .update(cx, |this, cx| {
                if !this.state.show_link {
                    if this.link.take().is_some() {
                        cx.notify();
                    }
                    return None;
                }
                Some((this.control().filter(|c| !c.is_closed()), this.rt.clone()))
            })?
            .map_or((None, None), |(c, rt)| (Some(c), Some(rt)));
        let (Some(control), Some(rt)) = (control, rt) else { return Ok(()) };
        let reading = match control {
            None => Link::Down,
            Some(control) => match control.conn() {
                silo_client::transport::Conn::Iroh(conn) => match conn.path() {
                    Some(path) => {
                        let advice = path.relay.then(|| silo_client::direct::relay_advice(&control.hello().server));
                        Link::Remote(path, advice)
                    }
                    None => Link::Down,
                },
                silo_client::transport::Conn::Unix(_) => {
                    let started = Instant::now();
                    match rt.spawn(async move { control.call_value(Method::Ping {}).await }).await {
                        Ok(Ok(_)) => Link::Local(started.elapsed()),
                        _ => Link::Down,
                    }
                }
            },
        };
        this.update(cx, |this, cx| {
            if this.state.show_link && this.link.as_ref() != Some(&reading) {
                this.link = Some(reading);
                cx.notify();
            }
        })
    }

    pub(crate) fn set_pane_headers(&mut self, headers: crate::pane_header::PaneHeaders, cx: &mut Context<Self>) {
        tracing::debug!(?headers, "pane headers");
        self.shared.update(cx, |shared, cx| shared.update_state(|s| s.pane_headers = headers, cx));
    }

    pub(crate) fn match_running_app(&self) -> bool {
        self.state.match_running_app
    }

    pub(crate) fn set_match_running_app(&mut self, on: bool, cx: &mut Context<Self>) {
        tracing::debug!(on, "match running app");
        self.shared.update(cx, |shared, cx| shared.update_state(|s| s.match_running_app = on, cx));
    }

    /// The background block `id`'s program or page paints, when the chrome
    /// matches running apps.
    pub(crate) fn backdrop(&self, id: &str, cx: &gpui::App) -> Option<u32> {
        let adaptive = if self.frosted() { self.state.tint_with_app } else { self.state.match_running_app };
        if !adaptive {
            return None;
        }
        self.block_pane(id)?.backdrop(cx)
    }

    /// The fill of block `id`'s card: its backdrop, else the theme's.
    pub(crate) fn card_fill(&self, id: &str, cx: &gpui::App) -> u32 {
        self.backdrop(id, cx).unwrap_or_else(|| self.base_fill())
    }

    /// The window and cards with no app colour: the theme background,
    /// tinted when frosted.
    pub(crate) fn base_fill(&self) -> u32 {
        if self.frosted() { self.state.frost_tint.apply(theme::background()) } else { theme::background() }
    }

    pub(crate) fn frost_tint(&self) -> crate::material::FrostTint {
        self.state.frost_tint
    }

    pub(crate) fn set_frost_tint(&mut self, tint: crate::material::FrostTint, cx: &mut Context<Self>) {
        self.shared.update(cx, |shared, cx| shared.update_state(|s| s.frost_tint = tint, cx));
    }

    /// The material the user chose and why Frosted cannot render, if so.
    pub(crate) fn material(&self) -> (crate::material::Material, Result<(), crate::material::Unavailable>) {
        let available = crate::material::availability(crate::material::blur_supported(), self.reduce_transparency);
        (self.state.material, available)
    }

    /// The window renders frosted (blurred, with veils).
    pub(crate) fn frosted(&self) -> bool {
        let (choice, available) = self.material();
        crate::material::effective(choice, available) == crate::material::Material::Frosted
    }

    pub(crate) fn set_material(&mut self, material: crate::material::Material, cx: &mut Context<Self>) {
        tracing::debug!(?material, "material");
        self.shared.update(cx, |shared, cx| shared.update_state(|s| s.material = material, cx));
    }

    pub(crate) fn tint_with_app(&self) -> bool {
        self.state.tint_with_app
    }

    pub(crate) fn set_tint_with_app(&mut self, on: bool, cx: &mut Context<Self>) {
        self.shared.update(cx, |shared, cx| shared.update_state(|s| s.tint_with_app = on, cx));
    }

    pub(crate) fn translucent_apps(&self) -> bool {
        self.state.translucent_apps
    }

    pub(crate) fn set_translucent_apps(&mut self, on: bool, cx: &mut Context<Self>) {
        self.shared.update(cx, |shared, cx| shared.update_state(|s| s.translucent_apps = on, cx));
    }

    pub(crate) fn notify_prefs(&self) -> hosts::NotifyPrefs {
        self.state.notifications
    }

    /// Whether `host`'s notifications are on here.
    pub(crate) fn host_notifies(&self, host: usize) -> bool {
        self.hosts.get(host).is_some_and(|h| !self.state.quiet_hosts.contains(&h.info.key()))
    }

    pub(crate) fn check_updates(&self) -> bool {
        self.state.check_updates
    }

    pub(crate) fn set_check_updates(&mut self, on: bool, cx: &mut Context<Self>) {
        self.shared.update(cx, |shared, cx| shared.update_state(|s| s.check_updates = on, cx));
    }

    /// The colours of a card filled with `fill`: when frosted, a veil a step
    /// denser than the window ([`crate::material::CARD_DENSER`]).
    pub(crate) fn card_chrome(&self, fill: u32) -> crate::adaptive::Chrome {
        if self.frosted() {
            crate::adaptive::Chrome::veiled(fill, (self.chrome.alpha + crate::material::CARD_DENSER).min(crate::material::CARD_MOST))
        } else {
            crate::adaptive::Chrome::on(fill)
        }
    }

    /// How block `id`'s terminal paints cell backgrounds on its card of
    /// colour `fill`: frosted, the default background and the card's colour
    /// are left to the card (veiled, or its opaque look when floating).
    pub(crate) fn translucency(&self, id: &str, fill: u32, card: crate::adaptive::Chrome, cx: &gpui::App) -> Option<silo_render::Translucency> {
        let byte = |a: f32| (a.clamp(0.0, 1.0) * 255.0).round() as u8;
        self.frosted().then(|| silo_render::Translucency {
            card: fill,
            veiled: self.translucent_apps().then(|| self.blocks.terminal(id).and_then(|p| p.read(cx).backdrop())).flatten(),
            opaque_alpha: byte(crate::material::CELL_OPAQUE.max(card.alpha)),
        })
    }

    /// Blur behind the window exactly while it renders frosted.
    fn apply_material(&mut self, window: &mut Window) {
        let frosted = self.frosted();
        if self.blurred != Some(frosted) {
            self.blurred = Some(frosted);
            window.set_background_appearance(if frosted {
                gpui::WindowBackgroundAppearance::Blurred
            } else {
                gpui::WindowBackgroundAppearance::Opaque
            });
        }
    }

    /// Step the window surface toward the focused block's backdrop (fully
    /// when its pane fills the window) and derive this frame's chrome.
    fn step_chrome(&mut self, now: Instant, window: &mut Window, cx: &mut Context<Self>) {
        let theme_bg = theme::background();
        let base = self.base_fill();
        // The focused tiled block's backdrop; with a float in focus, the
        // tiled block focused last (its panes show around the float).
        let tiled = self.active_window().map(|w| w.layout.blocks()).unwrap_or_default();
        if let Some(id) = self.focused_block(window, cx).filter(|id| tiled.contains(id)) {
            self.tinted_by = Some(id);
        }
        let source = self.tinted_by.clone().filter(|id| tiled.contains(id)).or_else(|| tiled.first().cloned());
        let backdrop = source.and_then(|id| self.backdrop(&id, cx));
        let target = crate::adaptive::chrome_target(base, backdrop);
        if self.blend_theme != base {
            self.blend_theme = base;
            self.blend = crate::adaptive::Blend::new(target);
        }
        let (surface, moving) = self.blend.step(target, now, !cx.reduce_motion());
        if moving {
            window.request_animation_frame();
        }
        self.chrome = if self.frosted() {
            crate::adaptive::Chrome::veiled(surface, self.veil_alpha(surface, cx))
        } else {
            crate::adaptive::Chrome::on(surface)
        };
        // Floating surfaces drawn after this (this window's overlays) use
        // the same material: glass in a Frosted window where the backdrop can be blurred, opaque in a Solid one.
        crate::surface::set_available(self.frosted() && crate::surface::backdrop_supported());
        theme::set_veils((self.chrome.alpha < 1.0).then(|| crate::material::overlay(surface, self.chrome.alpha, theme_bg, theme::foreground())));
    }

    /// The one veil alpha of this frame: the least at which text reads on
    /// the window surface and on every visible card, the theme's terminal
    /// foreground included on terminal cards whose own colour it reads on
    /// (a program on a colour it does not read on uses its own text).
    fn veil_alpha(&self, surface: u32, cx: &gpui::App) -> f32 {
        let (theme_bg, fg) = (theme::background(), theme::foreground());
        let alpha = |color: u32, text: &[u32]| crate::material::readable_alpha(color, crate::material::VEIL, theme_bg, text);
        let mut veil = alpha(surface, &[]);
        for id in self.active_window().map(crate::floats::window_blocks).unwrap_or_default() {
            let fill = self.card_fill(&id, cx);
            let fg_text = self.blocks.terminal(&id).is_some() && theme::contrast(fg, fill) >= theme::TEXT_CONTRAST;
            veil = veil.max(if fg_text { alpha(fill, &[fg]) } else { alpha(fill, &[]) });
        }
        veil
    }

    /// The stored UI font preference (empty = Automatic).
    pub(crate) fn ui_font_family(&self) -> &str {
        &self.state.ui_font_family
    }

    /// Change the UI font (empty = Automatic): persist the exact family and
    /// re-render all chrome in it. The terminal font is untouched.
    pub(crate) fn set_ui_font_family(&mut self, family: String, window: &mut Window, cx: &mut Context<Self>) {
        let family = family.trim().to_owned();
        tracing::debug!(%family, "ui font");
        theme::apply_ui_font(&family, cx);
        self.shared.update(cx, |shared, cx| shared.update_state(|s| s.ui_font_family = family, cx));
        window.refresh();
        cx.notify();
    }

    /// Checkmark state of a setting command in the palette.
    pub(crate) fn checked(&self, command: crate::commands::Command) -> bool {
        use crate::commands::Command;
        match command {
            Command::AppearanceComfortable => self.state.density == hosts::Density::Comfortable,
            Command::AppearanceCompact => self.state.density == hosts::Density::Compact,
            Command::ShowPaneHeaders => self.state.pane_headers.every(),
            Command::HidePaneHeaders => self.state.pane_headers.none(),
            _ => false,
        }
    }

    pub(crate) fn cycle_focus(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(active) = self.active_window() else {
            return;
        };
        // Through a float's panes when focus is in one with several (a
        // float is a window of its own), else every shown block.
        let focused = self.focused_block(window, cx);
        let blocks = match focused.as_deref().and_then(|b| active.float_of(b)).map(silo_proto::model::Float::blocks) {
            Some(blocks) if blocks.len() > 1 => blocks,
            _ => crate::floats::shown_blocks(active),
        };
        if blocks.is_empty() {
            return;
        }
        let current = focused.and_then(|b| blocks.iter().position(|x| *x == b)).unwrap_or(0);
        #[allow(clippy::cast_possible_wrap, clippy::cast_sign_loss)]
        let next = (current as isize + step).rem_euclid(blocks.len() as isize) as usize;
        self.focus_block(&blocks[next], window, cx);
    }

    pub(crate) fn select_window(&mut self, index: usize) {
        let Some(view) = &self.view else { return };
        if let Some(w) = view.session.windows.get(index) {
            if w.id != view.session.active_window {
                crate::sound::play(crate::sound::Sound::Select);
            }
            self.call(Method::WindowSelect { session_id: view.session.id.clone(), window_id: w.id.clone() });
        }
    }

    /// ⌘1–8: the n-th tab, ⌘9 the last one; the n-th session row while the
    /// switcher is open.
    fn number_key(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.is_some() || self.picker.is_some() {
            return;
        }
        if self.switcher.is_some() {
            self.switch_to_row(index, window, cx);
        } else if let Some(view) = &self.view {
            self.select_window(tab_index(index, view.session.windows.len()));
        }
    }

    pub(crate) fn toggle_zoom(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(block) = self.focused_block(window, cx) {
            self.zoom_block(block);
        }
    }

    /// The status pill over the bottom of the panes, if shown.
    pub(crate) fn status_bar(&self) -> Option<&Status> {
        self.status.as_ref().filter(|_| self.view.is_some() && self.incompatible().is_none())
    }

    pub(crate) fn window_title(&self, w: &WindowInfo, cx: &gpui::App) -> String {
        if let Some(name) = &w.name {
            return name.clone();
        }
        self.block_label(&w.focused, cx)
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let now = Instant::now();
        if self.motion.prune(now) {
            window.request_animation_frame();
        }
        self.step_chrome(now, window, cx);
        self.apply_material(window);
        self.settle_background_menu();
        // A click on bare chrome (titlebar, gaps, menus) focuses the
        // workspace itself; hand focus back to the terminal so typing
        // keeps working. Focus lost with its pane (switching to a host
        // that is not connected) goes to the workspace, so shortcuts
        // keep working. Overlays own their focus and are left alone.
        let terminal = self.active_window().is_some_and(|w| self.has_pane(&w.focused));
        if ((self.focus.is_focused(window) && terminal) || window.focused(cx).is_none()) && !self.overlay_owns_focus() {
            cx.defer_in(window, |this, window, cx| {
                // Re-check: an overlay may have taken focus meanwhile.
                if (this.focus.is_focused(window) || window.focused(cx).is_none()) && !this.overlay_owns_focus() {
                    this.refocus_block(window, cx);
                }
            });
        }
        let card = match self.incompatible().cloned() {
            Some(server) => Some(self.render_incompatible(&server, cx)),
            None => self.render_remote_problem(cx),
        };
        // Frosted: no fill stacks under the cards; the titlebar, gutters
        // and cards each paint the one veil.
        let frosted = self.frosted();
        let cards = self.active_window().is_some();
        let body: AnyElement = match self.active_window().cloned() {
            Some(w) => match card {
                // The last content stays painted, read-only, around the card.
                Some(card) => div()
                    .relative()
                    .size_full()
                    .child(self.render_body(&w, now, window, cx))
                    .child(div().id("incompatible-scrim").occlude().absolute().inset_0().child(card))
                    .into_any_element(),
                None => self.render_body(&w, now, window, cx),
            },
            None => match card {
                Some(card) => card,
                None => div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .p(px(24.0))
                    .children(self.status.as_ref().map(|status| crate::status::centred(status, self.chrome.surface, cx)))
                    .into_any_element(),
            },
        };
        let ghosts = self.render_pane_ghosts(now, window);
        let appearance = self.render_appearance_menu(cx);
        let background = self.render_background_menu(cx);
        let launcher = self.render_launcher(window, cx);
        let settings = self.render_settings(window, cx);
        let titlebar = self.render_titlebar(window, cx);
        let sidebar = self.render_tab_sidebar(now, window, cx);
        let switcher = self.render_switcher(window, cx);
        let sheet = self.render_add_host(cx);
        let share = self.render_share(cx);
        let offers = self.render_offers(window, cx);
        let approvals = self.render_approvals(window, cx);
        let palette = self.render_palette(window, cx);
        let picker = self.render_picker(window, cx);
        let close_confirm = self.render_close_confirm(cx);
        let unsaved = self.render_unsaved(cx);
        let revert = self.render_revert(cx);
        let voice = self.render_voice(window, cx);
        div()
            .id("workspace")
            .key_context(self.mode_context())
            .track_focus(&self.focus)
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .when(!frosted, |el| el.bg(self.chrome.fill()))
            .text_color(rgb(theme::foreground()))
            .font_family(theme::ui_font())
            .map(|el| crate::commands::handle_actions(el, cx))
            .map(|el| crate::modes::handle(el, cx))
            .capture_key_down(cx.listener(Self::voice_key))
            .on_action(cx.listener(|this, _: &SelectWindow1, window, cx| this.number_key(0, window, cx)))
            .on_action(cx.listener(|this, _: &SelectWindow2, window, cx| this.number_key(1, window, cx)))
            .on_action(cx.listener(|this, _: &SelectWindow3, window, cx| this.number_key(2, window, cx)))
            .on_action(cx.listener(|this, _: &SelectWindow4, window, cx| this.number_key(3, window, cx)))
            .on_action(cx.listener(|this, _: &SelectWindow5, window, cx| this.number_key(4, window, cx)))
            .on_action(cx.listener(|this, _: &SelectWindow6, window, cx| this.number_key(5, window, cx)))
            .on_action(cx.listener(|this, _: &SelectWindow7, window, cx| this.number_key(6, window, cx)))
            .on_action(cx.listener(|this, _: &SelectWindow8, window, cx| this.number_key(7, window, cx)))
            .on_action(cx.listener(|this, _: &SelectWindow9, window, cx| this.number_key(8, window, cx)))
            .child(div().flex_none().when(frosted, |el| el.bg(self.chrome.fill())).child(titlebar))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_row()
                    .children(sidebar)
                    .child(div().flex_1().min_w_0().h_full().when(frosted && !cards, |el| el.bg(self.chrome.fill())).child(body)),
            )
            .children(self.status_bar().map(|status| crate::status::pill(status, self.panes_bottom() + crate::status::PILL_CLEARANCE, cx)))
            .children(ghosts)
            .children(appearance)
            .children(background)
            .children(launcher)
            .children(settings)
            .children(switcher)
            .children(offers)
            .children(approvals)
            .children(sheet)
            .children(share)
            .children(palette)
            .children(picker)
            .children(close_confirm)
            .children(unsaved)
            .children(revert)
            .children(voice)
    }
}

/// ⌘1–9: tabs, or session rows while the switcher is open.
pub fn bind_number_keys(cx: &mut gpui::App) {
    use gpui::KeyBinding;
    cx.bind_keys([
        KeyBinding::new("cmd-1", SelectWindow1, None),
        KeyBinding::new("cmd-2", SelectWindow2, None),
        KeyBinding::new("cmd-3", SelectWindow3, None),
        KeyBinding::new("cmd-4", SelectWindow4, None),
        KeyBinding::new("cmd-5", SelectWindow5, None),
        KeyBinding::new("cmd-6", SelectWindow6, None),
        KeyBinding::new("cmd-7", SelectWindow7, None),
        KeyBinding::new("cmd-8", SelectWindow8, None),
        KeyBinding::new("cmd-9", SelectWindow9, None),
    ]);
}

/// The tab for number key `index` (0-based): ⌘9 is always the last tab.
fn tab_index(index: usize, tabs: usize) -> usize {
    if index == 8 { tabs.saturating_sub(1) } else { index }
}

/// Bring Silo window `handle` forward and focus it, then `block` (host,
/// session, block) in it. Deferred: not inside another window's update.
/// Record that a window shows `session` on `host` now (most recent last,
/// at most [`SHOWN_MAX`] kept).
pub(crate) fn remember_shown(shown: &mut Vec<(usize, String, Instant)>, host: usize, session: &str, now: Instant) {
    shown.retain(|(h, s, _)| !(*h == host && s == session));
    shown.push((host, session.to_owned(), now));
    if shown.len() > SHOWN_MAX {
        shown.remove(0);
    }
}

/// Sessions a window remembers having shown.
const SHOWN_MAX: usize = 32;

/// Every Silo window, front to back: the platform's window order, then any
/// window it leaves out (gpui lists only the windows macOS orders; a
/// window it misses must still be found).
pub(crate) fn workspace_windows(cx: &App) -> Vec<gpui::WindowHandle<Workspace>> {
    let mut all: Vec<_> = cx.window_stack().unwrap_or_default().into_iter().filter_map(|w| w.downcast::<Workspace>()).collect();
    for w in cx.windows().into_iter().filter_map(|w| w.downcast::<Workspace>()) {
        if !all.iter().any(|a| a.window_id() == w.window_id()) {
            all.push(w);
        }
    }
    all
}

pub(crate) fn bring_forward(handle: gpui::AnyWindowHandle, block: Option<(usize, String, String)>, cx: &mut App) {
    cx.defer(move |cx| {
        let _ = handle.update(cx, |root, window, cx| {
            window.activate_window();
            if let Ok(workspace) = root.downcast::<Workspace>()
                && let Some((host, session, block)) = block
            {
                workspace.update(cx, |workspace, cx| workspace.reveal_block(host, Some(session), Some(block), window, cx));
            }
        });
        cx.activate(true);
    });
}

/// Whether `handle` is the window whose root is `entity` (a `V`), asked
/// from a callback running in `window` (see [`Workspace::is_own_window`]).
pub(crate) fn is_root_window<V: 'static + Render>(handle: gpui::AnyWindowHandle, window: &Window, entity: gpui::EntityId, cx: &App) -> bool {
    if handle.window_id() == window.window_handle().window_id() {
        // The window being updated is out of gpui's map: ask it.
        return window.root::<V>().flatten().is_some_and(|root| root.entity_id() == entity);
    }
    handle.downcast::<V>().and_then(|h| h.entity(cx).ok()).is_some_and(|root| root.entity_id() == entity)
}

/// A session's folder among its blocks' `(cwd, own)`, nearest first (the
/// block a new one opens from, the focused window's focused block, its
/// layout, other windows, parked blocks): the first a terminal, agent or
/// files block works in (`own`), else the first any block was opened in (a
/// page keeps the folder it opened next to).
fn session_folder(candidates: &[(String, bool)]) -> Option<String> {
    let first = |own: bool| candidates.iter().find(|(c, o)| *o == own && !c.is_empty()).map(|(c, _)| c.clone());
    first(true).or_else(|| first(false))
}

/// What waits for a pending block to exist on the server.
pub(crate) type AfterCreated = Box<dyn FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>)>;

/// How often the shown connection info is read.
const LINK_TICK: Duration = Duration::from_secs(1);

/// How long the warning that a host stays on a relay is shown: long
/// enough to read the port to open.
const RELAY_NOTICE: Duration = Duration::from_secs(15);

/// The active host's connection, as the session pill shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Link {
    /// This Mac: the round trip of a `ping`.
    Local(Duration),
    /// A remote host's selected path; on a relay, what would make it
    /// direct ([`silo_client::direct::relay_advice`]).
    Remote(silo_client::transport::PathInfo, Option<String>),
    /// Not connected (reconnecting).
    Down,
}

/// An id in the server's format (`b`/`w` and 8 hex digits), for blocks
/// and windows laid out before the server makes them.
fn fresh_id(prefix: char) -> String {
    format!("{prefix}{:08x}", rand::random::<u32>())
}

/// What the view says of a terminal until the server's snapshot does.
fn placeholder_info(id: &str, session_id: &str, cwd: Option<String>) -> BlockInfo {
    BlockInfo {
        id: id.to_owned(),
        session_id: session_id.to_owned(),
        kind: BlockKind::Terminal,
        title: "shell".into(),
        cwd,
        exited: None,
        lifecycle: Lifecycle::Running,
        size: TermSize::default(),
        owner: None,
        owner_name: None,
        sizers: Vec::new(),
        owner_block: None,
        pid: None,
        browser: None,
        agent: None,
        files: None,
        changes: None,
        studio: None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_new_block_starts_in_the_sessions_folder() {
        let c = |cwd: &str, own: bool| (cwd.to_owned(), own);
        // A page focused: the terminal beside it names the project.
        assert_eq!(super::session_folder(&[c("/p/page", false), c("/p/proj", true)]).as_deref(), Some("/p/proj"));
        // The nearest block with a folder wins.
        assert_eq!(super::session_folder(&[c("/a", true), c("/b", true)]).as_deref(), Some("/a"));
        // Only pages: the folder they opened in.
        assert_eq!(super::session_folder(&[c("", true), c("/p", false)]).as_deref(), Some("/p"));
        assert_eq!(super::session_folder(&[]), None);
    }

    #[test]
    fn cmd_nine_is_the_last_tab() {
        assert_eq!(super::tab_index(8, 3), 2);
        assert_eq!(super::tab_index(8, 12), 11);
        assert_eq!(super::tab_index(1, 3), 1);
    }

    /// The 0.1.9 crash: a view read while another window draws (the window
    /// picker reads every workspace) becomes that window's in gpui, so its
    /// callbacks get the other `window`. Telling windows apart by id then
    /// reads the view's own, leased window: `double_lease_panic`.
    mod own_window {
        use std::{cell::RefCell, rc::Rc};

        use gpui::{AnyWindowHandle, AppContext as _, Context, EventEmitter, IntoElement, Render, TestAppContext, Window, WindowHandle, div};

        use super::super::is_root_window;

        struct Bus;
        impl EventEmitter<()> for Bus {}

        #[derive(Default)]
        struct Seen {
            window: Option<AnyWindowHandle>,
            own: Vec<(AnyWindowHandle, bool)>,
            read_others: bool,
        }

        struct View {
            /// Read while drawing, as the window picker does.
            other: Option<WindowHandle<View>>,
            _sub: Option<gpui::Subscription>,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                if let Some(other) = self.other {
                    let _ = other.read(cx);
                }
                div()
            }
        }

        #[gpui::test]
        fn a_view_knows_its_window_after_another_window_reads_it(cx: &mut TestAppContext) {
            let bus = cx.new(|_| Bus);
            let seen = Rc::new(RefCell::new(Seen::default()));
            let first = cx.add_window(|window, cx| {
                let seen = seen.clone();
                let sub = cx.subscribe_in(&bus, window, move |_: &mut View, _, (), window, cx| {
                    let mut seen = seen.borrow_mut();
                    seen.window = Some(window.window_handle());
                    let me = cx.entity_id();
                    for handle in cx.windows() {
                        let own = is_root_window::<View>(handle, window, me, cx);
                        seen.own.push((handle, own));
                        // What app_requests does with the others: must not panic.
                        if !own && let Some(other) = handle.downcast::<View>() {
                            let _ = other.read(cx);
                            seen.read_others = true;
                        }
                    }
                });
                View { other: None, _sub: Some(sub) }
            });
            let second = cx.add_window(|_, _| View { other: Some(first), _sub: None });
            // The second window draws last, reading the first's view.
            cx.update_window(second.into(), |_, window, cx| _ = window.draw(cx)).unwrap();

            bus.update(cx, |_, cx| cx.emit(()));
            let seen = seen.borrow();
            let (first, second) = (AnyWindowHandle::from(first), AnyWindowHandle::from(second));
            assert_eq!(seen.window, Some(second), "gpui hands the callback the window that drew it last");
            assert!(seen.own.contains(&(first, true)), "{:?}", seen.own);
            assert!(seen.own.contains(&(second, false)), "{:?}", seen.own);
            assert!(seen.read_others);
        }
    }
}
