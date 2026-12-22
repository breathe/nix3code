//! Property-based tests for `nc-client`'s markdown, unified-diff, terminal, and view-cache logic.

use std::collections::HashMap;
use std::sync::Arc;

use nc_client::diff::{LineKind, lines as diff_lines};
use nc_client::markdown::{BlockKind, parse as parse_md};
use nc_client::view::{ItemViewCache, thread_view, thread_view_cached};
use nc_protocol::{
    Event, ItemKind, ItemStatus, Outcome, Stored, Thread, ThreadDetail, ThreadStatus, ToolCall,
};
use proptest::prelude::*;
use serde_json::json;

fn md_fragment() -> impl Strategy<Value = String> {
    prop_oneof![
        "[a-zA-Z0-9 *`~_\\[\\]()>#|\\-\n]{0,60}",
        Just("# Heading\n\n".into()),
        Just("```rust\nfn main() {}\n```\n".into()),
        Just("- item one\n  - nested\n1. ordered\n".into()),
        Just("| a | b |\n|---|---|\n| 1 | 2 |\n".into()),
        Just("> quoted **bold** *italic* ~~strike~~ [link](https://example.com)\n".into()),
        Just("---\n".into()),
    ]
}

#[derive(Debug, Clone)]
enum DiffOp {
    Context(String),
    Added(String),
    Removed(String),
}

