//! A client's fold (nc-protocol) must agree with the store's projections: a snapshot taken at
//! any point, plus the events after it, gives the store's final state.

use nc_protocol::{
    Change, Checkpoint, Event, FileChange, ItemKind, Outcome, Resolution, Sender, ToolCall,
    Worktree,
};
use nc_store::Store;
use serde_json::json;

const T: &str = "t1";

fn batches() -> Vec<Vec<Event>> {
    let thread = |id: &str| id.to_owned();
    vec![
        vec![
            Event::ProjectAdded {
                project_id: "p".into(),
                path: "/src".into(),
                name: "src".into(),
            },
            Event::AccountAdded {
                account_id: "a".into(),
                provider: "claude".into(),
                label: "me".into(),
                config_dir: "/c".into(),
            },
        ],
        vec![Event::ThreadCreated {
            thread_id: thread(T),
            project_id: "p".into(),
            account_id: "a".into(),
            title: "one".into(),
            model: "haiku".into(),
            permission_mode: None,
            provider_session_id: "s".into(),
            add_dirs: vec![],
            worktree: None,
            parent_thread_id: None,
        }],
        vec![Event::ThreadCreated {
            thread_id: "t2".into(),
            project_id: "p".into(),
            account_id: "a".into(),
            title: "two".into(),
            model: "haiku".into(),
            permission_mode: Some("plan".into()),
            provider_session_id: "s2".into(),
            add_dirs: vec![],
            worktree: Some(Worktree {
                path: "/wt/two".into(),
                branch: "nix3code/two-abc123".into(),
                base: "c0".into(),
            }),
            parent_thread_id: Some(thread(T)),
        }],
        vec![Event::SessionBound {
            thread_id: thread(T),
            provider_session_id: "s-bound".into(),
        }],
        vec![
            Event::TurnStarted {
                thread_id: thread(T),
                turn_id: "u1".into(),
                continues: None,
                origin: None,
                sender: Some(Sender::User),
            },
            Event::ItemStarted {
                thread_id: thread(T),
                turn_id: "u1".into(),
                item_id: "i1".into(),
                kind: ItemKind::UserText,
                text: "hi".into(),
                tool: None,
                sender: Some(Sender::User),
            },
            Event::ItemFinished {
                thread_id: thread(T),
                item_id: "i1".into(),
                text: None,
                tool_input: None,
                aborted: false,
            },
            Event::ItemStarted {
                thread_id: thread(T),
                turn_id: "u1".into(),
                item_id: "i2".into(),
                kind: ItemKind::AssistantText,
                text: String::new(),
                tool: None,
                sender: None,
            },
        ],
        vec![Event::ItemTextAppended {
            thread_id: thread(T),
            item_id: "i2".into(),
            text: "Hel".into(),
        }],
        vec![
            Event::ItemTextAppended {
                thread_id: thread(T),
                item_id: "i2".into(),
                text: "lo".into(),
            },
            Event::ItemFinished {
                thread_id: thread(T),
                item_id: "i2".into(),
                text: Some("Hello".into()),
                tool_input: None,
                aborted: false,
            },
            Event::ItemStarted {
                thread_id: thread(T),
                turn_id: "u1".into(),
                item_id: "i3".into(),
                kind: ItemKind::ToolCall,
                text: String::new(),
                tool: Some(ToolCall {
                    tool_use_id: "tu".into(),
                    name: "Write".into(),
                    input: json!({}),
                }),
                sender: None,
            },
            Event::ItemFinished {
                thread_id: thread(T),
                item_id: "i3".into(),
                text: None,
                tool_input: Some(json!({"a": 1})),
                aborted: false,
            },
            Event::RequestOpened {
                thread_id: thread(T),
                turn_id: "u1".into(),
                request_id: "r1".into(),
                item_id: Some("i3".into()),
                tool_name: "Write".into(),
                input: json!({"a": 1}),
                description: None,
            },
            Event::RequestOpened {
                thread_id: thread(T),
                turn_id: "u1".into(),
                request_id: "r2".into(),
                item_id: None,
                tool_name: "Bash".into(),
                input: json!({}),
                description: None,
            },
        ],
        vec![
            Event::RequestResolved {
                thread_id: thread(T),
                request_id: "r1".into(),
                resolution: Resolution::Allowed,
            },
            Event::ToolResultRecorded {
                thread_id: thread(T),
                item_id: "i3".into(),
                content: json!("ok"),
                is_error: false,
            },
            Event::ItemStarted {
                thread_id: thread(T),
                turn_id: "u1".into(),
                item_id: "i4".into(),
                kind: ItemKind::AssistantText,
                text: "partial".into(),
                tool: None,
                sender: None,
            },
        ],
        vec![Event::TurnEnded {
            thread_id: thread(T),
            turn_id: "u1".into(),
            outcome: Outcome::Interrupted,
            cause: Some("server_restart".into()),
            error: None,
            cost_usd: Some(0.5),
        }],
        vec![Event::TurnCheckpointed {
            thread_id: thread(T),
            turn_id: "u1".into(),
            checkpoint: Checkpoint {
                before: Some("c0".into()),
                after: "c1".into(),
                files: vec![FileChange {
                    path: "b.rs".into(),
                    old_path: Some("a.rs".into()),
                    change: Change::Renamed,
                    added: Some(2),
                    removed: None,
                }],
            },
        }],
        vec![Event::TurnStarted {
            thread_id: thread(T),
            turn_id: "u2".into(),
            continues: Some("u1".into()),
            origin: None,
            sender: Some(Sender::Agent {
                thread_id: "t2".into(),
                title: "two".into(),
            }),
        }],
        vec![Event::DomainSet {
            domain_id: "d1".into(),
            name: "oss".into(),
            roots: vec!["/work".into()],
            authorities: vec![],
        }],
        vec![Event::AccountAssigned {
            account_id: "a".into(),
            domain_id: Some("d1".into()),
        }],
        vec![Event::DomainSet {
            domain_id: "d1".into(),
            name: "open source".into(),
            roots: vec!["/work".into(), "/play".into()],
            authorities: vec![nc_protocol::DomainAuthority {
                name: "oss-git-ssh".into(),
                family: "ssh".into(),
            }],
        }],
    ]
}

