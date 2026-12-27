//! Authenticated WebSocket upgrade, live event/terminal forwarding, device command dispatch,
//! and device enrollment handlers.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as B64_STD, URL_SAFE_NO_PAD as B64};
use futures_util::{SinkExt, StreamExt};
use nc_protocol::wire::{
    COMMAND_METHOD, Command, ErrorCode, ServerFrame, UPGRADE_METHOD, WS_PATH, header, ops,
};
use nc_protocol::{Event, Stored};
use nc_trust::{ENROLL_OPERATIONS, Operation, Proof, Refusal, unix_now};
use serde_json::Value;
use tokio::sync::broadcast::error::RecvError;

use crate::engine::Push;

use super::{Caller, Fail, Server, args, external, now_ms, ok, store_fail};

fn refuse(why: impl std::fmt::Display) -> Response {
    tracing::info!(%why, "refused a connection");
    (StatusCode::UNAUTHORIZED, why.to_string()).into_response()
}

pub(super) async fn upgrade(
    State(server): State<Arc<Server>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let h = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let proof = match (|| {
        let key = hex::decode(h(header::KEY)?).ok()?;
        let ts = h(header::TS)?.parse().ok()?;
        let nonce: [u8; 16] = hex::decode(h(header::NONCE)?).ok()?.try_into().ok()?;
        let sig = B64.decode(h(header::SIG)?).ok()?;
        Some(Proof {
            key,
            ts,
            nonce,
            sig,
        })
    })() {
        Some(p) => p,
        None => return refuse("missing or malformed proof headers"),
    };
    let peer = match server.identify.whois(addr).await {
        Ok(p) => p,
        Err(e) => return refuse(format!("not a tailnet peer: {e}")),
    };
    let token = h(header::TOKEN);
    let now = unix_now();
    let checked = match &token {
        Some(t) => {
            let op = Operation {
                name: "connect".into(),
                thread: None,
            };
            server
                .authorize(t, &proof, UPGRADE_METHOD, WS_PATH, b"", &peer, &op, now)
                .map(drop)
        }
        None => server.may_enroll(&peer).and_then(|()| {
            server
                .verifier
                .check_proof(&proof, UPGRADE_METHOD, WS_PATH, b"", &[], now)
        }),
    };
    if let Err(e) = checked {
        return refuse(e);
    }
    let caller = Caller {
        peer,
        key: proof.key,
        token,
    };
    ws.on_upgrade(move |socket| connection(server, caller, socket))
}

/// What a connection is subscribed to: each with the seq/offset its snapshot was taken at.
#[derive(Default)]
struct Subs {
    shell: Option<u64>,
    threads: HashMap<String, u64>,
    /// Subscribed terminals → byte offset already delivered to this connection.
    terminals: HashMap<String, u64>,
}

/// Events the sidebar needs: everything but item contents.
fn shell_event(e: &Event) -> bool {
    !matches!(
        e,
        Event::ItemStarted { .. }
            | Event::ItemTextAppended { .. }
            | Event::ItemFinished { .. }
            | Event::ToolResultRecorded { .. }
    )
}

async fn connection(server: Arc<Server>, caller: Caller, socket: WebSocket) {
    // Subscribe before any snapshot is read, so nothing between the two is missed.
    let mut pushes = server.engine.subscribe();
    let (mut tx, mut rx) = socket.split();
    let mut subs = Subs::default();
    let mut stopping = server.stop.subscribe();
    loop {
        let frame = tokio::select! {
            // The only change is to `true`: the server is stopping.
            _ = stopping.changed() => {
                let _ = tx.send(Message::Close(None)).await;
                break;
            }
            msg = rx.next() => match msg {
                Some(Ok(Message::Text(text))) => Some(command(&server, &caller, &mut subs, text.as_str()).await),
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                Some(Ok(_)) => None,
            },
            push = pushes.recv() => match push {
                Ok(Push::Event(stored)) => forward(&subs, stored),
                Ok(Push::Delta(delta)) => subs.threads.contains_key(&delta.thread_id).then_some(ServerFrame::Delta { delta }),
                Ok(Push::TerminalOutput { terminal_id, offset, data }) => forward_terminal(&mut subs, terminal_id, offset, &data),
                Ok(Push::TerminalExit { terminal_id, code, signal }) => subs.terminals.contains_key(&terminal_id).then_some(ServerFrame::TerminalExit { terminal_id, code, signal }),
                Err(RecvError::Lagged(_)) => {
                    subs = Subs::default();
                    Some(ServerFrame::Resync)
                }
                Err(RecvError::Closed) => break,
            },
        };
        if let Some(frame) = frame {
            let text = serde_json::to_string(&frame).expect("frames serialize");
            if tx.send(Message::Text(text.into())).await.is_err() {
                break;
            }
        }
    }
}

