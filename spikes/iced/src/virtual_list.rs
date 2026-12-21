//! Bespoke variable-height virtualized list state for Iced's `scrollable`.
//!
//! Iced 0.14 does not ship a built-in variable-height virtualized list widget. This module
//! implements a prefix-sum viewport window (`O(log N)` visible-range lookup, `O(visible)` widget
//! tree construction) with explicit tail-follow and stable scroll-anchor preservation when
//! streaming updates or older item expansions change total content height.

use std::collections::{HashMap, HashSet};

use nc_client::view::{ItemKindView, ItemView, MdKind};

/// Pixel threshold within which the user is considered "at the bottom" for tail-follow.
pub const TAIL_FOLLOW_SLOP: f32 = 36.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderMode {
    Virtualized,
    Naive,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ScrollAnchor {
    pub item_id: String,
    pub offset_in_item: f32,
}

/// Manages variable-height item measurements/estimates, prefix sums, visible range,
/// tail-follow, and scroll anchoring for a timeline.
#[derive(Debug, Clone)]
pub struct VirtualTimeline {
    /// Cached height for each item index.
    heights: Vec<f32>,
    /// `offsets[i]` is the Y coordinate of item `i`; `offsets[len]` is total content height.
    offsets: Vec<f32>,
    /// Optional exact overrides (e.g. from actual measured heights).
    measured: HashMap<String, f32>,
    /// Current scroll offset in logical pixels from top.
    pub scroll_y: f32,
    /// Current viewport height in logical pixels.
    pub viewport_height: f32,
    /// True when the viewport is pinned to the bottom (auto-follows streaming updates).
    pub at_bottom: bool,
    /// Item currently anchored at the top of the viewport while reading older content.
    pub anchor: Option<ScrollAnchor>,
    /// Extra items rendered above and below the visible viewport to smooth scrolling.
    pub overscan: usize,
    /// Vertical gap between timeline rows.
    pub spacing: f32,
}

impl Default for VirtualTimeline {
    fn default() -> Self {
        Self::new(720.0)
    }
}

impl VirtualTimeline {
    pub fn new(viewport_height: f32) -> Self {
        Self {
            heights: Vec::new(),
            offsets: vec![0.0],
            measured: HashMap::new(),
            scroll_y: 0.0,
            viewport_height,
            at_bottom: true,
            anchor: None,
            overscan: 6,
            spacing: 10.0,
        }
    }

    pub fn total_height(&self) -> f32 {
        *self.offsets.last().unwrap_or(&0.0)
    }

    pub fn max_scroll(&self) -> f32 {
        (self.total_height() - self.viewport_height).max(0.0)
    }

    /// Recompute prefix sums from `items` and `expanded` tool/thinking cards, preserving either
    /// tail-follow (when `at_bottom`) or the exact anchored item position (when reading history).
    pub fn sync(&mut self, items: &[ItemView], expanded: &HashSet<String>, width: f32) {
        let prev_anchor = if self.at_bottom {
            None
        } else {
            self.anchor.clone()
        };

        self.heights.clear();
        self.heights.reserve(items.len());
        self.offsets.clear();
        self.offsets.reserve(items.len() + 1);
        let mut y = 0.0f32;
        self.offsets.push(0.0);

        for item in items {
            let h =
                self.measured.get(&item.id).copied().unwrap_or_else(|| {
                    estimate_item_height(item, expanded.contains(&item.id), width)
                });
            self.heights.push(h);
            y += h + self.spacing;
            self.offsets.push(y);
        }

        if self.at_bottom {
            self.scroll_y = self.max_scroll();
            self.anchor = None;
        } else if let Some(anchor) = prev_anchor {
            if let Some(idx) = items.iter().position(|it| it.id == anchor.item_id) {
                self.scroll_y =
                    (self.offsets[idx] + anchor.offset_in_item).clamp(0.0, self.max_scroll());
                self.anchor = Some(anchor);
            } else {
                self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll());
                self.capture_anchor(items);
            }
        } else {
            self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll());
            self.capture_anchor(items);
        }
    }

    /// Update scroll position from user scroll/keyboard interaction.
    pub fn set_scroll(&mut self, y: f32, viewport_height: f32, items: &[ItemView]) {
        self.viewport_height = viewport_height.max(1.0);
        let max_y = self.max_scroll();
        self.scroll_y = y.clamp(0.0, max_y);
        self.at_bottom = max_y - self.scroll_y <= TAIL_FOLLOW_SLOP;
        if self.at_bottom {
            self.anchor = None;
        } else {
            self.capture_anchor(items);
        }
    }

    /// Jump directly to bottom and re-enable tail-follow.
    pub fn scroll_to_bottom(&mut self) {
        self.at_bottom = true;
        self.anchor = None;
        self.scroll_y = self.max_scroll();
    }

    /// Jump directly to top and anchor on item 0.
    pub fn scroll_to_top(&mut self, items: &[ItemView]) {
        self.set_scroll(0.0, self.viewport_height, items);
    }

    /// Ensure `index` is visible inside the viewport.
    pub fn ensure_visible(&mut self, index: usize, items: &[ItemView]) {
        if index >= self.heights.len() {
            return;
        }
        let top = self.offsets[index];
        let bottom = top + self.heights[index];
        if top < self.scroll_y {
            self.set_scroll(top, self.viewport_height, items);
        } else if bottom > self.scroll_y + self.viewport_height {
            self.set_scroll(bottom - self.viewport_height, self.viewport_height, items);
        }
    }

    /// O(log N) visible range `(start, end, top_spacer_px, bottom_spacer_px)`.
    pub fn visible_window(&self) -> (usize, usize, f32, f32) {
        let n = self.heights.len();
        if n == 0 {
            return (0, 0, 0.0, 0.0);
        }
        let view_top = self.scroll_y;
        let view_bottom = self.scroll_y + self.viewport_height;

        let first = self
            .offsets
            .partition_point(|&off| off <= view_top)
            .saturating_sub(1)
            .min(n - 1);
        let last = self
            .offsets
            .partition_point(|&off| off < view_bottom)
            .min(n);

        let start = first.saturating_sub(self.overscan);
        let end = (last + self.overscan).min(n);
        let top_spacer = self.offsets[start];
        let bottom_spacer = (self.total_height() - self.offsets[end]).max(0.0);
        (start, end, top_spacer, bottom_spacer)
    }

    /// Index of the first item intersecting `scroll_y`.
    pub fn first_visible_index(&self) -> usize {
        if self.heights.is_empty() {
            return 0;
        }
        self.offsets
            .partition_point(|&off| off <= self.scroll_y)
            .saturating_sub(1)
            .min(self.heights.len() - 1)
    }

    fn capture_anchor(&mut self, items: &[ItemView]) {
        if items.is_empty() || self.heights.is_empty() {
            self.anchor = None;
            return;
        }
        let idx = self.first_visible_index().min(items.len() - 1);
        self.anchor = Some(ScrollAnchor {
            item_id: items[idx].id.clone(),
            offset_in_item: (self.scroll_y - self.offsets[idx]).max(0.0),
        });
    }
}

