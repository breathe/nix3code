//! End-to-end tests for interactive PTY terminals: real PTY I/O, resize & validation, normal
//! vs signal exit status, subscribed-only routing & gapless/duplicate-free scrollback handoff,
//! legacy client isolation, thread-narrowed Biscuit permissions, authorization domain isolation,
//! and cleanup on thread deletion / server shutdown.

use std::net::SocketAddr;
use std::path::Path;
use std::process::Command as StdCommand;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as B64_STD, URL_SAFE_NO_PAD as B64};
use futures_util::{SinkExt, StreamExt};
use nc_claude::testkit::fake::{Fake, Step};
use nc_claude::{SpawnConfig, Transport};
use nc_protocol::wire::{
    COMMAND_METHOD, Command, ErrorCode, ServerFrame, UPGRADE_METHOD, WS_PATH, header, ops,
};
use nc_server::listener::{self, Server};
use nc_server::tailnet::{BoxFuture, Identify};
use nc_server::{Config, Engine, Launcher};
use nc_trust::{ALL_RIGHTS, Authority, FileKey, Peer, Restriction, Signer, Verifier, unix_now};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const OWNER: &str = "me@example.com";

struct FakeLauncher(Fake);
impl Launcher for FakeLauncher {
    fn launch(&self, cfg: &SpawnConfig) -> std::io::Result<Transport> {
        Ok(self.0.launch(&cfg.start))
    }
}

struct StaticPeer(Mutex<Peer>);
impl Identify for StaticPeer {
    fn whois(&self, _: SocketAddr) -> BoxFuture<'_, Result<Peer, nc_server::tailnet::Error>> {
        let p = self.0.lock().unwrap().clone();
        Box::pin(async move { Ok(p) })
    }
}

fn me() -> Peer {
    Peer {
        node: "mac.example.ts.net.".into(),
        user: Some(OWNER.into()),
        tags: vec![],
    }
}

