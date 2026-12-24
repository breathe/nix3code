//! The client core against a real in-process server (with the fake `claude`): enrollment,
//! a thread with an approval, a server restart the client rides out, and revocation.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nc_claude::testkit::fake::{Fake, Step};
use nc_claude::{SpawnConfig, Transport};
use nc_client::{Client, Connection, DeviceKey};
use nc_protocol::{ItemKind, RequestStatus, ThreadStatus, TurnStatus};
use nc_server::listener::{self, Server};
use nc_server::tailnet::{BoxFuture, Identify};
use nc_server::{Config, Engine, Launcher};
use nc_trust::{Authority, FileKey, Peer, Signer, Verifier, unix_now};
use serde_json::json;
use tokio::sync::oneshot;

const OWNER: &str = "me@example.com";

struct FakeLauncher(Fake);
impl Launcher for FakeLauncher {
    fn launch(&self, cfg: &SpawnConfig) -> std::io::Result<Transport> {
        Ok(self.0.launch(&cfg.start))
    }
}

struct Me;
impl Identify for Me {
    fn whois(&self, _: SocketAddr) -> BoxFuture<'_, Result<Peer, nc_server::tailnet::Error>> {
        Box::pin(async {
            Ok(Peer {
                node: "mac.".into(),
                user: Some(OWNER.into()),
                tags: vec![],
            })
        })
    }
}

/// The platform's key, played by a file key.
struct Key(FileKey);
impl DeviceKey for Key {
    fn public_key(&self) -> Vec<u8> {
        self.0.public_key()
    }
    fn sign(&self, message: &[u8]) -> Vec<u8> {
        self.0.sign(message)
    }
}

