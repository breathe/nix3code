//! Host-side Provable boundary and durable admission MCP tools.

use std::time::Duration;

use serde_json::{Value, json};

use crate::engine::Engine;

pub(super) fn operation_for(name: &str) -> Option<&'static str> {
    match name {
        "provable_prove" => Some("mcp.provable.prove"),
        "provable_admit" => Some("mcp.provable.admit"),
        "provable_admission_status" => Some("mcp.provable.admission.status"),
        "provable_admission_cancel" => Some("mcp.provable.admission.cancel"),
        _ => None,
    }
}

pub(super) async fn dispatch(
    e: &Engine,
    caller_thread: &str,
    name: &str,
    args: Value,
) -> Option<Result<Value, String>> {
    match name {
        "provable_prove" => Some(dispatch_prove(e, caller_thread, args).await),
        "provable_admit" => Some(dispatch_admit(e, caller_thread, args).await),
        "provable_admission_status" | "provable_admission_cancel" => {
            Some(dispatch_admission_control(e, caller_thread, name, args).await)
        }
        _ => None,
    }
}

async fn dispatch_prove(e: &Engine, caller_thread: &str, args: Value) -> Result<Value, String> {
    let checks: Vec<String> = args["checks"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let target = args["target"].as_str();
    let timeout = args["timeout_secs"]
        .as_u64()
        .map(|s| Duration::from_secs(s.clamp(1, 600)))
        .unwrap_or(crate::provable_ops::APPROVAL_TIMEOUT);
    let res = e
        .run_provable_prove(caller_thread, &checks, target, timeout)
        .await
        .map_err(|err| err.to_string())?;
    serde_json::to_value(res).map_err(|err| err.to_string())
}

async fn dispatch_admit(e: &Engine, caller_thread: &str, args: Value) -> Result<Value, String> {
    let target = args["target"]
        .as_str()
        .ok_or_else(|| "missing target".to_owned())?;
    let rev = args["rev"]
        .as_str()
        .ok_or_else(|| "missing rev (commit-pinned admission required)".to_owned())?;
    let wait_secs = args["wait_secs"].as_u64().map(|w| w.clamp(1, 3600) as u32);
    let timeout = args["timeout_secs"]
        .as_u64()
        .map(|s| Duration::from_secs(s.clamp(1, 600)))
        .unwrap_or(crate::provable_ops::APPROVAL_TIMEOUT);
    let res = e
        .run_provable_admit(
            caller_thread,
            target,
            rev,
            wait_secs,
            args["client_request_id"]
                .as_str()
                .ok_or("missing client_request_id")?,
            timeout,
        )
        .await
        .map_err(|err| err.to_string())?;
    serde_json::to_value(res).map_err(|err| err.to_string())
}

async fn dispatch_admission_control(
    e: &Engine,
    caller_thread: &str,
    name: &str,
    args: Value,
) -> Result<Value, String> {
    let id = match args["task_id"].as_str() {
        Some(id) => id.to_owned(),
        None if name == "provable_admission_status" => {
            let key = args["client_request_id"]
                .as_str()
                .ok_or("missing task_id or client_request_id")?;
            e.with_store(|s| s.admission_for(caller_thread, key.trim()))
                .map_err(|e| e.to_string())?
                .ok_or("unknown admission request")?
                .id
        }
        None => return Err("missing task_id".into()),
    };
    if name == "provable_admission_cancel" {
        return e
            .admission_status(caller_thread, &id, true)
            .map_err(|e| e.to_string());
    }
    let sample = match (args.get("run"), args.get("check"), args.get("after")) {
        (None, None, None) => None,
        (Some(Value::String(run)), None, None) => {
            return e
                .admission_run(caller_thread, &id, run)
                .await
                .map_err(|e| e.to_string());
        }
        (Some(Value::String(run)), Some(Value::String(check)), after) => Some((
            run.as_str(),
            check.as_str(),
            match after {
                Some(n) => n.as_u64().ok_or("after must be a nonnegative integer")?,
                None => 0,
            },
        )),
        _ => return Err("sampling requires both run and check".into()),
    };
    e.admission_progress(caller_thread, &id, sample)
        .await
        .map_err(|e| e.to_string())
}

pub(super) fn definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "provable_prove",
            "description": "Run `provable prove` on the host with a clean host environment. Checks flake host/network/borrows declarations against the last admitted commit and requires human approval when declarations changed or no live scoped grant exists.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "checks": { "type": "array", "items": { "type": "string" } },
                    "target": { "type": "string" },
                    "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 600 }
                }
            }
        }),
        json!({
            "name": "provable_admit",
            "description": "Request approval for a commit-pinned background admission and return its task_id. Use a unique client_request_id and reuse it on retry. Continue working while the gate runs. A completion message will be queued. Unknown status never authorizes a retry.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string" },
                    "rev": { "type": "string" },
                    "client_request_id":{"type":"string","minLength":1,"maxLength":128},
                    "wait_secs": { "type": "integer", "minimum": 1, "maximum": 3600 },
                    "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 600 }
                },
                "required": ["target", "rev","client_request_id"]
            }
        }),
        json!({
            "name":"provable_admission_status",
            "description":"Read your task by task_id or recover a lost receipt with client_request_id. Read runs while active or result.runs after completion. Include a linked run alone to inspect step outcomes, reuse, waits and cleanup when available. Include run and check for a progress sample. Pass sample.next_after as after to resume. Only the admission result establishes publication.",
            "inputSchema":{"type":"object","properties":{"task_id":{"type":"string"},"client_request_id":{"type":"string"},"run":{"type":"string"},"check":{"type":"string"},"after":{"type":"integer","minimum":0}}}
        }),
        json!({
            "name":"provable_admission_cancel",
            "description":"Ask your live admission process to stop. Publication may already have happened. Check final status.",
            "inputSchema":{"type":"object","properties":{"task_id":{"type":"string"}},"required":["task_id"]}
        }),
    ]
}
