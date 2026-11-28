//! Recorded wire transcripts: one JSON object per line, `{"dir": "send"|"recv"|"stderr", "msg": …}`.

use std::io::Write as _;
use std::path::Path;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::session::{Dir, Tap};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Line {
    pub dir: String,
    pub msg: Value,
}

pub fn load(path: &Path) -> std::io::Result<Vec<Line>> {
    let text = std::fs::read_to_string(path)?;
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).map_err(std::io::Error::other))
        .collect()
}

/// Personal or account fields: replaced by "[redacted]".
const REDACT_KEYS: &[&str] = &[
    "email",
    "emailAddress",
    "account",
    "organization",
    "organizationName",
    "organizationUuid",
    "accountUuid",
    "userId",
    "user_id",
    "credential_expires_at",
];

/// Long lists that change with every CLI release and say nothing about the protocol.
const ELIDE_KEYS: &[&str] = &["agents", "commands", "skills", "slash_commands"];

/// A tap that writes a redacted fixture. `replace` maps local strings (paths, the user name)
/// to placeholders; longer strings should come first.
pub fn recorder(path: &Path, replace: Vec<(String, String)>) -> std::io::Result<Tap> {
    let file = Arc::new(Mutex::new(std::fs::File::create(path)?));
    Ok(Arc::new(move |dir: Dir, line: &str| {
        let dir = match dir {
            Dir::Send => "send",
            Dir::Recv => "recv",
            Dir::Stderr => "stderr",
        };
        let msg = match serde_json::from_str::<Value>(line) {
            Ok(mut v) => {
                redact(&mut v, &replace);
                v
            }
            Err(_) => Value::String(scrub(line, &replace)),
        };
        let rec = serde_json::to_string(&Line {
            dir: dir.into(),
            msg,
        })
        .expect("serialize");
        writeln!(file.lock().unwrap(), "{rec}").expect("write fixture");
    }))
}

fn redact(v: &mut Value, replace: &[(String, String)]) {
    match v {
        Value::Object(map) => {
            for (k, val) in map.iter_mut() {
                if REDACT_KEYS.contains(&k.as_str()) && !val.is_null() {
                    *val = Value::String("[redacted]".into());
                } else if let (true, Some(n)) = (
                    ELIDE_KEYS.contains(&k.as_str()),
                    val.as_array().map(Vec::len),
                ) {
                    *val = Value::String(format!("[{n} items elided]"));
                } else {
                    redact(val, replace);
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|x| redact(x, replace)),
        Value::String(s) => *s = scrub(s, replace),
        _ => {}
    }
}

fn scrub(s: &str, replace: &[(String, String)]) -> String {
    let mut out = s.to_owned();
    for (from, to) in replace {
        if !from.is_empty() {
            out = out.replace(from, to);
        }
    }
    scrub_emails(&out)
}

/// Replace anything shaped like local@domain.tld with "[email]".
fn scrub_emails(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let local = |c: char| c.is_ascii_alphanumeric() || "._%+-".contains(c);
    let domain = |c: char| c.is_ascii_alphanumeric() || ".-".contains(c);
    let mut out: Vec<char> = Vec::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '@' && i > 0 && local(chars[i - 1]) {
            let mut start = i;
            while start > 0 && local(chars[start - 1]) {
                start -= 1;
            }
            let mut end = i + 1;
            while end < chars.len() && domain(chars[end]) {
                end += 1;
            }
            let d: String = chars[i + 1..end].iter().collect();
            if d.contains('.') && !d.starts_with('.') && !d.ends_with('.') {
                out.truncate(out.len() - (i - start));
                out.extend("[email]".chars());
                i = end;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn redacts_accounts_paths_and_emails() {
        let mut v = json!({
            "account": {"email": "a@b.co"},
            "commands": [1, 2, 3],
            "cwd": "/Users/me/x",
            "text": "mail me at someone.else@example.org please",
        });
        redact(&mut v, &[("/Users/me/x".into(), "$SCRATCH".into())]);
        assert_eq!(
            v,
            json!({
                "account": "[redacted]",
                "commands": "[3 items elided]",
                "cwd": "$SCRATCH",
                "text": "mail me at [email] please",
            })
        );
    }
}
