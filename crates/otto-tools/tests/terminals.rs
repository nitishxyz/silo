//! `shell` in a terminal host (silo's command blocks), with a fake host.

use otto_tools::{
    Mailbox, Tool, ToolCx, ToolError,
    builtin::shell::{Finished, Host, Shell, Terminal, Terminals},
    jobs::Jobs,
};
use serde_json::json;
use std::{
    collections::VecDeque,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Default)]
struct Fake {
    started: Mutex<Vec<String>>,
    script: Mutex<VecDeque<Finished>>,
    stopped: Mutex<bool>,
    /// The first wait holds until released (a command still running).
    hold: Option<Arc<tokio::sync::Notify>>,
    held: std::sync::atomic::AtomicBool,
}

struct FakeTerminals(Arc<Fake>);
struct FakeTerminal(Arc<Fake>);

#[async_trait::async_trait]
impl Terminals for FakeTerminals {
    async fn start(&self, command: &str, _: &[String], _: &Path, env: &[(&str, &str)], _: &ToolCx) -> Result<Option<Arc<dyn Terminal>>, ToolError> {
        assert!(env.contains(&("PAGER", "cat")));
        self.0.started.lock().unwrap().push(command.into());
        Ok(Some(Arc::new(FakeTerminal(self.0.clone()))))
    }
    async fn attach(&self, block: &str, host: &str, _: &ToolCx) -> Option<Arc<dyn Terminal>> {
        (block == "b1" && host == "fake").then(|| Arc::new(FakeTerminal(self.0.clone())) as Arc<dyn Terminal>)
    }
}

#[async_trait::async_trait]
impl Terminal for FakeTerminal {
    fn id(&self) -> &str {
        "b1"
    }
    fn host(&self) -> &str {
        "fake"
    }
    async fn wait(&self, _: bool, screen: &mut (dyn for<'s> FnMut(&'s str) + Send)) -> Result<Finished, ToolError> {
        screen("live");
        if let Some(hold) = &self.0.hold
            && !self.0.held.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            hold.notified().await;
        }
        let next = self.0.script.lock().unwrap().pop_front();
        match next {
            Some(finished) => Ok(finished),
            None => std::future::pending().await,
        }
    }
    async fn stop(&self) -> Result<String, ToolError> {
        *self.0.stopped.lock().unwrap() = true;
        Ok("partial".into())
    }
}

#[derive(Default)]
struct Mail(Mutex<Vec<String>>);
impl Mailbox for Mail {
    fn deliver(&self, text: String) {
        self.0.lock().unwrap().push(text);
    }
}

fn setup(script: Vec<Finished>) -> (Shell, Arc<Fake>, Arc<Mail>, ToolCx, tempfile::TempDir) {
    let fake = Arc::new(Fake { script: Mutex::new(script.into()), ..Fake::default() });
    let shell = Shell::with(Host { jobs: Arc::new(Jobs::default()), terminals: Some(Arc::new(FakeTerminals(fake.clone()))), ..Host::default() });
    let dir = tempfile::tempdir().unwrap();
    let mail = Arc::new(Mail::default());
    let mut cx = ToolCx::new("t", dir.path());
    cx.spill_dir = Some(dir.path().join("spill"));
    cx.sessions = vec!["ses".into()];
    cx.mailbox = Some(mail.clone());
    (shell, fake, mail, cx, dir)
}

