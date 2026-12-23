//! Headless UI interaction tests for `nc-linux` using `iced_test::Simulator`.
//! Runs with zero display server and zero GPU (`iced_test` falls back to `tiny-skia`),
//! fitting directly into `provable prove`.

use std::sync::Arc;

use iced::{Event, Point, Settings, Size, keyboard, mouse};
use iced_test::{Simulator, selector};
use nc_client::view::{
    ConnectionState, ConnectionView, HostView, ItemKindView, ItemState, ItemView,
    QuestionOptionView, QuestionView, RequestState, RequestView, SecretPromptView,
    SharedThreadView, ShellView, TerminalInfoView, TerminalStateView, TerminalView, ThreadInfo,
    ThreadRow, ThreadState, TurnErrorKind, TurnState, TurnView, markdown,
};
use nc_linux::app::{App, Message};

fn sample_info() -> ThreadInfo {
    ThreadInfo {
        host_id: "h1".into(),
        host_name: "max-framework".into(),
        project_name: "nix3code".into(),
        project_path: "/home/ncohen/software/oss/nix-code".into(),
        add_dirs: vec![],
        account_id: "a1".into(),
        account_name: "Claude (work)".into(),
        model: "claude-opus".into(),
        model_name: "Opus".into(),
        permission_mode: "default".into(),
        branch: Some("nix3code/linux-iced".into()),
    }
}

fn sample_hosts() -> Vec<HostView> {
    vec![HostView {
        id: "h1".into(),
        name: "max-framework".into(),
        address: "100.64.0.10:7341".into(),
        connection: ConnectionView {
            state: ConnectionState::Online,
            message: None,
        },
        catalog: None,
    }]
}

fn sample_shell() -> ShellView {
    ShellView {
        projects: vec![],
        accounts: vec![],
        domains: vec![],
        threads: vec![
            ThreadRow {
                id: "t-main".into(),
                title: "Build Linux Iced client".into(),
                info: sample_info(),
                state: ThreadState::Idle,
                pending_requests: 0,
                pinned: true,
                archived: false,
                updated_at: 200,
            },
            ThreadRow {
                id: "t-second".into(),
                title: "Audit Biscuit policy".into(),
                info: sample_info(),
                state: ThreadState::Running,
                pending_requests: 0,
                pinned: false,
                archived: false,
                updated_at: 100,
            },
        ],
    }
}

fn build_large_thread(item_count: usize) -> SharedThreadView {
    let mut items = Vec::with_capacity(item_count);
    for i in 0..item_count {
        let item = match i % 4 {
            0 => ItemView {
                id: format!("item-{i:05}"),
                turn_id: "turn-1".into(),
                kind: ItemKindView::User,
                state: ItemState::Done,
                text: format!("User prompt #{i}: check virtual list performance"),
                blocks: vec![],
                tool_name: None,
                tool_summary: None,
                tool_input: None,
                result: None,
                is_error: false,
                sender_label: None,
                can_override_guardian: false,
            },
            1 => ItemView {
                id: format!("item-{i:05}"),
                turn_id: "turn-1".into(),
                kind: ItemKindView::Thinking,
                state: ItemState::Done,
                text: format!("Internal reasoning step #{i}"),
                blocks: vec![],
                tool_name: None,
                tool_summary: None,
                tool_input: None,
                result: None,
                is_error: false,
                sender_label: None,
                can_override_guardian: false,
            },
            2 => ItemView {
                id: format!("item-{i:05}"),
                turn_id: "turn-1".into(),
                kind: ItemKindView::Tool,
                state: ItemState::Done,
                text: String::new(),
                blocks: vec![],
                tool_name: Some("Edit".into()),
                tool_summary: Some(format!("crates/linux/src/file_{i}.rs")),
                tool_input: Some(format!("{{\"file\":\"file_{i}.rs\"}}")),
                result: Some(
                    "@@ -10,3 +10,4 @@\n fn run() {\n-    old();\n+    new_fast();\n+    verify();\n }"
                        .into(),
                ),
                is_error: false,
                sender_label: None,
                can_override_guardian: false,
            },
            _ => {
                let md = format!(
                    "### Reply #{i}\n\nUpdated `virtual_list.rs` with **prefix sums**.\n\n```rust\nlet x = {i};\n```"
                );
                let blocks = markdown(&md);
                ItemView {
                    id: format!("item-{i:05}"),
                    turn_id: "turn-1".into(),
                    kind: ItemKindView::Assistant,
                    state: if i + 1 == item_count {
                        ItemState::Streaming
                    } else {
                        ItemState::Done
                    },
                    text: md,
                    blocks,
                    tool_name: None,
                    tool_summary: None,
                    tool_input: None,
                    result: None,
                    is_error: false,
                    sender_label: None,
                    can_override_guardian: false,
                }
            }
        };
        items.push(Arc::new(item));
    }

    SharedThreadView {
        id: "t-main".into(),
        title: "Build Linux Iced client".into(),
        info: sample_info(),
        state: ThreadState::Idle,
        pinned: true,
        archived: false,
        turns: vec![TurnView {
            id: "turn-1".into(),
            ordinal: 1,
            state: TurnState::Completed,
            heading: None,
            note: None,
            error_kind: TurnErrorKind::None,
            started_at: 100,
            ended_at: Some(200),
            cost_usd: Some(0.02),
            changes: None,
            can_rollback: false,
            rolled_back: false,
        }],
        items,
        requests: vec![],
        queued: vec![],
    }
}

