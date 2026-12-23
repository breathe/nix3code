//! Property-based tests for `nc-linux`'s custom UI primitives:
//! - [`VirtualTimeline`] prefix sums, visible-window invariants, tail-follow, and scroll anchoring
//!   across tail appends AND measured-height feedback above the viewport.
//! - [`TimelineSelection`] & [`split_fragments_for_selection`] character-level cross-message drag
//!   invariants, UTF-8 safety on arbitrary Unicode, clamping, and lossless clipboard export.

use std::collections::HashSet;
use std::sync::Arc;

use nc_client::view::{ItemKindView, ItemState, ItemView, markdown};
use nc_linux::selection::{
    DocPos, StyledFragment, TimelineSelection, item_char_len, item_selectable_text, slice_chars,
    split_fragments_for_selection,
};
use nc_linux::virtual_list::{ITEM_GAP, VirtualTimeline};
use proptest::prelude::*;

fn make_item(id: usize, kind_idx: u8, text: String) -> Arc<ItemView> {
    let kind = match kind_idx % 4 {
        0 => ItemKindView::User,
        1 => ItemKindView::Assistant,
        2 => ItemKindView::Thinking,
        _ => ItemKindView::Tool,
    };
    let blocks = if kind == ItemKindView::Assistant {
        markdown(&text)
    } else {
        vec![]
    };
    Arc::new(ItemView {
        id: format!("item-{id}"),
        turn_id: "turn-1".into(),
        kind,
        state: ItemState::Done,
        text: if kind == ItemKindView::Tool {
            String::new()
        } else {
            text.clone()
        },
        blocks,
        tool_name: (kind == ItemKindView::Tool).then(|| "Edit".into()),
        tool_summary: (kind == ItemKindView::Tool).then(|| text.clone()),
        tool_input: None,
        result: (kind == ItemKindView::Tool).then_some(text),
        is_error: false,
        sender_label: None,
        can_override_guardian: false,
    })
}

#[derive(Debug, Clone)]
enum SelOp {
    DragStart(usize, usize, bool),
    DragMove(usize, usize),
    DragEnd,
    SelectItem(usize),
    ExtendItem(usize),
    Move(isize, bool),
    SelectAll,
    Clear,
    Resize(usize),
}

