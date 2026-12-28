//! State shared between a `Browser` handle and its CEF handlers.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::frame::Frame;

/// Engine-side changes, drained by the app with `Browser::take_events`.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// The main frame's committed URL; `back_forward` when the engine's own
    /// history navigation committed it.
    UrlChanged {
        url: String,
        back_forward: bool,
    },
    TitleChanged(String),
    /// `data:image/png;base64,…` of the page's 32 px favicon.
    FaviconChanged(String),
    Loading(bool),
    /// Page load progress, 0.0–1.0.
    Progress(f64),
    /// Whether the page's focused element takes text (field, contenteditable).
    EditableFocus(bool),
    /// The page's colour (`theme-color`, else its opaque background) as
    /// `0x00RRGGBB`; `None` when it has none.
    ThemeColor(Option<u32>),
    /// Whether a media element in the page plays with sound (whatever
    /// `Browser::set_audio_muted` says).
    Audible(bool),
    /// The page asked for a new tab (a modified link click, `window.open`,
    /// `target=_blank`): open it as a new browser tab.
    NewTab(crate::popup::NewTab),
    /// The page's context menu: answer with `Browser::menu_command`.
    ContextMenu(crate::menu::ContextMenu),
    /// The connection of the main frame's current entry.
    Security(Security),
    /// A download needs its path: answer with `Browser::download_to`.
    DownloadAsked(crate::DownloadRequest),
    Download(crate::DownloadProgress),
    /// Matches of the search `Browser::find` started.
    Find(crate::FindResult),
    /// A file chooser wants paths: answer with `Browser::file_dialog_done`.
    FileDialog(crate::FileDialog),
    /// The page waits on a JavaScript dialog: answer with `Browser::answer_js_dialog`.
    JsDialog(crate::JsDialog),
    /// Dialog `id` was answered (by the app or an agent) or went.
    JsDialogClosed(u32),
    /// The page asks for a permission: answer with `Browser::answer_permission`.
    PermissionAsked(crate::PermissionRequest),
    /// A request no longer waits (its document went, CEF dismissed it).
    PermissionDismissed(u64),
    CursorChanged(Cursor),
    /// IME candidate anchor in view points: `(x, y, w, h)` of the selection's first character.
    ImeBounds {
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    },
    /// `on_before_close` ran; the handle is dead. `by_page`: not asked for
    /// with `Browser::close` (a popup's `window.close()`, or a popup CEF
    /// never created): its tab should close.
    Closed {
        by_page: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cursor {
    Arrow,
    Hand,
    IBeam,
    Crosshair,
    Wait,
    NotAllowed,
    ResizeColumn,
    ResizeRow,
    Grab,
    Grabbing,
    Move,
    None,
}

/// TLS facts of a page, as Chromium judged its connection.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Security {
    /// The URL these facts are for.
    pub url: String,
    /// Loaded over a TLS connection.
    pub secure: bool,
    /// The certificate failed validation.
    pub cert_error: bool,
    /// The page displayed or ran insecure (http) content.
    pub mixed: bool,
    /// The certificate issuer's display name.
    pub issuer: Option<String>,
    /// The certificate's expiry, in Unix seconds.
    pub valid_until: Option<i64>,
}

/// View size in points (DIP) and the backing scale factor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewSize {
    pub width: u32,
    pub height: u32,
    pub scale: f32,
}

pub(crate) type Notify = Arc<dyn Fn() + Send + Sync>;

/// Where the popup widget sits in the view, in view points.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PopupRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// The popup widget's state: shown between `on_popup_show(1)` and
/// `on_popup_show(0)`, at the rect of the last `on_popup_size`.
#[derive(Default)]
pub(crate) struct PopupWidget {
    pub(crate) shown: bool,
    pub(crate) rect: PopupRect,
    pub(crate) frame: Option<Frame>,
}

impl PopupWidget {
    /// What to paint over the view: shown, sized and painted.
    pub(crate) fn visible(&self) -> Option<(Frame, PopupRect)> {
        let frame = self.frame.as_ref().filter(|_| self.shown && self.rect.width > 0 && self.rect.height > 0)?;
        Some((frame.clone(), self.rect))
    }
}

