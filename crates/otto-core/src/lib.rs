//! Shared durable agent runtime for local and server clients.
pub mod agents;
mod approvals;
mod auth_watch;
pub mod commands;
mod compaction;
mod deltas;
mod hooks;
mod legacy;
mod mailbox;
mod polish;
mod prepared;
mod prompt;
mod recovery;
mod runtime;
mod session;
pub mod skills;
mod snapshot;
mod spills;
mod step;
mod subagents;
mod title;
mod tools;
mod transfer;
mod unavailable;
mod undo;
mod usage;
mod work;
pub use otto_tools::attachments;
pub use runtime::*;
pub use session::{QuestionReply, SessionHandle};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Store(#[from] otto_store::Error),
    #[error(transparent)]
    Model(#[from] otto_llm::LlmError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Invalid(String),
    #[error("session actor stopped")]
    Closed,
}
pub type Result<T> = std::result::Result<T, Error>;
pub(crate) fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}
