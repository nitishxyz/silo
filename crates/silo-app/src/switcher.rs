//! Session switcher popover (opened from the titlebar pill): filter or
//! create, sessions grouped by host, new session, add remote host. Only
//! sessions: a session's background blocks are behind the titlebar's
//! background button (`background.rs`) and in ⌘P's Blocks.

use crate::surface::Glassy as _;
use crate::theme::Continuous as _;
use crate::{
    assets::icon,
    hosts::HostState,
    text_field::{FieldEvent, TextField},
    theme,
    titlebar::TRAFFIC_LIGHTS,
    workspace::{TITLEBAR_HEIGHT, Workspace},
};
use gpui::{AnyElement, Context, Entity, FontWeight, IntoElement, Subscription, Window, div, prelude::*, px, rgb};

pub struct Switcher {
    pub field: Entity<TextField>,
    pub filter: String,
    pub selected: usize,
    /// Renaming this session instead of filtering.
    pub renaming: Option<String>,
    _sub: Subscription,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    Session { host: usize, id: String },
    Create(String),
    Connect(usize),
    NewSession,
    AddHost,
}

enum Row {
    Header { host: usize },
    Item(Item),
    Divider,
}

impl Workspace {
    pub(crate) fn toggle_switcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.switcher.is_some() {
            self.close_switcher(window, cx);
        } else {
            crate::sound::play(crate::sound::Sound::Pop);
            self.open_switcher(None, window, cx);
        }
    }

    pub(crate) fn open_switcher_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = &self.view else { return };
        let (id, name) = (view.session.id.clone(), view.session.name.clone());
        self.open_switcher(Some((id, name)), window, cx);
    }

    fn open_switcher(&mut self, rename: Option<(String, String)>, window: &mut Window, cx: &mut Context<Self>) {
        self.close_palette(window, cx);
        // Renaming starts empty, showing the current name; empty keeps it.
        let placeholder = rename.as_ref().map_or_else(|| "Filter or create…".to_owned(), |(_, name)| name.clone());
        let field = cx.new(|cx| TextField::new(placeholder, cx).on_glass());
        let sub = cx.subscribe_in(&field, window, |this, _, event: &FieldEvent, window, cx| this.field_event(event, window, cx));
        let focus = field.read(cx).focus.clone();
        self.switcher = Some(Switcher { field, filter: String::new(), selected: 0, renaming: rename.map(|r| r.0), _sub: sub });
        self.select_current();
        // Deferred: a mouse-down that opened us may still focus its target.
        focus.focus(window, cx);
        window.defer(cx, move |window, cx| focus.focus(window, cx));
        cx.notify();
    }

    pub(crate) fn close_switcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.switcher.take().is_some() {
            self.refocus_block(window, cx);
            cx.notify();
        }
    }

    /// Highlight the current session.
    fn select_current(&mut self) {
        let current = self.view.as_ref().map(|v| v.session.id.clone());
        let host = self.active_host;
        let items = self.items();
        if let Some(switcher) = self.switcher.as_mut() {
            switcher.selected =
                items.iter().position(|i| matches!(i, Item::Session { host: h, id } if *h == host && Some(id) == current.as_ref())).unwrap_or(0);
        }
    }

    fn rows(&self) -> Vec<Row> {
        let Some(switcher) = self.switcher.as_ref() else { return rows(&self.hosts, "", false) };
        rows(&self.hosts, &switcher.filter, switcher.renaming.is_some())
    }

    fn items(&self) -> Vec<Item> {
        self.rows().into_iter().filter_map(|r| if let Row::Item(i) = r { Some(i) } else { None }).collect()
    }

    /// Visible session rows in order; ⌘1–9 address the first nine.
    fn session_rows(&self) -> Vec<(usize, String)> {
        self.items().into_iter().filter_map(|i| if let Item::Session { host, id } = i { Some((host, id)) } else { None }).collect()
    }

    pub(crate) fn switch_to_row(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.switcher.as_ref().is_some_and(|s| s.renaming.is_some()) {
            return;
        }
        if let Some((host, id)) = self.session_rows().get(index).cloned() {
            self.activate(Item::Session { host, id }, window, cx);
        }
    }

    fn field_event(&mut self, event: &FieldEvent, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.items().len();
        let Some(switcher) = self.switcher.as_mut() else { return };
        match event {
            FieldEvent::Changed(text) => {
                switcher.filter = text.clone();
                if switcher.renaming.is_none() {
                    // Prefer the first match; else the "create" row.
                    let filter = text.trim().to_lowercase();
                    let items = self.items();
                    let first = items
                        .iter()
                        .position(|i| match i {
                            Item::Session { .. } => !filter.is_empty(),
                            Item::Create(_) => true,
                            _ => false,
                        })
                        .unwrap_or(0);
                    if let Some(s) = self.switcher.as_mut() {
                        s.selected = first;
                    }
                    if filter.is_empty() {
                        self.select_current();
                    }
                }
            }
            FieldEvent::Up => switcher.selected = (switcher.selected + count.max(1) - 1) % count.max(1),
            FieldEvent::Down => switcher.selected = (switcher.selected + 1) % count.max(1),
            FieldEvent::Cancel => {
                self.close_switcher(window, cx);
                return;
            }
            FieldEvent::Submit => {
                if let Some(id) = switcher.renaming.clone() {
                    let name = switcher.filter.trim().to_owned();
                    if !name.is_empty() {
                        self.rename_session(id, name);
                    }
                    self.close_switcher(window, cx);
                    return;
                }
                let item = self.items().get(switcher_selected(self)).cloned();
                if let Some(item) = item {
                    self.activate(item, window, cx);
                }
                return;
            }
        }
        cx.notify();
    }

    fn activate(&mut self, item: Item, window: &mut Window, cx: &mut Context<Self>) {
        self.close_switcher(window, cx);
        match item {
            Item::Session { host, id } => self.reveal_block(host, Some(id), None, window, cx),
            Item::Create(name) => self.create_session(Some(name), window, cx),
            Item::NewSession => self.create_session(None, window, cx),
            Item::AddHost => self.open_add_host(None, None, window, cx),
            Item::Connect(host) => self.pair_again(host, window, cx),
        }
        cx.notify();
    }

    fn start_rename(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.hosts[self.active_host].sessions.iter().find(|s| s.id == id).map(|s| s.name.clone()).unwrap_or_default();
        self.switcher = None;
        self.open_switcher(Some((id, name)), window, cx);
    }

    pub(crate) fn render_switcher(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let _glass = crate::surface::enter();
        let switcher = self.switcher.as_ref()?;
        let current = self.view.as_ref().map(|v| v.session.id.clone());
        let numbered = self.session_rows();
        let mut list = div().flex().flex_col().py(px(4.0));
        let mut index = 0usize;
        for row in self.rows() {
            match row {
                Row::Header { host } => {
                    let entry = &self.hosts[host];
                    let state = state_label(&entry.state, entry.info.local).map(str::to_owned).or_else(|| older(entry));
                    let dot = state_color(&entry.state);
                    list = list.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .px(px(12.0))
                            .pt(px(6.0))
                            .pb(px(3.0))
                            .text_size(px(11.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme::muted()))
                            .child(icon(if entry.info.local { "laptop" } else { "globe" }, 12.0, theme::muted()))
                            .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().child(entry.info.name.clone()))
                            .children(state.map(|s| div().flex_none().text_size(px(10.5)).font_weight(FontWeight::NORMAL).child(s)))
                            .child(div().flex_none().size(px(6.0)).rounded_full().bg(rgb(dot))),
                    );
                }
                Row::Divider => {
                    list = list.child(div().h(px(1.0)).mx(px(8.0)).my(px(4.0)).bg(rgb(theme::border())));
                }
                Row::Item(item) => {
                    let selected = index == switcher.selected;
                    let this_index = index;
                    index += 1;
                    let number = match &item {
                        Item::Session { host, id } => numbered.iter().position(|(h, i)| h == host && i == id).filter(|n| *n < 9),
                        _ => None,
                    };
                    list = list.child(self.render_item(item, selected, this_index, number, current.as_deref(), cx));
                }
            }
        }
        let renaming = switcher.renaming.is_some();
        let popover = div()
            .id("switcher")
            .occlude()
            .absolute()
            .top(px(TITLEBAR_HEIGHT - 6.0))
            .left(px(TRAFFIC_LIGHTS - 4.0))
            .w(px(280.0))
            .max_h(px((f32::from(window.viewport_size().height) - TITLEBAR_HEIGHT - 16.0).max(160.0)))
            .overflow_y_scroll()
            .glass(10.0)
            .font_family(theme::ui_font())
            .text_size(px(12.5))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .h(px(34.0))
                    .px(px(12.0))
                    .border_b_1()
                    .border_color(rgb(theme::border()))
                    .child(icon("filter", 13.0, theme::muted()))
                    .child(switcher.field.clone()),
            )
            .when(renaming, |el| {
                el.child(div().px(px(12.0)).py(px(6.0)).text_size(px(11.0)).text_color(rgb(theme::muted())).child("Enter to rename · Esc to cancel"))
            })
            .when(!renaming, |el| el.child(list));
        let backdrop = div()
            .id("switcher-backdrop")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .occlude()
            .on_mouse_down(gpui::MouseButton::Left, cx.listener(|this, _, window, cx| this.close_switcher(window, cx)))
            .on_mouse_down(gpui::MouseButton::Right, cx.listener(|this, _, window, cx| this.close_switcher(window, cx)));
        Some(div().absolute().top_0().left_0().size_full().child(backdrop).child(popover).into_any_element())
    }

    fn render_item(
        &self,
        item: Item,
        selected: bool,
        index: usize,
        number: Option<usize>,
        current: Option<&str>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (glyph, label, hint, checked): (Option<&'static str>, String, Option<String>, bool) = match &item {
            Item::Session { host, id } => {
                let sessions = &self.hosts[*host].sessions;
                let name = sessions.iter().find(|s| &s.id == id).map(|s| s.name.clone()).unwrap_or_default();
                let checked = *host == self.active_host && current == Some(id.as_str());
                let hint = number.map(|n| format!("⌘{}", n + 1));
                (None, name, hint, checked)
            }
            Item::Create(name) => (Some("plus"), format!("Create “{name}”"), Some("↩".into()), false),
            Item::Connect(_) => (Some("globe"), "Pair again…".into(), None, false),
            Item::NewSession => (Some("new-session"), "New Session".into(), crate::commands::Command::NewSession.hint(), false),
            Item::AddHost => (Some("add-host"), "Add Machine…".into(), None, false),
        };
        let counts = match &item {
            Item::Session { host, id } => self.hosts[*host].sessions.iter().find(|s| &s.id == id).map(|s| s.attention),
            _ => None,
        };
        let tip = counts.map(crate::block_status::counts_text).filter(|t| !t.is_empty());
        let badges = counts.map(|c| crate::block_status::count_badges(c, theme::overlay())).unwrap_or_default();
        let is_session = matches!(item, Item::Session { .. });
        let rename_id = if let Item::Session { id, .. } = &item { Some(id.clone()) } else { None };
        let muted = matches!(item, Item::Connect(_));
        div()
            .id(("switcher-item", index))
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .h(px(26.0))
            .mx(px(4.0))
            .px(px(8.0))
            .continuous(crate::radius::MENU_ROW)
            .when(selected, |el| el.bg(theme::row_fill()))
            .when(!selected, |el| el.hover(|s| s.bg(theme::hover_fill())))
            .cursor_pointer()
            .child(div().w(px(14.0)).flex_none().flex().justify_center().map(|el| {
                if is_session {
                    el.when(checked, |el| el.child(icon("check", 12.0, theme::foreground())))
                } else {
                    el.children(glyph.map(|g| icon(g, 13.0, theme::muted())))
                }
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .when(checked, |el| el.font_weight(FontWeight::MEDIUM))
                    .text_color(rgb(if muted { theme::muted() } else { theme::foreground() }))
                    .child(label),
            )
            .when(!badges.is_empty(), |el| el.child(div().flex().flex_none().gap(px(3.0)).children(badges)))
            .when_some(tip, |el, tip| el.tooltip(crate::tooltip::Tooltip::text(tip)))
            .children(hint.map(|h| div().flex_none().text_size(px(11.0)).text_color(rgb(theme::muted())).child(h)))
            .on_mouse_move(cx.listener(move |this, _, _, cx| {
                if let Some(s) = this.switcher.as_mut()
                    && s.selected != index
                {
                    s.selected = index;
                    cx.notify();
                }
            }))
            // Right-click renames (a click switches immediately, so a
            // double-click could not).
            .on_mouse_down(
                gpui::MouseButton::Right,
                cx.listener(move |this, _, window, cx| {
                    if let Some(id) = rename_id.clone() {
                        cx.stop_propagation();
                        this.start_rename(id, window, cx);
                    }
                }),
            )
            .on_click(cx.listener(move |this, _, window, cx| this.activate(item.clone(), window, cx)))
            .into_any_element()
    }
}

/// A connected host of an older build lacking features this app has: its
/// version, e.g. "0.1.0 · older".
pub(crate) fn older(entry: &crate::hosts_state::HostEntry) -> Option<String> {
    let hello = entry.control.as_ref()?.hello();
    let missing = silo_proto::compat::missing(&hello.features);
    (!missing.is_empty()).then(|| format!("{} · older", hello.server.version))
}

/// Quiet label after a host's name; none while connected.
pub(crate) fn state_label(state: &HostState, local: bool) -> Option<&'static str> {
    match state {
        HostState::Connected => None,
        HostState::Connecting => Some("connecting…"),
        HostState::Unreachable(_) if local => Some("unavailable"),
        HostState::Unreachable(_) => Some("offline"),
        HostState::NotPaired => Some("not paired"),
        HostState::Incompatible => Some("incompatible"),
    }
}

