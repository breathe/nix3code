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

/// `git` for tests and examples: `NIX3CODE_GIT`, or the first on `PATH` (the dev shell's).
pub fn git() -> std::path::PathBuf {
    if let Some(g) = std::env::var_os("NIX3CODE_GIT") {
        return g.into();
    }
    std::env::var_os("PATH")
        .iter()
        .flat_map(std::env::split_paths)
        .map(|d| d.join("git"))
        .find(|p| p.is_file())
        .expect("git on PATH or in NIX3CODE_GIT")
}

/// Interactive Claude login for disposable example servers.
pub async fn sign_in_example(engine: &crate::Engine) -> String {
    let id = engine.add_account("recorder").unwrap();
    let login = engine.login_start(&id).await.unwrap();
    eprintln!("Sign in at {} and enter the code here", login.url);
    let mut code = String::new();
    std::io::stdin().read_line(&mut code).unwrap();
    assert!(engine.login_finish(&id, &code).await.unwrap().signed_in);
    id
}
