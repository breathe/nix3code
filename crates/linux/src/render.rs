//! Pure Iced view renderers for `nc-client` view models: timeline items (character-selectable
//! User messages, Assistant Markdown, Thinking blocks, Tool cards, and Unified Diffs), turn
//! checkpoints, interactive approval/question/secret request cards, and queued messages.

use std::collections::HashMap;

use iced::widget::{Column, Row, button, column, container, row, rule, text, text_input};
use iced::{Background, Border, Color, Element, Font, Length};
use nc_client::diff::{LineKind, lines as parse_diff_lines};
use nc_client::view::{
    FileDiffView, ItemKindView, ItemState, ItemView, MdBlock, MdKind, MdSpan, QueuedView,
    RequestState, RequestView, TurnErrorKind, TurnState, TurnView,
};

use crate::app::Message;
use crate::selectable::SelectableText;
use crate::selection::{StyledFragment, TimelineSelection};

const DEFAULT_TEXT: Color = Color::from_rgb(0.90, 0.92, 0.96);

/// Tracks exact character offsets within one timeline item so rendered [`SelectableText`] blocks
/// match [`crate::selection::item_selectable_text`] character-for-character.
struct SegmentCursor<'a> {
    item_idx: usize,
    offset: usize,
    selection: &'a TimelineSelection,
}

impl<'a> SegmentCursor<'a> {
    fn new(item_idx: usize, selection: &'a TimelineSelection) -> Self {
        Self {
            item_idx,
            offset: 0,
            selection,
        }
    }

    fn emit_fragments(
        &mut self,
        fragments: Vec<StyledFragment>,
        size: f32,
        default_color: Color,
        font: Font,
    ) -> Element<'a, Message> {
        let char_len: usize = fragments.iter().map(|f| f.text.chars().count()).sum();
        let base = self.offset;
        self.offset = self.offset.saturating_add(char_len).saturating_add(1);
        let selected_range = self
            .selection
            .segment_char_range(self.item_idx, base, char_len);
        SelectableText::new(
            self.item_idx,
            base,
            fragments,
            selected_range,
            size,
            default_color,
            font,
            self.selection.is_dragging(),
            |pos, extend| Message::TextDragStart { pos, extend },
            Message::TextDragMove,
            || Message::TextDragEnd,
        )
        .into()
    }

    fn emit_plain_lines(
        &mut self,
        raw: &str,
        size: f32,
        color: Color,
        font: Font,
    ) -> Element<'a, Message> {
        let mut col = Column::new().spacing(0);
        for line in raw.split('\n') {
            col = col.push(self.emit_fragments(
                vec![StyledFragment::colored(
                    line,
                    color,
                    font == Font::MONOSPACE,
                )],
                size,
                color,
                font,
            ));
        }
        col.into()
    }
}

