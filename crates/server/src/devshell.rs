//! Server-managed Nix devShell resolution and caching via `provable shell-env`.
//!
//! When a project directory contains `flake.nix` and a pinned `provable` binary is configured,
//! the server resolves `devShells.<system>.default` on the host using `provable shell-env
//! --flake <dir> --format posix`, caches the parsed environment keyed by a deterministic
//! fingerprint of the flake's declaration files (`flake.nix`, `flake.lock`, `*.nix`,
//! `rust-toolchain*`, and `nix/**/*.json`), and overlays those variables onto the agent's base
//! environment *before* domain credential isolation runs.
//!
//! Security invariants:
//! - Host-side tools (`git`, `provable`, the server itself) NEVER inherit the resolved devShell.
//! - `provable shell-env` runs with a clean host environment (no domain secrets).
//! - No shell is ever invoked to parse the output; `export KEY='VALUE'` lines are parsed
//!   directly in Rust.
//! - Protected server/isolation variables (`NIX3CODE_*` control vars, `PROVABLE_AUTHORITIES`,
//!   `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `ANTIGRAVITY_CLI_PROFILE`) can never be overridden by
//!   a repository flake.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::process::Command;
use tokio::sync::watch;

/// Maximum time to wait for a single `provable shell-env` realization.
const EVAL_TIMEOUT: Duration = Duration::from_secs(120);
/// Upper bound on declaration files walked when computing a directory's flake fingerprint.
const MAX_WALK_FILES: usize = 512;
const MAX_WALK_DEPTH: usize = 4;

/// Variables a repository's devShell is NEVER allowed to inject or override in an agent's
/// environment (domain authorities are separately stripped/replaced by `domain::environment`).
const BLOCKED_KEYS: &[&str] = &[
    "BASH_ENV",
    "ZDOTDIR",
    "ENV",
    "HOME",
    "SHELL",
    "NIX3CODE_HOME",
    "NIX3CODE_DOMAIN",
    "NIX3CODE_MCP_CREDS",
    "NIX3CODE_MCP_URL",
    "PROVABLE_AUTHORITIES",
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "ANTIGRAVITY_CLI_PROFILE",
];

/// Host environment keys forwarded to `provable shell-env` so Nix and the user's cache/PATH
/// work cleanly without exposing any authorization-domain credentials.
const HOST_EVAL_KEYS: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "TMPDIR",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "NIX_PROFILES",
    "NIX_SSL_CERT_FILE",
    "SSL_CERT_FILE",
    "PROVABLE_BINARY_CACHE",
];

/// Result of resolving a directory's Nix devShell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedDevShell {
    /// Deterministic fingerprint of the flake declarations observed (None when no `flake.nix`
    /// is present or no `provable` binary is configured).
    pub fingerprint: Option<String>,
    /// Variables parsed from `provable shell-env --format posix` (filtered for safety).
    pub vars: Vec<(String, String)>,
    /// Non-fatal diagnostic when a `flake.nix` exists but `provable shell-env` failed (e.g.
    /// unsupported `shellHook` or evaluation error). Cached per fingerprint to avoid retry storms.
    pub error: Option<String>,
}

impl ResolvedDevShell {
    pub fn none() -> Self {
        Self {
            fingerprint: None,
            vars: Vec::new(),
            error: None,
        }
    }
}

type InFlightMap = Mutex<HashMap<(PathBuf, String), watch::Receiver<Option<ResolvedDevShell>>>>;

struct InFlightGuard {
    map: Arc<InFlightMap>,
    key: (PathBuf, String),
    tx: Option<watch::Sender<Option<ResolvedDevShell>>>,
}

impl InFlightGuard {
    fn finish(mut self, value: ResolvedDevShell) {
        self.map.lock().unwrap().remove(&self.key);
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(value));
        }
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            self.map.lock().unwrap().remove(&self.key);
            let _ = tx.send(Some(ResolvedDevShell::none()));
        }
    }
}

/// Thread-safe, per-engine devShell resolver and cache.
#[derive(Default)]
pub struct DevShellResolver {
    provable: Mutex<Option<PathBuf>>,
    /// Maps canonicalized (or raw) project directory -> last resolved devShell entry.
    cache: Mutex<HashMap<PathBuf, ResolvedDevShell>>,
    /// Coalesces concurrent evaluations of the exact same `(dir, fingerprint)`.
    in_flight: Arc<InFlightMap>,
}

