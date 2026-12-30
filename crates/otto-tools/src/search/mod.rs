//! Content search for the `search` and `glob` tools.
//!
//! Every search lists the files afresh ([`walk`]) and reads what it reports from disk. In a git work tree an
//! [`index`] built on fff's bigram filter lets it skip files that can't match, but only those whose stamp (inode,
//! size, mtime, ctime) is still the one indexed. Nothing here depends on file watchers, so a write, edit or delete
//! that finished before the search started is always seen.

pub(crate) mod engine;
pub(crate) mod index;
pub(crate) mod query;
pub(crate) mod walk;

use std::time::Instant;
use tokio_util::sync::CancellationToken;

/// When a search has to stop: cancelled, or out of time.
#[derive(Clone)]
pub(crate) struct Stop {
    pub cancel: CancellationToken,
    pub deadline: Option<Instant>,
}
impl Stop {
    pub fn expired(&self) -> bool {
        self.deadline.is_some_and(|d| Instant::now() >= d)
    }
    pub fn now(&self) -> bool {
        self.cancel.is_cancelled() || self.expired()
    }
}

/// Threads for one walk or search. They end with it.
pub(crate) fn threads() -> usize {
    std::thread::available_parallelism().map_or(4, std::num::NonZero::get).min(8)
}