struct World {
    dir: std::path::PathBuf,
    engine: Engine,
    root: Vec<u8>,
    addr: SocketAddr,
    stop: Mutex<Option<oneshot::Sender<()>>>,
    stopped: Mutex<Option<tokio::task::JoinHandle<std::io::Result<()>>>>,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl World {
    async fn new(name: &str, fake: &Fake) -> World {
        let dir = std::env::temp_dir().join(format!("nc-client-{name}-{}", std::process::id()));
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
        let w = World {
            dir,
            engine,
            root: Authority::generate().to_bytes(),
            addr: "127.0.0.1:0".parse().unwrap(),
            stop: Mutex::default(),
            stopped: Mutex::default(),
        };
        w.serve().await
    }

    /// Start (or restart) the listener, on the same address once it has one.
    async fn serve(mut self) -> World {
        let authority = Authority::from_bytes(&self.root).unwrap();
        let verifier = Verifier::new(authority.public(), unix_now() - 5);
        let server = Arc::new(Server::new(
            self.engine.clone(),
            authority,
            verifier,
            OWNER.into(),
            Arc::new(Me),
        ));
        let socket = tokio::net::TcpListener::bind(self.addr).await.unwrap();
        self.addr = socket.local_addr().unwrap();
        let (tx, rx) = oneshot::channel();
        *self.stop.lock().unwrap() = Some(tx);
        *self.stopped.lock().unwrap() =
            Some(tokio::spawn(listener::serve(socket, server, async {
                let _ = rx.await;
            })));
        self
    }

    async fn stop(&self) {
        let _ = self.stop.lock().unwrap().take().unwrap().send(());
        let done = self.stopped.lock().unwrap().take().unwrap();
        tokio::time::timeout(Duration::from_secs(5), done)
            .await
            .expect("shutdown finishes with a client connected")
            .unwrap()
            .unwrap();
    }

    fn client(&self, name: &str) -> Client {
        Client::new(self.dir.join(name), Arc::new(Key(FileKey::generate())))
    }

    async fn enrolled(&self, name: &str) -> Client {
        let c = self.client(name);
        let e = c.enroll(&self.addr.to_string(), "test").await.unwrap();
        let code = e.code().to_owned();
        self.engine
            .with_store(|s| s.approve_enrollment(&code, (unix_now() * 1000) as i64))
            .unwrap()
            .unwrap();
        e.wait().await.unwrap();
        c
    }
}

async fn until<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    for _ in 0..250 {
        if let Some(v) = f() {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test]
async fn enroll_connect_and_run_a_thread_with_an_approval() {
    let fake = Fake::default();
    fake.script(vec![
        Step::Tool {
            name: "Write".into(),
            input: json!({"file_path": "a.txt"}),
        },
        Step::Text("All done here".into()),
    ]);
    let w = World::new("thread", &fake).await;
    let c = w.enrolled("app").await;
    assert!(c.enrolled());
    assert_eq!(c.server(), Some(w.addr.to_string()));
    assert!(
        w.dir.join("app/client.json").exists(),
        "the server and token are remembered"
    );

    let mut changes = c.changes().expect("one change stream");
    c.start();
    until("online", || {
        (c.connection().0 == Connection::Online).then_some(())
    })
    .await;
    assert!(c.shell().is_some());

    let p = c
        .add_project(&w.dir.join("project").to_string_lossy(), "project")
        .await
        .unwrap();
    let a = c.add_account("Personal", None).await.unwrap();
    let t = c.create_thread(&p, &a, "A thread", "haiku").await.unwrap();
    until("the thread in the shell", || {
        c.shell().filter(|s| s.threads.iter().any(|x| x.id == t))
    })
    .await;
    c.open_thread(&t).await.unwrap();
    c.send(&t, "write a.txt").await.unwrap();

    let request = until("an approval card", || {
        c.thread(&t).and_then(|d| {
            d.requests
                .into_iter()
                .find(|r| r.status == RequestStatus::Pending)
        })
    })
    .await;
    assert_eq!(request.tool_name, "Write");
    until("waiting in the sidebar", || {
        c.shell()
            .filter(|s| s.threads[0].status == ThreadStatus::Waiting)
    })
    .await;
    c.respond(&t, &request.id, true).await.unwrap();

    let d = until("the turn's end", || {
        c.thread(&t).filter(|d| {
            d.turns
                .first()
                .is_some_and(|x| x.status == TurnStatus::Completed)
        })
    })
    .await;
    let reply = d
        .items
        .iter()
        .rfind(|i| i.kind == ItemKind::AssistantText)
        .unwrap();
    assert_eq!(reply.text, "All done here");
    assert_eq!(
        d,
        w.engine.thread(&t).unwrap().unwrap(),
        "the client's thread is the server's"
    );
    assert_eq!(
        c.shell().unwrap(),
        w.engine.shell().unwrap(),
        "and so is its shell"
    );

    // Changes were reported, coalesced.
    let mut seen = vec![];
    while let Ok(ch) = changes.try_recv() {
        seen.push(ch);
    }
    assert!(seen.contains(&nc_client::Change::Thread(t.clone())));
    assert!(seen.contains(&nc_client::Change::Shell));
}

#[tokio::test]
async fn the_client_rides_out_a_server_restart() {
    let fake = Fake::default();
    let w = World::new("restart", &fake).await;
    let c = w.enrolled("app").await;
    c.start();
    until("online", || {
        (c.connection().0 == Connection::Online).then_some(())
    })
    .await;
    let p = c
        .add_project(&w.dir.join("project").to_string_lossy(), "p")
        .await
        .unwrap();
    let a = c.add_account("a", None).await.unwrap();
    let t = c.create_thread(&p, &a, "t", "haiku").await.unwrap();
    c.open_thread(&t).await.unwrap();

    w.stop().await;
    until("offline", || {
        (c.connection().0 != Connection::Online).then_some(())
    })
    .await;
    // While the client is away, the thread moves on.
    w.engine.send(&t, "hello?").await.unwrap();
    let other = w
        .engine
        .create_thread(&p, &a, "made while offline", "haiku")
        .unwrap();
    let w = w.serve().await;

    until("online again", || {
        (c.connection().0 == Connection::Online).then_some(())
    })
    .await;
    until("caught up", || {
        c.shell()
            .filter(|s| s.threads.iter().any(|x| x.id == other))
    })
    .await;
    let d = until("the open thread resubscribed", || {
        c.thread(&t).filter(|d| {
            d.turns
                .first()
                .is_some_and(|x| x.status == TurnStatus::Completed)
        })
    })
    .await;
    assert_eq!(d, w.engine.thread(&t).unwrap().unwrap());
}

#[tokio::test]
async fn a_revoked_device_stops_trying() {
    let fake = Fake::default();
    let w = World::new("revoked", &fake).await;
    let key = FileKey::generate();
    let public = key.public_key();
    let c = Client::new(w.dir.join("app"), Arc::new(Key(key)));
    let e = c.enroll(&w.addr.to_string(), "test").await.unwrap();
    let code = e.code().to_owned();
    w.engine
        .with_store(|s| s.approve_enrollment(&code, (unix_now() * 1000) as i64))
        .unwrap()
        .unwrap();
    e.wait().await.unwrap();
    c.start();
    until("online", || {
        (c.connection().0 == Connection::Online).then_some(())
    })
    .await;

    w.engine
        .with_store(|s| s.revoke_device(&public, (unix_now() * 1000) as i64))
        .unwrap();
    w.stop().await;
    let _w = w.serve().await;
    let (state, why) = until("refused", || {
        let (s, why) = c.connection();
        (s == Connection::Refused).then_some((s, why))
    })
    .await;
    assert_eq!(state, Connection::Refused);
    assert!(why.unwrap().contains("revoked"));
}

#[tokio::test]
async fn hub_merges_multiple_hosts_and_routes_commands() {
    let fake1 = Fake::default();
    fake1.script(vec![Step::Text("Hello **world**".into())]);
    let fake2 = Fake::default();
    fake2.script(vec![Step::Text("From host two".into())]);
    let w1 = World::new("hub1", &fake1).await;
    let w2 = World::new("hub2", &fake2).await;

    let key = Arc::new(Key(FileKey::generate()));
    let hub = nc_client::Hub::new(w1.dir.join("hub"), key);

    for (w, label) in [(&w1, "one"), (&w2, "two")] {
        let pending = hub.enroll(&w.addr.to_string(), label).await.unwrap();
        let code = pending.code().to_owned();
        w.engine
            .with_store(|s| s.approve_enrollment(&code, (unix_now() * 1000) as i64))
            .unwrap()
            .unwrap();
        pending.wait().await.unwrap();
    }

    until("both hosts online with catalogs", || {
        let hosts = hub.hosts();
        (hosts.len() == 2
            && hosts.iter().all(|h| {
                h.connection.state == nc_client::view::ConnectionState::Online
                    && h.catalog.is_some()
            }))
        .then_some(())
    })
    .await;

    let hosts = hub.hosts();
    let h1 = hosts[0].id.clone();
    let h2 = hosts[1].id.clone();

    let a1 = hub.add_account(&h1, "claude", "work", None).await.unwrap();
    let a2 = hub.add_account(&h2, "claude", "home", None).await.unwrap();

    let t1 = hub
        .start_thread(&nc_client::view::NewThread {
            host_id: h1.clone(),
            path: w1.dir.join("project").to_string_lossy().into_owned(),
            add_dirs: vec![],
            account_id: a1,
            model: "haiku".into(),
            text: "first".into(),
            worktree: false,
            permission_mode: "default".into(),
        })
        .await
        .unwrap();
    let t2 = hub
        .start_thread(&nc_client::view::NewThread {
            host_id: h2.clone(),
            path: w2.dir.join("project").to_string_lossy().into_owned(),
            add_dirs: vec![],
            account_id: a2,
            model: "haiku".into(),
            text: "second".into(),
            worktree: false,
            permission_mode: "plan".into(),
        })
        .await
        .unwrap();

    until("both threads appear in merged shell", || {
        hub.shell().filter(|s| {
            s.threads.iter().any(|r| r.id == t1) && s.threads.iter().any(|r| r.id == t2)
        })
    })
    .await;

    // Pin t1 (older) so it sorts ahead of t2 across hosts.
    hub.pin_thread(&t1, true).await.unwrap();
    hub.rename_thread(&t2, "Renamed on host 2").await.unwrap();

    let shell = until("pin and rename reflected", || {
        hub.shell().filter(|s| {
            s.threads.first().is_some_and(|r| r.id == t1 && r.pinned)
                && s.threads
                    .iter()
                    .any(|r| r.id == t2 && r.title == "Renamed on host 2")
        })
    })
    .await;
    assert_eq!(shell.threads.len(), 2);

    // Open t1 and verify parsed markdown blocks are assembled in ThreadView.
    hub.open_thread(&t1).await.unwrap();
    let view = until("assistant markdown assembled", || {
        hub.thread(&t1).filter(|v| {
            v.items
                .iter()
                .any(|i| i.kind == nc_client::view::ItemKindView::Assistant && !i.blocks.is_empty())
        })
    })
    .await;
    assert!(view.pinned);
    assert_eq!(view.info.account_name, "Claude (work)");

    // Forgetting host 1 drops only host 1's thread.
    hub.forget_host(&h1);
    assert_eq!(hub.hosts().len(), 1);
    let shell = hub.shell().unwrap();
    assert_eq!(shell.threads.len(), 1);
    assert_eq!(shell.threads[0].id, t2);
}

#[tokio::test]
async fn terminal_survives_reconnect_with_gapless_scrollback() {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as B64_STD;

    let fake = Fake::default();
    let w = World::new("term-reconnect", &fake).await;
    let c = Client::new(w.dir.join("app"), Arc::new(Key(FileKey::generate())));
    let e = c.enroll(&w.addr.to_string(), "test").await.unwrap();
    let code = e.code().to_owned();
    w.engine
        .with_store(|s| s.approve_enrollment(&code, (unix_now() * 1000) as i64))
        .unwrap()
        .unwrap();
    e.wait().await.unwrap();
    c.start();
    until("online", || {
        (c.connection().0 == Connection::Online).then_some(())
    })
    .await;

    let opened = c
        .open_terminal(None, Some(&w.dir.join("project").to_string_lossy()), 80, 24)
        .await
        .unwrap();
    let tid = opened.info.terminal_id.clone();
    c.terminal_input(&tid, b"printf '%s_DROP\\n' BEFORE\n")
        .await
        .unwrap();

    until("before drop output received", || {
        c.terminal(&tid)
            .filter(|(_, raw)| nc_client::term::render_plain(raw).contains("BEFORE_DROP"))
    })
    .await;

    // Drop the listener while the terminal keeps running and producing output on the server.
    w.stop().await;
    until("offline", || {
        (c.connection().0 != Connection::Online).then_some(())
    })
    .await;
    w.engine
        .terminal_input(&tid, &B64_STD.encode(b"printf '%s_DROP\\n' DURING\n"))
        .await
        .unwrap();
    // Let the shell process the offline command before the client reconnects.
    tokio::time::sleep(Duration::from_millis(150)).await;

    let w = w.serve().await;
    until("online again", || {
        (c.connection().0 == Connection::Online).then_some(())
    })
    .await;

    // Client automatically resubscribes to the open terminal and picks up DURING_DROP.
    until("during-drop scrollback received", || {
        c.terminal(&tid)
            .filter(|(_, raw)| nc_client::term::render_plain(raw).contains("DURING_DROP"))
    })
    .await;

    // Live output after reconnect continues seamlessly with zero duplicates.
    c.terminal_input(&tid, b"printf '%s_RECONNECT\\n' AFTER && exit 0\n")
        .await
        .unwrap();
    let (info, raw) = until("exited cleanly", || {
        c.terminal(&tid).filter(|(info, raw)| {
            matches!(
                info.status,
                nc_protocol::wire::ops::TerminalStatus::Exited {
                    code: Some(0),
                    signal: None
                }
            ) && nc_client::term::render_plain(raw).contains("AFTER_RECONNECT")
        })
    })
    .await;
    assert_eq!(
        info.status,
        nc_protocol::wire::ops::TerminalStatus::Exited {
            code: Some(0),
            signal: None
        }
    );
    let rendered = nc_client::term::render_plain(&raw);
    for marker in ["BEFORE_DROP", "DURING_DROP", "AFTER_RECONNECT"] {
        assert_eq!(
            rendered.matches(marker).count(),
            1,
            "expected exactly one {marker} across reconnect in:\n{rendered}"
        );
    }

    w.engine.shutdown().await;
}

#[tokio::test]
async fn review_links_track_only_the_requested_turn_on_live_and_late_clients() {
    let fake = Fake::default();
    for _ in 0..2 {
        fake.script(vec![
            Step::Tool {
                name: "Write".into(),
                input: json!({"file_path":"a.txt"}),
            },
            Step::Text("done".into()),
        ]);
    }
    fake.script(vec![Step::Text("received".into())]);
    let w = World::new("review-links", &fake).await;
    let e = &w.engine;
    let p = e.add_project(&w.dir.join("project"), "Project").unwrap();
    let a = e.add_account("Personal", None).unwrap();
    let primary = e.create_thread(&p, &a, "Primary", "haiku").unwrap();
    let peer = e.create_thread(&p, &a, "Peer", "haiku").unwrap();
    let c = w.enrolled("desktop").await;
    c.start();
    until("initial sidebar", || c.shell()).await;
    c.open_thread(&peer).await.unwrap();
    c.send(&peer, "unrelated work").await.unwrap();
    let pending = || {
        c.thread(&peer)?
            .requests
            .into_iter()
            .find(|r| r.status == RequestStatus::Pending)
    };
    let first = until("unrelated approval", pending).await;
    let receipt = e.queue_review(&primary, &peer, "review", "r1").unwrap();
    let links = |client: &Client, id: &str| {
        nc_client::view::shell_view(&client.shell()?, "host", "Mac", None)
            .threads
            .into_iter()
            .find(|r| r.id == id)
            .map(|r| r.reviews)
    };
    let queued = until("queued link", || links(&c, &primary)?.into_iter().next()).await;
    assert_eq!(queued.label, "Queued · Review by Peer");
    assert_eq!(queued.message_id, receipt.id);
    assert_eq!(queued.thread_id, peer);
    c.respond(&peer, &first.id, true).await.unwrap();
    let second = until("review approval", || pending().filter(|r| r.id != first.id)).await;
    let late = w.enrolled("phone").await;
    late.start();
    until("late sidebar", || late.shell()).await;
    for client in [&c, &late] {
        let out = links(client, &primary).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].label, "Needs approval · Review by Peer");
        let back = links(client, &peer).unwrap();
        assert_eq!(back[0].thread_id, primary);
        assert_eq!(back[0].label, "Needs approval · Review for Primary");
        assert_eq!(client.shell().unwrap().reviews, e.shell().unwrap().reviews);
    }
    c.respond(&peer, &second.id, true).await.unwrap();
    for client in [&c, &late] {
        until("review links cleared", || {
            client.shell().filter(|s| s.reviews.is_empty())
        })
        .await;
    }
    until("reply processed", || {
        e.thread(&primary)
            .ok()??
            .turns
            .into_iter()
            .find(|t| t.status == TurnStatus::Completed)
    })
    .await;
    e.shutdown().await;
}

