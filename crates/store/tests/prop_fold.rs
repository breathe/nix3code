//! Property-based parity tests: for any valid sequence of domain events grouped into
//! arbitrary batches, SQLite projections and `nc_protocol`'s client fold must agree at every
//! snapshot cut point, and re-applying already-seen or unrelated events must be a no-op.

use std::collections::{HashMap, HashSet};

use nc_protocol::{
    Change, Checkpoint, DomainAuthority, Event, FileChange, ItemKind, Outcome, RequestStatus,
    Resolution, ThreadStatus, ToolCall, Worktree,
};
use nc_store::Store;
use proptest::prelude::*;
use serde_json::json;

/// High-level state-machine actions that expand into valid `Event` sequences.
#[derive(Debug, Clone)]
enum Action {
    AccountCheck {
        account_idx: usize,
        signed_in: bool,
        email: Option<String>,
    },
    SetDomain {
        domain_idx: usize,
        roots: Vec<String>,
        has_auth: bool,
    },
    AssignAccount {
        account_idx: usize,
        domain_idx: Option<usize>,
    },
    CreateThread {
        worktree: bool,
        model_idx: usize,
    },
    BindSession {
        thread_idx: usize,
        sid_num: u16,
    },
    QueueMessage {
        thread_idx: usize,
        text: String,
    },
    EditQueued {
        thread_idx: usize,
        msg_idx: usize,
        text: String,
    },
    ReorderQueued {
        thread_idx: usize,
        msg_idx: usize,
        target: u32,
    },
    UnqueueOldest {
        thread_idx: usize,
    },
    SetMode {
        thread_idx: usize,
        mode: u8,
    },
    StartTurn {
        thread_idx: usize,
        continues_prev: bool,
        origin: Option<String>,
    },
    StartItem {
        thread_idx: usize,
        kind: u8,
        text: String,
    },
    AppendText {
        thread_idx: usize,
        text: String,
    },
    FinishItem {
        thread_idx: usize,
        final_text: Option<String>,
        aborted: bool,
    },
    RecordToolResult {
        thread_idx: usize,
        is_error: bool,
        output: String,
    },
    OpenRequest {
        thread_idx: usize,
        tool_name: String,
    },
    ResolveRequest {
        thread_idx: usize,
        resolution: u8,
    },
    EndTurn {
        thread_idx: usize,
        outcome: u8,
        cost_cents: Option<u16>,
    },
    CheckpointLastTurn {
        thread_idx: usize,
        files_count: u8,
    },
    RenameThread {
        thread_idx: usize,
        title: String,
    },
    PinThread {
        thread_idx: usize,
        pinned: bool,
    },
    ArchiveThread {
        thread_idx: usize,
        archived: bool,
    },
    RollbackTurn {
        thread_idx: usize,
        to_before: bool,
    },
    DeleteThread {
        thread_idx: usize,
    },
    /// Force a batch boundary so Store::append is called with varying transaction sizes.
    FlushBatch,
}

fn short_text() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9 _\\-]{0,20}"
}

