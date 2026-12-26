//! A server full of canned threads, for looking at the apps without a real Claude.
//!
//!   fixture <home> <port> [name] [small]
//!
//! `name` is what the server calls itself; `small` makes just two threads (a second host).
//!
//! Serves on 127.0.0.1:<port> with the scriptable fake `claude`, approves one enrollment
//! with the run-specific label in NIX3CODE_FIXTURE_LABEL, and fills the log with threads in each state: finished, failed, interrupted,
//! running, and waiting on an approval. Prints `ready` once the threads exist.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use nc_claude::testkit::fake::{Fake, Step};
use nc_claude::{SpawnConfig, Transport};
use nc_protocol::{RequestStatus, ThreadStatus};
use nc_server::listener::{self, Server};
use nc_server::tailnet::{BoxFuture, Identify};
use nc_server::{Config, Engine, Launcher};
use nc_trust::{Authority, Peer, Verifier, unix_now};
use serde_json::json;

const OWNER: &str = "fixture@example.com";

struct FakeLauncher(Fake);
impl Launcher for FakeLauncher {
    fn launch(&self, cfg: &SpawnConfig) -> std::io::Result<Transport> {
        Ok(self.0.launch(&cfg.start))
    }

    fn auth(
        &self,
        _: &Config,
        config_dir: &std::path::Path,
        args: &[&str],
    ) -> Option<tokio::process::Command> {
        Some(nc_server::testkit::fake_auth(config_dir, args))
    }
}

struct Me;
impl Identify for Me {
    fn whois(&self, _: SocketAddr) -> BoxFuture<'_, Result<Peer, nc_server::tailnet::Error>> {
        Box::pin(async {
            Ok(Peer {
                node: "fixture.".into(),
                user: Some(OWNER.into()),
                tags: vec![],
            })
        })
    }
}

const EXPLAIN: &str = r#"## How the event store works

Every change is an **event** appended to one log; the tables you query are *projections* of it, updated in the same transaction. Three things follow:

1. A crash can never leave a projection ahead of the log.
2. Clients fold the same events, so they agree with the server.
3. `rebuild` replays the log into empty tables.

### Appending

```rust
pub fn append(&mut self, events: &[Event]) -> Result<u64> {
    let tx = self.conn.transaction()?;
    for e in events {
        tx.execute("INSERT INTO events (at, type, data) VALUES (?1, ?2, ?3)", params![now(), e.kind(), json(e)])?;
        project(&tx, e)?;
    }
    tx.commit()
}
```

| Table | Holds | Keyed by |
|---|---|---|
| `events` | the log | `seq` |
| `threads` | one row per thread | `id` |
| `items` | messages and tool calls | `id` |

> Streamed text is flushed every 100 ms, so a crash loses at most that much.

- Reads never touch the log.
  - Except `events_after`, which is how clients catch up.