/// Render one timeline item card (User, Assistant Markdown, Thinking, or Tool call) with
/// full character-level cross-message drag selection.
pub fn view_item_card<'a>(
    idx: usize,
    item: &'a ItemView,
    expanded: bool,
    selection: &'a TimelineSelection,
) -> Element<'a, Message> {
    let selected = selection.contains_item(idx);
    let focused = selection.focus_item() == Some(idx);

    let border_color = if selected {
        Color::from_rgb(0.32, 0.62, 0.98)
    } else if focused {
        Color::from_rgb(0.55, 0.65, 0.85)
    } else if item.is_error {
        Color::from_rgb(0.75, 0.28, 0.28)
    } else {
        Color::from_rgb(0.22, 0.24, 0.29)
    };
    let is_agent_prompt = item.kind == ItemKindView::User && item.sender_label.is_some();
    let bg = match item.kind {
        ItemKindView::User if is_agent_prompt => Color::from_rgb(0.17, 0.14, 0.11),
        ItemKindView::User => Color::from_rgb(0.14, 0.17, 0.23),
        ItemKindView::Assistant => Color::from_rgb(0.11, 0.12, 0.15),
        ItemKindView::Thinking => Color::from_rgb(0.12, 0.11, 0.16),
        ItemKindView::Tool => Color::from_rgb(0.10, 0.13, 0.14),
    };

    let role = match item.kind {
        ItemKindView::User => item.sender_label.as_deref().unwrap_or("User"),
        ItemKindView::Assistant => {
            if item.state == ItemState::Streaming {
                "Assistant ●"
            } else {
                "Assistant"
            }
        }
        ItemKindView::Thinking => "Thinking",
        ItemKindView::Tool => item.tool_name.as_deref().unwrap_or("Tool"),
    };
    let role_color = if is_agent_prompt {
        Color::from_rgb(0.92, 0.74, 0.42)
    } else {
        Color::from_rgb(0.70, 0.78, 0.92)
    };

    let mut hdr = row![
        text(role).size(12).color(role_color),
        button(text(if selected { "✓ Sel" } else { "Sel" }).size(10))
            .on_press(Message::SelectItem { idx, extend: false })
            .padding([1, 6]),
        button(text("+Range").size(10))
            .on_press(Message::SelectItem { idx, extend: true })
            .padding([1, 6]),
        button(text("Copy").size(10))
            .on_press(Message::CopySingleItem(idx))
            .padding([1, 6]),
    ]
    .spacing(6)
    .align_y(iced::Alignment::Center);

    if matches!(item.kind, ItemKindView::Tool | ItemKindView::Thinking) {
        let toggle_label = if expanded { "Collapse" } else { "Expand" };
        hdr = hdr.push(
            button(text(toggle_label).size(10))
                .on_press(Message::ToggleExpand(item.id.clone()))
                .padding([1, 6]),
        );
    }
    if item.can_override_guardian {
        hdr = hdr.push(
            button(text("Override & Allow").size(10))
                .on_press(Message::OverrideGuardianDenial(item.id.clone()))
                .padding([1, 7])
                .style(button::danger),
        );
    }

    let mut cur = SegmentCursor::new(idx, selection);
    let body: Element<'a, Message> = match item.kind {
        ItemKindView::User => cur.emit_plain_lines(&item.text, 14.0, DEFAULT_TEXT, Font::DEFAULT),
        ItemKindView::Thinking => {
            if expanded {
                cur.emit_plain_lines(
                    &item.text,
                    12.0,
                    Color::from_rgb(0.74, 0.72, 0.84),
                    Font::DEFAULT,
                )
            } else {
                let first = item.text.lines().next().unwrap_or("…");
                cur.emit_plain_lines(
                    first,
                    12.0,
                    Color::from_rgb(0.62, 0.60, 0.72),
                    Font::DEFAULT,
                )
            }
        }
        ItemKindView::Tool => {
            let summary = item.tool_summary.as_deref().unwrap_or("");
            let mut col =
                column![cur.emit_plain_lines(summary, 12.0, DEFAULT_TEXT, Font::MONOSPACE,)]
                    .spacing(6);
            if expanded {
                if let Some(inp) = &item.tool_input
                    && !inp.is_empty()
                {
                    let inp_el = cur.emit_plain_lines(
                        inp,
                        11.0,
                        Color::from_rgb(0.78, 0.82, 0.88),
                        Font::MONOSPACE,
                    );
                    col = col.push(container(inp_el).padding(6).width(Length::Fill).style(|_| {
                        container::Style {
                            background: Some(Background::Color(Color::from_rgb(0.07, 0.08, 0.10))),
                            border: Border {
                                radius: 4.0.into(),
                                ..Default::default()
                            },
                            ..Default::default()
                        }
                    }));
                }
                if let Some(res) = &item.result {
                    col = col.push(view_tool_result(&mut cur, res, item.is_error));
                }
            }
            col.into()
        }
        ItemKindView::Assistant => {
            if item.blocks.is_empty() {
                cur.emit_plain_lines(&item.text, 14.0, DEFAULT_TEXT, Font::DEFAULT)
            } else {
                view_markdown_blocks(&mut cur, &item.blocks)
            }
        }
    };

    container(column![hdr, body].spacing(6))
        .padding(10)
        .width(Length::Fill)
        .style(move |_| container::Style {
            background: Some(Background::Color(bg)),
            border: Border {
                color: border_color,
                width: if selected || focused { 1.5 } else { 1.0 },
                radius: 6.0.into(),
            },
            ..Default::default()
        })
        .into()
}

