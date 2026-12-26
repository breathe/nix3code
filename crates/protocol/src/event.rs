use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    ProjectAdded {
        project_id: String,
        path: String,
        name: String,
    },
    /// A provider login with its own config directory (see `docs/decisions.md`).
    AccountAdded {
        account_id: String,
        provider: String,
        label: String,
        config_dir: String,
    },
    /// The provider said whether this login is signed in (asked when it is added, after a
    /// sign-in, and when the server starts). Recorded only when the answer changes.
    AccountChecked {
        account_id: String,
        signed_in: bool,
        email: Option<String>,
    },
    /// A login was put in an authorization domain, or (`None`) taken out of every one.
    AccountAssigned {
        account_id: String,
        domain_id: Option<String>,
    },
    /// An authorization domain as it now is, whole: added if new, replaced if not (see
    /// `docs/decisions.md`, "Authorization domains").
    DomainSet {
        domain_id: String,
        name: String,
        /// The directories whose threads belong to it.
        roots: Vec<String>,
        /// The credentials its agents are given, by name.
        #[serde(default)]
        authorities: Vec<crate::DomainAuthority>,
    },
    ThreadCreated {
        thread_id: String,
        project_id: String,
        account_id: String,
        title: String,
        model: String,
        /// The permission/interaction mode (`"plan"`, `"default"`, `"acceptEdits"`, `"auto"`, `"bypassPermissions"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        permission_mode: Option<String>,
        /// The provider's session id, chosen up front so a crash before the first reply can
        /// still be resumed.
        provider_session_id: String,
        /// Extra directories the agent may work in, beside the project's.
        #[serde(default)]
        add_dirs: Vec<String>,
        /// The git worktree made for this thread, where its agent works instead of the
        /// project's own checkout.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree: Option<crate::Worktree>,
        /// Parent thread when this thread was delegated by another thread.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_thread_id: Option<String>,
    },
    /// The thread's permission/interaction mode changed.
    ThreadModeSet {
        thread_id: String,
        permission_mode: String,
    },
    /// The provider assigned or replaced the session id for this thread (for example ACP's
    /// server-chosen `sessionId`).
    SessionBound {
        thread_id: String,
        provider_session_id: String,
    },
    /// A message sent while a turn was running. It waits, and becomes the next turn's message
    /// once the thread is idle.
    MessageQueued {
        /// Only a server-accepted request for a one-shot peer reply.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        review: bool,
        thread_id: String,
        message_id: String,
        text: String,
        /// Server-stamped sender provenance (`None` means the user).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sender: Option<Sender>,
    },
    /// A queued message's text was edited before its turn started.
    MessageEdited {
        thread_id: String,
        message_id: String,
        text: String,
    },
    /// A queued message was moved to 0-based position `index` in the queue.
    MessageReordered {
        thread_id: String,
        message_id: String,
        index: u32,
    },
    /// A queued message left the queue: its turn started, or it was withdrawn.
    MessageUnqueued {
        /// Present on promotion, absent on withdrawal.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        started_turn: Option<String>,
        thread_id: String,
        message_id: String,
    },
    TurnStarted {
        thread_id: String,
        turn_id: String,
        /// Set when the server started this turn to continue one a restart cut short.
        continues: Option<String>,
        /// Set when the agent started this turn itself, with what prompted it (for example a
        /// background command finishing).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<String>,
        /// Server-stamped provenance of whoever prompted this turn (`None` means the user).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sender: Option<Sender>,
    },
    ItemStarted {
        thread_id: String,
        turn_id: String,
        item_id: String,
        kind: ItemKind,
        text: String,
        tool: Option<ToolCall>,
        /// Server-stamped provenance for prompt items (`None` means the user).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sender: Option<Sender>,
    },
    /// Streamed text, persisted in batches.
    ItemTextAppended {
        thread_id: String,
        item_id: String,
        text: String,
    },
    /// The item's final content. `text` and `tool_input`, when present, replace what streamed.
    ItemFinished {
        thread_id: String,
        item_id: String,
        text: Option<String>,
        tool_input: Option<Value>,
        aborted: bool,
    },
    ToolResultRecorded {
        thread_id: String,
        item_id: String,
        content: Value,
        is_error: bool,
    },
    /// An approval the agent is waiting on.
    RequestOpened {
        thread_id: String,
        turn_id: String,
        request_id: String,
        /// The tool-call item it is about, when known.
        item_id: Option<String>,
        tool_name: String,
        input: Value,
        description: Option<String>,
    },
    RequestResolved {
        thread_id: String,
        request_id: String,
        resolution: Resolution,
    },
    TurnEnded {
        thread_id: String,
        turn_id: String,
        outcome: Outcome,
        /// Why it ended this way when the agent didn't say, such as `server_restart`.
        cause: Option<String>,
        error: Option<String>,
        cost_usd: Option<f64>,
    },
    /// What the turn changed in the thread's working directory, captured after it ended.
    TurnCheckpointed {
        thread_id: String,
        turn_id: String,
        checkpoint: crate::Checkpoint,
    },
    /// The thread's title was changed.
    ThreadRenamed { thread_id: String, title: String },
    /// The thread was pinned or unpinned in the sidebar.
    ThreadPinned { thread_id: String, pinned: bool },
    /// The thread was archived or unarchived.
    ThreadArchived { thread_id: String, archived: bool },
    /// The thread was deleted (and its worktree / checkpoint refs cleaned up).
    ThreadDeleted { thread_id: String },
    /// A pending peer-review return notice was cancelled (while queued or after its turn started).
    ReviewCancelled { thread_id: String, binding: String },
    /// The working directory was restored to a turn's checkpoint commit.
    TurnRolledBack {
        thread_id: String,
        target_turn_id: String,
        commit: String,
        /// When true, restored to `before` `target_turn_id` (marking it and later turns rolled
        /// back); when false, restored to `after` `target_turn_id` (marking only later turns).
        to_before: bool,
    },
}

