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
