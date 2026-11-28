//! What the adapter tells its owner, normalized from the wire.

use serde::Serialize;
use serde_json::Value;

/// A content block of an assistant message. Upserts are keyed by this.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct BlockKey {
    pub message_id: String,
    pub index: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Block {
    Text {
        text: String,
    },
    Thinking {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    /// A block type the adapter doesn't model (for example redacted thinking).
    Other {
        raw: Value,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeltaKind {
    Text,
    Thinking,
    ToolInput,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PermissionRequest {
    /// The CLI's control request id; answer with [`crate::Session::respond`].
    pub id: String,
    pub tool_name: String,
    pub tool_use_id: Option<String>,
    pub input: Value,
    /// The CLI's short summary of the call, such as the file name for `Write`.
    pub description: Option<String>,
    pub suggestions: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Completed,
    Interrupted,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TurnEnd {
    pub session_id: String,
    pub outcome: Outcome,
    /// The final text on success, or the error message on failure.
    pub result: Option<String>,
    pub errors: Vec<String>,
    pub cost_usd: Option<f64>,
    pub duration_ms: Option<u64>,
    pub num_turns: Option<u64>,
    /// Tool calls refused during the turn, as the CLI reports them.
    pub denials: Vec<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// Sent at the start of every turn.
    Init {
        session_id: String,
        model: Option<String>,
        cwd: Option<String>,
        version: Option<String>,
        capabilities: Vec<String>,
    },
    BlockStarted {
        key: BlockKey,
        parent_tool_use_id: Option<String>,
        block: Block,
    },
    Delta {
        key: BlockKey,
        kind: DeltaKind,
        text: String,
    },
    /// The block's final content. May come more than once for a key; the last one wins.
    BlockDone {
        key: BlockKey,
        parent_tool_use_id: Option<String>,
        block: Block,
        aborted: bool,
    },
    ToolResult {
        tool_use_id: String,
        parent_tool_use_id: Option<String>,
        content: Value,
        is_error: bool,
    },
    PermissionRequest(PermissionRequest),
    /// The CLI withdrew a permission request it had sent; don't answer it.
    PermissionWithdrawn {
        id: String,
    },
    /// A background task (a command the model left running) finished. When no turn is running
    /// the CLI then starts one by itself to tell the model.
    TaskNotification {
        summary: String,
    },
    TurnEnded(TurnEnd),
    /// The process is gone (stdout closed). Always the last event.
    Exited {
        code: Option<i32>,
        stderr_tail: Vec<String>,
    },
}
