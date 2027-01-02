//! The engine against the scriptable fake `claude`: turns, approvals, interrupts, a provider
//! that dies, and a server that dies mid-turn and picks up where it left off.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use nc_claude::testkit::fake::{Fake, Step};
use nc_claude::{SpawnConfig, Start, Transport};
use nc_protocol::{Event, ItemKind, ItemStatus, RequestStatus, Stored, ThreadStatus, TurnStatus};
use nc_server::engine::CONTINUE_PROMPT;
use nc_server::{Config, Engine, Launcher, Push};
use serde_json::json;
use tokio::sync::broadcast;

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

struct World {
    home: PathBuf,
    project: PathBuf,
}

impl World {
    fn new(name: &str) -> World {
        let base = std::env::temp_dir().join(format!("nc-engine-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let project = base.join("project");
        std::fs::create_dir_all(&project).unwrap();
        World {
            home: base.join("home"),
            project,
        }
    }

    fn engine(&self, fake: &Fake) -> Engine {
        let cfg = Config {
            home: self.home.clone(),
            claude: "/nix/store/fake-claude/bin/claude".into(),
            git: nc_server::testkit::git(),
            env: vec![],
            permission_mode: "default".into(),
            interrupt_grace: Duration::from_millis(200),
        };
        Engine::open(cfg, Arc::new(FakeLauncher(fake.clone()))).unwrap()
    }

    /// A project, an account and a thread.
    fn thread(&self, e: &Engine) -> String {
        let p = e.add_project(&self.project, "project").unwrap();
        let a = e.add_account("Personal").unwrap();
        e.create_thread(&p, &a, "A thread", "haiku").unwrap()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.home.parent().unwrap());
    }
}

async fn until(
    rx: &mut broadcast::Receiver<Push>,
    what: &str,
    pred: impl Fn(&Event) -> bool,
) -> Event {
    let wait = async {
        loop {
            if let Push::Event(Stored { event, .. }) = rx.recv().await.expect("event stream")
                && pred(&event)
            {
                return event;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(5), wait)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

fn turn_ended(e: &Event) -> bool {
    matches!(e, Event::TurnEnded { .. })
}

#[tokio::test]
async fn a_turn_streams_text_into_the_log() {
    let w = World::new("text");
    let fake = Fake::default();
    fake.script(vec![Step::Text("Hello there, friend".into())]);
    let e = w.engine(&fake);
    let t = w.thread(&e);
    let mut rx = e.subscribe();
    let mut all = e.subscribe();

    e.send(&t, "hi").await.unwrap();
    until(&mut rx, "turn end", turn_ended).await;

    let d = e.thread(&t).unwrap().unwrap();
    assert_eq!(d.thread.status, ThreadStatus::Idle);
    assert_eq!(d.turns[0].status, TurnStatus::Completed);
    let items: Vec<_> = d
        .items
        .iter()
        .map(|i| (i.kind, i.status, i.text.as_str()))
        .collect();
    assert_eq!(
        items,
        [
            (ItemKind::UserText, ItemStatus::Done, "hi"),
            (
                ItemKind::AssistantText,
                ItemStatus::Done,
                "Hello there, friend"
            )
        ]
    );
    assert_eq!(
        fake.starts(),
        [Start::New {
            session_id: d.thread.provider_session_id.clone()
        }]
    );
    let first_delta = loop {
        if let Push::Delta(d) = all.recv().await.unwrap() {
            break d;
        }
    };
    assert_eq!(first_delta.text, "Hello ", "deltas are published live");
}

#[tokio::test]
async fn approvals_allow_and_deny() {
    let w = World::new("approve");
    let fake = Fake::default();
    let write = || Step::Tool {
        name: "Write".into(),
        input: json!({"file_path": "a.txt", "content": "hi"}),
    };
    fake.script(vec![write(), Step::Text("done".into())]);
    fake.script(vec![write(), Step::Text("ok, not writing".into())]);
    let e = w.engine(&fake);
    let t = w.thread(&e);
    let mut rx = e.subscribe();

    for allow in [true, false] {
        e.send(&t, "write a.txt").await.unwrap();
        let Event::RequestOpened {
            request_id,
            item_id,
            tool_name,
            ..
        } = until(&mut rx, "approval", |e| {
            matches!(e, Event::RequestOpened { .. })
        })
        .await
        else {
            unreachable!()
        };
        assert_eq!(tool_name, "Write");
        assert!(item_id.is_some(), "the request points at its tool call");
        assert_eq!(
            e.thread(&t).unwrap().unwrap().thread.status,
            ThreadStatus::Waiting
        );
        e.respond(&t, &request_id, allow).await.unwrap();
        until(&mut rx, "turn end", turn_ended).await;
    }

    let d = e.thread(&t).unwrap().unwrap();
    let statuses: Vec<_> = d.requests.iter().map(|r| r.status).collect();
    assert_eq!(statuses, [RequestStatus::Allowed, RequestStatus::Denied]);
    let results: Vec<_> = d
        .items
        .iter()
        .filter(|i| i.kind == ItemKind::ToolCall)
        .map(|i| i.is_error)
        .collect();
    assert_eq!(results, [false, true]);
    assert!(d.turns.iter().all(|t| t.status == TurnStatus::Completed));
    assert_eq!(fake.starts().len(), 1, "both turns ran in one process");
    assert!(matches!(fake.starts()[0], Start::New { .. }));
}

#[tokio::test]
async fn interrupt_keeps_the_partial_text() {
    let w = World::new("interrupt");
    let fake = Fake::default();
    fake.script(vec![Step::Hang("Once upon a time".into())]);
    let e = w.engine(&fake);
    let t = w.thread(&e);
    let mut rx = e.subscribe();

    e.send(&t, "tell me a story").await.unwrap();
    until(&mut rx, "assistant text", |e| {
        matches!(
            e,
            Event::ItemStarted {
                kind: ItemKind::AssistantText,
                ..
            }
        )
    })
    .await;
    e.interrupt(&t).await.unwrap();
    until(&mut rx, "turn end", turn_ended).await;

    let d = e.thread(&t).unwrap().unwrap();
    assert_eq!(d.turns[0].status, TurnStatus::Interrupted);
    let reply = &d.items[1];
    assert_eq!(
        (reply.status, reply.text.as_str()),
        (ItemStatus::Aborted, "Once upon a time")
    );
}

#[tokio::test]
async fn a_provider_that_dies_fails_the_turn_and_the_next_one_resumes() {
    let w = World::new("provider-exit");
    let fake = Fake::default();
    fake.script(vec![Step::Text("about to".into()), Step::Exit]);
    fake.script(vec![Step::Text("back".into())]);
    let e = w.engine(&fake);
    let t = w.thread(&e);
    let mut rx = e.subscribe();

    e.send(&t, "go").await.unwrap();
    until(&mut rx, "turn end", turn_ended).await;
    let d = e.thread(&t).unwrap().unwrap();
    assert_eq!(d.turns[0].status, TurnStatus::Failed);
    assert_eq!(d.turns[0].cause.as_deref(), Some("provider_exited"));

    // The pump forgets the dead session; give it a moment.
    tokio::time::sleep(Duration::from_millis(50)).await;
    e.send(&t, "again").await.unwrap();
    until(&mut rx, "turn end", turn_ended).await;
    let d = e.thread(&t).unwrap().unwrap();
    assert_eq!(d.turns[1].status, TurnStatus::Completed);
    let sid = d.thread.provider_session_id;
    assert_eq!(
        fake.starts(),
        [
            Start::New {
                session_id: sid.clone()
            },
            Start::Resume { session_id: sid }
        ]
    );
}

/// Phase 1's done criterion, in miniature: the server dies mid-turn, a new one starts on the
/// same home, ends the cut-short turn, resumes the provider session and continues.
#[tokio::test]
async fn a_server_restart_mid_turn_picks_up_where_it_left_off() {
    let w = World::new("restart");
    let fake = Fake::default();
    fake.script(vec![Step::Hang("Working on it".into())]);
    fake.script(vec![Step::Text("Picked up again".into())]);

    let e = w.engine(&fake);
    let t = w.thread(&e);
    let mut rx = e.subscribe();
    let first = e.send(&t, "do the thing").await.unwrap();
    // Wait for streamed text to reach the log (it is written in batches every 100 ms; a crash
    // loses at most the last batch).
    until(&mut rx, "streamed text in the log", |e| {
        matches!(e, Event::ItemTextAppended { .. })
    })
    .await;
    drop(rx);
    drop(e); // the server dies: nothing is settled, nothing is closed gracefully

    let e = w.engine(&fake);
    let mut rx = e.subscribe();
    e.recover().await.unwrap();
    until(&mut rx, "continuation end", |e| {
        matches!(e, Event::TurnEnded { cause: None, .. })
    })
    .await;

    let d = e.thread(&t).unwrap().unwrap();
    assert_eq!(d.turns.len(), 2);
    assert_eq!(d.turns[0].id, first);
    assert_eq!(
        (d.turns[0].status, d.turns[0].cause.as_deref()),
        (TurnStatus::Interrupted, Some("server_restart"))
    );
    assert_eq!(d.turns[1].continues.as_deref(), Some(first.as_str()));
    assert_eq!(d.turns[1].status, TurnStatus::Completed);
    assert_eq!(d.thread.status, ThreadStatus::Idle);
    let sid = d.thread.provider_session_id.clone();
    assert_eq!(
        fake.starts().last(),
        Some(&Start::Resume { session_id: sid })
    );
    assert_eq!(
        fake.prompts().last().map(String::as_str),
        Some(CONTINUE_PROMPT)
    );
    let texts: Vec<_> = d.items.iter().map(|i| i.text.as_str()).collect();
    assert_eq!(
        texts,
        [
            "do the thing",
            "Working on it",
            CONTINUE_PROMPT,
            "Picked up again"
        ]
    );
    assert_eq!(
        d.items[1].status,
        ItemStatus::Aborted,
        "the cut-short reply is kept, marked aborted"
    );
}

#[tokio::test]
async fn a_session_the_provider_never_saved_starts_afresh_under_the_same_id() {
    let w = World::new("unsaved");
    let fake = Fake::default();
    fake.script(vec![Step::Hang("Working".into())]);
    let e = w.engine(&fake);
    let t = w.thread(&e);
    let mut rx = e.subscribe();
    e.send(&t, "go").await.unwrap();
    until(&mut rx, "assistant text", |e| matches!(e, Event::ItemStarted { .. } if !matches!(e, Event::ItemStarted { kind: ItemKind::UserText, .. }))).await;
    drop((rx, e));

    // A fresh fake knows no sessions, as if the provider died before saving this one.
    let fresh = Fake::default();
    fresh.script(vec![Step::Text("starting over".into())]);
    let e = w.engine(&fresh);
    let mut rx = e.subscribe();
    e.recover().await.unwrap();
    until(&mut rx, "continuation end", |e| {
        matches!(e, Event::TurnEnded { cause: None, .. })
    })
    .await;
    let sid = e.thread(&t).unwrap().unwrap().thread.provider_session_id;
    assert_eq!(
        fresh.starts(),
        [
            Start::Resume {
                session_id: sid.clone()
            },
            Start::New { session_id: sid }
        ]
    );
    assert_eq!(
        e.thread(&t).unwrap().unwrap().turns[1].status,
        TurnStatus::Completed
    );
}

#[tokio::test]
async fn commands_are_refused_when_they_dont_fit() {
    let w = World::new("refuse");
    let fake = Fake::default();
    fake.script(vec![Step::Hang("busy".into())]);
    let e = w.engine(&fake);
    let t = w.thread(&e);
    assert!(matches!(
        e.interrupt(&t).await,
        Err(nc_server::Error::NotRunning(_))
    ));
    e.send(&t, "one").await.unwrap();
    assert!(matches!(
        e.unqueue(&t, "no-such-message"),
        Err(nc_server::Error::NotFound(_))
    ));
    assert!(matches!(
        e.respond(&t, "no-such-request", true).await,
        Err(nc_server::Error::NotRunning(_))
    ));
    assert!(matches!(
        e.send("no-thread", "x").await,
        Err(nc_server::Error::NotFound(_))
    ));
    e.shutdown().await;
}

#[tokio::test]
async fn an_interrupt_claude_never_answers_kills_the_session() {
    let w = World::new("deaf");
    let fake = Fake::default();
    fake.script(vec![Step::Deaf("stuck".into())]);
    fake.script(vec![Step::Text("fine now".into())]);
    let e = w.engine(&fake);
    let t = w.thread(&e);
    let mut rx = e.subscribe();
    e.send(&t, "go").await.unwrap();
    until(&mut rx, "assistant text", |e| {
        matches!(
            e,
            Event::ItemStarted {
                kind: ItemKind::AssistantText,
                ..
            }
        )
    })
    .await;
    e.interrupt(&t).await.unwrap();
    let end = until(&mut rx, "turn end", turn_ended).await;
    assert!(
        matches!(end, Event::TurnEnded { cause: Some(ref c), .. } if c == "interrupt_unanswered"),
        "{end:?}"
    );

    e.send(&t, "again").await.unwrap();
    until(&mut rx, "turn end", turn_ended).await;
    let d = e.thread(&t).unwrap().unwrap();
    assert_eq!(d.turns[1].status, TurnStatus::Completed);
    assert!(
        matches!(fake.starts().last(), Some(Start::Resume { .. })),
        "a new process resumed"
    );
}

#[tokio::test]
async fn empty_thinking_blocks_are_not_shown() {
    let w = World::new("thinking");
    let fake = Fake::default();
    fake.script(vec![
        Step::Think(String::new()),
        Step::Think("pondering".into()),
        Step::Text("hi".into()),
    ]);
    let e = w.engine(&fake);
    let t = w.thread(&e);
    let mut rx = e.subscribe();
    e.send(&t, "think").await.unwrap();
    until(&mut rx, "turn end", turn_ended).await;
    let d = e.thread(&t).unwrap().unwrap();
    let items: Vec<_> = d.items.iter().map(|i| (i.kind, i.text.as_str())).collect();
    assert_eq!(
        items,
        [
            (ItemKind::UserText, "think"),
            (ItemKind::Thinking, "pondering"),
            (ItemKind::AssistantText, "hi")
        ]
    );
}

/// A graceful stop (an update, a dev restart) leaves the turn running for the next start,
/// which continues it without counting a crash.
#[tokio::test]
async fn a_graceful_shutdown_mid_turn_is_continued_and_not_counted_as_a_crash() {
    let w = World::new("graceful");
    let fake = Fake::default();
    fake.script(vec![Step::Hang("Working".into())]);
    fake.script(vec![Step::Text("Continuing".into())]);
    let e = w.engine(&fake);
    let t = w.thread(&e);
    let mut rx = e.subscribe();
    e.send(&t, "go").await.unwrap();
    until(&mut rx, "streamed text", |e| {
        matches!(e, Event::ItemTextAppended { .. })
    })
    .await;
    e.shutdown().await;
    assert_eq!(
        e.thread(&t).unwrap().unwrap().turns[0].status,
        TurnStatus::Running,
        "not failed by the exit"
    );
    drop((rx, e));

    let e = w.engine(&fake);
    let mut rx = e.subscribe();
    e.recover().await.unwrap();
    until(&mut rx, "continuation end", |e| {
        matches!(e, Event::TurnEnded { cause: None, .. })
    })
    .await;
    let d = e.thread(&t).unwrap().unwrap();
    assert_eq!(d.turns[0].cause.as_deref(), Some("server_shutdown"));
    assert_eq!(d.turns[1].status, TurnStatus::Completed);

    // The next start, after a crash this time, says so.
    drop((rx, e));
    let e = w.engine(&fake);
    e.recover().await.unwrap();
    assert!(
        !w.home.join("clean-shutdown").exists(),
        "the marker is used once"
    );
}

/// A command the model left running finishes after the turn ended: the CLI starts a turn by
/// itself, and what it says is kept in a turn of its own.
#[tokio::test]
async fn output_after_a_background_command_finishes_gets_its_own_turn() {
    let w = World::new("background");
    let fake = Fake::default();
    fake.script(vec![
        Step::Text("started".into()),
        Step::Later {
            summary: "Background command \"build\" completed (exit code 0)".into(),
            text: "The build passed".into(),
        },
    ]);
    let e = w.engine(&fake);
    let t = w.thread(&e);
    let mut rx = e.subscribe();
    e.send(&t, "build in the background").await.unwrap();
    until(&mut rx, "first turn end", turn_ended).await;
    until(&mut rx, "second turn end", turn_ended).await;

    let d = e.thread(&t).unwrap().unwrap();
    assert_eq!(d.thread.status, ThreadStatus::Idle);
    assert_eq!(d.turns.len(), 2);
    assert_eq!(d.turns[0].origin, None);
    assert_eq!(
        d.turns[1].origin.as_deref(),
        Some("Background command \"build\" completed (exit code 0)")
    );
    assert_eq!(d.turns[1].status, TurnStatus::Completed);
    let second: Vec<_> = d
        .items
        .iter()
        .filter(|i| i.turn_id == d.turns[1].id)
        .map(|i| (i.kind, i.text.as_str()))
        .collect();
    assert_eq!(second, [(ItemKind::AssistantText, "The build passed")]);
}

/// Messages sent while a turn runs wait their turn, in order; one can be withdrawn; and
/// interrupting the running turn moves on to the next.
#[tokio::test]
async fn messages_sent_during_a_turn_queue_and_run_in_order() {
    let w = World::new("queue");
    let fake = Fake::default();
    fake.script(vec![Step::Hang("working".into())]);
    fake.script(vec![Step::Text("second done".into())]);
    fake.script(vec![Step::Text("fourth done".into())]);
    let e = w.engine(&fake);
    let t = w.thread(&e);
    let mut rx = e.subscribe();
    e.send(&t, "first").await.unwrap();
    until(&mut rx, "streamed text", |e| {
        matches!(e, Event::ItemTextAppended { .. })
    })
    .await;
    e.send(&t, "second").await.unwrap();
    let third = e.send(&t, "third").await.unwrap();
    e.send(&t, "fourth").await.unwrap();
    let d = e.thread(&t).unwrap().unwrap();
    assert_eq!(d.turns.len(), 1, "nothing starts while the first turn runs");
    let waiting: Vec<_> = d.queued.iter().map(|q| q.text.as_str()).collect();
    assert_eq!(waiting, ["second", "third", "fourth"]);

    e.unqueue(&t, &third).unwrap();
    e.interrupt(&t).await.unwrap();
    for n in ["first", "second", "fourth"] {
        until(&mut rx, n, turn_ended).await;
    }
    // A queued turn consumes its message before the provider is contacted.
    let d = e.thread(&t).unwrap().unwrap();
    assert!(d.queued.is_empty());
    assert_eq!(d.thread.status, ThreadStatus::Idle);
    let said: Vec<_> = d
        .items
        .iter()
        .filter(|i| i.kind == ItemKind::UserText)
        .map(|i| i.text.as_str())
        .collect();
    assert_eq!(said, ["first", "second", "fourth"]);
    assert_eq!(fake.prompts(), ["first", "second", "fourth"]);
}

/// Signing a login in: the server runs the provider's sign-in, hands back its page, takes
/// the code the page shows, and records that the login is signed in.
#[tokio::test]
async fn signing_a_login_in_with_the_code_from_its_page() {
    let w = World::new("login");
    let e = w.engine(&Fake::default());
    let a = e.add_account("work").unwrap();
    assert!(!e.check_account(&a).await.unwrap().signed_in);
    assert_eq!(e.shell().unwrap().accounts[0].signed_in, Some(false));

    // A wrong code leaves it signed out, and the attempt is over.
    let started = e.login_start(&a).await.unwrap();
    assert!(
        started.url.starts_with("https://claude.example/"),
        "{}",
        started.url
    );
    assert!(started.user_code.is_none());
    assert!(!e.login_finish(&a, "wrong").await.unwrap().signed_in);
    assert!(e.login_finish(&a, "again").await.is_err());

    e.login_start(&a).await.unwrap();
    let state = e
        .login_finish(&a, nc_server::testkit::GOOD_CODE)
        .await
        .unwrap();
    assert!(state.signed_in);
    assert_eq!(state.email.as_deref(), Some("fixture@example.com"));
    let account = &e.shell().unwrap().accounts[0];
    assert_eq!(account.signed_in, Some(true));
    assert_eq!(account.email.as_deref(), Some("fixture@example.com"));
    e.shutdown().await;
    drop(e);
    let reopened = w.engine(&Fake::default());
    assert!(reopened.check_account(&a).await.unwrap().signed_in);
    let other = reopened.add_account("other").unwrap();
    assert!(!reopened.check_account(&other).await.unwrap().signed_in);
}

#[tokio::test]
async fn redirected_profile_is_never_used_for_sign_in_or_launch() {
    let w = World::new("redirected-profile");
    let e = w.engine(&Fake::default());
    let thread = w.thread(&e);
    let account = &e.shell().unwrap().accounts[0];
    let profile = w.home.join("accounts").join(&account.id);
    std::fs::remove_dir(&profile).unwrap();
    std::os::unix::fs::symlink(&w.project, &profile).unwrap();
    assert!(e.check_account(&account.id).await.is_err());
    assert!(e.login_start(&account.id).await.is_err());
    assert!(e.send(&thread, "hello").await.is_err());
}

#[tokio::test]
async fn starting_a_thread_from_a_directory_and_a_message() {
    let w = World::new("start");
    let fake = Fake::default();
    fake.script(vec![Step::Text("ok".into())]);
    fake.script(vec![Step::Text("ok".into())]);
    let e = w.engine(&fake);
    let mut rx = e.subscribe();
    let a = e.add_account("work").unwrap();
    let extra = w.project.join("lib");
    std::fs::create_dir_all(&extra).unwrap();
    let extra = extra.to_string_lossy().into_owned();

    let long = format!("Fix the flaky test {}\nand more detail", "x".repeat(80));
    let (t, _) = e
        .start_thread(
            &w.project,
            std::slice::from_ref(&extra),
            &a,
            "haiku",
            &long,
            false,
        )
        .await
        .unwrap();
    until(&mut rx, "the turn's end", turn_ended).await;
    let shell = e.shell().unwrap();
    assert_eq!(shell.projects.len(), 1);
    assert_eq!(shell.projects[0].name, "project");
    let thread = &shell.threads[0];
    assert_eq!(thread.id, t);
    assert_eq!(thread.add_dirs, [extra]);
    assert_eq!(
        thread.title.chars().count(),
        61,
        "60 characters and an ellipsis"
    );
    assert!(thread.title.starts_with("Fix the flaky test"));

    // The same directory again reuses the project.
    e.start_thread(&w.project, &[], &a, "haiku", "second", false)
        .await
        .unwrap();
    assert_eq!(e.shell().unwrap().projects.len(), 1);

    // Refusals: no message, a directory that isn't there, a second login of the same name.
    assert!(
        e.start_thread(&w.project, &[], &a, "haiku", "  ", false)
            .await
            .is_err()
    );
    assert!(
        e.start_thread(
            &w.project,
            &["/nowhere/at/all".into()],
            &a,
            "haiku",
            "x",
            false
        )
        .await
        .is_err()
    );
    assert!(e.add_account("work").is_err());
    assert!(e.add_account("home").is_ok());
}

#[tokio::test]
async fn the_catalog_and_directory_listing() {
    let w = World::new("catalog");
    let e = w.engine(&Fake::default());
    let c = e.catalog();
    assert_eq!(c.providers[0].kind, "claude");
    assert!(c.providers[0].models.iter().any(|m| m.id == "haiku"));
    assert!(
        c.providers[0]
            .models
            .iter()
            .any(|m| m.id == c.providers[0].default_model)
    );

    std::fs::create_dir_all(w.project.join("b")).unwrap();
    std::fs::create_dir_all(w.project.join("A")).unwrap();
    std::fs::create_dir_all(w.project.join(".hidden")).unwrap();
    std::fs::write(w.project.join("file.txt"), "").unwrap();
    let l = e.list_dir(Some(&w.project)).unwrap();
    assert_eq!(l.dirs, ["A", "b"]);
    assert_eq!(
        l.parent.as_deref(),
        w.project.parent().and_then(|p| p.to_str())
    );
    assert!(e.list_dir(Some(std::path::Path::new("relative"))).is_err());
    // The home directory, when there is one (the Nix build sandbox has none).
    if let Ok(home) = e.list_dir(None) {
        assert_eq!(
            e.list_dir(Some(std::path::Path::new("~"))).unwrap().path,
            home.path
        );
    }
}

/// The provider numbers its requests per process, so two threads reuse the same ids.
#[tokio::test]
async fn approvals_in_two_threads_do_not_collide() {
    let w = World::new("two-approvals");
    let fake = Fake::default();
    let write = || Step::Tool {
        name: "Write".into(),
        input: json!({"file_path": "a.txt"}),
    };
    fake.script(vec![write()]);
    fake.script(vec![write()]);
    let e = w.engine(&fake);
    let mut rx = e.subscribe();
    let a = e.add_account("work").unwrap();
    let mut threads = vec![];
    for text in ["one", "two"] {
        let (t, _) = e
            .start_thread(&w.project, &[], &a, "haiku", text, false)
            .await
            .unwrap();
        until(&mut rx, "an approval", |ev| {
            matches!(ev, Event::RequestOpened { .. })
        })
        .await;
        threads.push(t);
    }
    for t in &threads {
        let d = e.thread(t).unwrap().unwrap();
        assert_eq!(d.requests.len(), 1);
        assert_eq!(d.requests[0].status, RequestStatus::Pending);
        e.respond(t, &d.requests[0].id, true).await.unwrap();
    }
    for _ in &threads {
        until(&mut rx, "a turn's end", turn_ended).await;
    }
    for t in &threads {
        let d = e.thread(t).unwrap().unwrap();
        assert_eq!(d.requests[0].status, RequestStatus::Allowed);
    }
}

/// Authorization domains: a login runs only in the directories of its own domain, the
/// deepest root decides when roots nest, and the agent of a domain with credentials of its
/// own is not given the login shell's.
#[tokio::test]
async fn a_login_runs_only_in_its_own_domains_directories() {
    let w = World::new("domains");
    let fake = Fake::default();
    fake.script(vec![Step::Text("ok".into())]);
    let e = w.engine(&fake);
    let work = w.project.join("work");
    let inner = work.join("client");
    let play = w.project.join("play");
    for d in [&inner, &play] {
        std::fs::create_dir_all(d).unwrap();
    }
    let path = |p: &std::path::Path| p.to_string_lossy().into_owned();

    let oss = e.set_domain(None, "oss", &[path(&work)], &[]).unwrap();
    let authority = |name: &str, family: &str| nc_protocol::DomainAuthority {
        name: name.into(),
        family: family.into(),
    };
    let job = e
        .set_domain(
            None,
            "job",
            &[path(&inner)],
            &[authority("job-git-ssh", "ssh")],
        )
        .unwrap();
    for (bad, why) in [
        (
            vec![authority("a", "carrier-pigeon")],
            "a family that is none",
        ),
        (
            vec![authority("a", "ssh"), authority("a", "git")],
            "a name twice",
        ),
        (
            vec![authority("a", "ssh"), authority("b", "ssh")],
            "a family twice",
        ),
        (vec![authority(" ", "ssh")], "no name"),
    ] {
        assert!(e.set_domain(None, "bad", &[], &bad).is_err(), "{why}");
    }
    assert!(
        e.set_domain(None, "oss", &[], &[]).is_err(),
        "a name is one domain's"
    );
    assert!(
        e.set_domain(None, "other", &[path(&work)], &[]).is_err(),
        "a root is one domain's"
    );

    let mine = e.add_account_in("mine", Some(&oss)).unwrap();
    let theirs = e.add_account_in("theirs", Some(&job)).unwrap();
    let loose = e.add_account("loose").unwrap();

    let mut rx = e.subscribe();
    // The deepest root decides: work/client is the job's, though work is oss's.
    let refused = e
        .start_thread(&inner, &[], &mine, "haiku", "hello", false)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        refused.contains("the job domain") && refused.contains("the oss domain"),
        "{refused}"
    );
    for (dir, account, why) in [
        (&work, &theirs, "another domain's login"),
        (&work, &loose, "a login in no domain"),
        (&play, &mine, "a directory in no domain"),
    ] {
        assert!(
            e.start_thread(dir, &[], account, "haiku", "hello", false)
                .await
                .is_err(),
            "{why}"
        );
    }
    // A directory beside the thread's own must be in the same domain too.
    assert!(
        e.start_thread(&work, &[path(&inner)], &mine, "haiku", "hello", false)
            .await
            .is_err()
    );
    let (thread, _) = e
        .start_thread(&work, &[], &mine, "haiku", "hello", false)
        .await
        .unwrap();
    until(&mut rx, "the turn to end", turn_ended).await;

    // A second subscription in the same domain can interact with the first.
    let second = e.add_account_in("second", Some(&oss)).unwrap();
    let project = e.thread(&thread).unwrap().unwrap().thread.project_id;
    let peer = e.create_thread(&project, &second, "peer", "haiku").unwrap();
    assert!(e.read_thread_for_agent(&thread, &peer).is_ok());
    // Moving the login out stops its thread, though its session is still up.
    e.assign_account(&mine, None).unwrap();
    assert!(e.send(&thread, "again").await.is_err());
    assert!(e.read_thread_for_agent(&thread, &peer).is_err());
    assert!(e.read_thread_for_agent(&peer, &thread).is_err());
    assert!(
        e.list_threads_in_domain(&thread, None, None, false, 10)
            .is_err()
    );
    assert!(
        e.list_threads_in_domain(&peer, None, None, false, 10)
            .unwrap()
            .iter()
            .all(|t| t.id != thread)
    );

    // Replacing a domain keeps its id and its logins.
    let same = e
        .set_domain(Some(&job), "employer", &[path(&inner)], &[])
        .unwrap();
    assert_eq!(same, job);
    let shell = e.shell().unwrap();
    assert_eq!(
        shell
            .domains
            .iter()
            .map(|d| d.name.as_str())
            .collect::<Vec<_>>(),
        ["oss", "employer"]
    );
    assert_eq!(
        shell
            .accounts
            .iter()
            .find(|a| a.id == theirs)
            .unwrap()
            .domain_id
            .as_deref(),
        Some(job.as_str())
    );
}

#[tokio::test]
async fn modes_queue_edit_reorder_steer_and_fs_tools() {
    let w = World::new("slice4");
    std::fs::create_dir_all(w.project.join("src")).unwrap();
    std::fs::write(
        w.project.join("src/main.rs"),
        "fn main() {\n    println!(\"hi\");\n}\n",
    )
    .unwrap();
    std::fs::write(
        w.project.join("src/lib.rs"),
        "pub fn ok() -> bool { true }\n",
    )
    .unwrap();
    std::fs::write(w.project.join("blob.bin"), [0u8, 1, 2, 3]).unwrap();

    let fake = Fake::default();
    fake.script(vec![Step::Hang("working".into())]);
    fake.script(vec![Step::Text("steered".into())]);
    fake.script(vec![Step::Text("second".into())]);
    fake.script(vec![Step::Text("first-edited".into())]);
    let e = w.engine(&fake);
    let a = e.add_account("Personal").unwrap();
    let mut rx = e.subscribe();

    // Start thread in plan mode.
    let (t, _) = e
        .start_thread_with_mode(&w.project, &[], &a, "haiku", "initial", false, Some("plan"))
        .await
        .unwrap();
    until(&mut rx, "running", |ev| {
        matches!(
            ev,
            Event::ItemStarted {
                kind: ItemKind::AssistantText,
                ..
            }
        )
    })
    .await;
    assert_eq!(
        e.thread(&t).unwrap().unwrap().thread.permission_mode,
        "plan"
    );

    // Queue two messages, edit the first, reorder the second ahead of the first, then steer.
    let m1 = e.send(&t, "first").await.unwrap();
    let m2 = e.send(&t, "second").await.unwrap();
    e.edit_queued(&t, &m1, "first-edited").unwrap();
    e.move_queued(&t, &m2, 0).unwrap();
    let queued = e.thread(&t).unwrap().unwrap().queued;
    assert_eq!(
        queued
            .iter()
            .map(|q| (q.id.as_str(), q.text.as_str()))
            .collect::<Vec<_>>(),
        vec![(m2.as_str(), "second"), (m1.as_str(), "first-edited")]
    );

    // Steer interrupts the active turn and puts the steering message at index 0.
    e.steer(&t, "urgent steer").await.unwrap();
    // Wait for all 4 turns (interrupted initial + steer + second + first-edited) to finish.
    for _ in 0..4 {
        until(&mut rx, "turn end", turn_ended).await;
    }
    let detail = e.thread(&t).unwrap().unwrap();
    let user_texts: Vec<&str> = detail
        .items
        .iter()
        .filter(|i| i.kind == ItemKind::UserText)
        .map(|i| i.text.as_str())
        .collect();
    assert_eq!(
        user_texts,
        vec!["initial", "urgent steer", "second", "first-edited"]
    );

    // Switch mode once idle; invalid mode is rejected.
    assert!(e.set_thread_mode(&t, "nope").await.is_err());
    e.set_thread_mode(&t, "acceptEdits").await.unwrap();
    assert_eq!(
        e.thread(&t).unwrap().unwrap().thread.permission_mode,
        "acceptEdits"
    );

    // Workspace file search & read.
    let found = e.search_files(&w.project, "main", Some(10)).await.unwrap();
    assert_eq!(found.files, vec!["src/main.rs"]);
    let read = e
        .read_file(&w.project.join("src/main.rs"), Some(2), Some(3))
        .unwrap();
    assert!(!read.binary);
    assert_eq!(read.total_lines, 3);
    assert_eq!(read.start_line, 2);
    assert_eq!(read.end_line, 3);
    assert_eq!(read.content, "    println!(\"hi\");\n}");
    let bin = e
        .read_file(&w.project.join("blob.bin"), None, None)
        .unwrap();
    assert!(bin.binary);
}

#[tokio::test]
async fn busy_parent_recovers_one_result_when_server_stops_at_child_completion() {
    let w = World::new("completion-recovery");
    let fake = Fake::default();
    fake.script(vec![Step::Hang("primary busy".into())]);
    fake.script(vec![Step::Text("review result".into())]);
    let e = w.engine(&fake);
    let parent = w.thread(&e);
    let mut rx = e.subscribe();
    e.send(&parent, "implement").await.unwrap();
    until(&mut rx, "primary started", |ev| {
        matches!(ev, Event::ItemTextAppended { .. })
    })
    .await;
    let (child, turn) = e
        .delegate_child_thread(&parent, "review", Some("Reviewer"), false, Some("plan"))
        .await
        .unwrap();
    until(
        &mut rx,
        "review ended",
        |ev| matches!(ev,Event::TurnEnded{turn_id,..} if turn_id==&turn),
    )
    .await;
    // No waiting for the checkpointer or a second delivery task.
    let detail = e.thread(&parent).unwrap().unwrap();
    assert_eq!(detail.queued.len(), 1);
    let notice = &detail.queued[0];
    assert!(notice.text.contains("review result"));
    assert!(
        matches!(&notice.sender,Some(nc_protocol::Sender::Agent{thread_id,..}) if thread_id==&child)
    );
    drop(rx);
    drop(e);

    let resumed = Fake::default();
    resumed.script(vec![Step::Text("continued".into())]);
    resumed.script(vec![Step::Text("review processed".into())]);
    let e = w.engine(&resumed);
    let mut rx = e.subscribe();
    e.recover().await.unwrap();
    for _ in 0..2 {
        until(
            &mut rx,
            "parent finished",
            |ev| matches!(ev, Event::TurnEnded{thread_id,cause:None,..} if thread_id==&parent),
        )
        .await;
    }
    let detail = e.thread(&parent).unwrap().unwrap();
    assert!(detail.queued.is_empty());
    assert_eq!(
        resumed
            .prompts()
            .iter()
            .filter(|p| p.contains("review result"))
            .count(),
        1
    );
    assert_eq!(detail.turns.last().unwrap().sender, notice.sender);
    e.shutdown().await;
}

#[tokio::test]
async fn child_at_restart_limit_reports_one_interruption_to_parent() {
    let w = World::new("child-crash-limit");
    let fake = Fake::default();
    for _ in 0..4 {
        fake.script(vec![Step::Hang("working".into())]);
    }
    fake.script(vec![Step::Text("acknowledged".into())]);
    let e = w.engine(&fake);
    let parent = w.thread(&e);
    // Each simulated crash must happen after the fake consumes its Hang
    // script. TurnStarted alone only proves that the server committed intake.
    let streaming = |ev: &Event| matches!(ev, Event::ItemTextAppended { .. });
    let mut rx = e.subscribe();
    let (child, _) = e
        .delegate_child_thread(&parent, "review", None, false, None)
        .await
        .unwrap();
    until(&mut rx, "child streaming", streaming).await;
    drop(rx);
    drop(e);
    for _ in 0..3 {
        let e = w.engine(&fake);
        let mut rx = e.subscribe();
        e.recover().await.unwrap();
        until(&mut rx, "continuation streaming", streaming).await;
        assert!(e.thread(&parent).unwrap().unwrap().turns.is_empty());
        assert!(
            e.thread(&child)
                .unwrap()
                .unwrap()
                .thread
                .active_turn_id
                .is_some()
        );
    }
    let e = w.engine(&fake);
    let mut rx = e.subscribe();
    e.recover().await.unwrap();
    until(
        &mut rx,
        "interruption delivered",
        |ev| matches!(ev,Event::TurnEnded{thread_id,..} if thread_id==&parent),
    )
    .await;
    assert_eq!(e.thread(&child).unwrap().unwrap().turns.len(), 4);
    assert_eq!(e.thread(&parent).unwrap().unwrap().turns.len(), 1);
    assert!(
        fake.prompts()
            .last()
            .unwrap()
            .contains("Too many server restarts")
    );
    e.shutdown().await;
}

#[tokio::test]
async fn peer_review_returns_only_the_resumed_answer_after_restart() {
    let w = World::new("review-restart");
    let fake = Fake::default();
    fake.script(vec![Step::Hang("partial review".into())]);
    let e = w.engine(&fake);
    let primary = w.thread(&e);
    let t = e.thread(&primary).unwrap().unwrap().thread;
    let peer = e
        .create_thread_with_mode(
            &t.project_id,
            &t.account_id,
            "Peer",
            "haiku",
            &[],
            None,
            Some("plan"),
        )
        .unwrap();
    let mut rx = e.subscribe();
    let receipt = e
        .queue_review(&primary, &peer, "please review", "review-1")
        .unwrap();
    until(&mut rx, "peer streaming", |ev| {
        matches!(ev, Event::ItemTextAppended { .. })
    })
    .await;
    drop(rx);
    drop(e);

    let resumed = Fake::default();
    resumed.script(vec![Step::Text("final finding".into())]);
    resumed.script(vec![Step::Text("received".into())]);
    let e = w.engine(&resumed);
    let mut rx = e.subscribe();
    e.recover().await.unwrap();
    until(
        &mut rx,
        "reply delivered",
        |ev| matches!(ev,Event::TurnEnded{thread_id,..} if thread_id==&primary),
    )
    .await;
    let retry = e
        .queue_review(&primary, &peer, "please review", "review-1")
        .unwrap();
    assert!(retry.deduplicated);
    assert_eq!(retry.id, receipt.id);
    assert_eq!(e.thread(&primary).unwrap().unwrap().turns.len(), 1);
    let prompts = resumed.prompts();
    assert_eq!(prompts.len(), 2);
    assert!(prompts[1].contains("final finding"));
    assert!(!prompts[1].contains("partial review"));
    e.shutdown().await;
}

#[tokio::test]
async fn previously_adopted_login_keeps_identity_but_starts_signed_out() {
    let w = World::new("adopted");
    std::fs::create_dir_all(&w.home).unwrap();
    let old = w.project.join("signed-in");
    std::fs::write(&old, "legacy@example.com").unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    nc_store::Store::open(&w.home.join("state.sqlite"))
        .unwrap()
        .append(
            1,
            &[
                Event::AccountAdded {
                    account_id: id.clone(),
                    provider: "claude".into(),
                    label: "personal".into(),
                    config_dir: w.project.display().to_string(),
                },
                Event::AccountChecked {
                    account_id: id.clone(),
                    signed_in: true,
                    email: Some("legacy@example.com".into()),
                },
            ],
        )
        .unwrap();
    let e = w.engine(&Fake::default());
    assert!(!e.check_account(&id).await.unwrap().signed_in);
    e.login_start(&id).await.unwrap();
    assert!(
        e.login_finish(&id, nc_server::testkit::GOOD_CODE)
            .await
            .unwrap()
            .signed_in
    );
    assert_eq!(e.shell().unwrap().accounts[0].label, "personal");
    assert_eq!(std::fs::read_to_string(old).unwrap(), "legacy@example.com");
    assert!(w.home.join("accounts").join(id).join("signed-in").is_file());
}

#[tokio::test]
async fn cancelled_child_turn_stays_suppressed_and_does_not_resume_after_crash() {
    let w = World::new("cancel-suppress-restart");
    let fake = Fake::default();
    fake.script(vec![Step::Deaf("working".into())]);
    // Extra scripts to prove neither child continuation nor parent wakeup runs after recovery.
    fake.script(vec![Step::Text("unexpected".into())]);
    let e = w.engine(&fake);
    let parent = w.thread(&e);
    let mut rx = e.subscribe();

    let (child, turn_id) = e
        .delegate_child_thread(&parent, "long review", None, false, None)
        .await
        .unwrap();
    until(
        &mut rx,
        "child streaming",
        |ev| matches!(ev, Event::ItemTextAppended { thread_id, .. } if thread_id == &child),
    )
    .await;

    // Queue a follow-up on the child too so we verify queue removal + suppression commit together.
    e.send(&child, "queued follow-up").await.unwrap();
    assert_eq!(e.thread(&child).unwrap().unwrap().queued.len(), 1);

    // Parent cancels while child is deaf to interrupts: queue removal and suppression persist
    // together before TurnEnded.
    assert!(
        e.cancel_child_task(&parent, Some(None), &child)
            .await
            .unwrap()
    );
    assert!(e.thread(&child).unwrap().unwrap().queued.is_empty());
    assert!(
        e.with_store(|s| s.is_turn_wakeup_suppressed(&turn_id))
            .unwrap()
    );
    assert_eq!(
        e.thread(&child)
            .unwrap()
            .unwrap()
            .thread
            .active_turn_id
            .as_deref(),
        Some(turn_id.as_str())
    );

    // Simulate crash before interrupt watchdog finishes.
    drop(rx);
    drop(e);

    // Recovery must close the cancelled child turn without auto-continuing, draining stale
    // queued work, or waking the parent.
    let e = w.engine(&fake);
    e.recover().await.unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    let child_detail = e.thread(&child).unwrap().unwrap();
    assert_eq!(child_detail.turns.len(), 1);
    assert_eq!(child_detail.turns[0].status, TurnStatus::Interrupted);
    assert_eq!(child_detail.turns[0].cause.as_deref(), Some("cancelled"));
    assert!(child_detail.thread.active_turn_id.is_none());
    assert!(child_detail.queued.is_empty());
    assert!(
        !e.with_store(|s| s.is_turn_wakeup_suppressed(&turn_id))
            .unwrap()
    );

    let parent_detail = e.thread(&parent).unwrap().unwrap();
    assert!(parent_detail.turns.is_empty());
    assert!(parent_detail.queued.is_empty());
    e.shutdown().await;
}

#[tokio::test]
async fn interrupt_turn_pinned_to_ended_turn_does_not_interrupt_replacement() {
    let w = World::new("pinned-interrupt");
    let fake = Fake::default();
    fake.script(vec![Step::Text("first done".into())]);
    fake.script(vec![Step::Hang("second running".into())]);
    let e = w.engine(&fake);
    let t = w.thread(&e);

    let mut rx = e.subscribe();
    let turn_1 = e.send(&t, "first").await.unwrap();
    until(&mut rx, "first ended", turn_ended).await;

    let turn_2 = e.send(&t, "second").await.unwrap();
    until(
        &mut rx,
        "second streaming",
        |ev| matches!(ev, Event::ItemTextAppended { thread_id, .. } if thread_id == &t),
    )
    .await;

    // A stale cancellation targeting turn_1 must refuse without interrupting turn_2.
    assert!(matches!(
        e.interrupt_turn(&t, Some(&turn_1)).await,
        Err(nc_server::engine::Error::NotRunning(_))
    ));
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(
        e.thread(&t)
            .unwrap()
            .unwrap()
            .thread
            .active_turn_id
            .as_deref(),
        Some(turn_2.as_str())
    );

    // Targeting turn_2 directly interrupts it cleanly.
    e.interrupt_turn(&t, Some(&turn_2)).await.unwrap();
    until(&mut rx, "second ended", turn_ended).await;
    assert!(
        e.thread(&t)
            .unwrap()
            .unwrap()
            .thread
            .active_turn_id
            .is_none()
    );
    e.shutdown().await;
}

#[tokio::test]
async fn human_promotion_does_not_erase_later_queued_agent_hop_cap() {
    let w = World::new("human-then-agent-queue-hop");
    let fake = Fake::default();
    for _ in 0..16 {
        fake.script(vec![Step::Text("done".into())]);
    }
    let e = w.engine(&fake);
    let root = w.thread(&e);

    // Build a depth-3 thread h3: root (0) -> h1 (1) -> h2 (2) -> h3 (3).
    let mut h3 = root.clone();
    for step in 1..=3 {
        let mut rx = e.subscribe();
        let (next, _) = e
            .delegate_child_thread(&h3, &format!("hop {step}"), None, false, None)
            .await
            .unwrap();
        until(
            &mut rx,
            "hop turn ended",
            |ev| matches!(ev, Event::TurnEnded { thread_id, .. } if thread_id == &next),
        )
        .await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while e
            .thread(&h3)
            .unwrap()
            .unwrap()
            .thread
            .active_turn_id
            .is_some()
            || !e.thread(&h3).unwrap().unwrap().queued.is_empty()
        {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        h3 = next;
    }
    assert_eq!(e.with_store(|s| s.wakeup_hop(&h3)).unwrap(), 3);

    // Make a busy target thread in the same domain (no domain).
    let t_info = e.thread(&root).unwrap().unwrap().thread;
    let target = e
        .create_thread(&t_info.project_id, &t_info.account_id, "Target", "haiku")
        .unwrap();
    let fake_busy = Fake::default();
    fake_busy.script(vec![Step::Hang("busy".into())]);
    fake_busy.script(vec![Step::Hang("human running".into())]);
    fake_busy.script(vec![Step::Text("agent ran".into())]);
    e.shutdown().await;
    drop(e);

    let e = w.engine(&fake_busy);
    e.recover().await.unwrap();
    let mut rx = e.subscribe();
    e.send(&target, "start busy").await.unwrap();
    until(
        &mut rx,
        "busy streaming",
        |ev| matches!(ev, Event::ItemTextAppended { thread_id, .. } if thread_id == &target),
    )
    .await;

    // Queue a human message FIRST, then a depth-4 agent message from h3 SECOND.
    e.send(&target, "queued human").await.unwrap();
    let receipt = e
        .send_to_thread(
            &h3,
            &target,
            "queued depth-4 agent",
            "queue",
            Some("req-depth4"),
        )
        .await
        .unwrap();
    assert_eq!(receipt.delivery, "queued");
    assert_eq!(
        e.with_store(|s| s.queued_wakeup_hop(&receipt.id)).unwrap(),
        Some(4)
    );

    // End the initial turn: the queued human message promotes and runs at hop 0.
    e.interrupt(&target).await.unwrap();
    until(&mut rx, "human promoted streaming", |ev| {
        matches!(ev, Event::ItemTextAppended { thread_id, text, .. } if thread_id == &target && text.contains("human running"))
    })
    .await;
    assert_eq!(e.with_store(|s| s.wakeup_hop(&target)).unwrap(), 0);

    // End the human turn: the queued depth-4 agent message promotes and restores hop 4.
    e.interrupt(&target).await.unwrap();
    until(&mut rx, "agent promoted ended", |ev| {
        matches!(ev, Event::TurnEnded { thread_id, outcome: nc_protocol::Outcome::Completed, .. } if thread_id == &target)
    })
    .await;
    assert_eq!(e.with_store(|s| s.wakeup_hop(&target)).unwrap(), 4);
    assert_eq!(
        e.with_store(|s| s.queued_wakeup_hop(&receipt.id)).unwrap(),
        None
    );

    // Target is now at depth 4, so further agent delegation is blocked.
    let err = e
        .delegate_child_thread(&target, "hop 5", None, false, None)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("delegation depth limit"), "{err}");
    e.shutdown().await;
}

#[tokio::test]
async fn admission_completion_notice_delivers_at_hop_cap_without_resetting_hop() {
    let w = World::new("admission-hop-exempt");
    let fake = Fake::default();
    for _ in 0..12 {
        fake.script(vec![Step::Text("done".into())]);
    }
    let e = w.engine(&fake);
    let root = w.thread(&e);

    // Reach hop 4 on `h4`.
    let mut h4 = root.clone();
    for step in 1..=4 {
        let mut rx = e.subscribe();
        let (next, _) = e
            .delegate_child_thread(&h4, &format!("hop {step}"), None, false, None)
            .await
            .unwrap();
        until(
            &mut rx,
            "hop turn ended",
            |ev| matches!(ev, Event::TurnEnded { thread_id, .. } if thread_id == &next),
        )
        .await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while e
            .thread(&h4)
            .unwrap()
            .unwrap()
            .thread
            .active_turn_id
            .is_some()
            || !e.thread(&h4).unwrap().unwrap().queued.is_empty()
        {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        h4 = next;
    }
    assert_eq!(e.with_store(|s| s.wakeup_hop(&h4)).unwrap(), 4);
    let turns_before = e.thread(&h4).unwrap().unwrap().turns.len();
    let project_id = e.thread(&h4).unwrap().unwrap().thread.project_id;

    // Simulate a terminal human-approved admission report queued via Store::finish_admission
    // (the exact path `admissions.rs` uses), then restart so recover() promotes the queued report.
    e.shutdown().await;
    drop(e);
    {
        let mut store = nc_store::Store::open(&w.home.join("state.sqlite")).unwrap();
        let adm = nc_store::Admission {
            id: "adm-1".into(),
            project: project_id,
            cwd: w.project.display().to_string(),
            target: "main".into(),
            rev: "deadbeef".into(),
            owner: h4.clone(),
            started: 1,
            state: "running".into(),
            result: None,
        };
        store.claim_admission(&adm, "req-adm-1").unwrap();
        store
            .finish_admission(
                "adm-1",
                &serde_json::json!({"came": "admitted"}),
                2,
                vec![Event::MessageQueued {
                    review: false,
                    thread_id: h4.clone(),
                    message_id: "adm-msg-1".into(),
                    text: "Provable admission adm-1 ended with outcome admitted.".into(),
                    sender: Some(nc_protocol::Sender::Agent {
                        thread_id: h4.clone(),
                        title: "Provable admission".into(),
                    }),
                }],
            )
            .unwrap();
    }

    let e = w.engine(&fake);
    let mut rx = e.subscribe();
    e.recover().await.unwrap();
    until(
        &mut rx,
        "admission notice turn ended",
        |ev| matches!(ev, Event::TurnEnded { thread_id, .. } if thread_id == &h4),
    )
    .await;

    // The exempt system notice delivered even at hop 4, and promoting it did NOT reset hop to 0.
    assert_eq!(
        e.thread(&h4).unwrap().unwrap().turns.len(),
        turns_before + 1
    );
    assert_eq!(e.with_store(|s| s.wakeup_hop(&h4)).unwrap(), 4);
    let err = e
        .delegate_child_thread(&h4, "still blocked", None, false, None)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("delegation depth limit"), "{err}");
    e.shutdown().await;
}

#[tokio::test]
async fn agent_wakeup_hop_limit_persists_across_restart_until_human_turn() {
    let w = World::new("durable-hops");
    let fake = Fake::default();
    for _ in 0..12 {
        fake.script(vec![Step::Text("done".into())]);
    }
    let e = w.engine(&fake);
    let root = w.thread(&e);

    // Chain 4 hops: root (0) -> h1 (1) -> h2 (2) -> h3 (3) -> h4 (4).
    let mut current = root.clone();
    for step in 1..=4 {
        let mut rx = e.subscribe();
        let (next, _) = e
            .delegate_child_thread(&current, &format!("hop {step}"), None, false, None)
            .await
            .unwrap();
        until(
            &mut rx,
            "hop turn ended",
            |ev| matches!(ev, Event::TurnEnded { thread_id, .. } if thread_id == &next),
        )
        .await;
        // Wait for any queued completion wakeup on `current` to settle before chaining.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while e
            .thread(&current)
            .unwrap()
            .unwrap()
            .thread
            .active_turn_id
            .is_some()
            || !e.thread(&current).unwrap().unwrap().queued.is_empty()
        {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        current = next;
    }

    // Restart the server: hop depth 4 on `current` must persist in SQLite.
    e.shutdown().await;
    drop(e);

    let e = w.engine(&fake);
    e.recover().await.unwrap();
    assert_eq!(e.with_store(|s| s.wakeup_hop(&current)).unwrap(), 4);
    let err = e
        .delegate_child_thread(&current, "hop 5", None, false, None)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("delegation depth limit"), "{err}");

    // A human turn on `current` resets its durable hop counter to 0, surviving another restart.
    let mut rx = e.subscribe();
    e.send(&current, "human reset").await.unwrap();
    until(
        &mut rx,
        "human turn ended",
        |ev| matches!(ev, Event::TurnEnded { thread_id, .. } if thread_id == &current),
    )
    .await;
    assert_eq!(e.with_store(|s| s.wakeup_hop(&current)).unwrap(), 0);

    e.shutdown().await;
    drop(e);

    let e = w.engine(&fake);
    e.recover().await.unwrap();
    assert_eq!(e.with_store(|s| s.wakeup_hop(&current)).unwrap(), 0);
    let (after_reset, _) = e
        .delegate_child_thread(&current, "hop 1 after human", None, false, None)
        .await
        .unwrap();
    assert_eq!(e.with_store(|s| s.wakeup_hop(&after_reset)).unwrap(), 1);
    e.shutdown().await;
}

struct GatedSession {
    session_id: String,
    events: tokio::sync::mpsc::UnboundedSender<nc_agent::Event>,
    sent_prompts: Arc<std::sync::Mutex<Vec<String>>>,
    interrupt_entered: Arc<tokio::sync::Notify>,
    release_interrupt: Arc<tokio::sync::Notify>,
    gate_interrupt: Arc<std::sync::atomic::AtomicBool>,
    interrupt_count: Arc<std::sync::atomic::AtomicUsize>,
    kill_count: Arc<std::sync::atomic::AtomicUsize>,
}

impl nc_agent::AgentSession for GatedSession {
    fn send<'a>(&'a self, text: &'a str) -> nc_agent::BoxFuture<'a, nc_agent::Result<()>> {
        self.sent_prompts.lock().unwrap().push(text.to_owned());
        Box::pin(async { Ok(()) })
    }

    fn interrupt(&self) -> nc_agent::BoxFuture<'_, nc_agent::Result<()>> {
        self.interrupt_count
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let gate = self
            .gate_interrupt
            .load(std::sync::atomic::Ordering::SeqCst);
        let entered = self.interrupt_entered.clone();
        let release = self.release_interrupt.clone();
        Box::pin(async move {
            if gate {
                entered.notify_one();
                release.notified().await;
            }
            Ok(())
        })
    }

    fn respond<'a>(
        &'a self,
        _request_id: &'a str,
        _decision: nc_agent::Decision,
    ) -> nc_agent::BoxFuture<'a, nc_agent::Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn close(&self) -> nc_agent::BoxFuture<'_, ()> {
        let _ = self
            .events
            .send(nc_agent::Event::TurnEnded(nc_agent::TurnEnd {
                session_id: self.session_id.clone(),
                outcome: nc_agent::Outcome::Interrupted,
                result: None,
                errors: vec![],
                cost_usd: None,
                duration_ms: None,
                num_turns: None,
                denials: vec![],
            }));
        Box::pin(async {})
    }

    fn kill(&self) -> nc_agent::BoxFuture<'_, ()> {
        self.kill_count
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async {})
    }
}