fn forward(subs: &Subs, stored: Stored) -> Option<ServerFrame> {
    let to_thread = stored
        .event
        .thread_id()
        .and_then(|t| subs.threads.get(t))
        .is_some_and(|&at| stored.seq > at);
    let to_shell = subs.shell.is_some_and(|at| stored.seq > at) && shell_event(&stored.event);
    (to_thread || to_shell).then_some(ServerFrame::Event { event: stored })
}

fn forward_terminal(
    subs: &mut Subs,
    terminal_id: String,
    start_offset: u64,
    data: &[u8],
) -> Option<ServerFrame> {
    let since = subs.terminals.get_mut(&terminal_id)?;
    let end_offset = start_offset.saturating_add(data.len() as u64);
    if end_offset <= *since {
        return None;
    }
    let (emit_offset, slice) = if start_offset < *since {
        let skip = (*since - start_offset) as usize;
        (*since, &data[skip..])
    } else {
        (start_offset, data)
    };
    *since = end_offset;
    Some(ServerFrame::TerminalOutput {
        terminal_id,
        offset: emit_offset,
        data_b64: B64_STD.encode(slice),
    })
}

async fn command(server: &Server, caller: &Caller, subs: &mut Subs, text: &str) -> ServerFrame {
    let cmd: Command = match serde_json::from_str(text) {
        Ok(c) => c,
        Err(e) => {
            return ServerFrame::Error {
                id: 0,
                code: ErrorCode::BadRequest,
                message: format!("bad command: {e}"),
            };
        }
    };
    let id = cmd.id;
    match run(server, caller, subs, &cmd).await {
        Ok(ok) => ServerFrame::Reply { id, ok },
        Err(Fail(code, message)) => ServerFrame::Error { id, code, message },
    }
}

