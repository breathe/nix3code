//! Variable-height virtualized timeline index with prefix sums, `O(log N)` visible-window
//! lookup, measured-height layout feedback, tail-follow, and scroll-anchor preservation.

use std::collections::HashSet;
use std::sync::Arc;

use nc_client::view::{ItemKindView, ItemView, MdKind};

/// Vertical gap between timeline cards in logical pixels.
pub const ITEM_GAP: f32 = 8.0;
/// Extra items rendered above and below the viewport to avoid pop-in while scrolling.
pub const OVERSCAN: usize = 3;
/// Distance from the bottom considered "following the tail".
const BOTTOM_EPSILON: f32 = 24.0;
/// Minimum delta required before a measured layout height replaces a cached height.
const MEASURE_EPSILON: f32 = 1.0;

/// Identifies the item pinned at the top of the viewport while reading older history.
#[derive(Debug, Clone, PartialEq)]
pub struct ScrollAnchor {
    pub item_id: String,
    pub offset_in_item: f32,
}

#[derive(Debug, Clone)]
struct Slot {
    id: String,
    text_len: usize,
    expanded: bool,
    height: f32,
    measured: bool,
}

/// Prefix-sum layout index for a variable-height scrollable timeline.
#[derive(Debug, Clone)]
pub struct VirtualTimeline {
    slots: Vec<Slot>,
    /// Cumulative Y offsets; `offsets.len() == slots.len() + 1`, `offsets[0] == 0.0`.
    offsets: Vec<f32>,
    /// Current vertical scroll offset in logical pixels.
    pub scroll_y: f32,
    /// Viewport height in logical pixels.
    pub viewport_height: f32,
    /// Content width used for line-wrap estimation.
    pub content_width: f32,
    /// True when locked to the bottom so streaming and new items auto-follow.
    pub at_bottom: bool,
    /// Preserved top-of-viewport item when `!at_bottom`.
    pub anchor: Option<ScrollAnchor>,
}

impl Default for VirtualTimeline {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            offsets: vec![0.0],
            scroll_y: 0.0,
            viewport_height: 640.0,
            content_width: 820.0,
            at_bottom: true,
            anchor: None,
        }
    }
}

impl VirtualTimeline {
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    pub fn total_height(&self) -> f32 {
        *self.offsets.last().unwrap_or(&0.0)
    }

    pub fn max_scroll(&self) -> f32 {
        (self.total_height() - self.viewport_height).max(0.0)
    }

    pub fn offset_of(&self, index: usize) -> Option<f32> {
        self.offsets.get(index).copied()
    }

    pub fn height_of(&self, index: usize) -> Option<f32> {
        self.slots.get(index).map(|s| s.height)
    }

    /// Synchronize the index with the latest `items` slice and expanded tool/thinking IDs.
    /// Preserves measured heights for unchanged items, follows the tail when `at_bottom`, and
    /// preserves the viewport anchor when scrolled into history.
    pub fn sync_items(
        &mut self,
        items: &[Arc<ItemView>],
        expanded: &HashSet<String>,
        content_width: f32,
    ) {
        let width_changed = (self.content_width - content_width).abs() > 4.0;
        self.content_width = content_width.max(240.0);

        // Preserve existing measured heights by ID when content & width are unchanged.
        let mut next_slots = Vec::with_capacity(items.len());
        for (idx, item) in items.iter().enumerate() {
            let is_expanded = expanded.contains(&item.id);
            let prev = self.slots.get(idx).filter(|s| s.id == item.id);
            let slot = match prev {
                Some(old)
                    if !width_changed
                        && old.text_len == item.text.len()
                        && old.expanded == is_expanded =>
                {
                    old.clone()
                }
                _ => Slot {
                    id: item.id.clone(),
                    text_len: item.text.len(),
                    expanded: is_expanded,
                    height: estimate_item_height(item, is_expanded, self.content_width),
                    measured: false,
                },
            };
            next_slots.push(slot);
        }

        self.slots = next_slots;
        self.rebuild_offsets();
        self.reconcile_scroll();
    }

