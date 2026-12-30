//! Host connections on the tokio runtime: connect through the host's
//! transport, forward events to the UI, and reconnect when the connection
//! drops.

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use silo_client::{
    Control, IncompatibleServer,
    mismatch::Upgraded,
    runtime,
    service::{self, Action, Manager, Service},
};
use silo_proto::control::Event;
use tokio::sync::mpsc;

use crate::hosts::Transport;

#[allow(clippy::large_enum_variant, reason = "sent one at a time over a channel")]
pub enum ConnEvent {
    Connected(Control),
    Event(Event),
    /// An event arrived unreadable: re-fetch what events keep current.
    Resync,
    Disconnected(String),
    /// What the host's server is going through while it can't be used, until
    /// the next `Connected` or `Disconnected`; `None`: that failed.
    Busy(Option<Busy>),
    /// An incompatible local server holds this host; nothing was spawned.
    /// Sent again only when its description changes.
    IncompatibleServer(IncompatibleServer),
    /// The remote server reported a new route (already used for reconnects).
    Addr(silo_client::transport::EndpointAddr),
    /// The remote server refused this device; the loop stops.
    NotPaired,
    /// The remote server speaks another protocol; polled slowly.
    Incompatible,
    /// "Quit Silo" stopped the server on purpose: quit, don't reconnect.
    Quit,
    /// The remote connection is still on a relay after
    /// [`silo_client::direct::SETTLE`]: its path, and what to open in the
    /// host's firewall ([`silo_client::direct::relay_advice`]). Sent once
    /// per host per run.
    Relayed(silo_client::transport::PathInfo, String),
}

/// Why a server is away for a moment, on purpose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Busy {
    Starting,
    /// A server of another build hands over to a new one.
    Updating,
}

impl Busy {
    /// What bringing this Mac's server up (`actions`, having found `server`) amounts to, if anything.
    fn of(server: service::Server, actions: &[Action]) -> Option<Self> {
        match server {
            _ if actions.is_empty() => None,
            service::Server::Other => Some(Self::Updating),
            _ => Some(Self::Starting),
        }
    }

    /// The window's status meanwhile; `host`: a remote one's name.
    pub fn text(self, host: Option<&str>) -> String {
        let on = host.map(|h| format!(" on {h}")).unwrap_or_default();
        match self {
            Self::Starting => format!("Starting Silo{on}…"),
            Self::Updating => format!("Updating Silo{on}…"),
        }
    }
}

/// How often to look again while an incompatible server holds the host.
const INCOMPATIBLE_POLL: Duration = Duration::from_secs(2);
/// Retry delay while a remote server hands over to a new build.
const UPGRADING_RETRY: Duration = Duration::from_millis(300);
/// How often a connected remote host's address is re-read.
const ADDR_REFRESH: Duration = Duration::from_secs(300);

/// Delay before bringing the local server up again after failed attempt
/// `attempt` (0-based), or while a server of another build serves:
/// doubling from 5 s, capped at 5 min.
fn ensure_retry(attempt: u32) -> Duration {
    Duration::from_secs(5u64.saturating_mul(1 << attempt.min(6)).min(300))
}

/// Why a connect attempt failed, as far as the UI cares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    Unreachable,
    Upgrading,
    NotPaired,
    Incompatible,
}

#[must_use]
pub fn classify(error: &anyhow::Error) -> Failure {
    if error.downcast_ref::<silo_client::Upgrading>().is_some() {
        Failure::Upgrading
    } else if error.downcast_ref::<silo_client::Unauthorized>().is_some() {
        Failure::NotPaired
    } else if error.downcast_ref::<silo_client::IncompatibleProtocol>().is_some() {
        Failure::Incompatible
    } else {
        Failure::Unreachable
    }
}

/// Delay before retry `attempt` (0-based): doubling from 100 ms locally or
/// 250 ms remotely, capped at 3 s / 15 s, scaled by `jitter` in [0, 1] to
/// 50–100 %.
#[must_use]
pub fn backoff(attempt: u32, remote: bool, jitter: f64) -> Duration {
    let (base, cap): (u64, u64) = if remote { (250, 15_000) } else { (100, 3_000) };
    let full = base.saturating_mul(1u64 << attempt.min(16)).min(cap);
    Duration::from_millis(full).mul_f64(0.5 + 0.5 * jitter.clamp(0.0, 1.0))
}

fn jitter() -> f64 {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
    f64::from(nanos % 1000) / 999.0
}

/// The server binary: the app bundle's `Silo Server.app` (in
/// `Contents/Helpers`) or `silo` next to this executable (cargo target
/// dir), else `silo` on `PATH`.
#[must_use]
pub fn server_exe() -> PathBuf {
    server_exe_path()
}

/// How this app introduces itself to servers.
#[must_use]
pub fn client_name() -> String {
    format!("Silo {} (macOS, pid {})", env!("CARGO_PKG_VERSION"), std::process::id())
}

/// This install's id for its own view of every session
/// (`ClientHello::view`): which tab it shows, where its focus is. Made
/// once and kept in `$SILO_HOME/view-id`, so each Mac comes back to where
/// it was on every host; a file that cannot be written gives an id for
/// this run only.
#[must_use]
pub fn view_id(home: &Path) -> String {
    let path = home.join("view-id");
    let saved = std::fs::read_to_string(&path).ok().map(|id| id.trim().to_owned()).filter(|id| valid_view_id(id));
    saved.unwrap_or_else(|| {
        let id = format!("{:016x}", rand::random::<u64>());
        let _ = std::fs::create_dir_all(home);
        let _ = std::fs::write(&path, &id);
        id
    })
}