impl Event {
    /// The thread this event belongs to, if any.
    pub fn thread_id(&self) -> Option<&str> {
        use Event::*;
        match self {
            ProjectAdded { .. }
            | AccountAdded { .. }
            | AccountChecked { .. }
            | AccountAssigned { .. }
            | DomainSet { .. } => None,
            ThreadCreated { thread_id, .. }
            | ThreadModeSet { thread_id, .. }
            | SessionBound { thread_id, .. }
            | MessageQueued { thread_id, .. }
            | MessageEdited { thread_id, .. }
            | MessageReordered { thread_id, .. }
            | MessageUnqueued { thread_id, .. }
            | TurnStarted { thread_id, .. }
            | ItemStarted { thread_id, .. }
            | ItemTextAppended { thread_id, .. }
            | ItemFinished { thread_id, .. }
            | ToolResultRecorded { thread_id, .. }
            | RequestOpened { thread_id, .. }
            | RequestResolved { thread_id, .. }
            | TurnEnded { thread_id, .. }
            | TurnCheckpointed { thread_id, .. }
            | ThreadRenamed { thread_id, .. }
            | ThreadPinned { thread_id, .. }
            | ThreadArchived { thread_id, .. }
            | ThreadDeleted { thread_id, .. }
            | ReviewCancelled { thread_id, .. }
            | TurnRolledBack { thread_id, .. } => Some(thread_id),
        }
    }

