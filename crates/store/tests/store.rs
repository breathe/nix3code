use nc_protocol::{
    Event, ItemKind, ItemStatus, Outcome, RequestStatus, Resolution, ThreadStatus, ToolCall,
    TurnStatus,
};
use nc_store::{Error, Store};
use serde_json::json;

const T: &str = "thread-1";

fn setup() -> Vec<Event> {
    vec![
        Event::ProjectAdded {
            project_id: "p".into(),
            path: "/src/app".into(),
            name: "app".into(),
        },
        Event::AccountAdded {
            account_id: "a".into(),
            provider: "claude".into(),
            label: "Personal".into(),
            config_dir: "/home/me/.nix3code/accounts/a".into(),
        },
        Event::ThreadCreated {
            thread_id: T.into(),
            project_id: "p".into(),
            account_id: "a".into(),
            title: "Fix the build".into(),
            model: "haiku".into(),
            permission_mode: None,
            provider_session_id: "s-1".into(),
            add_dirs: vec![],
            worktree: None,
            parent_thread_id: None,
        },
    ]
}

fn turn(turn_id: &str) -> Vec<Event> {
    vec![
        Event::TurnStarted {
            thread_id: T.into(),
            turn_id: turn_id.into(),
            continues: None,
            origin: None,
            sender: None,
        },
        Event::ItemStarted {
            thread_id: T.into(),
            turn_id: turn_id.into(),
            item_id: format!("{turn_id}-user"),
            kind: ItemKind::UserText,
            text: "write a.txt".into(),
            tool: None,
            sender: None,
        },
        Event::ItemFinished {
            thread_id: T.into(),
            item_id: format!("{turn_id}-user"),
            text: None,
            tool_input: None,
            aborted: false,
        },
    ]
}

fn store() -> Store {
    let mut s = Store::open_in_memory().unwrap();
    s.append(1, &setup()).unwrap();
    s
}

#[test]
fn a_turn_with_streaming_text_a_tool_call_and_an_approval() {
    let mut s = store();
    s.append(2, &turn("u1")).unwrap();
    s.append(
        3,
        &[
            Event::ItemStarted {
                thread_id: T.into(),
                turn_id: "u1".into(),
                item_id: "tool".into(),
                kind: ItemKind::ToolCall,
                text: String::new(),
                tool: Some(ToolCall {
                    tool_use_id: "toolu_1".into(),
                    name: "Write".into(),
                    input: json!({}),
                }),
                sender: None,
            },
            Event::ItemFinished {
                thread_id: T.into(),
                item_id: "tool".into(),
                text: None,
                tool_input: Some(json!({"file_path": "a.txt", "content": "hi"})),
                aborted: false,
            },
            Event::RequestOpened {
                thread_id: T.into(),
                turn_id: "u1".into(),
                request_id: "r1".into(),
                item_id: Some("tool".into()),
                tool_name: "Write".into(),
                input: json!({"file_path": "a.txt", "content": "hi"}),
                description: Some("a.txt".into()),
            },
        ],
    )
    .unwrap();
    assert_eq!(
        s.thread(T).unwrap().unwrap().thread.status,
        ThreadStatus::Waiting
    );

    s.append(
        4,
        &[
            Event::RequestResolved {
                thread_id: T.into(),
                request_id: "r1".into(),
                resolution: Resolution::Allowed,
            },
            Event::ToolResultRecorded {
                thread_id: T.into(),
                item_id: "tool".into(),
                content: json!("File created"),
                is_error: false,
            },
            Event::ItemStarted {
                thread_id: T.into(),
                turn_id: "u1".into(),
                item_id: "reply".into(),
                kind: ItemKind::AssistantText,
                text: String::new(),
                tool: None,
                sender: None,
            },
            Event::ItemTextAppended {
                thread_id: T.into(),
                item_id: "reply".into(),
                text: "Do".into(),
            },
        ],
    )
    .unwrap();
    let d = s.thread(T).unwrap().unwrap();
    assert_eq!(d.thread.status, ThreadStatus::Running);
    assert_eq!(d.items.last().unwrap().text, "Do");
    assert_eq!(d.items.last().unwrap().status, ItemStatus::Streaming);

    let last = s
        .append(
            5,
            &[
                Event::ItemTextAppended {
                    thread_id: T.into(),
                    item_id: "reply".into(),
                    text: "ne".into(),
                },
                Event::ItemFinished {
                    thread_id: T.into(),
                    item_id: "reply".into(),
                    text: None,
                    tool_input: None,
                    aborted: false,
                },
                Event::TurnEnded {
                    thread_id: T.into(),
                    turn_id: "u1".into(),
                    outcome: Outcome::Completed,
                    cause: None,
                    error: None,
                    cost_usd: Some(0.001),
                },
            ],
        )
        .unwrap();

    let d = s.thread(T).unwrap().unwrap();
    assert_eq!(d.thread.status, ThreadStatus::Idle);
    assert_eq!(d.thread.active_turn_id, None);
    assert_eq!(d.thread.last_seq, last);
    assert_eq!(d.thread.updated_at, 5);
    assert_eq!(d.turns.len(), 1);
    assert_eq!(
        (d.turns[0].ordinal, d.turns[0].status, d.turns[0].ended_at),
        (1, TurnStatus::Completed, Some(5))
    );
    let ordinals: Vec<_> = d.items.iter().map(|i| (i.ordinal, i.id.as_str())).collect();
    assert_eq!(ordinals, [(1, "u1-user"), (2, "tool"), (3, "reply")]);
    assert_eq!(
        d.items[1].tool.as_ref().unwrap().input["content"],
        "hi",
        "the final input replaced the streamed one"
    );
    assert_eq!(d.items[1].result, Some(json!("File created")));
    assert_eq!(d.items[2].text, "Done");
    assert_eq!(d.requests[0].status, RequestStatus::Allowed);
}

