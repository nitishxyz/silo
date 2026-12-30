//! What a session still has under way beyond its turn (`session.work`), and stopping all of it (`session.stop`).
use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use otto_proto::{SessionInfo, SessionStopped, SessionWork};

use crate::{Error, Result, Runtime};

/// How long a stop waits for what it cancelled to end.
const STOP_WAIT: Duration = Duration::from_secs(10);

#[derive(Default)]
pub(crate) struct Tracker {
    /// Reports on their way into a session's outbox, whose wake has not been sent yet.
    arriving: Mutex<HashMap<String, usize>>,
    /// How often each session was stopped (`session.stop`).
    stops: Mutex<HashMap<String, u64>>,
}

/// A report on its way to `session`, until dropped. Taken before its sender counts as done, and dropped after the
/// wake, so the session never looks finished in between.
pub(crate) struct Arriving {
    runtime: Runtime,
    session: String,
}
impl Drop for Arriving {
    fn drop(&mut self) {
        let mut arriving = self.runtime.0.work.arriving.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(n) = arriving.get_mut(&self.session) {
            *n -= 1;
            if *n == 0 {
                arriving.remove(&self.session);
            }
        }
    }
}

impl Runtime {
    pub(crate) fn arriving(&self, session: &str) -> Arriving {
        *self.0.work.arriving.lock().unwrap_or_else(PoisonError::into_inner).entry(session.to_owned()).or_default() += 1;
        Arriving { runtime: self.clone(), session: session.to_owned() }
    }
    /// Session `id`, then its sub-agents.
    pub(crate) async fn family(&self, id: &str) -> Result<Vec<String>> {
        let mut ids = vec![id.to_owned()];
        self.db(move |s| {
            let mut at = 0;
            while at < ids.len() {
                let children = s.children(&ids[at])?;
                ids.extend(children.into_iter().filter(crate::subagents::subagent).map(|c| c.id));
                at += 1;
            }
            Ok(ids)
        })
        .await
    }
    /// A turn of session `id` runs or is about to start.
    async fn occupied(&self, id: &str) -> bool {
        // In this order: a report's wake marks the session busy before the report stops counting as arriving.
        if self.0.work.arriving.lock().unwrap_or_else(PoisonError::into_inner).contains_key(id) {
            return true;
        }
        self.0.actors.lock().await.get(id).is_some_and(|h| !h.tx.is_closed() && *h.busy.lock().unwrap_or_else(PoisonError::into_inner))
    }
    async fn stored_info(&self, id: &str) -> Result<SessionInfo> {
        let id = id.to_owned();
        self.db(move |s| {
            let row = s.session(&id)?.ok_or(Error::Closed)?;
            crate::runtime::info(s, row)
        })
        .await
    }
    async fn last_seq(&self, id: &str) -> Result<i64> {
        let id = id.to_owned();
        self.db(move |s| Ok(s.session(&id)?.ok_or(Error::Closed)?.last_seq)).await
    }
    /// What session `id` still has under way (`session.work`).
    pub async fn session_work(&self, id: &str) -> Result<SessionWork> {
        self.session(id).await?;
        let before = self.last_seq(id).await?;
        let ids = self.family(id).await?;
        // Senders before receivers (jobs, sub-agents, the session): one that ends meanwhile shows at its receiver.
        let mut jobs = Vec::new();
        for id in &ids {
            jobs.extend(self.list_jobs_of(id).await.into_iter().filter(|j| !j.completed && !j.service));
        }
        let mut subagents = Vec::new();
        for child in &ids[1..] {
            if self.occupied(child).await {
                subagents.push(self.stored_info(child).await?);
            }
        }
        let occupied = self.occupied(id).await;
        let stops = self.0.work.stops.lock().unwrap_or_else(PoisonError::into_inner).get(id).copied().unwrap_or_default();
        let last_seq = self.last_seq(id).await?;
        // It moved on while this looked, and may have started more.
        Ok(SessionWork { busy: occupied || last_seq != before, jobs, subagents, stops, last_seq })
    }
    /// Cancel session `id`'s turn and stop its sub-agents, background commands and services, without starting a
    /// turn; returns once they ended (`session.stop`).
    pub async fn stop_session(&self, id: &str) -> Result<SessionStopped> {
        self.session(id).await?;
        // First: whoever sees the work gone also sees that it was stopped.
        *self.0.work.stops.lock().unwrap_or_else(PoisonError::into_inner).entry(id.to_owned()).or_default() += 1;
        let mut stopped = SessionStopped::default();
        self.cancel(id).await?;
        let deadline = tokio::time::Instant::now() + STOP_WAIT;
        loop {
            let ids = self.family(id).await?;
            let mut busy = false;
            for each in &ids {
                if !self.occupied(each).await {
                    continue;
                }
                busy = true;
                if each != id && !stopped.subagents.iter().any(|s| s.id == *each) {
                    stopped.subagents.push(self.stored_info(each).await?);
                }
                self.cancel_child(each).await?;
            }
            // Each round: a call the cancel caught may still have started one.
            stopped.jobs.extend(self.jobs().stop(&ids, false).await.into_iter().map(crate::runtime::job_info));
            if !busy {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                tracing::warn!(session = %id, "a stopped session is still ending");
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        for child in &stopped.subagents {
            let text = format!("Sub-agent \"{}\" (child {}) was stopped before it finished; it sent no report.", child.title, child.id);
            self.note(id.to_owned(), text).await?;
        }
        Ok(stopped)
    }
}