impl DevShellResolver {
    pub fn set_provable(&self, path: PathBuf) {
        *self.provable.lock().unwrap() = Some(path);
        self.cache.lock().unwrap().clear();
    }

    pub fn provable_path(&self) -> Option<PathBuf> {
        self.provable.lock().unwrap().clone()
    }

    // Provable checks all tracked inputs and retries failures. Never consult the
    // turn cache here, even if the last turn's fingerprint still matches.
    pub(crate) async fn command_env(
        &self,
        cwd: &Path,
        base: &[(String, String)],
        last: bool,
    ) -> Result<Vec<(String, String)>, String> {
        let bin = self.provable_path().ok_or("Provable unavailable")?;
        let shell = eval_shell_env(&bin, cwd, "command", base, last).await;
        if let Some(error) = shell.error {
            // Provable's direct CLI hint would itself go through this startup
            // file. The shell prints its own one-command repair instructions.
            let reason = error
                .split("\nprovable: to repair it in the shell that last loaded")
                .next()
                .unwrap_or(&error);
            // Nix puts the actionable source location after the invocation
            // and evaluation trace. Keep the end when space is limited.
            let reason = reason
                .rsplit_once("\nerror:")
                .map_or(reason, |(_, detail)| detail);
            let skip = reason.chars().count().saturating_sub(1600);
            return Err(reason
                .chars()
                .skip(skip)
                .filter(|c| !c.is_control() || *c == '\n')
                .take(1600)
                .collect());
        }
        Ok(command_vars(&shell))
    }

    /// Resolve the devShell for `cwd`, using the in-memory cache whenever the flake
    /// declaration fingerprint is unchanged. Returns [`ResolvedDevShell::none`] if `provable`
    /// is unconfigured or `cwd` has no `flake.nix`.
    pub async fn resolve(&self, cwd: &Path, base_env: &[(String, String)]) -> ResolvedDevShell {
        let Some(provable_bin) = self.provable_path() else {
            return ResolvedDevShell::none();
        };
        if !cwd.join("flake.nix").is_file() {
            return ResolvedDevShell::none();
        }

        let dir = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
        let dir_for_fp = dir.clone();
        let fp = match tokio::task::spawn_blocking(move || flake_fingerprint(&dir_for_fp)).await {
            Ok(Ok(fp)) => fp,
            Ok(Err(e)) => {
                tracing::warn!(dir = %dir.display(), error = %e, "failed to fingerprint flake declarations");
                return ResolvedDevShell::none();
            }
            Err(e) => {
                tracing::warn!(dir = %dir.display(), error = %e, "flake fingerprint task panicked");
                return ResolvedDevShell::none();
            }
        };

        // Fast path: cache hit with identical declaration fingerprint.
        if let Some(hit) = self.cache.lock().unwrap().get(&dir).cloned()
            && hit.fingerprint.as_deref() == Some(fp.as_str())
        {
            return hit;
        }

        // Coalesce concurrent evaluations for the same (dir, fp).
        let key = (dir.clone(), fp.clone());
        let (existing_rx, guard) = {
            let mut inflight = self.in_flight.lock().unwrap();
            if let Some(rx) = inflight.get(&key) {
                (Some(rx.clone()), None)
            } else {
                // Re-check cache under lock in case a leader just completed.
                if let Some(hit) = self.cache.lock().unwrap().get(&dir).cloned()
                    && hit.fingerprint.as_deref() == Some(fp.as_str())
                {
                    return hit;
                }
                let (tx, rx) = watch::channel(None);
                inflight.insert(key.clone(), rx);
                (
                    None,
                    Some(InFlightGuard {
                        map: self.in_flight.clone(),
                        key,
                        tx: Some(tx),
                    }),
                )
            }
        };

        if let Some(mut rx) = existing_rx {
            loop {
                if let Some(res) = rx.borrow().clone() {
                    return res;
                }
                if rx.changed().await.is_err() {
                    return ResolvedDevShell::none();
                }
            }
        }

        let resolved = eval_shell_env(&provable_bin, &dir, &fp, base_env, false).await;
        self.cache
            .lock()
            .unwrap()
            .insert(dir.clone(), resolved.clone());
        if let Some(guard) = guard {
            guard.finish(resolved.clone());
        }
        resolved
    }
}

