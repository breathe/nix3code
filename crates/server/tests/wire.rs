//! The listener end to end: a WebSocket client enrolls, is approved through the store (as
//! `nix3code devices approve` does), reconnects with its token and runs a thread; and every
//! link of the chain refuses what it should.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use futures_util::{SinkExt, StreamExt};
use nc_claude::testkit::fake::{Fake, Step};
use nc_claude::{SpawnConfig, Transport};
use nc_protocol::Event;
use nc_protocol::wire::{
    COMMAND_METHOD, Command, ErrorCode, ServerFrame, UPGRADE_METHOD, WS_PATH, header, ops,
};
use nc_server::listener::{self, Server};
use nc_server::tailnet::{BoxFuture, Identify};
use nc_server::{Config, Engine, Launcher};
use nc_trust::{Authority, FileKey, Peer, Signer, Verifier, unix_now};
use serde_json::{Value, json};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const OWNER: &str = "me@example.com";

// Shared gate machines can pause the whole fixture under load. Bound each
// expected reply or event, even if unrelated frames keep arriving.
const WIRE_TIMEOUT: Duration = Duration::from_secs(60);

struct FakeLauncher(Fake);
impl Launcher for FakeLauncher {
    fn launch(&self, cfg: &SpawnConfig) -> std::io::Result<Transport> {
        Ok(self.0.launch(&cfg.start))
    }
}

