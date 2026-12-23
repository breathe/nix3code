//! Wire and event-log compatibility tests.
//!
//! Mac, iPhone, and Linux clients and servers upgrade independently via provable
//! channels. These golden fixtures lock in two invariants:
//!
//! 1. **Backward compatibility**: older client commands, older server snapshots,
//!    and Phase 1 event-log JSON deserialize cleanly into the current types with
//!    stable defaults.
//! 2. **Forward compatibility**: newer payloads that add unknown JSON fields to
//!    existing messages or models still deserialize cleanly (no accidental
//!    `#[serde(deny_unknown_fields)]`).

use nc_protocol::wire::{ServerFrame, ops};
use nc_protocol::{
    Account, Checkpoint, Domain, Event, FileChange, ItemStatus, Shell, Stored, Thread,
    ThreadDetail, ThreadStatus, Turn, TurnStatus,
};
use serde_json::json;

#[test]
fn legacy_client_commands_deserialize_with_defaults() {
    let acc: ops::AccountAdd =
        serde_json::from_str(r#"{"label":"Personal","config_dir":null}"#).unwrap();
    assert_eq!(acc.provider, "claude");
    assert_eq!(acc.label, "Personal");
    assert_eq!(acc.config_dir, None);
    assert_eq!(acc.domain_id, None);

    let dom: ops::DomainSet =
        serde_json::from_str(r#"{"domain_id":null,"name":"work","roots":["/src"]}"#).unwrap();
    assert_eq!(dom.domain_id, None);
    assert_eq!(dom.name, "work");
    assert_eq!(dom.roots, vec!["/src"]);
    assert!(dom.authorities.is_empty());

    let start: ops::ThreadStart = serde_json::from_str(
        r#"{"path":"/src/app","account_id":"a1","model":"claude-haiku-4-5","text":"hello"}"#,
    )
    .unwrap();
    assert!(start.add_dirs.is_empty());
    assert!(!start.worktree);
    assert_eq!(start.permission_mode, None);

    let rb: ops::TurnRollback =
        serde_json::from_str(r#"{"thread_id":"t1","turn_id":"u1"}"#).unwrap();
    assert!(rb.to_before);

    let resp: ops::RequestRespond =
        serde_json::from_str(r#"{"thread_id":"t1","request_id":"r1","allow":true}"#).unwrap();
    assert!(resp.allow);
    assert_eq!(resp.updated_input, None);
    assert_eq!(resp.message, None);
    assert_eq!(resp.interrupt, None);

    let search: ops::FsSearch = serde_json::from_str(r#"{"path":"/src/app"}"#).unwrap();
    assert_eq!(search.query, "");
    assert_eq!(search.limit, None);

    let read: ops::FsRead = serde_json::from_str(r#"{"path":"/src/app/README.md"}"#).unwrap();
    assert_eq!(read.start_line, None);
    assert_eq!(read.end_line, None);
}

#[test]
fn legacy_phase1_events_deserialize_and_fold() {
    let raw_events = [
        r#"{"type":"project_added","project_id":"p1","path":"/src/app","name":"app"}"#,
        r#"{"type":"account_added","account_id":"a1","provider":"claude","label":"Work","config_dir":"/home/u/.nix3code/accounts/a1"}"#,
        r#"{"type":"domain_set","domain_id":"d1","name":"work","roots":["/src"]}"#,
        r#"{"type":"thread_created","thread_id":"t1","project_id":"p1","account_id":"a1","title":"Legacy","model":"haiku","provider_session_id":"s1"}"#,
        r#"{"type":"turn_started","thread_id":"t1","turn_id":"u1","continues":null}"#,
        r#"{"type":"item_started","thread_id":"t1","turn_id":"u1","item_id":"i1","kind":"user_text","text":"hi","tool":null}"#,
        r#"{"type":"item_finished","thread_id":"t1","item_id":"i1","text":null,"tool_input":null,"aborted":false}"#,
        r#"{"type":"turn_ended","thread_id":"t1","turn_id":"u1","outcome":"completed","cause":null,"error":null,"cost_usd":0.001}"#,
    ];

    let mut shell = Shell {
        reviews: vec![],
        seq: 0,
        projects: vec![],
        accounts: vec![],
        domains: vec![],
        threads: vec![],
    };
    let mut detail: Option<ThreadDetail> = None;

    for (idx, raw) in raw_events.iter().enumerate() {
        let event: Event = serde_json::from_str(raw).unwrap_or_else(|e| {
            panic!("failed to parse legacy event #{idx}: {e}\n{raw}");
        });
        let stored = Stored {
            seq: (idx + 1) as u64,
            at: 1000 + idx as i64,
            event,
        };
        shell.apply(&stored);
        if let Event::ThreadCreated { .. } = &stored.event {
            detail = Some(ThreadDetail {
                thread: shell.threads[0].clone(),
                turns: vec![],
                items: vec![],
                requests: vec![],
                queued: vec![],
            });
        } else if let Some(d) = detail.as_mut() {
            d.apply(&stored);
        }
    }

    assert_eq!(shell.domains.len(), 1);
    assert!(shell.domains[0].authorities.is_empty());
    assert_eq!(shell.threads.len(), 1);
    let t = &shell.threads[0];
    assert_eq!(t.permission_mode, "default");
    assert!(t.add_dirs.is_empty());
    assert_eq!(t.worktree, None);
    assert!(!t.pinned);
    assert!(!t.archived);
    assert_eq!(t.status, ThreadStatus::Idle);

    let d = detail.expect("thread detail");
    assert_eq!(d.turns.len(), 1);
    assert_eq!(d.turns[0].origin, None);
    assert_eq!(d.turns[0].checkpoint, None);
    assert!(!d.turns[0].rolled_back);
    assert_eq!(d.turns[0].status, TurnStatus::Completed);
    assert_eq!(d.items.len(), 1);
    assert_eq!(d.items[0].status, ItemStatus::Done);
    assert!(d.queued.is_empty());
}

#[test]
fn legacy_server_snapshots_deserialize_into_current_client_models() {
    let legacy_shell = json!({
        "seq": 42,
        "projects": [{"id": "p1", "path": "/src/app", "name": "app"}],
        "accounts": [{
            "id": "a1",
            "provider": "claude",
            "label": "Personal",
            "config_dir": "/tmp/a1"
        }],
        "threads": [{
            "id": "t1",
            "project_id": "p1",
            "account_id": "a1",
            "title": "Fix build",
            "model": "haiku",
            "provider_session_id": "s1",
            "status": "idle",
            "active_turn_id": null,
            "pending_requests": 0,
            "last_seq": 42,
            "created_at": 100,
            "updated_at": 200
        }]
    });
    let shell: Shell = serde_json::from_value(legacy_shell).unwrap();
    assert!(shell.domains.is_empty());
    assert_eq!(shell.accounts[0].signed_in, None);
    assert_eq!(shell.accounts[0].email, None);
    assert_eq!(shell.accounts[0].domain_id, None);
    assert_eq!(shell.threads[0].permission_mode, "default");
    assert!(shell.threads[0].add_dirs.is_empty());
    assert_eq!(shell.threads[0].worktree, None);
    assert!(!shell.threads[0].pinned);
    assert!(!shell.threads[0].archived);

    let legacy_detail = json!({
        "thread": {
            "id": "t1",
            "project_id": "p1",
            "account_id": "a1",
            "title": "Fix build",
            "model": "haiku",
            "provider_session_id": "s1",
            "status": "idle",
            "active_turn_id": null,
            "pending_requests": 0,
            "last_seq": 42,
            "created_at": 100,
            "updated_at": 200
        },
        "turns": [{
            "id": "u1",
            "ordinal": 1,
            "status": "completed",
            "continues": null,
            "cause": null,
            "error": null,
            "cost_usd": 0.01,
            "started_at": 100,
            "ended_at": 200
        }],
        "items": [],
        "requests": []
    });
    let detail: ThreadDetail = serde_json::from_value(legacy_detail).unwrap();
    assert!(detail.queued.is_empty());
    assert_eq!(detail.turns[0].origin, None);
    assert_eq!(detail.turns[0].checkpoint, None);
    assert!(!detail.turns[0].rolled_back);
}

#[test]
fn newer_server_payloads_with_extra_fields_are_tolerated() {
    let future_frame = json!({
        "type": "event",
        "future_envelope_flag": true,
        "event": {
            "seq": 9,
            "at": 9000,
            "future_stored_meta": {"host": "max-framework"},
            "event": {
                "type": "thread_created",
                "thread_id": "t9",
                "project_id": "p1",
                "account_id": "a1",
                "title": "Future thread",
                "model": "sonnet",
                "permission_mode": "plan",
                "provider_session_id": "s9",
                "add_dirs": [],
                "future_effort_level": "high"
            }
        }
    });
    let parsed: ServerFrame = serde_json::from_value(future_frame).unwrap();
    match parsed {
        ServerFrame::Event { event } => {
            assert_eq!(event.seq, 9);
            assert!(matches!(
                event.event,
                Event::ThreadCreated {
                    ref thread_id,
                    permission_mode: Some(ref mode),
                    ..
                } if thread_id == "t9" && mode == "plan"
            ));
        }
        other => panic!("expected Event frame, got {other:?}"),
    }

    let future_shell = json!({
        "seq": 10,
        "future_server_version": "0.99.0",
        "projects": [{"id": "p1", "path": "/p", "name": "p", "extra": 1}],
        "accounts": [{
            "id": "a1",
            "provider": "claude",
            "label": "A",
            "config_dir": "/c",
            "future_quota": 99
        }],
        "domains": [{
            "id": "d1",
            "name": "work",
            "roots": ["/p"],
            "authorities": [{"name": "gh", "family": "github", "extra": "ok"}],
            "future_policy": "strict"
        }],
        "threads": [{
            "id": "t1",
            "project_id": "p1",
            "account_id": "a1",
            "title": "T",
            "model": "haiku",
            "permission_mode": "acceptEdits",
            "provider_session_id": "s1",
            "status": "running",
            "active_turn_id": "u1",
            "pending_requests": 1,
            "last_seq": 10,
            "created_at": 1,
            "updated_at": 2,
            "future_tags": ["urgent"]
        }]
    });
    let shell: Shell = serde_json::from_value(future_shell).unwrap();
    let _: &Account = &shell.accounts[0];
    let _: &Domain = &shell.domains[0];
    let _: &Thread = &shell.threads[0];
    assert_eq!(shell.threads[0].permission_mode, "acceptEdits");

    let future_turn = json!({
        "id": "u1",
        "ordinal": 1,
        "status": "completed",
        "continues": null,
        "origin": null,
        "cause": null,
        "error": null,
        "cost_usd": null,
        "started_at": 1,
        "ended_at": 2,
        "checkpoint": {
            "before": "aaa",
            "after": "bbb",
            "files": [{
                "path": "src/lib.rs",
                "change": "modified",
                "added": 3,
                "removed": 1,
                "future_mode": "100644"
            }],
            "future_summary": "1 file"
        },
        "rolled_back": false,
        "future_tokens": {"input": 100, "output": 50}
    });
    let turn: Turn = serde_json::from_value(future_turn).unwrap();
    let cp: &Checkpoint = turn.checkpoint.as_ref().unwrap();
    let fc: &FileChange = &cp.files[0];
    assert_eq!(fc.path, "src/lib.rs");
}

#[test]
fn terminal_wire_defaults_statuses_and_forward_compat() {
    // Default impl and serde defaults must agree on 80x24.
    let by_default = ops::TerminalOpen::default();
    let by_serde: ops::TerminalOpen = serde_json::from_str("{}").unwrap();
    assert_eq!(by_default, by_serde);
    assert_eq!((by_serde.cols, by_serde.rows), (80, 24));

    // TerminalStatus clearly distinguishes Running, code exit, and signal exit.
    let running: ops::TerminalInfo = serde_json::from_value(json!({
        "terminal_id": "t1",
        "cwd": "/src",
        "shell": "/bin/sh",
        "cols": 80,
        "rows": 24,
        "future_title": "bash"
    }))
    .unwrap();
    assert_eq!(running.status, ops::TerminalStatus::Running);

    let exited_code: ops::TerminalStatus =
        serde_json::from_value(json!({"state": "exited", "code": 0})).unwrap();
    assert_eq!(
        exited_code,
        ops::TerminalStatus::Exited {
            code: Some(0),
            signal: None
        }
    );

    let exited_sig: ops::TerminalStatus =
        serde_json::from_value(json!({"state": "exited", "signal": 9})).unwrap();
    assert_eq!(
        exited_sig,
        ops::TerminalStatus::Exited {
            code: None,
            signal: Some(9)
        }
    );

    // TerminalOutput and TerminalExit frames tolerate unknown fields.
    let out_frame: ServerFrame = serde_json::from_value(json!({
        "type": "terminal_output",
        "terminal_id": "t1",
        "offset": 12,
        "data_b64": "aGk=",
        "future_encoding": "utf8"
    }))
    .unwrap();
    assert!(matches!(
        out_frame,
        ServerFrame::TerminalOutput { offset: 12, .. }
    ));

    let exit_frame: ServerFrame = serde_json::from_value(json!({
        "type": "terminal_exit",
        "terminal_id": "t1",
        "signal": 15,
        "future_note": "sigterm"
    }))
    .unwrap();
    assert!(matches!(
        exit_frame,
        ServerFrame::TerminalExit {
            code: None,
            signal: Some(15),
            ..
        }
    ));
}

#[test]
fn legacy_sidebars_and_queues_do_not_invent_reviews() {
    let shell: Shell = serde_json::from_value(json!({
        "seq": 1, "threads": [], "projects": [], "accounts": []
    }))
    .unwrap();
    assert!(shell.reviews.is_empty());
    assert!(
        serde_json::to_value(shell)
            .unwrap()
            .get("reviews")
            .is_none()
    );
    for raw in [
        json!({"type":"message_queued","thread_id":"peer","message_id":"q","text":"ordinary"}),
        json!({"type":"message_unqueued","thread_id":"peer","message_id":"q"}),
    ] {
        let event: Event = serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(serde_json::to_value(event).unwrap(), raw);
    }
}