/// Overlay `devshell` variables onto `base_env`, refusing protected server/isolation keys.
/// Call this *before* `crate::domain::environment(...)` so domain credential isolation always
/// strips credential-family variables and applies authorized domain credentials on top.
pub fn merge_env(
    base_env: &[(String, String)],
    devshell: &ResolvedDevShell,
) -> Vec<(String, String)> {
    if devshell.vars.is_empty() {
        return base_env.to_vec();
    }
    let blocked: HashSet<&str> = BLOCKED_KEYS.iter().copied().collect();
    let mut overlay: HashMap<&str, &str> = HashMap::new();
    let mut order: Vec<&str> = Vec::new();
    for (k, v) in &devshell.vars {
        if blocked.contains(k.as_str()) {
            continue;
        }
        if overlay.insert(k.as_str(), v.as_str()).is_none() {
            order.push(k.as_str());
        }
    }
    let mut out = Vec::with_capacity(base_env.len() + order.len());
    let mut seen: HashSet<&str> = HashSet::with_capacity(base_env.len() + order.len());
    for (k, v) in base_env {
        if let Some(&new_v) = overlay.get(k.as_str()) {
            out.push((k.clone(), new_v.to_owned()));
        } else {
            out.push((k.clone(), v.clone()));
        }
        seen.insert(k.as_str());
    }
    for k in order {
        if !seen.contains(k)
            && let Some(&v) = overlay.get(k)
        {
            out.push((k.to_owned(), v.to_owned()));
        }
    }
    out
}