/// Tailscale's answer, settable per test.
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
    server: Arc<Server>,
    peer: Arc<StaticPeer>,
    dir: std::path::PathBuf,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn world(name: &str, fake: &Fake) -> World {
    let dir = std::env::temp_dir().join(format!("nc-wire-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("project")).unwrap();
    let cfg = Config {
        home: dir.join("home"),
        claude: "/nix/store/fake/bin/claude".into(),
        git: nc_server::testkit::git(),
        env: vec![],
        permission_mode: "default".into(),
        interrupt_grace: Duration::from_millis(200),
    };
    let engine = Engine::open(cfg, Arc::new(FakeLauncher(fake.clone()))).unwrap();
    let authority = Authority::generate();
    let verifier = Verifier::new(authority.public(), unix_now() - 5);
    let peer = Arc::new(StaticPeer(Mutex::new(me())));
    let identify: Arc<dyn Identify> = peer.clone();
    let server = Arc::new(Server::new(
        engine.clone(),
        authority,
        verifier,
        OWNER.into(),
        identify,
    ));
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap();
    tokio::spawn(listener::serve(
        socket,
        server.clone(),
        std::future::pending(),
    ));
    World {
        addr,
        engine,
        server,
        peer,
        dir,
    }
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct Client {
    ws: Ws,
    key: FileKey,
    token: Option<String>,
    next: u64,
    /// Frames that arrived while waiting for a reply.
    pushed: Vec<ServerFrame>,
}

async fn connect(addr: SocketAddr, key: FileKey, token: Option<String>) -> Result<Client, u16> {
    let mut req = format!("ws://{addr}{WS_PATH}")
        .into_client_request()
        .unwrap();
    let p = nc_trust::prove(
        &key,
        token.as_deref(),
        UPGRADE_METHOD,
        WS_PATH,
        b"",
        unix_now(),
    )
    .unwrap();
    let h = req.headers_mut();
    h.insert(header::KEY, hex::encode(&p.key).parse().unwrap());
    h.insert(header::TS, p.ts.to_string().parse().unwrap());
    h.insert(header::NONCE, hex::encode(p.nonce).parse().unwrap());
    h.insert(header::SIG, B64.encode(&p.sig).parse().unwrap());
    if let Some(t) = &token {
        h.insert(header::TOKEN, t.parse().unwrap());
    }
    match tokio_tungstenite::connect_async(req).await {
        Ok((ws, _)) => Ok(Client {
            ws,
            key,
            token,
            next: 0,
            pushed: vec![],
        }),
        Err(tokio_tungstenite::tungstenite::Error::Http(r)) => Err(r.status().as_u16()),
        Err(e) => panic!("connect: {e}"),
    }
}

impl Client {
    fn command(&mut self, op: &str, body: &Value) -> Command {
        self.next += 1;
        let body = body.to_string();
        let p = nc_trust::prove(
            &self.key,
            self.token.as_deref(),
            COMMAND_METHOD,
            op,
            body.as_bytes(),
            unix_now(),
        )
        .unwrap();
        Command {
            id: self.next,
            op: op.into(),
            body,
            ts: p.ts,
            nonce: hex::encode(p.nonce),
            sig: B64.encode(&p.sig),
        }
    }

    async fn send_raw(&mut self, cmd: &Command) -> Result<Value, (ErrorCode, String)> {
        self.ws
            .send(Message::Text(serde_json::to_string(cmd).unwrap().into()))
            .await
            .unwrap();
        let deadline = Instant::now() + WIRE_TIMEOUT;
        let expected = format!("reply to {} (command {})", cmd.op, cmd.id);
        loop {
            match self.frame(deadline, &expected).await {
                ServerFrame::Reply { id, ok } if id == cmd.id => return Ok(ok),
                ServerFrame::Error { id, code, message } if id == cmd.id => {
                    return Err((code, message));
                }
                other => self.pushed.push(other),
            }
        }
    }

    async fn call(&mut self, op: &str, body: Value) -> Result<Value, (ErrorCode, String)> {
        let cmd = self.command(op, &body);
        self.send_raw(&cmd).await
    }

    async fn frame(&mut self, deadline: Instant, expected: &str) -> ServerFrame {
        let wait = async {
            loop {
                match self.ws.next().await.expect("connection open").unwrap() {
                    Message::Text(t) => return serde_json::from_str(t.as_str()).unwrap(),
                    _ => continue,
                }
            }
        };
        tokio::time::timeout_at(deadline, wait)
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "timed out after {WIRE_TIMEOUT:?} waiting for {expected}, {} buffered frames",
                    self.pushed.len()
                )
            })
    }

    /// The next pushed event matching `pred`, from what was buffered or what comes next.
    async fn event(&mut self, expected: &str, pred: impl Fn(&Event) -> bool) -> Event {
        let is = |f: &ServerFrame| matches!(f, ServerFrame::Event { event } if pred(&event.event));
        if let Some(i) = self.pushed.iter().position(is) {
            let ServerFrame::Event { event } = self.pushed.remove(i) else {
                unreachable!()
            };
            return event.event;
        }
        let deadline = Instant::now() + WIRE_TIMEOUT;
        loop {
            let f = self.frame(deadline, expected).await;
            if is(&f) {
                let ServerFrame::Event { event } = f else {
                    unreachable!()
                };
                return event.event;
            }
            self.pushed.push(f);
        }
    }
}

/// Enroll a fresh device through the protocol and the store, as a user would.
async fn enroll(w: &World) -> (FileKey, String) {
    let key = FileKey::generate();
    let key_bytes = key.to_bytes();
    let mut c = connect(w.addr, key, None)
        .await
        .expect("an unenrolled device may connect to enroll");
    let started: ops::EnrollStarted = serde_json::from_value(
        c.call("enroll.start", json!({"label": "Test Mac"}))
            .await
            .unwrap(),
    )
    .unwrap();
    let poll = json!({"enrollment_id": started.enrollment_id});
    let status: ops::EnrollStatus =
        serde_json::from_value(c.call("enroll.poll", poll.clone()).await.unwrap()).unwrap();
    assert_eq!(status, ops::EnrollStatus::Pending);
    // The owner runs `nix3code devices approve <code>` on the server.
    w.engine
        .with_store(|s| s.approve_enrollment(&started.code, now_ms()))
        .unwrap()
        .expect("pending");
    let ops::EnrollStatus::Approved { token } =
        serde_json::from_value(c.call("enroll.poll", poll).await.unwrap()).unwrap()
    else {
        panic!("approved")
    };
    (FileKey::from_bytes(&key_bytes).unwrap(), token)
}