#[tokio::test]
async fn admissions_follow_the_watching_thread_across_reconnect() {
    let w = World::new("watched-admission", &Fake::default()).await;
    let path = w.dir.join("project");
    let project = w.engine.add_project(&path, "Test").unwrap();
    let account = w.engine.add_account("Personal", None).unwrap();
    let watching = w
        .engine
        .create_thread(&project, &account, "Watching", "haiku")
        .unwrap();
    let unrelated = w
        .engine
        .create_thread(&project, &account, "Other", "haiku")
        .unwrap();
    let mut store = nc_store::Store::open(&w.dir.join("home/state.sqlite")).unwrap();
    let job = nc_store::Admission {
        id: "test-task".into(),
        project,
        cwd: path.to_string_lossy().into_owned(),
        target: "main".into(),
        rev: "b".repeat(40),
        owner: watching.clone(),
        started: 1,
        state: "starting".into(),
        result: None,
    };
    store.claim_admission(&job, "once").unwrap();
    store.claim_admission(&job, "retry").unwrap();
    store.admission_progress(&job.id, "running").unwrap();
    let client = w.enrolled("desktop").await;
    client.start();
    until("connected", || client.shell()).await;
    client.open_thread(&unrelated).await.unwrap();
    client.open_thread(&watching).await.unwrap();
    let rows = |id: &str| {
        client
            .thread_shared(id, "host", "Mac", None)
            .map(|t| t.admissions)
    };
    let active = until("active task", || rows(&watching).filter(|r| !r.is_empty())).await;
    assert_eq!(active.len(), 1);
    assert!(active[0].contains("main · bbbbbbbb · running"));
    assert!(rows(&unrelated).unwrap().is_empty());
    w.stop().await;
    store
        .finish_admission(
            &job.id,
            &json!({"came":"not_published","channel":"yes","branch":"no"}),
            2,
            vec![],
        )
        .unwrap();
    let w = w.serve().await;
    until("recovered result", || {
        rows(&watching).filter(|r| {
            r.first()
                .is_some_and(|s| s.contains("Published yes") && s.contains("Landed no"))
        })
    })
    .await;
    assert!(rows(&unrelated).unwrap().is_empty());
    client.stop();
    w.engine.shutdown().await;
}