fn sel_op_strategy() -> impl Strategy<Value = SelOp> {
    prop_oneof![
        3 => (0usize..32, 0usize..64, any::<bool>()).prop_map(|(i, c, e)| SelOp::DragStart(i, c, e)),
        3 => (0usize..32, 0usize..64).prop_map(|(i, c)| SelOp::DragMove(i, c)),
        2 => Just(SelOp::DragEnd),
        2 => (0usize..32).prop_map(SelOp::SelectItem),
        2 => (0usize..32).prop_map(SelOp::ExtendItem),
        2 => (-4isize..=4, any::<bool>()).prop_map(|(d, e)| SelOp::Move(d, e)),
        1 => Just(SelOp::SelectAll),
        1 => Just(SelOp::Clear),
        2 => (0usize..32).prop_map(SelOp::Resize),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// Prefix sums and visible_window invariants hold for any variable-height list and scroll y.
    #[test]
    fn virtual_timeline_prefix_sums_and_visible_window_invariants(
        heights in prop::collection::vec(20.0f32..600.0, 1..200),
        viewport in 100.0f32..1200.0,
        scroll_frac in 0.0f32..=1.0,
    ) {
        let mut tl = VirtualTimeline::default();
        let pairs: Vec<(String, f32)> = heights
            .iter()
            .enumerate()
            .map(|(i, &h)| (format!("item-{i}"), h))
            .collect();
        tl.sync_raw_heights(&pairs);

        let expected_total: f32 = heights.iter().sum::<f32>()
            + ((heights.len().saturating_sub(1)) as f32) * ITEM_GAP;
        prop_assert!((tl.total_height() - expected_total).abs() < 0.5);

        let y = tl.max_scroll() * scroll_frac;
        tl.set_scroll(y, viewport);
        let (start, end, top, bottom) = tl.visible_window();

        prop_assert!(start < end);
        prop_assert!(end <= heights.len());
        prop_assert!(top >= 0.0);
        prop_assert!(bottom >= 0.0);

        let window_top = tl.offset_of(start).unwrap();
        let window_bottom = tl.offset_of(end).unwrap();
        prop_assert!(window_top <= tl.scroll_y + 0.5);
        let target_bottom = (tl.scroll_y + viewport).min(tl.total_height());
        prop_assert!(window_bottom + 0.5 >= target_bottom);

        let visible_span = window_bottom - window_top;
        prop_assert!((top + visible_span + bottom - tl.total_height()).abs() < 0.5);
    }

    /// When reading older history (`!at_bottom`), appending new items OR feeding back measured
    /// heights for items *above* the viewport keeps the anchor's screen Y position pixel-locked.
    #[test]
    fn virtual_timeline_anchor_stays_locked_under_appends_and_measured_heights(
        mut heights in prop::collection::vec(40.0f32..240.0, 40..120),
        extra in prop::collection::vec(40.0f32..240.0, 1..25),
        measured_deltas in prop::collection::vec((0usize..35, -20.0f32..180.0), 1..10),
        scroll_frac in 0.25f32..0.65,
    ) {
        let mut tl = VirtualTimeline::default();
        let to_pairs = |hs: &[f32]| -> Vec<(String, f32)> {
            hs.iter().enumerate().map(|(i, &h)| (format!("item-{i}"), h)).collect()
        };
        tl.sync_raw_heights(&to_pairs(&heights));
        let start_y = tl.max_scroll() * scroll_frac;
        tl.set_scroll(start_y, 500.0);
        prop_assume!(!tl.at_bottom);

        let anchor = tl.anchor.clone().expect("anchor captured when scrolled up");
        let anchor_idx: usize = anchor.item_id.strip_prefix("item-").unwrap().parse().unwrap();
        let screen_y_before = tl.offset_of(anchor_idx).unwrap() + anchor.offset_in_item - tl.scroll_y;

        heights.extend_from_slice(&extra);
        tl.sync_raw_heights(&to_pairs(&heights));
        prop_assert!(!tl.at_bottom);
        prop_assert_eq!(tl.anchor.as_ref(), Some(&anchor));
        let screen_y_after_append =
            tl.offset_of(anchor_idx).unwrap() + anchor.offset_in_item - tl.scroll_y;
        prop_assert!((screen_y_after_append - screen_y_before).abs() < 0.1);

        for (raw_idx, delta) in measured_deltas {
            if raw_idx >= anchor_idx {
                continue;
            }
            let new_h = (heights[raw_idx] + delta).max(20.0);
            heights[raw_idx] = new_h;
            let _ = tl.set_measured_height(raw_idx, new_h);
            let screen_y_now =
                tl.offset_of(anchor_idx).unwrap() + anchor.offset_in_item - tl.scroll_y;
            prop_assert!(
                (screen_y_now - screen_y_before).abs() < 0.5,
                "anchor drifted: before={screen_y_before}, now={screen_y_now}"
            );
        }
    }

    /// When `at_bottom == true`, appending items or growing heights keeps `scroll_y == max_scroll`.
    #[test]
    fn virtual_timeline_tail_follows_at_bottom(
        mut heights in prop::collection::vec(30.0f32..200.0, 10..60),
        extra in prop::collection::vec(30.0f32..200.0, 1..20),
        tail_growth in 10.0f32..300.0,
    ) {
        let mut tl = VirtualTimeline::default();
        let to_pairs = |hs: &[f32]| -> Vec<(String, f32)> {
            hs.iter().enumerate().map(|(i, &h)| (format!("item-{i}"), h)).collect()
        };
        tl.sync_raw_heights(&to_pairs(&heights));
        tl.jump_to_bottom();
        prop_assert!(tl.at_bottom);
        prop_assert!((tl.scroll_y - tl.max_scroll()).abs() < 0.01);

        heights.extend_from_slice(&extra);
        tl.sync_raw_heights(&to_pairs(&heights));
        prop_assert!(tl.at_bottom);
        prop_assert!((tl.scroll_y - tl.max_scroll()).abs() < 0.01);

        let last = heights.len() - 1;
        tl.set_measured_height(last, heights[last] + tail_growth);
        prop_assert!(tl.at_bottom);
        prop_assert!((tl.scroll_y - tl.max_scroll()).abs() < 0.01);
    }

    /// Splitting styled fragments for character-level highlight preserves the exact original
    /// Unicode string and marks the exact expected `[sel_lo..sel_hi)` character slice as selected.
    #[test]
    fn split_fragments_preserves_unicode_text_and_exact_selection(
        parts in prop::collection::vec("\\PC{0,25}", 1..8),
        a in 0usize..150,
        b in 0usize..150,
    ) {
        let fragments: Vec<StyledFragment> = parts.iter().map(StyledFragment::plain).collect();
        let full: String = parts.concat();
        let total_chars = full.chars().count();
        let lo = a.min(b).min(total_chars);
        let hi = a.max(b).min(total_chars);
        let range = (lo < hi).then_some((lo, hi));

        let split = split_fragments_for_selection(&fragments, range);
        let rebuilt: String = split.iter().map(|(f, _)| f.text.as_str()).collect();
        prop_assert_eq!(&rebuilt, &full);

        let highlighted: String = split
            .iter()
            .filter(|(_, is_sel)| *is_sel)
            .map(|(f, _)| f.text.as_str())
            .collect();
        let expected_sel = match range {
            Some((l, h)) => slice_chars(&full, l, h),
            None => "",
        };
        prop_assert_eq!(highlighted, expected_sel);
    }

    /// Character-level cross-message selection maintains ordered bounds, clamping, and exact
    /// UTF-8-safe text extraction across arbitrary drags, reverse drags, keyboard moves, and resizes.
    #[test]
    fn character_selection_invariants_and_export_hold_across_arbitrary_ops(
        initial_len in 0usize..18,
        ops in prop::collection::vec(sel_op_strategy(), 1..50),
        texts in prop::collection::vec("[a-zA-Z0-9 _é🦀中]{2,24}", 32),
    ) {
        let mut len = initial_len;
        let expanded = HashSet::new();
        let build_items = |n: usize| -> Vec<Arc<ItemView>> {
            (0..n)
                .map(|i| make_item(i, i as u8, texts[i % texts.len()].clone()))
                .collect()
        };
        let mut items = build_items(len);
        let mut sel = TimelineSelection::default();

        for op in ops {
            match op {
                SelOp::DragStart(i, ch, ext) => {
                    if !items.is_empty() {
                        let idx = i % items.len();
                        let max_c = item_char_len(&items[idx], false);
                        sel.start_drag(
                            DocPos {
                                item_idx: idx,
                                char_offset: ch.min(max_c),
                            },
                            ext,
                        );
                    }
                }
                SelOp::DragMove(i, ch) => {
                    if !items.is_empty() {
                        let idx = i % items.len();
                        let max_c = item_char_len(&items[idx], false);
                        sel.update_drag(DocPos {
                            item_idx: idx,
                            char_offset: ch.min(max_c),
                        });
                    }
                }
                SelOp::DragEnd => sel.end_drag(),
                SelOp::SelectItem(i) => sel.select_item(i, &items, &expanded),
                SelOp::ExtendItem(i) => sel.extend_to_item(i, &items, &expanded),
                SelOp::Move(d, ext) => {
                    let _ = sel.move_focus(d, ext, &items, &expanded);
                }
                SelOp::SelectAll => sel.select_all(&items, &expanded),
                SelOp::Clear => sel.clear(),
                SelOp::Resize(new_len) => {
                    len = new_len;
                    items = build_items(len);
                    sel.clamp(&items, &expanded);
                }
            }

            if items.is_empty() {
                prop_assert!(sel.is_empty());
                prop_assert_eq!(sel.normalized_range(), None);
            } else if let Some((lo, hi)) = sel.normalized_range() {
                prop_assert!(lo < hi);
                prop_assert!(hi.item_idx < items.len());
                prop_assert!(lo.char_offset <= item_char_len(&items[lo.item_idx], false));
                prop_assert!(hi.char_offset <= item_char_len(&items[hi.item_idx], false));

                let exported = sel.selected_text(&items, &expanded);
                if lo.item_idx == hi.item_idx {
                    let full = item_selectable_text(&items[lo.item_idx], false);
                    prop_assert_eq!(exported, slice_chars(&full, lo.char_offset, hi.char_offset));
                } else {
                    let first = item_selectable_text(&items[lo.item_idx], false);
                    let last = item_selectable_text(&items[hi.item_idx], false);
                    let expected_first = slice_chars(&first, lo.char_offset, usize::MAX);
                    let expected_last = slice_chars(&last, 0, hi.char_offset);
                    prop_assert!(exported.starts_with(expected_first));
                    prop_assert!(exported.ends_with(expected_last));
                }
            }
        }
    }
}