fn interact<F>(app: &mut App, size: Size, f: F)
where
    F: FnOnce(&mut Simulator<'_, Message>),
{
    let msgs: Vec<Message> = {
        let mut sim = Simulator::with_size(Settings::default(), size, app.view());
        f(&mut sim);
        sim.into_messages().collect()
    };
    for m in msgs {
        let _ = app.update(m);
    }
}

#[test]
fn ten_thousand_item_timeline_virtualizes_tail_follows_and_measured_anchors() {
    let mut thread = build_large_thread(10_000);
    let mut app = App::from_views(sample_hosts(), Some(sample_shell()), Some(thread.clone()));

    let (start, end, _, _) = app.timeline.visible_window();
    assert!(
        end - start < 40,
        "expected small visible slice, got {}",
        end - start
    );
    assert!(app.timeline.at_bottom);

    // Scroll to 35% of history and verify anchor stays pixel-locked under BOTH:
    // (a) wrapped streaming updates on the tail, AND
    // (b) measured-height feedback for items above the anchor.
    app.timeline
        .set_scroll(app.timeline.max_scroll() * 0.35, 620.0);
    assert!(!app.timeline.at_bottom);
    let anchor_before = app.timeline.anchor.clone().expect("anchor present");
    let anchor_idx: usize = anchor_before
        .item_id
        .strip_prefix("item-")
        .unwrap()
        .parse()
        .unwrap();
    let screen_y_before = app.timeline.offset_of(anchor_idx).unwrap()
        + anchor_before.offset_in_item
        - app.timeline.scroll_y;

    // Stream 10 long wrapped Markdown chunks onto the tail item.
    for tick in 0..10 {
        if let Some(last) = thread.items.last_mut() {
            let mut updated = (**last).clone();
            updated.text.push_str(&format!(
                "\n\nWrapped streaming paragraph #{tick}: this sentence intentionally wraps across multiple lines inside the timeline viewport to verify scroll stability."
            ));
            updated.blocks = markdown(&updated.text);
            *last = Arc::new(updated);
        }
        app.set_thread_view(thread.clone());
    }
    assert_eq!(app.timeline.anchor.as_ref(), Some(&anchor_before));
    let screen_y_after_stream = app.timeline.offset_of(anchor_idx).unwrap()
        + anchor_before.offset_in_item
        - app.timeline.scroll_y;
    assert!((screen_y_after_stream - screen_y_before).abs() < 0.01);

    // Feed a real measured-height growth for an item strictly ABOVE the anchor.
    let above_idx = anchor_idx.saturating_sub(2);
    let old_h = app.timeline.height_of(above_idx).unwrap();
    let _ = app.update(Message::ItemMeasured(above_idx, old_h + 145.0));
    let screen_y_after_measure = app.timeline.offset_of(anchor_idx).unwrap()
        + anchor_before.offset_in_item
        - app.timeline.scroll_y;
    assert!(
        (screen_y_after_measure - screen_y_before).abs() < 0.5,
        "anchor jumped after measured-height feedback: before={screen_y_before}, after={screen_y_after_measure}"
    );

    // Click "Jump to bottom" in the headless simulator and confirm MeasureHeight emits live heights.
    let mut saw_measure = false;
    {
        let mut sim =
            Simulator::with_size(Settings::default(), Size::new(1280.0, 800.0), app.view());
        sim.click("Jump to bottom").expect("click Jump to bottom");
        let msgs: Vec<Message> = sim.into_messages().collect();
        for m in msgs {
            if matches!(m, Message::ItemMeasured(_, h) if h > 0.0) {
                saw_measure = true;
            }
            let _ = app.update(m);
        }
    }
    assert!(saw_measure, "MeasureHeight must emit laid-out item heights");
    assert!(app.timeline.at_bottom);
    assert!((app.timeline.scroll_y - app.timeline.max_scroll()).abs() < 0.01);
}

#[test]
fn character_level_mouse_drag_selects_and_copies_across_messages_markdown_and_diffs() {
    // 4 items: User (#0), Thinking (#1), Tool diff (#2, expanded), Assistant Markdown (#3)
    let thread = build_large_thread(4);
    let mut app = App::from_views(sample_hosts(), Some(sample_shell()), Some(thread));
    let _ = app.update(Message::ToggleExpand("item-00002".into()));
    app.timeline.set_scroll(0.0, 900.0);

    // Locate the User message text and the Assistant Markdown paragraph via Simulator selectors.
    let (start_pt, end_pt) = {
        let mut sim =
            Simulator::with_size(Settings::default(), Size::new(1280.0, 960.0), app.view());
        let user_box = sim
            .find("User prompt #0: check virtual list performance")
            .expect("find User SelectableText")
            .visible_bounds()
            .expect("user visible");
        let md_box = sim
            .find("Updated virtual_list.rs with prefix sums.")
            .expect("find Markdown SelectableText")
            .visible_bounds()
            .expect("markdown visible");
        // Start mid-string on User (#0) and drag down onto mid-string of Assistant Markdown (#3).
        let p0 = Point::new(user_box.x + 55.0, user_box.center_y());
        let p1 = Point::new(md_box.x + 95.0, md_box.center_y());
        (p0, p1)
    };

    // 1. Mouse press on User text starts character-level drag.
    interact(&mut app, Size::new(1280.0, 960.0), |sim| {
        sim.point_at(start_pt);
        sim.simulate([Event::Mouse(mouse::Event::ButtonPressed(
            mouse::Button::Left,
        ))]);
    });
    assert!(app.selection.is_dragging());

    // 2. Drag cursor across Thinking + expanded Tool diff onto Assistant Markdown, then release.
    interact(&mut app, Size::new(1280.0, 960.0), |sim| {
        sim.point_at(end_pt);
        sim.simulate([
            Event::Mouse(mouse::Event::CursorMoved { position: end_pt }),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ]);
    });
    assert!(!app.selection.is_dragging());
    let (lo, hi) = app
        .selection
        .normalized_range()
        .expect("character-level selection active");
    assert_eq!(lo.item_idx, 0);
    assert!(
        lo.char_offset > 0,
        "expected partial start offset inside item #0"
    );
    assert_eq!(hi.item_idx, 3);
    assert!(
        hi.char_offset > 0,
        "expected partial end offset inside item #3"
    );

    // 3. Click "Copy Selected" and verify partial User text + Thinking + Tool diff + partial Markdown!
    interact(&mut app, Size::new(1280.0, 960.0), |sim| {
        sim.click("Copy Selected").expect("click Copy Selected");
    });
    let copied = app.last_copied.as_deref().expect("copied text recorded");
    assert!(
        !copied.starts_with("User prompt"),
        "start should be mid-string inside item #0, got: {copied}"
    );
    assert!(copied.contains("virtual list performance"));
    assert!(copied.contains("Internal reasoning step #1"));
    assert!(copied.contains("+    new_fast();"));
    assert!(copied.contains("Reply #3"));
    assert!(
        !copied.contains("let x = 3;"),
        "selection ended in Markdown paragraph before code block, got: {copied}"
    );

    // 4. Clear selection via button.
    interact(&mut app, Size::new(1280.0, 960.0), |sim| {
        sim.click("Clear").expect("click Clear");
    });
    assert!(app.selection.is_empty());
}

#[test]
fn approval_question_and_secret_request_cards_interact_cleanly() {
    let mut thread = build_large_thread(4);
    thread.requests = vec![
        RequestView {
            id: "req-perm".into(),
            item_id: None,
            tool_name: "Bash".into(),
            summary: "cargo test --workspace".into(),
            input: "{}".into(),
            questions: vec![],
            secret_prompt: None,
            state: RequestState::Pending,
        },
        RequestView {
            id: "req-ask".into(),
            item_id: None,
            tool_name: "AskUserQuestion".into(),
            summary: "Pick toolkit".into(),
            input: "{}".into(),
            questions: vec![QuestionView {
                header: "UI".into(),
                question: "Which Linux toolkit?".into(),
                multi_select: false,
                options: vec![
                    QuestionOptionView {
                        label: "Iced 0.14".into(),
                        description: "Elm MVU".into(),
                    },
                    QuestionOptionView {
                        label: "GPUI".into(),
                        description: "Zed".into(),
                    },
                ],
            }],
            secret_prompt: None,
            state: RequestState::Pending,
        },
        RequestView {
            id: "req-sec".into(),
            item_id: None,
            tool_name: "RequestSecret".into(),
            summary: "API token".into(),
            input: "{}".into(),
            questions: vec![],
            secret_prompt: Some(SecretPromptView {
                name: "DEPLOY_KEY".into(),
                prompt: "Paste deployment key".into(),
            }),
            state: RequestState::Pending,
        },
    ];
    let mut app = App::from_views(sample_hosts(), Some(sample_shell()), Some(thread));

    interact(&mut app, Size::new(1280.0, 900.0), |sim| {
        sim.click("Allow").expect("click Allow");
    });
    assert_eq!(
        app.thread.as_ref().unwrap().requests[0].state,
        RequestState::Allowed
    );

    interact(&mut app, Size::new(1280.0, 900.0), |sim| {
        sim.click("Iced 0.14").expect("pick Iced option");
    });
    interact(&mut app, Size::new(1280.0, 900.0), |sim| {
        sim.click("Submit Answers").expect("submit answers");
    });
    assert_eq!(
        app.thread.as_ref().unwrap().requests[1].state,
        RequestState::Allowed
    );

    let _ = app.update(Message::SecretDraftChanged(
        "req-sec".into(),
        "super-secret".into(),
    ));
    interact(&mut app, Size::new(1280.0, 900.0), |sim| {
        sim.click("Submit Secret").expect("submit secret");
    });
    assert_eq!(
        app.thread.as_ref().unwrap().requests[2].state,
        RequestState::Allowed
    );
    assert!(app.secret_drafts.is_empty());
}

#[test]
fn multiline_composer_slash_commands_and_terminal_drawer_work() {
    let thread = build_large_thread(4);
    let mut app = App::from_views(sample_hosts(), Some(sample_shell()), Some(thread));

    interact(&mut app, Size::new(1280.0, 800.0), |sim| {
        sim.click(selector::id("composer")).expect("focus composer");
        sim.typewrite("line one");
        sim.tap_key(keyboard::Key::Named(keyboard::key::Named::Enter));
    });
    assert_eq!(app.submitted_messages, vec!["line one"]);

    let _ = app.update(Message::ApplySlashCommand("/plan".into()));
    let _ = app.update(Message::SubmitComposer);
    assert_eq!(app.thread.as_ref().unwrap().info.permission_mode, "plan");

    let _ = app.update(Message::ApplySlashCommand("/terminal".into()));
    let _ = app.update(Message::SubmitComposer);
    assert!(app.terminal_drawer_open);

    app.active_terminal = Some(TerminalView {
        info: TerminalInfoView {
            id: "term-1".into(),
            host_id: "h1".into(),
            thread_id: Some("t-main".into()),
            cwd: "/home/ncohen/software/oss/nix-code".into(),
            shell: "/bin/zsh".into(),
            cols: 100,
            rows: 28,
            state: TerminalStateView::Running,
            exit_code: None,
            exit_signal: None,
            status_label: "Running".into(),
        },
        text: "ncohen@max-framework $ cargo test\nok".into(),
        raw_b64: String::new(),
    });
    let mut sim_term =
        Simulator::with_size(Settings::default(), Size::new(1280.0, 800.0), app.view());
    assert!(sim_term.find("Ctrl-C").is_ok());
    assert!(sim_term.find("Close Drawer").is_ok());
}

#[test]
fn guardian_override_button_and_composer_attachments_work() {
    let mut thread = build_large_thread(2);
    thread.items.push(Arc::new(ItemView {
        id: "item-guardian-1".into(),
        turn_id: "turn-1".into(),
        kind: ItemKindView::Tool,
        state: ItemState::Done,
        text: String::new(),
        blocks: vec![],
        tool_name: Some("AutoReview".into()),
        tool_summary: Some("denied (risk: high)".into()),
        tool_input: Some("{\"status\":\"denied\"}".into()),
        result: Some("Risky push denied".into()),
        is_error: true,
        sender_label: None,
        can_override_guardian: true,
    }));
    let mut app = App::from_views(sample_hosts(), Some(sample_shell()), Some(thread));

    // Click "Override & Allow" on the denied AutoReview card.
    interact(&mut app, Size::new(1280.0, 900.0), |sim| {
        sim.click("Override & Allow")
            .expect("click Override & Allow");
    });
    assert_eq!(app.overridden_guardian_items, vec!["item-guardian-1"]);
    let overridden = app
        .thread
        .as_ref()
        .unwrap()
        .items
        .iter()
        .find(|i| i.id == "item-guardian-1")
        .unwrap();
    assert!(!overridden.is_error);
    assert!(!overridden.can_override_guardian);

    // Attach a real temp file via composer attachment bar, then submit.
    let tmp = std::env::temp_dir().join(format!("nc-att-{}.txt", std::process::id()));
    std::fs::write(&tmp, b"hello attachment").unwrap();
    let _ = app.update(Message::AttachmentPathChanged(
        tmp.to_string_lossy().into_owned(),
    ));
    interact(&mut app, Size::new(1280.0, 900.0), |sim| {
        sim.click("Attach").expect("click Attach");
    });
    assert_eq!(app.pending_attachments.len(), 1);
    let _ = app.update(Message::SubmitComposer);
    assert!(app.pending_attachments.is_empty());
    assert!(
        app.submitted_messages
            .last()
            .unwrap()
            .contains("[attachments:")
    );
    let _ = std::fs::remove_file(&tmp);
}

#[test]
fn evidence_panel_renders_overview_hold_banner_five_states_and_judgement() {
    use nc_client::view::{
        ChangeDetailView, ChannelEvidenceView, DeploymentView, EvidenceDetailView, EvidenceLevel,
        EvidenceOverviewView, EvidenceState, RepoOverviewView, RequirementView, StagePartView,
        StageView,
    };

    let mut app = App::from_views(sample_hosts(), Some(sample_shell()), None);
    let _ = app.update(Message::ToggleEvidencePanel);
    assert!(app.evidence_open);

    // Populate offline overview with a machine hold and one repo.
    app.evidence_overview = Some(EvidenceOverviewView {
        host_id: "h1".into(),
        host_name: "max-framework".into(),
        schema: "provable.status.v4".into(),
        at: "2026-12-23T01:02:00Z".into(),
        level: EvidenceLevel::Attention,
        reasons: vec![],
        held: vec!["macmon".into()],
        waiting: vec![],
        deploying: vec![DeploymentView {
            name: "nix3code-server".into(),
            repository: Some("/repos/nix-code".into()),
            target: "main".into(),
            commit: "c84ac2efa1de".into(),
            short_commit: "c84ac2efa1de".into(),
            in_place: true,
            wanted: None,
            waiting_why: None,
            waiting_since: None,
        }],
        repositories: vec![RepoOverviewView {
            folder: "/repos/nix-code".into(),
            name: "nix-code".into(),
            level: EvidenceLevel::Ok,
            updated_at: "2026-12-23T01:02:00Z".into(),
            checks_ok: 48,
            checks_attention: 0,
            checks_failing: 0,
            running_count: 0,
            default_target: "main".into(),
            targets: vec![],
            takes: vec![],
        }],
    });

    // Populate on-demand Change panel with all 5 distinct states + verbatim `said` prose.
    app.evidence_change = Some(ChangeDetailView {
        host_id: "h1".into(),
        schema: "provable.change.v2".into(),
        folder: "/repos/nix-code".into(),
        target: "main".into(),
        commit: "c84ac2efa1de".into(),
        short_commit: "c84ac2efa1de".into(),
        subject: "Evidence panels".into(),
        stands: EvidenceState::Waiting,
        stands_label: "waiting".into(),
        stages: vec![StageView {
            stage: "prove".into(),
            state: EvidenceState::Waiting,
            state_label: "waiting".into(),
            said: "waiting on remote pass".into(),
            parts: vec![
                StagePartView {
                    who: "mac".into(),
                    state: EvidenceState::Done,
                    state_label: "done".into(),
                    at: Some("2026-12-23T01:01:00Z".into()),
                    said: "48 passed".into(),
                },
                StagePartView {
                    who: "linux".into(),
                    state: EvidenceState::Waiting,
                    state_label: "waiting".into(),
                    at: None,
                    said: "building".into(),
                },
                StagePartView {
                    who: "bench".into(),
                    state: EvidenceState::Held,
                    state_label: "held".into(),
                    at: None,
                    said: "macmon active".into(),
                },
                StagePartView {
                    who: "mirror".into(),
                    state: EvidenceState::NotSeen,
                    state_label: "not seen".into(),
                    at: None,
                    said: "asked and has no record".into(),
                },
                StagePartView {
                    who: "offline".into(),
                    state: EvidenceState::Unread,
                    state_label: "unread".into(),
                    at: None,
                    said: "could not ask".into(),
                },
            ],
        }],
    });

    // Populate Judgement & Evidence Chain view.
    app.evidence_detail = Some(EvidenceDetailView {
        host_id: "h1".into(),
        schema: "provable.evidence.v1".into(),
        folder: "/repos/nix-code".into(),
        target: "main".into(),
        commit: "c84ac2efa1de".into(),
        short_commit: "c84ac2efa1de".into(),
        complete: true,
        admitted: true,
        admission: Some("record.json".into()),
        admission_commit: Some("2ced26ed3683".into()),
        require_confined: true,
        gaps: vec![],
        channel: Some(ChannelEvidenceView {
            at: Some("2026-12-23T01:02:41Z".into()),
            names: Some("c84ac2efa1de".into()),
            signed: true,
            signed_by: vec!["ed25519 AAA".into(), "mldsa65 BBB".into()],
        }),
        requirements: vec![
            RequirementView {
                name: "x86_64-linux:cargo-test".into(),
                met: true,
                said: "signed pass from max-framework".into(),
                confined: Some("provable".into()),
                signed_by: Some("mldsa65 g0WV…".into()),
                run: Some("run-1".into()),
                newest_failed: Some(false),
            },
            RequirementView {
                name: "aarch64-darwin:inherited".into(),
                met: true,
                said: "inherited sandbox".into(),
                confined: Some("inherited".into()),
                signed_by: None,
                run: None,
                newest_failed: None,
            },
            RequirementView {
                name: "aarch64-darwin:host-check".into(),
                met: true,
                said: "unconfined check".into(),
                confined: Some("none".into()),
                signed_by: None,
                run: None,
                newest_failed: None,
            },
        ],
    });

    // Verify all 5 states have distinct colors (especially not_seen vs unread).
    assert_ne!(
        nc_linux::evidence::state_color(EvidenceState::NotSeen),
        nc_linux::evidence::state_color(EvidenceState::Unread)
    );

    let mut sim = Simulator::with_size(Settings::default(), Size::new(1280.0, 960.0), app.view());
    assert!(sim.find("Provable Evidence").is_ok());
    assert!(sim.find("nix3code-server").is_ok());
    assert!(sim.find("asked and has no record").is_ok());
    assert!(sim.find("could not ask").is_ok());
    assert!(sim.find("Judgement & Evidence Chain").is_ok());
    assert!(sim.find("confined: provable").is_ok());
    assert!(sim.find("confined: inherited").is_ok());
    assert!(sim.find("confined: none").is_ok());
    drop(sim);

    // Switching hosts bumps request sequence numbers so a delayed detail response for the
    // previous host is ignored instead of overwriting the newly selected host's panel.
    let stale_seq = app.evidence_detail_seq;
    let _ = app.update(Message::SelectEvidenceHost("h2".into()));
    assert!(app.evidence_detail.is_none());
    let _ = app.update(Message::EvidenceDetailLoaded {
        seq: stale_seq,
        host_id: "h1".into(),
        result: Ok(EvidenceDetailView {
            host_id: "h1".into(),
            schema: "provable.evidence.v1".into(),
            folder: "/repos/stale".into(),
            target: "main".into(),
            commit: "deadbeef".into(),
            short_commit: "deadbeef".into(),
            complete: false,
            admitted: false,
            admission: None,
            admission_commit: None,
            require_confined: false,
            gaps: vec!["stale".into()],
            channel: None,
            requirements: vec![],
        }),
    });
    assert!(app.evidence_detail.is_none());
}
