//! Standalone Elm-architecture Iced 0.14 spike app driven by real `nc_client::view` models.

use std::collections::HashSet;

use iced::widget::{
    Column, Container, Row, Space, button, column, container, row, rule, scrollable, text,
    text_editor,
};
use iced::{Alignment, Background, Border, Color, Element, Length, Padding, Task, Theme};
use nc_client::diff::{LineKind, lines as diff_lines};
use nc_client::view::{ItemKindView, ItemView, MdBlock, MdKind, ThreadView};

use crate::selection::MessageSelection;
use crate::virtual_list::{RenderMode, VirtualTimeline};

#[derive(Debug, Clone)]
pub enum Message {
    Scrolled(scrollable::Viewport),
    ScrollToBottom,
    ScrollToTop,
    PageUp,
    PageDown,
    ToggleRenderMode,
    ToggleExpand(String),
    SelectItem { index: usize, extend: bool },
    MoveSelection { delta: isize, extend: bool },
    ClearSelection,
    CopySelection,
    StreamDelta(String),
    AppendUserTurn(String),
    ComposerAction(text_editor::Action),
    ComposerSubmit,
    ComposerInsertNewline,
}

pub struct SpikeApp {
    pub thread: ThreadView,
    pub mode: RenderMode,
    pub timeline: VirtualTimeline,
    pub expanded: HashSet<String>,
    pub selection: MessageSelection,
    pub composer: text_editor::Content,
    pub last_copied: Option<String>,
    pub sent_messages: Vec<String>,
    pub viewport_width: f32,
}

