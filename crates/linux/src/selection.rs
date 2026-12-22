//! Character-level cross-message selection model and clean clipboard text assembly across
//! virtualized timeline items (User messages, Assistant Markdown blocks, Thinking blocks,
//! Tool summaries, Tool JSON inputs, and Unified Diffs — including items currently scrolled out
//! of the visible viewport).

use std::collections::HashSet;
use std::sync::Arc;

use iced::Color;
use nc_client::diff::{LineKind, lines as parse_diff_lines};
use nc_client::view::{ItemKindView, ItemView, MdKind};

/// A character position in the virtualized timeline, totally ordered by `(item_idx, char_offset)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct DocPos {
    pub item_idx: usize,
    pub char_offset: usize,
}

/// A styled text fragment rendered inside a [`crate::selectable::SelectableText`] block.
#[derive(Debug, Clone, PartialEq)]
pub struct StyledFragment {
    pub text: String,
    pub color: Option<Color>,
    pub mono: bool,
    pub underline: bool,
    pub strikethrough: bool,
}

impl StyledFragment {
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            color: None,
            mono: false,
            underline: false,
            strikethrough: false,
        }
    }

    pub fn colored(text: impl Into<String>, color: Color, mono: bool) -> Self {
        Self {
            text: text.into(),
            color: Some(color),
            mono,
            underline: false,
            strikethrough: false,
        }
    }
}

/// Character-level selection spanning one or many timeline items.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TimelineSelection {
    anchor: Option<DocPos>,
    focus: Option<DocPos>,
    dragging: bool,
    /// Preserves keyboard focus item even when no non-empty character range is selected.
    focused_item: Option<usize>,
}

impl TimelineSelection {
    /// Begin a character-level drag (or Shift-extend an existing anchor).
    pub fn start_drag(&mut self, pos: DocPos, extend: bool) {
        self.focused_item = Some(pos.item_idx);
        if extend && self.anchor.is_some() {
            self.focus = Some(pos);
            self.dragging = true;
        } else {
            self.anchor = Some(pos);
            self.focus = Some(pos);
            self.dragging = true;
        }
    }

    /// Extend the active drag to `pos`.
    pub fn update_drag(&mut self, pos: DocPos) {
        if !self.dragging {
            return;
        }
        self.focused_item = Some(pos.item_idx);
        if self.anchor.is_none() {
            self.anchor = Some(pos);
        }
        self.focus = Some(pos);
    }

    /// Finish an active mouse drag. Collapses zero-width clicks so plain clicks clear selection.
    pub fn end_drag(&mut self) {
        self.dragging = false;
        if self.anchor == self.focus {
            self.anchor = None;
            self.focus = None;
        }
    }

    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    /// Select an entire timeline item (whole character span `0..len`).
    pub fn select_item(
        &mut self,
        index: usize,
        items: &[Arc<ItemView>],
        expanded: &HashSet<String>,
    ) {
        if items.is_empty() {
            self.clear();
            return;
        }
        let idx = index.min(items.len() - 1);
        let len = item_char_len(&items[idx], expanded.contains(&items[idx].id));
        self.dragging = false;
        self.focused_item = Some(idx);
        self.anchor = Some(DocPos {
            item_idx: idx,
            char_offset: 0,
        });
        self.focus = Some(DocPos {
            item_idx: idx,
            char_offset: len,
        });
    }

    /// Extend selection to include item `index` (Shift-click / `+Range` semantics).
    pub fn extend_to_item(
        &mut self,
        index: usize,
        items: &[Arc<ItemView>],
        expanded: &HashSet<String>,
    ) {
        if items.is_empty() {
            self.clear();
            return;
        }
        let idx = index.min(items.len() - 1);
        self.dragging = false;
        self.focused_item = Some(idx);
        let anchor_idx = self.anchor.map_or(idx, |a| a.item_idx);
        if idx >= anchor_idx {
            let end_len = item_char_len(&items[idx], expanded.contains(&items[idx].id));
            self.anchor = Some(DocPos {
                item_idx: anchor_idx,
                char_offset: 0,
            });
            self.focus = Some(DocPos {
                item_idx: idx,
                char_offset: end_len,
            });
        } else {
            let anchor_len =
                item_char_len(&items[anchor_idx], expanded.contains(&items[anchor_idx].id));
            self.anchor = Some(DocPos {
                item_idx: anchor_idx,
                char_offset: anchor_len,
            });
            self.focus = Some(DocPos {
                item_idx: idx,
                char_offset: 0,
            });
        }
    }

