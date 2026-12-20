//! How a `claude` process is started: flags, environment, account directory.

use std::path::PathBuf;
use std::process::Stdio;

use tokio::process::Command;

use crate::session::Transport;

/// Start a new session under an id we choose, or resume one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Start {
    New { session_id: String },
    Resume { session_id: String },
}

#[derive(Debug, Clone)]
pub struct SpawnConfig {
    /// The pinned binary, by absolute path. Never looked up on `PATH`.
    pub claude: PathBuf,
    pub cwd: PathBuf,
    /// Extra directories the agent may work in (`--add-dir`).
    pub add_dirs: Vec<PathBuf>,
    /// The provider account's directory, passed as `CLAUDE_CONFIG_DIR`. The macOS keychain item
    /// is keyed by this exact string, so the caller always passes the same canonical form.
    pub config_dir: PathBuf,
    pub model: String,
    /// `default`, `acceptEdits`, `plan` or `bypassPermissions`.
    pub permission_mode: String,
    pub start: Start,
    /// The environment to start from (the server's captured login-shell environment).
    pub env: Vec<(String, String)>,
}

impl SpawnConfig {
    pub fn command(&self) -> Command {
        assert!(self.claude.is_absolute(), "claude must be an absolute path");
        assert!(
            self.config_dir.is_absolute(),
            "config_dir must be an absolute path"
        );
        let mut cmd = Command::new(&self.claude);
        cmd.args([
            "--output-format",
            "stream-json",
            "--verbose",
            "--input-format",
            "stream-json",
            "--include-partial-messages",
            // can_use_tool comes to us over the control channel.
            "--permission-prompt-tool",
            "stdio",
            "--permission-mode",
            &self.permission_mode,
            "--model",
            &self.model,
            // Only the MCP servers nix3code passes (none yet), never a project's .mcp.json.
            "--strict-mcp-config",
            "--mcp-config",
            r#"{"mcpServers":{}}"#,
        ]);
        for dir in &self.add_dirs {
            cmd.arg("--add-dir").arg(dir);
        }
        match &self.start {
            Start::New { session_id } => cmd.args(["--session-id", session_id]),
            Start::Resume { session_id } => cmd.args(["--resume", session_id]),
        };
        cmd.env_clear()
            .envs(child_env(&self.env))
            .env("CLAUDE_CONFIG_DIR", &self.config_dir)
            .current_dir(&self.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Its own process group: a Ctrl-C meant for the server doesn't reach it. It still
            // exits when the server dies, because its stdin closes.
            .process_group(0)
            .kill_on_drop(true);
        cmd
    }

    pub fn spawn(&self) -> std::io::Result<Transport> {
        let mut child = self.command().spawn()?;
        Ok(Transport {
            stdin: Box::new(child.stdin.take().expect("piped stdin")),
            stdout: Box::new(child.stdout.take().expect("piped stdout")),
            stderr: Some(Box::new(child.stderr.take().expect("piped stderr"))),
            child: Some(child),
        })
    }
}

/// The base environment minus anything that would make the child use another login or
/// behave like a nested session: `CLAUDE*` and `ANTHROPIC*` variables (keeping only the TLS
/// cert-store choice) and `NODE_OPTIONS`.
pub fn child_env(base: &[(String, String)]) -> Vec<(String, String)> {
    base.iter()
        .filter(|(k, _)| {
            let claude = k.starts_with("CLAUDE") || k.starts_with("ANTHROPIC");
            (!claude || k == "CLAUDE_CODE_CERT_STORE") && k != "NODE_OPTIONS"
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_drops_other_logins_and_nesting() {
        let base: Vec<(String, String)> = [
            ("PATH", "/bin"),
            ("CLAUDECODE", "1"),
            ("CLAUDE_CODE_SESSION_ID", "x"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "secret"),
            ("CLAUDE_CONFIG_DIR", "/Users/me/.claude"),
            ("ANTHROPIC_API_KEY", "secret"),
            ("CLAUDE_CODE_CERT_STORE", "system"),
            ("NODE_OPTIONS", "--inspect"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .into();
        let keys: Vec<_> = child_env(&base).into_iter().map(|(k, _)| k).collect();
        assert_eq!(keys, ["PATH", "CLAUDE_CODE_CERT_STORE"]);
    }

    #[test]
    fn command_sets_account_and_session() {
        let cfg = SpawnConfig {
            claude: "/nix/store/x-claude/bin/claude".into(),
            cwd: "/tmp".into(),
            add_dirs: vec!["/src/lib".into()],
            config_dir: "/Users/me/.nix3code/accounts/a".into(),
            model: "haiku".into(),
            permission_mode: "default".into(),
            start: Start::Resume {
                session_id: "s1".into(),
            },
            env: vec![("CLAUDE_CONFIG_DIR".into(), "/Users/me/.claude".into())],
        };
        let cmd = cfg.command();
        let std = cmd.as_std();
        let args: Vec<_> = std
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.windows(2).any(|w| w == ["--resume", "s1"]));
        let dir: Vec<_> = std
            .get_envs()
            .filter(|(k, _)| *k == "CLAUDE_CONFIG_DIR")
            .collect();
        assert_eq!(dir.len(), 1);
        assert_eq!(dir[0].1.unwrap(), "/Users/me/.nix3code/accounts/a");
    }
}
