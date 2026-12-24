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
                reviews: vec![],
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
                reviews: vec![],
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
        admissions: vec!["main · abc1234 · running".into()],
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
        EvidenceBadge, EvidenceEntry, EvidenceFact, EvidenceLevel, EvidenceOverviewPanel,
        EvidenceRepoAction, EvidenceSectionPanel, EvidenceState, EvidenceTone,
    };

    let mut app = App::from_views(sample_hosts(), Some(sample_shell()), None);
    let _ = app.update(Message::ToggleEvidencePanel);
    assert!(app.evidence_open);

    app.evidence_overview = Some(EvidenceOverviewPanel {
        host_id: "h1".into(),
        host_name: "max-framework".into(),
        schema: "provable.status.v4".into(),
        at: "2026-12-23T01:02:00Z".into(),
        level: EvidenceLevel::Attention,
        held: vec!["macmon".into()],
        waiting: vec![],
        reasons: vec![],
        deployments: vec![EvidenceEntry {
            title: "nix3code-server".into(),
            subtitle: Some("main @ c84ac2efa1de".into()),
            said: None,
            at: None,
            state: None,
            state_label: None,
            badges: vec![EvidenceBadge {
                label: "in place".into(),
                tone: EvidenceTone::Good,
            }],
            facts: vec![],
            children: vec![],
        }],
        repositories: vec![EvidenceRepoAction {
            folder: "/repos/nix-code".into(),
            name: "nix-code".into(),
            level: EvidenceLevel::Ok,
            summary: "48 ok / 0 attn / 0 fail".into(),
            updated_at: "2026-12-23T01:02:00Z".into(),
            default_target: "main".into(),
            details: vec![],
        }],
    });

    app.evidence_change = Some(EvidenceSectionPanel {
        host_id: "h1".into(),
        kind: "change".into(),
        title: "Change Progress".into(),
        schema: "provable.change.v2".into(),
        subtitle: "main @ c84ac2efa1de".into(),
        summary: Some("Evidence panels".into()),
        state: Some(EvidenceState::Waiting),
        state_label: Some("waiting".into()),
        badges: vec![],
        alerts: vec![],
        facts: vec![],
        entries: vec![EvidenceEntry {
            title: "prove".into(),
            subtitle: None,
            said: Some("waiting on remote pass".into()),
            at: None,
            state: Some(EvidenceState::Waiting),
            state_label: Some("waiting".into()),
            badges: vec![],
            facts: vec![],
            children: vec![
                EvidenceEntry {
                    title: "mac".into(),
                    subtitle: None,
                    said: Some("48 passed".into()),
                    at: Some("2026-12-23T01:01:00Z".into()),
                    state: Some(EvidenceState::Done),
                    state_label: Some("done".into()),
                    badges: vec![],
                    facts: vec![],
                    children: vec![],
                },
                EvidenceEntry {
                    title: "linux".into(),
                    subtitle: None,
                    said: Some("building".into()),
                    at: None,
                    state: Some(EvidenceState::Waiting),
                    state_label: Some("waiting".into()),
                    badges: vec![],
                    facts: vec![],
                    children: vec![],
                },
                EvidenceEntry {
                    title: "bench".into(),
                    subtitle: None,
                    said: Some("macmon active".into()),
                    at: None,
                    state: Some(EvidenceState::Held),
                    state_label: Some("held".into()),
                    badges: vec![],
                    facts: vec![],
                    children: vec![],
                },
                EvidenceEntry {
                    title: "mirror".into(),
                    subtitle: None,
                    said: Some("asked and has no record".into()),
                    at: None,
                    state: Some(EvidenceState::NotSeen),
                    state_label: Some("not seen".into()),
                    badges: vec![],
                    facts: vec![],
                    children: vec![],
                },
                EvidenceEntry {
                    title: "offline".into(),
                    subtitle: None,
                    said: Some("could not ask".into()),
                    at: None,
                    state: Some(EvidenceState::Unread),
                    state_label: Some("unread".into()),
                    badges: vec![],
                    facts: vec![],
                    children: vec![],
                },
            ],
        }],
    });

    app.evidence_detail = Some(EvidenceSectionPanel {
        host_id: "h1".into(),
        kind: "judgement".into(),
        title: "Judgement & Evidence Chain".into(),
        schema: "provable.evidence.v1".into(),
        subtitle: "main @ c84ac2efa1de".into(),
        summary: None,
        state: None,
        state_label: None,
        badges: vec![
            EvidenceBadge {
                label: "complete".into(),
                tone: EvidenceTone::Good,
            },
            EvidenceBadge {
                label: "admitted".into(),
                tone: EvidenceTone::Good,
            },
        ],
        alerts: vec![],
        facts: vec![EvidenceFact {
            label: "Channel".into(),
            value: "signed=yes · signed_by: ed25519 AAA · mldsa65 BBB".into(),
        }],
        entries: vec![
            EvidenceEntry {
                title: "x86_64-linux:cargo-test".into(),
                subtitle: None,
                said: Some("signed pass from max-framework".into()),
                at: None,
                state: None,
                state_label: None,
                badges: vec![
                    EvidenceBadge {
                        label: "met".into(),
                        tone: EvidenceTone::Good,
                    },
                    EvidenceBadge {
                        label: "confined: provable".into(),
                        tone: EvidenceTone::Good,
                    },
                ],
                facts: vec![EvidenceFact {
                    label: "by".into(),
                    value: "mldsa65 g0WV…".into(),
                }],
                children: vec![],
            },
            EvidenceEntry {
                title: "aarch64-darwin:inherited".into(),
                subtitle: None,
                said: Some("inherited sandbox".into()),
                at: None,
                state: None,
                state_label: None,
                badges: vec![EvidenceBadge {
                    label: "confined: inherited".into(),
                    tone: EvidenceTone::Info,
                }],
                facts: vec![],
                children: vec![],
            },
            EvidenceEntry {
                title: "aarch64-darwin:host-check".into(),
                subtitle: None,
                said: Some("unconfined check".into()),
                at: None,
                state: None,
                state_label: None,
                badges: vec![EvidenceBadge {
                    label: "confined: none".into(),
                    tone: EvidenceTone::Warning,
                }],
                facts: vec![],
                children: vec![],
            },
        ],
    });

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
        result: Ok(EvidenceSectionPanel {
            host_id: "h1".into(),
            kind: "judgement".into(),
            title: "Stale".into(),
            schema: "provable.evidence.v1".into(),
            subtitle: "main @ deadbeef".into(),
            summary: None,
            state: None,
            state_label: None,
            badges: vec![],
            alerts: vec!["stale".into()],
            facts: vec![],
            entries: vec![],
        }),
    });
    assert!(app.evidence_detail.is_none());
}

