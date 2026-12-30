#[path = "api_tests.rs"]
mod api_tests;
#[path = "limits_tests.rs"]
mod limits_tests;
#[path = "mcp_tests.rs"]
mod mcp_tests;
#[path = "studio_tests.rs"]
mod studio_tests;
#[path = "view_tests.rs"]
mod view_tests;

use super::*;
use futures::StreamExt;
use otto_client::{ApplyResult, Connection, SessionCreateOptions, SessionFollower, SessionMirror};
use otto_core::RuntimeConfig;
use otto_llm::{CallCx, CallKind, Caps, EventStream, FinishReason, Item, LlmError, Model, Part, StreamEvent};
use otto_proto::*;
use serde_json::json;
use std::{collections::VecDeque, sync::Mutex as StdMutex};

struct ScriptedModel {
    info: ModelInfo,
    scripts: StdMutex<VecDeque<Vec<StreamEvent>>>,
}
#[async_trait::async_trait]
impl Model for ScriptedModel {
    fn info(&self) -> &ModelInfo {
        &self.info
    }
    async fn stream(&self, _: otto_llm::Request, _: CallCx) -> Result<EventStream, LlmError> {
        let script = self.scripts.lock().unwrap().pop_front();
        Ok(match script {
            Some(events) => Box::pin(futures::stream::iter(events).then(|event| async {
                let delay = if matches!(event, StreamEvent::PartDone { part: Part::Text { .. } }) { 100 } else { 5 };
                tokio::time::sleep(Duration::from_millis(delay)).await;
                Ok(event)
            })),
            None => Box::pin(futures::stream::pending()),
        })
    }
}
struct Resolver(Arc<ScriptedModel>);
impl ModelResolver for Resolver {
    fn resolve(&self, _: &str, _: &str) -> otto_core::Result<Arc<dyn Model>> {
        Ok(self.0.clone())
    }
    fn default_model(&self) -> Option<(String, String)> {
        Some(("test".into(), "test".into()))
    }
    fn list(&self) -> Vec<ModelInfo> {
        vec![self.0.info.clone()]
    }
}
struct NoAuth;
impl AuthService for NoAuth {
    fn status(&self) -> AuthFuture<'_, Vec<AuthStatus>> {
        Box::pin(async { Ok(vec![]) })
    }
    fn login(&self, provider: String, mode: AuthMode, _: Option<String>, device: bool, _: Option<String>, _: bool) -> AuthFuture<'_, LoginResult> {
        Box::pin(async move {
            if provider == "openai" && mode == AuthMode::Subscription && !device {
                return Ok(LoginResult::Pending {
                    url: "https://example.test/authorize".into(),
                    login_id: "browser".into(),
                    user_code: None,
                    verification_uri: None,
                    interval_secs: None,
                    needs_code: false,
                    callback: Some(LoginCallback { port: 1455, path: "/auth/callback".into() }),
                    accepts_code: true,
                });
            }
            if !device {
                return Err(RpcError::auth_required("test"));
            }
            Ok(LoginResult::Pending {
                url: "https://example.test/device".into(),
                login_id: "login".into(),
                user_code: Some("ABCD".into()),
                verification_uri: Some("https://example.test/device".into()),
                interval_secs: Some(5),
                needs_code: false,
                callback: None,
                accepts_code: false,
            })
        })
    }
    fn login_complete(&self, _: String, _: Option<String>) -> AuthFuture<'_, AuthStatus> {
        Box::pin(async { Err(RpcError::auth_required("test")) })
    }
    fn login_cancel(&self, _: String) -> AuthFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn logout(&self, _: String) -> AuthFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn list_models(&self, _: Option<String>) -> AuthFuture<'_, Vec<ModelInfo>> {
        Box::pin(async { Ok(vec![]) })
    }
}
struct Fixture {
    dir: tempfile::TempDir,
    runtime: Arc<otto_core::Runtime>,
    models: Arc<dyn ModelResolver>,
}
async fn runtime(dir: &tempfile::TempDir, models: &Arc<dyn ModelResolver>) -> Arc<otto_core::Runtime> {
    Arc::new(
        otto_core::Runtime::new(RuntimeConfig {
            store: Arc::new(StdMutex::new(otto_store::Store::open_in_memory().unwrap())),
            models: models.clone(),
            state_dir: dir.path().to_owned(),
            user_config_dir: dir.path().to_owned(),
        })
        .await
        .unwrap(),
    )
}
impl Fixture {
    async fn new(scripts: Vec<Vec<StreamEvent>>) -> Self {
        let dir = tempfile::Builder::new().prefix("otto-server-").tempdir_in("/tmp").unwrap();
        let model = Arc::new(ScriptedModel {
            info: ModelInfo {
                id: "test".into(),
                provider: "test".into(),
                name: "test".into(),
                caps: Caps::default(),
                pricing: None,
                list_pricing: None,
            },
            scripts: StdMutex::new(scripts.into()),
        });
        let models: Arc<dyn ModelResolver> = Arc::new(Resolver(model));
        let runtime = runtime(&dir, &models).await;
        Self { dir, runtime, models }
    }
    /// A shut-down runtime stays closed; a restarted server needs a new one.
    async fn reopen(&mut self) {
        self.runtime = runtime(&self.dir, &self.models).await;
    }
    fn config(&self) -> ServerConfig {
        ServerConfig { home: self.dir.path().into(), idle_exit: None, build: "test-build".into() }
    }
    fn services(&self) -> Services {
        Services {
            runtime: self.runtime.clone(),
            models: self.models.clone(),
            auth: Arc::new(NoAuth),
            mcp: otto_mcp::Mcp::new(self.dir.path().join("mcp-user"), self.dir.path().join("mcp-tokens")),
            media: otto_media::Media::with(
                otto_llm::auth::CredentialStore::open(self.dir.path().join("auth")).unwrap(),
                self.dir.path().into(),
                otto_media::providers::all(),
                Arc::new(|_: &str| None),
            ),
        }
    }
    /// Started and ready.
    async fn start(&self) -> ServerHandle {
        let server = Server::start(self.config()).await.unwrap();
        server.ready(self.services()).await.unwrap();
        server
    }
    async fn connect(&self) -> Connection {
        Connection::connect(self.dir.path()).await.unwrap()
    }
    async fn session(&self, client: &Connection) -> SessionInfo {
        client
            .session_create(SessionCreateOptions { project_root: Some(self.dir.path().to_string_lossy().into_owned()), ..Default::default() })
            .await
            .unwrap()
    }
}
fn text(value: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta { text: value.into() },
        StreamEvent::PartDone { part: Part::text(value) },
        StreamEvent::Finish { reason: FinishReason::Stop, response_id: None },
    ]
}
fn call(name: &str, input: serde_json::Value) -> Vec<StreamEvent> {
    vec![StreamEvent::PartDone { part: Part::ToolCall { call_id: "call1".into(), name: name.into(), input, kind: CallKind::Function, opaque: None } }]
}
async fn prompt(client: &Connection, id: &str) {
    client.prompt(id, vec![InputPart::Text { text: "hello".into() }], Delivery::Queue).await.unwrap();
}
async fn finished(follower: &SessionFollower) -> SessionMirror {
    let mut changes = follower.changes();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let state = changes.borrow_and_update().clone();
            assert!(state.error.is_none(), "{:?}", state.error);
            if state.mirror.turn.is_some_and(|(_, status)| status == TurnStatus::Done) {
                return state.mirror;
            }
            changes.changed().await.unwrap();
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn hello_api_validation_lock_and_shutdown() {
    let f = Fixture::new(vec![]).await;
    let server = f.start().await;
    assert!(matches!(Server::start(f.config()).await, Err(Error::AlreadyRunning)));
    let client = f.connect().await;
    assert_eq!(client.hello().protocol, PROTOCOL);
    assert_eq!(client.hello().server_id, server.info.server_id);
    assert_eq!(std::fs::metadata(f.dir.path()).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(std::fs::metadata(paths::socket(f.dir.path())).unwrap().permissions().mode() & 0o777, 0o600);
    for (method, _) in METHODS {
        let result = client.call(Method::ApiDescribe { method: (*method).into() }).await.unwrap();
        assert_eq!(result["example"]["method"], *method);
        assert!(result["result_schema"].is_object());
    }
    let mut hello = ClientHello::ours("bad", ClientRole::Owner);
    hello.protocol += 1;
    let stream = tokio::net::UnixStream::connect(paths::socket(f.dir.path())).await.unwrap();
    assert!(matches!(Connection::connect_stream_with_hello(stream, hello).await, Err(otto_client::ClientError::Incompatible { .. })));
    let error = client.session_create(SessionCreateOptions::default()).await.unwrap_err();
    assert!(matches!(error, otto_client::ClientError::Rpc(RpcError { code, .. }) if code == RpcError::BAD_REQUEST));
    client.call(Method::ConfigSet { key: "model".into(), value: json!("test") }).await.unwrap();
    assert_eq!(client.call(Method::ConfigGet { key: Some("model".into()) }).await.unwrap()["value"], "test");
    // Nothing ran yet: an empty summary, unknown API cost; the typed call too.
    let summary = client.usage_summary(0, Some(-480)).await.unwrap();
    assert_eq!((summary.sessions, summary.totals.api_cost_usd, summary.days.len()), (0, None, 0));
    assert!(client.call(Method::UsageSummary { since_ms: 0, utc_offset_minutes: None }).await.unwrap()["totals"].is_object());
    client.call(Method::ServerShutdown {}).await.unwrap();
    server.serve_forever().await.unwrap();
    assert!(!paths::socket(f.dir.path()).exists());
    assert!(!paths::runtime(f.dir.path()).exists());
}

#[tokio::test]
async fn a_starting_server_answers_and_reports_its_start_until_ready() {
    let f = Fixture::new(vec![]).await;
    let server = Server::start(f.config()).await.unwrap();
    // The lease and socket come first: a second start fails before opening anything.
    assert!(matches!(Server::start(f.config()).await, Err(Error::AlreadyRunning)));
    let client = f.connect().await;
    let opening = Starting { phase: StartPhase::Opening, step: 0, steps: 0 };
    assert_eq!(client.hello().starting, Some(opening.clone()));
    assert!(client.call(Method::Ping {}).await.is_ok());
    assert_eq!(client.call_typed::<ServerInfo>(Method::ServerInfo {}).await.unwrap().starting, Some(opening));
    assert!(client.call(Method::ApiList {}).await.is_ok());
    for method in [Method::SessionList { project_id: None, include_archived: false }, Method::ServerShutdown {}, Method::AuthStatus {}] {
        let error = client.call(method).await.unwrap_err();
        assert!(matches!(&error, otto_client::ClientError::Rpc(RpcError { code, .. }) if code == RpcError::STARTING), "{error}");
    }
    let migrating = Starting { phase: StartPhase::Migrating, step: 2, steps: 6 };
    server.starting(migrating.clone());
    let mut starting = client.starting();
    tokio::time::timeout(Duration::from_secs(5), starting.wait_for(|s| s.as_ref() == Some(&migrating))).await.unwrap().unwrap();
    let error = client.call(Method::ProjectList {}).await.unwrap_err();
    assert!(matches!(&error, otto_client::ClientError::Rpc(e) if e.data == Some(json!(migrating))), "the error says how far: {error}");
    let mut seen = Vec::new();
    {
        let waiting = client.ready(|s| seen.push(s.phase));
        tokio::pin!(waiting);
        assert!(tokio::time::timeout(Duration::from_millis(100), &mut waiting).await.is_err(), "not ready yet");
        server.ready(f.services()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), waiting).await.unwrap().unwrap();
    }
    assert_eq!(seen, [StartPhase::Migrating]);
    // The same connection serves everything now; a new one starts ready.
    f.session(&client).await;
    assert_eq!(f.connect().await.hello().starting, None);
    assert!(server.ready(f.services()).await.is_err(), "once");
    client.call(Method::ServerShutdown {}).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), server.serve_forever()).await.unwrap().unwrap();
}

