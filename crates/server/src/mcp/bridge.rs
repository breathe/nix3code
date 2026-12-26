//! Stdio-to-HTTP MCP bridge (`nix3code mcp-bridge`) and shell-refresh client.

use std::time::Duration;

use axum::body::Bytes;
use axum::http::StatusCode;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use nc_protocol::wire::header;
use nc_trust::unix_now;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{MCP_METHOD, MCP_PATH, THREAD_HEADER};

/// Environment variable naming the `0600` JSON credentials file for `nix3code mcp-bridge`.
pub const BRIDGE_CREDS_ENV: &str = "NIX3CODE_MCP_CREDS";

/// Run-scoped credentials read by `nix3code mcp-bridge` (written with mode `0600` per run,
/// never passed on the command line).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeCreds {
    /// Server address `host:port` (e.g. `127.0.0.1:7341`).
    pub addr: String,
    pub thread_id: String,
    pub token: String,
    /// 32-byte P-256 secret scalar, hex-encoded.
    pub key_hex: String,
}

type BridgeError = Box<dyn std::error::Error + Send + Sync>;

/// Maximum concurrent JSON-RPC requests dispatched by one stdio `mcp-bridge` process so a
/// blocking call (`provable_prove`, `provable_admit` approval, `request_secret`) never
/// head-of-line blocks status checks or reads over the same bridge.
const MAX_IN_FLIGHT_REQUESTS: usize = 16;

#[derive(Debug, PartialEq)]
enum RpcReplyId {
    /// JSON-RPC 2.0 notification (object with no `"id"` member): never emit a reply.
    Notification,
    /// Request with an explicit `"id"` (including explicit `null`) or malformed JSON (`null`).
    Reply(Value),
}

fn classify_rpc_id(body: &[u8]) -> RpcReplyId {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(map)) => match map.get("id") {
            Some(id) => RpcReplyId::Reply(id.clone()),
            None => RpcReplyId::Notification,
        },
        _ => RpcReplyId::Reply(Value::Null),
    }
}

fn rpc_error_frame(id: Value, message: String) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": -32000, "message": message },
    }))
    .expect("json-rpc error frame serializes")
}

/// Convert an HTTP response or transport error from `POST /v1/mcp` into the JSON-RPC stdout
/// frame to emit (if any). Preserves request `id`s on empty or non-200 HTTP errors and never
/// emits unsolicited replies for JSON-RPC notifications.
fn response_frame(body: &[u8], result: Result<(StatusCode, Bytes), String>) -> Option<Vec<u8>> {
    let RpcReplyId::Reply(id) = classify_rpc_id(body) else {
        // JSON-RPC 2.0 notifications (absent "id") never receive a reply, even if the server
        // returned a non-empty HTTP 200 JSON-RPC error or non-200 HTTP status.
        return None;
    };
    match result {
        Ok((StatusCode::ACCEPTED, _)) => None,
        Ok((StatusCode::OK, resp_bytes)) => {
            if resp_bytes.is_empty() {
                None
            } else {
                Some(resp_bytes.to_vec())
            }
        }
        Ok((status, resp_bytes)) => {
            let msg = String::from_utf8_lossy(&resp_bytes);
            let detail = if msg.trim().is_empty() {
                format!("HTTP {status}")
            } else {
                format!("HTTP {status}: {msg}")
            };
            Some(rpc_error_frame(id, detail))
        }
        Err(err) => Some(rpc_error_frame(
            id,
            format!("bridge transport error: {err}"),
        )),
    }
}