    /// Keyboard navigation: move focused item by `delta` (`-1` up, `+1` down), optionally extending.
    pub fn move_focus(
        &mut self,
        delta: isize,
        extend: bool,
        items: &[Arc<ItemView>],
        expanded: &HashSet<String>,
    ) -> Option<usize> {
        if items.is_empty() {
            self.clear();
            return None;
        }
        let len = items.len();
        let current = self
            .focused_item
            .or_else(|| self.focus.map(|f| f.item_idx))
            .unwrap_or_else(|| if delta < 0 { len - 1 } else { 0 });
        let next = if delta < 0 {
            current.saturating_sub(delta.unsigned_abs())
        } else {
            current.saturating_add(delta as usize).min(len - 1)
        };
        if extend {
            if self.anchor.is_none() {
                self.select_item(current, items, expanded);
            }
            self.extend_to_item(next, items, expanded);
        } else {
            self.select_item(next, items, expanded);
        }
        Some(next)
    }

    pub fn select_all(&mut self, items: &[Arc<ItemView>], expanded: &HashSet<String>) {
        if items.is_empty() {
            self.clear();
            return;
        }
        let last = items.len() - 1;
        let last_len = item_char_len(&items[last], expanded.contains(&items[last].id));
        self.dragging = false;
        self.focused_item = Some(last);
        self.anchor = Some(DocPos {
            item_idx: 0,
            char_offset: 0,
        });
        self.focus = Some(DocPos {
            item_idx: last,
            char_offset: last_len,
        });
    }

    pub fn clear(&mut self) {
        self.anchor = None;
        self.focus = None;
        self.dragging = false;
        self.focused_item = None;
    }

    /// Clamp positions to valid item and character bounds when the timeline changes.
    pub fn clamp(&mut self, items: &[Arc<ItemView>], expanded: &HashSet<String>) {
        if items.is_empty() {
            self.clear();
            return;
        }
        let max_idx = items.len() - 1;
        self.focused_item = self.focused_item.map(|i| i.min(max_idx));
        let clamp_pos = |p: DocPos| {
            let idx = p.item_idx.min(max_idx);
            let max_ch = item_char_len(&items[idx], expanded.contains(&items[idx].id));
            DocPos {
                item_idx: idx,
                char_offset: p.char_offset.min(max_ch),
            }
        };
        self.anchor = self.anchor.map(clamp_pos);
        self.focus = self.focus.map(clamp_pos);
    }

    /// Ordered `(start, end)` selection endpoints, or `None` if empty / zero-width.
    pub fn normalized_range(&self) -> Option<(DocPos, DocPos)> {
        let (a, f) = (self.anchor?, self.focus?);
        if a == f {
            return None;
        }
        if a <= f { Some((a, f)) } else { Some((f, a)) }
    }

    pub fn is_empty(&self) -> bool {
        self.normalized_range().is_none()
    }

    pub fn focus_item(&self) -> Option<usize> {
        self.focused_item.or_else(|| self.focus.map(|f| f.item_idx))
    }

    /// Inclusive item-index span covered by the current selection.
    pub fn item_range(&self) -> Option<(usize, usize)> {
        let (lo, hi) = self.normalized_range()?;
        Some((lo.item_idx, hi.item_idx))
    }

    pub fn contains_item(&self, item_idx: usize) -> bool {
        self.item_range()
            .is_some_and(|(lo, hi)| (lo..=hi).contains(&item_idx))
    }

    pub fn selected_item_count(&self) -> usize {
        self.item_range().map_or(0, |(lo, hi)| hi - lo + 1)
    }