#[tokio::test]
async fn external_connector_claims_only_its_grant_and_reads_visible_messages() {
    let fake = Fake::default();
    fake.script(vec![Step::Text("answer".into())]);
    let w = World::new("external-client", &fake).await;
    let e = &w.engine;
    let project = e.add_project(&w.dir.join("project"), "Project").unwrap();
    let account = e.add_account("test", None).unwrap();
    let id = e
        .create_thread(&project, &account, "review", "haiku")
        .unwrap();
    let mut agent = nc_client::external::External::new(w.addr.to_string(), id.clone());
    assert!(!agent.connect().await.unwrap());
    let grant = e
        .with_store(|s| {
            s.grant_external(
                &id,
                &hex::decode(agent.public_key()).unwrap(),
                (unix_now() * 1000) as i64,
            )
        })
        .unwrap();
    assert!(agent.connect().await.unwrap());
    let receipt = agent.send("one", "question").await.unwrap();
    assert!(receipt["message_id"].is_string());
    until("provider reply", || {
        e.thread(&id)
            .ok()??
            .items
            .into_iter()
            .find(|i| i.text == "answer")
    })
    .await;
    assert!(agent.connect().await.unwrap());
    let page = agent.read(1).await.unwrap();
    assert_eq!(page["items"][0]["text"], "answer");
    e.revoke_grant(&grant.id).unwrap();
    assert!(agent.send("two", "should fail").await.is_err());
    assert!(!agent.connect().await.unwrap());
    e.shutdown().await;
}