fn diff_op_strategy() -> impl Strategy<Value = DiffOp> {
    let text = "[a-zA-Z0-9 _;=()]{0,30}";
    prop_oneof![
        text.prop_map(DiffOp::Context),
        text.prop_map(DiffOp::Added),
        text.prop_map(DiffOp::Removed),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// Arbitrary Unicode text never panics the markdown parser, and structural invariants hold.
    #[test]
    fn markdown_never_panics_on_arbitrary_input(s in "\\PC{0,200}") {
        let blocks = parse_md(&s);
        for b in &blocks {
            if let BlockKind::Heading { level } = b.kind {
                prop_assert!((1..=6).contains(&level));
            }
            if matches!(b.kind, BlockKind::Paragraph) {
                prop_assert!(!b.spans.is_empty());
            }
        }
    }

    /// Streaming markdown: parsing every UTF-8 prefix of a generated document never panics.
    #[test]
    fn markdown_streaming_prefixes_never_panic(parts in prop::collection::vec(md_fragment(), 1..8)) {
        let doc = parts.concat();
        for (idx, _) in doc.char_indices() {
            let _ = parse_md(&doc[..idx]);
        }
        let _ = parse_md(&doc);
    }

    /// Arbitrary input (including huge hunk numbers like `u32::MAX`) never panics the diff parser.
    #[test]
    fn diff_never_panics_on_arbitrary_or_adversarial_input(
        s in prop_oneof![
            "\\PC{0,200}",
            Just("@@ -4294967295,2 +4294967295,2 @@\n a\n-b\n+c\n+d\n".into()),
            Just("diff --git a/x b/x\nBinary files a/x and b/x differ\n".into()),
        ]
    ) {
        let parsed = diff_lines(&s);
        for l in &parsed {
            match l.kind {
                LineKind::Hunk | LineKind::Note => {
                    prop_assert_eq!(l.old, None);
                    prop_assert_eq!(l.new, None);
                }
                LineKind::Added => {
                    prop_assert_eq!(l.old, None);
                    prop_assert!(l.new.is_some());
                }
                LineKind::Removed => {
                    prop_assert!(l.old.is_some());
                    prop_assert_eq!(l.new, None);
                }
                LineKind::Context => {
                    prop_assert!(l.old.is_some());
                    prop_assert!(l.new.is_some());
                }
            }
        }
    }

    /// Valid unified diffs produce exact, monotonically increasing old/new line numbers per hunk.
    #[test]
    fn diff_line_numbers_match_hunk_operations(
        old_start in 1u32..500,
        new_start in 1u32..500,
        ops in prop::collection::vec(diff_op_strategy(), 1..40),
    ) {
        let mut patch = format!(
            "diff --git a/f.rs b/f.rs\n--- a/f.rs\n+++ b/f.rs\n@@ -{old_start},1 +{new_start},1 @@\n"
        );
        for op in &ops {
            match op {
                DiffOp::Context(t) => { patch.push(' '); patch.push_str(t); patch.push('\n'); }
                DiffOp::Added(t) => { patch.push('+'); patch.push_str(t); patch.push('\n'); }
                DiffOp::Removed(t) => { patch.push('-'); patch.push_str(t); patch.push('\n'); }
            }
        }
        let parsed = diff_lines(&patch);
        prop_assert_eq!(parsed.len(), 1 + ops.len());
        prop_assert_eq!(parsed[0].kind, LineKind::Hunk);

        let mut expected_old = old_start;
        let mut expected_new = new_start;
        for (line, op) in parsed[1..].iter().zip(&ops) {
            match op {
                DiffOp::Context(t) => {
                    prop_assert_eq!(line.kind, LineKind::Context);
                    prop_assert_eq!(&line.text, t);
                    prop_assert_eq!(line.old, Some(expected_old));
                    prop_assert_eq!(line.new, Some(expected_new));
                    expected_old += 1;
                    expected_new += 1;
                }
                DiffOp::Added(t) => {
                    prop_assert_eq!(line.kind, LineKind::Added);
                    prop_assert_eq!(&line.text, t);
                    prop_assert_eq!(line.old, None);
                    prop_assert_eq!(line.new, Some(expected_new));
                    expected_new += 1;
                }
                DiffOp::Removed(t) => {
                    prop_assert_eq!(line.kind, LineKind::Removed);
                    prop_assert_eq!(&line.text, t);
                    prop_assert_eq!(line.old, Some(expected_old));
                    prop_assert_eq!(line.new, None);
                    expected_old += 1;
                }
            }
        }
    }

    /// Arbitrary PTY bytes (including malformed escapes and binary noise) never panic
    /// `term::render_plain` and never leak raw ESC / NUL / BEL / BS control bytes.
    #[test]
    fn terminal_renderer_handles_arbitrary_bytes(bytes in prop::collection::vec(any::<u8>(), 0..512)) {
        let rendered = nc_client::term::render_plain(&bytes);
        prop_assert!(!rendered.contains('\x1b'));
        prop_assert!(!rendered.contains('\0'));
        prop_assert!(!rendered.contains('\x07'));
        prop_assert!(!rendered.contains('\x08'));
    }

    /// Cached thread view must be byte-for-byte identical to a fresh uncached `thread_view`
    /// after every event, streaming delta, tool result, and snapshot reset, while reusing
    /// finalized `Arc<ItemView>` pointers across subsequent streaming ticks.
    #[test]
    fn item_view_cache_matches_uncached_across_arbitrary_streams(
        steps in prop::collection::vec(cache_step_strategy(), 1..40),
    ) {
        let mut detail = ThreadDetail {
            thread: Thread {
                id: "t1".into(),
                project_id: "p1".into(),
                account_id: "a1".into(),
                model: "claude-sonnet".into(),
                permission_mode: "default".into(),
                title: "Cache prop".into(),
                provider_session_id: "s1".into(),
                add_dirs: vec![],
                worktree: None,
                parent_thread_id: None,
                status: ThreadStatus::Idle,
                active_turn_id: None,
                pending_requests: 0,
                pinned: false,
                archived: false,
                last_seq: 0,
                created_at: 0,
                updated_at: 0,
            },
            turns: vec![],
            items: vec![],
            requests: vec![],
            queued: vec![],
        };
        let mut live: HashMap<String, String> = HashMap::new();
        let mut cache = ItemViewCache::default();
        let mut seq = 0u64;
        let mut next_item = 0usize;
        let mut current_turn: Option<String> = None;
        let mut active_item: Option<String> = None;
        let mut last_tool: Option<String> = None;

        for step in steps {
            match step {
                CacheStep::StartTurn => {
                    seq += 1;
                    let turn_id = format!("turn-{seq}");
                    let ev = Event::TurnStarted {
                        thread_id: "t1".into(),
                        turn_id: turn_id.clone(),
                        origin: None,
                        continues: None,
                        sender: None,
                    };
                    detail.apply(&Stored { seq, at: seq as i64, event: ev.clone() });
                    cache.apply_event(&ev);
                    current_turn = Some(turn_id);
                }
                CacheStep::StartItem(kind_idx, text) => {
                    let Some(turn_id) = current_turn.clone() else { continue };
                    seq += 1;
                    next_item += 1;
                    let item_id = format!("item-{next_item}");
                    let (kind, tool) = match kind_idx % 4 {
                        0 => (ItemKind::UserText, None),
                        1 => (ItemKind::AssistantText, None),
                        2 => (ItemKind::Thinking, None),
                        _ => (
                            ItemKind::ToolCall,
                            Some(ToolCall {
                                tool_use_id: format!("call-{next_item}"),
                                name: "Bash".into(),
                                input: json!({ "command": text }),
                            }),
                        ),
                    };
                    if kind == ItemKind::ToolCall {
                        last_tool = Some(item_id.clone());
                    }
                    let ev = Event::ItemStarted {
                        thread_id: "t1".into(),
                        turn_id,
                        item_id: item_id.clone(),
                        kind,
                        text: if kind == ItemKind::ToolCall { String::new() } else { text },
                        tool,
                        sender: None,
                    };
                    detail.apply(&Stored { seq, at: seq as i64, event: ev.clone() });
                    cache.apply_event(&ev);
                    active_item = Some(item_id);
                }
                CacheStep::Delta(chunk) => {
                    if let Some(id) = &active_item {
                        live.entry(id.clone()).or_default().push_str(&chunk);
                    }
                }
                CacheStep::AppendLogged(chunk) => {
                    if let Some(id) = active_item.clone() {
                        seq += 1;
                        let ev = Event::ItemTextAppended {
                            thread_id: "t1".into(),
                            item_id: id.clone(),
                            text: chunk.clone(),
                        };
                        detail.apply(&Stored { seq, at: seq as i64, event: ev.clone() });
                        cache.apply_event(&ev);
                        if let Some(l) = live.get_mut(&id) {
                            *l = l.strip_prefix(chunk.as_str()).map(str::to_owned).unwrap_or_default();
                        }
                    }
                }
                CacheStep::FinishItem(aborted, final_text) => {
                    if let Some(id) = active_item.take() {
                        seq += 1;
                        let ev = Event::ItemFinished {
                            thread_id: "t1".into(),
                            item_id: id.clone(),
                            text: final_text,
                            tool_input: None,
                            aborted,
                        };
                        detail.apply(&Stored { seq, at: seq as i64, event: ev.clone() });
                        cache.apply_event(&ev);
                        live.remove(&id);
                    }
                }
                CacheStep::ToolResult(output, is_error) => {
                    if let Some(id) = last_tool.clone() {
                        seq += 1;
                        let ev = Event::ToolResultRecorded {
                            thread_id: "t1".into(),
                            item_id: id,
                            content: json!(output),
                            is_error,
                        };
                        detail.apply(&Stored { seq, at: seq as i64, event: ev.clone() });
                        cache.apply_event(&ev);
                    }
                }
                CacheStep::EndTurn => {
                    if let Some(turn_id) = current_turn.take() {
                        seq += 1;
                        let ev = Event::TurnEnded {
                            thread_id: "t1".into(),
                            turn_id,
                            outcome: Outcome::Completed,
                            error: None,
                            cause: None,
                            cost_usd: None,
                        };
                        detail.apply(&Stored { seq, at: seq as i64, event: ev.clone() });
                        cache.apply_event(&ev);
                        live.clear();
                        active_item = None;
                    }
                }
                CacheStep::ClearSnapshot => {
                    live.clear();
                    cache.clear();
                }
            }

            let cached_a = thread_view_cached(&detail, &live, &mut cache, None, "h1", "host", None);
            let cached_b = thread_view_cached(&detail, &live, &mut cache, None, "h1", "host", None);

            // Build reference uncached ThreadDetail with live suffixes folded in
            let mut ref_detail = detail.clone();
            for item in ref_detail.items.iter_mut().filter(|i| i.status == ItemStatus::Streaming) {
                if let Some(extra) = live.get(&item.id) {
                    item.text.push_str(extra);
                }
            }
            let expected = thread_view(ref_detail, None, "h1", "host", None);

            prop_assert_eq!(cached_a.to_thread_view(), expected);
            // Finalized items reuse the exact same Arc allocation across reads.
            for ((item, a), b) in detail.items.iter().zip(&cached_a.items).zip(&cached_b.items) {
                if item.status != ItemStatus::Streaming && !live.get(&item.id).is_some_and(|s| !s.is_empty()) {
                    prop_assert!(Arc::ptr_eq(a, b));
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
enum CacheStep {
    StartTurn,
    StartItem(u8, String),
    Delta(String),
    AppendLogged(String),
    FinishItem(bool, Option<String>),
    ToolResult(String, bool),
    EndTurn,
    ClearSnapshot,
}

fn cache_step_strategy() -> impl Strategy<Value = CacheStep> {
    prop_oneof![
        2 => Just(CacheStep::StartTurn),
        4 => (any::<u8>(), md_fragment()).prop_map(|(k, s)| CacheStep::StartItem(k, s)),
        4 => md_fragment().prop_map(CacheStep::Delta),
        3 => md_fragment().prop_map(CacheStep::AppendLogged),
        3 => (any::<bool>(), prop::option::of(md_fragment())).prop_map(|(a, t)| CacheStep::FinishItem(a, t)),
        2 => ("[a-zA-Z0-9 \n]{0,40}", any::<bool>()).prop_map(|(s, e)| CacheStep::ToolResult(s, e)),
        1 => Just(CacheStep::EndTurn),
        1 => Just(CacheStep::ClearSnapshot),
    ]
}