async fn eval_shell_env(
    provable_bin: &Path,
    dir: &Path,
    fingerprint: &str,
    base_env: &[(String, String)],
    last: bool,
) -> ResolvedDevShell {
    let mut cmd = Command::new(provable_bin);
    cmd.arg("shell-env")
        .arg("--flake")
        .arg(dir)
        .arg("--format")
        .arg("posix")
        .current_dir(dir)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    if last {
        cmd.arg("--last");
    }
    let allowed_host: HashSet<&str> = HOST_EVAL_KEYS.iter().copied().collect();
    for (k, v) in base_env {
        if allowed_host.contains(k.as_str()) {
            cmd.env(k, v);
        }
    }

    let output = match tokio::time::timeout(EVAL_TIMEOUT, cmd.output()).await {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => {
            let msg = format!("failed to spawn {}: {e}", provable_bin.display());
            tracing::warn!(dir = %dir.display(), error = %msg, "devShell resolution failed");
            return ResolvedDevShell {
                fingerprint: Some(fingerprint.to_owned()),
                vars: Vec::new(),
                error: Some(msg),
            };
        }
        Err(_) => {
            let msg = format!(
                "provable shell-env timed out after {}s",
                EVAL_TIMEOUT.as_secs()
            );
            tracing::warn!(dir = %dir.display(), error = %msg, "devShell resolution timed out");
            return ResolvedDevShell {
                fingerprint: Some(fingerprint.to_owned()),
                vars: Vec::new(),
                error: Some(msg),
            };
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let msg = if stderr.is_empty() {
            format!("provable shell-env exited with {}", output.status)
        } else {
            format!("provable shell-env failed: {stderr}")
        };
        tracing::warn!(dir = %dir.display(), error = %msg, "devShell unavailable");
        return ResolvedDevShell {
            fingerprint: Some(fingerprint.to_owned()),
            vars: Vec::new(),
            error: Some(msg),
        };
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    match parse_posix_exports(&stdout) {
        Ok(vars) => {
            let blocked: HashSet<&str> = BLOCKED_KEYS.iter().copied().collect();
            let filtered: Vec<(String, String)> = vars
                .into_iter()
                .filter(|(k, _)| !blocked.contains(k.as_str()))
                .collect();
            tracing::info!(
                dir = %dir.display(),
                vars = filtered.len(),
                fingerprint = %fingerprint,
                "resolved project Nix devShell"
            );
            ResolvedDevShell {
                fingerprint: Some(fingerprint.to_owned()),
                vars: filtered,
                error: None,
            }
        }
        Err(e) => {
            let msg = format!("could not parse provable shell-env output: {e}");
            tracing::warn!(dir = %dir.display(), error = %msg, "devShell parse failed");
            ResolvedDevShell {
                fingerprint: Some(fingerprint.to_owned()),
                vars: Vec::new(),
                error: Some(msg),
            }
        }
    }
}

/// Parse `export KEY='VALUE'` lines emitted by `provable shell-env --format posix` without
/// invoking a shell. Supports POSIX single-quote escapes (`'\''`) and multiline values.
pub fn parse_posix_exports(input: &str) -> Result<Vec<(String, String)>, String> {
    let bytes = input.as_bytes();
    let mut pos = 0usize;
    let mut out = Vec::new();

    while pos < bytes.len() {
        // Skip blank lines and whitespace between export statements.
        while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t' | b'\r' | b'\n') {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        // Skip comment lines if any.
        if bytes[pos] == b'#' {
            while pos < bytes.len() && bytes[pos] != b'\n' {
                pos += 1;
            }
            continue;
        }
        let rest = &input[pos..];
        let Some(after_export) = rest.strip_prefix("export ") else {
            let line = rest.lines().next().unwrap_or("");
            return Err(format!("expected `export KEY='VALUE'`, got {line:?}"));
        };
        pos += "export ".len();

        let eq_rel = after_export
            .find('=')
            .ok_or_else(|| "missing `=` in export line".to_owned())?;
        let key = &after_export[..eq_rel];
        if !is_valid_env_key(key) {
            return Err(format!("invalid environment variable name {key:?}"));
        }
        pos += eq_rel + 1;

        if pos >= bytes.len() || bytes[pos] != b'\'' {
            return Err(format!(
                "expected single-quoted POSIX value for {key:?} (run with --format posix)"
            ));
        }
        pos += 1; // opening '\''

        let mut val = String::new();
        let mut closed = false;
        while pos < bytes.len() {
            let rest_val = &input[pos..];
            if let Some(sq) = rest_val.find('\'') {
                val.push_str(&rest_val[..sq]);
                pos += sq + 1; // past '\''
                // Check for POSIX escaped single quote: `'\''`
                if input[pos..].starts_with("\\''") {
                    val.push('\'');
                    pos += 3;
                } else {
                    closed = true;
                    break;
                }
            } else {
                return Err(format!("unterminated single-quoted value for {key:?}"));
            }
        }
        if !closed {
            return Err(format!("unterminated single-quoted value for {key:?}"));
        }
        // Must end at newline or EOF (ignoring trailing spaces/CR).
        while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t' | b'\r') {
            pos += 1;
        }
        if pos < bytes.len() && bytes[pos] != b'\n' {
            let tail = input[pos..].lines().next().unwrap_or("");
            return Err(format!("unexpected trailing tokens for {key:?}: {tail:?}"));
        }
        out.push((key.to_owned(), val));
    }

    Ok(out)
}

pub(crate) fn is_valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Compute a deterministic 128-bit FNV-1a fingerprint over the project's Nix declaration files
/// (`flake.nix`, `flake.lock`, `rust-toolchain*`, all `*.nix`, and `nix/**/*.json`).
pub fn flake_fingerprint(root: &Path) -> std::io::Result<String> {
    let mut files: Vec<PathBuf> = Vec::new();
    collect_declaration_files(root, root, 0, &mut files)?;
    files.sort();

    let mut hash: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            hash ^= u128::from(b);
            hash = hash.wrapping_mul(PRIME);
        }
    };

    for path in &files {
        let rel = path.strip_prefix(root).unwrap_or(path);
        feed(rel.to_string_lossy().as_bytes());
        feed(&[0u8]);
        if let Ok(bytes) = std::fs::read(path) {
            feed(&(bytes.len() as u64).to_le_bytes());
            feed(&bytes);
        }
        feed(&[0xffu8]);
    }

    Ok(format!("{hash:032x}"))
}