/// Deterministic variable-height estimate for one `ItemView` at logical width `width`.
pub fn estimate_item_height(item: &ItemView, expanded: bool, width: f32) -> f32 {
    let chars_per_line = ((width - 64.0).max(240.0) / 7.5).max(32.0);
    let wrap_lines = |text: &str| -> f32 {
        text.lines()
            .map(|l| {
                ((l.chars().count() as f32) / chars_per_line)
                    .ceil()
                    .max(1.0)
            })
            .sum::<f32>()
            .max(1.0)
    };

    match item.kind {
        ItemKindView::User => 24.0 + wrap_lines(&item.text) * 20.0,
        ItemKindView::Thinking => {
            if expanded {
                34.0 + wrap_lines(&item.text) * 18.0
            } else {
                32.0
            }
        }
        ItemKindView::Tool => {
            if !expanded {
                38.0
            } else {
                let mut h = 44.0;
                if let Some(input) = &item.tool_input {
                    h += 16.0 + input.lines().count().min(12) as f32 * 16.0;
                }
                if let Some(res) = &item.result {
                    h += 16.0 + res.lines().count().min(24) as f32 * 16.0;
                }
                h
            }
        }
        ItemKindView::Assistant => {
            if item.blocks.is_empty() {
                return 24.0 + wrap_lines(&item.text) * 20.0;
            }
            let mut h = 16.0;
            for b in &item.blocks {
                match &b.kind {
                    MdKind::Heading { .. } => h += 32.0,
                    MdKind::Code { .. } => {
                        h += 24.0 + b.code.lines().count().max(1) as f32 * 17.0;
                    }
                    MdKind::Rule => h += 14.0,
                    MdKind::Table { .. } => {
                        h += 14.0 + b.cells.len().max(1) as f32 * 24.0;
                    }
                    MdKind::Paragraph | MdKind::ListItem { .. } => {
                        let chars: usize = b.spans.iter().map(|s| s.text.chars().count()).sum();
                        let lines = ((chars as f32) / chars_per_line).ceil().max(1.0);
                        h += 8.0 + lines * 20.0;
                    }
                }
            }
            h
        }
    }
}