    /// Sync from raw explicit heights (useful for unit/property tests and lightweight harnesses).
    pub fn sync_raw_heights(&mut self, ids_and_heights: &[(String, f32)]) {
        self.slots = ids_and_heights
            .iter()
            .map(|(id, h)| Slot {
                id: id.clone(),
                text_len: 0,
                expanded: false,
                height: h.max(1.0),
                measured: true,
            })
            .collect();
        self.rebuild_offsets();
        self.reconcile_scroll();
    }

    /// Feed back an item's actual laid-out height from Iced's layout pass.
    /// If the item sits above the current scroll anchor, shifts `scroll_y` by the exact delta so
    /// the visible content stays pixel-locked with zero jump. Returns `true` if updated.
    pub fn set_measured_height(&mut self, index: usize, actual_height: f32) -> bool {
        let Some(slot) = self.slots.get_mut(index) else {
            return false;
        };
        let clamped = actual_height.max(1.0);
        let delta = clamped - slot.height;
        if slot.measured && delta.abs() < MEASURE_EPSILON {
            return false;
        }
        if !slot.measured && delta.abs() < MEASURE_EPSILON {
            slot.measured = true;
            return false;
        }

        slot.height = clamped;
        slot.measured = true;
        self.rebuild_offsets();

        if self.at_bottom {
            self.scroll_y = self.max_scroll();
        } else if let Some(anchor) = &self.anchor {
            if let Some(anchor_idx) = self.index_of_id(&anchor.item_id) {
                let target = self.offsets[anchor_idx] + anchor.offset_in_item;
                self.scroll_y = target.clamp(0.0, self.max_scroll());
            } else {
                self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll());
            }
        } else {
            self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll());
        }
        true
    }

    /// Update scroll position and viewport height from a `scrollable::Viewport` callback.
    pub fn set_scroll(&mut self, scroll_y: f32, viewport_height: f32) {
        self.viewport_height = viewport_height.max(1.0);
        let max_y = self.max_scroll();
        self.scroll_y = scroll_y.clamp(0.0, max_y);
        self.at_bottom = max_y <= BOTTOM_EPSILON || (max_y - self.scroll_y) <= BOTTOM_EPSILON;
        if self.at_bottom {
            self.anchor = None;
        } else {
            self.capture_anchor();
        }
    }

    /// Re-engage tail-follow and snap immediately to the bottom.
    pub fn jump_to_bottom(&mut self) {
        self.at_bottom = true;
        self.anchor = None;
        self.scroll_y = self.max_scroll();
    }

    /// Scroll so that `index` is aligned near the top of the viewport.
    pub fn scroll_to_index(&mut self, index: usize) {
        if let Some(&y) = self.offsets.get(index) {
            self.set_scroll(y, self.viewport_height);
        }
    }

    /// Return `(start_idx, end_idx_exclusive, top_spacer_px, bottom_spacer_px)` for the current
    /// viewport plus [`OVERSCAN`] items on each side. Runs in `O(log N)`.
    pub fn visible_window(&self) -> (usize, usize, f32, f32) {
        let n = self.slots.len();
        if n == 0 {
            return (0, 0, 0.0, 0.0);
        }
        let view_top = self.scroll_y.max(0.0);
        let view_bottom = view_top + self.viewport_height;

        let first = self.index_at_y(view_top);
        let last = self.index_at_y(view_bottom);

        let start = first.saturating_sub(OVERSCAN);
        let end = (last + 1 + OVERSCAN).min(n);

        let top_spacer = self.offsets[start];
        let total = self.total_height();
        let bottom_spacer = (total - self.offsets[end]).max(0.0);
        (start, end, top_spacer, bottom_spacer)
    }

    /// Binary search for the item index covering vertical coordinate `y`.
    pub fn index_at_y(&self, y: f32) -> usize {
        let n = self.slots.len();
        if n == 0 || y <= 0.0 {
            return 0;
        }
        // offsets is monotonically increasing with length n + 1.
        let pos = self.offsets.partition_point(|&off| off <= y);
        pos.saturating_sub(1).min(n - 1)
    }

    fn index_of_id(&self, id: &str) -> Option<usize> {
        self.slots.iter().position(|s| s.id == id)
    }

    fn capture_anchor(&mut self) {
        if self.slots.is_empty() {
            self.anchor = None;
            return;
        }
        let idx = self.index_at_y(self.scroll_y);
        let item_top = self.offsets[idx];
        let offset_in_item = (self.scroll_y - item_top).max(0.0);
        self.anchor = Some(ScrollAnchor {
            item_id: self.slots[idx].id.clone(),
            offset_in_item,
        });
    }

    fn rebuild_offsets(&mut self) {
        self.offsets.clear();
        self.offsets.reserve(self.slots.len() + 1);
        let mut y = 0.0_f32;
        self.offsets.push(y);
        for (i, slot) in self.slots.iter().enumerate() {
            y += slot.height;
            if i + 1 < self.slots.len() {
                y += ITEM_GAP;
            }
            self.offsets.push(y);
        }
    }

    fn reconcile_scroll(&mut self) {
        let max_y = self.max_scroll();
        if self.at_bottom {
            self.scroll_y = max_y;
            self.anchor = None;
        } else if let Some(anchor) = &self.anchor {
            if let Some(idx) = self.index_of_id(&anchor.item_id) {
                let target = self.offsets[idx] + anchor.offset_in_item;
                self.scroll_y = target.clamp(0.0, max_y);
            } else {
                self.scroll_y = self.scroll_y.clamp(0.0, max_y);
                self.capture_anchor();
            }
        } else {
            self.scroll_y = self.scroll_y.clamp(0.0, max_y);
        }
    }
}

