//! `claude auth`: what its `status --json` says, and the link `login` prints.

use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub signed_in: bool,
    pub email: Option<String>,
}

/// Read `claude auth status --json`. Anything unreadable counts as signed out.
pub fn parse_status(json: &str) -> Status {
    let v: Value = serde_json::from_str(json).unwrap_or(Value::Null);
    Status {
        signed_in: v["loggedIn"].as_bool().unwrap_or(false),
        email: v["email"].as_str().map(str::to_owned),
    }
}

/// The sign-in page in a line of `claude auth login`'s output, if it has one.
pub fn find_url(line: &str) -> Option<&str> {
    line.split_whitespace().find(|w| w.starts_with("https://"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_and_url() {
        assert_eq!(
            parse_status(r#"{"loggedIn":true,"email":"a@b.c","planTier":"max"}"#),
            Status {
                signed_in: true,
                email: Some("a@b.c".into())
            }
        );
        assert!(!parse_status(r#"{"loggedIn":false,"authMethod":"none"}"#).signed_in);
        assert!(!parse_status("not json").signed_in);
        assert_eq!(find_url("If the browser didn't open, visit:"), None);
        assert_eq!(
            find_url("https://claude.ai/oauth/authorize?x=1"),
            Some("https://claude.ai/oauth/authorize?x=1")
        );
    }
}