    /// Selected character range `(local_start, local_end)` within a single rendered text segment
    /// at `(item_idx, base_offset .. base_offset + seg_char_len)`.
    pub fn segment_char_range(
        &self,
        item_idx: usize,
        base_offset: usize,
        seg_char_len: usize,
    ) -> Option<(usize, usize)> {
        let (start, end) = self.normalized_range()?;
        if item_idx < start.item_idx || item_idx > end.item_idx || seg_char_len == 0 {
            return None;
        }
        let seg_end = base_offset + seg_char_len;

        let item_lo = if item_idx == start.item_idx {
            start.char_offset
        } else {
            0
        };
        let item_hi = if item_idx == end.item_idx {
            end.char_offset
        } else {
            usize::MAX
        };

        let lo = item_lo.max(base_offset);
        let hi = item_hi.min(seg_end);
        if lo < hi {
            Some((lo - base_offset, hi - base_offset))
        } else {
            None
        }
    }

    /// Assemble exact UTF-8-safe selected text across one or many items (including unmounted
    /// virtualized items between `start.item_idx` and `end.item_idx`).
    pub fn selected_text(&self, items: &[Arc<ItemView>], expanded: &HashSet<String>) -> String {
        let Some((start, end)) = self.normalized_range() else {
            return String::new();
        };
        if items.is_empty() || start.item_idx >= items.len() {
            return String::new();
        }
        let end_idx = end.item_idx.min(items.len() - 1);
        if start.item_idx == end_idx {
            let text = item_selectable_text(
                &items[start.item_idx],
                expanded.contains(&items[start.item_idx].id),
            );
            return slice_chars(&text, start.char_offset, end.char_offset).to_owned();
        }

        let mut parts = Vec::with_capacity(end_idx - start.item_idx + 1);
        let first_text = item_selectable_text(
            &items[start.item_idx],
            expanded.contains(&items[start.item_idx].id),
        );
        parts.push(slice_chars(&first_text, start.char_offset, usize::MAX).to_owned());

        for item in &items[(start.item_idx + 1)..end_idx] {
            parts.push(item_selectable_text(item, expanded.contains(&item.id)));
        }

        let last_text =
            item_selectable_text(&items[end_idx], expanded.contains(&items[end_idx].id));
        parts.push(slice_chars(&last_text, 0, end.char_offset).to_owned());

        parts.join("\n\n")
    }
}

/// Canonical plain-text representation of one timeline item whose character offsets match the
/// rendered [`crate::selectable::SelectableText`] segments produced by `render.rs`.
pub fn item_selectable_text(item: &ItemView, expanded: bool) -> String {
    match item.kind {
        ItemKindView::User => item.text.clone(),
        ItemKindView::Thinking => {
            if expanded {
                item.text.clone()
            } else {
                item.text.lines().next().unwrap_or("…").to_owned()
            }
        }
        ItemKindView::Tool => {
            let mut parts: Vec<String> = Vec::new();
            parts.push(item.tool_summary.as_deref().unwrap_or("").to_owned());
            if expanded {
                if let Some(inp) = &item.tool_input
                    && !inp.is_empty()
                {
                    parts.push(inp.clone());
                }
                if let Some(res) = &item.result {
                    parts.push(tool_result_display_text(res));
                }
            }
            parts.join("\n")
        }
        ItemKindView::Assistant => {
            if item.blocks.is_empty() {
                return item.text.clone();
            }
            let mut parts: Vec<String> = Vec::new();
            for b in &item.blocks {
                match &b.kind {
                    MdKind::Rule => {}
                    MdKind::Code { .. } => parts.push(b.code.clone()),
                    MdKind::Table { columns } => {
                        let cols = (*columns as usize).max(1);
                        for row_cells in b.cells.chunks(cols) {
                            let row_text = row_cells
                                .iter()
                                .map(|cell| {
                                    cell.iter().map(|s| s.text.as_str()).collect::<String>()
                                })
                                .collect::<Vec<_>>()
                                .join(" | ");
                            parts.push(row_text);
                        }
                    }
                    MdKind::Heading { .. } | MdKind::Paragraph | MdKind::ListItem { .. } => {
                        let s: String = b.spans.iter().map(|sp| sp.text.as_str()).collect();
                        parts.push(s);
                    }
                }
            }
            parts.join("\n")
        }
    }
}