#[tokio::test]
async fn config_effort_round_trips_and_reaches_new_sessions() {
    let f = Fixture::new(vec![]).await;
    let server = f.start().await;
    let client = f.connect().await;
    client.call(Method::ConfigSet { key: "effort".into(), value: json!("high") }).await.unwrap();
    assert_eq!(client.call(Method::ConfigGet { key: Some("effort".into()) }).await.unwrap()["value"], "high");
    assert_eq!(f.session(&client).await.effort, Some(Effort::High));
    let error = client.call(Method::ConfigSet { key: "effort".into(), value: json!("loud") }).await.unwrap_err();
    assert!(matches!(error, otto_client::ClientError::Rpc(RpcError { code, .. }) if code == RpcError::BAD_REQUEST));
    assert_eq!(client.call(Method::ConfigGet { key: Some("effort".into()) }).await.unwrap()["value"], "high");
    client.call(Method::ConfigSet { key: "effort".into(), value: serde_json::Value::Null }).await.unwrap();
    assert_eq!(client.call(Method::ConfigGet { key: Some("effort".into()) }).await.unwrap()["value"], serde_json::Value::Null);
    assert_eq!(f.session(&client).await.effort, None);
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn hello_carries_home() {
    let f = Fixture::new(vec![]).await;
    let server = f.start().await;
    let client = f.connect().await;
    assert_eq!(client.hello().home, std::env::var("HOME").unwrap());
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn pending_login_reports_its_callback() {
    let f = Fixture::new(vec![]).await;
    let server = f.start().await;
    let client = f.connect().await;
    let login = |device| Method::AuthLogin {
        provider: "openai".into(),
        mode: AuthMode::Subscription,
        api_key: None,
        device,
        base_url: None,
        paste: false,
        client: None,
    };
    let browser: LoginResult = client.call_typed(login(false)).await.unwrap();
    assert!(matches!(browser, LoginResult::Pending { callback: Some(LoginCallback { port: 1455, ref path }), .. } if path == "/auth/callback"));
    let device = client.call(login(true)).await.unwrap();
    assert!(device.get("callback").is_none(), "{device}");
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn project_open_resolves_cwd_to_git_root() {
    let f = Fixture::new(vec![]).await;
    let repo = f.dir.path().join("repo");
    std::fs::create_dir_all(repo.join("src/deep")).unwrap();
    assert!(std::process::Command::new("git").arg("-C").arg(&repo).args(["init", "-q"]).status().unwrap().success());
    let plain = f.dir.path().join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    let server = f.start().await;
    let client = f.connect().await;
    let open =
        |root: &str, cwd: Option<&std::path::Path>| Method::ProjectOpen { root: root.into(), cwd: cwd.map(|c| c.to_string_lossy().into_owned()) };
    let canonical = |p: &std::path::Path| std::fs::canonicalize(p).unwrap().to_string_lossy().into_owned();
    let project: ProjectInfo = client.call_typed(open("", Some(&repo.join("src/deep")))).await.unwrap();
    assert_eq!(project.root, canonical(&repo));
    let project: ProjectInfo = client.call_typed(open("", Some(&plain))).await.unwrap();
    assert_eq!(project.root, canonical(&plain));
    // A given root wins over cwd.
    let project: ProjectInfo = client.call_typed(open(&plain.to_string_lossy(), Some(&repo))).await.unwrap();
    assert_eq!(project.root, canonical(&plain));
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn empty_project_open_is_home() {
    let f = Fixture::new(vec![]).await;
    let server = f.start().await;
    let client = f.connect().await;
    let project: ProjectInfo = client.call_typed(serde_json::from_value(json!({"method":"project.open","params":{}})).unwrap()).await.unwrap();
    let home = std::fs::canonicalize(std::env::var("HOME").unwrap()).unwrap();
    assert_eq!(project.root, home.to_string_lossy());
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn two_clients_follow_tool_round_trip_identically() {
    let f = Fixture::new(vec![call("read", json!({"path":"hello.txt"})), text("answer")]).await;
    std::fs::write(f.dir.path().join("hello.txt"), "world").unwrap();
    let server = f.start().await;
    let a = f.connect().await;
    let b = f.connect().await;
    let session = f.session(&a).await;
    let fa = SessionFollower::new(a.clone(), &session.id).await.unwrap();
    let fb = SessionFollower::new(b, &session.id).await.unwrap();
    let mut live_events = a.events();
    prompt(&a, &session.id).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let ServerMessage::Live { event, .. } = live_events.recv().await.unwrap().unwrap()
                && matches!(*event, Event::TextDelta { .. })
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    for follower in [&fa, &fb] {
        let mut changes = follower.changes();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let state = changes.borrow_and_update().clone();
                if state.mirror.items.last().is_some_and(|item| item.text() == "answer") {
                    assert!(!state.mirror.turn.is_some_and(|(_, status)| status == TurnStatus::Done));
                    break;
                }
                changes.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
    }
    let ma = finished(&fa).await;
    let mb = finished(&fb).await;
    assert_eq!(ma.last_seq, mb.last_seq);
    assert_eq!(json!(ma.items), json!(mb.items));
    assert_eq!(json!(ma.info), json!(mb.info));
    assert_eq!(ma.items.last().map(Item::text).as_deref(), Some("answer"));
    assert!(ma.items.iter().any(|i| i.parts.iter().any(|p| matches!(p, Part::ToolResult { is_error: false, .. }))));
    let (events, _) = f.runtime.subscribe(&session.id, 0).await.unwrap();
    assert!(events.iter().enumerate().all(|(i, e)| e.0 == i as i64 + 1));
    assert_eq!(ma.last_seq, events.last().unwrap().0);
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn reconnect_mid_turn_replays_exact_contiguous_tail() {
    let f = Fixture::new(vec![text("resumed")]).await;
    let server = f.start().await;
    let client = f.connect().await;
    let session = f.session(&client).await;
    let mut mirror = SessionMirror::new(client.session_view(&session.id).await.unwrap());
    let mut events = client.events();
    client.session_subscribe(&session.id, Some(mirror.last_seq)).await.unwrap();
    prompt(&client, &session.id).await;
    loop {
        if let ServerMessage::Event { seq, session_id: Some(id), event } = events.recv().await.unwrap().unwrap()
            && id == session.id
        {
            assert_eq!(mirror.apply(seq, &event), ApplyResult::Applied);
            if matches!(*event, Event::TurnStarted { .. }) {
                break;
            }
        }
    }
    let after = mirror.last_seq;
    client.close();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let resumed = f.connect().await;
    let mut events = resumed.events();
    resumed.session_subscribe(&session.id, Some(after)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let ServerMessage::Event { seq, session_id: Some(id), event } = events.recv().await.unwrap().unwrap()
                && id == session.id
            {
                assert_eq!(mirror.apply(seq, &event), ApplyResult::Applied);
                if matches!(*event, Event::TurnFinished { .. }) {
                    break;
                }
            }
        }
    })
    .await
    .unwrap();
    let view = resumed.session_view(&session.id).await.unwrap();
    assert_eq!(mirror.last_seq, view.seq);
    assert_eq!(json!(mirror.items), json!(view.items));
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn approval_answer_over_socket() {
    let f = Fixture::new(vec![call("shell", json!({"command":"printf approved"})), text("done")]).await;
    let server = f.start().await;
    let client = f.connect().await;
    client.call(Method::ConfigSet { key: "approval_mode".into(), value: json!("ask_on_effects") }).await.unwrap();
    let session = f.session(&client).await;
    let follower = SessionFollower::new(client.clone(), &session.id).await.unwrap();
    let mut events = client.events();
    prompt(&client, &session.id).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let ServerMessage::Event { event, .. } = events.recv().await.unwrap().unwrap()
                && let Event::ApprovalRequested { approval_id, .. } = *event
            {
                client.approval_answer(&session.id, &approval_id, ApprovalDecision::Allow, Some("wire approval note".into())).await.unwrap();
                break;
            }
        }
    })
    .await
    .unwrap();
    let mirror = finished(&follower).await;
    assert!(mirror.pending_approvals.is_empty());
    assert!(
        mirror.items.iter().any(|item| item.parts.iter().any(|part| matches!(part, Part::System { text } if text.contains("wire approval note"))))
    );
    assert!(mirror.items.iter().any(|i| i.parts.iter().any(|p| matches!(p, Part::ToolResult { is_error: false, .. }))));
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn idle_exit_waits_for_clients_and_busy_turns() {
    let f = Fixture::new(vec![]).await;
    let mut config = f.config();
    config.idle_exit = Some(Duration::from_millis(150));
    let server = Server::start(config).await.unwrap();
    server.ready(f.services()).await.unwrap();
    let client = f.connect().await;
    let session = f.session(&client).await;
    prompt(&client, &session.id).await;
    client.close();
    drop(client);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(paths::socket(f.dir.path()).exists());
    f.runtime.cancel(&session.id).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), server.serve_forever()).await.unwrap().unwrap();
    assert!(!paths::socket(f.dir.path()).exists());
}

#[test]
fn uid_predicate_and_logging() {
    assert!(same_uid(42, 42));
    assert!(!same_uid(42, 43));
    let dir = tempfile::tempdir().unwrap();
    let file = init_logging(dir.path()).unwrap();
    assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
}

#[tokio::test]
async fn bounded_queue_overflow_is_client_local() {
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    let (close, closed) = watch::channel(false);
    let slow = crate::connection::Sink::test_sink(tx, close);
    let (tx, _rx2) = tokio::sync::mpsc::channel(1);
    let (close, healthy_closed) = watch::channel(false);
    let healthy = crate::connection::Sink::test_sink(tx, close);
    let event = Event::SessionsChanged {};
    assert!(slow.event(None, 1, event.clone()));
    assert!(!slow.event(None, 2, event.clone()));
    assert!(*closed.borrow());
    assert!(healthy.event(None, 1, event));
    assert!(!*healthy_closed.borrow());
}

#[tokio::test]
async fn nonreading_socket_is_closed_without_harming_other_clients() {
    let f = Fixture::new(vec![]).await;
    let server = f.start().await;
    let healthy = f.connect().await;
    healthy.call(Method::ConfigSet { key: "large".into(), value: json!("x".repeat(65536)) }).await.unwrap();
    let mut slow = tokio::net::UnixStream::connect(paths::socket(f.dir.path())).await.unwrap();
    write_frame(&mut slow, &Frame::json(kind::HELLO, &ClientHello::ours("slow", ClientRole::Owner)).unwrap()).await.unwrap();
    assert_eq!(read_frame(&mut slow).await.unwrap().unwrap().kind, kind::HELLO);
    tokio::time::timeout(Duration::from_secs(5), async {
        for id in 1..1000 {
            let request = Request { id, method: Method::ConfigGet { key: Some("large".into()) } };
            if write_frame(&mut slow, &Frame::json(kind::CONTROL, &request).unwrap()).await.is_err() {
                break;
            }
        }
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    healthy.call(Method::Ping {}).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async { while let Ok(Some(_)) = read_frame(&mut slow).await {} }).await.unwrap();
    healthy.call(Method::Ping {}).await.unwrap();
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_detached_shell_call_returns_and_its_job_reports_later() {
    let f = Fixture::new(vec![call("shell", json!({"command":"sleep 0.4; printf finished"})), text("carry on"), text("seen")]).await;
    let server = f.start().await;
    let client = f.connect().await;
    let session = f.session(&client).await;
    let follower = SessionFollower::new(client.clone(), &session.id).await.unwrap();
    assert!(client.detach_shell(&session.id, "call1").await.unwrap_err().to_string().contains("no running call call1 to detach"));
    prompt(&client, &session.id).await;
    // Detach it once it runs: the call returns `Started <job>` and the turn goes on.
    tokio::time::timeout(Duration::from_secs(5), async {
        while client.detach_shell(&session.id, "call1").await.is_err() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let mirror = finished(&follower).await;
    let started = mirror.items.iter().flat_map(|i| &i.parts).find_map(|p| match p {
        Part::ToolResult { content, .. } => content.iter().find_map(|c| match c {
            otto_llm::ResultPart::Text { text } => Some(text.clone()),
            _ => None,
        }),
        _ => None,
    });
    let started = started.unwrap();
    assert!(started.starts_with("Started job-"), "{started}");
    let job = started["Started ".len()..].split(':').next().unwrap().to_owned();
    let listed = client.jobs(&session.id).await.unwrap();
    assert_eq!((listed.len(), listed[0].job_id.as_str(), listed[0].call_id.as_str()), (1, job.as_str(), "call1"));
    assert!(client.kill_job(&session.id, "job-none").await.is_err());
    // Its report arrives as a message and starts a turn.
    let mut changes = follower.changes();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let state = changes.borrow_and_update().clone();
            let reported = state.mirror.items.iter().flat_map(|i| &i.parts).any(|p| {
                matches!(p, Part::System { text } if text.starts_with(&format!("Background shell {job} (")) && text.ends_with("exited with code 0.\nfinished"))
            });
            if reported && state.mirror.items.last().is_some_and(|i| i.text() == "seen") {
                break;
            }
            changes.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert!(client.jobs(&session.id).await.unwrap()[0].completed);
    server.shutdown().await.unwrap();
}

#[test]
fn turn_snapshots_is_on_unless_set_off() {
    use crate::dispatch::defaults;
    assert!(defaults(&json!({})).unwrap().turn_snapshots);
    assert!(defaults(&json!({"turn_snapshots": null})).unwrap().turn_snapshots);
    assert!(!defaults(&json!({"turn_snapshots": false})).unwrap().turn_snapshots);
    assert!(defaults(&json!({"turn_snapshots": true})).unwrap().turn_snapshots);
    let error = defaults(&json!({"turn_snapshots": "no"})).unwrap_err();
    assert_eq!(error.code, RpcError::BAD_REQUEST);
}

#[tokio::test]
async fn text_polish_returns_the_models_text_and_refuses_additions() {
    let f = Fixture::new(vec![
        text("1. Ask otto\n2. Wait\n3. Merge"),
        text("Sure! Here is a much longer answer than anything that was ever said to me."),
    ])
    .await;
    let server = f.start().await;
    let client = f.connect().await;
    let words = vec!["otto".to_owned()];
    let polished = client.text_polish("first ask auto second wait third merge".into(), words.clone(), TextStyle::Markdown).await.unwrap();
    assert_eq!(polished, "1. Ask otto\n2. Wait\n3. Merge");
    let error = client.text_polish("hello".into(), words.clone(), TextStyle::Line).await.unwrap_err();
    assert!(matches!(&error, otto_client::ClientError::Rpc(RpcError { code, .. }) if code == RpcError::BAD_REQUEST), "{error:?}");
    assert_eq!(client.text_polish("  ".into(), words, TextStyle::Prose).await.unwrap(), "", "nothing said, no call");
    client.call(Method::ServerShutdown {}).await.unwrap();
    server.serve_forever().await.unwrap();
}
