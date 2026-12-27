//! Thread discovery, peer messaging, child delegation, and interactive secret MCP tools.

use std::time::Duration;

use serde_json::{Value, json};

use crate::engine::Engine;

/// Default user wait timeout for `request_secret`.
const SECRET_TIMEOUT: Duration = Duration::from_secs(300);

pub(super) fn operation_for(name: &str) -> Option<&'static str> {
    match name {
        "thread_list" => Some("mcp.thread.list"),
        "thread_search" => Some("mcp.thread.search"),
        "thread_read" => Some("mcp.thread.read"),
        "thread_send" => Some("mcp.thread.send"),
        "review_cancel" => Some("mcp.review.cancel"),
        "thread_set_title" => Some("mcp.thread.title"),
        "usage_summary" => Some("mcp.usage"),
        "delegate_task" => Some("mcp.delegate"),
        "task_status" => Some("mcp.task.status"),
        "task_cancel" => Some("mcp.task.cancel"),
        "schedule_task" => Some("mcp.schedule.create"),
        "schedule_list" => Some("mcp.schedule.list"),
        "schedule_cancel" => Some("mcp.schedule.cancel"),
        "request_secret" => Some("mcp.secret.request"),
        _ => None,
    }
}

pub(super) async fn dispatch(
    e: &Engine,
    caller_thread: &str,
    pinned_domain: Option<&str>,
    name: &str,
    args: Value,
) -> Option<Result<Value, String>> {
    match name {
        "thread_list" => Some(dispatch_thread_list(e, caller_thread, args)),
        "thread_search" => Some(dispatch_thread_search(e, caller_thread, args)),
        "thread_read" => Some(dispatch_thread_read(e, caller_thread, args)),
        "thread_send" => Some(dispatch_thread_send(e, caller_thread, args).await),
        "review_cancel" => Some(dispatch_review_cancel(
            e,
            caller_thread,
            pinned_domain,
            args,
        )),
        "thread_set_title" => Some(dispatch_thread_set_title(e, caller_thread, args)),
        "usage_summary" => Some(dispatch_usage_summary(
            e,
            caller_thread,
            pinned_domain,
            args,
        )),
        "delegate_task" => Some(dispatch_delegate_task(e, caller_thread, args).await),
        "task_status" => Some(dispatch_task_status(e, caller_thread, args)),
        "task_cancel" => Some(dispatch_task_cancel(e, caller_thread, pinned_domain, args).await),
        "schedule_task" => Some(dispatch_schedule_task(
            e,
            caller_thread,
            pinned_domain,
            args,
        )),
        "schedule_list" => Some(dispatch_schedule_list(
            e,
            caller_thread,
            pinned_domain,
            args,
        )),
        "schedule_cancel" => Some(dispatch_schedule_cancel(
            e,
            caller_thread,
            pinned_domain,
            args,
        )),
        "request_secret" => Some(dispatch_request_secret(e, caller_thread, args).await),
        _ => None,
    }
}

fn dispatch_thread_list(e: &Engine, caller_thread: &str, args: Value) -> Result<Value, String> {
    let project_id = args["project_id"].as_str();
    let parent_thread_id = args["parent_thread_id"].as_str();
    let include_archived = args["include_archived"].as_bool().unwrap_or(false);
    let limit = args["limit"].as_u64().unwrap_or(50) as usize;
    let threads = e
        .list_threads_in_domain(
            caller_thread,
            project_id,
            parent_thread_id,
            include_archived,
            limit,
        )
        .map_err(|err| err.to_string())?;
    Ok(json!({ "threads": threads }))
}

fn dispatch_thread_search(e: &Engine, caller_thread: &str, args: Value) -> Result<Value, String> {
    let query = args["query"].as_str().unwrap_or("");
    let limit = args["limit"].as_u64().unwrap_or(20) as usize;
    let hits = e
        .search_threads_in_domain(caller_thread, query, limit)
        .map_err(|err| err.to_string())?;
    Ok(json!({ "threads": hits }))
}