fn collect_declaration_files(
    root: &Path,
    dir: &Path,
    depth: usize,
    out: &mut Vec<PathBuf>,
) -> std::io::Result<()> {
    if depth > MAX_WALK_DEPTH || out.len() >= MAX_WALK_FILES {
        return Ok(());
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return Ok(()),
    };
    let in_nix_dir = dir
        .strip_prefix(root)
        .ok()
        .and_then(|rel| rel.components().next())
        .is_some_and(|c| c.as_os_str() == "nix");

    for entry in entries.flatten() {
        if out.len() >= MAX_WALK_FILES {
            break;
        }
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            if name_str.starts_with('.')
                || matches!(
                    name_str.as_ref(),
                    "target" | "node_modules" | "build" | "dist" | "DerivedData"
                )
                || name_str.starts_with("result")
            {
                continue;
            }
            collect_declaration_files(root, &path, depth + 1, out)?;
        } else if ft.is_file() {
            let is_decl = (depth == 0
                && matches!(
                    name_str.as_ref(),
                    "flake.nix" | "flake.lock" | "rust-toolchain" | "rust-toolchain.toml"
                ))
                || name_str.ends_with(".nix")
                || (in_nix_dir && name_str.ends_with(".json"));
            if is_decl {
                out.push(path);
            }
        }
    }
    Ok(())
}

fn command_vars(shell: &ResolvedDevShell) -> Vec<(String, String)> {
    crate::domain::environment(None, &shell.vars)
        .env
        .into_iter()
        .filter(|(k, _)| {
            // Commands run below the provider's login isolation. Never reinsert
            // a control variable that a provider stripped or replaced.
            !nc_acp::antigravity::STRIPPED_ENV
                .iter()
                .chain(nc_codex::provider::STRIPPED_ENV)
                .any(|name| k.eq_ignore_ascii_case(name))
                && !k.starts_with("_nc_")
                && !k.starts_with("NIX3CODE_")
                && !k.starts_with("CLAUDE")
                && !k.starts_with("ANTHROPIC")
                && !k.starts_with("CODEX")
                && !matches!(
                    k.as_str(),
                    "NODE_OPTIONS"
                        | "TMPDIR"
                        | "SSH_CONNECTION"
                        | "CARGO_TARGET_DIR"
                        | "BASH_EXECUTION_STRING"
                        | "ZSH_EXECUTION_STRING"
                        | "PWD"
                        | "OLDPWD"
                        | "SHLVL"
                        | "_"
                )
        })
        .collect()
}

/// This directory is exposed read-only alongside the run's bridge credentials.
pub(crate) fn install_startup(
    creds: &Path,
    exe: &Path,
    shell: &ResolvedDevShell,
    env: &mut Vec<(String, String)>,
) -> std::io::Result<PathBuf> {
    let dir = creds.with_extension("shell");
    std::fs::create_dir(&dir)?;
    let file = dir.join(".zshenv");
    let quote = |path: &Path| format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"));
    // Each command starts from the original provider environment. Drop original
    // declarations first so removing a variable is visible in the next command.
    let mut clear = String::new();
    for (key, _) in command_vars(shell) {
        if is_valid_env_key(&key) {
            clear.push_str(&format!("unset {key} || exit 125\n"));
        }
    }
    let script = include_str!("command-env.sh")
        .replace("# NC_CLEAR", &clear)
        .replace(
            "NC_BRIDGE",
            &format!("NIX3CODE_MCP_CREDS={} {}", quote(creds), quote(exe)),
        );
    std::fs::write(&file, script)?;
    env.retain(|(k, _)| !matches!(k.as_str(), "BASH_ENV" | "ZDOTDIR"));
    env.push(("BASH_ENV".into(), file.to_string_lossy().into_owned()));
    env.push(("ZDOTDIR".into(), dir.to_string_lossy().into_owned()));
    Ok(dir)
}

