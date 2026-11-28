//! A throwaway client for trying a real server over the tailnet before the app exists.
//!
//!   devclient <host:port> <key-file> enroll <label>   enroll; prints the code, waits for approval
//!   devclient <host:port> <key-file> shell           connect with the saved token; print the shell
//!
//! The device key and token are kept in `<key-file>` and `<key-file>.token`.

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use futures_util::{SinkExt, StreamExt};
use nc_protocol::wire::{
    COMMAND_METHOD, Command, ServerFrame, UPGRADE_METHOD, WS_PATH, header, ops,
};
use nc_trust::{FileKey, unix_now};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

#[tokio::main]
async fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let (addr, key_path) = (&a[0], std::path::PathBuf::from(&a[1]));
    let key = match std::fs::read_to_string(&key_path) {
        Ok(h) => FileKey::from_bytes(&hex::decode(h.trim()).unwrap()).unwrap(),
        Err(_) => {
            let k = FileKey::generate();
            std::fs::write(&key_path, hex::encode(k.to_bytes())).unwrap();
            k
        }
    };
    let token_path = key_path.with_extension("token");
    match a[2].as_str() {
        "enroll" => {
            let mut ws = connect(addr, &key, None).await;
            let mut n = 0;
            let started: ops::EnrollStarted = serde_json::from_value(
                call(
                    &mut ws,
                    &key,
                    None,
                    &mut n,
                    "enroll.start",
                    json!({"label": a[3]}),
                )
                .await,
            )
            .unwrap();
            println!(
                "code {}  (run: nix-code devices approve {})",
                started.code, started.code
            );
            loop {
                let poll = json!({"enrollment_id": started.enrollment_id});
                match serde_json::from_value(
                    call(&mut ws, &key, None, &mut n, "enroll.poll", poll).await,
                )
                .unwrap()
                {
                    ops::EnrollStatus::Approved { token } => {
                        std::fs::write(&token_path, &token).unwrap();
                        println!("enrolled; token saved");
                        return;
                    }
                    ops::EnrollStatus::Expired => panic!("enrollment expired"),
                    ops::EnrollStatus::Pending => tokio::time::sleep(Duration::from_secs(1)).await,
                }
            }
        }
        "shell" => {
            let token = std::fs::read_to_string(&token_path).expect("enroll first");
            let mut ws = connect(addr, &key, Some(&token)).await;
            let mut n = 0;
            let shell = call(
                &mut ws,
                &key,
                Some(&token),
                &mut n,
                "shell.subscribe",
                json!({}),
            )
            .await;
            println!(
                "shell: seq {} projects {} accounts {} threads {}",
                shell["seq"],
                shell["projects"].as_array().unwrap().len(),
                shell["accounts"].as_array().unwrap().len(),
                shell["threads"].as_array().unwrap().len()
            );
        }
        other => panic!("unknown command {other}"),
    }
}

async fn connect(addr: &str, key: &FileKey, token: Option<&str>) -> Ws {
    let mut req = format!("ws://{addr}{WS_PATH}")
        .into_client_request()
        .unwrap();
    let p = nc_trust::prove(key, token, UPGRADE_METHOD, WS_PATH, b"", unix_now()).unwrap();
    let h = req.headers_mut();
    h.insert(header::KEY, hex::encode(&p.key).parse().unwrap());
    h.insert(header::TS, p.ts.to_string().parse().unwrap());
    h.insert(header::NONCE, hex::encode(p.nonce).parse().unwrap());
    h.insert(header::SIG, B64.encode(&p.sig).parse().unwrap());
    if let Some(t) = token {
        h.insert(header::TOKEN, t.parse().unwrap());
    }
    match tokio_tungstenite::connect_async(req).await {
        Ok((ws, _)) => ws,
        Err(tokio_tungstenite::tungstenite::Error::Http(r)) => {
            panic!(
                "refused: {} {}",
                r.status(),
                String::from_utf8_lossy(r.body().as_deref().unwrap_or_default())
            )
        }
        Err(e) => panic!("connect: {e}"),
    }
}

async fn call(
    ws: &mut Ws,
    key: &FileKey,
    token: Option<&str>,
    n: &mut u64,
    op: &str,
    body: Value,
) -> Value {
    *n += 1;
    let body = body.to_string();
    let p = nc_trust::prove(key, token, COMMAND_METHOD, op, body.as_bytes(), unix_now()).unwrap();
    let cmd = Command {
        id: *n,
        op: op.into(),
        body,
        ts: p.ts,
        nonce: hex::encode(p.nonce),
        sig: B64.encode(&p.sig),
    };
    ws.send(Message::Text(serde_json::to_string(&cmd).unwrap().into()))
        .await
        .unwrap();
    while let Some(Ok(msg)) = ws.next().await {
        let Message::Text(t) = msg else { continue };
        match serde_json::from_str(t.as_str()).unwrap() {
            ServerFrame::Reply { id, ok } if id == *n => return ok,
            ServerFrame::Error { id, code, message } if id == *n => {
                panic!("{op}: {code:?}: {message}")
            }
            _ => {}
        }
    }
    panic!("connection closed")
}
