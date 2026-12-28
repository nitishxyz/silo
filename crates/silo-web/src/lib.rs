//! CEF boundary for browser blocks: macOS, windowless, accelerated paint into IOSurfaces.
//!
//! Flow: `Runtime::init` (after NSApp exists) → `Runtime::profile` → `Runtime::create_browser`
//! → feed input, `pump` when `Config::schedule` fires, paint `Browser::frame().buffer` with
//! gpui's `window.paint_surface`.

#![cfg(target_os = "macos")]

mod audio;
mod browser;
mod color;
mod cr_app;
mod devtools;
mod dialog;
mod download;
mod find;
mod frame;
mod gpu_watch;
mod handlers;
mod input;
mod inspector;
mod jsdialog;
mod keyboard;
pub mod layout;
mod menu;
mod permission;
mod popup;
mod profile;
mod runtime;
mod shared;
pub mod snapshot;

pub use browser::{Browser, BrowserOptions, Edit, HIDDEN_FRAME_RATE, Pinch, display_rate, frame_rate};
pub use devtools::DevToolsEvent;
pub use dialog::{FileDialog, FileDialogMode, accept_extensions};
pub use download::{DownloadProgress, DownloadRequest, DownloadState, dangerous, downloads_dir, file_name, unique_path};
pub use find::FindResult;
pub use frame::{BGRA, Frame};
pub use input::{Modifiers, MouseButton};
pub use jsdialog::{JsDialog, JsDialogKind};
pub use keyboard::KeyInput;
pub use menu::{ContextMenu, EditState, Media, MediaAction, MediaKind, MediaState, MenuCommand};
pub use permission::{Answer, Decision, Decisions, Permission, PermissionRequest, origin_key};
pub use popup::{NewTab, Popup};
pub use profile::{AGENT, Profile, Tunnel};
pub use runtime::{Config, Runtime, Schedule, preload};
pub use shared::{Cursor, Event, PopupRect, Security, ViewSize, is_blank};

/// Entry point of the `<App> Helper*.app` subprocesses; returns the process exit code.
pub fn run_helper() -> i32 {
    let Ok(exe) = std::env::current_exe() else {
        return 1;
    };
    let loader = cef::library_loader::LibraryLoader::new(&exe, true);
    if !loader.load() {
        eprintln!("silo-web helper: cannot load CEF framework relative to {}", exe.display());
        return 1;
    }
    let _ = cef::api_hash(cef::sys::CEF_API_VERSION_LAST, 0);
    let args = cef::args::Args::new();
    cef::execute_process(Some(args.as_main_args()), None, std::ptr::null_mut())
}