    /// The snake_case name stored in the log's `type` column.
    pub fn kind(&self) -> &'static str {
        use Event::*;
        match self {
            ProjectAdded { .. } => "project_added",
            AccountAdded { .. } => "account_added",
            AccountChecked { .. } => "account_checked",
            AccountAssigned { .. } => "account_assigned",
            DomainSet { .. } => "domain_set",
            ThreadCreated { .. } => "thread_created",
            ThreadModeSet { .. } => "thread_mode_set",
            SessionBound { .. } => "session_bound",
            MessageQueued { .. } => "message_queued",
            MessageEdited { .. } => "message_edited",
            MessageReordered { .. } => "message_reordered",
            MessageUnqueued { .. } => "message_unqueued",
            TurnStarted { .. } => "turn_started",
            ItemStarted { .. } => "item_started",
            ItemTextAppended { .. } => "item_text_appended",
            ItemFinished { .. } => "item_finished",
            ToolResultRecorded { .. } => "tool_result_recorded",
            RequestOpened { .. } => "request_opened",
            RequestResolved { .. } => "request_resolved",
            TurnEnded { .. } => "turn_ended",
            TurnCheckpointed { .. } => "turn_checkpointed",
            ThreadRenamed { .. } => "thread_renamed",
            ThreadPinned { .. } => "thread_pinned",
            ThreadArchived { .. } => "thread_archived",
            ThreadDeleted { .. } => "thread_deleted",
            ReviewCancelled { .. } => "review_cancelled",
            TurnRolledBack { .. } => "turn_rolled_back",
        }
    }
}

/// Server-stamped provenance of a prompt, queued message, or turn.
/// Never trusted from message content; stamped by `nc-server` from the authenticated caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Sender {
    User,
    Agent { thread_id: String, title: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    UserText,
    AssistantText,
    Thinking,
    ToolCall,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub tool_use_id: String,
    pub name: String,
    pub input: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Completed,
    Interrupted,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Resolution {
    Allowed,
    Denied,
    /// The agent withdrew it, or its process went away.
    Expired,
}

/// Shared lifecycle for the receipt table and the live sidebar.
pub enum ReviewChange<'a> {
    Requested {
        caller: &'a str,
        reviewer: &'a str,
        message: &'a str,
    },
    Bind {
        reviewer: &'a str,
        from: &'a str,
        to: Option<&'a str>,
    },
    CancelThread(&'a str),
}

impl Event {
    pub fn review_change(&self) -> Option<ReviewChange<'_>> {
        use ReviewChange::*;
        Some(match self {
            Self::MessageQueued {
                review: true,
                thread_id,
                message_id,
                sender:
                    Some(Sender::Agent {
                        thread_id: caller, ..
                    }),
                ..
            } => Requested {
                caller,
                reviewer: thread_id,
                message: message_id,
            },
            Self::MessageUnqueued {
                thread_id,
                message_id,
                started_turn,
            } => Bind {
                reviewer: thread_id,
                from: message_id,
                to: started_turn.as_deref(),
            },
            Self::MessageEdited {
                thread_id,
                message_id,
                ..
            } => Bind {
                reviewer: thread_id,
                from: message_id,
                to: None,
            },
            Self::TurnStarted {
                thread_id,
                turn_id,
                continues: Some(prev),
                ..
            } => Bind {
                reviewer: thread_id,
                from: prev,
                to: Some(turn_id),
            },
            Self::TurnEnded {
                thread_id,
                turn_id,
                cause,
                ..
            } if !matches!(cause.as_deref(), Some("server_restart" | "server_shutdown")) => Bind {
                reviewer: thread_id,
                from: turn_id,
                to: None,
            },
            Self::ReviewCancelled { thread_id, binding } => Bind {
                reviewer: thread_id,
                from: binding,
                to: None,
            },
            Self::ThreadDeleted { thread_id }
            | Self::ThreadArchived {
                thread_id,
                archived: true,
            }
            | Self::ThreadModeSet { thread_id, .. } => CancelThread(thread_id),
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_matches_the_serde_tag() {
        let e = Event::TurnStarted {
            thread_id: "t".into(),
            turn_id: "u".into(),
            continues: None,
            origin: None,
            sender: None,
        };
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["type"], e.kind());
    }
}