fn dispatch_thread_read(e: &Engine, caller_thread: &str, args: Value) -> Result<Value, String> {
    let target = args["thread_id"].as_str().unwrap_or(caller_thread);
    let limit = args["limit"].as_u64().map(|n| n as usize);
    let view = args["view"].as_str().unwrap_or("raw");
    let mut detail = e
        .read_thread_for_agent(caller_thread, target)
        .map_err(|err| err.to_string())?;
    match view {
        "raw" => {
            if let Some(lim) = limit
                && detail.items.len() > lim
            {
                let start = detail.items.len() - lim;
                detail.items.drain(..start);
            }
            serde_json::to_value(detail).map_err(|err| err.to_string())
        }
        "messages" | "activity" => {
            let include_tools = view == "activity";
            let mut entries: Vec<Value> = detail
                .items
                .iter()
                .filter(|i| match i.kind {
                    nc_protocol::ItemKind::UserText | nc_protocol::ItemKind::AssistantText => true,
                    nc_protocol::ItemKind::ToolCall => include_tools,
                    nc_protocol::ItemKind::Thinking => false,
                })
                .map(|i| match i.kind {
                    nc_protocol::ItemKind::UserText => json!({
                        "id": i.id,
                        "turn_id": i.turn_id,
                        "kind": "user",
                        "sender": i.sender,
                        "text": i.text,
                    }),
                    nc_protocol::ItemKind::AssistantText => json!({
                        "id": i.id,
                        "turn_id": i.turn_id,
                        "kind": "assistant",
                        "text": i.text,
                    }),
                    nc_protocol::ItemKind::ToolCall => json!({
                        "id": i.id,
                        "turn_id": i.turn_id,
                        "kind": "tool",
                        "tool": i.tool.as_ref().map(|t| &t.name),
                        "is_error": i.is_error,
                    }),
                    nc_protocol::ItemKind::Thinking => Value::Null,
                })
                .collect();
            if let Some(lim) = limit
                && entries.len() > lim
            {
                let start = entries.len() - lim;
                entries.drain(..start);
            }
            Ok(json!({
                "thread": {
                    "id": detail.thread.id,
                    "title": detail.thread.title,
                    "status": detail.thread.status,
                    "permission_mode": detail.thread.permission_mode,
                    "parent_thread_id": detail.thread.parent_thread_id,
                    "pending_requests": detail.thread.pending_requests,
                },
                "view": view,
                "items": entries,
            }))
        }
        other => Err(format!(
            "unsupported thread_read view {other:?} (expected messages, activity, or raw)"
        )),
    }
}

async fn dispatch_thread_send(
    e: &Engine,
    caller_thread: &str,
    args: Value,
) -> Result<Value, String> {
    let target = args["thread_id"]
        .as_str()
        .ok_or_else(|| "missing thread_id".to_owned())?;
    let message = args["message"]
        .as_str()
        .ok_or_else(|| "missing message".to_owned())?;
    let mode = args["mode"].as_str().unwrap_or("auto");
    let client_request_id = args["client_request_id"].as_str();
    let receipt = match args.get("notify_on_completion") {
        Some(Value::Bool(true)) if mode == "queue" => e.queue_review(
            caller_thread,
            target,
            message,
            client_request_id.unwrap_or_default(),
        ),
        Some(Value::Bool(true)) => {
            return Err("notify_on_completion requires queue mode".into());
        }
        None | Some(Value::Bool(false)) => {
            e.send_to_thread(caller_thread, target, message, mode, client_request_id)
                .await
        }
        _ => return Err("notify_on_completion must be boolean".into()),
    }
    .map_err(|err| err.to_string())?;
    serde_json::to_value(receipt).map_err(|err| err.to_string())
}

