//! JSON-RPC 2.0 wire messages for `codex app-server --stdio`.
//!
//! Codex's stdio app-server uses newline-delimited JSON-RPC frames where the `"jsonrpc"` field
//! may be omitted on incoming frames.

use serde_json::{Value, json};

/// A parsed incoming JSON-RPC frame from `codex app-server`.
#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    /// Reply to a client→server request (`id` + `result` or `error`).
    Response {
        id: u64,
        result: Option<Value>,
        error: Option<RpcError>,
    },
    /// Server→client request requiring a reply (`id` + `method` + `params`), such as
    /// `item/commandExecution/requestApproval`.
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    /// Server→client notification (no `id`), such as `item/agentMessage/delta` or `turn/completed`.
    Notification { method: String, params: Value },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

pub fn parse_line(line: &str) -> Option<Incoming> {
    let v: Value = serde_json::from_str(line).ok()?;
    let obj = v.as_object()?;
    let has_method = obj.get("method").and_then(Value::as_str);
    let has_id = obj.get("id");
    match (has_method, has_id) {
        (Some(method), Some(id)) if !id.is_null() => Some(Incoming::Request {
            id: id.clone(),
            method: method.to_owned(),
            params: obj.get("params").cloned().unwrap_or(Value::Null),
        }),
        (Some(method), _) => Some(Incoming::Notification {
            method: method.to_owned(),
            params: obj.get("params").cloned().unwrap_or(Value::Null),
        }),
        (None, Some(id)) => {
            let id = id
                .as_u64()
                .or_else(|| id.as_str().and_then(|s| s.parse().ok()))?;
            let error = obj.get("error").and_then(|e| {
                Some(RpcError {
                    code: e.get("code")?.as_i64().unwrap_or(-1),
                    message: e
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("Codex RPC error")
                        .to_owned(),
                })
            });
            Some(Incoming::Response {
                id,
                result: obj.get("result").cloned(),
                error,
            })
        }
        (None, None) => None,
    }
}

pub fn request(id: u64, method: &str, params: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    })
}

pub fn notification(method: &str, params: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
    })
}

pub fn response_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

pub fn response_err(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message },
    })
}
