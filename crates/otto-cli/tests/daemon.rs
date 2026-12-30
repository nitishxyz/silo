use otto_client::Connection;
use otto_llm::{CallKind, FinishReason, Part, StreamEvent};
use std::{
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

fn command(home: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_otto-silo"));
    c.env("OTTO_SILO_HOME", home)
        .env("OTTO_SILO_CONFIG_DIR", home.join("config"))
        .env("OTTO_SILO_OFFLINE", "1")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("OTTO_SILO_MODEL")
        .env_remove("OTTO_SILO_TEST_SCRIPT")
        .stdin(Stdio::null());
    c
}
struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
async fn start(home: &Path, script: Option<&Path>) -> Server {
    let mut c = command(home);
    c.args(["server", "--foreground"]).stdout(Stdio::null()).stderr(Stdio::null());
    if let Some(script) = script {
        c.env("OTTO_SILO_TEST_SCRIPT", script);
    }
    let mut server = Server(c.spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(connection) = Connection::connect(home).await {
            tokio::time::timeout(Duration::from_secs(10), connection.ready(|_| {})).await.unwrap().unwrap();
            return server;
        }
        assert!(server.0.try_wait().unwrap().is_none(), "server exited during startup");
        assert!(Instant::now() < deadline, "server startup timeout");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}
fn script(path: &Path, tool: &str, input: serde_json::Value) {
    let steps = vec![
        vec![
            StreamEvent::PartDone {
                part: Part::ToolCall { call_id: "call-1".into(), name: tool.into(), input, kind: CallKind::Function, opaque: None },
            },
            StreamEvent::Finish { reason: FinishReason::ToolUse, response_id: None },
        ],
        vec![
            StreamEvent::TextDelta { text: "The files are listed.".into() },
            StreamEvent::PartDone { part: Part::text("The files are listed.") },
            StreamEvent::Finish { reason: FinishReason::Stop, response_id: None },
        ],
    ];
    std::fs::write(path, serde_json::to_vec(&serde_json::json!({"steps": steps})).unwrap()).unwrap();
}
async fn output(mut c: Command) -> std::process::Output {
    c.stdin(Stdio::null());
    tokio::time::timeout(Duration::from_secs(15), tokio::process::Command::from(c).kill_on_drop(true).output()).await.unwrap().unwrap()
}
fn args(home: &Path, args: &[&str]) -> Command {
    let mut c = command(home);
    c.args(args);
    c
}

#[tokio::test]
async fn lifecycle_and_tool_turn_with_second_client() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let script_path = home.join("script.json");
    script(&script_path, "ls", serde_json::json!({"path":"."}));
    let mut server = start(home, Some(&script_path)).await;
    assert!(output(args(home, &["sessions"])).await.status.success());
    assert!(output(args(home, &["server", "status"])).await.status.success());
    let connection = Connection::connect(home).await.unwrap();
    let session = connection
        .session_create(otto_client::SessionCreateOptions {
            project_root: Some(std::env::current_dir().unwrap().display().to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
    let live_path = home.join("attached.txt");
    let mut live =
        Server(args(home, &["attach", &session.id]).stdout(std::fs::File::create(&live_path).unwrap()).stderr(Stdio::null()).spawn().unwrap());
    let turn = output(args(home, &["run", "--session", &session.id, "--approve", "auto", "list files"])).await;
    assert!(turn.status.success(), "{}", String::from_utf8_lossy(&turn.stderr));
    assert!(String::from_utf8_lossy(&turn.stdout).contains("The files are listed."));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if std::fs::read_to_string(&live_path).unwrap().contains("The files are listed.") {
            break;
        }
        assert!(Instant::now() < deadline, "second live client missed transcript");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    live.0.kill().unwrap();
    live.0.wait().unwrap();
    let sessions = connection.session_list(None, false).await.unwrap();
    let id = &sessions[0].id;
    let view = connection.session_view(id).await.unwrap();
    assert!(view.items.iter().any(|item| item.parts.iter().any(|part| matches!(part, Part::ToolResult { is_error: false, .. }))));
    let attached = output(args(home, &["attach", id, "--once"])).await;
    assert!(attached.status.success());
    assert!(String::from_utf8_lossy(&attached.stdout).contains("The files are listed."));
    assert!(output(args(home, &["session", "rename", id, "renamed"])).await.status.success());
    assert!(output(args(home, &["session", "fork", id])).await.status.success());
    assert!(output(args(home, &["cancel", id])).await.status.success());
    let json = output(args(home, &["run", "--json", "--approve", "auto", "list files"])).await;
    assert!(json.status.success(), "{}", String::from_utf8_lossy(&json.stderr));
    assert!(!json.stdout.is_empty());
    for line in String::from_utf8(json.stdout).unwrap().lines() {
        serde_json::from_str::<serde_json::Value>(line).unwrap();
    }
    assert!(output(args(home, &["server", "stop"])).await.status.success());
    let deadline = Instant::now() + Duration::from_secs(5);
    while server.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!otto_proto::paths::socket(home).exists());
}

#[tokio::test]
async fn crash_mid_tool_recovers_unknown_outcome() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let script_path = home.join("script.json");
    script(&script_path, "shell", serde_json::json!({"command":"sleep 3", "timeout_ms":5000}));
    let mut server = start(home, Some(&script_path)).await;
    let mut runner = Server(args(home, &["run", "--approve", "auto", "slow task"]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    let connection = Connection::connect(home).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let id = loop {
        let sessions = connection.session_list(None, false).await.unwrap();
        if let Some(session) = sessions.first() {
            let view = connection.session_view(&session.id).await.unwrap();
            if !view.running_tool_calls.is_empty() && view.pending_approvals.is_empty() {
                break session.id.clone();
            }
        }
        assert!(Instant::now() < deadline, "tool never started");
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    server.0.kill().unwrap();
    server.0.wait().unwrap();
    runner.0.kill().unwrap();
    runner.0.wait().unwrap();
    let _restarted = start(home, Some(&script_path)).await;
    assert!(output(args(home, &["sessions", "--all"])).await.status.success());
    let attached = output(args(home, &["attach", &id, "--once"])).await;
    assert!(attached.status.success());
    let text = format!("{}{}", String::from_utf8_lossy(&attached.stdout), String::from_utf8_lossy(&attached.stderr)).to_lowercase();
    assert!(text.contains("outcome unknown"), "{text}");
    assert!(output(args(home, &["server", "stop"])).await.status.success());
}

#[tokio::test]
async fn autostart_missing_auth_and_sigterm_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    assert!(output(args(home, &["sessions"])).await.status.success());
    let connection = Connection::connect(home).await.unwrap();
    let info: otto_proto::ServerInfo = connection.call_typed(otto_proto::Method::ServerInfo {}).await.unwrap();
    let result = output(args(home, &["run", "hello"])).await;
    let stopped = output(args(home, &["server", "stop"])).await;
    assert_eq!(result.status.code(), Some(2), "{}", String::from_utf8_lossy(&result.stderr));
    assert!(String::from_utf8_lossy(&result.stderr).contains("otto-silo auth login"));
    assert!(stopped.status.success());
    assert!(info.pid > 0);
    let deadline = Instant::now() + Duration::from_secs(5);
    while otto_proto::paths::socket(home).exists() {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut server = start(home, None).await;
    assert!(Command::new("kill").args(["-TERM", &server.0.id().to_string()]).status().unwrap().success());
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = server.0.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        assert!(Instant::now() < deadline, "SIGTERM cleanup timed out");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!otto_proto::paths::socket(home).exists());
}

#[tokio::test]
async fn noninteractive_approval_denial_and_ctrl_c_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let script_path = home.join("script.json");
    script(&script_path, "shell", serde_json::json!({"command":"sleep 3", "timeout_ms":5000}));
    assert!(!home.join("config.json").exists());
    let _server = start(home, Some(&script_path)).await;
    let denied = output(args(home, &["run", "--approve", "ask", "slow task"])).await;
    assert!(denied.status.success(), "{}", String::from_utf8_lossy(&denied.stderr));
    assert!(String::from_utf8_lossy(&denied.stderr).contains("approval requires a TTY"));
    let connection = Connection::connect(home).await.unwrap();
    // SIGTERM (a supervisor stopping `run`) cancels the turn as Ctrl-C does.
    for signal in ["-INT", "-TERM"] {
        cancelled_by(home, &connection, signal).await;
    }
    assert!(output(args(home, &["server", "stop"])).await.status.success());
}
async fn cancelled_by(home: &Path, connection: &Connection, signal: &str) {
    let session = connection
        .session_create(otto_client::SessionCreateOptions {
            project_root: Some(std::env::current_dir().unwrap().display().to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
    let changed = output(args(home, &["session", "mode", &session.id, "ask-all"])).await;
    assert!(changed.status.success(), "{}", String::from_utf8_lossy(&changed.stderr));
    assert_eq!(connection.session_view(&session.id).await.unwrap().info.approval_mode, otto_proto::ApprovalMode::AskAll);
    let mut runner = Server(
        args(home, &["run", "--session", &session.id, "--approve", "auto", "slow task"]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let view = connection.session_view(&session.id).await.unwrap();
        if !view.running_tool_calls.is_empty() && view.pending_approvals.is_empty() {
            assert_eq!(view.info.approval_mode, otto_proto::ApprovalMode::Auto);
            break;
        }
        assert!(Instant::now() < deadline, "tool never started");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(Command::new("kill").args([signal, &runner.0.id().to_string()]).status().unwrap().success());
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = runner.0.try_wait().unwrap() {
            assert_eq!(status.code(), Some(130));
            break;
        }
        assert!(Instant::now() < deadline, "run did not exit on {signal}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_ne!(connection.session_view(&session.id).await.unwrap().info.status, otto_proto::SessionStatus::Busy);
}

#[tokio::test]
async fn a_question_waits_for_answer_and_the_session_moves_to_another_home() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let script_path = home.join("script.json");
    script(&script_path, "ask_user", serde_json::json!({"question":"Which branch?"}));
    let _server = start(home, Some(&script_path)).await;
    let connection = Connection::connect(home).await.unwrap();
    let mut run = args(home, &["run", "--json", "--questions", "wait", "ask me"]);
    run.current_dir(home).stdout(Stdio::null()).stderr(Stdio::null());
    let mut runner = Server(run.spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(10);
    let id = loop {
        if let Some(session) = connection.session_list(None, false).await.unwrap().first()
            && !connection.session_view(&session.id).await.unwrap().pending_questions.is_empty()
        {
            break session.id.clone();
        }
        assert!(Instant::now() < deadline, "question never asked");
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert!(!output(args(home, &["answer", &id])).await.status.success(), "an empty answer is refused");
    let answered = output(args(home, &["answer", &id, "the", "main", "one"])).await;
    assert!(answered.status.success(), "{}", String::from_utf8_lossy(&answered.stderr));
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = runner.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "run did not finish after the answer");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(status.success());
    let items = connection.session_view(&id).await.unwrap().items;
    let transcript = serde_json::to_string(&items).unwrap();
    assert!(transcript.contains("the main one") && !transcript.contains("No interactive user"), "{transcript}");

    let file = home.join("moved.json");
    let file = file.to_str().unwrap();
    let exported = output(args(home, &["session", "export", &id, file])).await;
    assert!(exported.status.success(), "{}", String::from_utf8_lossy(&exported.stderr));
    assert!(!output(args(home, &["session", "export", &id, file])).await.status.success(), "an existing file is kept");

    let other = tempfile::tempdir().unwrap();
    let _other_server = start(other.path(), Some(&script_path)).await;
    let folder = other.path().join("work");
    std::fs::create_dir(&folder).unwrap();
    let imported = output(args(other.path(), &["session", "import", file, "--folder", folder.to_str().unwrap()])).await;
    assert!(imported.status.success(), "{}", String::from_utf8_lossy(&imported.stderr));
    let connection = Connection::connect(other.path()).await.unwrap();
    let moved = connection.session_list(None, false).await.unwrap().remove(0);
    let view = connection.session_view(&moved.id).await.unwrap();
    assert_eq!(serde_json::to_value(&view.items[..items.len()]).unwrap(), serde_json::to_value(&items).unwrap());
    assert_eq!(view.items.len(), items.len() + 1, "and a note that it moved");
    // Without the flag a question never holds up a run, with --json either.
    let declined = output(args(home, &["run", "--json", "ask me"])).await;
    assert!(declined.status.success() && String::from_utf8_lossy(&declined.stdout).contains("No interactive user"));
    let turn = output(args(other.path(), &["run", "--session", &moved.id, "go on"])).await;
    assert!(turn.status.success(), "{}", String::from_utf8_lossy(&turn.stderr));
}

/// The lease and socket come before the store: while it opens (held locked here, as a long
/// migration would) clients get a starting daemon, and a second start fails without touching it.
#[tokio::test(flavor = "multi_thread")]
async fn a_daemon_opening_its_store_answers_starting_and_a_second_start_leaves_it() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let db = rusqlite::Connection::open(otto_proto::paths::db(home)).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL; BEGIN IMMEDIATE;").unwrap();
    let mut c = command(home);
    c.args(["server", "--foreground"]).stdout(Stdio::null()).stderr(Stdio::null());
    let mut server = Server(c.spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(3);
    let connection = loop {
        if let Ok(connection) = Connection::connect(home).await {
            break connection;
        }
        assert!(server.0.try_wait().unwrap().is_none(), "server exited during startup");
        assert!(Instant::now() < deadline, "no socket while the store opens");
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert_eq!(connection.hello().starting.as_ref().map(|s| s.phase), Some(otto_proto::StartPhase::Opening));
    let error = connection.call(otto_proto::Method::ProjectList {}).await.unwrap_err();
    assert!(matches!(&error, otto_client::ClientError::Rpc(e) if e.code == otto_proto::RpcError::STARTING), "{error}");
    let again = Instant::now();
    let second = output(args(home, &["server", "--foreground"])).await;
    assert!(!second.status.success());
    assert!(String::from_utf8_lossy(&second.stderr).contains("another otto server owns this home"), "{second:?}");
    assert!(again.elapsed() < Duration::from_secs(3), "it never waited on the store");
    db.execute_batch("ROLLBACK").unwrap();
    drop(db);
    tokio::time::timeout(Duration::from_secs(10), connection.ready(|_| {})).await.unwrap().unwrap();
    assert!(connection.call(otto_proto::Method::ProjectList {}).await.is_ok());
    let log = std::fs::read_to_string(otto_proto::paths::log(home)).unwrap();
    assert!(log.contains("otto starting") && log.contains("otto ready"), "{log}");
    assert!(output(args(home, &["server", "stop"])).await.status.success());
    let deadline = Instant::now() + Duration::from_secs(5);
    while server.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "stop timed out");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A home whose model runs the shell calls `inputs` one after another, then says each of `texts` (a turn each).
async fn scripted(inputs: Vec<serde_json::Value>, texts: &[&str]) -> (tempfile::TempDir, Server, Connection) {
    calling(inputs.into_iter().map(|input| vec![("shell", input)]).collect(), texts).await
}
/// The same with any tools, several calls a step.
async fn calling(steps: Vec<Vec<(&str, serde_json::Value)>>, texts: &[&str]) -> (tempfile::TempDir, Server, Connection) {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("script.json");
    let calls = steps.into_iter().enumerate().map(|(i, calls)| {
        let part = |(j, (name, input)): (usize, (&str, serde_json::Value))| StreamEvent::PartDone {
            part: Part::ToolCall { call_id: format!("call-{i}-{j}"), name: name.into(), input, kind: CallKind::Function, opaque: None },
        };
        let finish = StreamEvent::Finish { reason: FinishReason::ToolUse, response_id: None };
        calls.into_iter().enumerate().map(part).chain([finish]).collect()
    });
    let texts = texts.iter().map(|text| {
        vec![
            StreamEvent::TextDelta { text: (*text).into() },
            StreamEvent::PartDone { part: Part::text(*text) },
            StreamEvent::Finish { reason: FinishReason::Stop, response_id: None },
        ]
    });
    let steps: Vec<Vec<StreamEvent>> = calls.chain(texts).collect();
    std::fs::write(&path, serde_json::to_vec(&serde_json::json!({"steps": steps})).unwrap()).unwrap();
    let server = start(home.path(), Some(&path)).await;
    let connection = Connection::connect(home.path()).await.unwrap();
    (home, server, connection)
}
fn run_in(home: &Path, options: &[&str]) -> Command {
    let mut run = args(home, &[&["run", "--model", "test/script", "--approve", "auto"], options, &["do it"]].concat());
    run.current_dir(home);
    run
}
/// A command that never exits, and one that waits until it runs.
fn endless(how: &str) -> [serde_json::Value; 2] {
    let mut endless = serde_json::json!({"command": "echo $$ > pid; sleep 600"});
    endless[how] = true.into();
    [endless, serde_json::json!({"command": "until [ -s pid ]; do sleep 0.05; done"})]
}
fn alive(home: &Path) -> bool {
    let pid = std::fs::read_to_string(home.join("pid")).unwrap();
    Command::new("kill").args(["-0", pid.trim()]).stderr(Stdio::null()).status().unwrap().success()
}
/// The endless command is gone, noted in the transcript, and the model was asked no more than `replies` times.
async fn ended(home: &Path, connection: &Connection, replies: usize) {
    assert!(!alive(home), "it outlived the run");
    tokio::time::sleep(Duration::from_millis(700)).await;
    let id = connection.session_list(None, false).await.unwrap().remove(0).id;
    assert!(connection.jobs(&id).await.unwrap().iter().all(|j| j.completed));
    let view = connection.session_view(&id).await.unwrap();
    assert_eq!(view.info.status, otto_proto::SessionStatus::Idle);
    assert_eq!(view.items.iter().filter(|i| i.role == otto_llm::Role::Assistant).count(), replies, "no extra turn");
    let stopped = |p: &Part| matches!(p, Part::System { text } if text.contains("sleep 600") && text.contains("was stopped"));
    assert!(view.items.iter().flat_map(|i| &i.parts).any(stopped), "the next turn learns it was stopped");
}

#[tokio::test]
async fn run_waits_for_builds_and_ends_services() {
    let build = serde_json::json!({"command":"sleep 1.5; echo built","background":true});
    // A build alone: its result starts the turn that finishes the work.
    let (home, _server, _) = scripted(vec![build.clone()], &["Building.", "It is built."]).await;
    let out = output(run_in(home.path(), &[])).await;
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("Waiting for background commands"), "{stderr}");
    assert!(stdout.contains("Building.") && stdout.contains("It is built."), "{stdout}");

    // A service alone holds nothing up.
    let (home, _server, connection) = scripted(endless("service").into(), &["Serving."]).await;
    let out = output(run_in(home.path(), &[])).await;
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success() && stdout.contains("Serving."), "{stderr}");
    assert!(!stderr.contains("Waiting for") && stderr.contains("Stopped with the run:"), "{stderr}");
    ended(home.path(), &connection, 3).await;

    // Both: the build is waited for, then the service ends.
    let calls = endless("service").into_iter().chain([build]).collect();
    let (home, _server, connection) = scripted(calls, &["Building.", "It is built."]).await;
    let out = output(run_in(home.path(), &[])).await;
    assert!(out.status.success() && String::from_utf8_lossy(&out.stdout).contains("It is built."), "{}", String::from_utf8_lossy(&out.stderr));
    ended(home.path(), &connection, 5).await;
}

#[tokio::test]
async fn endless_background_commands_end_at_the_limit_or_with_a_cancel() {
    let (home, _server, connection) = scripted(endless("background").into(), &["Started."]).await;
    let out = output(run_in(home.path(), &["--json", "--background-wait", "1s"])).await;
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("Stopped after waiting 1s") && stderr.contains("sleep 600"), "{stderr}");
    let events: Vec<serde_json::Value> = stdout.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let stopped = events.iter().find(|e| e["event"] == "background.stopped").expect("an event naming them");
    assert!(stopped["data"]["jobs"][0]["command"].as_str().unwrap().contains("sleep 600"), "{stopped}");
    // Readers skip a line without a seq only when it says it is live.
    assert!(events.iter().all(|e| e["live"] == true || e["seq"].is_i64()), "{events:?}");
    ended(home.path(), &connection, 3).await;

    // SIGTERM while the run waits for it, or `cancel` from elsewhere.
    for cancel in [false, true] {
        let (home, _server, connection) = scripted(endless("background").into(), &["Started."]).await;
        let runner = waiting(home.path(), "background commands").await;
        assert!(alive(home.path()));
        interrupted(home.path(), &connection, runner, cancel).await;
        ended(home.path(), &connection, 3).await;
    }
}
/// A run that waits for `what`.
async fn waiting(home: &Path, what: &str) -> Server {
    let log = home.join("stderr");
    let runner = Server(run_in(home, &[]).stdout(Stdio::null()).stderr(std::fs::File::create(&log).unwrap()).spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(10);
    while !std::fs::read_to_string(&log).unwrap().contains(&format!("Waiting for {what}")) {
        assert!(Instant::now() < deadline, "the run never waited: {}", std::fs::read_to_string(&log).unwrap());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    runner
}
/// `runner` ends as cancelled, by the `cancel` command or by SIGTERM.
async fn interrupted(home: &Path, connection: &Connection, mut runner: Server, cancel: bool) {
    if cancel {
        let id = main_session(connection).await;
        assert!(output(args(home, &["cancel", &id])).await.status.success());
    } else {
        assert!(Command::new("kill").args(["-TERM", &runner.0.id().to_string()]).status().unwrap().success());
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = runner.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "the run did not exit (cancel: {cancel})");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(status.code(), Some(130), "cancel: {cancel}");
}
async fn main_session(connection: &Connection) -> String {
    connection.session_list(None, false).await.unwrap().into_iter().find(|s| s.parent_id.is_none()).unwrap().id
}

/// Parent and child run the same script: the first to run `command` is the parent, which then delegates (a child can't).
async fn delegating(command: &str, texts: &[&str]) -> (tempfile::TempDir, Server, Connection) {
    let task = serde_json::json!({"action": "delegate", "task": "help", "agent": "build", "title": "Slow helper"});
    calling(vec![vec![("shell", serde_json::json!({"command": command}))], vec![("subagent", task)]], texts).await
}

#[tokio::test]
async fn run_waits_for_sub_agents_and_stops_them_at_the_limit_or_with_a_cancel() {
    // The child's report starts the turn that finishes the work.
    let (home, _server, connection) = delegating("mkdir first || sleep 1.5", &["Delegated.", "All merged."]).await;
    let out = output(run_in(home.path(), &[])).await;
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("Waiting for sub-agents"), "{stderr}");
    assert!(stdout.contains("Delegated.") && stdout.contains("All merged."), "{stdout}");
    assert!(connection.session_work(&main_session(&connection).await).await.unwrap().subagents.is_empty());

    let endless = "mkdir first || { echo $$ > pid; sleep 600; }";
    let (home, _server, connection) = delegating(endless, &["Delegated."]).await;
    let out = output(run_in(home.path(), &["--json", "--background-wait", "2s"])).await;
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("Stopped after waiting 2s") && stderr.contains("Slow helper"), "{stderr}");
    let stopped = stdout.lines().map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()).find(|e| e["event"] == "background.stopped");
    assert_eq!(stopped.expect("an event naming it")["data"]["subagents"][0]["title"], "Slow helper");
    helper_ended(home.path(), &connection).await;

    let (home, _server, connection) = delegating(endless, &["Delegated."]).await;
    let runner = waiting(home.path(), "sub-agents").await;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !home.path().join("pid").exists() {
        assert!(Instant::now() < deadline, "the child never ran");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    interrupted(home.path(), &connection, runner, true).await;
    helper_ended(home.path(), &connection).await;
}
/// The child and its command are gone, the parent's transcript says so, and it took no further turn.
async fn helper_ended(home: &Path, connection: &Connection) {
    assert!(!alive(home), "the child's command outlived the run");
    tokio::time::sleep(Duration::from_millis(700)).await;
    let id = main_session(connection).await;
    let work = connection.session_work(&id).await.unwrap();
    assert!(!work.busy && work.jobs.is_empty() && work.subagents.is_empty(), "{work:?}");
    let view = connection.session_view(&id).await.unwrap();
    assert_eq!(view.items.iter().filter(|i| i.role == otto_llm::Role::Assistant).count(), 3, "no extra turn");
    let noted = |p: &Part| matches!(p, Part::System { text } if text.contains("Slow helper") && text.contains("was stopped"));
    assert!(view.items.iter().flat_map(|i| &i.parts).any(noted), "the next turn learns it was stopped");
}