fn valid_view_id(id: &str) -> bool {
    (8..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn server_exe_path() -> PathBuf {
    if let Some(path) = std::env::var_os("SILO_SERVER_EXE") {
        return path.into();
    }
    if let Some(path) = helper() {
        return path;
    }
    if let Some(path) = sibling(&["silo"]) {
        return path;
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join("silo");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from("silo")
}

const BUNDLE_ID: &str = silo_client::update::APP_ID;

/// How this Mac's server runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Launch {
    /// As the launchd agent: in the background, at login.
    Launchd,
    /// A plain server for this app's state directory.
    Plain,
}

/// What decides [`Launch`].
struct Origin<'a> {
    silo_home: Option<&'a OsStr>,
    release: bool,
    /// This executable, canonical.
    app_exe: &'a Path,
    server_exe: &'a Path,
    bundle_id: Option<&'a str>,
    user_home: &'a Path,
}

/// Where a release Silo.app runs from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    /// (~)/Applications.
    Installed,
    /// A disk image or App Translocation.
    Mounted,
    /// Anywhere else (a cargo target dir, Downloads).
    Elsewhere,
}

/// A release Silo.app running its own server, and where it is; `None`
/// for debug builds, dev bundles and bare binaries.
fn release_app<'a>(o: &Origin<'a>) -> Option<(&'a Path, Place)> {
    let app = bundle_of(o.app_exe).filter(|_| o.release)?;
    if o.server_exe != runtime::helper_exe(app, silo_proto::Channel::Release) || o.bundle_id != Some(BUNDLE_ID) {
        return None;
    }
    let dir = app.parent().unwrap_or(app);
    let place = if dir == Path::new("/Applications") || dir == o.user_home.join("Applications") {
        Place::Installed
    } else if app.starts_with("/Volumes") || app.components().any(|c| c.as_os_str() == "AppTranslocation") {
        Place::Mounted
    } else {
        Place::Elsewhere
    };
    Some((app, place))
}

fn default_home(o: &Origin) -> bool {
    o.silo_home.is_none_or(OsStr::is_empty)
}

/// launchd for a release Silo.app running its own server for the default
/// state directory from where users run apps: (~)/Applications, a disk
/// image, App Translocation (the job runs a runtime copy, never the
/// bundle). Elsewhere (a cargo target dir) a plain server.
fn launch(o: &Origin) -> Launch {
    match release_app(o) {
        Some((_, Place::Installed | Place::Mounted)) if default_home(o) => Launch::Launchd,
        _ => Launch::Plain,
    }
}

/// The bundle the updater may replace: the release Silo.app that
/// [`launch`] runs under launchd, when it is installed ((~)/Applications;
/// a disk image or a translocated copy cannot be replaced). `anywhere`
/// (only with the updater's loopback test feed) also takes another folder
/// and state directory.
fn updatable<'a>(o: &Origin<'a>, anywhere: bool) -> Option<&'a Path> {
    match release_app(o)? {
        (app, Place::Installed) if default_home(o) || anywhere => Some(app),
        (app, Place::Elsewhere) if anywhere => Some(app),
        _ => None,
    }
}

/// `X.app` for `X.app/Contents/MacOS/Silo`.
fn bundle_of(exe: &Path) -> Option<&Path> {
    let macos = exe.parent().filter(|_| exe.file_name() == Some(OsStr::new("Silo")))?;
    let app = macos.parent().filter(|_| macos.ends_with("Contents/MacOS"))?.parent()?;
    app.extension().is_some_and(|e| e == "app").then_some(app)
}

/// This process's [`Origin`], given to `f`.
fn with_origin<T>(server_exe: &Path, f: impl FnOnce(&Origin) -> T) -> T {
    let app_exe = std::env::current_exe().and_then(|e| e.canonicalize()).unwrap_or_default();
    let user_home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let plist = bundle_of(&app_exe).and_then(|app| std::fs::read_to_string(app.join("Contents/Info.plist")).ok()).unwrap_or_default();
    let silo_home = std::env::var_os("SILO_HOME");
    f(&Origin {
        silo_home: silo_home.as_deref(),
        // A release-channel build (SILO_CHANNEL=release): a dev build never
        // runs the launchd job or the updater, whatever its bundle says.
        release: !cfg!(debug_assertions) && silo_proto::CHANNEL == silo_proto::Channel::Release,
        app_exe: &app_exe,
        server_exe,
        bundle_id: silo_client::update::plist_string(&plist, "CFBundleIdentifier"),
        user_home: &user_home,
    })
}

/// The Silo.app the updater may replace ([`updatable`]), if this is one.
pub fn updatable_app(server_exe: &Path, anywhere: bool) -> Option<PathBuf> {
    with_origin(server_exe, |o| updatable(o, anywhere).map(Path::to_owned))
}

/// This Mac's server: who runs it, or why it can't be started.
pub fn local_service(home: &Path, server_exe: PathBuf) -> Result<Service, String> {
    let launch = with_origin(&server_exe, launch);
    let manager = if launch == Launch::Launchd { service::detect(&service::System) } else { Manager::None };
    tracing::info!(?launch, ?manager, "server launch");
    let exe = if manager == Manager::Launchd { managed_exe(home, &server_exe) } else { Ok(server_exe) };
    exe.map_err(anyhow::Error::from).and_then(|exe| Service::local(manager, exe, home.to_owned())).map_err(|e| {
        tracing::warn!("server: {e:#}");
        "Silo's server is missing".to_owned()
    })
}

/// The launchd job's `silo`: this build's runtime copy of the bundled
/// server (`<home>/runtime/Silo Server.app/Contents/MacOS/silo`).
fn managed_exe(home: &Path, server_exe: &Path) -> std::io::Result<PathBuf> {
    runtime::install(home, server_exe)
}

