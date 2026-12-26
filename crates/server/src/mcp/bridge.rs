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

/// Stdio-to-HTTP MCP bridge (`nix3code mcp-bridge`): reads newline-delimited JSON-RPC 2.0
/// frames from stdin, re-reads the run's rotated credentials file, signs each request with the
/// active ephemeral P-256 key and attenuated Biscuit token, POSTs to `POST /v1/mcp`, and writes
/// the JSON-RPC reply line to stdout.
pub async fn run_bridge() -> Result<(), BridgeError> {
    use std::io::{BufRead, Write};

    // Fail fast at launch if the credentials path is missing or malformed.
    let _ = bridge_credentials()?;
    let (line_tx, mut line_rx) = tokio::sync::mpsc::unbounded_channel::<std::io::Result<String>>();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            if line_tx.send(line).is_err() {
                break;
            }
        }
    });

    let mut stdout = std::io::stdout();
    while let Some(line) = line_rx.recv().await {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let body = trimmed.as_bytes();
        let (status, resp_bytes) = post_with_rotation_retry(body).await?;
        if status == StatusCode::ACCEPTED || resp_bytes.is_empty() {
            continue;
        }
        if status != StatusCode::OK {
            let msg = String::from_utf8_lossy(&resp_bytes);
            let err_line = serde_json::to_string(&json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32000, "message": format!("HTTP {status}: {msg}") },
            }))?;
            stdout.write_all(err_line.as_bytes())?;
            stdout.write_all(b"\n")?;
            stdout.flush()?;
            continue;
        }
        stdout.write_all(&resp_bytes)?;
        if !resp_bytes.ends_with(b"\n") {
            stdout.write_all(b"\n")?;
        }
        stdout.flush()?;
    }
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
