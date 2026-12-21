//! Bespoke cross-message selection and clipboard assembly.
//!
//! Iced 0.14's `text`, `rich_text`, and `markdown` widgets do not provide native click-drag
//! character selection across widgets (only `text_editor` and `text_input` have built-in text
//! selection). This module implements contiguous message-range selection (click, Shift+click,
//! Shift+Up/Down, Cmd/Ctrl+C) so users can select and copy across multiple messages, tool cards,
//! and diffs even when selected items scroll outside the virtualized window.

use nc_client::view::{ItemKindView, ItemView};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectionRange {
    pub anchor: usize,
    pub focus: usize,
}

impl SelectionRange {
    pub fn ordered(self) -> (usize, usize) {
        if self.anchor <= self.focus {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        }
    }

    pub fn contains(self, idx: usize) -> bool {
        let (lo, hi) = self.ordered();
        idx >= lo && idx <= hi
    }

    pub fn len(self) -> usize {
        let (lo, hi) = self.ordered();
        hi - lo + 1
    }

    pub fn is_empty(self) -> bool {
        false
    }
}

#[derive(Debug, Default, Clone)]
pub struct MessageSelection {
    pub range: Option<SelectionRange>,
}

impl MessageSelection {
    pub fn select_single(&mut self, index: usize) {
        self.range = Some(SelectionRange {
            anchor: index,
            focus: index,
        });
    }

    pub fn extend_to(&mut self, index: usize) {
        match &mut self.range {
            Some(r) => r.focus = index,
            None => self.select_single(index),
        }
    }

    pub fn step(&mut self, delta: isize, len: usize, extend: bool) -> Option<usize> {
        if len == 0 {
            return None;
        }
        let cur = self.range.map(|r| r.focus).unwrap_or(len - 1);
        let next = (cur as isize + delta).clamp(0, (len - 1) as isize) as usize;
        if extend {
            self.extend_to(next);
        } else {
            self.select_single(next);
        }
        Some(next)
    }

    pub fn clear(&mut self) {
        self.range = None;
    }

    pub fn is_selected(&self, index: usize) -> bool {
        self.range.is_some_and(|r| r.contains(index))
    }

    /// Assemble clean copyable text across all selected messages (including items currently
    /// virtualized out of the viewport).
    pub fn copy_text(&self, items: &[ItemView]) -> Option<String> {
        let (lo, hi) = self.range?.ordered();
        if lo >= items.len() {
            return None;
        }
        let hi = hi.min(items.len() - 1);
        let mut parts = Vec::with_capacity(hi - lo + 1);
        for item in &items[lo..=hi] {
            match item.kind {
                ItemKindView::User => parts.push(format!("User:\n{}", item.text)),
                ItemKindView::Assistant => parts.push(item.text.clone()),
                ItemKindView::Thinking => parts.push(format!("[Thinking]\n{}", item.text)),
                ItemKindView::Tool => {
                    let name = item.tool_name.as_deref().unwrap_or("Tool");
                    let summary = item.tool_summary.as_deref().unwrap_or("");
                    let mut block = format!("[Tool: {name}] {summary}");
                    if let Some(res) = &item.result {
                        block.push('\n');
                        block.push_str(res);
                    }
                    parts.push(block);
                }
            }
        }
        Some(parts.join("\n\n---\n\n"))
    }
}
