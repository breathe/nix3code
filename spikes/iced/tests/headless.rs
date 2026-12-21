//! Headless interaction tests for the Iced 0.14 spike using `iced_test::Simulator`.
//! Runs with zero display server (`tiny-skia` software renderer), matching `provable`'s
//! confined test runner.

use iced::{Size, Theme};
use iced_test::Simulator;
use nc_client::view::thread_view;
use spike_iced::app::{Message, SpikeApp};
use spike_iced::fixture::build_thread_fixture;
use spike_iced::virtual_list::RenderMode;

fn make_app(items: usize) -> SpikeApp {
    let (shell, detail) = build_thread_fixture(items);
    let view = thread_view(detail, Some(&shell), "h1", "max-framework", None);
    SpikeApp::new(view, RenderMode::Virtualized)
}

#[test]
fn ten_thousand_item_timeline_tail_follow_and_scroll_anchoring() {
    let mut app = make_app(10_000);
    assert_eq!(app.thread.items.len(), 10_000);
    assert!(app.timeline.at_bottom);
    let initial_max = app.timeline.max_scroll();
    assert!(initial_max > 50_000.0);

    // Streaming while at bottom keeps tail-follow pinned to the new bottom.
    let _ = app.update(Message::StreamDelta(
        "\n- extra streamed bullet\n- second line".into(),
    ));
    assert!(app.timeline.at_bottom);
    assert!(app.timeline.max_scroll() > initial_max);
    assert!((app.timeline.scroll_y - app.timeline.max_scroll()).abs() < 0.01);

    // Scrolling up into older history anchors the viewport; new streaming output at bottom
    // must NOT move the user's scroll position.
    let _ = app.update(Message::PageUp);
    let _ = app.update(Message::PageUp);
    assert!(!app.timeline.at_bottom);
    let anchor = app.timeline.anchor.clone().expect("anchor captured");
    let anchored_y = app.timeline.scroll_y;

    for i in 0..20 {
        let _ = app.update(Message::StreamDelta(format!("\nstreamed line {i}")));
    }
    assert!(!app.timeline.at_bottom);
    assert_eq!(app.timeline.anchor.as_ref(), Some(&anchor));
    assert!((app.timeline.scroll_y - anchored_y).abs() < 0.01);

    // Clicking "Bottom" in the headless Simulator restores tail-follow.
    let mut ui = Simulator::with_size(
        iced::Settings::default(),
        Size::new(1280.0, 800.0),
        app.view(),
    );
    ui.click("Bottom").expect("click Bottom button");
    for msg in ui.into_messages() {
        let _ = app.update(msg);
    }
    assert!(app.timeline.at_bottom);
    assert!((app.timeline.scroll_y - app.timeline.max_scroll()).abs() < 0.01);
}

#[test]
fn tool_card_expand_collapse_and_markdown_diff_rendering() {
    let mut app = make_app(20);
    let _ = app.update(Message::ScrollToTop);

    // Expand tool card #2 (first tool call in the fixture) via headless click.
    let mut ui = Simulator::with_size(
        iced::Settings::default(),
        Size::new(1280.0, 800.0),
        app.view(),
    );
    ui.click("[+] Tool #2: Edit crates/server/src/mod_0.rs")
        .expect("find collapsed tool card");
    for msg in ui.into_messages() {
        let _ = app.update(msg);
    }
    assert_eq!(app.expanded.len(), 1);

    // Expanded card now renders the unified diff lines and renders a valid headless snapshot.
    let mut ui2 = Simulator::with_size(
        iced::Settings::default(),
        Size::new(1280.0, 800.0),
        app.view(),
    );
    ui2.find("[-] Tool #2: Edit crates/server/src/mod_0.rs")
        .expect("find expanded tool card");
    ui2.find("+    if trimmed.is_empty() {")
        .expect("find rendered unified diff addition");
    let _snap = ui2.snapshot(&Theme::Dark).expect("headless snapshot");
}

#[test]
fn cross_message_selection_copy_and_keyboard_navigation() {
    let mut app = make_app(40);
    // Select item 10, extend across 4 items (user + thinking + tool/diff + markdown assistant).
    let _ = app.update(Message::SelectItem {
        index: 10,
        extend: false,
    });
    for _ in 0..3 {
        let _ = app.update(Message::MoveSelection {
            delta: 1,
            extend: true,
        });
    }
    assert_eq!(app.selection.range.unwrap().len(), 4);

    // Click the "Copy (4)" button in the headless Simulator and verify combined clipboard text.
    let mut ui = Simulator::with_size(
        iced::Settings::default(),
        Size::new(1280.0, 800.0),
        app.view(),
    );
    ui.click("Copy (4)").expect("click Copy (4)");
    for msg in ui.into_messages() {
        let _ = app.update(msg);
    }
    let copied = app.last_copied.as_deref().expect("copied text");
    assert!(copied.contains("[Tool:"));
    assert!(copied.contains("User:"));
    assert!(copied.contains("---"));
}

#[test]
fn multiline_composer_typing_newline_and_submit() {
    let mut app = make_app(12);
    let before_count = app.thread.items.len();

    // Focus composer by widget Id, type line 1, insert newline, type line 2, then click Send.
    let mut ui = Simulator::with_size(
        iced::Settings::default(),
        Size::new(1280.0, 800.0),
        app.view(),
    );
    ui.click(iced_test::selector::id("composer"))
        .expect("click multiline composer");
    ui.typewrite("First line");
    for msg in ui.into_messages() {
        let _ = app.update(msg);
    }
    let _ = app.update(Message::ComposerInsertNewline);
    let mut ui2 = Simulator::with_size(
        iced::Settings::default(),
        Size::new(1280.0, 800.0),
        app.view(),
    );
    ui2.click(iced_test::selector::id("composer"))
        .expect("refocus composer");
    ui2.typewrite("Second line");
    ui2.click("Send").expect("click Send button");
    for msg in ui2.into_messages() {
        let _ = app.update(msg);
    }

    assert_eq!(app.sent_messages.len(), 1);
    assert!(app.sent_messages[0].contains("First line"));
    assert!(app.sent_messages[0].contains("Second line"));
    assert!(app.sent_messages[0].contains('\n'));
    assert_eq!(app.thread.items.len(), before_count + 1);
}