async fn delivered(mail: &Mail) -> String {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(text) = mail.0.lock().unwrap().pop() {
                return text;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn quick_commands_use_pipes_others_a_terminal() {
    let (shell, fake, _, cx, _dir) = setup(vec![Finished::Exited { code: Some(3), text: "boom".into() }]);
    assert_eq!(shell.call(json!({"command":"echo hi"}), cx.clone()).await.unwrap().joined_text(), "hi\n");
    let out = shell.call(json!({"command":"cargo test"}), cx).await.unwrap();
    assert_eq!(*fake.started.lock().unwrap(), ["cargo test"]);
    assert!(out.is_error);
    assert_eq!((out.metadata["exit_code"].clone(), out.metadata["block_id"].clone()), (json!(3), json!("b1")));
    assert_eq!(out.joined_text(), "boom\n[exit code 3]");
}

#[tokio::test]
async fn closing_the_block_stops_the_command() {
    let (shell, _, mail, cx, _dir) = setup(vec![Finished::Closed, Finished::Closed]);
    let out = shell.call(json!({"command":"cargo test"}), cx.clone()).await.unwrap();
    assert_eq!((out.metadata["termination"].clone(), out.joined_text()), (json!("closed"), "[stopped: closed]".to_owned()));
    shell.call(json!({"command":"cargo test","background":true}), cx).await.unwrap();
    assert!(delivered(&mail).await.contains("was stopped (closed)."));
}

#[tokio::test]
async fn a_prompt_returns_waiting_and_the_result_arrives_later() {
    let script = vec![Finished::Waiting { screen: "Password:".into() }, Finished::Exited { code: Some(0), text: "done".into() }];
    let (shell, _, mail, cx, _dir) = setup(script);
    let out = shell.call(json!({"command":"sudo true"}), cx).await.unwrap();
    assert_eq!(out.metadata["status"], "waiting_for_input");
    assert_eq!(out.metadata["block_id"], "b1");
    assert!(out.joined_text().starts_with("waiting_for_input") && out.joined_text().ends_with("Password:"));
    let job = out.metadata["job_id"].as_str().unwrap().to_owned();
    assert_eq!(delivered(&mail).await, format!("Background shell {job} (`sudo true`) in block b1 exited with code 0.\ndone"));
}

#[tokio::test]
async fn background_commands_report_and_timeouts_stop() {
    let (shell, fake, mail, cx, _dir) = setup(vec![Finished::Exited { code: Some(0), text: "ok".into() }]);
    let out = shell.call(json!({"command":"cargo build","background":true}), cx.clone()).await.unwrap();
    assert_eq!((out.metadata["background"].clone(), out.metadata["block_id"].clone()), (json!(true), json!("b1")));
    assert!(delivered(&mail).await.ends_with("exited with code 0.\nok"));
    assert!(out.joined_text().starts_with("Started ") && out.joined_text().contains(" in block b1;"));
    let out = shell.call(json!({"command":"cargo run","timeout_ms":50}), cx).await.unwrap();
    assert!(*fake.stopped.lock().unwrap());
    assert_eq!(out.metadata["termination"], "timeout");
    assert_eq!(out.joined_text(), "partial\n[stopped: timeout]");
}

/// Detach `call` of session `ses` once it runs.
async fn detach(jobs: &Jobs, call: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !jobs.detach("ses", call) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_detached_terminal_command_runs_on_as_a_job() {
    let fake = Arc::new(Fake {
        script: Mutex::new(vec![Finished::Exited { code: Some(0), text: "passed".into() }].into()),
        hold: Some(Arc::new(tokio::sync::Notify::new())),
        ..Fake::default()
    });
    let jobs = Arc::new(Jobs::default());
    let shell = Shell::with(Host { jobs: jobs.clone(), terminals: Some(Arc::new(FakeTerminals(fake.clone()))), ..Host::default() });
    let (_, _, mail, cx, _dir) = setup(vec![]);
    assert!(!jobs.detach("ses", "t"), "nothing runs yet");
    let call = shell.call(json!({"command":"gh run watch"}), cx);
    let (out, ()) = tokio::join!(call, detach(&jobs, "t"));
    let out = out.unwrap();
    let id = out.metadata["job_id"].as_str().unwrap().to_owned();
    assert_eq!((out.metadata["detached"].clone(), out.metadata["block_id"].clone()), (json!(true), json!("b1")));
    assert!(out.joined_text().starts_with(&format!("Started {id} in block b1: the user detached")));
    assert!(!*fake.stopped.lock().unwrap(), "detaching does not stop it");
    assert_eq!(delivered(&mail).await, format!("Background shell {id} (`gh run watch`) in block b1 exited with code 0.\npassed"));
    assert!(!jobs.detach("ses", "t"), "a returned call is no longer detachable");
}

#[tokio::test]
async fn a_detached_pipe_command_reports_and_is_listed_until_killed() {
    let jobs = Arc::new(Jobs::default());
    let shell = Shell::new(jobs.clone());
    let (_, _, mail, mut cx, _dir) = setup(vec![]);
    let (tx, mut progress) = tokio::sync::mpsc::unbounded_channel();
    cx.progress = Some(tx);
    let call = shell.call(json!({"command":"printf early; sleep 0.3; printf late"}), cx.clone());
    let (out, ()) = tokio::join!(call, detach(&jobs, "t"));
    let out = out.unwrap();
    let id = out.metadata["job_id"].as_str().unwrap().to_owned();
    assert!(out.joined_text().starts_with(&format!("Started {id}: the user detached")));
    let listed = jobs.list("ses").await;
    assert_eq!((listed.len(), listed[0].job_id.as_str(), listed[0].call_id.as_str(), listed[0].completed), (1, id.as_str(), "t", false));
    assert_eq!((listed[0].kind, listed[0].progress.as_deref()), (otto_tools::jobs::JobKind::Shell, None), "a shell, without progress");
    assert!(jobs.list("other").await.is_empty());
    while progress.try_recv().is_ok() {}
    // It ran on: its whole output arrives, and the returned call gets no more progress.
    assert_eq!(delivered(&mail).await, format!("Background shell {id} (`printf early; sleep 0.3; printf late`) exited with code 0.\nearlylate"));
    assert!(progress.try_recv().is_err());
    assert!(jobs.list("ses").await[0].completed);
    // A running one is stopped by `kill` (only its own session's).
    cx.call_id = "t2".into();
    let call = shell.call(json!({"command":"sleep 10"}), cx);
    let (out, ()) = tokio::join!(call, detach(&jobs, "t2"));
    let id = out.unwrap().metadata["job_id"].as_str().unwrap().to_owned();
    assert!(!jobs.kill("other", &id).await);
    assert!(jobs.kill("ses", &id).await);
    assert!(delivered(&mail).await.contains("was stopped (cancelled)"));
}

#[tokio::test]
async fn a_foreground_command_stops_when_its_call_is_dropped() {
    let (_, _, _, cx, dir) = setup(vec![]);
    let shell = Shell::default();
    let marker = dir.path().join("marker");
    let command = format!("sleep 0.3; touch {}", marker.display());
    assert!(tokio::time::timeout(Duration::from_millis(50), shell.call(json!({"command": command}), cx)).await.is_err());
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(!marker.exists(), "the command ran on after its call was dropped");
}

#[tokio::test]
async fn a_job_whose_block_lives_on_is_resumed_after_a_restart() {
    let (shell, _, mail, cx, _dir) = setup(vec![]);
    let out = shell.call(json!({"command":"cargo build","background":true}), cx.clone()).await.unwrap();
    assert_eq!((out.metadata["block_id"].clone(), out.metadata["host"].clone()), (json!("b1"), json!("fake")), "kept with the call");
    // A new process: the same host (its block runs on), new jobs.
    let fake = Arc::new(Fake { script: Mutex::new(vec![Finished::Exited { code: Some(0), text: "ok".into() }].into()), ..Fake::default() });
    let jobs = Arc::new(Jobs::default());
    let host = Host { jobs: jobs.clone(), terminals: Some(Arc::new(FakeTerminals(fake.clone()))), ..Host::default() };
    let job = |block: &str, host: &str| otto_tools::builtin::shell::Resumed {
        job_id: "job-1".into(),
        command: "cargo build".into(),
        block_id: block.into(),
        host: host.into(),
        started_at: 7,
        timeout: None,
        prompt: true,
        service: false,
    };
    assert!(!host.resume(job("gone", "fake"), cx.clone()).await.unwrap(), "its block is gone");
    assert!(!host.resume(job("b1", "other"), cx.clone()).await.unwrap(), "another host's");
    assert!(!Host::default().resume(job("b1", "fake"), cx.clone()).await.unwrap(), "no terminal host");
    while mail.0.lock().unwrap().pop().is_some() {}
    assert!(host.resume(job("b1", "fake"), cx).await.unwrap());
    let listed = jobs.list("ses").await;
    assert_eq!((listed[0].job_id.as_str(), listed[0].block_id.as_deref(), listed[0].started_at), ("job-1", Some("b1"), 7));
    assert_eq!(delivered(&mail).await, "Background shell job-1 (`cargo build`) in block b1 exited with code 0.\nok");
}

#[tokio::test]
async fn a_long_command_moves_to_the_background_by_itself() {
    let after = Duration::from_millis(200);
    // Through pipes.
    let (_, _, mail, cx, _dir) = setup(vec![]);
    let shell = Shell::default().background_after(after);
    let out = shell.call(json!({"command":"printf early; sleep 0.6; printf late"}), cx.clone()).await.unwrap();
    let id = out.metadata["job_id"].as_str().unwrap().to_owned();
    assert_eq!((out.is_error, out.metadata["detached"].clone()), (false, json!(false)));
    assert!(out.joined_text().starts_with(&format!("Started {id}: still running, so it moved to the background.")), "{}", out.joined_text());
    assert!(delivered(&mail).await.ends_with("exited with code 0.\nearlylate"));
    // Its own timeout still holds there.
    let out = shell.call(json!({"command":"sleep 10","timeout_ms":500}), cx.clone()).await.unwrap();
    assert_eq!(out.metadata["background"], true);
    assert!(delivered(&mail).await.contains("was stopped (timeout)"));
    // A short one just returns.
    assert_eq!(shell.call(json!({"command":"echo hi"}), cx.clone()).await.unwrap().joined_text(), "hi\n");
    // Nobody to tell later: it stays in the foreground.
    let mut alone = cx;
    alone.mailbox = None;
    assert_eq!(shell.call(json!({"command":"sleep 0.4; echo hi"}), alone).await.unwrap().joined_text(), "hi\n");
    // In a terminal.
    let (shell, fake, mail, cx, _dir) = setup(vec![]);
    let out = shell.background_after(after).call(json!({"command":"cargo test"}), cx).await.unwrap();
    assert_eq!((out.metadata["background"].clone(), out.metadata["block_id"].clone()), (json!(true), json!("b1")));
    assert!(!*fake.stopped.lock().unwrap() && mail.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_finished_command_does_not_wait_for_what_it_left_running() {
    let (_, _, _, cx, _dir) = setup(vec![]);
    let started = std::time::Instant::now();
    let out = Shell::default().call(json!({"command":"sleep 20 & echo done"}), cx.clone()).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
    assert!(
        !out.is_error && out.joined_text().starts_with("done\n") && out.joined_text().contains("left a program running"),
        "{}",
        out.joined_text()
    );
    // All of a fast, large output still arrives.
    let out = Shell::default().call(json!({"command":"seq 1 200000 | tail -c 20; exit 0"}), cx).await.unwrap();
    assert!(out.joined_text().ends_with("200000\n"));
}

/// The work tree is `top`; its content is the file `content`, as `cwd`'s tree.
struct FakeTrees(std::path::PathBuf);
#[async_trait::async_trait]
impl otto_tools::checks::Trees for FakeTrees {
    async fn tree(&self, _: &Path) -> Option<(std::path::PathBuf, String)> {
        Some((self.0.clone(), std::fs::read_to_string(self.0.join("content")).ok()?))
    }
}
/// `check` until it is reused (a pass is remembered just after its call returns).
async fn reused(shell: &Shell, check: &serde_json::Value, cx: &ToolCx) -> bool {
    for _ in 0..50 {
        let out = shell.call(check.clone(), cx.clone()).await.unwrap();
        if out.metadata["reused"] == true {
            assert!(!out.is_error && out.joined_text().starts_with("Passed ") && out.joined_text().contains("ran"), "{}", out.joined_text());
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

#[tokio::test]
async fn a_check_that_passed_on_the_same_files_is_not_run_again() {
    let (_, _, _, cx, dir) = setup(vec![]);
    let top = std::fs::canonicalize(dir.path()).unwrap();
    let write = |text: &str| std::fs::write(top.join("content"), text).unwrap();
    write("one");
    let checks = Arc::new(otto_tools::checks::Checks::new(Some(Arc::new(FakeTrees(top.clone())))));
    let shell = Shell::with(Host { checks, ..Host::default() });
    let runs = || std::fs::read_to_string(top.join("runs")).unwrap_or_default().lines().count();
    let check = json!({"command":"echo x >> runs; echo ran","check":"targeted"});
    assert!(reused(&shell, &check, &cx).await);
    let ran = runs();
    assert!(shell.call(check.clone(), cx.clone()).await.unwrap().metadata["reused"] == true && runs() == ran);
    // Without `check`, with `rerun`, or on other files it runs.
    shell.call(json!({"command":"echo x >> runs; echo ran"}), cx.clone()).await.unwrap();
    shell.call(json!({"command":"echo x >> runs; echo ran","check":"targeted","rerun":true}), cx.clone()).await.unwrap();
    write("two");
    assert!(shell.call(check.clone(), cx.clone()).await.unwrap().metadata["reused"].is_null());
    assert_eq!(runs(), ran + 3);
    // Neither a failure nor a pass whose files changed meanwhile counts.
    for command in ["echo ran; exit 1", "echo ran; date +%N%s >> content; echo $$ >> content"] {
        assert!(!reused(&shell, &json!({"command":command,"check":"full"}), &cx).await, "{command}");
    }
    assert!(shell.call(json!({"command":"true","check":"some"}), cx).await.is_err());
}

#[tokio::test]
async fn full_checks_wait_their_turn_and_targeted_ones_do_not() {
    let (_, _, mail, cx, dir) = setup(vec![]);
    let shell = Shell::with(Host::default()).background_after(Duration::from_millis(50));
    let full = |name: &str| json!({"command":format!("until [ -e go ]; do sleep 0.02; done; echo {name} ran"),"check":"full"});
    for name in ["a", "b"] {
        let out = shell.call(full(name), cx.clone()).await.unwrap();
        assert!(out.metadata["queued"].is_null() && out.metadata["background"] == true);
    }
    let out = shell.call(json!({"command":"echo c ran","check":"full"}), cx.clone()).await.unwrap();
    assert!(out.metadata["queued"] == true && out.joined_text().starts_with("Queued job-"), "{}", out.joined_text());
    assert_eq!(shell.call(json!({"command":"echo d","check":"targeted"}), cx.clone()).await.unwrap().joined_text(), "d\n");
    assert!(mail.0.lock().unwrap().is_empty(), "c waits");
    std::fs::write(dir.path().join("go"), "").unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while mail.0.lock().unwrap().len() < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(mail.0.lock().unwrap().iter().any(|m| m.contains("exited with code 0.\nc ran")));
    // The slots are free again.
    assert_eq!(shell.call(json!({"command":"echo e","check":"full"}), cx).await.unwrap().joined_text(), "e\n");
}
