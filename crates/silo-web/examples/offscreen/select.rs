//! Popup widgets on a 400x300@1x page: a `<select>`'s list and a date
//! field's picker are painted apart from the view (`PaintElementType::POPUP`)
//! and show only through `Browser::popup`. Each opens on a click with a rect
//! inside the view and a painted surface; a click on the list's third row
//! picks it (the page's title says so) and closes the popup.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail, ensure};
use silo_web::{Browser, BrowserOptions, Event, Modifiers, MouseButton, PopupRect, Runtime, ViewSize};

use crate::popups::click;
use crate::{pump_for, pump_once, wait_event};

/// The title is `v:<value>` after each change of the select.
const PAGE: &str = "data:text/html,<html><head><title>ready</title></head><body style='margin:0'>\
    <select id=s style='position:absolute;left:10px;top:10px;width:150px;height:30px;font-size:14px'>\
    <option value=a>Alabama</option><option value=b>Alaska</option><option value=c>Arizona</option>\
    <option value=d>Arkansas</option><option value=e>California</option></select>\
    <input type=date style='position:absolute;left:200px;top:10px;width:150px;height:30px'>\
    <script>document.getElementById('s').onchange = e => document.title = 'v:' + e.target.value</script></body></html>";

const SIZE: ViewSize = ViewSize { width: 400, height: 300, scale: 1.0 };

/// Pumps until the page shows a painted popup.
fn popup_opens(runtime: &Runtime, browser: &Browser, what: &str) -> Result<PopupRect> {
    let started = Instant::now();
    loop {
        pump_once(runtime);
        if let Some((frame, rect)) = browser.popup() {
            println!("offscreen: {what}: popup at {rect:?}, {}x{} surface, after {:?}", frame.width, frame.height, started.elapsed());
            ensure!(rect.width > 0 && rect.height > 0, "{what}: empty popup rect");
            ensure!(rect.x >= 0 && rect.y >= 0, "{what}: popup outside the view: {rect:?}");
            ensure!(frame.width >= rect.width as u32 && frame.height >= rect.height as u32, "{what}: surface smaller than its rect");
            return Ok(rect);
        }
        if started.elapsed() > Duration::from_secs(10) {
            bail!("{what}: no popup painted in 10s");
        }
    }
}

fn popup_closes(runtime: &Runtime, browser: &Browser, what: &str) -> Result<()> {
    let started = Instant::now();
    while browser.popup().is_some() {
        pump_once(runtime);
        if started.elapsed() > Duration::from_secs(10) {
            bail!("{what}: the popup stayed open");
        }
    }
    println!("offscreen: {what}: popup closed");
    Ok(())
}

pub fn run(runtime: &Runtime) -> Result<()> {
    let profile = runtime.profile("default", None)?;
    let options = BrowserOptions { url: PAGE, profile: &profile, size: SIZE, offscreen: false, notify: Arc::new(|| {}) };
    let browser = runtime.create_browser(options)?;
    let result = (|| {
        wait_event(runtime, &browser, "select page", |e| matches!(e, Event::Loading(false)))?;
        pump_for(runtime, Duration::from_millis(500));
        browser.set_focus(true);
        let none = Modifiers::default();

        click(&browser, (85.0, 25.0), MouseButton::Left, none);
        let list = popup_opens(runtime, &browser, "select")?;
        ensure!(list.y >= 30, "the list opens below its select: {list:?}");
        // Five rows: the third's middle.
        let row = list.height as f32 / 5.0;
        click(&browser, (list.x as f32 + list.width as f32 / 2.0, list.y as f32 + row * 2.5), MouseButton::Left, none);
        let started = Instant::now();
        loop {
            pump_once(runtime);
            if browser.take_events().into_iter().any(|e| matches!(&e, Event::TitleChanged(t) if t == "v:c")) {
                println!("offscreen: select: picked Arizona after {:?}", started.elapsed());
                break;
            }
            if started.elapsed() > Duration::from_secs(10) {
                bail!("select: a click on the third row didn't pick it");
            }
        }
        popup_closes(runtime, &browser, "select")?;

        click(&browser, (330.0, 25.0), MouseButton::Left, none);
        popup_opens(runtime, &browser, "date picker")?;
        browser.key(&silo_web::KeyInput { key: "escape", key_char: None, modifiers: none, down: true, repeat: false });
        browser.key(&silo_web::KeyInput { key: "escape", key_char: None, modifiers: none, down: false, repeat: false });
        popup_closes(runtime, &browser, "date picker")
    })();
    browser.close();
    drop(browser);
    pump_for(runtime, Duration::from_millis(300));
    result
}