/// Deterministic initial height estimate in logical pixels before Iced's layout pass reports the
/// exact measured height via [`crate::measure::MeasureHeight`].
pub fn estimate_item_height(item: &ItemView, expanded: bool, content_width: f32) -> f32 {
    let chars_per_line = ((content_width - 40.0).max(160.0) / 7.8) as usize;
    let wrap_lines = |text: &str| -> usize {
        text.lines()
            .map(|l| (l.chars().count() / chars_per_line.max(1)) + 1)
            .sum::<usize>()
            .max(1)
    };

    match item.kind {
        ItemKindView::User => 34.0 + (wrap_lines(&item.text) as f32) * 20.0,
        ItemKindView::Thinking => {
            if expanded {
                40.0 + (wrap_lines(&item.text) as f32) * 18.0
            } else {
                42.0
            }
        }
        ItemKindView::Tool => {
            let mut h = 48.0;
            if expanded {
                if let Some(inp) = &item.tool_input {
                    h += 24.0 + (inp.lines().count().min(30) as f32) * 16.0;
                }
                if let Some(res) = &item.result {
                    h += 24.0 + (res.lines().count().min(40) as f32) * 16.0;
                }
            }
            h
        }
        ItemKindView::Assistant => {
            if item.blocks.is_empty() {
                return 34.0 + (wrap_lines(&item.text) as f32) * 20.0;
            }
            let mut h = 32.0;
            for b in &item.blocks {
                h += match &b.kind {
                    MdKind::Heading { .. } => 30.0,
                    MdKind::Rule => 16.0,
                    MdKind::Code { .. } => 28.0 + (b.code.lines().count().max(1) as f32) * 17.0,
                    MdKind::Table { columns } => {
                        let cols = (*columns as usize).max(1);
                        let rows = b.cells.len().div_ceil(cols).max(1);
                        16.0 + (rows as f32) * 24.0
                    }
                    MdKind::Paragraph | MdKind::ListItem { .. } => {
                        let chars: usize = b.spans.iter().map(|s| s.text.chars().count()).sum();
                        let lines = (chars / chars_per_line.max(1)) + 1;
                        10.0 + (lines as f32) * 20.0
                    }
                };
            }
            h
        }
    }
}