#[test]
fn a_snapshot_at_any_point_plus_the_rest_of_the_log_is_the_final_state() {
    let mut s = Store::open_in_memory().unwrap();
    let mut shells = vec![];
    let mut details = vec![];
    for (i, batch) in batches().into_iter().enumerate() {
        s.append(100 + i as i64, &batch).unwrap();
        shells.push(s.shell().unwrap());
        details.push(s.thread(T).unwrap());
    }
    let final_shell = s.shell().unwrap();
    let final_detail = s.thread(T).unwrap().unwrap();
    assert_eq!(final_detail.thread.pending_requests, 0);
    assert_eq!(
        final_shell
            .threads
            .iter()
            .find(|t| t.id == T)
            .unwrap()
            .active_turn_id
            .as_deref(),
        Some("u2")
    );

    for (k, mut shell) in shells.into_iter().enumerate() {
        for e in s.events_after(shell.seq, None, 10_000).unwrap() {
            shell.apply(&e);
        }
        assert_eq!(
            shell, final_shell,
            "shell from the snapshot after batch {k}"
        );
    }
    for (k, detail) in details.into_iter().enumerate() {
        let Some(mut detail) = detail else { continue };
        for e in s
            .events_after(detail.thread.last_seq, None, 10_000)
            .unwrap()
        {
            detail.apply(&e);
        }
        assert_eq!(
            detail, final_detail,
            "thread from the snapshot after batch {k}"
        );
    }
}

#[test]
fn pending_requests_are_counted_while_they_wait() {
    let mut s = Store::open_in_memory().unwrap();
    let b = batches();
    for (i, batch) in b[..7].iter().enumerate() {
        s.append(i as i64, batch).unwrap();
    }
    let t = s.thread(T).unwrap().unwrap().thread;
    assert_eq!(
        (t.pending_requests, t.status),
        (2, nc_protocol::ThreadStatus::Waiting)
    );
    s.append(8, &b[7]).unwrap();
    let t = s.thread(T).unwrap().unwrap().thread;
    assert_eq!(
        (t.pending_requests, t.status),
        (1, nc_protocol::ThreadStatus::Waiting)
    );
}
