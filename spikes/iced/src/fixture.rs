//! Realistic 10,000-item `nc_protocol::ThreadDetail` fixture generator using the real
//! production protocol and `nc-client` view models.

use nc_protocol::{
    Change, Checkpoint, FileChange, Item, ItemKind, ItemStatus, Project, Shell, Thread,
    ThreadDetail, ThreadStatus, ToolCall, Turn, TurnStatus,
};
use serde_json::json;

/// Build a realistic `Shell` + `ThreadDetail` with `item_count` items (4 items per turn:
/// user prompt, thinking block, tool call with unified diff result, rich Markdown reply).
pub fn build_thread_fixture(item_count: usize) -> (Shell, ThreadDetail) {
    let turns_count = (item_count / 4).max(1);
    let mut turns = Vec::with_capacity(turns_count);
    let mut items = Vec::with_capacity(turns_count * 4);
    let mut ordinal = 0u32;

    for t in 0..turns_count {
        let turn_id = format!("turn-{t:05}");
        let is_last = t + 1 == turns_count;
        turns.push(Turn {
            id: turn_id.clone(),
            ordinal: (t + 1) as u32,
            status: if is_last {
                TurnStatus::Running
            } else {
                TurnStatus::Completed
            },
            continues: None,
            origin: None,
            cause: None,
            error: None,
            cost_usd: if is_last { None } else { Some(0.0042) },
            started_at: 1_700_000_000_000 + (t as i64) * 5_000,
            ended_at: if is_last {
                None
            } else {
                Some(1_700_000_004_000 + (t as i64) * 5_000)
            },
            checkpoint: if is_last {
                None
            } else {
                Some(Checkpoint {
                    before: Some(format!("{t:040x}")),
                    after: format!("{:040x}", t + 1),
                    files: vec![FileChange {
                        path: format!("crates/server/src/mod_{}.rs", t % 20),
                        old_path: None,
                        change: Change::Modified,
                        added: Some(4),
                        removed: Some(2),
                    }],
                })
            },
            rolled_back: false,
        });

        // 1. User message (short or medium)
        ordinal += 1;
        items.push(Item {
            id: format!("item-{ordinal:06}"),
            turn_id: turn_id.clone(),
            ordinal,
            kind: ItemKind::UserText,
            status: ItemStatus::Done,
            text: format!(
                "Turn #{t}: inspect `crates/server/src/mod_{}.rs` and tighten error handling for edge case {}.",
                t % 20,
                t
            ),
            tool: None,
            result: None,
            is_error: false,
        });

        // 2. Thinking block (variable length)
        ordinal += 1;
        let thinking = match t % 3 {
            0 => format!("Checking call sites for module {} before editing.", t % 20),
            1 => format!(
                "Turn {t}: need to preserve backward compatibility with older client frames.\n\
                 - Verify serde defaults\n\
                 - Keep SQLite fold deterministic\n\
                 - Avoid holding mutex across await"
            ),
            _ => format!(
                "Tracing scroll anchor invariants for turn {t} across variable-height items."
            ),
        };
        items.push(Item {
            id: format!("item-{ordinal:06}"),
            turn_id: turn_id.clone(),
            ordinal,
            kind: ItemKind::Thinking,
            status: ItemStatus::Done,
            text: thinking,
            tool: None,
            result: None,
            is_error: false,
        });

        // 3. Tool call with unified diff output
        ordinal += 1;
        let diff_patch = format!(
            "diff --git a/crates/server/src/mod_{m}.rs b/crates/server/src/mod_{m}.rs\n\
             --- a/crates/server/src/mod_{m}.rs\n\
             +++ b/crates/server/src/mod_{m}.rs\n\
             @@ -{line},5 +{line},7 @@ pub fn handle_{t}(input: &str) -> Result<usize> {{\n\
              \x20    let trimmed = input.trim();\n\
             -    Ok(trimmed.len())\n\
             +    if trimmed.is_empty() {{\n\
             +        return Err(Error::Invalid(\"empty input\".into()));\n\
             +    }}\n\
             +    Ok(trimmed.chars().count())\n\
              }}",
            m = t % 20,
            line = 10 + (t % 90)
        );
        items.push(Item {
            id: format!("item-{ordinal:06}"),
            turn_id: turn_id.clone(),
            ordinal,
            kind: ItemKind::ToolCall,
            status: ItemStatus::Done,
            text: String::new(),
            tool: Some(ToolCall {
                tool_use_id: format!("toolu_{t:05}"),
                name: if t % 2 == 0 { "Edit" } else { "Bash" }.into(),
                input: if t % 2 == 0 {
                    json!({
                        "file_path": format!("crates/server/src/mod_{}.rs", t % 20),
                        "old_string": "Ok(trimmed.len())",
                        "new_string": "Ok(trimmed.chars().count())"
                    })
                } else {
                    json!({ "command": format!("cargo test -p nc-server -- mod_{}", t % 20) })
                },
            }),
            result: Some(json!(diff_patch)),
            is_error: t % 37 == 0,
        });

        // 4. Rich variable-height Markdown assistant message
        ordinal += 1;
        let md = match t % 4 {
            0 => format!(
                "### Updated `mod_{m}.rs` (turn {t})\n\n\
                 Applied the validation fix and ran unit tests:\n\n\
                 - Rejected empty input with `Error::Invalid`\n\
                 - Counted Unicode scalar values instead of raw bytes\n\n\
                 ```rust\n\
                 pub fn handle_{t}(input: &str) -> Result<usize> {{\n\
                     let trimmed = input.trim();\n\
                     if trimmed.is_empty() {{ return Err(Error::Invalid(\"empty\".into())); }}\n\
                     Ok(trimmed.chars().count())\n\
                 }}\n\
                 ```",
                m = t % 20
            ),
            1 => format!(
                "Verified **turn {t}** with `proptest` (128 cases, 0 regressions).\n\n\
                 | Check | Status | Time |\n\
                 | --- | --- | --- |\n\
                 | `fmt` | ok | 0.4s |\n\
                 | `clippy` | ok | 1.2s |\n\
                 | `tests` | ok | 0.6s |"
            ),
            2 => format!(
                "Turn {t} summary: no behavioral regressions observed. See `crates/server/src/mod_{}.rs`.",
                t % 20
            ),
            _ => format!(
                "> Note on turn {t}: keeping the lock scope tight prevents `Send` failures across `.await`.\n\n\
                 1. Snapshot state under mutex.\n\
                 2. Drop guard before awaiting I/O.\n\
                 3. Re-check invariants on completion.\n\n\
                 All checks for `mod_{}` are green.",
                t % 20
            ),
        };
        items.push(Item {
            id: format!("item-{ordinal:06}"),
            turn_id: turn_id.clone(),
            ordinal,
            kind: ItemKind::AssistantText,
            status: if is_last {
                ItemStatus::Streaming
            } else {
                ItemStatus::Done
            },
            text: md,
            tool: None,
            result: None,
            is_error: false,
        });
    }

    let thread = Thread {
        id: "thread-10k".into(),
        project_id: "proj-1".into(),
        account_id: "acc-1".into(),
        title: format!("Spike 10k timeline ({} items)", items.len()),
        model: "claude-sonnet-4-6".into(),
        permission_mode: "default".into(),
        provider_session_id: "sess-1".into(),
        add_dirs: vec![],
        worktree: None,
        pinned: true,
        archived: false,
        status: ThreadStatus::Running,
        active_turn_id: Some(format!("turn-{:05}", turns_count - 1)),
        pending_requests: 0,
        last_seq: items.len() as u64,
        created_at: 1_700_000_000_000,
        updated_at: 1_700_000_000_000 + (turns_count as i64) * 5_000,
    };

    let shell = Shell {
        seq: thread.last_seq,
        projects: vec![Project {
            id: "proj-1".into(),
            path: "/home/ncohen/software/oss/nix3code".into(),
            name: "nix3code".into(),
        }],
        accounts: vec![nc_protocol::Account {
            id: "acc-1".into(),
            provider: "claude".into(),
            label: "personal".into(),
            config_dir: "/tmp/acc".into(),
            signed_in: Some(true),
            email: Some("me@example.com".into()),
            domain_id: None,
        }],
        domains: vec![],
        threads: vec![thread.clone()],
    };

    let detail = ThreadDetail {
        thread,
        turns,
        items,
        requests: vec![],
        queued: vec![],
    };

    (shell, detail)
}