pub(crate) fn state_color(state: &HostState) -> u32 {
    match state {
        HostState::Connected => theme::accent(),
        HostState::Connecting => theme::muted(),
        HostState::Unreachable(_) => theme::border(),
        HostState::NotPaired | HostState::Incompatible => theme::danger(),
    }
}

/// The switcher's rows for `filter`: each host's sessions, then create,
/// new session and add host. Sessions only; no blocks.
fn rows(hosts: &[crate::hosts_state::HostEntry], filter: &str, renaming: bool) -> Vec<Row> {
    let mut rows = Vec::new();
    if renaming {
        return rows;
    }
    let text = filter.trim().to_owned();
    let filter = text.to_lowercase();
    let mut exact = false;
    for (index, host) in hosts.iter().enumerate() {
        if host.removed {
            continue;
        }
        rows.push(Row::Header { host: index });
        if host.state == HostState::NotPaired {
            rows.push(Row::Item(Item::Connect(index)));
        }
        for s in &host.sessions {
            if s.name.to_lowercase() == filter {
                exact = true;
            }
            if filter.is_empty() || s.name.to_lowercase().contains(&filter) {
                rows.push(Row::Item(Item::Session { host: index, id: s.id.clone() }));
            }
        }
    }
    if !text.is_empty() && !exact {
        rows.push(Row::Divider);
        rows.push(Row::Item(Item::Create(text)));
    }
    rows.push(Row::Divider);
    rows.push(Row::Item(Item::NewSession));
    rows.push(Row::Divider);
    rows.push(Row::Item(Item::AddHost));
    rows
}