fn md_spans_to_fragments(spans: &[MdSpan]) -> Vec<StyledFragment> {
    if spans.is_empty() {
        return vec![StyledFragment::plain("")];
    }
    spans
        .iter()
        .map(|s| StyledFragment {
            text: s.text.clone(),
            color: if s.code {
                Some(Color::from_rgb(0.86, 0.76, 0.56))
            } else if s.link.is_some() {
                Some(Color::from_rgb(0.42, 0.70, 0.98))
            } else if s.bold {
                Some(Color::from_rgb(0.96, 0.97, 1.0))
            } else {
                None
            },
            mono: s.code,
            underline: s.link.is_some(),
            strikethrough: s.strike,
        })
        .collect()
}

/// Render parsed [`MdBlock`]s from `nc-client` directly into character-selectable Iced widgets.
fn view_markdown_blocks<'a>(
    cur: &mut SegmentCursor<'a>,
    blocks: &'a [MdBlock],
) -> Element<'a, Message> {
    let mut col = Column::new().spacing(6);
    for b in blocks {
        let el: Element<'a, Message> = match &b.kind {
            MdKind::Heading { level } => {
                let sz = match level {
                    1 => 20.0,
                    2 => 17.0,
                    _ => 15.0,
                };
                cur.emit_fragments(
                    md_spans_to_fragments(&b.spans),
                    sz,
                    DEFAULT_TEXT,
                    Font::DEFAULT,
                )
            }
            MdKind::Rule => rule::horizontal(1).into(),
            MdKind::Code { language } => {
                let lang_label = language.as_deref().unwrap_or("code");
                let copy_code = b.code.clone();
                let header = row![
                    text(lang_label)
                        .size(10)
                        .color(Color::from_rgb(0.58, 0.64, 0.74)),
                    button(text("Copy code").size(10))
                        .on_press(Message::CopyText(copy_code))
                        .padding([1, 6]),
                ]
                .spacing(8)
                .align_y(iced::Alignment::Center);
                let code_lines = cur.emit_plain_lines(
                    &b.code,
                    12.0,
                    Color::from_rgb(0.88, 0.90, 0.94),
                    Font::MONOSPACE,
                );
                container(column![header, code_lines].spacing(4))
                    .padding(8)
                    .width(Length::Fill)
                    .style(|_| container::Style {
                        background: Some(Background::Color(Color::from_rgb(0.07, 0.08, 0.10))),
                        border: Border {
                            color: Color::from_rgb(0.20, 0.22, 0.28),
                            width: 1.0,
                            radius: 4.0.into(),
                        },
                        ..Default::default()
                    })
                    .into()
            }
            MdKind::ListItem { marker } => {
                let indent = (b.depth as f32) * 14.0;
                row![
                    container(text(marker).size(13)).padding(iced::Padding {
                        left: indent,
                        ..Default::default()
                    }),
                    cur.emit_fragments(
                        md_spans_to_fragments(&b.spans),
                        14.0,
                        DEFAULT_TEXT,
                        Font::DEFAULT,
                    ),
                ]
                .spacing(6)
                .into()
            }
            MdKind::Table { columns } => {
                let cols = (*columns as usize).max(1);
                let mut tcol = Column::new().spacing(2);
                for (r_idx, chunk) in b.cells.chunks(cols).enumerate() {
                    let mut row_frags: Vec<StyledFragment> = Vec::new();
                    for (c_idx, cell) in chunk.iter().enumerate() {
                        if c_idx > 0 {
                            row_frags.push(StyledFragment::colored(
                                " | ",
                                Color::from_rgb(0.45, 0.50, 0.58),
                                false,
                            ));
                        }
                        row_frags.extend(md_spans_to_fragments(cell));
                    }
                    let sz = if r_idx == 0 { 13.0 } else { 12.0 };
                    tcol =
                        tcol.push(cur.emit_fragments(row_frags, sz, DEFAULT_TEXT, Font::DEFAULT));
                }
                container(tcol)
                    .padding(6)
                    .width(Length::Fill)
                    .style(|_| container::Style {
                        background: Some(Background::Color(Color::from_rgb(0.08, 0.09, 0.12))),
                        border: Border {
                            color: Color::from_rgb(0.20, 0.22, 0.28),
                            width: 1.0,
                            radius: 4.0.into(),
                        },
                        ..Default::default()
                    })
                    .into()
            }
            MdKind::Paragraph => {
                let content = cur.emit_fragments(
                    md_spans_to_fragments(&b.spans),
                    14.0,
                    DEFAULT_TEXT,
                    Font::DEFAULT,
                );
                if b.quoted {
                    container(content)
                        .padding(iced::Padding {
                            left: 10.0,
                            top: 2.0,
                            bottom: 2.0,
                            right: 4.0,
                        })
                        .style(|_| container::Style {
                            border: Border {
                                color: Color::from_rgb(0.35, 0.45, 0.65),
                                width: 1.0,
                                radius: 2.0.into(),
                            },
                            ..Default::default()
                        })
                        .into()
                } else {
                    content
                }
            }
        };
        col = col.push(el);
    }
    col.into()
}