- See [the decisions](https://example.com/decisions) for why SQLite.

---

That's the whole of it; ask if you want the invariants spelled out."#;

struct World {
    engine: Engine,
    fake: Fake,
}

impl World {
    async fn idle(&self, thread: &str) {
        self.until(thread, |s, _| s == ThreadStatus::Idle).await;
    }

    async fn until(&self, thread: &str, done: impl Fn(ThreadStatus, u32) -> bool) {
        for _ in 0..1500 {
            let t = self.engine.thread(thread).unwrap().unwrap().thread;
            if done(t.status, t.pending_requests) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("fixture thread {thread} never settled");
    }

    /// Start a thread and let its first turn run, allowing every tool call.
    async fn finished(
        &self,
        dir: &Path,
        account: &str,
        model: &str,
        text: &str,
        script: Vec<Step>,
    ) -> String {
        let id = self.begin(dir, &[], account, model, text, script).await;
        self.allow_all(&id).await;
        id
    }

    async fn begin(
        &self,
        dir: &Path,
        add_dirs: &[String],
        account: &str,
        model: &str,
        text: &str,
        script: Vec<Step>,
    ) -> String {
        self.fake.script(script);
        let (id, _) = self
            .engine
            .start_thread(dir, add_dirs, account, model, text, false)
            .await
            .unwrap();
        id
    }

    async fn turn(&self, thread: &str, text: &str, script: Vec<Step>) {
        self.fake.script(script);
        self.engine.send(thread, text).await.unwrap();
    }

    async fn allow_all(&self, thread: &str) {
        loop {
            self.until(thread, |s, pending| s == ThreadStatus::Idle || pending > 0)
                .await;
            let d = self.engine.thread(thread).unwrap().unwrap();
            let Some(r) = d
                .requests
                .iter()
                .find(|r| r.status == RequestStatus::Pending)
            else {
                return;
            };
            self.engine.respond(thread, &r.id, true).await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

fn git(dir: &Path, args: &[&str]) {
    let ok = std::process::Command::new(nc_server::testkit::git())
        .current_dir(dir)
        .args([
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@example.com",
        ])
        .args(args)
        .output()
        .unwrap()
        .status
        .success();
    assert!(ok, "git {args:?}");
}

const STORE_BEFORE: &str = "pub fn append(&mut self, events: &[Event]) -> Result<u64> {\n    for e in events {\n        self.conn.execute(INSERT, params![e.kind(), to_json(e)?])?;\n        project(&self.conn, e)?;\n    }\n    self.last_seq()\n}\n";
const STORE_AFTER: &str = "/// Every event and its projections in one transaction: all of the batch, or none of it.\npub fn append(&mut self, events: &[Event]) -> Result<u64> {\n    let tx = self.conn.transaction()?;\n    for e in events {\n        tx.execute(INSERT, params![e.kind(), to_json(e)?])?;\n        project(&tx, e)?;\n    }\n    tx.commit()?;\n    self.last_seq()\n}\n";

/// A thread in a worktree of its own, whose turn edits two files and adds a third.
async fn worktree_thread(w: &World, repo: &Path, account: &str) {
    std::fs::create_dir_all(repo.join("crates/store/src")).unwrap();
    std::fs::write(repo.join("crates/store/src/lib.rs"), STORE_BEFORE).unwrap();
    std::fs::write(
        repo.join("README.md"),
        "# nix3code\n\nA coding-agent environment.\n",
    )
    .unwrap();
    git(repo, &["init", "--quiet", "--initial-branch=main"]);
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "--quiet", "-m", "The store"]);
    w.fake.script(vec![
        tool(
            "Edit",
            json!({"file_path": "crates/store/src/lib.rs", "old_string": "for e in events", "new_string": "let tx = self.conn.transaction()?;"}),
        ),
        Step::Text("`append` now writes each batch in one transaction, and a test checks that a failed projection leaves nothing behind.".into()),
    ]);
    let (t, _) = w
        .engine
        .start_thread(
            repo,
            &[],
            account,
            "opus",
            "Make the store's writes atomic",
            true,
        )
        .await
        .unwrap();
    // What the agent's edits do, while its tool call waits for approval.
    w.until(&t, |_, pending| pending > 0).await;
    let wt = w
        .engine
        .thread(&t)
        .unwrap()
        .unwrap()
        .thread
        .worktree
        .unwrap();
    let wt = Path::new(&wt.path);
    std::fs::write(wt.join("crates/store/src/lib.rs"), STORE_AFTER).unwrap();
    std::fs::write(
        wt.join("README.md"),
        "# nix3code\n\nA coding-agent environment: a Rust server and native clients.\n",
    )
    .unwrap();
    std::fs::create_dir_all(wt.join("crates/store/tests")).unwrap();
    std::fs::write(
        wt.join("crates/store/tests/atomic.rs"),
        "#[test]\nfn a_failed_projection_leaves_nothing() {\n    let mut s = Store::memory();\n    assert!(s.append(&[bad_event()]).is_err());\n    assert_eq!(s.last_seq().unwrap(), 0);\n}\n",
    )
    .unwrap();
    w.allow_all(&t).await;
    for _ in 0..500 {
        let d = w.engine.thread(&t).unwrap().unwrap();
        if d.turns.iter().all(|t| t.checkpoint.is_some()) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the worktree thread's turn was never snapshotted");
}

fn tool(name: &str, input: serde_json::Value) -> Step {
    Step::Tool {
        name: name.into(),
        input,
    }
}

/// A second host: a different machine with its own folders and login.
async fn populate_small(w: &World, src: &Path) {
    let infra = src.join("infra");
    std::fs::create_dir_all(infra.join("modules")).unwrap();
    let login = w.engine.add_account("work").unwrap();
    let t = w
        .finished(
            &infra,
            &login,
            "sonnet",
            "Why did the nightly backup fail?",
            vec![Step::Text(
                "The disk was full; I pruned old snapshots.".into(),
            )],
        )
        .await;
    w.idle(&t).await;
    w.begin(
        &infra,
        &[],
        &login,
        "opus",
        "Upgrade the kernel module build",
        vec![Step::Hang("Building against the new headers".into())],
    )
    .await;
}

async fn populate(w: &World, src: &Path) {
    let dir = |name: &str| {
        let d = src.join(name);
        std::fs::create_dir_all(&d).unwrap();
        d
    };
    let (nix3code, website, notes) = (dir("nix3code"), dir("website"), dir("notes"));
    for sub in ["crates", "apple", "docs", "scripts"] {
        std::fs::create_dir_all(nix3code.join(sub)).unwrap();
    }
    let work = w.engine.add_account("work").unwrap();
    let home = w.engine.add_account("home").unwrap();
    // Two domains to show in the settings, beside the folders the threads here run in: the
    // user's own, and an employer's with a login and credentials of its own.
    let roots = |d: &Path| vec![d.to_string_lossy().into_owned()];
    let authority = |name: &str, family: &str| nc_protocol::DomainAuthority {
        name: name.into(),
        family: family.into(),
    };
    w.engine
        .set_domain(
            None,
            "oss",
            &roots(&dir("oss")),
            &[authority("oss-git-ssh", "ssh"), authority("oss-git", "git")],
        )
        .unwrap();
    let employer = w
        .engine
        .set_domain(
            None,
            "employer",
            &roots(&dir("client")),
            &[
                authority("employer-git-ssh", "ssh"),
                authority("employer-aws", "aws"),
            ],
        )
        .unwrap();
    w.engine
        .add_account_in("employer", Some(&employer))
        .unwrap();

    for (d, a, text) in [
        (&notes, &home, "Summarize this week's notes"),
        (&website, &home, "Why is the build slow on CI?"),
        (&website, &work, "Update the pricing page copy"),
        (&nix3code, &work, "Bump claude to the latest release"),
    ] {
        let id = w
            .finished(
                d,
                a,
                "sonnet",
                text,
                vec![Step::Text("Done. Nothing else needed changing.".into())],
            )
            .await;
        w.idle(&id).await;
    }

    worktree_thread(w, &dir("store"), &work).await;

    // A command left running that finishes after the turn: the agent starts a turn itself.
    let t = w
        .finished(
            &nix3code,
            &work,
            "sonnet",
            "Run the test suite in the background",
            vec![
                Step::Text("Started `cargo test --workspace` in the background.".into()),
                Step::Later {
                    summary:
                        "Background command \"Run the workspace tests\" completed (exit code 0)"
                            .into(),
                    text: "All 72 tests passed.".into(),
                },
            ],
        )
        .await;
    for _ in 0..500 {
        let d = w.engine.thread(&t).unwrap().unwrap();
        if d.turns.len() == 2 && d.thread.status == ThreadStatus::Idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // A long, rich reply.
    let t = w
        .finished(
            &nix3code,
            &work,
            "opus",
            "Explain how the event store works",
            vec![
                Step::Think("The user wants the shape of the store: the log, the projections, and what a crash can lose.".into()),
                Step::Text(EXPLAIN.into()),
            ],
        )
        .await;
    w.idle(&t).await;

    // Tool calls, a second turn, and a failure.
    let t = w
        .finished(
            &nix3code,
            &work,
            "haiku",
            "Fix the flaky enrollment test",
            vec![
                Step::Text("I'll look at the test first.".into()),
                tool("Read", json!({"file_path": "crates/server/tests/wire.rs"})),
                tool("Grep", json!({"pattern": "enroll_poll", "path": "crates"})),
                Step::Text("The poll races the approval. Waiting on the approval event fixes it.".into()),
                tool("Edit", json!({"file_path": "crates/server/tests/wire.rs", "old_string": "sleep(50)", "new_string": "approved.notified().await"})),
                tool("Bash", json!({"command": "cargo nextest run -p nc-server wire", "description": "Run the wire tests"})),
                Step::Text("All three wire tests pass now, **20 runs in a row**.".into()),
            ],
        )
        .await;
    w.idle(&t).await;
    w.turn(
        &t,
        "Now run the whole suite",
        vec![Step::Fail("API Error: 529 Overloaded".into())],
    )
    .await;
    w.idle(&t).await;

    // Interrupted.
    let t = w
        .begin(
            &website,
            &[],
            &home,
            "sonnet",
            "Rewrite the README from scratch",
            vec![Step::Hang(
                "# Website\n\nThis project is the source of".into(),
            )],
        )
        .await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    w.engine.interrupt(&t).await.unwrap();
    w.idle(&t).await;

    // Waiting on an approval, with a second directory.
    let extra = nix3code.join("docs").to_string_lossy().into_owned();
    let t = w
        .begin(
            &nix3code,
            &[extra],
            &work,
            "fable",
            "Install the server as a launchd service",
            vec![
                Step::Text("The plist is written. Loading it needs your say-so.".into()),
                tool("Bash", json!({"command": "launchctl bootstrap gui/501 ~/Library/LaunchAgents/dev.nix3code.server.plist", "description": "Load the launchd agent"})),
                Step::Text("Loaded.".into()),
            ],
        )
        .await;
    w.until(&t, |_, pending| pending > 0).await;

    // Still running.
    w.begin(
        &nix3code,
        &[],
        &home,
        "opus",
        "Refactor the markdown parser into smaller functions",
        vec![
            tool("Read", json!({"file_path": "crates/client/src/markdown.rs"})),
            Step::Hang("The parser is one long `match`. I'll split it into block handling and inline handling, starting with".into()),
        ],
    )
    .await;
    let running = w.engine.shell().unwrap().threads[0].id.clone();
    w.until(&running, |_, pending| pending > 0).await;
    let d = w.engine.thread(&running).unwrap().unwrap();
    w.engine
        .respond(&running, &d.requests[0].id, true)
        .await
        .unwrap();
    // A message sent while it works waits in the queue.
    w.engine
        .send(&running, "Then update the tests to match")
        .await
        .unwrap();
}

#[tokio::main]
async fn main() {
    let label =
        std::env::var("NIX3CODE_FIXTURE_LABEL").expect("fixture requires a fresh enrollment label");
    assert!(uuid::Uuid::parse_str(&label).is_ok());
    let a: Vec<String> = std::env::args().skip(1).collect();
    let (home, port): (std::path::PathBuf, u16) = (a[0].clone().into(), a[1].parse().unwrap());
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    // Directory listings start from $HOME; point it at the fixture's own tree.
    // SAFETY: nothing else is running yet.
    #[allow(unsafe_code)]
    unsafe {
        std::env::set_var("HOME", &home);
        if let Some(name) = a.get(2) {
            std::env::set_var("NIX3CODE_HOST_NAME", name);
        }
    }
    let fake = Fake::default();
    let cfg = Config {
        home: home.join("state"),
        claude: "/nix/store/fake/bin/claude".into(),
        git: nc_server::testkit::git(),
        env: vec![],
        permission_mode: "default".into(),
        interrupt_grace: Duration::from_millis(200),
    };
    let engine = Engine::open(cfg, Arc::new(FakeLauncher(fake.clone()))).unwrap();
    let authority = Authority::generate();
    let verifier = Verifier::new(authority.public(), unix_now() - 5);
    let server = Arc::new(Server::new(
        engine.clone(),
        authority,
        verifier,
        OWNER.into(),
        Arc::new(Me),
    ));
    let socket = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .unwrap();

    let address = socket.local_addr().unwrap();
    let approver = engine.clone();
    tokio::spawn(async move {
        loop {
            let now = (unix_now() * 1000) as i64;
            let approved = approver.with_store(|s| {
                for e in s.pending_enrollments(now).unwrap() {
                    if e.label == label {
                        s.approve_enrollment(&e.code, now).unwrap();
                        return true;
                    }
                }
                false
            });
            if approved {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    let serving = tokio::spawn(listener::serve(socket, server, std::future::pending()));

    let w = World { engine, fake };
    if a.get(3).map(String::as_str) == Some("small") {
        populate_small(&w, &home.join("src")).await;
    } else {
        populate(&w, &home.join("src")).await;
    }
    if std::env::var_os("NIX3CODE_FIXTURE_SIGN_IN").is_some() {
        let id = w.engine.add_account("guided").unwrap();
        w.engine.check_account(&id).await.unwrap();
    }
    println!("ready {address}");
    serving.await.unwrap().unwrap();
}