/// Exact display text rendered for a tool result (matching diff-prefix formatting when it's a diff).
pub fn tool_result_display_text(raw: &str) -> String {
    let looks_like_diff = raw.contains("@@ ") || raw.starts_with("diff --git");
    if !looks_like_diff {
        return raw.to_owned();
    }
    parse_diff_lines(raw)
        .into_iter()
        .take(60)
        .map(|l| {
            let prefix = match l.kind {
                LineKind::Added => "+",
                LineKind::Removed => "-",
                LineKind::Context => " ",
                LineKind::Hunk | LineKind::Note => "",
            };
            format!("{prefix}{}", l.text)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn item_char_len(item: &ItemView, expanded: bool) -> usize {
    item_selectable_text(item, expanded).chars().count()
}

/// Format a single full timeline item cleanly for one-click "Copy".
pub fn format_item_for_copy(item: &ItemView) -> String {
    match item.kind {
        ItemKindView::User => format!("User:\n{}", item.text),
        ItemKindView::Assistant => format!("Assistant:\n{}", item.text),
        ItemKindView::Thinking => format!("Thinking:\n{}", item.text),
        ItemKindView::Tool => {
            let name = item.tool_name.as_deref().unwrap_or("Tool");
            let summary = item.tool_summary.as_deref().unwrap_or_default();
            let mut out = if summary.is_empty() {
                format!("Tool {name}")
            } else {
                format!("Tool {name}: {summary}")
            };
            if let Some(res) = &item.result
                && !res.is_empty()
            {
                out.push('\n');
                out.push_str(res);
            }
            out
        }
    }
}

/// UTF-8-safe character slice `[start_char .. end_char]` (clamped to string length).
pub fn slice_chars(s: &str, start_char: usize, end_char: usize) -> &str {
    if start_char >= end_char {
        return "";
    }
    let start_byte = char_to_byte(s, start_char);
    let end_byte = char_to_byte(s, end_char);
    &s[start_byte..end_byte]
}

/// Convert a character offset into a valid UTF-8 byte offset, clamped to `s.len()`.
pub fn char_to_byte(s: &str, char_idx: usize) -> usize {
    if char_idx == 0 {
        return 0;
    }
    s.char_indices()
        .nth(char_idx)
        .map_or(s.len(), |(byte_idx, _)| byte_idx)
}

/// Convert a UTF-8 byte offset (e.g. from `cosmic-text` `Cursor::index`) into a character offset.
pub fn byte_to_char(s: &str, byte_idx: usize) -> usize {
    let clamped = byte_idx.min(s.len());
    let boundary = s.floor_char_boundary(clamped);
    s[..boundary].chars().count()
}

/// Split a sequence of [`StyledFragment`]s at a local character selection range `(sel_lo, sel_hi)`,
/// returning `(fragment, is_selected)` pairs whose concatenated text equals the original input.
pub fn split_fragments_for_selection(
    fragments: &[StyledFragment],
    selection: Option<(usize, usize)>,
) -> Vec<(StyledFragment, bool)> {
    let Some((sel_lo, sel_hi)) = selection.filter(|(lo, hi)| lo < hi) else {
        return fragments.iter().cloned().map(|f| (f, false)).collect();
    };

    let mut out = Vec::with_capacity(fragments.len() + 2);
    let mut cursor = 0usize;

    for frag in fragments {
        let flen = frag.text.chars().count();
        let fend = cursor + flen;

        if flen == 0 || fend <= sel_lo || cursor >= sel_hi {
            out.push((frag.clone(), false));
        } else {
            let local_lo = sel_lo.saturating_sub(cursor);
            let local_hi = (sel_hi - cursor).min(flen);

            if local_lo > 0 {
                let mut before = frag.clone();
                before.text = slice_chars(&frag.text, 0, local_lo).to_owned();
                out.push((before, false));
            }
            if local_lo < local_hi {
                let mut mid = frag.clone();
                mid.text = slice_chars(&frag.text, local_lo, local_hi).to_owned();
                out.push((mid, true));
            }
            if local_hi < flen {
                let mut after = frag.clone();
                after.text = slice_chars(&frag.text, local_hi, flen).to_owned();
                out.push((after, false));
            }
        }
        cursor = fend;
    }
    out
}
