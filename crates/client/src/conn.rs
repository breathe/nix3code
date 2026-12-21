//! One WebSocket to the server: the upgrade and every command are signed with the device key
//! (and bound to the token, once enrolled). A task owns the socket; [`Handle`]s send commands
//! to it and get their replies.

use std::collections::HashMap;
use std::sync::{Arc, Weak};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as B64_STD, URL_SAFE_NO_PAD as B64};
use futures_util::{SinkExt, StreamExt};
use nc_protocol::wire::{COMMAND_METHOD, Command, ServerFrame, UPGRADE_METHOD, WS_PATH, header};
use nc_trust::unix_now;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use crate::{DeviceKey, Error, Inner, Result};

struct Signer(Arc<dyn DeviceKey>);

impl nc_trust::Signer for Signer {
    fn public_key(&self) -> Vec<u8> {
        self.0.public_key()
    }

    fn sign(&self, message: &[u8]) -> Vec<u8> {
        self.0.sign(message)
    }
}

struct Out {
    op: String,
    body: String,
    reply: oneshot::Sender<Result<Value>>,
}

#[derive(Clone)]
pub(crate) struct Handle {
    tx: mpsc::UnboundedSender<Out>,
    closed: watch::Receiver<bool>,
}

impl Handle {
    pub(crate) async fn call(&self, op: &str, body: Value) -> Result<Value> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Out {
                op: op.to_owned(),
                body: body.to_string(),
                reply,
            })
            .map_err(|_| Error::Connect("connection closed".into()))?;
        rx.await
            .map_err(|_| Error::Connect("connection closed".into()))?
    }

    pub(crate) async fn closed(&self) {
        let mut c = self.closed.clone();
        let _ = c.wait_for(|closed| *closed).await;
    }
}

/// Connect to `server` (`host:port`). Pushed events go to `sink` when given.
pub(crate) async fn connect(
    server: &str,
    key: Arc<dyn DeviceKey>,
    token: Option<String>,
    sink: Option<Weak<Inner>>,
) -> Result<Handle> {
    let signer = Signer(key);
    let mut req = format!("ws://{server}{WS_PATH}")
        .into_client_request()
        .map_err(|e| Error::Connect(e.to_string()))?;
    let p = nc_trust::prove(
        &signer,
        token.as_deref(),
        UPGRADE_METHOD,
        WS_PATH,
        b"",
        unix_now(),
    )
    .map_err(|e| Error::Io(e.to_string()))?;
    let h = req.headers_mut();
    let hv = |s: String| s.parse().map_err(|_| Error::Io("bad header".into()));
    h.insert(header::KEY, hv(hex::encode(&p.key))?);
    h.insert(header::TS, hv(p.ts.to_string())?);
    h.insert(header::NONCE, hv(hex::encode(p.nonce))?);
    h.insert(header::SIG, hv(B64.encode(&p.sig))?);
    if let Some(t) = &token {
        h.insert(header::TOKEN, hv(t.clone())?);
    }
    let ws = match tokio_tungstenite::connect_async(req).await {
        Ok((ws, _)) => ws,
        Err(tokio_tungstenite::tungstenite::Error::Http(r)) if r.status().as_u16() == 401 => {
            let why = r
                .body()
                .as_deref()
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_default();
            return Err(Error::Refused(why));
        }
        Err(e) => return Err(Error::Connect(e.to_string())),
    };
    let (tx, rx) = mpsc::unbounded_channel();
    let (closed_tx, closed) = watch::channel(false);
    let handle = Handle { tx, closed };
    tokio::spawn(run(ws, signer, token, rx, sink, handle.clone(), closed_tx));
    Ok(handle)
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn run(
    ws: Ws,
    signer: Signer,
    token: Option<String>,
    mut rx: mpsc::UnboundedReceiver<Out>,
    sink: Option<Weak<Inner>>,
    handle: Handle,
    closed: watch::Sender<bool>,
) {
    let (mut tx, mut incoming) = ws.split();
    let mut pending: HashMap<u64, oneshot::Sender<Result<Value>>> = HashMap::new();
    let mut next = 0u64;
    // Hold only a weak sender to ourselves, so the task ends when the client lets go.
    let me = handle.tx.downgrade();
    drop(handle);
    loop {
        tokio::select! {
            out = rx.recv() => {
                let Some(out) = out else { break };
                next += 1;
                let p = match nc_trust::prove(&signer, token.as_deref(), COMMAND_METHOD, &out.op, out.body.as_bytes(), unix_now()) {
                    Ok(p) => p,
                    Err(e) => {
                        let _ = out.reply.send(Err(Error::Io(e.to_string())));
                        continue;
                    }
                };
                let cmd = Command { id: next, op: out.op, body: out.body, ts: p.ts, nonce: hex::encode(p.nonce), sig: B64.encode(&p.sig) };
                let text = serde_json::to_string(&cmd).expect("commands serialize");
                if tx.send(Message::Text(text.into())).await.is_err() {
                    let _ = out.reply.send(Err(Error::Connect("connection closed".into())));
                    break;
                }
                pending.insert(next, out.reply);
            }
            msg = incoming.next() => {
                let text = match msg {
                    Some(Ok(Message::Text(t))) => t,
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(_)) => continue,
                };
                let frame: ServerFrame = match serde_json::from_str(text.as_str()) {
                    Ok(f) => f,
                    Err(e) => {
                        tracing::warn!(error = %e, "unreadable frame from the server");
                        continue;
                    }
                };
                match frame {
                    ServerFrame::Reply { id, ok } => {
                        if let Some(r) = pending.remove(&id) {
                            let _ = r.send(Ok(ok));
                        }
                    }
                    ServerFrame::Error { id, code, message } => {
                        if let Some(r) = pending.remove(&id) {
                            let _ = r.send(Err(Error::Server { code, message }));
                        }
                    }
                    ServerFrame::Event { event } => {
                        if let Some(inner) = sink.as_ref().and_then(Weak::upgrade) {
                            inner.event(&event);
                        }
                    }
                    ServerFrame::Delta { delta } => {
                        if let Some(inner) = sink.as_ref().and_then(Weak::upgrade) {
                            inner.delta(delta);
                        }
                    }
                    ServerFrame::TerminalOutput {
                        terminal_id,
                        offset,
                        data_b64,
                    } => {
                        if let (Some(inner), Ok(bytes)) = (
                            sink.as_ref().and_then(Weak::upgrade),
                            B64_STD.decode(&data_b64),
                        ) {
                            inner.terminal_output(terminal_id, offset, &bytes);
                        }
                    }
                    ServerFrame::TerminalExit {
                        terminal_id,
                        code,
                        signal,
                    } => {
                        if let Some(inner) = sink.as_ref().and_then(Weak::upgrade) {
                            inner.terminal_exit(terminal_id, code, signal);
                        }
                    }
                    ServerFrame::Resync => {
                        // Ask again for every snapshot, off this task (it serves the replies).
                        if let (Some(inner), Some(tx)) = (sink.as_ref().and_then(Weak::upgrade), me.upgrade()) {
                            let h = Handle { tx, closed: closed.subscribe() };
                            tokio::spawn(async move {
                                let _ = inner.resubscribe(&h).await;
                            });
                        }
                    }
                }
            }
        }
    }
    let _ = closed.send(true);
}
