//! The tool model (docs/OTTO.md §5): the [`Tool`] trait, specs with effects
//! and presentations, outputs, and [`ToolSource`]s (builtin, silo, MCP, ext).

pub mod attachments;
pub mod builtin;
pub mod checks;
pub mod complete;
pub mod html;
pub mod images;
pub mod jobs;
pub mod output;
pub mod policy;
pub mod registry;
mod search;
pub mod spec;
pub mod studio;

pub use spec::{
    Approver, CallMode, Effects, Loading, Mailbox, OutputPart, Presentation, Progress, ProjectSources, Source, Tool, ToolCx, ToolError,
    ToolErrorKind, ToolOutput, ToolSource, ToolSpec, Truncation,
};