/// Render a tool result with character-selectable unified diff syntax coloring when it looks like a diff.
fn view_tool_result<'a>(
    cur: &mut SegmentCursor<'a>,
    raw: &'a str,
    is_error: bool,
) -> Element<'a, Message> {
    let looks_like_diff = raw.contains("@@ ") || raw.starts_with("diff --git");
    if !looks_like_diff {
        let color = if is_error {
            Color::from_rgb(0.95, 0.55, 0.55)
        } else {
            Color::from_rgb(0.82, 0.85, 0.90)
        };
        return container(cur.emit_plain_lines(raw, 11.0, color, Font::MONOSPACE))
            .padding(6)
            .width(Length::Fill)
            .style(|_| container::Style {
                background: Some(Background::Color(Color::from_rgb(0.07, 0.08, 0.10))),
                border: Border {
                    radius: 4.0.into(),
                    ..Default::default()
                },
                ..Default::default()
            })
            .into();
    }

    let parsed = parse_diff_lines(raw);
    let mut col = Column::new().spacing(1);
    for l in parsed.into_iter().take(60) {
        let (prefix, color) = match l.kind {
            LineKind::Added => ("+", Color::from_rgb(0.45, 0.88, 0.55)),
            LineKind::Removed => ("-", Color::from_rgb(0.95, 0.48, 0.48)),
            LineKind::Hunk => ("", Color::from_rgb(0.55, 0.72, 0.95)),
            LineKind::Context => (" ", Color::from_rgb(0.75, 0.78, 0.83)),
            LineKind::Note => ("", Color::from_rgb(0.65, 0.65, 0.70)),
        };
        let line_str = format!("{prefix}{}", l.text);
        col = col.push(cur.emit_fragments(
            vec![StyledFragment::colored(line_str, color, true)],
            11.0,
            color,
            Font::MONOSPACE,
        ));
    }
    container(col)
        .padding(6)
        .width(Length::Fill)
        .style(|_| container::Style {
            background: Some(Background::Color(Color::from_rgb(0.07, 0.08, 0.10))),
            border: Border {
                color: Color::from_rgb(0.20, 0.24, 0.30),
                width: 1.0,
                radius: 4.0.into(),
            },
            ..Default::default()
        })
        .into()
}