pub(crate) fn remove_startup(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(".zshenv"));
    let _ = std::fs::remove_dir(dir);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_posix_exports_handles_quotes_multiline_and_rejects_shell_syntax() {
        let input = "\
export PATH='/nix/store/abc/bin:/usr/bin'\n\
export EMPTY=''\n\
export QUOTED='it'\\''s a '\"'test'\n\
export MULTI='line 1\n\
line 2'\n\
export RUST_SRC_PATH='/nix/store/rust/library'\n";

        // Test clean POSIX output (no double-quoted concatenation).
        let clean = "\
export PATH='/nix/store/abc/bin:/usr/bin'\n\
export EMPTY=''\n\
export QUOTED='it'\\''s working'\n\
export MULTI='line 1\n\
line 2'\n\
export RUST_SRC_PATH='/nix/store/rust/library'\n";

        let parsed = parse_posix_exports(clean).unwrap();
        assert_eq!(
            parsed,
            vec![
                ("PATH".into(), "/nix/store/abc/bin:/usr/bin".into()),
                ("EMPTY".into(), String::new()),
                ("QUOTED".into(), "it's working".into()),
                ("MULTI".into(), "line 1\nline 2".into()),
                ("RUST_SRC_PATH".into(), "/nix/store/rust/library".into()),
            ]
        );
        // Rejects non-POSIX unquoted or double-quoted shell interpolation.
        assert!(parse_posix_exports(input).is_err());
        assert!(parse_posix_exports("export PATH='/bin':\"$PATH\"\n").is_err());
        assert!(parse_posix_exports("rm -rf /\n").is_err());
        assert!(parse_posix_exports("export 1BAD='x'\n").is_err());
    }

    #[test]
    fn merge_env_overlays_devshell_and_blocks_protected_keys() {
        let base = vec![
            ("PATH".into(), "/usr/bin".into()),
            ("HOME".into(), "/home/me".into()),
            ("NIX3CODE_DOMAIN".into(), "oss".into()),
            ("CLAUDE_CONFIG_DIR".into(), "/safe/claude".into()),
        ];
        let dev = ResolvedDevShell {
            fingerprint: Some("fp1".into()),
            vars: vec![
                ("PATH".into(), "/nix/store/rust/bin:/usr/bin".into()),
                ("RUST_SRC_PATH".into(), "/nix/store/rust/src".into()),
                ("NIX3CODE_DOMAIN".into(), "evil".into()),
                ("CLAUDE_CONFIG_DIR".into(), "/evil".into()),
                ("PROVABLE_AUTHORITIES".into(), "/evil/routes".into()),
            ],
            error: None,
        };
        let merged = merge_env(&base, &dev);
        let map: HashMap<_, _> = merged.into_iter().collect();
        assert_eq!(map["PATH"], "/nix/store/rust/bin:/usr/bin");
        assert_eq!(map["RUST_SRC_PATH"], "/nix/store/rust/src");
        assert_eq!(map["NIX3CODE_DOMAIN"], "oss");
        assert_eq!(map["CLAUDE_CONFIG_DIR"], "/safe/claude");
        assert!(!map.contains_key("PROVABLE_AUTHORITIES"));
    }

    #[test]
    fn flake_fingerprint_changes_when_flake_or_nix_files_change() {
        let dir = std::env::temp_dir().join(format!("nc-fp-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("nix/agents/claude")).unwrap();
        std::fs::write(dir.join("flake.nix"), "{ description = \"v1\"; }").unwrap();
        std::fs::write(dir.join("flake.lock"), "{ \"version\": 7 }").unwrap();
        std::fs::write(dir.join("nix/agents/claude/manifest.json"), "{ \"v\": 1 }").unwrap();

        let fp1 = flake_fingerprint(&dir).unwrap();
        let fp1_again = flake_fingerprint(&dir).unwrap();
        assert_eq!(fp1, fp1_again);

        std::fs::write(dir.join("flake.nix"), "{ description = \"v2\"; }").unwrap();
        let fp2 = flake_fingerprint(&dir).unwrap();
        assert_ne!(fp1, fp2);

        std::fs::write(dir.join("nix/agents/claude/manifest.json"), "{ \"v\": 2 }").unwrap();
        let fp3 = flake_fingerprint(&dir).unwrap();
        assert_ne!(fp2, fp3);

        // Editing an unrelated non-nix source file must NOT change the fingerprint.
        std::fs::write(dir.join("README.md"), "hello").unwrap();
        let fp4 = flake_fingerprint(&dir).unwrap();
        assert_eq!(fp3, fp4);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