fn action_strategy() -> impl Strategy<Value = Action> {
    prop_oneof![
        (
            0usize..2,
            any::<bool>(),
            prop::option::of("[a-z]{3}@x\\.io")
        )
            .prop_map(|(account_idx, signed_in, email)| Action::AccountCheck {
                account_idx,
                signed_in,
                email,
            }),
        (
            0usize..2,
            prop::collection::vec("/(oss|work)/[a-z]{2,4}", 0..3),
            any::<bool>()
        )
            .prop_map(|(domain_idx, roots, has_auth)| Action::SetDomain {
                domain_idx,
                roots,
                has_auth,
            }),
        (0usize..2, prop::option::of(0usize..2)).prop_map(|(account_idx, domain_idx)| {
            Action::AssignAccount {
                account_idx,
                domain_idx,
            }
        }),
        (any::<bool>(), 0usize..3).prop_map(|(worktree, model_idx)| Action::CreateThread {
            worktree,
            model_idx,
        }),
        (0usize..4, any::<u16>()).prop_map(|(thread_idx, sid_num)| Action::BindSession {
            thread_idx,
            sid_num,
        }),
        (0usize..4, short_text())
            .prop_map(|(thread_idx, text)| Action::QueueMessage { thread_idx, text }),
        (0usize..4, 0usize..4, short_text()).prop_map(|(thread_idx, msg_idx, text)| {
            Action::EditQueued {
                thread_idx,
                msg_idx,
                text,
            }
        }),
        (0usize..4, 0usize..4, 0u32..5).prop_map(|(thread_idx, msg_idx, target)| {
            Action::ReorderQueued {
                thread_idx,
                msg_idx,
                target,
            }
        }),
        (0usize..4).prop_map(|thread_idx| Action::UnqueueOldest { thread_idx }),
        (0usize..4, 0u8..3).prop_map(|(thread_idx, mode)| Action::SetMode { thread_idx, mode }),
        (0usize..4, any::<bool>(), prop::option::of(short_text())).prop_map(
            |(thread_idx, continues_prev, origin)| Action::StartTurn {
                thread_idx,
                continues_prev,
                origin,
            }
        ),
        (0usize..4, 0u8..4, short_text()).prop_map(|(thread_idx, kind, text)| Action::StartItem {
            thread_idx,
            kind,
            text,
        }),
        (0usize..4, short_text())
            .prop_map(|(thread_idx, text)| Action::AppendText { thread_idx, text }),
        (0usize..4, prop::option::of(short_text()), any::<bool>()).prop_map(
            |(thread_idx, final_text, aborted)| Action::FinishItem {
                thread_idx,
                final_text,
                aborted,
            }
        ),
        (0usize..4, any::<bool>(), short_text()).prop_map(|(thread_idx, is_error, output)| {
            Action::RecordToolResult {
                thread_idx,
                is_error,
                output,
            }
        }),
        (0usize..4, prop_oneof!["Bash", "Edit", "Read"]).prop_map(|(thread_idx, tool_name)| {
            Action::OpenRequest {
                thread_idx,
                tool_name,
            }
        }),
        (0usize..4, 0u8..3).prop_map(|(thread_idx, resolution)| Action::ResolveRequest {
            thread_idx,
            resolution,
        }),
        (0usize..4, 0u8..3, prop::option::of(0u16..500)).prop_map(
            |(thread_idx, outcome, cost_cents)| Action::EndTurn {
                thread_idx,
                outcome,
                cost_cents,
            }
        ),
        (0usize..4, 0u8..4).prop_map(|(thread_idx, files_count)| Action::CheckpointLastTurn {
            thread_idx,
            files_count,
        }),
        (0usize..4, "[a-zA-Z0-9 ]{1,16}")
            .prop_map(|(thread_idx, title)| Action::RenameThread { thread_idx, title }),
        (0usize..4, any::<bool>())
            .prop_map(|(thread_idx, pinned)| Action::PinThread { thread_idx, pinned }),
        (0usize..4, any::<bool>()).prop_map(|(thread_idx, archived)| Action::ArchiveThread {
            thread_idx,
            archived,
        }),
        (0usize..4, any::<bool>()).prop_map(|(thread_idx, to_before)| Action::RollbackTurn {
            thread_idx,
            to_before,
        }),
        (0usize..4).prop_map(|thread_idx| Action::DeleteThread { thread_idx }),
        Just(Action::FlushBatch),
    ]
}

#[derive(Default)]
struct ThreadModel {
    id: String,
    deleted: bool,
    active_turn: Option<String>,
    turns: Vec<String>,
    streaming_items: Vec<(String, ItemKind)>,
    tool_items: Vec<String>,
    pending_requests: Vec<String>,
    queued: Vec<String>,
    checkpointed_turns: HashSet<String>,
}

