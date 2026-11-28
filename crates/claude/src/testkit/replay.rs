//! A fake `claude` that serves a recorded fixture.
//!
//! It writes the recorded `recv` lines in order, and at each recorded `send` it waits for the
//! adapter to write a line of the same shape (type and subtype, and the permission behaviour).
//! Contents are not compared: ids and paths differ between runs; the scenarios check meaning.

use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::task::JoinHandle;

use super::fixture::Line;
use crate::session::Transport;

const WAIT: Duration = Duration::from_secs(10);

/// The adapter-side transport, and the fake's task, which reports a mismatch as an error.
pub fn transport(lines: Vec<Line>) -> (Transport, JoinHandle<Result<(), String>>) {
    let (adapter_out, fake_in) = tokio::io::duplex(1 << 20);
    let (fake_out, adapter_in) = tokio::io::duplex(1 << 20);
    let task = tokio::spawn(serve(lines, fake_in, fake_out));
    let t = Transport {
        stdin: Box::new(adapter_out),
        stdout: Box::new(adapter_in),
        stderr: None,
        child: None,
    };
    (t, task)
}

async fn serve(
    lines: Vec<Line>,
    from_adapter: tokio::io::DuplexStream,
    mut to_adapter: tokio::io::DuplexStream,
) -> Result<(), String> {
    let mut reader = BufReader::new(from_adapter).lines();
    // Our control request ids as recorded → as sent in this run.
    let mut ids: Vec<(String, String)> = vec![];
    for (n, line) in lines.into_iter().enumerate() {
        match line.dir.as_str() {
            "recv" => {
                let mut msg = line.msg;
                if msg["type"] == "control_response"
                    && let Some(id) = msg["response"]["request_id"].as_str()
                    && let Some((_, now)) = ids.iter().find(|(then, _)| then == id)
                {
                    msg["response"]["request_id"] = Value::String(now.clone());
                }
                let out = format!("{msg}\n");
                to_adapter
                    .write_all(out.as_bytes())
                    .await
                    .map_err(|e| format!("line {n}: write: {e}"))?;
            }
            "send" => {
                let got = match tokio::time::timeout(WAIT, reader.next_line()).await {
                    Ok(Ok(Some(l))) => l,
                    Ok(_) => {
                        return Err(format!(
                            "line {n}: adapter closed stdin; expected {}",
                            shape(&line.msg)
                        ));
                    }
                    Err(_) => {
                        return Err(format!(
                            "line {n}: adapter sent nothing; expected {}",
                            shape(&line.msg)
                        ));
                    }
                };
                let got: Value = serde_json::from_str(&got)
                    .map_err(|e| format!("line {n}: adapter sent bad JSON: {e}"))?;
                if shape(&got) != shape(&line.msg) {
                    return Err(format!(
                        "line {n}: expected {}, adapter sent {}",
                        shape(&line.msg),
                        shape(&got)
                    ));
                }
                if let (Some(then), Some(now)) =
                    (line.msg["request_id"].as_str(), got["request_id"].as_str())
                {
                    ids.push((then.to_owned(), now.to_owned()));
                }
            }
            _ => {}
        }
    }
    // Like the CLI: exit once stdin closes. Anything sent after the fixture's end is a mismatch.
    match tokio::time::timeout(WAIT, reader.next_line()).await {
        Ok(Ok(None)) | Ok(Err(_)) => Ok(()),
        Ok(Ok(Some(l))) => Err(format!("adapter sent past the end of the fixture: {l}")),
        Err(_) => Err("adapter never closed stdin".into()),
    }
}

/// What must match between a recorded and an actual `send`.
pub fn shape(v: &Value) -> String {
    let t = v["type"].as_str().unwrap_or("?");
    match t {
        "control_request" => format!(
            "control_request:{}",
            v["request"]["subtype"].as_str().unwrap_or("?")
        ),
        "control_response" => {
            let r = &v["response"];
            let mut s = format!("control_response:{}", r["subtype"].as_str().unwrap_or("?"));
            if let Some(b) = r["response"]["behavior"].as_str() {
                s = format!("{s}:{b}");
            }
            s
        }
        _ => t.to_owned(),
    }
}
