//! A file's unified diff as lines to draw: each with its kind and its numbers in the old and
//! new file.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    /// `@@ -a,b +c,d @@`: where the lines below are.
    Hunk,
    Context,
    Added,
    Removed,
    /// Something git says about the file rather than a line of it: a binary file, no
    /// newline at the end.
    Note,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub kind: LineKind,
    /// Without its leading `+`, `-` or space.
    pub text: String,
    pub old: Option<u32>,
    pub new: Option<u32>,
}

/// The lines of one file's patch, from its `diff --git` line. The header lines before the
/// first hunk are left out, but what they say of a binary file is kept as a note.
pub fn lines(patch: &str) -> Vec<Line> {
    let mut out = Vec::new();
    let (mut old, mut new) = (0u32, 0u32);
    let mut in_hunks = false;
    for l in patch.lines() {
        if let Some(rest) = l.strip_prefix("@@") {
            in_hunks = true;
            if let Some((o, n)) = hunk_start(rest) {
                (old, new) = (o, n);
            }
            out.push(note(LineKind::Hunk, l));
            continue;
        }
        if !in_hunks {
            if l.starts_with("Binary files ") {
                out.push(note(LineKind::Note, "Binary file"));
            }
            continue;
        }
        let (kind, text) = match l.as_bytes().first() {
            Some(b'+') => (LineKind::Added, &l[1..]),
            Some(b'-') => (LineKind::Removed, &l[1..]),
            Some(b' ') => (LineKind::Context, &l[1..]),
            Some(b'\\') => {
                out.push(note(LineKind::Note, l.trim_start_matches("\\ ")));
                continue;
            }
            // A blank line inside a hunk is context whose leading space was lost.
            None => (LineKind::Context, ""),
            _ => continue,
        };
        let (o, n) = match kind {
            LineKind::Added => (None, Some(next(&mut new))),
            LineKind::Removed => (Some(next(&mut old)), None),
            _ => (Some(next(&mut old)), Some(next(&mut new))),
        };
        out.push(Line {
            kind,
            text: text.to_owned(),
            old: o,
            new: n,
        });
    }
    out
}

fn note(kind: LineKind, text: &str) -> Line {
    Line {
        kind,
        text: text.to_owned(),
        old: None,
        new: None,
    }
}

fn next(n: &mut u32) -> u32 {
    let at = *n;
    *n = n.saturating_add(1);
    at
}

/// ` -a,b +c,d @@ …` → (a, c).
fn hunk_start(rest: &str) -> Option<(u32, u32)> {
    let mut parts = rest.split_whitespace();
    let old = parts.next()?.strip_prefix('-')?;
    let new = parts.next()?.strip_prefix('+')?;
    let first = |s: &str| s.split(',').next()?.parse().ok();
    Some((first(old)?, first(new)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_each_line() {
        let patch = "diff --git a/a.txt b/a.txt\nindex 1..2 100644\n--- a/a.txt\n+++ b/a.txt\n@@ -1,2 +1,2 @@ fn f\n one\n-two\n+zwei\n\\ No newline at end of file\n";
        let got: Vec<_> = lines(patch)
            .into_iter()
            .map(|l| (l.kind, l.text, l.old, l.new))
            .collect();
        assert_eq!(
            got,
            [
                (LineKind::Hunk, "@@ -1,2 +1,2 @@ fn f".into(), None, None),
                (LineKind::Context, "one".into(), Some(1), Some(1)),
                (LineKind::Removed, "two".into(), Some(2), None),
                (LineKind::Added, "zwei".into(), None, Some(2)),
                (
                    LineKind::Note,
                    "No newline at end of file".into(),
                    None,
                    None
                ),
            ]
        );
    }

    #[test]
    fn a_binary_file_is_a_note() {
        let patch = "diff --git a/i.png b/i.png\nnew file mode 100644\nindex 0..1\nBinary files /dev/null and b/i.png differ\n";
        let got = lines(patch);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].kind, LineKind::Note);
    }

    #[test]
    fn a_new_file_starts_at_one() {
        let got = lines("diff --git a/n b/n\n--- /dev/null\n+++ b/n\n@@ -0,0 +1 @@\n+hi\n");
        assert_eq!(got[1].new, Some(1));
    }
}