fn dispatch_review_cancel(
    e: &Engine,
    caller_thread: &str,
    pinned_domain: Option<&str>,
    args: Value,
) -> Result<Value, String> {
    let target = args["thread_id"]
        .as_str()
        .ok_or_else(|| "missing thread_id".to_owned())?;
    let receipt_id = args["receipt_id"]
        .as_str()
        .ok_or_else(|| "missing receipt_id".to_owned())?;
    let cancelled = e
        .cancel_review(Some((caller_thread, pinned_domain)), target, receipt_id)
        .map_err(|err| err.to_string())?;
    Ok(json!({ "thread_id": target, "receipt_id": receipt_id, "cancelled": cancelled }))
}

fn dispatch_usage_summary(
    e: &Engine,
    caller_thread: &str,
    pinned_domain: Option<&str>,
    args: Value,
) -> Result<Value, String> {
    let project_id = args["project_id"].as_str();
    let window_hours = match args.get("window_hours") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|&n| (1..=8760).contains(&n))
                .ok_or_else(|| "window_hours must be an integer between 1 and 8760".to_owned())?,
        ),
    };
    let summary = e
        .usage_summary_for_agent(caller_thread, pinned_domain, project_id, window_hours)
        .map_err(|err| err.to_string())?;
    serde_json::to_value(summary).map_err(|err| err.to_string())
}

fn dispatch_thread_set_title(
    e: &Engine,
    caller_thread: &str,
    args: Value,
) -> Result<Value, String> {
    let title = args["title"]
        .as_str()
        .ok_or_else(|| "missing title".to_owned())?;
    e.rename_thread(caller_thread, title)
        .map_err(|err| err.to_string())?;
    Ok(json!({ "thread_id": caller_thread, "title": title.trim() }))
}

async fn dispatch_delegate_task(
    e: &Engine,
    caller_thread: &str,
    args: Value,
) -> Result<Value, String> {
    let task = args["task"]
        .as_str()
        .ok_or_else(|| "missing task".to_owned())?;
    let req = crate::engine::agent_tools::DelegateRequest {
        task,
        title: args["title"].as_str(),
        worktree: args["worktree"].as_bool().unwrap_or(false),
        permission_mode: args["permission_mode"].as_str(),
        provider: args["provider"].as_str(),
        account_id: args["account_id"].as_str(),
        model: args["model"].as_str(),
    };
    let (thread_id, turn_id) = e
        .delegate_child_thread_with(caller_thread, req)
        .await
        .map_err(|err| err.to_string())?;
    Ok(json!({ "thread_id": thread_id, "turn_id": turn_id }))
}

fn dispatch_task_status(e: &Engine, caller_thread: &str, args: Value) -> Result<Value, String> {
    let target = args["thread_id"]
        .as_str()
        .ok_or_else(|| "missing thread_id".to_owned())?;
    let status = e
        .task_status(caller_thread, target)
        .map_err(|err| err.to_string())?;
    serde_json::to_value(status).map_err(|err| err.to_string())
}

async fn dispatch_task_cancel(
    e: &Engine,
    caller_thread: &str,
    pinned_domain: Option<&str>,
    args: Value,
) -> Result<Value, String> {
    let target = args["thread_id"]
        .as_str()
        .ok_or_else(|| "missing thread_id".to_owned())?;
    let cancelled = e
        .cancel_child_task(caller_thread, Some(pinned_domain), target)
        .await
        .map_err(|err| err.to_string())?;
    Ok(json!({ "thread_id": target, "cancelled": cancelled }))
}