/// `service::up` on a blocking thread (launchctl and the waits stay off
/// the network runtime); its notes. Under launchd, then drops the runtime
/// copies of other builds nothing runs from.
async fn up(svc: &Service, busy: impl Fn(Busy) + Send + Sync + 'static) -> anyhow::Result<Vec<String>> {
    let svc = svc.clone();
    tokio::task::spawn_blocking(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let planned = |server, actions: &[Action]| {
            if let Some(what) = Busy::of(server, actions) {
                busy(what);
            }
        };
        let notes = rt.block_on(async { service::up_with(&svc, &service::System, &client_name(), &planned).await.map(|up| up.notes) })?;
        if svc.manager == Manager::Launchd {
            runtime::collect(&svc.silo_home);
        }
        Ok(notes)
    })
    .await?
}

/// Bring the server up as `svc` runs it: install or refresh the launchd
/// job, take over a server of another build live, adopt an unmanaged one,
/// or start a plain server. Failures are logged; the connection loop
/// reports what it then finds and retries. Whether it succeeded. The
/// windows are told what is going on ([`ConnEvent::Busy`]).
async fn ensure(svc: &Service, tx: &mpsc::UnboundedSender<ConnEvent>) -> bool {
    let events = tx.clone();
    match up(svc, move |what| drop(events.send(ConnEvent::Busy(Some(what))))).await {
        Ok(notes) => {
            notes.iter().for_each(|note| tracing::info!("service: {note}"));
            true
        }
        Err(error) => {
            tracing::warn!("start server: {error:#}");
            let _ = tx.send(ConnEvent::Busy(None));
            false
        }
    }
}

/// When the local server should next be brought up ([`ensure`]): due at
/// start, again with backoff after a failure or while a compatible server
/// of another build (not taken over yet) serves.
#[derive(Debug)]
struct Ensure {
    due: Option<tokio::time::Instant>,
    attempt: u32,
}

impl Ensure {
    fn now() -> Self {
        Self { due: Some(tokio::time::Instant::now()), attempt: 0 }
    }

    fn is_due(&self) -> bool {
        self.due.is_some_and(|due| due <= tokio::time::Instant::now())
    }

    /// Record an attempt's outcome.
    fn done(&mut self, ok: bool) {
        if ok {
            self.attempt = 0;
            self.due = None;
        } else {
            self.due = Some(tokio::time::Instant::now() + ensure_retry(self.attempt));
            self.attempt = self.attempt.saturating_add(1);
        }
    }

    /// Connected to a server of `build`: another build is taken over later.
    fn connected(&mut self, build: &str) {
        if build == silo_proto::BUILD {
            *self = Self { due: None, attempt: 0 };
        } else if self.due.is_none() {
            self.due = Some(tokio::time::Instant::now() + ensure_retry(self.attempt));
        }
    }

    async fn wait(&self) {
        match self.due {
            Some(due) => tokio::time::sleep_until(due).await,
            None => std::future::pending().await,
        }
    }
}

/// The server is gone and no process holds its state directory (Restart, a
/// crash): start it again. Under launchd only while the job is loaded, so
/// `silo down` stays down.
async fn revive(svc: &Service) {
    let svc = svc.clone();
    let revived = tokio::task::spawn_blocking(move || revive_with(&svc, &service::System)).await;
    match revived.map_err(anyhow::Error::from).and_then(|r| r) {
        Ok(Some(action)) => tracing::info!(?action, "server revived"),
        Ok(None) => tracing::info!("service not loaded or already starting; not starting the server"),
        Err(error) => tracing::warn!("start server: {error:#}"),
    }
}

/// [`revive`]'s step: a plain server, or the loaded launchd job if it is
/// not running (KeepAlive may already be restarting it; never `-k` that).
fn revive_with(svc: &Service, runner: &dyn service::Runner) -> anyhow::Result<Option<Action>> {
    let action = match svc.manager {
        Manager::None => Action::Spawn,
        _ => {
            let state = svc.probe(runner, service::Server::Absent)?;
            if !state.loaded || state.running {
                return Ok(None);
            }
            Action::Start
        }
    };
    svc.apply(runner, &[action])?;
    Ok(Some(action))
}

/// Replace the different-build server (see `mismatch::upgrade`), then
/// bring this build's up under `svc`.
///
/// # Errors
/// The old server could not be replaced or this build's started.
pub async fn upgrade(svc: &Service, server: &IncompatibleServer) -> anyhow::Result<Upgraded> {
    let upgraded = silo_client::mismatch::upgrade(&svc.silo_home, &svc.exe, server).await?;
    tracing::info!(?upgraded, "upgraded server");
    up(svc, |_| {}).await?;
    Ok(upgraded)
}

/// This channel's server helper app's `silo`, when this executable is an
/// app bundle's: `../Helpers/<Silo Server|SiloDev Server>.app/Contents/MacOS/silo`.
fn helper() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe = exe.canonicalize().unwrap_or(exe);
    helper_of(&exe)
}

fn helper_of(exe: &Path) -> Option<PathBuf> {
    Some(runtime::helper_exe(app_of(exe)?, silo_proto::CHANNEL)).filter(|exe| exe.is_file())
}

/// The app bundle executable `exe` (in its `Contents/MacOS`) belongs to.
fn app_of(exe: &Path) -> Option<&Path> {
    exe.parent().filter(|macos| macos.ends_with("Contents/MacOS"))?.parent()?.parent()
}

/// The menu-bar agent this app runs when no launchd job manages the server:
/// the one inside its bundle's server bundle, or `silo-menubar` next to an
/// unbundled executable (the cargo target dir).
#[must_use]
pub fn menubar_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe = exe.canonicalize().unwrap_or(exe);
    menubar_of(&exe)
}

fn menubar_of(exe: &Path) -> Option<PathBuf> {
    match app_of(exe) {
        Some(app) => Some(runtime::menubar_in(&runtime::helper_app(app, silo_proto::CHANNEL), silo_proto::CHANNEL)).filter(|agent| agent.is_file()),
        None => Some(exe.with_file_name(runtime::MENUBAR)).filter(|agent| agent.is_file()),
    }
}