async fn run(
    server: &Server,
    caller: &Caller,
    subs: &mut Subs,
    cmd: &Command,
) -> Result<Value, Fail> {
    let unauthorized = |e: Refusal| Fail(ErrorCode::Unauthorized, e.to_string());
    let proof = Proof {
        key: caller.key.clone(),
        ts: cmd.ts,
        nonce: hex::decode(&cmd.nonce)
            .ok()
            .and_then(|n| n.try_into().ok())
            .ok_or(Fail(ErrorCode::BadRequest, "bad nonce".into()))?,
        sig: B64
            .decode(&cmd.sig)
            .map_err(|_| Fail(ErrorCode::BadRequest, "bad signature encoding".into()))?,
    };
    let body = cmd.body.as_bytes();
    let now = unix_now();
    match &caller.token {
        Some(token) => {
            // The thread a command is about, for thread-narrowed tokens. Global ops (like
            // `usage.summary`) always authorize with `thread: None` so a thread-restricted token
            // cannot spoof its scope by injecting an extra `thread_id` field. `schedule.cancel`
            // derives its thread strictly from `schedule_id` in the store, never from `thread_id`.
            let thread = if cmd.op == "usage.summary" {
                None
            } else if cmd.op == "schedule.cancel" {
                serde_json::from_str::<Value>(&cmd.body).ok().and_then(|v| {
                    v["schedule_id"]
                        .as_str()
                        .and_then(|sid| server.engine.schedule_thread(sid))
                })
            } else {
                serde_json::from_str::<Value>(&cmd.body).ok().and_then(|v| {
                    v["thread_id"].as_str().map(str::to_owned).or_else(|| {
                        v["terminal_id"]
                            .as_str()
                            .and_then(|tid| server.engine.terminal_thread(tid))
                    })
                })
            };
            let op = Operation {
                name: cmd.op.clone(),
                thread,
            };
            server
                .authorize(
                    token,
                    &proof,
                    COMMAND_METHOD,
                    &cmd.op,
                    body,
                    &caller.peer,
                    &op,
                    now,
                )
                .map_err(unauthorized)?;
        }
        None => {
            if !ENROLL_OPERATIONS.contains(&cmd.op.as_str()) {
                return Err(Fail(
                    ErrorCode::Unauthorized,
                    "enroll this device first".into(),
                ));
            }
            server
                .verifier
                .check_proof(&proof, COMMAND_METHOD, &cmd.op, body, &[], now)
                .map_err(unauthorized)?;
        }
    }

    let e = &server.engine;
    match cmd.op.as_str() {
        "external.claim" | "external.read" | "external.send" => {
            external::handle(server, caller, cmd)
        }
        "enroll.start" => enroll_start(server, caller, args(&cmd.body)?),
        "enroll.poll" => enroll_poll(server, caller, args(&cmd.body)?),
        "shell.subscribe" => {
            let _: ops::ShellSubscribe = args(&cmd.body)?;
            let shell = e.shell()?;
            subs.shell = Some(shell.seq);
            ok(shell)
        }
        "thread.subscribe" => {
            let a: ops::ThreadSubscribe = args(&cmd.body)?;
            let detail = e
                .thread(&a.thread_id)?
                .ok_or_else(|| Fail(ErrorCode::NotFound, format!("thread {}", a.thread_id)))?;
            subs.threads.insert(a.thread_id, detail.thread.last_seq);
            ok(detail)
        }
        "thread.admissions" => {
            let a: ops::ThreadSubscribe = args(&cmd.body)?;
            ok(e.admission_rows(&a.thread_id)?)
        }
        "thread.unsubscribe" => {
            let a: ops::ThreadUnsubscribe = args(&cmd.body)?;
            subs.threads.remove(&a.thread_id);
            ok(())
        }
        "project.add" => {
            let a: ops::ProjectAdd = args(&cmd.body)?;
            ok(ops::Created {
                id: e.add_project(std::path::Path::new(&a.path), &a.name)?,
            })
        }
        "account.add" => {
            if e.is_managed() {
                return Err(Fail(
                    ErrorCode::BadRequest,
                    "logins are managed declaratively by nix3code.server.v1; edit your Nix configuration instead".into(),
                ));
            }
            let a: ops::AccountAdd = args(&cmd.body)?;
            if a.config_dir.is_some() {
                return Err(Fail(
                    ErrorCode::BadRequest,
                    "Only nix3code-owned profiles are supported".into(),
                ));
            }
            let id = e.add_account_for(&a.provider, &a.label, a.domain_id.as_deref())?;
            let _ = e.check_account(&id).await;
            ok(ops::Created { id })
        }
        "account.assign" => {
            if e.is_managed() {
                return Err(Fail(
                    ErrorCode::BadRequest,
                    "domain assignments are managed declaratively by nix3code.server.v1; edit your Nix configuration instead".into(),
                ));
            }
            let a: ops::AccountAssign = args(&cmd.body)?;
            e.assign_account(&a.account_id, a.domain_id.as_deref())?;
            ok(())
        }
        "domain.set" => {
            if e.is_managed() {
                return Err(Fail(
                    ErrorCode::BadRequest,
                    "domains are managed declaratively by nix3code.server.v1; edit your Nix configuration instead".into(),
                ));
            }
            let a: ops::DomainSet = args(&cmd.body)?;
            ok(ops::Created {
                id: e.set_domain(a.domain_id.as_deref(), &a.name, &a.roots, &a.authorities)?,
            })
        }
        "domain.check" => {
            let a: ops::DomainCheck = args(&cmd.body)?;
            ok(e.check_domain(&a.domain_id)?)
        }
        "account.check" => {
            let a: ops::AccountCheck = args(&cmd.body)?;
            ok(e.check_account(&a.account_id).await?)
        }
        "account.login.start" => {
            let a: ops::AccountLoginStart = args(&cmd.body)?;
            ok(e.login_start(&a.account_id).await?)
        }
        "account.login.finish" => {
            let a: ops::AccountLoginFinish = args(&cmd.body)?;
            ok(e.login_finish(&a.account_id, &a.code).await?)
        }
        "thread.create" => {
            let a: ops::ThreadCreate = args(&cmd.body)?;
            ok(ops::Created {
                id: e.create_thread(&a.project_id, &a.account_id, &a.title, &a.model)?,
            })
        }
        "thread.start" => {
            let a: ops::ThreadStart = args(&cmd.body)?;
            let (thread_id, turn_id) = e
                .start_thread_with_attachments(
                    std::path::Path::new(&a.path),
                    &a.add_dirs,
                    &a.account_id,
                    &a.model,
                    &a.text,
                    &a.attachments,
                    a.worktree,
                    a.permission_mode.as_deref(),
                )
                .await?;
            ok(ops::Started { thread_id, turn_id })
        }
        "thread.mode" => {
            let a: ops::ThreadModeSet = args(&cmd.body)?;
            e.set_thread_mode(&a.thread_id, &a.permission_mode).await?;
            ok(())
        }
        "turn.diff" => {
            let a: ops::TurnDiffGet = args(&cmd.body)?;
            ok(e.turn_diff(&a.thread_id, &a.turn_id).await?)
        }
        "turn.rollback" => {
            let a: ops::TurnRollback = args(&cmd.body)?;
            e.rollback_turn(&a.thread_id, &a.turn_id, a.to_before)
                .await?;
            ok(())
        }
        "thread.rename" => {
            let a: ops::ThreadRename = args(&cmd.body)?;
            e.rename_thread(&a.thread_id, &a.title)?;
            ok(())
        }
        "thread.pin" => {
            let a: ops::ThreadPin = args(&cmd.body)?;
            e.pin_thread(&a.thread_id, a.pinned)?;
            ok(())
        }
        "thread.archive" => {
            let a: ops::ThreadArchive = args(&cmd.body)?;
            e.archive_thread(&a.thread_id, a.archived).await?;
            ok(())
        }
        "thread.delete" => {
            let a: ops::ThreadDelete = args(&cmd.body)?;
            e.delete_thread(&a.thread_id).await?;
            subs.threads.remove(&a.thread_id);
            ok(())
        }
        "catalog" => {
            let _: ops::Catalog = args(&cmd.body)?;
            ok(e.catalog())
        }
        "fs.list" => {
            let a: ops::FsList = args(&cmd.body)?;
            ok(e.list_dir(a.path.as_deref().map(std::path::Path::new))?)
        }
        "fs.search" => {
            let a: ops::FsSearch = args(&cmd.body)?;
            ok(
                e.search_files(std::path::Path::new(&a.path), &a.query, a.limit)
                    .await?,
            )
        }
        "fs.read" => {
            let a: ops::FsRead = args(&cmd.body)?;
            ok(e.read_file(std::path::Path::new(&a.path), a.start_line, a.end_line)?)
        }
        "thread.send" => {
            let a: ops::ThreadSend = args(&cmd.body)?;
            ok(ops::Created {
                id: e
                    .send_with_attachments(&a.thread_id, &a.text, &a.attachments)
                    .await?,
            })
        }
        "thread.steer" => {
            let a: ops::ThreadSteer = args(&cmd.body)?;
            ok(ops::Created {
                id: e
                    .steer_with_attachments(&a.thread_id, &a.text, &a.attachments)
                    .await?,
            })
        }
        "thread.override_guardian" => {
            let a: ops::ThreadOverrideGuardian = args(&cmd.body)?;
            e.override_guardian_denial(&a.thread_id, &a.item_id).await?;
            ok(())
        }
        "thread.queue.edit" => {
            let a: ops::ThreadQueueEdit = args(&cmd.body)?;
            e.edit_queued(&a.thread_id, &a.message_id, &a.text)?;
            ok(())
        }
        "thread.queue.move" => {
            let a: ops::ThreadQueueMove = args(&cmd.body)?;
            e.move_queued(&a.thread_id, &a.message_id, a.index)?;
            ok(())
        }
        "thread.unqueue" => {
            let a: ops::ThreadUnqueue = args(&cmd.body)?;
            e.unqueue(&a.thread_id, &a.message_id)?;
            ok(())
        }
        "thread.review.cancel" => {
            let a: ops::ThreadReviewCancel = args(&cmd.body)?;
            ok(serde_json::json!({
                "cancelled": e.cancel_review(None, &a.thread_id, &a.message_id)?
            }))
        }
        "usage.summary" => {
            let a: ops::UsageSummaryGet = args(&cmd.body)?;
            ok(e.usage_summary(a.project_id.as_deref(), a.window_hours)?)
        }
        "schedule.list" => {
            let a: ops::ScheduleList = args(&cmd.body)?;
            ok(serde_json::json!({
                "schedules": e.list_schedules(a.thread_id.as_deref(), a.include_inactive)?
            }))
        }
        "schedule.cancel" => {
            let a: ops::ScheduleCancel = args(&cmd.body)?;
            ok(serde_json::json!({
                "cancelled": e.cancel_schedule(&a.schedule_id)?
            }))
        }
        "thread.interrupt" => {
            let a: ops::ThreadInterrupt = args(&cmd.body)?;
            e.interrupt(&a.thread_id).await?;
            ok(())
        }
        "request.respond" => {
            let a: ops::RequestRespond = args(&cmd.body)?;
            e.respond_with(
                &a.thread_id,
                &a.request_id,
                a.allow,
                a.updated_input,
                a.message,
                a.interrupt.unwrap_or(false),
            )
            .await?;
            ok(())
        }
        "terminal.open" => {
            let a: ops::TerminalOpen = args(&cmd.body)?;
            let opened = e
                .open_terminal(
                    a.thread_id.as_deref(),
                    a.path.as_deref().map(std::path::Path::new),
                    a.cols,
                    a.rows,
                )
                .await?;
            subs.terminals
                .insert(opened.info.terminal_id.clone(), opened.offset);
            ok(opened)
        }
        "terminal.list" => {
            let a: ops::TerminalList = args(&cmd.body)?;
            ok(e.list_terminals(a.thread_id.as_deref()))
        }
        "terminal.subscribe" => {
            let a: ops::TerminalSubscribe = args(&cmd.body)?;
            let snap = e.terminal_snapshot(&a.terminal_id)?;
            subs.terminals.insert(a.terminal_id, snap.offset);
            ok(snap)
        }
        "terminal.unsubscribe" => {
            let a: ops::TerminalUnsubscribe = args(&cmd.body)?;
            subs.terminals.remove(&a.terminal_id);
            ok(())
        }
        "terminal.input" => {
            let a: ops::TerminalInput = args(&cmd.body)?;
            e.terminal_input(&a.terminal_id, &a.data_b64).await?;
            ok(())
        }
        "terminal.resize" => {
            let a: ops::TerminalResize = args(&cmd.body)?;
            e.terminal_resize(&a.terminal_id, a.cols, a.rows).await?;
            ok(())
        }
        "terminal.close" => {
            let a: ops::TerminalClose = args(&cmd.body)?;
            e.close_terminal(&a.terminal_id).await?;
            subs.terminals.remove(&a.terminal_id);
            ok(())
        }
        "evidence.overview" => {
            let _: ops::EvidenceOverviewGet = args(&cmd.body)?;
            ok(e.evidence_overview()?)
        }
        "evidence.change" => {
            let a: ops::EvidenceChangeGet = args(&cmd.body)?;
            ok(e.evidence_change(&a.folder, a.target.as_deref()).await?)
        }
        "evidence.detail" => {
            let a: ops::EvidenceDetailGet = args(&cmd.body)?;
            ok(e.evidence_detail(&a.folder, &a.target).await?)
        }
        other => Err(Fail(ErrorCode::BadRequest, format!("unknown op {other}"))),
    }
}