/// Render turn status, error notice, checkpoint diff badge, and rollback action.
pub fn view_turn_footer<'a>(
    turn: &'a TurnView,
    expanded_diff: Option<&'a [FileDiffView]>,
) -> Option<Element<'a, Message>> {
    let has_content =
        turn.changes.is_some() || turn.note.is_some() || turn.heading.is_some() || turn.rolled_back;
    if !has_content {
        return None;
    }

    let mut bar = Row::new().spacing(8).align_y(iced::Alignment::Center);
    bar = bar.push(
        text(format!("Turn #{}", turn.ordinal))
            .size(11)
            .color(Color::from_rgb(0.62, 0.66, 0.74)),
    );
    if let Some(heading) = &turn.heading {
        bar = bar.push(
            text(heading)
                .size(11)
                .color(Color::from_rgb(0.75, 0.78, 0.85)),
        );
    }
    if let Some(changes) = &turn.changes {
        bar = bar.push(
            text(format!(
                "{} (+{} / -{})",
                changes.summary, changes.added, changes.removed
            ))
            .size(11)
            .color(Color::from_rgb(0.55, 0.85, 0.65)),
        );
        bar = bar.push(
            button(
                text(if expanded_diff.is_some() {
                    "Hide diff"
                } else {
                    "View diff"
                })
                .size(10),
            )
            .on_press(Message::ToggleTurnDiff(turn.id.clone()))
            .padding([2, 6]),
        );
    }
    if turn.can_rollback && !turn.rolled_back && turn.state != TurnState::Running {
        bar = bar.push(
            button(text("Rollback").size(10))
                .on_press(Message::RollbackTurn(turn.id.clone()))
                .padding([2, 6]),
        );
    }
    if turn.rolled_back {
        bar = bar.push(
            text("Rolled back")
                .size(11)
                .color(Color::from_rgb(0.92, 0.76, 0.44)),
        );
    }

    let mut col = column![bar].spacing(4);
    if let Some(note) = &turn.note {
        let note_color = match turn.error_kind {
            TurnErrorKind::AuthExpired => Color::from_rgb(0.98, 0.62, 0.38),
            TurnErrorKind::RateLimited | TurnErrorKind::Overloaded => {
                Color::from_rgb(0.95, 0.78, 0.42)
            }
            _ => Color::from_rgb(0.92, 0.52, 0.52),
        };
        col = col.push(text(note).size(11).color(note_color));
    }
    if let Some(diffs) = expanded_diff {
        for fd in diffs {
            let mut fcol = column![
                text(format!(
                    "{} (+{} / -{})",
                    fd.path,
                    fd.added.unwrap_or(0),
                    fd.removed.unwrap_or(0)
                ))
                .size(11)
                .font(Font::MONOSPACE)
                .color(Color::from_rgb(0.75, 0.84, 0.96))
            ]
            .spacing(1);
            for line in fd.lines.iter().take(40) {
                let (pfx, color) = match line.kind {
                    nc_client::view::DiffLineKind::Added => {
                        ("+", Color::from_rgb(0.45, 0.88, 0.55))
                    }
                    nc_client::view::DiffLineKind::Removed => {
                        ("-", Color::from_rgb(0.95, 0.48, 0.48))
                    }
                    nc_client::view::DiffLineKind::Hunk => ("", Color::from_rgb(0.55, 0.72, 0.95)),
                    nc_client::view::DiffLineKind::Context => {
                        (" ", Color::from_rgb(0.75, 0.78, 0.83))
                    }
                    nc_client::view::DiffLineKind::Note => ("", Color::from_rgb(0.65, 0.65, 0.70)),
                };
                fcol = fcol.push(
                    text(format!("{pfx}{}", line.text))
                        .size(11)
                        .font(Font::MONOSPACE)
                        .color(color),
                );
            }
            col = col.push(container(fcol).padding(6).width(Length::Fill));
        }
    }

    Some(
        container(col)
            .padding([6, 10])
            .width(Length::Fill)
            .style(|_| container::Style {
                background: Some(Background::Color(Color::from_rgb(0.10, 0.11, 0.14))),
                border: Border {
                    color: Color::from_rgb(0.20, 0.23, 0.29),
                    width: 1.0,
                    radius: 4.0.into(),
                },
                ..Default::default()
            })
            .into(),
    )
}

