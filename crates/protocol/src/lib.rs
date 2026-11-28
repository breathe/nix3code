//! nix-code's domain events and the snapshot types built from them.
//!
//! Events are the only thing written; every table and every client view is a fold over them.
//! Thread-scoped events carry their `thread_id` so the log can be filtered per thread.

mod event;
mod model;

pub use event::{Event, ItemKind, Outcome, Resolution, ToolCall};
pub use model::{
    Account, Item, ItemStatus, Project, Request, RequestStatus, Shell, Thread, ThreadDetail,
    ThreadStatus, Turn, TurnStatus,
};

/// An event as stored: its position in the log and when it was written (unix ms).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Stored {
    pub seq: u64,
    pub at: i64,
    pub event: Event,
}