struct GatedProvider {
    probes:
        std::sync::OnceLock<tokio::sync::mpsc::UnboundedSender<tokio::sync::oneshot::Sender<bool>>>,
    start_entered: Arc<tokio::sync::Notify>,
    release_start: Arc<tokio::sync::Notify>,
    gate_start: Arc<std::sync::atomic::AtomicBool>,
    interrupt_entered: Arc<tokio::sync::Notify>,
    release_interrupt: Arc<tokio::sync::Notify>,
    gate_interrupt: Arc<std::sync::atomic::AtomicBool>,
    sent_prompts: Arc<std::sync::Mutex<Vec<String>>>,
    interrupt_count: Arc<std::sync::atomic::AtomicUsize>,
    kill_count: Arc<std::sync::atomic::AtomicUsize>,
    event_tx: Arc<std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedSender<nc_agent::Event>>>>,
}

impl GatedProvider {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            probes: std::sync::OnceLock::new(),
            start_entered: Arc::new(tokio::sync::Notify::new()),
            release_start: Arc::new(tokio::sync::Notify::new()),
            gate_start: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            interrupt_entered: Arc::new(tokio::sync::Notify::new()),
            release_interrupt: Arc::new(tokio::sync::Notify::new()),
            gate_interrupt: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            sent_prompts: Arc::new(std::sync::Mutex::new(Vec::new())),
            interrupt_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            kill_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            event_tx: Arc::new(std::sync::Mutex::new(None)),
        })
    }

    fn emit_turn_end(&self, session_id: &str, outcome: nc_agent::Outcome) {
        let tx = self.event_tx.lock().unwrap().clone().unwrap();
        tx.send(nc_agent::Event::TurnEnded(nc_agent::TurnEnd {
            session_id: session_id.to_owned(),
            outcome,
            result: None,
            errors: vec![],
            cost_usd: None,
            duration_ms: None,
            num_turns: None,
            denials: vec![],
        }))
        .unwrap();
    }
}