/// Render pending interactive requests (Tool approval, `AskUserQuestion`, `RequestSecret`).
pub fn view_pending_requests<'a>(
    requests: &'a [RequestView],
    secret_drafts: &'a HashMap<String, String>,
    question_answers: &'a HashMap<(String, String), String>,
) -> Option<Element<'a, Message>> {
    let pending: Vec<&RequestView> = requests
        .iter()
        .filter(|r| r.state == RequestState::Pending)
        .collect();
    if pending.is_empty() {
        return None;
    }

    let mut col = Column::new().spacing(8);
    for req in pending {
        let card: Element<'a, Message> = if let Some(sp) = &req.secret_prompt {
            let draft = secret_drafts.get(&req.id).map(String::as_str).unwrap_or("");
            let id = req.id.clone();
            let id_submit = req.id.clone();
            let id_cancel = req.id.clone();
            column![
                text(format!("Secret requested: {}", sp.name))
                    .size(13)
                    .color(Color::from_rgb(0.96, 0.78, 0.42)),
                text(&sp.prompt).size(12),
                row![
                    text_input("Enter secret (kept in memory only)…", draft)
                        .id("secret-input")
                        .secure(true)
                        .on_input(move |v| Message::SecretDraftChanged(id.clone(), v))
                        .on_submit(Message::SubmitSecret(id_submit.clone()))
                        .width(Length::Fill),
                    button(text("Submit Secret").size(12))
                        .on_press(Message::SubmitSecret(id_submit))
                        .padding([6, 12]),
                    button(text("Cancel").size(12))
                        .on_press(Message::DenyRequest(id_cancel))
                        .padding([6, 10]),
                ]
                .spacing(6),
            ]
            .spacing(6)
            .into()
        } else if !req.questions.is_empty() {
            let mut qcol = column![
                text("Agent Question")
                    .size(13)
                    .color(Color::from_rgb(0.48, 0.78, 0.98))
            ]
            .spacing(6);
            for q in &req.questions {
                qcol = qcol.push(text(&q.question).size(13));
                let chosen = question_answers
                    .get(&(req.id.clone(), q.question.clone()))
                    .map(String::as_str);
                let mut opt_row = Row::new().spacing(6);
                for opt in &q.options {
                    let is_chosen = chosen == Some(opt.label.as_str());
                    opt_row = opt_row.push(
                        button(text(&opt.label).size(12))
                            .on_press(Message::SelectQuestionOption {
                                request_id: req.id.clone(),
                                question: q.question.clone(),
                                answer: opt.label.clone(),
                            })
                            .style(if is_chosen {
                                button::primary
                            } else {
                                button::secondary
                            })
                            .padding([4, 10]),
                    );
                }
                qcol = qcol.push(opt_row);
            }
            qcol = qcol.push(
                row![
                    button(text("Submit Answers").size(12))
                        .on_press(Message::SubmitQuestionAnswers(req.id.clone()))
                        .padding([5, 12]),
                    button(text("Dismiss").size(12))
                        .on_press(Message::DenyRequest(req.id.clone()))
                        .padding([5, 10]),
                ]
                .spacing(6),
            );
            qcol.into()
        } else {
            column![
                text(format!("Permission requested: {}", req.tool_name))
                    .size(13)
                    .color(Color::from_rgb(0.96, 0.78, 0.42)),
                text(&req.summary).size(12).font(Font::MONOSPACE),
                row![
                    button(text("Allow").size(12))
                        .on_press(Message::AllowRequest(req.id.clone()))
                        .padding([5, 12]),
                    button(text("Deny").size(12))
                        .on_press(Message::DenyRequest(req.id.clone()))
                        .padding([5, 12]),
                ]
                .spacing(8),
            ]
            .spacing(6)
            .into()
        };

        col =
            col.push(
                container(card)
                    .padding(10)
                    .width(Length::Fill)
                    .style(|_| container::Style {
                        background: Some(Background::Color(Color::from_rgb(0.16, 0.14, 0.11))),
                        border: Border {
                            color: Color::from_rgb(0.82, 0.64, 0.30),
                            width: 1.5,
                            radius: 6.0.into(),
                        },
                        ..Default::default()
                    }),
            );
    }
    Some(col.into())
}

/// Render queued messages waiting for the current turn to end.
pub fn view_queued_strip<'a>(queued: &'a [QueuedView]) -> Option<Element<'a, Message>> {
    if queued.is_empty() {
        return None;
    }
    let mut col = column![
        text(format!("Queued ({})", queued.len()))
            .size(11)
            .color(Color::from_rgb(0.68, 0.74, 0.86))
    ]
    .spacing(4);
    for q in queued {
        col = col.push(
            row![
                text(&q.text).size(12).width(Length::Fill),
                button(text("Withdraw").size(10))
                    .on_press(Message::WithdrawQueued(q.id.clone()))
                    .padding([2, 6]),
            ]
            .spacing(8)
            .align_y(iced::Alignment::Center),
        );
    }
    Some(
        container(col)
            .padding(8)
            .width(Length::Fill)
            .style(|_| container::Style {
                background: Some(Background::Color(Color::from_rgb(0.11, 0.13, 0.17))),
                border: Border {
                    color: Color::from_rgb(0.24, 0.28, 0.38),
                    width: 1.0,
                    radius: 5.0.into(),
                },
                ..Default::default()
            })
            .into(),
    )
}