/// A binary next to this executable (not this executable itself, which on a
/// case-insensitive volume may answer to another name).
#[must_use]
pub fn sibling(names: &[&str]) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe = exe.canonicalize().unwrap_or(exe);
    let dir = exe.parent()?;
    names.iter().map(|name| dir.join(name)).find(|candidate| candidate.is_file() && candidate.canonicalize().ok().as_deref() != Some(exe.as_path()))
}

/// Start a host connection loop. While `paused` is set (Stop Server) the
/// loop neither connects nor starts a server.
pub fn start(rt: &tokio::runtime::Handle, transport: Transport, paused: Arc<AtomicBool>) -> mpsc::UnboundedReceiver<ConnEvent> {
    let (tx, rx) = mpsc::unbounded_channel();
    rt.spawn(run(transport, tx, paused));
    rx
}

/// The remote server's current route from `server.info`, if it has one.
async fn server_addr(control: &Control) -> Option<silo_client::transport::EndpointAddr> {
    silo_client::hosts::current_addr(control).await.inspect_err(|e| tracing::debug!("server address: {e:#}")).ok().flatten()
}

/// How long logging in again may take: the login server may start the
/// account's server first.
const RELOGIN_LIMIT: Duration = Duration::from_secs(90);

/// A remote host that did not answer: log in again through its login
/// server, if it has one (see [`Transport::relogin`]); whether it worked.
/// A new route is sent on as [`ConnEvent::Addr`].
async fn relogin(transport: &mut Transport, name: &str, tx: &mpsc::UnboundedSender<ConnEvent>) -> bool {
    let Transport::Iroh { addr: before, .. } = &*transport else { return false };
    let before = before.clone();
    match tokio::time::timeout(RELOGIN_LIMIT, transport.relogin(name)).await {
        Ok(None) => false,
        Ok(Some(Ok(addr))) => {
            tracing::info!(host = %addr.id, "logged in again through the login server");
            if addr != before {
                let _ = tx.send(ConnEvent::Addr(addr));
            }
            true
        }
        Ok(Some(Err(error))) => {
            tracing::warn!(host = %before.id, "log in again through the login server: {error:#}");
            false
        }
        Err(_) => {
            tracing::warn!(host = %before.id, "log in again through the login server: timed out");
            false
        }
    }
}