impl SpikeApp {
    pub fn new(thread: ThreadView, mode: RenderMode) -> Self {
        let mut timeline = VirtualTimeline::new(620.0);
        let expanded = HashSet::new();
        timeline.sync(&thread.items, &expanded, 860.0);
        Self {
            thread,
            mode,
            timeline,
            expanded,
            selection: MessageSelection::default(),
            composer: text_editor::Content::new(),
            last_copied: None,
            sent_messages: Vec::new(),
            viewport_width: 860.0,
        }
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Scrolled(vp) => {
                let abs = vp.absolute_offset();
                let bounds = vp.bounds();
                self.viewport_width = bounds.width.max(320.0);
                self.timeline
                    .set_scroll(abs.y, bounds.height.max(200.0), &self.thread.items);
                Task::none()
            }
            Message::ScrollToBottom => {
                self.timeline.scroll_to_bottom();
                Task::none()
            }
            Message::ScrollToTop => {
                self.timeline.scroll_to_top(&self.thread.items);
                Task::none()
            }
            Message::PageUp => {
                let next = self.timeline.scroll_y - self.timeline.viewport_height * 0.85;
                self.timeline
                    .set_scroll(next, self.timeline.viewport_height, &self.thread.items);
                Task::none()
            }
            Message::PageDown => {
                let next = self.timeline.scroll_y + self.timeline.viewport_height * 0.85;
                self.timeline
                    .set_scroll(next, self.timeline.viewport_height, &self.thread.items);
                Task::none()
            }
            Message::ToggleRenderMode => {
                self.mode = match self.mode {
                    RenderMode::Virtualized => RenderMode::Naive,
                    RenderMode::Naive => RenderMode::Virtualized,
                };
                Task::none()
            }
            Message::ToggleExpand(id) => {
                if !self.expanded.remove(&id) {
                    self.expanded.insert(id);
                }
                self.timeline
                    .sync(&self.thread.items, &self.expanded, self.viewport_width);
                Task::none()
            }
            Message::SelectItem { index, extend } => {
                if extend {
                    self.selection.extend_to(index);
                } else {
                    self.selection.select_single(index);
                }
                Task::none()
            }
            Message::MoveSelection { delta, extend } => {
                if let Some(idx) = self.selection.step(delta, self.thread.items.len(), extend) {
                    self.timeline.ensure_visible(idx, &self.thread.items);
                }
                Task::none()
            }
            Message::ClearSelection => {
                self.selection.clear();
                Task::none()
            }
            Message::CopySelection => {
                if let Some(copied) = self.selection.copy_text(&self.thread.items) {
                    self.last_copied = Some(copied.clone());
                    return iced::clipboard::write(copied);
                }
                Task::none()
            }
            Message::StreamDelta(chunk) => {
                if let Some(last) = self.thread.items.last_mut() {
                    last.text.push_str(&chunk);
                    last.blocks = nc_client::view::markdown(&last.text);
                }
                self.timeline
                    .sync(&self.thread.items, &self.expanded, self.viewport_width);
                Task::none()
            }
            Message::AppendUserTurn(msg) => {
                let next_id = format!("item-live-{}", self.thread.items.len() + 1);
                self.thread.items.push(ItemView {
                    id: next_id,
                    turn_id: "turn-live".into(),
                    kind: ItemKindView::User,
                    state: nc_client::view::ItemState::Done,
                    text: msg,
                    blocks: vec![],
                    tool_name: None,
                    tool_summary: None,
                    tool_input: None,
                    result: None,
                    is_error: false,
                });
                self.timeline
                    .sync(&self.thread.items, &self.expanded, self.viewport_width);
                Task::none()
            }
            Message::ComposerAction(action) => {
                self.composer.perform(action);
                Task::none()
            }
            Message::ComposerInsertNewline => {
                self.composer
                    .perform(text_editor::Action::Edit(text_editor::Edit::Enter));
                Task::none()
            }
            Message::ComposerSubmit => {
                let raw = self.composer.text();
                let trimmed = raw.trim().to_owned();
                if !trimmed.is_empty() {
                    self.sent_messages.push(trimmed.clone());
                    self.composer = text_editor::Content::new();
                    return self.update(Message::AppendUserTurn(trimmed));
                }
                Task::none()
            }
        }
    }

    pub fn view(&self) -> Element<'_, Message> {
        let mode_label = match self.mode {
            RenderMode::Virtualized => "Mode: Virtualized",
            RenderMode::Naive => "Mode: Naive",
        };
        let (vis_start, vis_end, top_spacer, bottom_spacer) = match self.mode {
            RenderMode::Virtualized => self.timeline.visible_window(),
            RenderMode::Naive => (0, self.thread.items.len(), 0.0, 0.0),
        };

        let status = format!(
            "{} items | visible {}..{} ({}) | scroll={:.0}/{:.0} | {}",
            self.thread.items.len(),
            vis_start,
            vis_end,
            vis_end.saturating_sub(vis_start),
            self.timeline.scroll_y,
            self.timeline.max_scroll(),
            if self.timeline.at_bottom {
                "tail-follow"
            } else {
                "anchored"
            }
        );

        let mut header_row = row![
            text(&self.thread.title).size(16),
            Space::new().width(Length::Fill),
            text(status).size(12),
            button(text(mode_label).size(12)).on_press(Message::ToggleRenderMode),
            button(text("Top").size(12)).on_press(Message::ScrollToTop),
            button(text("Bottom").size(12)).on_press(Message::ScrollToBottom),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        if let Some(sel) = self.selection.range {
            header_row = header_row.push(
                button(text(format!("Copy ({})", sel.len())).size(12))
                    .on_press(Message::CopySelection),
            );
            header_row =
                header_row.push(button(text("Clear").size(12)).on_press(Message::ClearSelection));
        }

        let mut list = Column::new()
            .spacing(self.timeline.spacing)
            .padding(Padding::from([12, 16]));
        if top_spacer > 0.0 {
            list = list.push(Space::new().height(Length::Fixed(top_spacer)));
        }
        for idx in vis_start..vis_end {
            list = list.push(self.view_item(idx, &self.thread.items[idx]));
        }
        if bottom_spacer > 0.0 {
            list = list.push(Space::new().height(Length::Fixed(bottom_spacer)));
        }

        let timeline_view = scrollable(list)
            .width(Length::Fill)
            .height(Length::Fill)
            .on_scroll(Message::Scrolled);

        let composer = row![
            text_editor(&self.composer)
                .id("composer")
                .placeholder("Reply… (multiline editor; Send button or submit)")
                .on_action(Message::ComposerAction)
                .height(Length::Fixed(72.0)),
            button(text("Send").size(13)).on_press(Message::ComposerSubmit),
        ]
        .spacing(8)
        .align_y(Alignment::End);

        let sidebar = container(
            column![
                text("nix3code (Iced spike)").size(14),
                rule::horizontal(1),
                text(&self.thread.title).size(12),
                text(format!("Host: {}", self.thread.info.host_name)).size(11),
                text(format!("Model: {}", self.thread.info.model_name)).size(11),
            ]
            .spacing(8)
            .padding(12),
        )
        .width(Length::Fixed(220.0))
        .height(Length::Fill);

        let main_pane = column![
            container(header_row).padding(Padding::from([8, 12])),
            rule::horizontal(1),
            timeline_view,
            rule::horizontal(1),
            container(composer).padding(Padding::from([8, 12])),
        ]
        .width(Length::Fill)
        .height(Length::Fill);

        Row::new()
            .push(sidebar)
            .push(rule::vertical(1))
            .push(main_pane)
            .into()
    }

    fn view_item<'a>(&self, index: usize, item: &'a ItemView) -> Element<'a, Message> {
        let selected = self.selection.is_selected(index);
        let expanded = self.expanded.contains(&item.id);
        let card_bg = if selected {
            Color::from_rgba(0.20, 0.45, 0.90, 0.18)
        } else {
            match item.kind {
                ItemKindView::User => Color::from_rgba(0.5, 0.5, 0.5, 0.12),
                ItemKindView::Tool => Color::from_rgba(0.85, 0.55, 0.15, 0.08),
                ItemKindView::Thinking => Color::from_rgba(0.4, 0.4, 0.5, 0.06),
                ItemKindView::Assistant => Color::TRANSPARENT,
            }
        };

        let content: Element<'a, Message> = match item.kind {
            ItemKindView::User => column![
                text(format!("User #{index}")).size(11),
                text(&item.text).size(14),
            ]
            .spacing(4)
            .into(),
            ItemKindView::Thinking => {
                let label = if expanded {
                    format!("Hide thinking #{index}")
                } else {
                    format!("Thinking #{index}")
                };
                let mut col = column![
                    button(text(label).size(12)).on_press(Message::ToggleExpand(item.id.clone()))
                ]
                .spacing(4);
                if expanded {
                    col = col.push(text(&item.text).size(12));
                }
                col.into()
            }
            ItemKindView::Tool => {
                let name = item.tool_name.as_deref().unwrap_or("Tool");
                let summary = item.tool_summary.as_deref().unwrap_or("");
                let toggle = format!(
                    "{} Tool #{index}: {name} {summary}",
                    if expanded { "[-]" } else { "[+]" }
                );
                let mut col = column![
                    button(text(toggle).size(12)).on_press(Message::ToggleExpand(item.id.clone()))
                ]
                .spacing(4);
                if expanded && let Some(res) = &item.result {
                    col = col.push(view_diff_result(res));
                }
                col.into()
            }
            ItemKindView::Assistant => {
                let mut col = Column::new().spacing(6);
                if item.blocks.is_empty() {
                    col = col.push(text(&item.text).size(14));
                } else {
                    for b in &item.blocks {
                        col = col.push(view_md_block(b));
                    }
                }
                col.into()
            }
        };

        let select_btn =
            button(text(if selected { "✓" } else { "○" }).size(11)).on_press(Message::SelectItem {
                index,
                extend: self.selection.range.is_some(),
            });

        let row_body = row![select_btn, Container::new(content).width(Length::Fill)]
            .spacing(8)
            .align_y(Alignment::Start);

        container(row_body)
            .width(Length::Fill)
            .padding(8)
            .style(move |_theme: &Theme| container::Style {
                background: Some(Background::Color(card_bg)),
                border: Border {
                    color: if selected {
                        Color::from_rgb(0.25, 0.55, 0.95)
                    } else {
                        Color::from_rgba(0.5, 0.5, 0.5, 0.2)
                    },
                    width: 1.0,
                    radius: 6.0.into(),
                },
                ..Default::default()
            })
            .into()
    }
}