const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";

fn new_code() -> String {
    let bytes = uuid::Uuid::new_v4().into_bytes();
    bytes[..6]
        .iter()
        .map(|b| CODE_ALPHABET[*b as usize % CODE_ALPHABET.len()] as char)
        .collect()
}

fn enroll_start(server: &Server, caller: &Caller, a: ops::EnrollStart) -> Result<Value, Fail> {
    let user = caller.peer.user.clone().ok_or(Fail(
        ErrorCode::Unauthorized,
        "tagged nodes can't enroll".into(),
    ))?;
    let enrollment = nc_store::Enrollment {
        id: uuid::Uuid::new_v4().to_string(),
        code: new_code(),
        device_key: caller.key.clone(),
        user,
        label: a.label,
        created_at: now_ms(),
        approved_at: None,
        token: None,
    };
    server
        .engine
        .with_store(|s| s.create_enrollment(&enrollment))
        .map_err(store_fail)?;
    tracing::info!(code = %enrollment.code, label = %enrollment.label, "enrollment waiting: run `nix3code devices approve {}`", enrollment.code);
    ok(ops::EnrollStarted {
        enrollment_id: enrollment.id,
        code: enrollment.code,
    })
}

fn enroll_poll(server: &Server, caller: &Caller, a: ops::EnrollPoll) -> Result<Value, Fail> {
    let found = server
        .engine
        .with_store(|s| s.enrollment(&a.enrollment_id))
        .map_err(store_fail)?;
    // Only the device that started it may see it.
    let e = found
        .filter(|e| e.device_key == caller.key)
        .ok_or(Fail(ErrorCode::NotFound, "no such enrollment".into()))?;
    if let Some(token) = e.token {
        return ok(ops::EnrollStatus::Approved { token });
    }
    if e.approved_at.is_none() {
        let expired = now_ms() - e.created_at > nc_store::ENROLLMENT_TTL_MS;
        return ok(if expired {
            ops::EnrollStatus::Expired
        } else {
            ops::EnrollStatus::Pending
        });
    }
    let token = server
        .authority
        .issue(&e.user, &e.device_key, nc_trust::ALL_RIGHTS)
        .map_err(|r| Fail(ErrorCode::Internal, r.to_string()))?;
    let ids = nc_trust::revocation_ids(&token, server.authority.public())
        .map_err(|r| Fail(ErrorCode::Internal, r.to_string()))?;
    server
        .engine
        .with_store(|s| s.complete_enrollment(&e.id, &token, &ids[0], now_ms()))
        .map_err(store_fail)?;
    tracing::info!(label = %e.label, user = %e.user, "device enrolled");
    ok(ops::EnrollStatus::Approved { token })
}