fn switcher_selected(ws: &Workspace) -> usize {
    ws.switcher.as_ref().map_or(0, |s| s.selected)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, atomic::AtomicBool};

    use silo_proto::model::SessionSummary;

    use super::*;
    use crate::{hosts::HostInfo, hosts_state::HostEntry};

    fn host(sessions: &[(&str, &str)]) -> HostEntry {
        HostEntry {
            info: HostInfo::local(std::env::temp_dir(), Err("test".into())),
            state: HostState::Connected,
            control: None,
            busy: None,
            sessions: sessions
                .iter()
                .map(|(id, name)| SessionSummary {
                    id: (*id).into(),
                    name: (*name).into(),
                    windows: 1,
                    blocks: 2,
                    attached_clients: 1,
                    created_at: 0,
                    attention: Default::default(),
                })
                .collect(),
            paused: Arc::new(AtomicBool::new(false)),
            incompatible: None,
            removed: false,
        }
    }

    fn items(rows: Vec<Row>) -> Vec<Item> {
        rows.into_iter().filter_map(|r| if let Row::Item(i) = r { Some(i) } else { None }).collect()
    }

    #[test]
    fn the_switcher_lists_sessions_not_blocks() {
        let hosts = [host(&[("s1", "trade"), ("s2", "work")])];
        let session = |id: &str| Item::Session { host: 0, id: id.into() };
        // Unfiltered: the sessions, one after the other (a session's
        // background blocks are in the titlebar's background menu).
        assert_eq!(items(rows(&hosts, "", false)), [session("s1"), session("s2"), Item::NewSession, Item::AddHost]);
        assert_eq!(items(rows(&hosts, "tra", false)), [session("s1"), Item::Create("tra".into()), Item::NewSession, Item::AddHost]);
        assert_eq!(items(rows(&hosts, "trade", false)), [session("s1"), Item::NewSession, Item::AddHost], "an exact name creates nothing");
        assert!(rows(&hosts, "x", true).is_empty(), "renaming lists nothing");
    }
}
