//! Schema migration compatibility tests.
//!
//! Verifies that a real Phase 1 SQLite database created under `001_init.sql`
//! (`PRAGMA user_version = 1`) migrates cleanly through every subsequent
//! migration, preserves existing projections with expected defaults, replays
//! identically under `Store::rebuild()`, and accepts modern Phase 2 events.

use nc_protocol::{
    Checkpoint, Event, ItemKind, ItemStatus, Outcome, RequestStatus, ThreadStatus, TurnStatus,
};
use nc_store::Store;
use rusqlite::{Connection, params};
use serde_json::json;

const INIT_V1_SQL: &str = include_str!("../src/migrations/001_init.sql");

fn temp_db_path(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("nc-store-mig-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("state.sqlite")
}

#[test]
fn phase1_v1_database_migrates_rebuilds_and_accepts_modern_events() {
    let path = temp_db_path("v1-upgrade");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(INIT_V1_SQL).unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();

        // Populate legacy Phase 1 events (without add_dirs, worktree, permission_mode, origin, etc.).
        let legacy_events: &[(i64, Option<&str>, &str, &str)] = &[
            (
                100,
                None,
                "project_added",
                r#"{"type":"project_added","project_id":"p1","path":"/src/app","name":"app"}"#,
            ),
            (
                101,
                None,
                "account_added",
                r#"{"type":"account_added","account_id":"a1","provider":"claude","label":"Personal","config_dir":"/home/u/.nix3code/accounts/a1"}"#,
            ),
            (
                102,
                Some("t1"),
                "thread_created",
                r#"{"type":"thread_created","thread_id":"t1","project_id":"p1","account_id":"a1","title":"Phase 1 thread","model":"haiku","provider_session_id":"s1"}"#,
            ),
            (
                103,
                Some("t1"),
                "turn_started",
                r#"{"type":"turn_started","thread_id":"t1","turn_id":"u1","continues":null}"#,
            ),
            (
                104,
                Some("t1"),
                "item_started",
                r#"{"type":"item_started","thread_id":"t1","turn_id":"u1","item_id":"i1","kind":"user_text","text":"hello","tool":null}"#,
            ),
            (
                105,
                Some("t1"),
                "item_finished",
                r#"{"type":"item_finished","thread_id":"t1","item_id":"i1","text":null,"tool_input":null,"aborted":false}"#,
            ),
            (
                106,
                Some("t1"),
                "request_opened",
                r#"{"type":"request_opened","thread_id":"t1","turn_id":"u1","request_id":"r1","item_id":null,"tool_name":"Bash","input":{"command":"ls"},"description":"list"}"#,
            ),
        ];
        for (at, tid, kind, data) in legacy_events {
            conn.execute(
                "INSERT INTO events (at, thread_id, type, data) VALUES (?1, ?2, ?3, ?4)",
                params![at, tid, kind, data],
            )
            .unwrap();
        }

        // Populate matching v1 projection rows.
        conn.execute(
            "INSERT INTO projects (id, path, name, created_at) VALUES ('p1', '/src/app', 'app', 100)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO accounts (id, provider, label, config_dir, created_at) VALUES ('a1', 'claude', 'Personal', '/home/u/.nix3code/accounts/a1', 101)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO threads (id, project_id, account_id, title, model, provider_session_id, status, active_turn_id, last_seq, created_at, updated_at)
             VALUES ('t1', 'p1', 'a1', 'Phase 1 thread', 'haiku', 's1', 'waiting', 'u1', 7, 102, 106)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO turns (id, thread_id, ordinal, status, continues, cause, error, cost_usd, started_at, ended_at)
             VALUES ('u1', 't1', 1, 'running', NULL, NULL, NULL, NULL, 103, NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO items (id, thread_id, turn_id, ordinal, kind, status, text, tool, result, is_error)
             VALUES ('i1', 't1', 'u1', 1, 'user_text', 'done', 'hello', NULL, NULL, 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO requests (id, thread_id, turn_id, item_id, tool_name, input, description, status)
             VALUES ('r1', 't1', 'u1', NULL, 'Bash', '{\"command\":\"ls\"}', 'list', 'pending')",
            [],
        )
        .unwrap();
    }

    // Read-only running_turns check works before migration without mutating schema version.
    assert_eq!(Store::running_turns(&path).unwrap(), 1);
    {
        let conn = Connection::open(&path).unwrap();
        let v: usize = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, 1, "running_turns must not migrate or write");
    }

    // Open via Store::open: applies migrations 002..=012.
    let mut store = Store::open(&path).unwrap();
    let shell_before_rebuild = store.shell().unwrap();
    let detail_before_rebuild = store.thread("t1").unwrap().unwrap();

    assert_eq!(shell_before_rebuild.projects.len(), 1);
    assert_eq!(shell_before_rebuild.accounts.len(), 1);
    assert_eq!(shell_before_rebuild.accounts[0].signed_in, None);
    assert_eq!(shell_before_rebuild.accounts[0].email, None);
    assert_eq!(shell_before_rebuild.accounts[0].domain_id, None);
    assert!(shell_before_rebuild.domains.is_empty());

    let t = &detail_before_rebuild.thread;
    assert_eq!(t.permission_mode, "default");
    assert!(t.add_dirs.is_empty());
    assert_eq!(t.worktree, None);
    assert!(!t.pinned);
    assert!(!t.archived);
    assert_eq!(t.status, ThreadStatus::Waiting);
    assert_eq!(t.pending_requests, 1);

    assert_eq!(detail_before_rebuild.turns.len(), 1);
    assert_eq!(detail_before_rebuild.turns[0].status, TurnStatus::Running);
    assert_eq!(detail_before_rebuild.turns[0].origin, None);
    assert_eq!(detail_before_rebuild.turns[0].checkpoint, None);
    assert!(!detail_before_rebuild.turns[0].rolled_back);
    assert_eq!(detail_before_rebuild.items[0].kind, ItemKind::UserText);
    assert_eq!(detail_before_rebuild.items[0].status, ItemStatus::Done);
    assert_eq!(
        detail_before_rebuild.requests[0].status,
        RequestStatus::Pending
    );
    assert!(detail_before_rebuild.queued.is_empty());

    // Rebuilding projections from the legacy event log must yield the exact same state.
    store.rebuild().unwrap();
    assert_eq!(store.shell().unwrap(), shell_before_rebuild);
    assert_eq!(store.thread("t1").unwrap().unwrap(), detail_before_rebuild);

    // Modern Phase 2 events work cleanly on the migrated DB and survive rebuild.
    store
        .append(
            200,
            &[
                Event::MessageQueued {
                    review: false,
                    thread_id: "t1".into(),
                    message_id: "m1".into(),
                    text: "first".into(),
                    sender: None,
                },
                Event::MessageQueued {
                    review: false,
                    thread_id: "t1".into(),
                    message_id: "m2".into(),
                    text: "second".into(),
                    sender: Some(nc_protocol::Sender::Agent {
                        thread_id: "peer-1".into(),
                        title: "Peer".into(),
                    }),
                },
                Event::MessageEdited {
                    thread_id: "t1".into(),
                    message_id: "m1".into(),
                    text: "first-edited".into(),
                },
                Event::MessageReordered {
                    thread_id: "t1".into(),
                    message_id: "m2".into(),
                    index: 0,
                },
                Event::ThreadModeSet {
                    thread_id: "t1".into(),
                    permission_mode: "acceptEdits".into(),
                },
                Event::ThreadPinned {
                    thread_id: "t1".into(),
                    pinned: true,
                },
                Event::TurnEnded {
                    thread_id: "t1".into(),
                    turn_id: "u1".into(),
                    outcome: Outcome::Completed,
                    cause: None,
                    error: None,
                    cost_usd: Some(0.01),
                },
                Event::TurnCheckpointed {
                    thread_id: "t1".into(),
                    turn_id: "u1".into(),
                    checkpoint: Checkpoint {
                        before: Some("abc".into()),
                        after: "def".into(),
                        files: vec![],
                    },
                },
                Event::TurnRolledBack {
                    thread_id: "t1".into(),
                    target_turn_id: "u1".into(),
                    commit: "abc".into(),
                    to_before: true,
                },
            ],
        )
        .unwrap();

    let after_modern = store.thread("t1").unwrap().unwrap();
    assert_eq!(after_modern.thread.permission_mode, "acceptEdits");
    assert!(after_modern.thread.pinned);
    assert!(after_modern.turns[0].rolled_back);
    assert_eq!(
        after_modern
            .queued
            .iter()
            .map(|q| (q.id.as_str(), q.text.as_str()))
            .collect::<Vec<_>>(),
        vec![("m2", "second"), ("m1", "first-edited")]
    );
    assert_eq!(after_modern.requests[0].input, json!({"command": "ls"}));

    let shell_modern = store.shell().unwrap();
    store.rebuild().unwrap();
    assert_eq!(store.shell().unwrap(), shell_modern);
    assert_eq!(store.thread("t1").unwrap().unwrap(), after_modern);

    drop(store);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}