#[test]
fn ending_a_turn_settles_what_it_left_open() {
    let mut s = store();
    s.append(2, &turn("u1")).unwrap();
    s.append(
        3,
        &[
            Event::ItemStarted {
                thread_id: T.into(),
                turn_id: "u1".into(),
                item_id: "reply".into(),
                kind: ItemKind::AssistantText,
                text: "The".into(),
                tool: None,
                sender: None,
            },
            Event::RequestOpened {
                thread_id: T.into(),
                turn_id: "u1".into(),
                request_id: "r1".into(),
                item_id: None,
                tool_name: "Bash".into(),
                input: json!({"command": "ls"}),
                description: None,
            },
        ],
    )
    .unwrap();
    assert_eq!(s.running_threads().unwrap().len(), 1);

    s.append(
        4,
        &[Event::TurnEnded {
            thread_id: T.into(),
            turn_id: "u1".into(),
            outcome: Outcome::Interrupted,
            cause: Some("server_restart".into()),
            error: None,
            cost_usd: None,
        }],
    )
    .unwrap();
    let d = s.thread(T).unwrap().unwrap();
    assert_eq!(d.requests[0].status, RequestStatus::Expired);
    assert_eq!(d.items[1].status, ItemStatus::Aborted);
    assert_eq!(d.items[1].text, "The", "partial text is kept");
    assert_eq!(d.turns[0].status, TurnStatus::Interrupted);
    assert_eq!(d.turns[0].cause.as_deref(), Some("server_restart"));
    assert_eq!(d.thread.status, ThreadStatus::Idle);
    assert!(s.running_threads().unwrap().is_empty());

    // The next turn gets the next ordinal.
    s.append(5, &turn("u2")).unwrap();
    assert_eq!(s.thread(T).unwrap().unwrap().turns[1].ordinal, 2);
}

fn invariant(r: Result<u64, Error>) -> String {
    match r {
        Err(Error::Invariant(m)) => m,
        other => panic!("wanted an invariant error, got {other:?}"),
    }
}

#[test]
fn a_violation_rolls_back_the_whole_batch() {
    let mut s = store();
    let before = s.last_seq().unwrap();
    let mut batch = turn("u1");
    batch.push(Event::ItemTextAppended {
        thread_id: T.into(),
        item_id: "nope".into(),
        text: "x".into(),
    });
    let m = invariant(s.append(2, &batch));
    assert!(m.contains("nope"), "{m}");
    assert_eq!(s.last_seq().unwrap(), before);
    let d = s.thread(T).unwrap().unwrap();
    assert!(d.turns.is_empty() && d.items.is_empty());
    assert_eq!(d.thread.status, ThreadStatus::Idle);
}

#[test]
fn invariants() {
    let mut s = store();
    s.append(2, &turn("u1")).unwrap();
    // One running turn per thread.
    invariant(s.append(
        3,
        &[Event::TurnStarted {
            thread_id: T.into(),
            turn_id: "u2".into(),
            continues: None,
            origin: None,
            sender: None,
        }],
    ));
    // No text after an item is finished.
    invariant(s.append(
        3,
        &[Event::ItemTextAppended {
            thread_id: T.into(),
            item_id: "u1-user".into(),
            text: "x".into(),
        }],
    ));
    // Events for unknown threads.
    invariant(s.append(
        3,
        &[Event::TurnStarted {
            thread_id: "ghost".into(),
            turn_id: "u9".into(),
            continues: None,
            origin: None,
            sender: None,
        }],
    ));
    // Requests resolve once.
    let open = Event::RequestOpened {
        thread_id: T.into(),
        turn_id: "u1".into(),
        request_id: "r".into(),
        item_id: None,
        tool_name: "Bash".into(),
        input: json!({}),
        description: None,
    };
    let resolve = Event::RequestResolved {
        thread_id: T.into(),
        request_id: "r".into(),
        resolution: Resolution::Denied,
    };
    s.append(3, &[open, resolve.clone()]).unwrap();
    invariant(s.append(4, &[resolve]));
    // Nothing joins a turn after it ended.
    let end = Event::TurnEnded {
        thread_id: T.into(),
        turn_id: "u1".into(),
        outcome: Outcome::Completed,
        cause: None,
        error: None,
        cost_usd: None,
    };
    s.append(5, std::slice::from_ref(&end)).unwrap();
    invariant(s.append(6, &[end]));
    invariant(s.append(
        6,
        &[Event::ItemStarted {
            thread_id: T.into(),
            turn_id: "u1".into(),
            item_id: "late".into(),
            kind: ItemKind::AssistantText,
            text: String::new(),
            tool: None,
            sender: None,
        }],
    ));
}

#[test]
fn events_after_filters_by_thread() {
    let mut s = store();
    s.append(2, &turn("u1")).unwrap();
    let all = s.events_after(0, None, 100).unwrap();
    assert_eq!(all.len(), 6);
    assert!(all.windows(2).all(|w| w[0].seq < w[1].seq));
    let thread = s.events_after(0, Some(T), 100).unwrap();
    assert_eq!(
        thread.len(),
        4,
        "the project and account events are not the thread's"
    );
    let tail = s.events_after(all[3].seq, Some(T), 1).unwrap();
    assert_eq!(tail.len(), 1);
    assert_eq!(tail[0].event, all[4].event);
}