impl nc_agent::Provider for GatedProvider {
    fn kind(&self) -> &'static str {
        "claude"
    }
    fn name(&self) -> &'static str {
        "Gated Claude"
    }
    fn default_model(&self) -> &'static str {
        "haiku"
    }
    fn models(&self) -> Vec<nc_agent::ModelInfo> {
        vec![nc_agent::ModelInfo {
            id: "haiku".into(),
            name: "Haiku".into(),
            description: "Test".into(),
            supports_auto_mode: Some(false),
        }]
    }
    fn start(
        &self,
        req: nc_agent::StartRequest,
    ) -> nc_agent::BoxFuture<'_, nc_agent::Result<nc_agent::StartedSession>> {
        let gate = self.gate_start.load(std::sync::atomic::Ordering::SeqCst);
        let start_entered = self.start_entered.clone();
        let release_start = self.release_start.clone();
        let sent_prompts = self.sent_prompts.clone();
        let interrupt_entered = self.interrupt_entered.clone();
        let release_interrupt = self.release_interrupt.clone();
        let gate_interrupt = self.gate_interrupt.clone();
        let interrupt_count = self.interrupt_count.clone();
        let kill_count = self.kill_count.clone();
        let event_tx = self.event_tx.clone();
        Box::pin(async move {
            if gate {
                start_entered.notify_one();
                release_start.notified().await;
            }
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            // Emit Init immediately on startup to exercise pump Init handling during cancellation.
            let _ = tx.send(nc_agent::Event::Init {
                session_id: req.session_id.clone(),
                model: Some(req.model),
                cwd: None,
                version: None,
                capabilities: vec![],
            });
            *event_tx.lock().unwrap() = Some(tx.clone());
            let session: Arc<dyn nc_agent::AgentSession> = Arc::new(GatedSession {
                session_id: req.session_id,
                events: tx,
                sent_prompts,
                interrupt_entered,
                release_interrupt,
                gate_interrupt,
                interrupt_count,
                kill_count,
            });
            Ok((session, rx))
        })
    }
    fn check_auth<'a>(
        &'a self,
        _config_dir: &'a std::path::Path,
        _env: &'a [(String, String)],
    ) -> nc_agent::BoxFuture<'a, nc_agent::Result<Option<nc_agent::AuthStatus>>> {
        Box::pin(async move {
            let Some(probes) = self.probes.get() else {
                return Ok(None);
            };
            let (tx, rx) = tokio::sync::oneshot::channel();
            probes.send(tx).unwrap();
            Ok(Some(nc_agent::AuthStatus {
                signed_in: rx.await.unwrap(),
                email: None,
            }))
        })
    }
    fn start_login<'a>(
        &'a self,
        _config_dir: &'a std::path::Path,
        _env: &'a [(String, String)],
    ) -> nc_agent::BoxFuture<'a, nc_agent::Result<nc_agent::LoginHandle>> {
        Box::pin(async { Err(nc_agent::Error::Refused("unused".into())) })
    }
}

