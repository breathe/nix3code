//! How a `claude` process is started: flags, environment, account directory.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;

use nc_agent::{ConfinementPolicy, McpServerConfig, confinement::build_command};
use serde_json::{Map, Value, json};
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
    /// `plan`, `default`, `acceptEdits`, `auto`, or `bypassPermissions`.
    pub permission_mode: String,
    pub start: Start,
    /// The environment to start from (the server's captured login-shell environment).
    pub env: Vec<(String, String)>,
    /// Stdio MCP servers passed via `--strict-mcp-config --mcp-config`.
    pub mcp_servers: Vec<McpServerConfig>,
    /// Optional OS-level process confinement wrapping the spawned `claude` CLI.
    pub confinement: Option<ConfinementPolicy>,
}

fn mcp_config_json(servers: &[McpServerConfig]) -> String {
    let mut map = Map::new();
    for s in servers {
        let env: Map<String, Value> = s
            .env
            .iter()
            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
            .collect();
        map.insert(
            s.name.clone(),
            json!({
                "command": s.command.to_string_lossy(),
                "args": s.args,
                "env": env,
            }),
        );
    }
    json!({ "mcpServers": map }).to_string()
}

impl SpawnConfig {
    pub fn command(&self) -> std::io::Result<Command> {
        assert!(self.claude.is_absolute(), "claude must be an absolute path");
        assert!(
            self.config_dir.is_absolute(),
            "config_dir must be an absolute path"
        );
        let mcp_json = mcp_config_json(&self.mcp_servers);
        let mut args: Vec<OsString> = [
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
            // Only the MCP servers nix3code passes, never a project's .mcp.json.
            "--strict-mcp-config",
            "--mcp-config",
            &mcp_json,
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        for dir in &self.add_dirs {
            args.push(OsString::from("--add-dir"));
            args.push(dir.as_os_str().to_os_string());
        }
        match &self.start {
            Start::New { session_id } => {
                args.push(OsString::from("--session-id"));
                args.push(OsString::from(session_id));
            }
            Start::Resume { session_id } => {
                args.push(OsString::from("--resume"));
                args.push(OsString::from(session_id));
            }
        }
        let mut cmd = build_command(self.confinement.as_ref(), &self.claude, &args)?;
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
        Ok(cmd)
    }

    pub fn spawn(&self) -> std::io::Result<Transport> {
        let mut child = self.command()?.spawn()?;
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
            mcp_servers: vec![McpServerConfig {
                name: "nix3code".into(),
                command: "/nix/store/x-nix3code/bin/nix3code".into(),
                args: vec!["mcp-bridge".into()],
                env: vec![("NIX3CODE_MCP_CREDS".into(), "/tmp/creds.json".into())],
            }],
            confinement: None,
        };
        let cmd = cfg.command().unwrap();
        let std = cmd.as_std();
        let args: Vec<_> = std
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.windows(2).any(|w| w == ["--resume", "s1"]));
        let mcp_arg = args
            .windows(2)
            .find(|w| w[0] == "--mcp-config")
            .map(|w| w[1].clone())
            .expect("--mcp-config present");
        let parsed: Value = serde_json::from_str(&mcp_arg).expect("valid mcp json");
        assert_eq!(
            parsed["mcpServers"]["nix3code"]["command"],
            "/nix/store/x-nix3code/bin/nix3code"
        );
        assert_eq!(
            parsed["mcpServers"]["nix3code"]["args"],
            json!(["mcp-bridge"])
        );
        assert_eq!(
            parsed["mcpServers"]["nix3code"]["env"]["NIX3CODE_MCP_CREDS"],
            "/tmp/creds.json"
        );
        let dir: Vec<_> = std
            .get_envs()
            .filter(|(k, _)| *k == "CLAUDE_CONFIG_DIR")
            .collect();
        assert_eq!(dir.len(), 1);
        assert_eq!(dir[0].1.unwrap(), "/Users/me/.nix3code/accounts/a");
    }
}
