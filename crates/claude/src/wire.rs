//! The CLI's stream-json lines, typed only as far as the adapter acts on them.
//!
//! Every struct defaults its fields and every enum has a catch-all, so additive drift (new
//! fields, new message types) never fails a parse. Fields we don't act on stay as `Value`.

use serde::Deserialize;
use serde_json::{Value, json};

/// One line from the CLI's stdout.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Incoming {
    System(System),
    StreamEvent(StreamEvent),
    Assistant(Assistant),
    User(UserLine),
    Result(TurnResult),
    ControlRequest {
        request_id: String,
        request: Value,
    },
    ControlResponse {
        response: ControlResponse,
    },
    ControlCancelRequest {
        request_id: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct System {
    pub subtype: String,
    pub session_id: Option<String>,
    pub model: Option<String>,
    pub cwd: Option<String>,
    pub claude_code_version: Option<String>,
    pub capabilities: Vec<String>,
    /// `task_notification`: what happened to a background task, in the CLI's words.
    pub summary: Option<String>,
}

/// A raw Messages API stream event, wrapped.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct StreamEvent {
    pub event: Value,
    pub api_message_id: Option<String>,
    pub parent_tool_use_id: Option<String>,
}

/// A complete assistant content block (the CLI sends one line per block, not per message).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Assistant {
    pub message: AssistantMessage,
    pub parent_tool_use_id: Option<String>,
    pub aborted: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct AssistantMessage {
    pub id: String,
    pub content: Vec<Value>,
}

/// Tool results and synthetic user messages (such as the interrupt note).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct UserLine {
    pub message: Value,
    pub parent_tool_use_id: Option<String>,
}

/// The end-of-turn summary. `is_error` is the truth; `subtype` can say "success" on failure.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct TurnResult {
    pub subtype: String,
    pub is_error: bool,
    pub result: Option<String>,
    pub session_id: String,
    pub num_turns: Option<u64>,
    pub total_cost_usd: Option<f64>,
    pub duration_ms: Option<u64>,
    pub terminal_reason: Option<String>,
    pub errors: Vec<String>,
    pub permission_denials: Vec<Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ControlResponse {
    pub subtype: String,
    pub request_id: String,
    pub response: Option<Value>,
    pub error: Option<String>,
}

// ---------- client → CLI ----------

pub fn user_text(text: &str) -> Value {
    json!({
        "type": "user",
        "session_id": "",
        "message": { "role": "user", "content": [{ "type": "text", "text": text }] },
        "parent_tool_use_id": null,
    })
}

pub fn control_request(request_id: &str, request: Value) -> Value {
    json!({ "type": "control_request", "request_id": request_id, "request": request })
}

pub fn control_success(request_id: &str, response: Value) -> Value {
    json!({
        "type": "control_response",
        "response": { "subtype": "success", "request_id": request_id, "response": response },
    })
}

pub fn control_error(request_id: &str, error: &str) -> Value {
    json!({
        "type": "control_response",
        "response": { "subtype": "error", "request_id": request_id, "error": error },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_types_and_fields_parse() {
        let m: Incoming = serde_json::from_str(r#"{"type":"brand_new","x":1}"#).unwrap();
        assert!(matches!(m, Incoming::Other));
        let m: Incoming = serde_json::from_str(
            r#"{"type":"result","is_error":true,"new_field":[1],"session_id":"s"}"#,
        )
        .unwrap();
        let Incoming::Result(r) = m else { panic!() };
        assert!(r.is_error);
        assert_eq!(r.subtype, "");
    }
}
