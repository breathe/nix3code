//! Temporary, owner-approved connectors. No subscriptions: every page and
//! queued message goes through both Biscuit and the live grant check.
use super::*;
use nc_protocol::{ItemKind, Sender};
use serde_json::json;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    thread_id: String,
    text: Option<String>,
    request_id: Option<String>,
    after: Option<u32>,
}

pub(super) fn handle(server: &Server, caller: &Caller, cmd: &Command) -> Result<Value, Fail> {
    let a: Request = args(&cmd.body)?;
    let id = &a.thread_id;
    let e = &server.engine;
    let expiry = e
        .with_store(|s| s.external_expiry(id, &caller.key, now_ms()))
        .map_err(store_fail)?;
    let denied = || Fail(ErrorCode::Unauthorized, "no active external grant".into());
    if cmd.op == "external.claim" {
        if caller.token.is_some() {
            return Err(denied());
        }
        let Some(until) = expiry else {
            return ok(Value::Null);
        };
        let base = server
            .authority
            .issue(
                &server.owner,
                &caller.key,
                &["connect", "external.read", "external.send"],
            )
            .map_err(|_| denied())?;
        let token = nc_trust::attenuate(
            &base,
            server.authority.public(),
            &[
                nc_trust::Restriction::Thread(id.clone()),
                nc_trust::Restriction::ExpiresAt(
                    SystemTime::UNIX_EPOCH + Duration::from_millis(until as u64),
                ),
            ],
        )
        .map_err(|_| denied())?;
        return ok(token);
    }
    expiry.ok_or_else(denied)?;
    if cmd.op == "external.read" {
        let d = e.thread(id)?.ok_or_else(denied)?;
        let items: Vec<_> = d
            .items
            .iter()
            .filter(|i| i.ordinal > a.after.unwrap_or(0) && i.kind != ItemKind::Thinking)
            .take(20)
            .map(visible_item)
            .collect();
        return ok(
            json!({"items":items,"state":d.thread.status,"pending_requests":d.thread.pending_requests}),
        );
    }
    let text = a
        .text
        .filter(|s| !s.trim().is_empty() && s.len() <= 16384)
        .ok_or_else(|| {
            Fail(
                ErrorCode::BadRequest,
                "expected 1-16384 bytes of text".into(),
            )
        })?;
    let req = a
        .request_id
        .filter(|s| !s.trim().is_empty() && s.len() <= 128)
        .ok_or_else(|| Fail(ErrorCode::BadRequest, "request_id required".into()))?;
    let key = hex::encode(&caller.key);
    let source = format!("external:{key}");
    let receipt = || {
        e.with_store(|s| s.get_send_receipt(&source, id, &req))
            .map_err(store_fail)
    };
    let message_id = if let Some((prior, _, _)) = receipt()? {
        prior
    } else {
        let sender = Sender::Agent {
            thread_id: source.clone(),
            title: format!("External agent {}", &key[..12]),
        };
        match e.queue_from(id, &text, Some(sender), Some(&req)) {
            Ok(message) => message,
            Err(err) => receipt()?.map(|r| r.0).ok_or_else(|| Fail::from(err))?,
        }
    };
    ok(json!({"message_id":message_id}))
}

// Keep tool payloads, approval cards, file attachments and provider internals
// out of this projection. Visible conversation text can still be sensitive.
fn visible_item(i: &nc_protocol::Item) -> Value {
    let mut row = json!({
        "ordinal": i.ordinal, "turn_id": i.turn_id, "kind": i.kind, "status": i.status
    });
    if i.kind == ItemKind::ToolCall {
        row["tool"] = json!(i.tool.as_ref().map(|t| &t.name));
        row["is_error"] = json!(i.is_error);
    } else {
        let text = i.text.chars().take(8192).collect::<String>();
        row["truncated"] = json!(text.len() < i.text.len());
        row["text"] = json!(text);
        row["sender"] = json!(i.sender);
    }
    row
}
