//! Stand-ins for tests and the fixture server.

use std::path::Path;

use tokio::process::Command;

/// The code the fake sign-in accepts.
pub const GOOD_CODE: &str = "good-code";

/// A fake `claude auth <args>`: `status --json` and `login`, speaking as the real one does.
/// Signing in with [`GOOD_CODE`] leaves a marker in the login's directory.
pub fn fake_auth(config_dir: &Path, args: &[&str]) -> Command {
    let script = match args.first() {
        Some(&"login") => {
            r#"echo "Opening browser to sign in…"
echo "If the browser didn't open, visit:"
echo "https://claude.example/oauth/authorize?fixture=1"
printf "Paste code here if prompted > "
read code
if [ "$code" = "good-code" ]; then echo "fixture@example.com" > "$0/signed-in"; fi"#
        }
        _ => {
            r#"if [ -f "$0/signed-in" ]; then
  echo "{\"loggedIn\":true,\"email\":\"$(cat "$0/signed-in")\"}"
else
  echo "{\"loggedIn\":false,\"authMethod\":\"none\"}"
fi"#
        }
    };
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c").arg(script).arg(config_dir);
    cmd
}