async fn run(mut transport: Transport, tx: mpsc::UnboundedSender<ConnEvent>, paused: Arc<AtomicBool>) {
    let name = client_name();
    let remote = transport.is_remote();
    let mut attempt = 0u32;
    let mut incompatible_remote = false;
    let mut other_channel = false;
    let mut incompatible: Option<IncompatibleServer> = None;
    let mut ensured = Ensure::now();
    // A relayed connection is reported once: reconnects keep the cause.
    let mut relay_reported = !remote;
    loop {
        if paused.load(Ordering::Acquire) {
            if tx.is_closed() {
                return;
            }
            // Start Server after Stop: up again (Stop disabled the launchd job).
            ensured = Ensure::now();
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        // Quit Silo stopped the incompatible server: don't start ours.
        if let Some(pid) = incompatible.as_ref().and_then(|s| s.pid)
            && quit_requested(&transport, pid)
        {
            tracing::info!(pid, "incompatible server stopped by Quit Silo");
            let _ = tx.send(ConnEvent::Quit);
            return;
        }
        if let Transport::Local { service: Ok(service), .. } = &transport
            && ensured.is_due()
        {
            ensured.done(ensure(service, &tx).await);
        }
        // A stopped server accepts the socket but never answers the hello.
        let limit = if remote { silo_client::PING_TIMEOUT_IROH } else { silo_client::PING_TIMEOUT_LOCAL };
        let not_responding = || Err(anyhow::Error::new(silo_client::login::NotAnswering("server not responding".into())));
        let mut connected = tokio::time::timeout(limit, transport.connect(&name)).await.unwrap_or_else(|_| not_responding());
        // A host added through a login server that does not answer (its
        // server is not running): log in there again, which starts it, and
        // retry once. At most one login per attempt; a failure goes on to
        // the backoff below.
        if let Err(error) = &connected
            && silo_client::login::not_answering(error)
            && relogin(&mut transport, &name, &tx).await
        {
            connected = tokio::time::timeout(limit, transport.connect(&name)).await.unwrap_or_else(|_| not_responding());
        }
        match connected {
            Ok((control, mut events)) => {
                attempt = 0;
                incompatible_remote = false;
                other_channel = false;
                incompatible = None;
                let pid = control.hello().server.pid;
                tracing::info!(pid, "connected to silo server");
                if let silo_client::transport::Conn::Iroh(conn) = control.conn() {
                    tracing::info!(path = conn.path_summary().as_deref().unwrap_or("none"), "remote path");
                }
                let local = match &transport {
                    Transport::Local { service: Ok(service), .. } => Some(service.clone()),
                    _ => None,
                };
                if let Transport::Local { home, .. } = &transport {
                    silo_proto::paths::clear_quit(home, Some(pid));
                }
                if local.is_some() {
                    ensured.connected(&control.hello().build);
                }
                if tx.send(ConnEvent::Connected(control.clone())).is_err() {
                    return;
                }
                // Remote: read the server's current route now and every few
                // minutes, so a restart or port change stays reachable.
                let mut info = tokio::time::interval(ADDR_REFRESH);
                let heartbeat = control.clone().heartbeat();
                tokio::pin!(heartbeat);
                // Hole punching gets its time before the path counts.
                let relay_check = tokio::time::sleep(silo_client::direct::SETTLE);
                tokio::pin!(relay_check);
                let mut relay_checked = relay_reported;
                let mut stale = control.stale();
                let mut hung = false;
                let mut updated = false;
                loop {
                    tokio::select! {
                        event = events.recv() => {
                            let Some((_, event)) = event else { break };
                            if tx.send(ConnEvent::Event(event)).is_err() {
                                return;
                            }
                        }
                        Ok(()) = stale.changed() => {
                            if tx.send(ConnEvent::Resync).is_err() {
                                return;
                            }
                        }
                        // A compatible server of another build: take it over
                        // to this one (the connection then drops and comes
                        // back to the new server).
                        () = ensured.wait(), if local.is_some() => {
                            if let Some(service) = &local {
                                updated = ensure(service, &tx).await;
                                ensured.done(updated);
                            }
                        }
                        () = &mut heartbeat => {
                            tracing::warn!(pid, "server not responding");
                            hung = true;
                            break;
                        }
                        () = &mut relay_check, if !relay_checked => {
                            relay_checked = true;
                            if let silo_client::transport::Conn::Iroh(conn) = control.conn()
                                && let Some(path) = conn.path().filter(|p| p.relay)
                            {
                                let advice = silo_client::direct::relay_advice(&control.hello().server);
                                tracing::warn!(path = conn.path_summary().as_deref().unwrap_or("none"), "still on a relay: {advice}");
                                relay_reported = true;
                                if tx.send(ConnEvent::Relayed(path, advice)).is_err() {
                                    return;
                                }
                            }
                        }
                        _ = info.tick(), if remote => {
                            if let Some(addr) = server_addr(&control).await
                                && let Transport::Iroh { home, addr: current } = &mut transport
                                && addr.id == current.id
                                && !addr.is_empty()
                            {
                                // Stored as the CLI does: hosts.json may hold
                                // an older route than this connection's.
                                if let Err(error) = silo_client::hosts::store_addr(home, addr.clone()) {
                                    tracing::warn!("save host address: {error:#}");
                                }
                                if *current != addr {
                                    current.clone_from(&addr);
                                    if tx.send(ConnEvent::Addr(addr)).is_err() {
                                        return;
                                    }
                                }
                            }
                        }
                    }
                }
                if quit_requested(&transport, pid) {
                    tracing::info!(pid, "server stopped by Quit Silo");
                    let _ = tx.send(ConnEvent::Quit);
                    return;
                }
                let reason = if hung {
                    "server not responding"
                } else if paused.load(Ordering::Acquire) {
                    "server stopped"
                } else {
                    "connection closed"
                };
                if tx.send(ConnEvent::Disconnected(reason.into())).is_err() {
                    return;
                }
                // Its successor is up already: not offline, about to connect.
                if updated && !hung {
                    let _ = tx.send(ConnEvent::Busy(Some(Busy::Updating)));
                }
            }
            Err(error) => {
                if let Some(server) = error.downcast_ref::<IncompatibleServer>() {
                    // Slow, quiet polling: nothing is spawned meanwhile.
                    if incompatible.as_ref() != Some(server) {
                        tracing::info!(?server, "incompatible server");
                        incompatible = Some(server.clone());
                        if tx.send(ConnEvent::IncompatibleServer(server.clone())).is_err() {
                            return;
                        }
                    }
                    if tx.is_closed() {
                        return;
                    }
                    tokio::time::sleep(INCOMPATIBLE_POLL).await;
                    continue;
                }
                incompatible = None;
                if let Some(other) = error.downcast_ref::<silo_proto::OtherChannel>() {
                    // Polled slowly; nothing is spawned or taken over.
                    if !std::mem::replace(&mut other_channel, true) {
                        tracing::warn!("{other}");
                        if tx.send(ConnEvent::Disconnected(other.to_string())).is_err() {
                            return;
                        }
                    }
                    tokio::time::sleep(INCOMPATIBLE_POLL).await;
                    continue;
                }
                tracing::debug!("connect failed: {error:#}");
                let delay = match classify(&error) {
                    Failure::Upgrading => {
                        let _ = tx.send(ConnEvent::Busy(Some(Busy::Updating)));
                        UPGRADING_RETRY
                    }
                    Failure::NotPaired => {
                        let _ = tx.send(ConnEvent::NotPaired);
                        return;
                    }
                    Failure::Incompatible => {
                        if !std::mem::replace(&mut incompatible_remote, true) && tx.send(ConnEvent::Incompatible).is_err() {
                            return;
                        }
                        backoff(u32::MAX, remote, jitter())
                    }
                    Failure::Unreachable => {
                        incompatible_remote = false;
                        let reason = match &transport {
                            Transport::Local { service: Err(reason), .. } => reason.clone(),
                            Transport::Local { home, service: Ok(service) } => {
                                if !silo_client::mismatch::server_lock_held(home) {
                                    revive(service).await;
                                }
                                "connection failed".into()
                            }
                            Transport::Iroh { .. } | Transport::Shared { .. } => "connection failed".into(),
                        };
                        // The full error (paths and all) stays in the log.
                        if tx.send(ConnEvent::Disconnected(reason)).is_err() {
                            return;
                        }
                        backoff(attempt, remote, jitter())
                    }
                };
                if tx.is_closed() {
                    return;
                }
                attempt = attempt.saturating_add(1);
                tokio::time::sleep(delay).await;
            }
        }
    }
}

/// Whether the server with `pid` went away because of "Quit Silo" (as
/// opposed to a crash, idle exit, Stop Server or Restart Server).
fn quit_requested(transport: &Transport, pid: u32) -> bool {
    match transport {
        Transport::Local { home, .. } => silo_proto::paths::quit_marked(home, pid),
        Transport::Iroh { .. } | Transport::Shared { .. } => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_brought_up_says_whether_it_starts_or_updates() {
        use service::Server;
        assert_eq!(Busy::of(Server::Other, &[Action::Takeover, Action::Kickstart]), Some(Busy::Updating));
        assert_eq!(Busy::of(Server::Absent, &[Action::Kickstart]), Some(Busy::Starting));
        assert_eq!(Busy::of(Server::Current, &[]), None, "nothing to do, nothing to say");
        assert_eq!(Busy::Updating.text(None), "Updating Silo…");
        assert_eq!(Busy::Updating.text(Some("studio")), "Updating Silo on studio…");
    }

    #[test]
    fn a_view_id_is_made_once_and_kept() {
        let home = std::env::temp_dir().join(format!("silo-view-id-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let id = view_id(&home);
        assert!(valid_view_id(&id), "{id}");
        assert_eq!(view_id(&home), id, "the same on the next launch");
        // A damaged file is replaced, never sent.
        std::fs::write(home.join("view-id"), "not an id!\n").unwrap();
        let fresh = view_id(&home);
        assert!(valid_view_id(&fresh) && fresh != id);
        assert_eq!(view_id(&home), fresh);
        let _ = std::fs::remove_dir_all(&home);
    }

    fn local(name: &str) -> (PathBuf, Transport) {
        let home = std::env::temp_dir().join(format!("silo-quit-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        (home.clone(), crate::hosts::tests::local_transport(&home))
    }

    #[derive(Default)]
    struct Fake {
        calls: std::cell::RefCell<Vec<String>>,
        print: Option<&'static str>,
    }

    impl service::Runner for Fake {
        fn run(&self, program: &str, args: &[&str]) -> anyhow::Result<service::Output> {
            // This channel's job written as the release build's, so one table covers both.
            let call = std::iter::once(program).chain(args.iter().copied()).collect::<Vec<_>>().join(" ");
            self.calls.borrow_mut().push(call.replace(service::LABEL, "dev.silo.server"));
            let print = program == "launchctl" && args.first() == Some(&"print");
            Ok(service::Output { success: !print || self.print.is_some(), stdout: self.print.unwrap_or_default().to_owned(), stderr: String::new() })
        }
    }

    #[test]
    fn launchd_for_a_release_bundle_where_users_run_apps() {
        let app = Path::new("/Applications/Silo.app/Contents/MacOS/Silo");
        let server = Path::new("/Applications/Silo.app/Contents/Helpers/Silo Server.app/Contents/MacOS/silo");
        let home = Path::new("/Users/bat");
        let base = Origin { silo_home: None, release: true, app_exe: app, server_exe: server, bundle_id: Some(BUNDLE_ID), user_home: home };
        assert_eq!(launch(&base), Launch::Launchd);
        assert_eq!(launch(&Origin { silo_home: Some(OsStr::new("")), ..base }), Launch::Launchd);
        let at = |dir: &str| {
            (format!("{dir}/Silo.app/Contents/MacOS/Silo"), format!("{dir}/Silo.app/Contents/Helpers/Silo Server.app/Contents/MacOS/silo"))
        };
        for dir in ["/Users/bat/Applications", "/Volumes/Silo", "/private/var/folders/x/T/AppTranslocation/1234/d"] {
            let (exe, server) = at(dir);
            assert_eq!(launch(&Origin { app_exe: Path::new(&exe), server_exe: Path::new(&server), ..base }), Launch::Launchd, "{dir}");
        }
        // A cargo target dir, Downloads, a subfolder: a plain server.
        for dir in ["/Users/bat/dev/term/target", "/Users/bat/Downloads", "/Applications/Utilities"] {
            let (exe, server) = at(dir);
            assert_eq!(launch(&Origin { app_exe: Path::new(&exe), server_exe: Path::new(&server), ..base }), Launch::Plain, "{dir}");
        }
        // Dev homes, debug builds, other bundles or servers: a plain server.
        assert_eq!(launch(&Origin { silo_home: Some(OsStr::new("/tmp/silo-ui")), ..base }), Launch::Plain);
        assert_eq!(launch(&Origin { release: false, ..base }), Launch::Plain);
        assert_eq!(launch(&Origin { bundle_id: Some("xyz.nitish.silo.dev"), ..base }), Launch::Plain);
        assert_eq!(launch(&Origin { bundle_id: None, ..base }), Launch::Plain);
        assert_eq!(launch(&Origin { server_exe: Path::new("/usr/local/bin/silo"), ..base }), Launch::Plain);
        assert_eq!(
            launch(&Origin { server_exe: Path::new("/Volumes/Silo/Silo.app/Contents/Helpers/Silo Server.app/Contents/MacOS/silo"), ..base }),
            Launch::Plain
        );
        // A dev helper.
        let dev_helper = "/Applications/Silo.app/Contents/Helpers/SiloDev Server.app/Contents/MacOS/silo";
        assert_eq!(launch(&Origin { server_exe: Path::new(dev_helper), ..base }), Launch::Plain);
        let dev = Path::new("/w/target/debug/SiloDev.app/Contents/MacOS/SiloDev");
        assert_eq!(launch(&Origin { app_exe: dev, ..base }), Launch::Plain);
        assert_eq!(launch(&Origin { app_exe: Path::new("/w/target/release/silo-app"), ..base }), Launch::Plain);
    }

    #[test]
    fn updates_only_an_installed_release_bundle() {
        let app = Path::new("/Applications/Silo.app/Contents/MacOS/Silo");
        let server = Path::new("/Applications/Silo.app/Contents/Helpers/Silo Server.app/Contents/MacOS/silo");
        let home = Path::new("/Users/bat");
        let base = Origin { silo_home: None, release: true, app_exe: app, server_exe: server, bundle_id: Some(BUNDLE_ID), user_home: home };
        assert_eq!(updatable(&base, false), Some(Path::new("/Applications/Silo.app")));
        let at = |dir: &str| {
            (format!("{dir}/Silo.app/Contents/MacOS/Silo"), format!("{dir}/Silo.app/Contents/Helpers/Silo Server.app/Contents/MacOS/silo"))
        };
        let (exe, srv) = at("/Users/bat/Applications");
        assert_eq!(
            updatable(&Origin { app_exe: Path::new(&exe), server_exe: Path::new(&srv), ..base }, false),
            Some(Path::new("/Users/bat/Applications/Silo.app"))
        );
        // A disk image or a translocated copy cannot be replaced, even by the test feed.
        for dir in ["/Volumes/Silo", "/private/var/folders/x/T/AppTranslocation/1234/d"] {
            let (exe, srv) = at(dir);
            let o = Origin { app_exe: Path::new(&exe), server_exe: Path::new(&srv), ..base };
            assert_eq!((updatable(&o, false), updatable(&o, true)), (None, None), "{dir}");
        }
        // Elsewhere or another state directory: only with the test feed.
        let (exe, srv) = at("/tmp/silo-update-test");
        let elsewhere = Origin { app_exe: Path::new(&exe), server_exe: Path::new(&srv), silo_home: Some(OsStr::new("/tmp/silo-ui")), ..base };
        assert_eq!(updatable(&elsewhere, false), None);
        assert_eq!(updatable(&elsewhere, true), Some(Path::new("/tmp/silo-update-test/Silo.app")));
        assert_eq!(updatable(&Origin { silo_home: Some(OsStr::new("/tmp/silo-ui")), ..base }, false), None);
        // Never a debug build or a dev bundle.
        assert_eq!(updatable(&Origin { release: false, ..base }, true), None);
        assert_eq!(updatable(&Origin { bundle_id: Some("xyz.nitish.silo.dev"), ..base }, true), None);
        let dev = Path::new("/w/target/debug/SiloDev.app/Contents/MacOS/SiloDev");
        assert_eq!(updatable(&Origin { app_exe: dev, ..base }, true), None);
    }

    fn plan(manager: Manager, home: &Path, runner: &Fake, server: service::Server) -> Vec<service::Action> {
        let svc = Service::new(
            manager,
            "/Applications/Silo.app/Contents/Helpers/Silo Server.app/Contents/MacOS/silo".into(),
            home.join("state"),
            home.to_owned(),
            501,
            "bat".into(),
        );
        service::plan_up(&svc.unwrap().probe(runner, server).unwrap())
    }

    #[test]
    fn launchd_job_runs_the_runtime_copy() {
        let base = std::env::temp_dir().join(format!("silo-managed-exe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (home, app) = (base.join("home"), base.join("Silo.app"));
        let server = runtime::helper_exe(&app, silo_proto::Channel::Release);
        std::fs::create_dir_all(server.parent().unwrap()).unwrap();
        std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        std::fs::write(&server, "silo").unwrap();
        let menubar = runtime::menubar_in(&runtime::helper_app(&app, silo_proto::Channel::Release), silo_proto::Channel::Release);
        std::fs::create_dir_all(menubar.parent().unwrap()).unwrap();
        std::fs::write(&menubar, "silo-menubar").unwrap();
        let exe = managed_exe(&home, &server).unwrap();
        assert_eq!(exe, home.join("runtime/Silo Server.app/Contents/MacOS/silo"), "one fixed path for every build");
        assert_eq!(exe, runtime::server_exe(&home));
        assert_eq!(std::fs::read_to_string(runtime::menubar_in(&runtime::server_app(&home), silo_proto::Channel::Release)).unwrap(), "silo-menubar");
        let svc = Service::new(Manager::Launchd, exe.clone(), home.clone(), base.clone(), 501, "bat".into()).unwrap();
        let plist = svc.unit_text().unwrap();
        assert!(plist.contains(&format!("<string>{}</string>\n\t\t<string>server</string>", exe.display())));
        assert!(!plist.contains("Silo.app"));
        // The bundle's helper is found next to the app's executable.
        let app_exe = app.join("Contents/MacOS/Silo");
        let channel_helper = runtime::helper_exe(&app, silo_proto::CHANNEL);
        std::fs::create_dir_all(channel_helper.parent().unwrap()).unwrap();
        std::fs::write(&channel_helper, "silo").unwrap();
        assert_eq!(helper_of(&app_exe), Some(channel_helper));
        assert_eq!(helper_of(&base.join("target/debug/silo-app")), None);
        // So is its menu-bar agent, inside the server bundle (never a stray
        // `Contents/MacOS/silo-menubar`).
        std::fs::write(app.join("Contents/MacOS/silo-menubar"), "old layout").unwrap();
        assert_eq!(menubar_of(&app_exe), None);
        let channel_menubar = runtime::menubar_in(&runtime::helper_app(&app, silo_proto::CHANNEL), silo_proto::CHANNEL);
        std::fs::create_dir_all(channel_menubar.parent().unwrap()).unwrap();
        std::fs::write(&channel_menubar, "silo-menubar").unwrap();
        assert_eq!(menubar_of(&app_exe), Some(channel_menubar));
        // Unbundled (cargo target dir): the agent beside the app.
        let debug = base.join("target/debug");
        std::fs::create_dir_all(&debug).unwrap();
        assert_eq!(menubar_of(&debug.join("silo-app")), None);
        std::fs::write(debug.join("silo-menubar"), "silo-menubar").unwrap();
        assert_eq!(menubar_of(&debug.join("silo-app")), Some(debug.join("silo-menubar")));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn revives_only_a_stopped_loaded_job() {
        let home = Path::new("/nonexistent/silo-revive");
        let svc = Service::new(
            Manager::Launchd,
            "/Applications/Silo.app/Contents/Helpers/Silo Server.app/Contents/MacOS/silo".into(),
            home.join("s"),
            home.into(),
            501,
            "bat".into(),
        );
        let svc = svc.unwrap();
        // KeepAlive is restarting it: leave it alone.
        let running = Fake { print: Some("\tstate = running\n"), ..Fake::default() };
        assert_eq!(revive_with(&svc, &running).unwrap(), None);
        assert_eq!(*running.calls.borrow(), ["launchctl print gui/501/dev.silo.server"]);
        // `silo down` / Stop: not loaded, stays down.
        let unloaded = Fake::default();
        assert_eq!(revive_with(&svc, &unloaded).unwrap(), None);
        assert_eq!(unloaded.calls.borrow().len(), 1);
        // Loaded but not running: start it, without killing anything.
        let stopped = Fake { print: Some("\tstate = not running\n"), ..Fake::default() };
        assert_eq!(revive_with(&svc, &stopped).unwrap(), Some(Action::Start));
        assert_eq!(*stopped.calls.borrow(), ["launchctl print gui/501/dev.silo.server", "launchctl kickstart gui/501/dev.silo.server"]);
    }

    #[test]
    fn launch_plans() {
        use service::{Action::*, Server};
        let home = std::env::temp_dir().join(format!("silo-launch-plan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        // A custom SILO_HOME never asks launchd.
        let fake = Fake::default();
        assert_eq!(plan(Manager::None, &home, &fake, Server::Absent), [Spawn]);
        assert_eq!(plan(Manager::None, &home, &fake, Server::Other), [Takeover]);
        assert_eq!(plan(Manager::None, &home, &fake, Server::Current), []);
        assert!(fake.calls.borrow().is_empty());
        // Default home: install the job, adopt or take over through it.
        let fake = Fake::default();
        assert_eq!(plan(Manager::Launchd, &home, &fake, Server::Absent), [WriteUnit, Enable, Bootstrap]);
        assert_eq!(plan(Manager::Launchd, &home, &fake, Server::Idle), [WriteUnit, Enable, Bootstrap]);
        assert_eq!(plan(Manager::Launchd, &home, &fake, Server::Other), [Takeover, WriteUnit, Enable, Bootstrap]);
        assert_eq!(fake.calls.borrow()[0], "launchctl print gui/501/dev.silo.server");
        let running = Fake { print: Some("\tstate = running\n"), ..Fake::default() };
        assert_eq!(plan(Manager::Launchd, &home, &running, Server::Other), [Takeover, WriteUnit, Bootout, Enable, Bootstrap]);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn crash_or_restart_reconnects() {
        let (home, transport) = local("crash");
        assert!(!quit_requested(&transport, 42));
        // A marker for an older server (e.g. before a restart) is ignored.
        silo_proto::paths::mark_quit(&home, 7).unwrap();
        assert!(!quit_requested(&transport, 42));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn quit_silo_quits() {
        let (home, transport) = local("quit");
        silo_proto::paths::mark_quit(&home, 42).unwrap();
        assert!(quit_requested(&transport, 42));
        // Connecting to another server clears the stale marker.
        silo_proto::paths::clear_quit(&home, Some(43));
        assert!(!quit_requested(&transport, 42));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn remote_never_quits() {
        let home = crate::hosts::tests::temp("never-quits");
        let addr = crate::hosts::tests::addr(&home.join("key"));
        silo_proto::paths::mark_quit(&home, 42).unwrap();
        assert!(!quit_requested(&Transport::Iroh { home: home.clone(), addr }, 42));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn backoff_schedule() {
        let ms = |attempt, remote, jitter| backoff(attempt, remote, jitter).as_millis();
        assert_eq!([0, 1, 2, 3, 5].map(|a| ms(a, false, 1.0)), [100, 200, 400, 800, 3000]);
        assert_eq!([0, 1, 5, 6, 40].map(|a| ms(a, true, 1.0)), [250, 500, 8000, 15000, 15000]);
        // Jitter scales to 50–100 % and never goes past the cap.
        assert_eq!(ms(0, true, 0.0), 125);
        assert_eq!(ms(u32::MAX, true, 0.0), 7500);
        assert_eq!(ms(3, true, 7.0), 2000);
    }

    #[tokio::test]
    async fn ensure_retries_failures_and_other_builds() {
        assert_eq!([0, 1, 2, 6, 40].map(|a| ensure_retry(a).as_secs()), [5, 10, 20, 300, 300]);
        let mut ensure = Ensure::now();
        assert!(ensure.is_due());
        let start = tokio::time::Instant::now();
        ensure.done(false);
        ensure.done(false);
        assert!(!ensure.is_due());
        assert!(ensure.due.unwrap() >= start + Duration::from_secs(10), "backs off");
        ensure.done(true);
        assert!(ensure.due.is_none() && ensure.attempt == 0);
        // Connected to another (compatible) build: due again later.
        ensure.connected("another");
        assert!(!ensure.is_due() && ensure.due.is_some());
        ensure.connected(silo_proto::BUILD);
        assert!(ensure.due.is_none());
    }

    #[test]
    fn errors_map_to_failures() {
        let message = String::from("why");
        assert_eq!(classify(&silo_client::Upgrading { message: message.clone() }.into()), Failure::Upgrading);
        assert_eq!(classify(&silo_client::Unauthorized { message: message.clone() }.into()), Failure::NotPaired);
        assert_eq!(classify(&silo_client::IncompatibleProtocol { message }.into()), Failure::Incompatible);
        assert_eq!(classify(&anyhow::anyhow!("dial server")), Failure::Unreachable);
        // Context added on the way up keeps the type.
        let wrapped = anyhow::Error::from(silo_client::Unauthorized { message: "x".into() }).context("hello");
        assert_eq!(classify(&wrapped), Failure::NotPaired);
    }
}