fn dispatch_schedule_task(
    e: &Engine,
    caller_thread: &str,
    pinned_domain: Option<&str>,
    args: Value,
) -> Result<Value, String> {
    let prompt = args["prompt"]
        .as_str()
        .ok_or_else(|| "missing prompt".to_owned())?;
    let delay_val = args.get("delay_secs").filter(|v| !v.is_null());
    let interval_val = args.get("interval_secs").filter(|v| !v.is_null());
    let (interval_secs, recurring) = match (delay_val, interval_val) {
        (Some(_), Some(_)) => {
            return Err("provide either delay_secs or interval_secs, not both".into());
        }
        (None, None) => {
            return Err(
                "schedule_task requires either delay_secs (one-shot) or interval_secs (recurring)"
                    .into(),
            );
        }
        (Some(v), None) => (
            v.as_u64()
                .ok_or_else(|| "delay_secs must be a positive integer".to_owned())?,
            false,
        ),
        (None, Some(v)) => (
            v.as_u64()
                .ok_or_else(|| "interval_secs must be a positive integer".to_owned())?,
            true,
        ),
    };
    let max_runs = match args.get("max_runs").filter(|v| !v.is_null()) {
        Some(v) => {
            let n = v
                .as_u64()
                .ok_or_else(|| "max_runs must be a positive integer".to_owned())?;
            Some(u32::try_from(n).map_err(|_| "max_runs is out of range".to_owned())?)
        }
        None => None,
    };
    let client_request_id = match args.get("client_request_id").filter(|v| !v.is_null()) {
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| "client_request_id must be a string".to_owned())?,
        ),
        None => None,
    };
    let (task, deduplicated) = e
        .create_schedule_for_agent(
            caller_thread,
            pinned_domain,
            crate::engine::schedules::CreateScheduleRequest {
                prompt,
                interval_secs,
                recurring,
                max_runs,
                client_request_id,
            },
        )
        .map_err(|err| err.to_string())?;
    Ok(json!({ "schedule": task, "deduplicated": deduplicated }))
}

fn dispatch_schedule_list(
    e: &Engine,
    caller_thread: &str,
    pinned_domain: Option<&str>,
    args: Value,
) -> Result<Value, String> {
    let include_inactive = args["include_inactive"].as_bool().unwrap_or(false);
    let schedules = e
        .list_schedules_for_agent(caller_thread, pinned_domain, include_inactive)
        .map_err(|err| err.to_string())?;
    Ok(json!({ "schedules": schedules }))
}

fn dispatch_schedule_cancel(
    e: &Engine,
    caller_thread: &str,
    pinned_domain: Option<&str>,
    args: Value,
) -> Result<Value, String> {
    let schedule_id = args["schedule_id"]
        .as_str()
        .ok_or_else(|| "missing schedule_id".to_owned())?;
    let cancelled = e
        .cancel_schedule_for_agent(caller_thread, pinned_domain, schedule_id)
        .map_err(|err| err.to_string())?;
    Ok(json!({ "schedule_id": schedule_id, "cancelled": cancelled }))
}

async fn dispatch_request_secret(
    e: &Engine,
    caller_thread: &str,
    args: Value,
) -> Result<Value, String> {
    let secret_name = args["name"]
        .as_str()
        .ok_or_else(|| "missing name".to_owned())?;
    let prompt = args["prompt"]
        .as_str()
        .ok_or_else(|| "missing prompt".to_owned())?;
    let timeout = args["timeout_secs"]
        .as_u64()
        .map(|s| Duration::from_secs(s.clamp(1, 600)))
        .unwrap_or(SECRET_TIMEOUT);
    let secret = e
        .request_secret(caller_thread, secret_name, prompt, timeout)
        .await
        .map_err(|err| err.to_string())?;
    Ok(json!({ "name": secret_name, "secret": secret }))
}

