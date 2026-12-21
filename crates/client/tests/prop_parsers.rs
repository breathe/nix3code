//! Property-based tests for `nc-client`'s markdown and unified-diff parsers.

use nc_client::diff::{LineKind, lines as diff_lines};
use nc_client::markdown::{BlockKind, parse as parse_md};
use proptest::prelude::*;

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
}