pub(crate) struct Shared {
    pub(crate) devtools: Arc<crate::devtools::Channel>,
    pub(crate) view: Mutex<ViewSize>,
    pub(crate) frame: Mutex<Option<Frame>>,
    /// The open popup widget (a `<select>` list, a date, time or colour
    /// picker): Chromium paints it apart from the view, the app over it.
    pub(crate) popup: Mutex<PopupWidget>,
    /// Set by `on_after_created`, cleared by `on_before_close`.
    pub(crate) browser: Mutex<Option<cef::Browser>>,
    pub(crate) events: Mutex<Vec<Event>>,
    /// Replaced once when the app adopts a popup (`Popup::open`).
    pub(crate) notify: Mutex<Notify>,
    /// Last `Browser::set_focus`; re-applied to each new page's widget.
    pub(crate) focused: AtomicBool,
    /// Last `Browser::set_hidden`; applied once CEF has made the browser.
    pub(crate) hidden: AtomicBool,
    /// Last mouse press or key press sent to the page.
    pub(crate) last_input: Mutex<Option<Instant>>,
    /// Last external file drop on the page: the navigation Chromium starts
    /// when the page ignores it is cancelled.
    pub(crate) dropped: Mutex<Option<Instant>>,
    /// Console prefix of the main frame's theme reports: random, so no
    /// other frame or page script can forge one.
    pub(crate) theme_tag: String,
    /// The same for the menu script's reports and its media target (`menu.rs`).
    pub(crate) menu_tag: String,
    /// The same for the media script's reports (`audio.rs`).
    pub(crate) media_tag: String,
    /// The frames playing sound.
    pub(crate) media: Mutex<crate::audio::Frames>,
    /// Last `Browser::set_audio_muted`; applied once CEF has made the browser.
    pub(crate) muted: AtomicBool,
    /// The link text the menu script reported for the coming menu, and when.
    pub(crate) menu_report: Mutex<Option<(Instant, String)>>,
    /// The frame the last context menu opened in (media actions run there).
    pub(crate) menu_frame: Mutex<Option<cef::Frame>>,
    /// Downloads waiting for a path or running, by id.
    pub(crate) downloads: Mutex<std::collections::HashMap<u32, crate::download::Pending>>,
    /// URLs `Browser::save_as` started, with the name to suggest.
    pub(crate) save_as: Mutex<Vec<(String, Option<String>)>>,
    /// The main frame's committed document is blank ([`is_blank`]); true
    /// until the first commit.
    pub(crate) blank: AtomicBool,
    /// The committed document is a real page and has painted.
    pub(crate) shown: AtomicBool,
    /// A navigation asked for before the page existed, run once it does.
    pub(crate) queued: Mutex<Option<String>>,
    /// The last main-frame URL refused for its certificate.
    pub(crate) cert_failed: Mutex<Option<String>>,
    /// The root layer's scroll offset in view points.
    pub(crate) scroll: Mutex<(f64, f64)>,
    /// The open context menu's answer, until `Browser::menu_command`.
    pub(crate) menu: Mutex<Option<cef::RunContextMenuCallback>>,
    /// Popups this page allowed that CEF has not created yet, by popup id.
    pub(crate) popups: Mutex<Vec<(i32, Arc<Shared>)>>,
    /// `Browser::close` was called: the close is the app's, not the page's.
    pub(crate) closing: AtomicBool,
    /// The windowless frame rate (`Browser::set_frame_rate`).
    pub(crate) frame_rate: AtomicU32,
    /// The last frame asked for (`Browser::begin_frame`, `Runtime::drive_pages`).
    pub(crate) frame_asked: Mutex<Option<Instant>>,
    /// Wheel fractions not sent yet (CEF takes whole points).
    pub(crate) wheel_rest: Mutex<(f32, f32)>,
    /// Flipped by each pinch: wheel events carry it as NumLock (`Browser::pinch`).
    pub(crate) wheel_relatch: AtomicBool,
    /// Open file choosers, by id.
    pub(crate) file_dialogs: Mutex<std::collections::HashMap<u32, cef::FileDialogCallback>>,
    pub(crate) next_dialog: AtomicU32,
    /// The JavaScript dialog the page waits on, by id.
    pub(crate) js_dialog: Mutex<Option<(u32, cef::JsdialogCallback)>>,
    /// Files for the next file chooser the page opens (`Browser::arm_upload`).
    pub(crate) upload: Mutex<Option<Vec<std::path::PathBuf>>>,
    /// The profile's remembered permission decisions (set at creation).
    pub(crate) sites: Mutex<Option<Arc<crate::permission::SiteStore>>>,
    /// Permission requests waiting for the user.
    pub(crate) permissions: Mutex<Vec<crate::permission::Pending>>,
    pub(crate) next_permission: AtomicU64,
    /// "Allow once" grants to forget when the document goes.
    pub(crate) once: Mutex<Vec<crate::permission::Once>>,
    /// An agent's page (`Browser::deny_prompts`): no permission or file
    /// chooser is ever asked for.
    pub(crate) deny_prompts: AtomicBool,
}

/// Whether `url` is no page: empty or `about:blank`.
#[must_use]
pub fn is_blank(url: &str) -> bool {
    let url = url.trim();
    let page = url.split(['#', '?']).next().unwrap_or_default();
    page.is_empty() || page.eq_ignore_ascii_case("about:blank")
}

/// A fresh random theme tag.
pub(crate) fn theme_tag() -> String {
    tag("theme")
}

fn tag(what: &str) -> String {
    use std::hash::{BuildHasher, Hasher};
    format!("\u{1}silo-{what}-{:016x}:", std::collections::hash_map::RandomState::new().build_hasher().finish())
}

/// How long a menu script report waits for its menu.
const MENU_REPORT: Duration = Duration::from_secs(1);