pub(super) fn definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "thread_list",
            "description": "List threads within the current authorization domain (optionally filtered by project_id or parent_thread_id).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_id": { "type": "string" },
                    "parent_thread_id": { "type": "string" },
                    "include_archived": { "type": "boolean" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100 }
                }
            }
        }),
        json!({
            "name": "thread_search",
            "description": "Search threads within the current authorization domain by title or message text.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50 }
                }
            }
        }),
        json!({
            "name": "thread_read",
            "description": "Read a thread's turns and recent items (restricted to the current authorization domain). Use view='messages' or 'activity' for compact summaries, or 'raw' for full ThreadDetail.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "thread_id": { "type": "string" },
                    "view": { "type": "string", "enum": ["messages", "activity", "raw"] },
                    "limit": { "type": "integer", "minimum": 1 }
                }
            }
        }),
        json!({
            "name": "thread_send",
            "description": "Send a server-stamped peer message to another thread within the same domain, directory reach, and permission bounds. Reuse client_request_id for retries. The receipt confirms durable intake, not provider execution. Check thread_read for the outcome.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "thread_id": { "type": "string" },
                    "message": { "type": "string" },
                    "mode": { "type": "string", "enum": ["auto", "queue", "steer"] },
                    "client_request_id": { "type": "string" },
                    "notify_on_completion": {"type":"boolean","description":"For an existing peer, use queue mode and a fresh client_request_id to receive one server-stamped result for this turn. Requires read and send. Linked children already notify their parent."}
                },
                "required": ["thread_id", "message"]
            }
        }),
        json!({
            "name": "review_cancel",
            "description": "Cancel a pending one-shot peer-review return notice you requested (while queued or after the reviewer's turn has started) without interrupting the reviewer's turn.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "thread_id": { "type": "string", "description": "Reviewer thread ID." },
                    "receipt_id": { "type": "string", "description": "Receipt id returned by thread_send (or the active review turn id)." }
                },
                "required": ["thread_id", "receipt_id"]
            }
        }),
        json!({
            "name": "usage_summary",
            "description": "Summarize recorded turn counts and reported USD costs across threads within the current authorization domain.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_id": { "type": "string" },
                    "window_hours": { "type": "integer", "minimum": 1, "maximum": 8760 }
                }
            }
        }),
        json!({
            "name": "thread_set_title",
            "description": "Set the current thread's title.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": { "type": "string" }
                },
                "required": ["title"]
            }
        }),
        json!({
            "name": "delegate_task",
            "description": "Start a linked child thread in the same project and authorization domain (optionally on another provider/account/model) with a permission mode that does not exceed the current thread's. Completion wakes the parent automatically.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task": { "type": "string" },
                    "title": { "type": "string" },
                    "worktree": { "type": "boolean" },
                    "permission_mode": { "type": "string", "enum": ["plan", "default", "acceptEdits", "auto", "bypassPermissions"] },
                    "provider": { "type": "string" },
                    "account_id": { "type": "string" },
                    "model": { "type": "string" }
                },
                "required": ["task"]
            }
        }),
        json!({
            "name": "task_status",
            "description": "Check compact status, turn count, pending approvals, and latest summary of a thread in the current authorization domain.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "thread_id": { "type": "string" }
                },
                "required": ["thread_id"]
            }
        }),
        json!({
            "name": "task_cancel",
            "description": "Cancel a delegated child thread owned by the current thread (unqueues pending messages and interrupts any active turn).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "thread_id": { "type": "string" }
                },
                "required": ["thread_id"]
            }
        }),
        json!({
            "name": "schedule_task",
            "description": "Schedule a durable one-shot timer (delay_secs) or recurring interval (interval_secs) that queues a prompt on the current thread. Survives restarts without catch-up bursts, auto-cancels on archive/delete/domain change, and honors wakeup budgets. Reuse client_request_id for idempotent retries.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": { "type": "string" },
                    "delay_secs": { "type": "integer", "minimum": 1, "maximum": 2592000 },
                    "interval_secs": { "type": "integer", "minimum": 10, "maximum": 2592000 },
                    "max_runs": { "type": "integer", "minimum": 1, "maximum": 1000 },
                    "client_request_id": { "type": "string" }
                },
                "required": ["prompt"]
            }
        }),
        json!({
            "name": "schedule_list",
            "description": "List durable scheduled tasks owned by the current thread.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "include_inactive": { "type": "boolean" }
                }
            }
        }),
        json!({
            "name": "schedule_cancel",
            "description": "Cancel an active durable scheduled task owned by the current thread.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "schedule_id": { "type": "string" }
                },
                "required": ["schedule_id"]
            }
        }),
        json!({
            "name": "request_secret",
            "description": "Prompt the user interactively for a secret; delivered in memory without persisting to the event log.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "prompt": { "type": "string" },
                    "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 600 }
                },
                "required": ["name", "prompt"]
            }
        }),
    ]
}