#[test]
fn reopen_and_rebuild_give_the_same_state() {
    let dir = std::env::temp_dir().join(format!("nc-store-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("state.sqlite");
    let (shell, detail) = {
        let mut s = Store::open(&path).unwrap();
        s.append(1, &setup()).unwrap();
        s.append(2, &turn("u1")).unwrap();
        (s.shell().unwrap(), s.thread(T).unwrap())
    };
    let mut s = Store::open(&path).unwrap();
    assert_eq!(s.shell().unwrap(), shell);
    s.rebuild().unwrap();
    assert_eq!(s.shell().unwrap(), shell);
    assert_eq!(s.thread(T).unwrap(), detail);
    drop(s);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn refuses_a_newer_schema() {
    let dir = std::env::temp_dir().join(format!("nc-store-schema-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("state.sqlite");
    drop(Store::open(&path).unwrap());
    rusqlite::Connection::open(&path)
        .unwrap()
        .pragma_update(None, "user_version", 99)
        .unwrap();
    assert!(matches!(Store::open(&path), Err(Error::Invariant(_))));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn running_turns_are_counted_without_opening_the_store() {
    let dir = std::env::temp_dir().join(format!("nc-store-turns-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("state.sqlite");
    let mut s = Store::open(&path).unwrap();
    s.append(1, &setup()).unwrap();
    assert_eq!(Store::running_turns(&path).unwrap(), 0);
    s.append(2, &turn("u1")).unwrap();
    assert_eq!(
        Store::running_turns(&path).unwrap(),
        1,
        "asked while the store is open elsewhere"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_receipt_conflict_rolls_back_the_log_queue_and_reorder() {
    let mut s = store();
    let queue = |id: &str| Event::MessageQueued {
        review: false,
        thread_id: T.into(),
        message_id: id.into(),
        text: "review".into(),
        sender: Some(nc_protocol::Sender::Agent {
            thread_id: "caller".into(),
            title: "Primary".into(),
        }),
    };
    let steer = |id: &str| Event::MessageReordered {
        thread_id: T.into(),
        message_id: id.into(),
        index: 0,
    };
    let last = s
        .append_with_send_receipt(2, &[queue("one")], Some("request"))
        .unwrap();
    // Simulate a second writer after both missed the original receipt.
    assert!(matches!(
        s.append_with_send_receipt(3, &[queue("two"), steer("two")], Some("request")),
        Err(Error::Sqlite(_))
    ));
    assert_eq!(s.last_seq().unwrap(), last);
    assert_eq!(s.thread(T).unwrap().unwrap().queued.len(), 1);
    s.append_with_send_receipt(4, &[queue("two"), steer("two")], Some("second"))
        .unwrap();
    s.rebuild().unwrap();
    assert_eq!(s.thread(T).unwrap().unwrap().queued[0].id, "two");
    assert_eq!(
        s.get_send_receipt("caller", T, "request").unwrap(),
        Some(("one".into(), "queued".into(), false))
    );
    assert_eq!(
        s.get_send_receipt("caller", T, "second").unwrap(),
        Some(("two".into(), "steered".into(), false))
    );
}

#[test]
fn a_queue_claim_requires_the_original_message_and_commits_with_its_turn() {
    let mut s = store();
    let mut claim = turn("claimed");
    claim.push(Event::MessageUnqueued {
        started_turn: Some("claimed".into()),
        thread_id: T.into(),
        message_id: "q".into(),
    });
    s.append(
        2,
        &[Event::MessageQueued {
            review: false,
            thread_id: T.into(),
            message_id: "q".into(),
            text: "edited".into(),
            sender: None,
        }],
    )
    .unwrap();
    assert!(s.append(3, &claim).is_err());
    let detail = s.thread(T).unwrap().unwrap();
    assert!(detail.turns.is_empty());
    assert_eq!(detail.queued[0].text, "edited");
    s.append(
        4,
        &[Event::MessageEdited {
            thread_id: T.into(),
            message_id: "q".into(),
            text: "write a.txt".into(),
        }],
    )
    .unwrap();
    s.append(5, &claim).unwrap();
    s.rebuild().unwrap();
    let detail = s.thread(T).unwrap().unwrap();
    assert_eq!(detail.turns.len(), 1);
    assert!(detail.queued.is_empty());
}

fn queue_review(s: &mut Store) {
    let mut caller = setup().pop().unwrap();
    if let Event::ThreadCreated {
        thread_id,
        provider_session_id,
        ..
    } = &mut caller
    {
        *thread_id = "caller".into();
        *provider_session_id = "s-caller".into();
    }
    s.append(1, &[caller]).unwrap();
    s.append_with_send_receipt(
        2,
        &[Event::MessageQueued {
            review: true,
            thread_id: T.into(),
            message_id: "q".into(),
            text: "write a.txt".into(),
            sender: Some(nc_protocol::Sender::Agent {
                thread_id: "caller".into(),
                title: "Primary".into(),
            }),
        }],
        Some("r"),
    )
    .unwrap();
}

#[test]
fn review_follows_promotion_and_restart_then_retires() {
    let mut s = store();
    queue_review(&mut s);
    let mut batch = turn("original");
    batch.push(Event::MessageUnqueued {
        started_turn: Some("original".into()),
        thread_id: T.into(),
        message_id: "q".into(),
    });
    assert!(s.append(3, &batch[batch.len() - 1..]).is_err());
    let mut live = s.shell().unwrap();
    s.append(3, &batch).unwrap();
    let end = |id: &str, cause: Option<&str>| Event::TurnEnded {
        thread_id: T.into(),
        turn_id: id.into(),
        outcome: Outcome::Interrupted,
        cause: cause.map(str::to_owned),
        error: None,
        cost_usd: None,
    };
    s.append(4, &[end("original", Some("server_restart"))])
        .unwrap();
    s.rebuild().unwrap();
    let sync = |s: &Store, live: &mut nc_protocol::Shell| {
        for event in s.events_after(live.seq, None, 100).unwrap() {
            live.apply(&event);
        }
        assert_eq!(live.reviews, s.shell().unwrap().reviews);
    };
    sync(&s, &mut live);
    let expected = Some(("caller".to_owned(), "q".to_owned()));
    assert_eq!(s.review_recipient(T, "original").unwrap(), expected);
    let mut resumed = turn("next");
    if let Event::TurnStarted { continues, .. } = &mut resumed[0] {
        *continues = Some("original".into());
    }
    s.append(5, &resumed).unwrap();
    sync(&s, &mut live);
    assert_eq!(s.review_recipient(T, "original").unwrap(), None);
    assert_eq!(s.review_recipient(T, "next").unwrap(), expected);
    s.append(6, &[end("next", None)]).unwrap();
    sync(&s, &mut live);
    s.rebuild().unwrap();
    assert_eq!(s.review_recipient(T, "next").unwrap(), None);
    assert!(s.get_send_receipt("caller", T, "r").unwrap().is_some());
}

#[test]
fn editing_withdrawing_or_archiving_cancels_review() {
    for event in [
        Event::MessageEdited {
            thread_id: T.into(),
            message_id: "q".into(),
            text: "changed".into(),
        },
        Event::MessageUnqueued {
            started_turn: None,
            thread_id: T.into(),
            message_id: "q".into(),
        },
        Event::ThreadArchived {
            thread_id: "caller".into(),
            archived: true,
        },
        Event::ThreadModeSet {
            thread_id: T.into(),
            permission_mode: "plan".into(),
        },
        Event::ThreadArchived {
            thread_id: T.into(),
            archived: true,
        },
        Event::ReviewCancelled {
            thread_id: T.into(),
            binding: "q".into(),
        },
    ] {
        let mut s = store();
        queue_review(&mut s);
        assert!(s.review_recipient(T, "q").unwrap().is_some());
        let mut live = s.shell().unwrap();
        s.append(3, &[event]).unwrap();
        for update in s.events_after(live.seq, None, 10).unwrap() {
            live.apply(&update);
        }
        assert!(live.reviews.is_empty());
        assert_eq!(live.reviews, s.shell().unwrap().reviews);
        assert!(s.review_recipient(T, "q").unwrap().is_none());
    }
}

#[test]
fn admission_completion_is_atomic_and_replay_safe() {
    let mut s = store();
    let job = nc_store::Admission {
        id: "task".into(),
        project: "p".into(),
        cwd: "/src/app".into(),
        target: "main".into(),
        rev: "a".repeat(40),
        owner: T.into(),
        started: 1,
        state: "starting".into(),
        result: None,
    };
    assert!(s.claim_admission(&job, "key").unwrap().1);
    let notice = Event::MessageQueued {
        thread_id: T.into(),
        review: false,
        message_id: "notice".into(),
        text: "result".into(),
        sender: None,
    };
    let result = json!({"came":"admitted"});
    let before = s.last_seq().unwrap();
    assert!(
        s.finish_admission("task", &result, 3, vec![notice.clone(), notice.clone()])
            .is_err()
    );
    assert_eq!(s.last_seq().unwrap(), before);
    assert!(s.admission_for(T, "key").unwrap().unwrap().result.is_none());
    assert_eq!(
        s.finish_admission("task", &result, 4, vec![notice.clone()])
            .unwrap()
            .len(),
        1
    );
    s.rebuild().unwrap();
    assert!(
        s.finish_admission("task", &result, 5, vec![notice])
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        s.admission_for(T, "key").unwrap().unwrap().result,
        Some(result)
    );
    assert_eq!(s.thread(T).unwrap().unwrap().queued.len(), 1);
}

#[test]
fn usage_summary_aggregates_turns_costs_windows_and_thread_filters() {
    let mut s = store();
    // Add a second project, codex account, and thread to test grouping and filtering.
    s.append(
        10,
        &[
            Event::ProjectAdded {
                project_id: "p2".into(),
                path: "/src/other".into(),
                name: "other".into(),
            },
            Event::AccountAdded {
                account_id: "a2".into(),
                provider: "codex".into(),
                label: "Codex".into(),
                config_dir: "/tmp/a2".into(),
            },
            Event::ThreadCreated {
                thread_id: "t2".into(),
                project_id: "p2".into(),
                account_id: "a2".into(),
                title: "Second".into(),
                model: "gpt-5".into(),
                permission_mode: None,
                provider_session_id: "s2".into(),
                add_dirs: vec![],
                worktree: None,
                parent_thread_id: None,
            },
        ],
    )
    .unwrap();

    // Old turn on thread T (claude, cost $0.10) at t=100.
    s.append(
        100,
        &[
            Event::TurnStarted {
                thread_id: T.into(),
                turn_id: "u1".into(),
                continues: None,
                origin: None,
                sender: None,
            },
            Event::TurnEnded {
                thread_id: T.into(),
                turn_id: "u1".into(),
                outcome: Outcome::Completed,
                cause: None,
                error: None,
                cost_usd: Some(0.10),
            },
        ],
    )
    .unwrap();
    // Recent failed turn on thread T (claude, cost $0.25) at t=1000.
    s.append(
        1000,
        &[
            Event::TurnStarted {
                thread_id: T.into(),
                turn_id: "u2".into(),
                continues: None,
                origin: None,
                sender: None,
            },
            Event::TurnEnded {
                thread_id: T.into(),
                turn_id: "u2".into(),
                outcome: Outcome::Failed,
                cause: None,
                error: Some("boom".into()),
                cost_usd: Some(0.25),
            },
        ],
    )
    .unwrap();
    // Recent completed turn on thread t2 (codex, no reported cost) at t=2000.
    s.append(
        2000,
        &[
            Event::TurnStarted {
                thread_id: "t2".into(),
                turn_id: "u3".into(),
                continues: None,
                origin: None,
                sender: None,
            },
            Event::TurnEnded {
                thread_id: "t2".into(),
                turn_id: "u3".into(),
                outcome: Outcome::Completed,
                cause: None,
                error: None,
                cost_usd: None,
            },
        ],
    )
    .unwrap();

    // All-time across everything.
    let all = s.usage_summary(None, None, None).unwrap();
    assert_eq!(all.total_turns, 3);
    assert_eq!(all.completed_turns, 2);
    assert_eq!(all.failed_turns, 1);
    assert_eq!(all.turns_with_cost, 2);
    assert!((all.total_cost_usd - 0.35).abs() < 1e-9);
    assert_eq!(all.by_provider.len(), 2);
    assert_eq!(all.by_provider[0].provider, "claude");
    assert_eq!(all.by_provider[0].turns, 2);
    assert_eq!(all.by_provider[1].provider, "codex");
    assert_eq!(all.by_provider[1].turns_with_cost, 0);

    // Time window excludes u1 (t=100).
    let recent = s.usage_summary(Some(500), None, None).unwrap();
    assert_eq!(recent.total_turns, 2);
    assert!((recent.total_cost_usd - 0.25).abs() < 1e-9);

    // Allowed-threads filter hides p2/t2 completely.
    let only_t: std::collections::HashSet<String> = [T.to_owned()].into_iter().collect();
    let scoped = s.usage_summary(None, Some(&only_t), None).unwrap();
    assert_eq!(scoped.total_turns, 2);
    assert_eq!(scoped.by_project.len(), 1);
    assert_eq!(scoped.by_project[0].project_id, "p");
}

#[test]
fn wakeup_state_commits_atomically_survives_rebuild_and_cleans_up_on_delete() {
    let mut s = Store::open_in_memory().unwrap();
    s.append(1, &setup()).unwrap();
    // Non-active turn cannot be suppressed.
    assert!(!s.suppress_turn_wakeup(T, "u1").unwrap());
    assert!(!s.is_turn_wakeup_suppressed("u1").unwrap());

    // Start u1 and record wakeup hop + budget timestamp atomically.
    let commit = nc_store::WakeupCommit {
        wakeups: vec![(T.into(), 2)],
        ..Default::default()
    };
    s.append_with_receipt_and_wakeup(
        1000,
        &[Event::TurnStarted {
            thread_id: T.into(),
            turn_id: "u1".into(),
            continues: None,
            origin: None,
            sender: None,
        }],
        None,
        &commit,
    )
    .unwrap();
    assert_eq!(s.wakeup_hop(T).unwrap(), 2);
    assert_eq!(s.recent_wakeup_count(T, 500).unwrap(), 1);

    // Queue a depth-4 agent message: records its per-message hop and advances thread_wakeup_state
    // monotonically (2 -> 4) so back-to-back queued ping-pong cannot bypass the hop cap.
    let queued_commit = nc_store::WakeupCommit {
        queued_wakeups: vec![(T.into(), "qm1".into(), 4)],
        ..Default::default()
    };
    s.append_with_receipt_and_wakeup(
        1200,
        &[Event::MessageQueued {
            review: false,
            thread_id: T.into(),
            message_id: "qm1".into(),
            text: "queued agent".into(),
            sender: Some(nc_protocol::Sender::Agent {
                thread_id: "other".into(),
                title: "Other".into(),
            }),
        }],
        None,
        &queued_commit,
    )
    .unwrap();
    assert_eq!(s.wakeup_hop(T).unwrap(), 4);
    assert_eq!(s.queued_wakeup_hop("qm1").unwrap(), Some(4));
    assert_eq!(s.recent_wakeup_count(T, 500).unwrap(), 2);

    // Suppressing a non-active turn inside an unqueue batch rolls back the entire transaction
    // (leaving the queued message and its queued hop intact).
    let bad_cancel = nc_store::WakeupCommit {
        suppress_turns: vec![(T.into(), "wrong-turn".into())],
        ..Default::default()
    };
    assert!(
        s.append_with_receipt_and_wakeup(
            1300,
            &[Event::MessageUnqueued {
                thread_id: T.into(),
                message_id: "qm1".into(),
                started_turn: None,
            }],
            None,
            &bad_cancel,
        )
        .is_err()
    );
    assert_eq!(s.thread(T).unwrap().unwrap().queued.len(), 1);
    assert_eq!(s.queued_wakeup_hop("qm1").unwrap(), Some(4));
    assert!(!s.is_turn_wakeup_suppressed("wrong-turn").unwrap());

    // Atomic cancel: unqueue qm1 AND suppress active u1 in one SQLite transaction.
    let cancel = nc_store::WakeupCommit {
        suppress_turns: vec![(T.into(), "u1".into())],
        ..Default::default()
    };
    s.append_with_receipt_and_wakeup(
        1400,
        &[Event::MessageUnqueued {
            thread_id: T.into(),
            message_id: "qm1".into(),
            started_turn: None,
        }],
        None,
        &cancel,
    )
    .unwrap();
    assert!(s.thread(T).unwrap().unwrap().queued.is_empty());
    assert_eq!(s.queued_wakeup_hop("qm1").unwrap(), None);
    assert!(s.is_turn_wakeup_suppressed("u1").unwrap());

    // Re-queue qm2 at lower depth 3: thread_wakeup_state must NOT downgrade below 4, while qm2
    // keeps its own queued hop 3 across rebuild().
    s.append_with_receipt_and_wakeup(
        1450,
        &[Event::MessageQueued {
            review: false,
            thread_id: T.into(),
            message_id: "qm2".into(),
            text: "queued agent 2".into(),
            sender: None,
        }],
        None,
        &nc_store::WakeupCommit {
            queued_wakeups: vec![(T.into(), "qm2".into(), 3)],
            ..Default::default()
        },
    )
    .unwrap();

    // Operational wakeup state survives projection rebuilds.
    s.rebuild().unwrap();
    assert_eq!(s.wakeup_hop(T).unwrap(), 4);
    assert_eq!(s.queued_wakeup_hop("qm2").unwrap(), Some(3));
    assert_eq!(s.recent_wakeup_count(T, 500).unwrap(), 3);
    assert!(s.is_turn_wakeup_suppressed("u1").unwrap());

    // Ending u1 with clear_suppressed removes the suppression row atomically; pruning drops old
    // wakeup timestamps while keeping the new one. Agent wakeups advance monotonically (4 stays 4).
    let end_commit = nc_store::WakeupCommit {
        wakeups: vec![(T.into(), 3)],
        clear_suppressed: vec!["u1".into()],
        prune_before_ms: Some(1500),
        ..Default::default()
    };
    s.append_with_receipt_and_wakeup(
        2000,
        &[Event::TurnEnded {
            thread_id: T.into(),
            turn_id: "u1".into(),
            outcome: Outcome::Interrupted,
            cause: Some("cancelled".into()),
            error: None,
            cost_usd: None,
        }],
        None,
        &end_commit,
    )
    .unwrap();
    assert!(!s.is_turn_wakeup_suppressed("u1").unwrap());
    assert_eq!(s.wakeup_hop(T).unwrap(), 4);
    assert_eq!(s.recent_wakeup_count(T, 0).unwrap(), 1);

    // reset_hops resets hop to 0 without inflating wakeup_events; raise_hops raises monotonically.
    let reset = nc_store::WakeupCommit {
        reset_hops: vec![T.into()],
        ..Default::default()
    };
    s.append_with_receipt_and_wakeup(
        3000,
        &[Event::TurnStarted {
            thread_id: T.into(),
            turn_id: "u2".into(),
            continues: None,
            origin: None,
            sender: None,
        }],
        None,
        &reset,
    )
    .unwrap();
    assert_eq!(s.wakeup_hop(T).unwrap(), 0);
    assert_eq!(s.recent_wakeup_count(T, 0).unwrap(), 1);

    let raise = nc_store::WakeupCommit {
        raise_hops: vec![(T.into(), 3), (T.into(), 1)],
        ..Default::default()
    };
    s.append_with_receipt_and_wakeup(
        3100,
        &[Event::TurnEnded {
            thread_id: T.into(),
            turn_id: "u2".into(),
            outcome: Outcome::Completed,
            cause: None,
            error: None,
            cost_usd: None,
        }],
        None,
        &raise,
    )
    .unwrap();
    assert_eq!(s.wakeup_hop(T).unwrap(), 3);
    assert_eq!(s.recent_wakeup_count(T, 0).unwrap(), 1);

    // Deleting the thread cleans up all operational wakeup rows.
    s.append(
        4000,
        &[Event::ThreadDeleted {
            thread_id: T.into(),
        }],
    )
    .unwrap();
    assert_eq!(s.wakeup_hop(T).unwrap(), 0);
    assert_eq!(s.queued_wakeup_hop("qm2").unwrap(), None);
    assert_eq!(s.recent_wakeup_count(T, 0).unwrap(), 0);
}

#[test]
fn scheduled_tasks_persist_fire_atomically_and_clean_up_on_archive_delete() {
    let mut s = Store::open_in_memory().unwrap();
    s.append(1, &setup()).unwrap();

    let make_task = |id: &str, req: Option<&str>, recurring: bool, max_runs: Option<u32>| {
        nc_store::ScheduledTask {
            id: id.into(),
            thread_id: T.into(),
            client_request_id: req.map(str::to_owned),
            pinned_domain: Some("dom".into()),
            fire_hop: 1,
            prompt: format!("prompt-{id}"),
            interval_secs: 60,
            recurring,
            max_runs,
            runs: 0,
            next_fire_at: 10_000,
            last_fired_at: None,
            created_at: 1_000,
            cancelled_at: None,
            cancel_reason: None,
        }
    };

    // Idempotent creation with client_request_id and parameter-mismatch rejection.
    let t1 = make_task("sch-1", Some("req-1"), false, Some(1));
    let (created, dedup) = s.create_schedule(&t1, 2).unwrap();
    assert!(!dedup);
    assert_eq!(created.id, "sch-1");

    let mut replay = t1.clone();
    replay.id = "sch-1-replay".into();
    let (replayed, dedup) = s.create_schedule(&replay, 2).unwrap();
    assert!(dedup);
    assert_eq!(replayed.id, "sch-1");

    let mut mismatch = t1.clone();
    mismatch.id = "sch-1-mismatch".into();
    mismatch.prompt = "different".into();
    assert!(s.create_schedule(&mismatch, 2).is_err());

    // Active cap enforcement.
    let t2 = make_task("sch-2", None, true, Some(2));
    assert!(!s.create_schedule(&t2, 2).unwrap().1);
    let t3 = make_task("sch-3", None, false, Some(1));
    assert!(s.create_schedule(&t3, 2).is_err());

    // Fire rejects wrong event kinds and wrong thread_id without mutating schedule state.
    assert!(
        s.fire_schedule(
            "sch-1",
            10_000,
            10_500,
            Event::MessageQueued {
                thread_id: "other-thread".into(),
                message_id: "bad".into(),
                text: "x".into(),
                sender: None,
                review: false,
            },
            &nc_store::WakeupCommit::default(),
        )
        .is_err()
    );
    assert!(
        s.fire_schedule(
            "sch-1",
            10_000,
            10_500,
            Event::MessageQueued {
                thread_id: T.into(),
                message_id: "bad-rev".into(),
                text: "x".into(),
                sender: None,
                review: true,
            },
            &nc_store::WakeupCommit::default(),
        )
        .is_err()
    );
    // Stale expected_next_fire_at is a clean no-op.
    assert!(
        s.fire_schedule(
            "sch-1",
            9_999,
            10_500,
            Event::MessageQueued {
                thread_id: T.into(),
                message_id: "noop".into(),
                text: "x".into(),
                sender: None,
                review: false,
            },
            &nc_store::WakeupCommit::default(),
        )
        .unwrap()
        .is_none()
    );

    // One-shot fires atomically, completes, queues message, and commits wakeup accounting.
    let wakeup = nc_store::WakeupCommit {
        queued_wakeups: vec![(T.into(), "m-1".into(), 1)],
        ..Default::default()
    };
    let stored = s
        .fire_schedule(
            "sch-1",
            10_000,
            10_500,
            Event::MessageQueued {
                thread_id: T.into(),
                message_id: "m-1".into(),
                text: "prompt-sch-1".into(),
                sender: Some(nc_protocol::Sender::Agent {
                    thread_id: T.into(),
                    title: "Scheduled task".into(),
                }),
                review: false,
            },
            &wakeup,
        )
        .unwrap()
        .expect("one-shot fired");
    assert_eq!(stored.at, 10_500);
    let done1 = s.get_schedule("sch-1").unwrap().unwrap();
    assert_eq!(done1.runs, 1);
    assert_eq!(done1.last_fired_at, Some(10_500));
    assert_eq!(done1.cancel_reason.as_deref(), Some("completed"));
    assert_eq!(s.queued_wakeup_hop("m-1").unwrap(), Some(1));
    assert_eq!(
        s.queued_schedule_pin("m-1").unwrap(),
        Some(Some("dom".into()))
    );
    assert_eq!(s.recent_wakeup_count(T, 0).unwrap(), 1);

    // Recurring schedule fired far past due advances from `now` (no catch-up burst).
    let far_future = 10_000_000;
    assert!(
        s.fire_schedule(
            "sch-2",
            10_000,
            far_future,
            Event::MessageQueued {
                thread_id: T.into(),
                message_id: "m-2".into(),
                text: "prompt-sch-2".into(),
                sender: None,
                review: false,
            },
            &nc_store::WakeupCommit::default(),
        )
        .unwrap()
        .is_some()
    );
    let mid2 = s.get_schedule("sch-2").unwrap().unwrap();
    assert_eq!(mid2.runs, 1);
    assert_eq!(mid2.cancelled_at, None);
    assert_eq!(mid2.next_fire_at, far_future + 60_000);
    assert_eq!(
        s.queued_schedule_pin("m-2").unwrap(),
        Some(Some("dom".into()))
    );

    // Operational schedules and queued schedule pins survive projection rebuilds.
    s.rebuild().unwrap();
    assert_eq!(s.list_schedules(Some(T), None, false).unwrap().len(), 1);
    assert_eq!(s.list_schedules(Some(T), None, true).unwrap().len(), 2);
    assert_eq!(
        s.list_schedules(Some(T), Some(Some("dom")), true)
            .unwrap()
            .len(),
        2
    );
    assert!(
        s.list_schedules(Some(T), Some(Some("other-dom")), true)
            .unwrap()
            .is_empty()
    );
    // Domain-scoped idempotency: same client_request_id under another domain creates a distinct row.
    let mut other_dom_task = make_task("sch-other-dom", Some("req-1"), false, Some(1));
    other_dom_task.pinned_domain = Some("other-dom".into());
    other_dom_task.prompt = "other-domain-prompt".into();
    let (created_other, dedup_other) = s.create_schedule(&other_dom_task, 4).unwrap();
    assert!(!dedup_other);
    assert_eq!(created_other.id, "sch-other-dom");
    // Domain-scoped cancel cannot cancel a schedule pinned to a different domain.
    assert!(
        !s.cancel_schedule(
            "sch-other-dom",
            Some(T),
            Some(Some("dom")),
            far_future,
            "test"
        )
        .unwrap()
    );
    assert!(
        s.cancel_schedule(
            "sch-other-dom",
            Some(T),
            Some(Some("other-dom")),
            far_future,
            "test"
        )
        .unwrap()
    );
    assert_eq!(
        s.queued_schedule_pin("m-1").unwrap(),
        Some(Some("dom".into()))
    );

    // Promoting m-1 into a turn moves its pin from queued_schedule_pins -> turn_schedule_pins,
    // restart interruption keeps it, continuation propagates it, and terminal completion clears it.
    s.append(
        far_future + 1,
        &[
            Event::TurnStarted {
                thread_id: T.into(),
                turn_id: "u-sched-1".into(),
                continues: None,
                origin: None,
                sender: Some(nc_protocol::Sender::Agent {
                    thread_id: T.into(),
                    title: "Scheduled task".into(),
                }),
            },
            Event::ItemStarted {
                thread_id: T.into(),
                turn_id: "u-sched-1".into(),
                item_id: "u-sched-1/user".into(),
                kind: ItemKind::UserText,
                text: "prompt-sch-1".into(),
                tool: None,
                sender: None,
            },
            Event::ItemFinished {
                thread_id: T.into(),
                item_id: "u-sched-1/user".into(),
                text: None,
                tool_input: None,
                aborted: false,
            },
            Event::MessageUnqueued {
                thread_id: T.into(),
                message_id: "m-1".into(),
                started_turn: Some("u-sched-1".into()),
            },
        ],
    )
    .unwrap();
    assert_eq!(s.queued_schedule_pin("m-1").unwrap(), None);
    assert_eq!(
        s.turn_schedule_pin("u-sched-1").unwrap(),
        Some(Some("dom".into()))
    );
    s.append(
        far_future + 2,
        &[Event::TurnEnded {
            thread_id: T.into(),
            turn_id: "u-sched-1".into(),
            outcome: Outcome::Interrupted,
            cause: Some("server_shutdown".into()),
            error: None,
            cost_usd: None,
        }],
    )
    .unwrap();
    assert_eq!(
        s.turn_schedule_pin("u-sched-1").unwrap(),
        Some(Some("dom".into()))
    );
    s.append(
        far_future + 3,
        &[Event::TurnStarted {
            thread_id: T.into(),
            turn_id: "u-sched-2".into(),
            continues: Some("u-sched-1".into()),
            origin: None,
            sender: None,
        }],
    )
    .unwrap();
    assert_eq!(s.turn_schedule_pin("u-sched-1").unwrap(), None);
    assert_eq!(
        s.turn_schedule_pin("u-sched-2").unwrap(),
        Some(Some("dom".into()))
    );
    assert!(s.turn_originates_from_schedule(T, "u-sched-1").unwrap());
    assert!(s.turn_originates_from_schedule(T, "u-sched-2").unwrap());
    s.append(
        far_future + 4,
        &[Event::TurnEnded {
            thread_id: T.into(),
            turn_id: "u-sched-2".into(),
            outcome: Outcome::Completed,
            cause: None,
            error: None,
            cost_usd: None,
        }],
    )
    .unwrap();
    assert_eq!(s.turn_schedule_pin("u-sched-2").unwrap(), None);
    // A normal human turn is never treated as schedule-originated.
    s.append(
        far_future + 4,
        &[
            Event::TurnStarted {
                thread_id: T.into(),
                turn_id: "u-human".into(),
                continues: None,
                origin: None,
                sender: None,
            },
            Event::TurnEnded {
                thread_id: T.into(),
                turn_id: "u-human".into(),
                outcome: Outcome::Completed,
                cause: None,
                error: None,
                cost_usd: None,
            },
        ],
    )
    .unwrap();
    assert!(!s.turn_originates_from_schedule(T, "u-human").unwrap());
    assert_eq!(
        s.queued_schedule_pin("m-2").unwrap(),
        Some(Some("dom".into()))
    );

    // Archiving the thread auto-cancels remaining active schedules.
    s.append(
        far_future + 5,
        &[Event::ThreadArchived {
            thread_id: T.into(),
            archived: true,
        }],
    )
    .unwrap();
    let arch2 = s.get_schedule("sch-2").unwrap().unwrap();
    assert_eq!(arch2.cancel_reason.as_deref(), Some("thread_archived"));
    assert!(s.list_schedules(Some(T), None, false).unwrap().is_empty());

    // Deleting the thread deletes all schedule rows and remaining queued schedule pins.
    s.append(
        far_future + 6,
        &[Event::ThreadDeleted {
            thread_id: T.into(),
        }],
    )
    .unwrap();
    assert!(s.list_schedules(Some(T), None, true).unwrap().is_empty());
    assert_eq!(s.queued_schedule_pin("m-2").unwrap(), None);
}

#[test]
fn schema_19_database_upgrades_cleanly_to_schema_20() {
    let dir = std::env::temp_dir().join(format!(
        "nc-store-mig19-20-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("state.sqlite");

    // Simulate a database initialized at schema 19 (commit b042514) with a live scheduled task.
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let migrations_dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/migrations");
        let mut files: Vec<_> = std::fs::read_dir(&migrations_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "sql"))
            .collect();
        files.sort();
        assert!(files.len() >= 20);
        for (i, path) in files.iter().take(19).enumerate() {
            let sql = std::fs::read_to_string(path).unwrap();
            conn.execute_batch(&sql).unwrap();
            conn.pragma_update(None, "user_version", i + 1).unwrap();
        }
        conn.execute(
            "INSERT INTO scheduled_tasks \
             (id, thread_id, client_request_id, pinned_domain, fire_hop, prompt, interval_secs, \
              recurring, max_runs, runs, next_fire_at, created_at) \
             VALUES ('legacy-sch', 't', 'req-1', 'dom-a', 1, 'old prompt', 60, 0, 1, 0, 5000, 1000)",
            [],
        )
        .unwrap();
    }

    // Reopening via Store::open must apply migration 20 cleanly and support domain-scoped
    // idempotency plus queued/turn schedule pin tables.
    let mut store = Store::open(&db_path).unwrap();
    assert_eq!(store.queued_schedule_pin("missing").unwrap(), None);
    assert_eq!(store.turn_schedule_pin("missing").unwrap(), None);
    let new_domain_task = nc_store::ScheduledTask {
        id: "new-sch".into(),
        thread_id: "t".into(),
        client_request_id: Some("req-1".into()),
        pinned_domain: Some("dom-b".into()),
        fire_hop: 1,
        prompt: "new prompt".into(),
        interval_secs: 60,
        recurring: false,
        max_runs: Some(1),
        runs: 0,
        next_fire_at: 6000,
        last_fired_at: None,
        created_at: 2000,
        cancelled_at: None,
        cancel_reason: None,
    };
    let (_, dedup) = store.create_schedule(&new_domain_task, 16).unwrap();
    assert!(!dedup);
    assert_eq!(
        store
            .list_schedules(Some("t"), Some(Some("dom-a")), true)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        store
            .list_schedules(Some("t"), Some(Some("dom-b")), true)
            .unwrap()
            .len(),
        1
    );
    let _ = std::fs::remove_dir_all(&dir);
}