struct World {
    addr: SocketAddr,
    engine: Engine,
    authority: Authority,
    dir: std::path::PathBuf,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn world(name: &str, extra_env: Vec<(String, String)>) -> World {
    let dir = std::env::temp_dir().join(format!("nc-term-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("project")).unwrap();
    let mut env = vec![
        ("SHELL".into(), "/bin/sh".into()),
        (
            "PATH".into(),
            std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()),
        ),
        ("HOME".into(), dir.to_string_lossy().into_owned()),
    ];
    env.extend(extra_env);
    let cfg = Config {
        home: dir.join("home"),
        claude: "/nix/store/fake/bin/claude".into(),
        git: nc_server::testkit::git(),
        env,
        permission_mode: "default".into(),
        interrupt_grace: Duration::from_millis(200),
    };
    let fake = Fake::default();
    fake.script(vec![Step::Text("ok".into())]);
    let engine = Engine::open(cfg, Arc::new(FakeLauncher(fake))).unwrap();
    let authority = Authority::generate();
    let verifier = Verifier::new(authority.public(), unix_now() - 5);
    let peer = Arc::new(StaticPeer(Mutex::new(me())));
    let identify: Arc<dyn Identify> = peer;
    let authority_copy = Authority::from_bytes(&authority.to_bytes()).unwrap();
    let server = Arc::new(Server::new(
        engine.clone(),
        authority,
        verifier,
        OWNER.into(),
        identify,
    ));
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap();
    tokio::spawn(listener::serve(socket, server, std::future::pending()));
    World {
        addr,
        engine,
        authority: authority_copy,
        dir,
    }
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct WsClient {
    ws: Ws,
    key: FileKey,
    token: String,
    next: u64,
    pushed: Vec<ServerFrame>,
}

async fn connect_with(addr: SocketAddr, key: FileKey, token: String) -> WsClient {
    let mut req = format!("ws://{addr}{WS_PATH}")
        .into_client_request()
        .unwrap();
    let p = nc_trust::prove(&key, Some(&token), UPGRADE_METHOD, WS_PATH, b"", unix_now()).unwrap();
    let h = req.headers_mut();
    h.insert(header::KEY, hex::encode(&p.key).parse().unwrap());
    h.insert(header::TS, p.ts.to_string().parse().unwrap());
    h.insert(header::NONCE, hex::encode(p.nonce).parse().unwrap());
    h.insert(header::SIG, B64.encode(&p.sig).parse().unwrap());
    h.insert(header::TOKEN, token.parse().unwrap());
    let (ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    WsClient {
        ws,
        key,
        token,
        next: 0,
        pushed: vec![],
    }
}

impl WsClient {
    async fn call(&mut self, op: &str, body: Value) -> Result<Value, (ErrorCode, String)> {
        self.next += 1;
        let id = self.next;
        let body = body.to_string();
        let p = nc_trust::prove(
            &self.key,
            Some(&self.token),
            COMMAND_METHOD,
            op,
            body.as_bytes(),
            unix_now(),
        )
        .unwrap();
        let cmd = Command {
            id,
            op: op.into(),
            body,
            ts: p.ts,
            nonce: hex::encode(p.nonce),
            sig: B64.encode(&p.sig),
        };
        self.ws
            .send(Message::Text(serde_json::to_string(&cmd).unwrap().into()))
            .await
            .unwrap();
        loop {
            let frame = self.recv().await;
            match frame {
                ServerFrame::Reply { id: got, ok } if got == id => return Ok(ok),
                ServerFrame::Error {
                    id: got,
                    code,
                    message,
                } if got == id => return Err((code, message)),
                other => self.pushed.push(other),
            }
        }
    }

    async fn recv(&mut self) -> ServerFrame {
        loop {
            let msg = self.ws.next().await.expect("ws open").expect("ws frame");
            if let Message::Text(t) = msg {
                return serde_json::from_str(t.as_str()).unwrap();
            }
        }
    }

    async fn next_pushed(&mut self, timeout: Duration) -> Option<ServerFrame> {
        if !self.pushed.is_empty() {
            return Some(self.pushed.remove(0));
        }
        tokio::time::timeout(timeout, self.recv()).await.ok()
    }
}

fn git_cmd(dir: &Path, args: &[&str]) {
    let out = StdCommand::new(nc_server::testkit::git())
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test]
async fn real_pty_io_resize_validation_and_exit_statuses() {
    let w = world("io-exit", vec![]).await;
    let key = FileKey::generate();
    let token = w
        .authority
        .issue(OWNER, &key.public_key(), ALL_RIGHTS)
        .unwrap();
    let mut c = connect_with(w.addr, key, token).await;

    // Validation: 0x0 size is refused.
    let err = c
        .call(
            "terminal.open",
            json!({ "path": w.dir.join("project"), "cols": 0, "rows": 24 }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.0, ErrorCode::BadRequest);

    // Open a real PTY with default 80x24 dimensions.
    let opened: ops::TerminalOpened = serde_json::from_value(
        c.call("terminal.open", json!({ "path": w.dir.join("project") }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!((opened.info.cols, opened.info.rows), (80, 24));
    assert_eq!(opened.info.status, ops::TerminalStatus::Running);
    let tid = opened.info.terminal_id.clone();

    // Valid resize works; invalid resize (0x0) is refused.
    c.call(
        "terminal.resize",
        json!({ "terminal_id": tid, "cols": 120, "rows": 40 }),
    )
    .await
    .unwrap();
    let bad_resize = c
        .call(
            "terminal.resize",
            json!({ "terminal_id": tid, "cols": 0, "rows": 10 }),
        )
        .await
        .unwrap_err();
    assert_eq!(bad_resize.0, ErrorCode::BadRequest);

    // Write a command and exit with code 7.
    c.call(
        "terminal.input",
        json!({
            "terminal_id": tid,
            "data_b64": B64_STD.encode(b"echo PTY_OK_42 && exit 7\n"),
        }),
    )
    .await
    .unwrap();

    let mut collected = B64_STD.decode(&opened.data_b64).unwrap();
    let mut exit_seen = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && exit_seen.is_none() {
        if let Some(frame) = c.next_pushed(Duration::from_millis(250)).await {
            match frame {
                ServerFrame::TerminalOutput {
                    terminal_id,
                    data_b64,
                    ..
                } if terminal_id == tid => {
                    collected.extend(B64_STD.decode(&data_b64).unwrap());
                }
                ServerFrame::TerminalExit {
                    terminal_id,
                    code,
                    signal,
                } if terminal_id == tid => {
                    exit_seen = Some((code, signal));
                }
                _ => {}
            }
        }
    }
    let text = String::from_utf8_lossy(&collected);
    assert!(text.contains("PTY_OK_42"), "got PTY output:\n{text}");
    assert_eq!(exit_seen, Some((Some(7), None)));

    // Retained exited terminal distinguishes code exit from Running and signal exit.
    let list: ops::TerminalListReply =
        serde_json::from_value(c.call("terminal.list", json!({})).await.unwrap()).unwrap();
    let found = list
        .terminals
        .iter()
        .find(|t| t.terminal_id == tid)
        .unwrap();
    assert_eq!(found.cols, 120);
    assert_eq!(found.rows, 40);
    assert_eq!(
        found.status,
        ops::TerminalStatus::Exited {
            code: Some(7),
            signal: None
        }
    );

    // Open a second terminal and kill it with SIGKILL (kill -9 $$) to verify signal status.
    let sig_open: ops::TerminalOpened = serde_json::from_value(
        c.call("terminal.open", json!({ "path": w.dir.join("project") }))
            .await
            .unwrap(),
    )
    .unwrap();
    let sid = sig_open.info.terminal_id.clone();
    c.call(
        "terminal.input",
        json!({
            "terminal_id": sid,
            "data_b64": B64_STD.encode(b"kill -9 $$\n"),
        }),
    )
    .await
    .unwrap();

    let mut sig_exit = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && sig_exit.is_none() {
        if let Some(ServerFrame::TerminalExit {
            terminal_id,
            code,
            signal,
        }) = c.next_pushed(Duration::from_millis(250)).await
            && terminal_id == sid
        {
            sig_exit = Some((code, signal));
        }
    }
    assert_eq!(sig_exit, Some((None, Some(9))));
    let snap: ops::TerminalOpened = serde_json::from_value(
        c.call("terminal.subscribe", json!({ "terminal_id": sid }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        snap.info.status,
        ops::TerminalStatus::Exited {
            code: None,
            signal: Some(9)
        }
    );

    w.engine.shutdown().await;
}

#[tokio::test]
async fn subscribed_only_routing_gapless_handoff_and_legacy_isolation() {
    let w = world("routing", vec![]).await;
    let key_a = FileKey::generate();
    let tok_a = w
        .authority
        .issue(OWNER, &key_a.public_key(), ALL_RIGHTS)
        .unwrap();
    let key_b = FileKey::generate();
    let tok_b = w
        .authority
        .issue(OWNER, &key_b.public_key(), ALL_RIGHTS)
        .unwrap();
    let key_c = FileKey::generate();
    let tok_c = w
        .authority
        .issue(OWNER, &key_c.public_key(), ALL_RIGHTS)
        .unwrap();

    // Legacy / unsubscribed client A only subscribes to shell.
    let mut legacy = connect_with(w.addr, key_a, tok_a).await;
    legacy.call("shell.subscribe", json!({})).await.unwrap();

    // Client B opens a terminal and produces deterministic numbered lines.
    let mut b = connect_with(w.addr, key_b, tok_b).await;
    let opened: ops::TerminalOpened = serde_json::from_value(
        b.call("terminal.open", json!({ "path": w.dir.join("project") }))
            .await
            .unwrap(),
    )
    .unwrap();
    let tid = opened.info.terminal_id.clone();

    b.call(
        "terminal.input",
        json!({
            "terminal_id": tid,
            "data_b64": B64_STD.encode(b"printf 'LINE_%s\\n' 01 02 03\n"),
        }),
    )
    .await
    .unwrap();

    // Wait until B sees LINE_03.
    let mut b_bytes = B64_STD.decode(&opened.data_b64).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !String::from_utf8_lossy(&b_bytes).contains("LINE_03") {
        if let Some(ServerFrame::TerminalOutput {
            terminal_id,
            data_b64,
            ..
        }) = b.next_pushed(Duration::from_millis(200)).await
            && terminal_id == tid
        {
            b_bytes.extend(B64_STD.decode(&data_b64).unwrap());
        }
    }
    assert!(String::from_utf8_lossy(&b_bytes).contains("LINE_03"));

    // Client C attaches mid-session (scrollback handoff), then B emits LINE_04..LINE_05 and exits.
    let mut c = connect_with(w.addr, key_c, tok_c).await;
    let snap: ops::TerminalOpened = serde_json::from_value(
        c.call("terminal.subscribe", json!({ "terminal_id": tid }))
            .await
            .unwrap(),
    )
    .unwrap();
    let mut c_bytes = B64_STD.decode(&snap.data_b64).unwrap();
    let mut c_offset = snap.offset;

    b.call(
        "terminal.input",
        json!({
            "terminal_id": tid,
            "data_b64": B64_STD.encode(b"printf 'LINE_%s\\n' 04 05 && exit 0\n"),
        }),
    )
    .await
    .unwrap();

    let mut c_exited = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !c_exited {
        if let Some(frame) = c.next_pushed(Duration::from_millis(200)).await {
            match frame {
                ServerFrame::TerminalOutput {
                    terminal_id,
                    offset,
                    data_b64,
                } if terminal_id == tid => {
                    assert!(
                        offset >= c_offset,
                        "duplicate/overlapping frame pushed: offset {offset} < {c_offset}"
                    );
                    let chunk = B64_STD.decode(&data_b64).unwrap();
                    c_offset = offset + chunk.len() as u64;
                    c_bytes.extend(chunk);
                }
                ServerFrame::TerminalExit { terminal_id, .. } if terminal_id == tid => {
                    c_exited = true;
                }
                _ => {}
            }
        }
    }
    assert!(c_exited);
    let c_text = String::from_utf8_lossy(&c_bytes);
    for marker in ["LINE_01", "LINE_02", "LINE_03", "LINE_04", "LINE_05"] {
        assert_eq!(
            c_text.matches(marker).count(),
            1,
            "expected exactly one {marker} (no gaps, no duplicates) in:\n{c_text}"
        );
    }

    // Legacy client A must NEVER receive any TerminalOutput or TerminalExit frame.
    assert!(
        legacy
            .next_pushed(Duration::from_millis(200))
            .await
            .is_none(),
        "unsubscribed legacy client received unexpected frame"
    );

    w.engine.shutdown().await;
}

#[tokio::test]
async fn thread_narrowed_permissions_and_domain_isolation() {
    // Seed an ambient AWS secret in the server shell; a domain terminal must strip it.
    let w = world(
        "perms-domain",
        vec![("AWS_SECRET_ACCESS_KEY".into(), "super-secret-leak".into())],
    )
    .await;
    let proj_a = w.dir.join("work-a");
    let proj_b = w.dir.join("work-b");
    std::fs::create_dir_all(&proj_a).unwrap();
    std::fs::create_dir_all(&proj_b).unwrap();

    let dom_a = w
        .engine
        .set_domain(None, "acme", &[proj_a.to_string_lossy().into_owned()], &[])
        .unwrap();
    let acc_a = w
        .engine
        .add_account_for("claude", "acme", None, Some(&dom_a))
        .unwrap();
    let acc_free = w
        .engine
        .add_account_for("claude", "personal", None, None)
        .unwrap();
    let pid_a = w.engine.add_project(&proj_a, "work-a").unwrap();
    let pid_b = w.engine.add_project(&proj_b, "work-b").unwrap();
    let t1 = w
        .engine
        .create_thread(&pid_a, &acc_a, "T1", "haiku")
        .unwrap();
    let t2 = w
        .engine
        .create_thread(&pid_b, &acc_free, "T2", "haiku")
        .unwrap();

    // Owner opens a terminal on t2.
    let owner_key = FileKey::generate();
    let owner_tok = w
        .authority
        .issue(OWNER, &owner_key.public_key(), ALL_RIGHTS)
        .unwrap();
    let mut owner = connect_with(w.addr, owner_key, owner_tok).await;
    let t2_term: ops::TerminalOpened = serde_json::from_value(
        owner
            .call("terminal.open", json!({ "thread_id": t2 }))
            .await
            .unwrap(),
    )
    .unwrap();

    // Mint a token narrowed strictly to thread `t1`.
    let sub_key = FileKey::generate();
    let full_tok = w
        .authority
        .issue(OWNER, &sub_key.public_key(), ALL_RIGHTS)
        .unwrap();
    let t1_tok = nc_trust::attenuate(
        &full_tok,
        w.authority.public(),
        &[Restriction::Thread(t1.clone())],
    )
    .unwrap();
    let mut scoped = connect_with(w.addr, sub_key, t1_tok).await;

    // Scoped token CANNOT touch t2, standalone paths, or unfiltered terminal.list.
    assert_eq!(
        scoped
            .call("terminal.open", json!({ "thread_id": t2 }))
            .await
            .unwrap_err()
            .0,
        ErrorCode::Unauthorized
    );
    assert_eq!(
        scoped
            .call("terminal.open", json!({ "path": proj_b }))
            .await
            .unwrap_err()
            .0,
        ErrorCode::Unauthorized
    );
    assert_eq!(
        scoped
            .call(
                "terminal.input",
                json!({
                    "terminal_id": t2_term.info.terminal_id,
                    "data_b64": B64_STD.encode(b"echo nope\n"),
                }),
            )
            .await
            .unwrap_err()
            .0,
        ErrorCode::Unauthorized
    );
    assert_eq!(
        scoped
            .call(
                "terminal.close",
                json!({ "terminal_id": t2_term.info.terminal_id }),
            )
            .await
            .unwrap_err()
            .0,
        ErrorCode::Unauthorized
    );
    assert_eq!(
        scoped.call("terminal.list", json!({})).await.unwrap_err().0,
        ErrorCode::Unauthorized
    );

    // Scoped token CAN open and operate on a terminal for t1, and that terminal is domain-isolated.
    let t1_term: ops::TerminalOpened = serde_json::from_value(
        scoped
            .call("terminal.open", json!({ "thread_id": t1 }))
            .await
            .unwrap(),
    )
    .unwrap();
    let tid1 = t1_term.info.terminal_id.clone();

    scoped
        .call(
            "terminal.input",
            json!({
                "terminal_id": tid1,
                "data_b64": B64_STD.encode(b"printf 'DOM=%s AWS=%s\\n' \"$NIX3CODE_DOMAIN\" \"${AWS_SECRET_ACCESS_KEY:-STRIPPED}\" && exit 0\n"),
            }),
        )
        .await
        .unwrap();

    let mut out = B64_STD.decode(&t1_term.data_b64).unwrap();
    let mut done = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !done {
        if let Some(frame) = scoped.next_pushed(Duration::from_millis(200)).await {
            match frame {
                ServerFrame::TerminalOutput {
                    terminal_id,
                    data_b64,
                    ..
                } if terminal_id == tid1 => out.extend(B64_STD.decode(&data_b64).unwrap()),
                ServerFrame::TerminalExit { terminal_id, .. } if terminal_id == tid1 => {
                    done = true;
                }
                _ => {}
            }
        }
    }
    let text = String::from_utf8_lossy(&out);
    assert!(
        text.contains("DOM=acme AWS=STRIPPED"),
        "domain isolation failed in PTY:\n{text}"
    );
    assert!(!text.contains("super-secret-leak"));

    w.engine.shutdown().await;
}

#[tokio::test]
async fn delete_thread_cleans_up_live_worktree_terminals() {
    let w = world("cleanup", vec![]).await;
    let repo = w.dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git_cmd(&repo, &["init", "-b", "main"]);
    std::fs::write(repo.join("a.txt"), "hello\n").unwrap();
    git_cmd(&repo, &["add", "a.txt"]);
    git_cmd(
        &repo,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-m",
            "init",
        ],
    );

    let acc = w
        .engine
        .add_account_for("claude", "personal", None, None)
        .unwrap();
    let (tid_thread, _) = w
        .engine
        .start_thread(&repo, &[], &acc, "haiku", "make worktree", true)
        .await
        .unwrap();
    // Wait until the scripted turn finishes so the thread is idle and deletable.
    let deadline = Instant::now() + Duration::from_secs(5);
    let wt_path = loop {
        let d = w.engine.thread(&tid_thread).unwrap().unwrap();
        if d.thread.active_turn_id.is_none() {
            break d.thread.worktree.unwrap().path;
        }
        assert!(Instant::now() < deadline, "worktree turn timed out");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    // Open a live terminal on the worktree thread and verify its cwd is the worktree.
    let opened = w
        .engine
        .open_terminal(Some(&tid_thread), None, 80, 24)
        .await
        .unwrap();
    assert_eq!(opened.info.cwd, wt_path);
    assert_eq!(
        w.engine.list_terminals(Some(&tid_thread)).terminals.len(),
        1
    );

    // Deleting the thread closes the live terminal AND removes the worktree cleanly.
    w.engine.delete_thread(&tid_thread).await.unwrap();
    assert!(
        w.engine
            .list_terminals(Some(&tid_thread))
            .terminals
            .is_empty()
    );
    assert!(!Path::new(&wt_path).exists());

    w.engine.shutdown().await;
}