/// Compile abstract actions into valid event batches respecting SQLite store invariants.
fn build_batches(actions: &[Action]) -> (Vec<Vec<Event>>, Vec<String>) {
    let mut batches: Vec<Vec<Event>> = Vec::new();
    let mut cur: Vec<Event> = vec![
        Event::ProjectAdded {
            project_id: "p0".into(),
            path: "/oss/repo".into(),
            name: "repo".into(),
        },
        Event::AccountAdded {
            account_id: "a0".into(),
            provider: "claude".into(),
            label: "work".into(),
            config_dir: "/tmp/a0".into(),
        },
        Event::AccountAdded {
            account_id: "a1".into(),
            provider: "antigravity".into(),
            label: "personal".into(),
            config_dir: "/tmp/a1".into(),
        },
    ];
    batches.push(std::mem::take(&mut cur));

    let mut domains_created: HashSet<String> = HashSet::new();
    let mut threads: Vec<ThreadModel> = Vec::new();
    let mut next_id = 1u32;
    let mut gen_id = |prefix: &str| {
        let id = format!("{prefix}{next_id}");
        next_id += 1;
        id
    };

    let models = ["haiku", "sonnet", "gemini-4-neon"];

    for act in actions {
        match act {
            Action::FlushBatch => {
                if !cur.is_empty() {
                    batches.push(std::mem::take(&mut cur));
                }
            }
            Action::AccountCheck {
                account_idx,
                signed_in,
                email,
            } => {
                cur.push(Event::AccountChecked {
                    account_id: format!("a{account_idx}"),
                    signed_in: *signed_in,
                    email: email.clone(),
                });
            }
            Action::SetDomain {
                domain_idx,
                roots,
                has_auth,
            } => {
                let id = format!("d{domain_idx}");
                domains_created.insert(id.clone());
                cur.push(Event::DomainSet {
                    domain_id: id,
                    name: format!("dom{domain_idx}"),
                    roots: roots.clone(),
                    authorities: if *has_auth {
                        vec![DomainAuthority {
                            name: format!("gh-{domain_idx}"),
                            family: "github".into(),
                        }]
                    } else {
                        vec![]
                    },
                });
            }
            Action::AssignAccount {
                account_idx,
                domain_idx,
            } => {
                let dom = domain_idx
                    .map(|i| format!("d{i}"))
                    .filter(|id| domains_created.contains(id));
                cur.push(Event::AccountAssigned {
                    account_id: format!("a{account_idx}"),
                    domain_id: dom,
                });
            }
            Action::CreateThread {
                worktree,
                model_idx,
            } => {
                if threads.len() >= 4 {
                    continue;
                }
                let tid = gen_id("th");
                let acct = if threads.len().is_multiple_of(2) {
                    "a0"
                } else {
                    "a1"
                };
                let parent_thread_id = threads
                    .iter()
                    .find(|t| !t.deleted)
                    .filter(|_| threads.len() % 2 == 1)
                    .map(|t| t.id.clone());
                cur.push(Event::ThreadCreated {
                    thread_id: tid.clone(),
                    project_id: "p0".into(),
                    account_id: acct.into(),
                    title: format!("Thread {tid}"),
                    model: models[*model_idx % models.len()].into(),
                    permission_mode: None,
                    provider_session_id: format!("init-{tid}"),
                    add_dirs: vec![],
                    worktree: worktree.then(|| Worktree {
                        path: format!("/tmp/wt/{tid}"),
                        branch: format!("nix3code/{tid}"),
                        base: "deadbeef".into(),
                    }),
                    parent_thread_id,
                });
                threads.push(ThreadModel {
                    id: tid,
                    ..Default::default()
                });
            }
            Action::BindSession {
                thread_idx,
                sid_num,
            } => {
                if let Some(t) = threads.get(*thread_idx)
                    && !t.deleted
                {
                    cur.push(Event::SessionBound {
                        thread_id: t.id.clone(),
                        provider_session_id: format!("bound-{sid_num}"),
                    });
                }
            }
            Action::QueueMessage { thread_idx, text } => {
                if let Some(t) = threads.get_mut(*thread_idx)
                    && !t.deleted
                {
                    let mid = gen_id("m");
                    t.queued.push(mid.clone());
                    let sender = if t.queued.len() % 2 == 0 {
                        Some(nc_protocol::Sender::Agent {
                            thread_id: "coord".into(),
                            title: "Coordinator".into(),
                        })
                    } else {
                        Some(nc_protocol::Sender::User)
                    };
                    cur.push(Event::MessageQueued {
                        review: false,
                        thread_id: t.id.clone(),
                        message_id: mid,
                        text: text.clone(),
                        sender,
                    });
                }
            }
            Action::EditQueued {
                thread_idx,
                msg_idx,
                text,
            } => {
                if let Some(t) = threads.get_mut(*thread_idx)
                    && !t.deleted
                    && !t.queued.is_empty()
                {
                    let mid = t.queued[*msg_idx % t.queued.len()].clone();
                    cur.push(Event::MessageEdited {
                        thread_id: t.id.clone(),
                        message_id: mid,
                        text: text.clone(),
                    });
                }
            }
            Action::ReorderQueued {
                thread_idx,
                msg_idx,
                target,
            } => {
                if let Some(t) = threads.get_mut(*thread_idx)
                    && !t.deleted
                    && !t.queued.is_empty()
                {
                    let pos = *msg_idx % t.queued.len();
                    let mid = t.queued.remove(pos);
                    let dst = (*target as usize).min(t.queued.len());
                    t.queued.insert(dst, mid.clone());
                    cur.push(Event::MessageReordered {
                        thread_id: t.id.clone(),
                        message_id: mid,
                        index: *target,
                    });
                }
            }
            Action::UnqueueOldest { thread_idx } => {
                if let Some(t) = threads.get_mut(*thread_idx)
                    && !t.deleted
                    && !t.queued.is_empty()
                {
                    let mid = t.queued.remove(0);
                    cur.push(Event::MessageUnqueued {
                        started_turn: None,
                        thread_id: t.id.clone(),
                        message_id: mid,
                    });
                }
            }
            Action::SetMode { thread_idx, mode } => {
                if let Some(t) = threads.get(*thread_idx)
                    && !t.deleted
                {
                    let m = match mode % 3 {
                        0 => "default",
                        1 => "acceptEdits",
                        _ => "plan",
                    };
                    cur.push(Event::ThreadModeSet {
                        thread_id: t.id.clone(),
                        permission_mode: m.into(),
                    });
                }
            }
            Action::StartTurn {
                thread_idx,
                continues_prev,
                origin,
            } => {
                if let Some(t) = threads.get_mut(*thread_idx)
                    && !t.deleted
                    && t.active_turn.is_none()
                {
                    let uid = gen_id("u");
                    let continues = continues_prev.then(|| t.turns.last().cloned()).flatten();
                    t.active_turn = Some(uid.clone());
                    t.turns.push(uid.clone());
                    let sender = if t.turns.len() % 2 == 0 {
                        Some(nc_protocol::Sender::Agent {
                            thread_id: "coord".into(),
                            title: "Coordinator".into(),
                        })
                    } else {
                        None
                    };
                    cur.push(Event::TurnStarted {
                        thread_id: t.id.clone(),
                        turn_id: uid,
                        continues,
                        origin: origin.clone(),
                        sender,
                    });
                }
            }
            Action::StartItem {
                thread_idx,
                kind,
                text,
            } => {
                if let Some(t) = threads.get_mut(*thread_idx)
                    && !t.deleted
                    && let Some(uid) = t.active_turn.clone()
                {
                    let iid = gen_id("i");
                    let (ik, tool) = match kind % 4 {
                        0 => (ItemKind::UserText, None),
                        1 => (ItemKind::AssistantText, None),
                        2 => (ItemKind::Thinking, None),
                        _ => (
                            ItemKind::ToolCall,
                            Some(ToolCall {
                                tool_use_id: format!("tu-{iid}"),
                                name: "Bash".into(),
                                input: json!({ "command": "echo hi" }),
                            }),
                        ),
                    };
                    if ik == ItemKind::ToolCall {
                        t.tool_items.push(iid.clone());
                    }
                    t.streaming_items.push((iid.clone(), ik));
                    let sender = (ik == ItemKind::UserText).then(|| nc_protocol::Sender::Agent {
                        thread_id: "coord".into(),
                        title: "Coordinator".into(),
                    });
                    cur.push(Event::ItemStarted {
                        thread_id: t.id.clone(),
                        turn_id: uid,
                        item_id: iid,
                        kind: ik,
                        text: text.clone(),
                        tool,
                        sender,
                    });
                }
            }
            Action::AppendText { thread_idx, text } => {
                if let Some(t) = threads.get(*thread_idx)
                    && !t.deleted
                    && let Some((iid, _)) = t.streaming_items.last()
                {
                    cur.push(Event::ItemTextAppended {
                        thread_id: t.id.clone(),
                        item_id: iid.clone(),
                        text: text.clone(),
                    });
                }
            }
            Action::FinishItem {
                thread_idx,
                final_text,
                aborted,
            } => {
                if let Some(t) = threads.get_mut(*thread_idx)
                    && !t.deleted
                    && let Some((iid, ik)) = t.streaming_items.pop()
                {
                    cur.push(Event::ItemFinished {
                        thread_id: t.id.clone(),
                        item_id: iid,
                        text: final_text.clone(),
                        tool_input: (ik == ItemKind::ToolCall).then(|| json!({ "command": "ls" })),
                        aborted: *aborted,
                    });
                }
            }
            Action::RecordToolResult {
                thread_idx,
                is_error,
                output,
            } => {
                if let Some(t) = threads.get(*thread_idx)
                    && !t.deleted
                    && let Some(iid) = t.tool_items.last()
                {
                    cur.push(Event::ToolResultRecorded {
                        thread_id: t.id.clone(),
                        item_id: iid.clone(),
                        content: json!(output),
                        is_error: *is_error,
                    });
                }
            }
            Action::OpenRequest {
                thread_idx,
                tool_name,
            } => {
                if let Some(t) = threads.get_mut(*thread_idx)
                    && !t.deleted
                    && let Some(uid) = t.active_turn.clone()
                {
                    let rid = gen_id("r");
                    t.pending_requests.push(rid.clone());
                    cur.push(Event::RequestOpened {
                        thread_id: t.id.clone(),
                        turn_id: uid,
                        request_id: rid,
                        item_id: t.tool_items.last().cloned(),
                        tool_name: tool_name.clone(),
                        input: json!({ "cmd": "true" }),
                        description: Some("run command".into()),
                    });
                }
            }
            Action::ResolveRequest {
                thread_idx,
                resolution,
            } => {
                if let Some(t) = threads.get_mut(*thread_idx)
                    && !t.deleted
                    && !t.pending_requests.is_empty()
                {
                    let rid = t.pending_requests.remove(0);
                    let res = match resolution % 3 {
                        0 => Resolution::Allowed,
                        1 => Resolution::Denied,
                        _ => Resolution::Expired,
                    };
                    cur.push(Event::RequestResolved {
                        thread_id: t.id.clone(),
                        request_id: rid,
                        resolution: res,
                    });
                }
            }
            Action::EndTurn {
                thread_idx,
                outcome,
                cost_cents,
            } => {
                if let Some(t) = threads.get_mut(*thread_idx)
                    && !t.deleted
                    && let Some(uid) = t.active_turn.take()
                {
                    t.streaming_items.clear();
                    t.pending_requests.clear();
                    let out = match outcome % 3 {
                        0 => Outcome::Completed,
                        1 => Outcome::Interrupted,
                        _ => Outcome::Failed,
                    };
                    cur.push(Event::TurnEnded {
                        thread_id: t.id.clone(),
                        turn_id: uid,
                        outcome: out,
                        cause: (out == Outcome::Interrupted).then(|| "server_restart".into()),
                        error: (out == Outcome::Failed).then(|| "boom".into()),
                        cost_usd: cost_cents.map(|c| f64::from(c) / 100.0),
                    });
                }
            }
            Action::CheckpointLastTurn {
                thread_idx,
                files_count,
            } => {
                if let Some(t) = threads.get_mut(*thread_idx)
                    && !t.deleted
                    && let Some(uid) = t.turns.last().cloned()
                    && t.active_turn.as_deref() != Some(uid.as_str())
                    && t.checkpointed_turns.insert(uid.clone())
                {
                    let files = (0..*files_count)
                        .map(|n| FileChange {
                            path: format!("f{n}.rs"),
                            old_path: None,
                            change: if n.is_multiple_of(2) {
                                Change::Modified
                            } else {
                                Change::Added
                            },
                            added: Some(u32::from(n) + 1),
                            removed: Some(u32::from(n)),
                        })
                        .collect();
                    cur.push(Event::TurnCheckpointed {
                        thread_id: t.id.clone(),
                        turn_id: uid,
                        checkpoint: Checkpoint {
                            before: Some("aaa".into()),
                            after: "bbb".into(),
                            files,
                        },
                    });
                }
            }
            Action::RenameThread { thread_idx, title } => {
                if let Some(t) = threads.get(*thread_idx)
                    && !t.deleted
                {
                    cur.push(Event::ThreadRenamed {
                        thread_id: t.id.clone(),
                        title: title.clone(),
                    });
                }
            }
            Action::PinThread { thread_idx, pinned } => {
                if let Some(t) = threads.get(*thread_idx)
                    && !t.deleted
                {
                    cur.push(Event::ThreadPinned {
                        thread_id: t.id.clone(),
                        pinned: *pinned,
                    });
                }
            }
            Action::ArchiveThread {
                thread_idx,
                archived,
            } => {
                if let Some(t) = threads.get(*thread_idx)
                    && !t.deleted
                {
                    cur.push(Event::ThreadArchived {
                        thread_id: t.id.clone(),
                        archived: *archived,
                    });
                }
            }
            Action::RollbackTurn {
                thread_idx,
                to_before,
            } => {
                if let Some(t) = threads.get(*thread_idx)
                    && !t.deleted
                    && t.active_turn.is_none()
                    && let Some(uid) = t.turns.last().cloned()
                {
                    cur.push(Event::TurnRolledBack {
                        thread_id: t.id.clone(),
                        target_turn_id: uid,
                        commit: "aaa".into(),
                        to_before: *to_before,
                    });
                }
            }
            Action::DeleteThread { thread_idx } => {
                if let Some(t) = threads.get_mut(*thread_idx)
                    && !t.deleted
                    && t.active_turn.is_none()
                {
                    t.deleted = true;
                    cur.push(Event::ThreadDeleted {
                        thread_id: t.id.clone(),
                    });
                }
            }
        }
    }
    if !cur.is_empty() {
        batches.push(cur);
    }
    let live_thread_ids = threads
        .into_iter()
        .filter(|t| !t.deleted)
        .map(|t| t.id)
        .collect();
    (batches, live_thread_ids)
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn sqlite_and_client_fold_agree_from_every_snapshot(
        actions in prop::collection::vec(action_strategy(), 1..80)
    ) {
        let (batches, thread_ids) = build_batches(&actions);
        let mut store = Store::open_in_memory().unwrap();

        let mut shell_snaps = vec![store.shell().unwrap()];
        let mut thread_snaps: HashMap<String, Vec<_>> = HashMap::new();

        for (k, batch) in batches.iter().enumerate() {
            let ts = 1_700_000_000_000i64 + (k as i64) * 100;
            store.append(ts, batch).unwrap();
            shell_snaps.push(store.shell().unwrap());
            for tid in &thread_ids {
                if let Some(d) = store.thread(tid).unwrap() {
                    thread_snaps.entry(tid.clone()).or_default().push(d);
                }
            }
        }

        let final_shell = store.shell().unwrap();
        let all_events = store.events_after(0, None, 100_000).unwrap();

        // Strictly increasing sequence numbers.
        for w in all_events.windows(2) {
            prop_assert!(w[0].seq < w[1].seq);
        }

        // Every shell snapshot + remaining events == final SQLite shell.
        for mut snap in shell_snaps {
            for ev in store.events_after(snap.seq, None, 100_000).unwrap() {
                snap.apply(&ev);
            }
            prop_assert_eq!(&snap, &final_shell);

            // Re-applying already-folded events is strictly idempotent.
            for ev in &all_events {
                snap.apply(ev);
            }
            prop_assert_eq!(&snap, &final_shell);
        }

        // Every thread snapshot + remaining events == final SQLite thread, and invariants hold.
        for tid in &thread_ids {
            let final_detail = store.thread(tid).unwrap().unwrap();
            let pending = final_detail
                .requests
                .iter()
                .filter(|r| r.status == RequestStatus::Pending)
                .count() as u32;
            prop_assert_eq!(final_detail.thread.pending_requests, pending);
            match final_detail.thread.status {
                ThreadStatus::Idle => prop_assert!(final_detail.thread.active_turn_id.is_none()),
                ThreadStatus::Waiting => prop_assert!(pending > 0),
                ThreadStatus::Running => {
                    prop_assert!(final_detail.thread.active_turn_id.is_some());
                    prop_assert_eq!(pending, 0);
                }
            }

            for mut snap in thread_snaps.remove(tid).unwrap_or_default() {
                for ev in store
                    .events_after(snap.thread.last_seq, None, 100_000)
                    .unwrap()
                {
                    snap.apply(&ev);
                }
                prop_assert_eq!(&snap, &final_detail);

                // Re-applying every event (including other threads' events) is a no-op.
                for ev in &all_events {
                    snap.apply(ev);
                }
                prop_assert_eq!(&snap, &final_detail);
            }
        }
    }
}