fn now_ms() -> i64 {
    (unix_now() * 1000) as i64
}

#[tokio::test]
async fn enroll_then_run_a_thread_with_an_approval() {
    let fake = Fake::default();
    fake.script(vec![
        Step::Tool {
            name: "Write".into(),
            input: json!({"file_path": "a.txt", "content": "hi"}),
        },
        Step::Text("All done here".into()),
    ]);
    let w = world("e2e", &fake).await;

    // Unenrolled, only enrollment is open.
    let mut c = connect(w.addr, FileKey::generate(), None).await.unwrap();
    assert_eq!(
        c.call("shell.subscribe", json!({})).await.unwrap_err().0,
        ErrorCode::Unauthorized
    );

    let (key, token) = enroll(&w).await;
    let mut c = connect(w.addr, key, Some(token))
        .await
        .expect("an enrolled device connects");
    let shell: nc_protocol::Shell =
        serde_json::from_value(c.call("shell.subscribe", json!({})).await.unwrap()).unwrap();
    assert!(shell.threads.is_empty());

    let path = w.dir.join("project").to_string_lossy().into_owned();
    let id = |v: Value| serde_json::from_value::<ops::Created>(v).unwrap().id;
    let project = id(c
        .call("project.add", json!({"path": path, "name": "project"}))
        .await
        .unwrap());
    assert!(
        c.call("account.add", json!({"label":"Personal","config_dir":path}))
            .await
            .is_err()
    );
    let account = id(c
        .call(
            "account.add",
            json!({"label": "Personal", "config_dir": null}),
        )
        .await
        .unwrap());
    let thread = id(c
        .call(
            "thread.create",
            json!({"project_id": project, "account_id": account, "title": "T", "model": "haiku"}),
        )
        .await
        .unwrap());
    let detail: nc_protocol::ThreadDetail = serde_json::from_value(
        c.call("thread.subscribe", json!({"thread_id": thread}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(detail.turns.is_empty());

    c.call(
        "thread.send",
        json!({"thread_id": thread, "text": "write a.txt"}),
    )
    .await
    .unwrap();
    let Event::RequestOpened { request_id, .. } = c
        .event("RequestOpened", |e| {
            matches!(e, Event::RequestOpened { .. })
        })
        .await
    else {
        unreachable!()
    };
    c.call(
        "request.respond",
        json!({"thread_id": thread, "request_id": request_id, "allow": true}),
    )
    .await
    .unwrap();
    c.event("TurnEnded", |e| matches!(e, Event::TurnEnded { .. }))
        .await;

    // Text streamed as deltas, and items reached the thread subscriber as events.
    let deltas: String = c
        .pushed
        .iter()
        .filter_map(|f| match f {
            ServerFrame::Delta { delta } => Some(delta.text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(deltas, "All done here");
    assert!(c.pushed.iter().any(|f| matches!(f, ServerFrame::Event { event } if matches!(event.event, Event::ItemFinished { .. }))));
    let d = w.engine.thread(&thread).unwrap().unwrap();
    assert_eq!(d.turns[0].status, nc_protocol::TurnStatus::Completed);
}

#[tokio::test]
async fn the_shell_gets_thread_level_events_only() {
    let fake = Fake::default();
    let w = world("shell", &fake).await;
    let (key, token) = enroll(&w).await;
    let mut c = connect(w.addr, key, Some(token)).await.unwrap();
    c.call("shell.subscribe", json!({})).await.unwrap();
    let p = w.engine.add_project(&w.dir.join("project"), "p").unwrap();
    let a = w.engine.add_account("a").unwrap();
    let t = w.engine.create_thread(&p, &a, "t", "haiku").unwrap();
    w.engine.send(&t, "hi").await.unwrap();
    c.event("TurnEnded", |e| matches!(e, Event::TurnEnded { .. }))
        .await;
    assert!(c.pushed.iter().any(|f| matches!(f, ServerFrame::Event { event } if matches!(event.event, Event::ThreadCreated { .. }))));
    assert!(
        !c.pushed.iter().any(|f| matches!(f, ServerFrame::Event { event } if matches!(event.event, Event::ItemStarted { .. } | Event::ItemTextAppended { .. }))),
        "no item contents on the shell"
    );
    assert!(
        !c.pushed
            .iter()
            .any(|f| matches!(f, ServerFrame::Delta { .. })),
        "no deltas without a thread subscription"
    );
}

#[tokio::test]
async fn refusals() {
    let fake = Fake::default();
    let w = world("refuse", &fake).await;
    let (key, token) = enroll(&w).await;
    let key_bytes = key.to_bytes();
    let again = || FileKey::from_bytes(&key_bytes).unwrap();

    // Someone else's node can't enroll, nor use a token.
    *w.peer.0.lock().unwrap() = Peer {
        user: Some("other@example.com".into()),
        ..me()
    };
    assert_eq!(
        connect(w.addr, FileKey::generate(), None).await.err(),
        Some(401)
    );
    assert_eq!(
        connect(w.addr, again(), Some(token.clone())).await.err(),
        Some(401)
    );
    // Nor can a tagged node.
    *w.peer.0.lock().unwrap() = Peer {
        node: "ci.".into(),
        user: None,
        tags: vec!["tag:nix3code".into()],
    };
    assert_eq!(
        connect(w.addr, FileKey::generate(), None).await.err(),
        Some(401)
    );
    *w.peer.0.lock().unwrap() = me();

    // Another key can't use this device's token.
    assert_eq!(
        connect(w.addr, FileKey::generate(), Some(token.clone()))
            .await
            .err(),
        Some(401)
    );

    // A replayed command is refused.
    let mut c = connect(w.addr, again(), Some(token.clone())).await.unwrap();
    let cmd = c.command("shell.subscribe", &json!({}));
    c.send_raw(&cmd).await.unwrap();
    assert_eq!(
        c.send_raw(&cmd).await.unwrap_err().0,
        ErrorCode::Unauthorized
    );
    // A command whose body was changed after signing is refused.
    let mut cmd = c.command("project.add", &json!({"path": "/", "name": "x"}));
    cmd.body = json!({"path": "/etc", "name": "x"}).to_string();
    assert_eq!(
        c.send_raw(&cmd).await.unwrap_err().0,
        ErrorCode::Unauthorized
    );

    // Revoked: the open connection's next command fails, and so does reconnecting.
    w.engine
        .with_store(|s| s.revoke_device(&again().public_key(), now_ms()))
        .unwrap();
    assert_eq!(
        c.call("shell.subscribe", json!({})).await.unwrap_err().0,
        ErrorCode::Unauthorized
    );
    assert_eq!(connect(w.addr, again(), Some(token)).await.err(), Some(401));
}

/// Domains over the wire: a client adds one, puts a login in it, and sees both in the shell;
/// a thread started outside the login's domain is refused as a bad request.
#[tokio::test]
async fn a_client_sets_domains_and_assigns_logins() {
    let fake = Fake::default();
    let w = world("domains", &fake).await;
    let (key, token) = enroll(&w).await;
    let mut c = connect(w.addr, key, Some(token)).await.unwrap();
    let work = w.dir.join("work");
    let other = w.dir.join("other");
    for d in [&work, &other] {
        std::fs::create_dir_all(d).unwrap();
    }

    let domain = c
        .call(
            "domain.set",
            json!({"domain_id": null, "name": "oss", "roots": [work],
                   "authorities": [{"name": "oss-git-ssh", "family": "ssh"}]}),
        )
        .await
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let login = c
        .call("account.add", json!({"label": "mine", "config_dir": null}))
        .await
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    c.call(
        "account.assign",
        json!({"account_id": login, "domain_id": domain}),
    )
    .await
    .unwrap();

    let shell: nc_protocol::Shell =
        serde_json::from_value(c.call("shell.subscribe", json!({})).await.unwrap()).unwrap();
    assert_eq!(shell.domains[0].name, "oss");
    assert_eq!(shell.domains[0].authorities[0].name, "oss-git-ssh");
    // The test's server names no routes file, so it has no authority: said, not hidden.
    let checked: ops::DomainChecked = serde_json::from_value(
        c.call("domain.check", json!({"domain_id": domain}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(
        !checked.authorities[0].had,
        "{}",
        checked.authorities[0].detail
    );
    assert_eq!(
        shell.accounts[0].domain_id.as_deref(),
        Some(domain.as_str())
    );

    let refused = c
        .call(
            "thread.start",
            json!({"path": other, "add_dirs": [], "account_id": login, "model": "haiku", "text": "hi"}),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.0, ErrorCode::BadRequest, "{}", refused.1);
    assert!(refused.1.contains("the oss domain"), "{}", refused.1);
}

#[tokio::test]
async fn external_is_thread_bound_revocable_and_never_user_input() {
    let fake = Fake::default();
    fake.script(vec![Step::Text("reviewed".into())]);
    let w = world("external", &fake).await;
    let e = &w.engine;
    let project = e.add_project(&w.dir.join("project"), "Test").unwrap();
    let account = e.add_account("test").unwrap();
    let id = e
        .create_thread(&project, &account, "review", "haiku")
        .unwrap();
    let other = e
        .create_thread(&project, &account, "private", "haiku")
        .unwrap();
    let key = FileKey::generate();
    let public = key.public_key();
    let bytes = key.to_bytes();
    let mut pending = connect(w.addr, key, None).await.unwrap();
    let scope = json!({"thread_id":id});
    assert!(
        pending
            .call("external.claim", scope.clone())
            .await
            .unwrap()
            .is_null()
    );
    let grant = e
        .with_store(|s| s.grant_external(&id, &public, now_ms()))
        .unwrap();
    assert!(
        e.with_store(|s| s.grant_external(&other, &public, now_ms()))
            .is_err()
    );
    assert_eq!(
        e.with_store(|s| s.external_expiry(&id, &public, grant.expires_at))
            .unwrap(),
        None
    );
    let token = pending
        .call("external.claim", scope.clone())
        .await
        .unwrap()
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        connect(w.addr, FileKey::generate(), Some(token.clone()))
            .await
            .is_err()
    );
    let mut c = connect(w.addr, FileKey::from_bytes(&bytes).unwrap(), Some(token))
        .await
        .unwrap();
    for op in [
        "shell.subscribe",
        "thread.subscribe",
        "thread.send",
        "thread.mode",
        "request.respond",
        "terminal.open",
        "grant.list",
        "external.claim",
    ] {
        assert_eq!(
            c.call(op, scope.clone()).await.unwrap_err().0,
            ErrorCode::Unauthorized,
            "{op}"
        );
    }
    for op in ["external.read", "external.send"] {
        assert_eq!(
            c.call(op, json!({"thread_id":other})).await.unwrap_err().0,
            ErrorCode::Unauthorized
        );
    }
    let mut body =
        json!({"thread_id":id,"request_id":"first","text":"review this","sender":"user"});
    assert!(c.call("external.send", body.clone()).await.is_err());
    body.as_object_mut().unwrap().remove("sender");
    let receipt = c.call("external.send", body.clone()).await.unwrap();
    assert_eq!(receipt, c.call("external.send", body).await.unwrap());
    let mut reads = 0;
    let mut last = String::from("no response");
    tokio::time::timeout(WIRE_TIMEOUT, async {
        loop {
            let page = c.call("external.read", scope.clone()).await.unwrap();
            reads += 1;
            // Keep content and credentials out of test failure logs.
            let items = page["items"].as_array().unwrap();
            last = format!(
                "state={}, pending_requests={}, items={}",
                page["state"].as_str().unwrap_or("unknown"),
                page["pending_requests"].as_u64().unwrap(),
                items.len()
            );
            if items.iter().any(|i| i["text"] == "reviewed") {
                assert_eq!(page["items"][0]["sender"]["thread_id"], grant.id);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "timed out after {WIRE_TIMEOUT:?} waiting for external agent reply, \
                completed_reads={reads}, {last}, \
                provider_prompts={}",
            fake.prompts().len()
        )
    });
    let prompts = fake.prompts();
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("external agent") && prompts[0].contains("no user approval"));
    e.revoke_grant(&grant.id).unwrap();
    assert_eq!(
        c.call("external.read", scope.clone()).await.unwrap_err().0,
        ErrorCode::Unauthorized
    );
    assert!(
        pending
            .call("external.claim", scope)
            .await
            .unwrap()
            .is_null()
    );
    e.shutdown().await;
}

#[tokio::test]
async fn thread_scoped_device_token_cannot_call_server_wide_usage_summary() {
    let fake = Fake::default();
    let w = world("usage-scope", &fake).await;
    let (key, owner_token) = enroll(&w).await;
    let key_bytes = key.to_bytes();

    let project = w
        .engine
        .add_project(&w.dir.join("project"), "project")
        .unwrap();
    let account = w.engine.add_account("Personal").unwrap();
    let thread_id = w
        .engine
        .create_thread(&project, &account, "Scoped thread", "haiku")
        .unwrap();

    // Attenuate the enrolled device token to `thread_id` only.
    let scoped_token = nc_trust::attenuate(
        &owner_token,
        w.server.authority.public(),
        &[nc_trust::Restriction::Thread(thread_id.clone())],
    )
    .unwrap();

    let mut scoped = connect(
        w.addr,
        FileKey::from_bytes(&key_bytes).unwrap(),
        Some(scoped_token),
    )
    .await
    .unwrap();

    // Even when spoofing its permitted `thread_id` in the body, `usage.summary` must be denied.
    assert_eq!(
        scoped
            .call("usage.summary", json!({ "thread_id": thread_id }))
            .await
            .unwrap_err()
            .0,
        ErrorCode::Unauthorized
    );
    assert_eq!(
        scoped.call("usage.summary", json!({})).await.unwrap_err().0,
        ErrorCode::Unauthorized
    );

    // Owner token succeeds for valid windows, rejects unknown fields, and rejects out-of-range windows.
    let mut owner = connect(w.addr, key, Some(owner_token)).await.unwrap();
    assert!(
        owner
            .call("usage.summary", json!({ "window_hours": 24 }))
            .await
            .is_ok()
    );
    assert_eq!(
        owner
            .call("usage.summary", json!({ "thread_id": thread_id }))
            .await
            .unwrap_err()
            .0,
        ErrorCode::BadRequest
    );
    assert_eq!(
        owner
            .call("usage.summary", json!({ "window_hours": 0 }))
            .await
            .unwrap_err()
            .0,
        ErrorCode::BadRequest
    );
    assert_eq!(
        owner
            .call("usage.summary", json!({ "window_hours": 10000 }))
            .await
            .unwrap_err()
            .0,
        ErrorCode::BadRequest
    );
    w.engine.shutdown().await;
}

#[tokio::test]
async fn thread_scoped_device_token_schedule_isolation() {
    let fake = Fake::default();
    let w = world("schedule-scope", &fake).await;
    let (key, owner_token) = enroll(&w).await;
    let key_bytes = key.to_bytes();

    let project = w
        .engine
        .add_project(&w.dir.join("project"), "project")
        .unwrap();
    let account = w.engine.add_account("Personal").unwrap();
    let t1 = w
        .engine
        .create_thread(&project, &account, "Thread 1", "haiku")
        .unwrap();
    let t2 = w
        .engine
        .create_thread(&project, &account, "Thread 2", "haiku")
        .unwrap();

    let (s1, _) = w
        .engine
        .create_schedule_for_agent(
            &t1,
            None,
            nc_server::engine::schedules::CreateScheduleRequest {
                prompt: "Task 1",
                interval_secs: 600,
                recurring: false,
                max_runs: None,
                client_request_id: None,
            },
        )
        .unwrap();
    let (s2, _) = w
        .engine
        .create_schedule_for_agent(
            &t2,
            None,
            nc_server::engine::schedules::CreateScheduleRequest {
                prompt: "Task 2",
                interval_secs: 600,
                recurring: false,
                max_runs: None,
                client_request_id: None,
            },
        )
        .unwrap();

    let scoped_token = nc_trust::attenuate(
        &owner_token,
        w.server.authority.public(),
        &[nc_trust::Restriction::Thread(t1.clone())],
    )
    .unwrap();
    let mut scoped = connect(
        w.addr,
        FileKey::from_bytes(&key_bytes).unwrap(),
        Some(scoped_token),
    )
    .await
    .unwrap();

    // Scoped token can list its own thread's schedules, but not server-wide or another thread.
    let mine = scoped
        .call("schedule.list", json!({ "thread_id": t1 }))
        .await
        .unwrap();
    let mine_arr = mine["schedules"].as_array().unwrap();
    assert_eq!(mine_arr.len(), 1);
    assert_eq!(mine_arr[0]["id"], s1.id);

    assert_eq!(
        scoped.call("schedule.list", json!({})).await.unwrap_err().0,
        ErrorCode::Unauthorized
    );
    assert_eq!(
        scoped
            .call("schedule.list", json!({ "thread_id": t2 }))
            .await
            .unwrap_err()
            .0,
        ErrorCode::Unauthorized
    );

    // Scoped token cannot cancel another thread's schedule even by spoofing `thread_id`, nor probe
    // nonexistent schedule ids.
    assert_eq!(
        scoped
            .call(
                "schedule.cancel",
                json!({ "schedule_id": s2.id, "thread_id": t1 })
            )
            .await
            .unwrap_err()
            .0,
        ErrorCode::Unauthorized
    );
    assert_eq!(
        scoped
            .call("schedule.cancel", json!({ "schedule_id": s2.id }))
            .await
            .unwrap_err()
            .0,
        ErrorCode::Unauthorized
    );
    assert_eq!(
        scoped
            .call("schedule.cancel", json!({ "schedule_id": "nonexistent" }))
            .await
            .unwrap_err()
            .0,
        ErrorCode::Unauthorized
    );

    // Scoped token CAN cancel its own thread's schedule.
    let cancelled = scoped
        .call("schedule.cancel", json!({ "schedule_id": s1.id }))
        .await
        .unwrap();
    assert_eq!(cancelled["cancelled"], true);

    // Owner token sees all schedules, rejects unknown fields, and cancels t2's schedule.
    let mut owner = connect(w.addr, key, Some(owner_token)).await.unwrap();
    let active = owner.call("schedule.list", json!({})).await.unwrap();
    assert_eq!(active["schedules"].as_array().unwrap().len(), 1);
    assert_eq!(active["schedules"][0]["id"], s2.id);

    assert_eq!(
        owner
            .call(
                "schedule.cancel",
                json!({ "schedule_id": s2.id, "extra": 1 })
            )
            .await
            .unwrap_err()
            .0,
        ErrorCode::BadRequest
    );
    let c2 = owner
        .call("schedule.cancel", json!({ "schedule_id": s2.id }))
        .await
        .unwrap();
    assert_eq!(c2["cancelled"], true);

    w.engine.shutdown().await;
}