#[tokio::test]
async fn cancellation_during_provider_startup_never_submits_cancelled_prompt() {
    let w = World::new("cancel-during-startup");
    let prov = GatedProvider::new();
    prov.gate_start
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let e = Engine::open_with_providers(
        Config {
            home: w.home.clone(),
            claude: "/nix/store/fake-claude/bin/claude".into(),
            git: nc_server::testkit::git(),
            env: vec![],
            permission_mode: "default".into(),
            interrupt_grace: Duration::from_secs(2),
        },
        vec![prov.clone()],
    )
    .unwrap();
    e.set_confinement_mode(nc_server::engine::ConfinementMode::Disabled);
    let p = e.add_project(&w.project, "proj").unwrap();
    let a = e.add_account("personal").unwrap();
    let parent = e.create_thread(&p, &a, "Parent", "haiku").unwrap();

    // Delegate a child turn in the background; it commits TurnStarted then blocks in Provider::start.
    let e_start = e.clone();
    let parent_for_start = parent.clone();
    let start_task = tokio::spawn(async move {
        e_start
            .delegate_child_thread(&parent_for_start, "do expensive work", None, false, None)
            .await
    });
    prov.start_entered.notified().await;
    let child_thread = e
        .shell()
        .unwrap()
        .threads
        .into_iter()
        .find(|t| t.parent_thread_id.as_deref() == Some(parent.as_str()))
        .expect("delegated child created before Provider::start");
    let child = child_thread.id;
    let turn_id = child_thread
        .active_turn_id
        .expect("TurnStarted committed before ensure_session");

    // Parent cancels the child while Provider::start is still in flight.
    let e_cancel = e.clone();
    let parent_for_cancel = parent.clone();
    let child_for_cancel = child.clone();
    let cancel_task = tokio::spawn(async move {
        e_cancel
            .cancel_child_task(&parent_for_cancel, Some(None), &child_for_cancel)
            .await
    });

    // Wait until cancel_child_task has persisted suppression (and is queued on thread_op_lock).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !e
        .with_store(|s| s.is_turn_wakeup_suppressed(&turn_id))
        .unwrap()
    {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Turn must STILL be active (interrupt_turn did not prematurely write no_provider).
    assert_eq!(
        e.thread(&child)
            .unwrap()
            .unwrap()
            .thread
            .active_turn_id
            .as_deref(),
        Some(turn_id.as_str())
    );

    // Release Provider::start: start_turn_from must detect suppression and NEVER call session.send.
    prov.release_start.notify_one();
    assert_eq!(
        start_task.await.unwrap().unwrap(),
        (child.clone(), turn_id.clone())
    );
    assert!(cancel_task.await.unwrap().unwrap());

    assert!(
        prov.sent_prompts.lock().unwrap().is_empty(),
        "cancelled prompt must never be submitted to provider after startup"
    );
    let child_detail = e.thread(&child).unwrap().unwrap();
    assert_eq!(child_detail.turns.len(), 1);
    assert_eq!(child_detail.turns[0].status, TurnStatus::Interrupted);
    assert_eq!(child_detail.turns[0].cause.as_deref(), Some("cancelled"));
    assert!(child_detail.thread.active_turn_id.is_none());
    assert!(e.thread(&parent).unwrap().unwrap().turns.is_empty());
    assert!(e.thread(&parent).unwrap().unwrap().queued.is_empty());

    // Reusing the same session for a subsequent turn must complete cleanly (pump must not retain
    // a stale `turn_id` from the startup `Init` event of the cancelled turn).
    let sid = e
        .thread(&child)
        .unwrap()
        .unwrap()
        .thread
        .provider_session_id;
    let mut rx = e.subscribe();
    let turn_2 = e.send(&child, "fresh turn after cancel").await.unwrap();
    assert_ne!(turn_2, turn_id);
    prov.emit_turn_end(&sid, nc_agent::Outcome::Completed);
    until(
        &mut rx,
        "second turn ended",
        |ev| matches!(ev, Event::TurnEnded { thread_id, turn_id: t, .. } if thread_id == &child && t == &turn_2),
    )
    .await;
    let child_detail = e.thread(&child).unwrap().unwrap();
    assert_eq!(child_detail.turns.len(), 2);
    assert_eq!(child_detail.turns[1].status, TurnStatus::Completed);
    assert!(child_detail.thread.active_turn_id.is_none());
    e.shutdown().await;
}

#[tokio::test]
async fn in_flight_interrupt_serializes_before_replacement_turn_on_reused_session() {
    let w = World::new("interrupt-replacement-race");
    let prov = GatedProvider::new();
    let e = Engine::open_with_providers(
        Config {
            home: w.home.clone(),
            claude: "/nix/store/fake-claude/bin/claude".into(),
            git: nc_server::testkit::git(),
            env: vec![],
            permission_mode: "default".into(),
            interrupt_grace: Duration::from_millis(120),
        },
        vec![prov.clone()],
    )
    .unwrap();
    e.set_confinement_mode(nc_server::engine::ConfinementMode::Disabled);
    let p = e.add_project(&w.project, "proj").unwrap();
    let a = e.add_account("personal").unwrap();
    let t = e.create_thread(&p, &a, "Reused", "haiku").unwrap();
    let sid = e.thread(&t).unwrap().unwrap().thread.provider_session_id;

    // Start turn 1 on the session.
    let turn_1 = e.send(&t, "first").await.unwrap();
    assert_eq!(*prov.sent_prompts.lock().unwrap(), vec!["first"]);

    // Gate interrupt so turn 1 ends while interrupt_turn is in flight.
    prov.gate_interrupt
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let e_int = e.clone();
    let t_int = t.clone();
    let turn_1_int = turn_1.clone();
    let int_task =
        tokio::spawn(async move { e_int.interrupt_turn(&t_int, Some(&turn_1_int)).await });
    prov.interrupt_entered.notified().await;

    // Turn 1 ends naturally on the provider while interrupt_turn holds thread_op_lock.
    let mut rx = e.subscribe();
    prov.emit_turn_end(&sid, nc_agent::Outcome::Completed);
    until(&mut rx, "turn 1 ended", turn_ended).await;

    // Concurrently submit replacement turn 2 on the same reused session: it must wait until
    // interrupt_turn returns so s.interrupt() can never race into turn 2.
    let e_send = e.clone();
    let t_send = t.clone();
    let send_task = tokio::spawn(async move { e_send.send(&t_send, "replacement").await });
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(
        *prov.sent_prompts.lock().unwrap(),
        vec!["first"],
        "replacement turn must not start on reused session while interrupt is in flight"
    );

    // Release interrupt: turn 1 interrupt finishes, then turn 2 starts and completes undisturbed.
    prov.release_interrupt.notify_one();
    int_task.await.unwrap().unwrap();
    let turn_2 = send_task.await.unwrap().unwrap();
    assert_ne!(turn_2, turn_1);
    assert_eq!(
        *prov.sent_prompts.lock().unwrap(),
        vec!["first", "replacement"]
    );
    assert_eq!(
        prov.interrupt_count
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );

    // Wait past `interrupt_grace` (120ms) while turn 2 is active so turn 1's watchdog fires;
    // it must observe turn 2 != turn 1 under the lifecycle lock and leave turn 2 untouched.
    tokio::time::sleep(Duration::from_millis(180)).await;
    assert_eq!(
        prov.kill_count.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "stale watchdog for turn 1 must never kill reused session running turn 2"
    );

    prov.emit_turn_end(&sid, nc_agent::Outcome::Completed);
    until(&mut rx, "turn 2 ended", turn_ended).await;
    let detail = e.thread(&t).unwrap().unwrap();
    assert_eq!(detail.turns.len(), 2);
    assert_eq!(detail.turns[1].id, turn_2);
    assert_eq!(detail.turns[1].status, TurnStatus::Completed);
    e.shutdown().await;
}

#[tokio::test]
async fn stale_pump_events_do_not_end_replacement_session_turn() {
    let w = World::new("stale-pump-events");
    let prov = GatedProvider::new();
    let e = Engine::open_with_providers(
        Config {
            home: w.home.clone(),
            claude: "/nix/store/fake-claude/bin/claude".into(),
            git: nc_server::testkit::git(),
            env: vec![],
            permission_mode: "default".into(),
            interrupt_grace: Duration::from_millis(80),
        },
        vec![prov.clone()],
    )
    .unwrap();
    e.set_confinement_mode(nc_server::engine::ConfinementMode::Disabled);
    let p = e.add_project(&w.project, "proj").unwrap();
    let a = e.add_account("personal").unwrap();
    let t = e.create_thread(&p, &a, "Replaced", "haiku").unwrap();
    let sid = e.thread(&t).unwrap().unwrap().thread.provider_session_id;

    // Start turn 1 on session 1, capture its event channel, then force session 1 out via
    // unanswered interrupt watchdog (leaving session 1's pump still subscribed to old_tx).
    let mut rx = e.subscribe();
    let turn_1 = e.send(&t, "first").await.unwrap();
    let old_tx = prov.event_tx.lock().unwrap().clone().unwrap();
    e.interrupt_turn(&t, Some(&turn_1)).await.unwrap();
    until(
        &mut rx,
        "watchdog ended turn 1",
        |ev| matches!(ev, Event::TurnEnded { thread_id, turn_id, .. } if thread_id == &t && turn_id == &turn_1),
    )
    .await;

    // Start replacement turn 2 on a brand-new session 2.
    let turn_2 = e.send(&t, "second").await.unwrap();
    assert_ne!(turn_2, turn_1);

    // Deliver a late buffered TurnEnded on the RETIRED session 1 pump: it must be ignored.
    old_tx
        .send(nc_agent::Event::TurnEnded(nc_agent::TurnEnd {
            session_id: sid.clone(),
            outcome: nc_agent::Outcome::Completed,
            result: None,
            errors: vec![],
            cost_usd: None,
            duration_ms: None,
            num_turns: None,
            denials: vec![],
        }))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(
        e.thread(&t)
            .unwrap()
            .unwrap()
            .thread
            .active_turn_id
            .as_deref(),
        Some(turn_2.as_str()),
        "stale pump TurnEnded must never terminate a replacement session's turn"
    );

    // The active session 2 still completes turn 2 cleanly.
    prov.emit_turn_end(&sid, nc_agent::Outcome::Completed);
    until(
        &mut rx,
        "turn 2 ended",
        |ev| matches!(ev, Event::TurnEnded { thread_id, turn_id, .. } if thread_id == &t && turn_id == &turn_2),
    )
    .await;
    assert_eq!(
        e.thread(&t).unwrap().unwrap().turns[1].status,
        TurnStatus::Completed
    );

    // Retiring session 2 via archive and then emitting a late BlockStarted from its pump must
    // never create an orphaned background turn on the archived thread.
    let retired_tx = prov.event_tx.lock().unwrap().clone().unwrap();
    e.archive_thread(&t, true).await.unwrap();
    retired_tx
        .send(nc_agent::Event::BlockStarted {
            key: nc_agent::BlockKey {
                message_id: "m-late".into(),
                index: 0,
            },
            parent_tool_use_id: None,
            block: nc_agent::Block::Text {
                text: "late background".into(),
            },
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    let archived_detail = e.thread(&t).unwrap().unwrap();
    assert_eq!(archived_detail.turns.len(), 2);
    assert!(archived_detail.thread.active_turn_id.is_none());
    e.shutdown().await;
}

#[tokio::test]
async fn shutdown_during_provider_startup_preserves_turn_for_recovery_and_archive_blocks_send() {
    let w = World::new("shutdown-startup-and-archive");
    let prov = GatedProvider::new();
    prov.gate_start
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let e = Engine::open_with_providers(
        Config {
            home: w.home.clone(),
            claude: "/nix/store/fake-claude/bin/claude".into(),
            git: nc_server::testkit::git(),
            env: vec![],
            permission_mode: "default".into(),
            interrupt_grace: Duration::from_secs(2),
        },
        vec![prov.clone()],
    )
    .unwrap();
    e.set_confinement_mode(nc_server::engine::ConfinementMode::Disabled);
    let p = e.add_project(&w.project, "proj").unwrap();
    let a = e.add_account("personal").unwrap();
    let t = e.create_thread(&p, &a, "Graceful", "haiku").unwrap();

    // Archived thread refuses new turns cleanly.
    let t_arch = e.create_thread(&p, &a, "Archived", "haiku").unwrap();
    e.archive_thread(&t_arch, true).await.unwrap();
    assert!(
        e.send(&t_arch, "blocked")
            .await
            .unwrap_err()
            .to_string()
            .contains("archived")
    );

    // Start turn on `t`, block inside Provider::start, and trigger graceful shutdown.
    let e_start = e.clone();
    let t_start = t.clone();
    let start_task = tokio::spawn(async move { e_start.send(&t_start, "work").await });
    prov.start_entered.notified().await;
    let turn_1 = e
        .thread(&t)
        .unwrap()
        .unwrap()
        .thread
        .active_turn_id
        .expect("TurnStarted committed before ensure_session");

    e.shutdown().await;
    prov.release_start.notify_one();
    assert!(matches!(
        start_task.await.unwrap(),
        Err(nc_server::engine::Error::NotRunning(_))
    ));

    // Turn must remain running (NOT permanently Failed) so recovery continues it after restart.
    let detail_before = e.thread(&t).unwrap().unwrap();
    assert_eq!(detail_before.turns.len(), 1);
    assert_eq!(detail_before.turns[0].status, TurnStatus::Running);
    assert_eq!(
        detail_before.thread.active_turn_id.as_deref(),
        Some(turn_1.as_str())
    );
    drop(e);

    let fake = Fake::default();
    fake.script(vec![Step::Text("resumed after shutdown".into())]);
    let e2 = w.engine(&fake);
    let mut rx = e2.subscribe();
    e2.recover().await.unwrap();
    until(
        &mut rx,
        "continued turn completed",
        |ev| matches!(ev, Event::TurnEnded { thread_id, outcome: nc_protocol::Outcome::Completed, .. } if thread_id == &t),
    )
    .await;
    let detail_after = e2.thread(&t).unwrap().unwrap();
    assert_eq!(detail_after.turns.len(), 2);
    assert_eq!(
        detail_after.turns[0].cause.as_deref(),
        Some("server_shutdown")
    );
    assert_eq!(detail_after.turns[1].status, TurnStatus::Completed);
    // Because shutdown prevented the original prompt from ever reaching the provider, recovery
    // must replay the original prompt rather than sending a bare CONTINUE_PROMPT.
    assert_eq!(fake.prompts(), vec!["work"]);
    e2.shutdown().await;
}

#[tokio::test]
async fn account_checks_serialize_observation_and_publication_per_login() {
    let w = World::new("probe-order");
    let provider = GatedProvider::new();
    let (tx, mut probes) = tokio::sync::mpsc::unbounded_channel();
    provider.probes.set(tx).unwrap();
    let e = Engine::open_with_providers(
        Config {
            home: w.home.clone(),
            claude: "/unused".into(),
            git: nc_server::testkit::git(),
            env: vec![],
            permission_mode: "default".into(),
            interrupt_grace: Duration::from_secs(2),
        },
        vec![provider],
    )
    .unwrap();
    let a = e.add_account("one").unwrap();
    let b = e.add_account("two").unwrap();
    let before = e.shell().unwrap().seq;

    // Park an initial check and poll its successor all the way to the first await.
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    let mut first = std::pin::pin!(e.check_account(&a));
    assert!(first.as_mut().poll(&mut cx).is_pending());
    let reply = probes.try_recv().unwrap();
    let mut next = std::pin::pin!(e.check_account(&a));
    assert!(next.as_mut().poll(&mut cx).is_pending());
    assert!(
        probes.try_recv().is_err(),
        "second observation could finish before the first"
    );

    let mut other = std::pin::pin!(e.check_account(&b));
    assert!(other.as_mut().poll(&mut cx).is_pending());
    probes.try_recv().unwrap().send(false).unwrap();
    assert!(!other.await.unwrap().signed_in);

    reply.send(true).unwrap();
    assert!(first.await.unwrap().signed_in);
    assert!(next.as_mut().poll(&mut cx).is_pending());
    probes.try_recv().unwrap().send(true).unwrap();
    assert!(next.await.unwrap().signed_in);
    // The second check must compare with the newly published value.
    assert_eq!(e.events_after(before, None, 10).unwrap().len(), 2);

    let mut cancelled = Box::pin(e.check_account(&a));
    assert!(cancelled.as_mut().poll(&mut cx).is_pending());
    let abandoned = probes.try_recv().unwrap();
    drop(cancelled);
    assert!(abandoned.send(false).is_err());
    let mut retry = std::pin::pin!(e.check_account(&a));
    assert!(retry.as_mut().poll(&mut cx).is_pending());
    probes.try_recv().unwrap().send(false).unwrap();
    assert!(!retry.await.unwrap().signed_in);
}
