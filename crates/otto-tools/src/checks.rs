//! Checks (`shell`'s `check`): test suites, typechecks, lints. A full one waits its turn, so many agents don't slow
//! each other down, and one that passed on exactly the same files isn't run again, whichever session ran it.
use crate::{ToolError, ToolOutput};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Full checks running at once, over all sessions.
const SLOTS: usize = 2;
/// How long a pass counts: a check may depend on more than files (a database, the date).
const FRESH: Duration = Duration::from_secs(6 * 3600);
const KEPT: usize = 256;
/// How much of its output a reused pass shows.
const TAIL: usize = 2000;

/// The files a check ran on.
#[async_trait::async_trait]
pub trait Trees: Send + Sync {
    /// The work tree `cwd` is in: its top level and an id of its content (tracked and untracked files, ignored ones
    /// left out). `None`: unknown, so nothing is reused.
    async fn tree(&self, cwd: &Path) -> Option<(PathBuf, String)>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// What covers a change: runs at once.
    Targeted,
    /// A whole suite: waits for a slot.
    Full,
}
impl Kind {
    pub(crate) fn of(input: &Value) -> Result<Option<Self>, ToolError> {
        match input.get("check").and_then(Value::as_str) {
            None => Ok(None),
            Some("targeted") => Ok(Some(Self::Targeted)),
            Some("full") => Ok(Some(Self::Full)),
            Some(_) => Err(ToolError::invalid("check must be targeted or full")),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    tree: String,
    /// Where in the work tree it ran.
    dir: PathBuf,
    command: String,
}
struct Passed {
    at: Instant,
    took: Duration,
    top: PathBuf,
    output: String,
}

pub struct Checks {
    trees: Option<Arc<dyn Trees>>,
    slots: Arc<Semaphore>,
    passed: Mutex<HashMap<Key, Passed>>,
}
impl Default for Checks {
    fn default() -> Self {
        Self::new(None)
    }
}
impl Checks {
    #[must_use]
    pub fn new(trees: Option<Arc<dyn Trees>>) -> Self {
        Self { trees, slots: Arc::new(Semaphore::new(SLOTS)), passed: Mutex::default() }
    }
    /// A slot for a full check, when one is free now.
    pub(crate) fn slot(&self) -> Option<OwnedSemaphorePermit> {
        self.slots.clone().try_acquire_owned().ok()
    }
    /// The next free slot, first come first served.
    pub(crate) async fn wait(&self) -> Result<OwnedSemaphorePermit, ToolError> {
        self.slots.clone().acquire_owned().await.map_err(|_| ToolError::failed("The check queue closed"))
    }
    /// `command` about to run in `cwd` on the files as they are now.
    pub(crate) async fn begin(self: &Arc<Self>, command: &str, cwd: &Path) -> Check {
        let key = self.key(command, cwd).await;
        Check { checks: self.clone(), command: command.to_owned(), cwd: cwd.to_owned(), key, started: Instant::now(), slot: None }
    }
    async fn key(&self, command: &str, cwd: &Path) -> Option<(Key, PathBuf)> {
        let (top, tree) = self.trees.as_ref()?.tree(cwd).await?;
        let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_owned());
        let dir = real(cwd).strip_prefix(real(&top)).ok()?.to_owned();
        Some((Key { tree, dir, command: command.to_owned() }, top))
    }
}

/// One check, from before it runs until it ends.
pub(crate) struct Check {
    checks: Arc<Checks>,
    command: String,
    cwd: PathBuf,
    key: Option<(Key, PathBuf)>,
    started: Instant,
    /// Held while a full check runs.
    pub(crate) slot: Option<OwnedSemaphorePermit>,
}
impl Check {
    /// What this check returns when it already passed on these files.
    pub(crate) fn reused(&self) -> Option<ToolOutput> {
        let (key, _) = self.key.as_ref()?;
        let passed = self.checks.passed.lock().unwrap_or_else(PoisonError::into_inner);
        let pass = passed.get(key).filter(|p| p.at.elapsed() < FRESH)?;
        let text = format!(
            "Passed {} ago on exactly these files (in {}, {} s), so it was not run again; rerun:true runs it anyway.\n{}",
            ago(pass.at.elapsed()),
            pass.top.display(),
            pass.took.as_secs(),
            pass.output
        );
        Some(ToolOutput::text(text).with_metadata(json!({"exit_code": 0, "reused": true})))
    }
    /// It exited with code 0: remembered, unless files changed while it ran. Its slot is free at once.
    pub(crate) fn passed(mut self, output: &str) {
        self.slot = None;
        let Some((key, top)) = self.key.take() else { return };
        let took = self.started.elapsed();
        let mut from = output.len().saturating_sub(TAIL);
        while !output.is_char_boundary(from) {
            from += 1;
        }
        let output = output[from..].to_owned();
        tokio::spawn(async move {
            if self.checks.key(&self.command, &self.cwd).await.is_none_or(|(now, _)| now != key) {
                return;
            }
            let mut passed = self.checks.passed.lock().unwrap_or_else(PoisonError::into_inner);
            passed.retain(|_, p| p.at.elapsed() < FRESH);
            if passed.len() >= KEPT
                && let Some(oldest) = passed.iter().min_by_key(|(_, p)| p.at).map(|(k, _)| k.clone())
            {
                passed.remove(&oldest);
            }
            passed.insert(key, Passed { at: Instant::now(), took, top, output });
        });
    }
}

fn ago(time: Duration) -> String {
    match time.as_secs() {
        s @ 0..60 => format!("{s} s"),
        s @ 60..3600 => format!("{} min", s / 60),
        s => format!("{} h {} min", s / 3600, s % 3600 / 60),
    }
}