/// How long a user input counts as a gesture (Chromium's user activation).
const GESTURE: Duration = Duration::from_secs(5);

/// How long after a file drop a `file:` navigation counts as caused by it.
const DROP_NAVIGATION: Duration = Duration::from_secs(2);

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Shared {
    pub(crate) fn new(view: ViewSize, notify: Notify) -> Arc<Self> {
        let shared = Arc::new(Self {
            devtools: Arc::default(),
            view: Mutex::new(view),
            frame: Mutex::new(None),
            popup: Mutex::default(),
            browser: Mutex::new(None),
            events: Mutex::new(Vec::new()),
            notify: Mutex::new(notify),
            focused: AtomicBool::new(false),
            hidden: AtomicBool::new(false),
            last_input: Mutex::new(None),
            dropped: Mutex::new(None),
            theme_tag: theme_tag(),
            menu_tag: tag("menu"),
            media_tag: tag("media"),
            media: Mutex::default(),
            muted: AtomicBool::new(false),
            menu_report: Mutex::new(None),
            menu_frame: Mutex::new(None),
            downloads: Mutex::default(),
            save_as: Mutex::new(Vec::new()),
            blank: AtomicBool::new(true),
            shown: AtomicBool::new(false),
            queued: Mutex::new(None),
            cert_failed: Mutex::new(None),
            scroll: Mutex::new((0.0, 0.0)),
            menu: Mutex::new(None),
            popups: Mutex::new(Vec::new()),
            closing: AtomicBool::new(false),
            frame_rate: AtomicU32::new(60),
            frame_asked: Mutex::new(None),
            wheel_rest: Mutex::new((0.0, 0.0)),
            wheel_relatch: AtomicBool::new(false),
            file_dialogs: Mutex::default(),
            next_dialog: AtomicU32::new(1),
            js_dialog: Mutex::new(None),
            upload: Mutex::new(None),
            sites: Mutex::new(None),
            permissions: Mutex::new(Vec::new()),
            next_permission: AtomicU64::new(1),
            once: Mutex::new(Vec::new()),
            deny_prompts: AtomicBool::new(false),
        });
        crate::runtime::track(&shared);
        shared
    }

    pub(crate) fn notify(&self) {
        let notify = lock(&self.notify).clone();
        notify();
    }

    pub(crate) fn push(&self, event: Event) {
        lock(&self.events).push(event);
        self.notify();
    }

    /// The main frame committed `url`: a blank document hides the page
    /// until a real one paints.
    pub(crate) fn committed(&self, url: &str) {
        let blank = is_blank(url);
        self.blank.store(blank, Ordering::Release);
        if blank {
            self.shown.store(false, Ordering::Release);
        }
    }

    pub(crate) fn painted(&self) {
        if !self.blank.load(Ordering::Acquire) {
            self.shown.store(true, Ordering::Release);
        }
    }

    pub(crate) fn input(&self) {
        *lock(&self.last_input) = Some(Instant::now());
    }

    /// Whether the user interacted with the page just now; each input counts once.
    pub(crate) fn take_gesture(&self) -> bool {
        lock(&self.last_input).take().is_some_and(|at| at.elapsed() < GESTURE)
    }

    /// The link text reported for the menu opening now (empty: none).
    pub(crate) fn take_menu_report(&self) -> String {
        lock(&self.menu_report).take().filter(|(at, _)| at.elapsed() < MENU_REPORT).map(|(_, text)| text).unwrap_or_default()
    }

    /// Whether a navigation to `url` is the fallback of a file drop just now.
    pub(crate) fn drop_navigation(&self, url: &str) -> bool {
        url.starts_with("file:") && lock(&self.dropped).is_some_and(|at| at.elapsed() < DROP_NAVIGATION)
    }
}

#[cfg(test)]
mod tests {
    use super::{PopupRect, PopupWidget, is_blank};

    #[test]
    fn the_popup_paints_while_shown_sized_and_painted() {
        let buffer = core_video::pixel_buffer::CVPixelBuffer::new(crate::BGRA, 4, 4, None).unwrap();
        let frame = crate::Frame { buffer, width: 4, height: 4 };
        let rect = PopupRect { x: 10, y: 20, width: 120, height: 80 };
        let mut popup = PopupWidget { shown: true, rect, frame: None };
        assert!(popup.visible().is_none(), "not painted yet");
        popup.frame = Some(frame);
        assert_eq!(popup.visible().map(|(_, r)| r), Some(rect));
        popup.rect.height = 0;
        assert!(popup.visible().is_none(), "not sized");
        popup.rect = rect;
        popup.shown = false;
        assert!(popup.visible().is_none(), "closed");
    }

    #[test]
    fn blank_urls() {
        for url in ["", "  ", "about:blank", "ABOUT:BLANK", "about:blank#top", "about:blank?x"] {
            assert!(is_blank(url), "{url:?}");
        }
        for url in ["https://example.com", "about:blankx", "data:text/html,", "http://localhost:3000/about:blank"] {
            assert!(!is_blank(url), "{url:?}");
        }
    }
}