#[test]
fn accounts_modal_renders_device_code_and_paste_code_flows() {
    use nc_client::view::LoginChallenge;

    let mut app = App::from_views(sample_hosts(), Some(sample_shell()), None);
    let _ = app.update(Message::OpenAccountsModal);

    // 1. Codex device-code flow shows one-time code + Copy Code + "I've signed in".
    let _ = app.update(Message::AccountSignInStarted(Ok(LoginChallenge {
        url: "https://auth.openai.com/codex/device".into(),
        user_code: Some("H9VO-8EXVE".into()),
    })));
    let mut sim = Simulator::with_size(Settings::default(), Size::new(1280.0, 900.0), app.view());
    assert!(
        sim.find("Provider Logins (fresh isolated accounts)")
            .is_ok()
    );
    assert!(sim.find("One-time code: H9VO-8EXVE").is_ok());
    assert!(sim.find("I've signed in").is_ok());
    assert!(sim.find("Finish Sign-In").is_err());
    drop(sim);

    // 2. Claude/Antigravity paste-code flow shows code input + "Finish Sign-In".
    let _ = app.update(Message::AccountSignInStarted(Ok(LoginChallenge {
        url: "https://accounts.google.com/o/oauth2/auth".into(),
        user_code: None,
    })));
    let mut sim2 = Simulator::with_size(Settings::default(), Size::new(1280.0, 900.0), app.view());
    assert!(sim2.find("Finish Sign-In").is_ok());
    assert!(sim2.find("I've signed in").is_err());
    drop(sim2);

    // 3. Declarative managed host hides "+ Host" and "Add Login" and surfaces unpaired declared hosts.
    app.declared_hosts = nc_client::view::DeclaredHostsView {
        managed: true,
        hosts: vec![nc_client::view::DeclaredHost {
            name: "m5-max-toast".into(),
            address: "m5-max-toast:7341".into(),
        }],
        error: None,
    };
    app.hosts[0].catalog = Some(nc_client::view::CatalogView {
        host: "max-framework".into(),
        confinement: "linux-bwrap".into(),
        managed: true,
        providers: vec![],
    });
    let mut sim3 = Simulator::with_size(Settings::default(), Size::new(1280.0, 900.0), app.view());
    assert!(sim3.find("+ Host").is_err());
    assert!(sim3.find("m5-max-toast").is_ok());
    assert!(sim3.find("Enroll").is_ok());
    assert!(
        sim3.find("Managed declaratively by Nix (read-only)")
            .is_ok()
    );
    assert!(sim3.find("Add Login").is_err());
}

#[test]
fn review_links_open_the_other_thread_in_both_directions() {
    let mut shell = sample_shell();
    for (index, target, label) in [
        (0, "t-second", "Review by Peer"),
        (1, "t-main", "Review for Primary"),
    ] {
        shell.threads[index]
            .reviews
            .push(nc_client::view::ReviewLink {
                message_id: "request".into(),
                thread_id: target.into(),
                label: label.into(),
            });
    }
    let mut app = App::from_views(sample_hosts(), Some(shell), None);
    for (label, target) in [
        ("Review by Peer", "t-second"),
        ("Review for Primary", "t-main"),
    ] {
        interact(&mut app, Size::new(1280.0, 800.0), |sim| {
            sim.click(label).expect("open review link");
        });
        assert_eq!(app.selected_thread_id.as_deref(), Some(target));
    }
}