fn view_md_block<'a>(block: &'a MdBlock) -> Element<'a, Message> {
    match &block.kind {
        MdKind::Heading { level } => {
            let size = match level {
                1 => 20.0,
                2 => 17.0,
                _ => 15.0,
            };
            let joined: String = block.spans.iter().map(|s| s.text.as_str()).collect();
            text(joined).size(size).into()
        }
        MdKind::Code { .. } => container(text(&block.code).size(12))
            .width(Length::Fill)
            .padding(8)
            .style(|_t: &Theme| container::Style {
                background: Some(Background::Color(Color::from_rgba(0.1, 0.1, 0.12, 0.35))),
                border: Border {
                    radius: 4.0.into(),
                    ..Default::default()
                },
                ..Default::default()
            })
            .into(),
        MdKind::Rule => rule::horizontal(1).into(),
        MdKind::Table { columns } => {
            let cols = (*columns as usize).max(1);
            let mut tbl = Column::new().spacing(2);
            for row_cells in block.cells.chunks(cols) {
                let line = row_cells
                    .iter()
                    .map(|cell| cell.iter().map(|s| s.text.as_str()).collect::<String>())
                    .collect::<Vec<_>>()
                    .join(" | ");
                tbl = tbl.push(text(line).size(12));
            }
            tbl.into()
        }
        MdKind::ListItem { marker } => {
            let body: String = block.spans.iter().map(|s| s.text.as_str()).collect();
            text(format!("{marker} {body}")).size(13).into()
        }
        MdKind::Paragraph => {
            let body: String = block.spans.iter().map(|s| s.text.as_str()).collect();
            text(body).size(13).into()
        }
    }
}

fn view_diff_result<'a>(raw: &'a str) -> Element<'a, Message> {
    let mut col = Column::new().spacing(1);
    for line in diff_lines(raw).into_iter().take(24) {
        let color = match line.kind {
            LineKind::Added => Color::from_rgb(0.25, 0.78, 0.38),
            LineKind::Removed => Color::from_rgb(0.88, 0.34, 0.34),
            LineKind::Hunk => Color::from_rgb(0.45, 0.65, 0.95),
            LineKind::Context | LineKind::Note => Color::from_rgb(0.75, 0.75, 0.78),
        };
        let prefix = match line.kind {
            LineKind::Added => "+",
            LineKind::Removed => "-",
            LineKind::Hunk | LineKind::Note => "",
            LineKind::Context => " ",
        };
        col = col.push(text(format!("{prefix}{}", line.text)).size(11).color(color));
    }
    container(col)
        .width(Length::Fill)
        .padding(6)
        .style(|_t: &Theme| container::Style {
            background: Some(Background::Color(Color::from_rgba(0.08, 0.08, 0.1, 0.45))),
            border: Border {
                radius: 4.0.into(),
                ..Default::default()
            },
            ..Default::default()
        })
        .into()
}
