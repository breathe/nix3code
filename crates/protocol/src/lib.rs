//! nix3code's domain events and the snapshot types built from them.
//!
//! Events are the only thing written; every table and every client view is a fold over them.
//! Thread-scoped events carry their `thread_id` so the log can be filtered per thread.

mod event;
mod fold;
mod model;
pub mod wire;

pub use event::{Event, ItemKind, Outcome, Resolution, ReviewChange, Sender, ToolCall};
pub use model::{
    Account, Change, Checkpoint, Domain, DomainAuthority, FileChange, Item, ItemStatus,
    PendingReview, Project, QueuedMessage, Request, RequestStatus, Shell, Thread, ThreadDetail,
    ThreadStatus, Turn, TurnStatus, Worktree,
};

/// Streamed text that is not yet in the log: it reaches the log in batches as
/// `ItemTextAppended`. Clients show it right away and drop it once the log catches up.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Delta {
    pub thread_id: String,
    pub item_id: String,
    pub text: String,
}

/// An event as stored: its position in the log and when it was written (unix ms).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Stored {
    pub seq: u64,
    pub at: i64,
    pub event: Event,
}