/// Stdio-to-HTTP MCP bridge (`nix3code mcp-bridge`): reads newline-delimited JSON-RPC 2.0
/// frames from stdin, dispatches them concurrently (bounded by [`MAX_IN_FLIGHT_REQUESTS`]) with
/// bounded input/output backpressure, re-reads the run's rotated credentials file per request,
/// signs each with the active ephemeral P-256 key and attenuated Biscuit token, POSTs to
/// `POST /v1/mcp`, and writes serialized JSON-RPC reply lines to stdout with matching request
/// `id`s. Exits promptly if stdout closes.
pub async fn run_bridge() -> Result<(), BridgeError> {
    use std::io::{BufRead, Write};
    use std::sync::Arc;

    // Fail fast at launch if the credentials path is missing or malformed.
    let _ = bridge_credentials()?;
    let (line_tx, mut line_rx) =
        tokio::sync::mpsc::channel::<std::io::Result<String>>(MAX_IN_FLIGHT_REQUESTS);
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            if line_tx.blocking_send(line).is_err() {
                break;
            }
        }
    });

    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(MAX_IN_FLIGHT_REQUESTS * 2);
    let (stdout_closed_tx, mut stdout_closed_rx) = tokio::sync::watch::channel(false);
    let writer = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let mut stdout = std::io::stdout().lock();
        let res = (|| -> std::io::Result<()> {
            while let Some(frame) = out_rx.blocking_recv() {
                stdout.write_all(&frame)?;
                if !frame.ends_with(b"\n") {
                    stdout.write_all(b"\n")?;
                }
                stdout.flush()?;
            }
            Ok(())
        })();
        let _ = stdout_closed_tx.send(true);
        res
    });

    let sem = Arc::new(tokio::sync::Semaphore::new(MAX_IN_FLIGHT_REQUESTS));
    let mut read_err: Option<std::io::Error> = None;
    loop {
        let next_line = tokio::select! {
            biased;
            changed = stdout_closed_rx.changed() => {
                if changed.is_err() || *stdout_closed_rx.borrow() {
                    break;
                }
                continue;
            }
            line = line_rx.recv() => line,
        };
        let Some(line) = next_line else {
            break;
        };
        let line = match line {
            Ok(line) => line,
            Err(e) => {
                read_err = Some(e);
                break;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let body = trimmed.as_bytes().to_vec();
        let permit = tokio::select! {
            biased;
            changed = stdout_closed_rx.changed() => {
                if changed.is_err() || *stdout_closed_rx.borrow() {
                    break;
                }
                continue;
            }
            p = sem.clone().acquire_owned() => match p {
                Ok(p) => p,
                Err(_) => break,
            },
        };
        let out = out_tx.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let res = post_with_rotation_retry(&body)
                .await
                .map_err(|e| e.to_string());
            if let Some(bytes) = response_frame(&body, res) {
                let _ = out.send(bytes).await;
            }
        });
    }

    // Stop reading further stdin and wait for in-flight requests + stdout writer to drain.
    drop(line_rx);
    drop(out_tx);
    let write_res = writer.await?;
    if let Some(e) = read_err {
        return Err(e.into());
    }
    write_res?;
    Ok(())
}

async fn post_with_rotation_retry(body: &[u8]) -> Result<(StatusCode, Bytes), BridgeError> {
    let creds = bridge_credentials()?;
    let (status, resp_bytes) = post(&creds, body).await?;
    if status == StatusCode::UNAUTHORIZED
        && let Ok(fresh) = bridge_credentials()
        && fresh.token != creds.token
    {
        return post(&fresh, body).await;
    }
    Ok((status, resp_bytes))
}

fn bridge_credentials() -> Result<BridgeCreds, BridgeError> {
    let path =
        std::env::var(BRIDGE_CREDS_ENV).map_err(|_| format!("{BRIDGE_CREDS_ENV} is not set"))?;
    let raw = std::fs::read_to_string(&path)?;
    let creds: BridgeCreds = serde_json::from_str(&raw)?;
    Ok(creds)
}

async fn post(creds: &BridgeCreds, body: &[u8]) -> Result<(StatusCode, Bytes), BridgeError> {
    use http_body_util::{BodyExt, Full};
    use hyper::Request;
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpStream;

    let key_bytes = hex::decode(&creds.key_hex)?;
    let key = nc_trust::FileKey::from_bytes(&key_bytes).ok_or("invalid bridge P-256 key")?;

    let proof = nc_trust::prove(
        &key,
        Some(&creds.token),
        MCP_METHOD,
        MCP_PATH,
        body,
        unix_now(),
    )?;
    let stream = TcpStream::connect(&creds.addr).await?;
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::builder()
        .method(MCP_METHOD)
        .uri(MCP_PATH)
        .header("host", &creds.addr)
        .header("content-type", "application/json")
        .header(header::TOKEN, &creds.token)
        .header(header::KEY, hex::encode(&proof.key))
        .header(header::TS, proof.ts.to_string())
        .header(header::NONCE, hex::encode(proof.nonce))
        .header(header::SIG, B64.encode(&proof.sig))
        .header(THREAD_HEADER, &creds.thread_id)
        .body(Full::new(Bytes::copy_from_slice(body)))?;
    let resp = sender.send_request(req).await?;
    let status = resp.status();
    let resp_bytes = resp.into_body().collect().await?.to_bytes();
    Ok((status, resp_bytes))
}

