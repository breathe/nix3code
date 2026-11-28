//! Markdown for assistant text, parsed once here so every app draws the same thing.
//!
//! The result is a flat list of blocks, each with its nesting depth, so native views can lay
//! them out with a plain loop: no recursive view types. Streaming text is re-parsed whole on
//! each change; an unfinished construct (an unclosed code fence) simply runs to the end.

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockKind {
    Paragraph,
    Heading {
        level: u8,
    },
    Code {
        language: Option<String>,
    },
    /// `marker` is "•" or "1.", "2.", …
    ListItem {
        marker: String,
    },
    Rule,
    /// The cells are in `cells`, row by row, the header row first.
    Table {
        columns: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub kind: BlockKind,
    /// List nesting (list items and the paragraphs inside them).
    pub depth: u32,
    /// Inside a block quote.
    pub quoted: bool,
    /// The text of everything but code blocks.
    pub spans: Vec<Span>,
    /// The text of a code block.
    pub code: String,
    /// A table's cells.
    pub cells: Vec<Vec<Span>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Span {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
    pub strike: bool,
    pub link: Option<String>,
}

#[derive(Default)]
struct Style {
    bold: u32,
    italic: u32,
    strike: u32,
    link: Vec<String>,
}

pub fn parse(text: &str) -> Vec<Block> {
    let opts = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS;
    let mut out: Vec<Block> = vec![];
    let mut open: Option<Block> = None;
    let mut style = Style::default();
    // One entry per open list: the next number, or None for bullets.
    let mut lists: Vec<Option<u64>> = vec![];
    let mut pending_marker: Option<String> = None;
    let mut quotes = 0u32;
    let mut in_code = false;

    let depth = |lists: &Vec<Option<u64>>| lists.len().saturating_sub(1) as u32;
    let new_block = |kind: BlockKind, lists: &Vec<Option<u64>>, quotes: u32| Block {
        kind,
        depth: depth(lists),
        quoted: quotes > 0,
        spans: vec![],
        code: String::new(),
        cells: vec![],
    };
    let flush = |open: &mut Option<Block>, out: &mut Vec<Block>| {
        if let Some(b) = open.take()
            && (!b.spans.is_empty()
                || !b.code.is_empty()
                || !b.cells.is_empty()
                || matches!(b.kind, BlockKind::Rule | BlockKind::Code { .. }))
        {
            out.push(b);
        }
    };

    for event in Parser::new_ext(text, opts) {
        match event {
            Event::Start(Tag::Paragraph) => {
                if open.as_ref().is_some_and(|b| {
                    !matches!(b.kind, BlockKind::ListItem { .. }) || !b.spans.is_empty()
                }) {
                    flush(&mut open, &mut out);
                }
                if open.is_none() {
                    let kind = match pending_marker.take() {
                        Some(marker) => BlockKind::ListItem { marker },
                        None => BlockKind::Paragraph,
                    };
                    open = Some(new_block(kind, &lists, quotes));
                }
            }
            Event::Start(Tag::Heading { level, .. }) => {
                flush(&mut open, &mut out);
                let level = match level {
                    HeadingLevel::H1 => 1,
                    HeadingLevel::H2 => 2,
                    HeadingLevel::H3 => 3,
                    HeadingLevel::H4 => 4,
                    HeadingLevel::H5 => 5,
                    HeadingLevel::H6 => 6,
                };
                open = Some(new_block(BlockKind::Heading { level }, &lists, quotes));
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                flush(&mut open, &mut out);
                let language = match kind {
                    CodeBlockKind::Fenced(l) if !l.is_empty() => {
                        Some(l.split_whitespace().next().unwrap_or_default().to_owned())
                    }
                    _ => None,
                };
                open = Some(new_block(BlockKind::Code { language }, &lists, quotes));
                in_code = true;
            }
            Event::End(TagEnd::CodeBlock) => {
                in_code = false;
                if let Some(b) = &mut open
                    && b.code.ends_with('\n')
                {
                    b.code.pop();
                }
                flush(&mut open, &mut out);
            }
            Event::Start(Tag::List(start)) => {
                flush(&mut open, &mut out);
                lists.push(start);
            }
            Event::End(TagEnd::List(_)) => {
                flush(&mut open, &mut out);
                lists.pop();
            }
            Event::Start(Tag::Item) => {
                flush(&mut open, &mut out);
                let marker = match lists.last_mut() {
                    Some(Some(n)) => {
                        let m = format!("{n}.");
                        *n += 1;
                        m
                    }
                    _ => "•".to_owned(),
                };
                // Tight lists put text straight in the item, with no paragraph.
                open = Some(new_block(
                    BlockKind::ListItem {
                        marker: marker.clone(),
                    },
                    &lists,
                    quotes,
                ));
                pending_marker = None;
            }
            Event::End(TagEnd::Item) => flush(&mut open, &mut out),
            Event::Start(Tag::BlockQuote(_)) => {
                flush(&mut open, &mut out);
                quotes += 1;
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                flush(&mut open, &mut out);
                quotes = quotes.saturating_sub(1);
            }
            Event::End(TagEnd::Paragraph | TagEnd::Heading(_)) => flush(&mut open, &mut out),
            Event::Start(Tag::Table(alignments)) => {
                flush(&mut open, &mut out);
                let columns = alignments.len() as u32;
                open = Some(new_block(BlockKind::Table { columns }, &lists, quotes));
            }
            Event::Start(Tag::TableCell) => {
                if let Some(b) = &mut open {
                    b.cells.push(vec![]);
                }
            }
            Event::End(TagEnd::Table) => flush(&mut open, &mut out),
            Event::Start(Tag::Strong) => style.bold += 1,
            Event::End(TagEnd::Strong) => style.bold -= 1,
            Event::Start(Tag::Emphasis) => style.italic += 1,
            Event::End(TagEnd::Emphasis) => style.italic -= 1,
            Event::Start(Tag::Strikethrough) => style.strike += 1,
            Event::End(TagEnd::Strikethrough) => style.strike -= 1,
            Event::Start(Tag::Link { dest_url, .. }) => style.link.push(dest_url.into_string()),
            Event::End(TagEnd::Link) => {
                style.link.pop();
            }
            Event::Text(t) => {
                if in_code {
                    if let Some(b) = &mut open {
                        b.code.push_str(&t);
                    }
                } else {
                    if open.is_none() {
                        open = Some(new_block(BlockKind::Paragraph, &lists, quotes));
                    }
                    push(&mut open, &style, &t, false);
                }
            }
            Event::Code(t) => {
                if open.is_none() {
                    open = Some(new_block(BlockKind::Paragraph, &lists, quotes));
                }
                push(&mut open, &style, &t, true);
            }
            Event::SoftBreak => push(&mut open, &style, " ", false),
            Event::HardBreak => push(&mut open, &style, "\n", false),
            Event::Rule => {
                flush(&mut open, &mut out);
                out.push(new_block(BlockKind::Rule, &lists, quotes));
            }
            Event::TaskListMarker(done) => {
                push(&mut open, &style, if done { "☑ " } else { "☐ " }, false)
            }
            Event::Html(t) | Event::InlineHtml(t) => push(&mut open, &style, &t, false),
            _ => {}
        }
    }
    flush(&mut open, &mut out);
    out
}

/// Append text in the current style, merging with the last span when the style matches.
fn push(open: &mut Option<Block>, style: &Style, text: &str, code: bool) {
    let Some(b) = open else { return };
    let span = Span {
        text: text.to_owned(),
        bold: style.bold > 0,
        italic: style.italic > 0,
        code,
        strike: style.strike > 0,
        link: style.link.last().cloned(),
    };
    // In a table, text belongs to the cell being read.
    let spans = match b.cells.last_mut() {
        Some(cell) => cell,
        None => &mut b.spans,
    };
    match spans.last_mut() {
        Some(last)
            if Span {
                text: String::new(),
                ..last.clone()
            } == Span {
                text: String::new(),
                ..span.clone()
            } =>
        {
            last.text.push_str(text)
        }
        _ => spans.push(span),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(b: &Block) -> String {
        b.spans.iter().map(|s| s.text.as_str()).collect()
    }

    #[test]
    fn paragraphs_headings_and_inline_styles() {
        let b = parse(
            "# Title\n\nSome **bold** and *it* and `code` and [a link](https://x.y).\nNext line.",
        );
        assert_eq!(b[0].kind, BlockKind::Heading { level: 1 });
        assert_eq!(texts(&b[0]), "Title");
        assert_eq!(
            texts(&b[1]),
            "Some bold and it and code and a link. Next line."
        );
        let bold = b[1].spans.iter().find(|s| s.text == "bold").unwrap();
        assert!(bold.bold && !bold.italic);
        assert!(b[1].spans.iter().find(|s| s.text == "code").unwrap().code);
        assert_eq!(
            b[1].spans
                .iter()
                .find(|s| s.text == "a link")
                .unwrap()
                .link
                .as_deref(),
            Some("https://x.y")
        );
    }

    #[test]
    fn code_blocks_keep_their_language_and_text() {
        let b = parse("Run:\n\n```rust title=x\nfn main() {}\n```\n");
        assert_eq!(
            b[1].kind,
            BlockKind::Code {
                language: Some("rust".into())
            }
        );
        assert_eq!(b[1].code, "fn main() {}");
    }

    #[test]
    fn an_unclosed_fence_while_streaming_runs_to_the_end() {
        let b = parse("```sh\nls -la\necho");
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].code, "ls -la\necho");
    }

    #[test]
    fn lists_tight_loose_ordered_and_nested() {
        let b = parse("- one\n- two\n  1. a\n  2. b\n\n3. three\n\n4. four\n");
        let shape: Vec<_> = b
            .iter()
            .map(|x| match &x.kind {
                BlockKind::ListItem { marker } => (marker.clone(), x.depth, texts(x)),
                other => (format!("{other:?}"), x.depth, texts(x)),
            })
            .collect();
        assert_eq!(
            shape,
            [
                ("•".into(), 0, "one".into()),
                ("•".into(), 0, "two".into()),
                ("1.".into(), 1, "a".into()),
                ("2.".into(), 1, "b".into()),
                ("3.".into(), 0, "three".into()),
                ("4.".into(), 0, "four".into()),
            ]
        );
    }

    #[test]
    fn quotes_rules_and_tables() {
        let b = parse("> quoted\n\n---\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\nafter");
        assert!(b[0].quoted);
        assert_eq!(b[1].kind, BlockKind::Rule);
        assert_eq!(b[2].kind, BlockKind::Table { columns: 2 });
        let cells: Vec<String> = b[2]
            .cells
            .iter()
            .map(|c| c.iter().map(|s| s.text.as_str()).collect())
            .collect();
        assert_eq!(cells, ["a", "b", "1", "2"]);
        assert_eq!(
            texts(&b[3]),
            "after",
            "text after a table is not part of it"
        );
        assert_eq!(b.len(), 4);
    }
}