/// Emit NUL-delimited data only. The final empty record commits the update.
/// An interrupted bridge cannot authorize running with a partial environment.
pub async fn refresh_shell(last: bool) -> Result<(), BridgeError> {
    use std::io::Write;
    let body = serde_json::to_vec(
        &json!({"jsonrpc":"2.0","id":1,"method":"shell/refresh","params":{"last":last}}),
    )?;
    let (status, bytes) =
        tokio::time::timeout(Duration::from_secs(130), post_with_rotation_retry(&body)).await??;
    if status != StatusCode::OK {
        return Err(format!("shell refresh refused ({status})").into());
    }
    let reply: Value = serde_json::from_slice(&bytes)?;
    if let Some(msg) = reply["error"]["message"].as_str() {
        return Err(msg.to_owned().into());
    }
    let vars: Vec<(String, String)> = serde_json::from_value(reply["result"].clone())?;
    if last {
        eprintln!(
            "nix3code: using the last successful shell for this command only. It may be stale."
        );
    }
    let mut out = std::io::stdout().lock();
    for (key, value) in vars {
        if !crate::devshell::is_valid_env_key(&key) || value.contains('\0') {
            return Err("invalid shell variable".into());
        }
        write!(out, "{key}={value}\0")?;
    }
    out.write_all(&[0])?;
    out.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_frame_preserves_ids_on_empty_http_errors_and_silences_notifications() {
        let req = br#"{"jsonrpc":"2.0","id":42,"method":"tools/list"}"#;
        let notif = br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        let explicit_null = br#"{"jsonrpc":"2.0","id":null,"method":"tools/list"}"#;
        let malformed = b"not-json";

        // Empty HTTP 401 and 500 must still produce a JSON-RPC error with the caller's id.
        for status in [StatusCode::UNAUTHORIZED, StatusCode::INTERNAL_SERVER_ERROR] {
            let frame = response_frame(req, Ok((status, Bytes::new())))
                .expect("empty HTTP error must emit error reply for request");
            let parsed: Value = serde_json::from_slice(&frame).unwrap();
            assert_eq!(parsed["id"], 42);
            assert!(
                parsed["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("HTTP")
            );
        }

        // Notifications (absent "id") must never receive unsolicited replies, even on non-empty
        // HTTP 200 JSON-RPC errors (e.g. unsupported `notifications/cancelled`), HTTP 401/500, or
        // transport errors.
        assert!(
            response_frame(
                notif,
                Ok((
                    StatusCode::OK,
                    Bytes::from_static(
                        br#"{"jsonrpc":"2.0","id":null,"error":{"code":-32601,"message":"unknown method"}}"#
                    )
                ))
            )
            .is_none()
        );
        assert!(
            response_frame(
                notif,
                Ok((StatusCode::UNAUTHORIZED, Bytes::from_static(b"revoked")))
            )
            .is_none()
        );
        assert!(
            response_frame(notif, Ok((StatusCode::INTERNAL_SERVER_ERROR, Bytes::new()))).is_none()
        );
        assert!(response_frame(notif, Err("connection refused".into())).is_none());

        // Explicit `"id": null` and malformed JSON still receive `"id": null`.
        let null_frame =
            response_frame(explicit_null, Ok((StatusCode::UNAUTHORIZED, Bytes::new())))
                .expect("explicit null id gets error reply");
        assert_eq!(
            serde_json::from_slice::<Value>(&null_frame).unwrap()["id"],
            Value::Null
        );

        let bad_frame = response_frame(malformed, Err("boom".into()))
            .expect("malformed JSON gets null-id error reply");
        assert_eq!(
            serde_json::from_slice::<Value>(&bad_frame).unwrap()["id"],
            Value::Null
        );
    }
}
