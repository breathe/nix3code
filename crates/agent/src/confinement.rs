//! OS-level process confinement for spawned coding-agent CLIs (`docs/design.md`,
//! "Declarative shell observation, confinement & native review").
//!
//! Zero `unsafe` code:
//! - **macOS**: uses `/usr/bin/sandbox-exec` (Seatbelt) with `(allow default)` plus explicit
//!   `(deny file-write* ...)` on `.provable/`, Provable cache/config, `.git/config`,
//!   `.git/hooks`, and `<nix3code_home>` (re-allowing only this session's `config_dir` and
//!   isolated `CARGO_TARGET_DIR`), plus `(deny file-write-unlink ...)` on `.git` dirs so the
//!   directory cannot be renamed out of the way.
//! - **Linux**: uses server-pinned `bwrap` (`bubblewrap`) with `--dev-bind / /`, read-only
//!   bind mounts (`--ro-bind`) over every existing protected path, and writable re-binds
//!   (`--bind`) for this session's `config_dir` and isolated `CARGO_TARGET_DIR`.
//!
//! Agents keep a full general-purpose Unix shell (pipelines, compilers, normal `git status`/
//! `diff`/`commit` inside their worktree, `/nix/store` reads, provider HTTPS/IPC) while the
//! kernel blocks tampering with Provable pass stores, repo `.git/config`/hooks, or server state.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::process::Command;

/// Paths protected from agent writes and subtrees explicitly re-allowed for one session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfinementPolicy {
    /// Directory subtrees denied for any write/create/unlink/rename.
    pub deny_write_dirs: Vec<PathBuf>,
    /// Specific files denied for any write/create/unlink/rename.
    pub deny_write_files: Vec<PathBuf>,
    /// Directories whose own entry may not be unlinked/renamed (e.g. `.git`), while still
    /// allowing normal file creation inside them (`.git/index.lock`, `.git/refs/...`).
    pub deny_unlink_dirs: Vec<PathBuf>,
    /// Explicit writable subtrees inside a denied parent (session `config_dir` and isolated
    /// `CARGO_TARGET_DIR`).
    pub allow_write_dirs: Vec<PathBuf>,
    /// Optional server-pinned absolute path to `bwrap` on Linux.
    pub bwrap: Option<PathBuf>,
}

/// Resolve a path to its canonical form even when the final component(s) do not exist yet
/// (for example `/var/.../repo/.provable` → `/private/var/.../repo/.provable` on macOS).
fn canonicalize_best_effort(path: &Path) -> Option<PathBuf> {
    if let Ok(c) = std::fs::canonicalize(path) {
        return Some(c);
    }
    let mut missing: Vec<OsString> = Vec::new();
    let mut cur = path;
    while let Some(name) = cur.file_name() {
        missing.push(name.to_os_string());
        let parent = cur.parent()?;
        if let Ok(mut base) = std::fs::canonicalize(parent) {
            for part in missing.into_iter().rev() {
                base.push(part);
            }
            return Some(base);
        }
        cur = parent;
    }
    None
}

/// Expand each path into its logical and canonical forms (deduplicated, sorted, NUL-free).
fn expand_paths(paths: &[PathBuf]) -> Vec<String> {
    let mut set = BTreeSet::new();
    for p in paths {
        if let Some(s) = p.to_str()
            && !s.is_empty()
            && !s.contains('\0')
        {
            set.insert(s.to_owned());
        }
        if let Some(canon) = canonicalize_best_effort(p)
            && let Some(s) = canon.to_str()
            && !s.is_empty()
            && !s.contains('\0')
        {
            set.insert(s.to_owned());
        }
    }
    set.into_iter().collect()
}

fn sbpl_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

impl ConfinementPolicy {
    pub fn is_empty(&self) -> bool {
        self.deny_write_dirs.is_empty()
            && self.deny_write_files.is_empty()
            && self.deny_unlink_dirs.is_empty()
    }

    /// Generate a macOS Seatbelt SBPL profile enforcing this policy.
    /// Seatbelt applies last-match-wins precedence: `(allow default)` first, then explicit
    /// `(deny file-write* ...)` rules, then `(allow file-write* ...)` for this session's own
    /// `config_dir` and isolated `CARGO_TARGET_DIR`.
    pub fn seatbelt_profile(&self) -> String {
        let mut s = String::from("(version 1)\n(allow default)\n");

        let deny_dirs = expand_paths(&self.deny_write_dirs);
        let deny_files = expand_paths(&self.deny_write_files);
        if !deny_dirs.is_empty() || !deny_files.is_empty() {
            s.push_str("(deny file-write*\n");
            for d in &deny_dirs {
                s.push_str("  (subpath ");
                s.push_str(&sbpl_escape(d));
                s.push_str(")\n");
            }
            for f in &deny_files {
                s.push_str("  (literal ");
                s.push_str(&sbpl_escape(f));
                s.push_str(")\n");
            }
            s.push_str(")\n");
        }

        let deny_unlink = expand_paths(&self.deny_unlink_dirs);
        if !deny_unlink.is_empty() {
            s.push_str("(deny file-write-unlink\n");
            for d in &deny_unlink {
                s.push_str("  (literal ");
                s.push_str(&sbpl_escape(d));
                s.push_str(")\n");
            }
            s.push_str(")\n");
        }

        let allow_dirs = expand_paths(&self.allow_write_dirs);
        if !allow_dirs.is_empty() {
            s.push_str("(allow file-write*\n");
            for d in &allow_dirs {
                s.push_str("  (subpath ");
                s.push_str(&sbpl_escape(d));
                s.push_str(")\n");
            }
            s.push_str(")\n");
        }
        s
    }

    /// Build `bwrap` (`bubblewrap`) arguments enforcing this policy on Linux.
    /// Existing `deny_unlink_dirs` (`.git` dirs) are bound as mountpoints first so they cannot
    /// be renamed or unlinked (`EBUSY`), then existing denied paths are overlaid with
    /// `--ro-bind`, and finally `allow_write_dirs` are re-bound writable with `--bind`.
    pub fn bwrap_args(&self, program: &Path, args: &[OsString]) -> Vec<OsString> {
        let mut out: Vec<OsString> = vec![
            "--die-with-parent".into(),
            "--dev-bind".into(),
            "/".into(),
            "/".into(),
        ];

        let mut pinned_dirs: BTreeSet<PathBuf> = BTreeSet::new();
        for p in &self.deny_unlink_dirs {
            if p.is_dir() {
                pinned_dirs.insert(p.clone());
                if let Ok(c) = std::fs::canonicalize(p) {
                    pinned_dirs.insert(c);
                }
            }
        }
        for p in pinned_dirs {
            out.push("--bind".into());
            out.push(p.as_os_str().to_os_string());
            out.push(p.as_os_str().to_os_string());
        }

        let mut ro_paths: BTreeSet<PathBuf> = BTreeSet::new();
        for p in self
            .deny_write_dirs
            .iter()
            .chain(self.deny_write_files.iter())
        {
            if p.exists() {
                ro_paths.insert(p.clone());
                if let Ok(c) = std::fs::canonicalize(p) {
                    ro_paths.insert(c);
                }
            }
        }
        for p in ro_paths {
            out.push("--ro-bind".into());
            out.push(p.as_os_str().to_os_string());
            out.push(p.as_os_str().to_os_string());
        }

        let mut rw_paths: BTreeSet<PathBuf> = BTreeSet::new();
        for p in &self.allow_write_dirs {
            if p.exists() {
                rw_paths.insert(p.clone());
                if let Ok(c) = std::fs::canonicalize(p) {
                    rw_paths.insert(c);
                }
            }
        }
        for p in rw_paths {
            out.push("--bind".into());
            out.push(p.as_os_str().to_os_string());
            out.push(p.as_os_str().to_os_string());
        }

        out.push("--".into());
        out.push(program.as_os_str().to_os_string());
        out.extend(args.iter().cloned());
        out
    }

    /// Protected paths that do not exist on disk yet and therefore cannot be overlaid with
    /// `bwrap --ro-bind` on Linux.
    pub fn missing_linux_paths(&self) -> Vec<PathBuf> {
        self.deny_write_dirs
            .iter()
            .chain(self.deny_write_files.iter())
            .filter(|p| !p.exists())
            .cloned()
            .collect()
    }

    /// Locate a usable `bwrap` binary on Linux.
    pub fn resolve_bwrap(&self) -> Option<PathBuf> {
        if let Some(p) = &self.bwrap
            && p.is_file()
        {
            return Some(p.clone());
        }
        for candidate in [
            "/run/current-system/sw/bin/bwrap",
            "/usr/bin/bwrap",
            "/bin/bwrap",
        ] {
            let p = PathBuf::from(candidate);
            if p.is_file() {
                return Some(p);
            }
        }
        None
    }

    /// Name of the OS confinement backend used on this platform.
    pub fn backend_name() -> &'static str {
        #[cfg(target_os = "macos")]
        {
            "macos-seatbelt"
        }
        #[cfg(target_os = "linux")]
        {
            "linux-bwrap"
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            "unsupported"
        }
    }

    /// Probe whether OS-level confinement is usable in this runtime environment, returning
    /// an actionable error naming the backend and failure reason when unavailable.
    pub fn probe(&self) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            let sb = Path::new("/usr/bin/sandbox-exec");
            if !sb.is_file() {
                return Err(format!("macos-seatbelt: {} not found", sb.display()));
            }
            let out = std::process::Command::new(sb)
                .args(["-p", "(version 1)(allow default)", "/usr/bin/true"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output()
                .map_err(|e| format!("macos-seatbelt: failed to run {}: {e}", sb.display()))?;
            if out.status.success() {
                Ok(())
            } else {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                Err(format!(
                    "macos-seatbelt probe failed (exit {:?}): {}",
                    out.status.code(),
                    if stderr.is_empty() {
                        "sandbox_apply denied (possible nested sandbox)"
                    } else {
                        &stderr
                    }
                ))
            }
        }
        #[cfg(target_os = "linux")]
        {
            let bwrap = self.resolve_bwrap().ok_or_else(|| {
                "linux-bwrap: bwrap binary not found (set NIX3CODE_BWRAP or use the Nix package)"
                    .to_owned()
            })?;
            let out = std::process::Command::new(&bwrap)
                .args(["--ro-bind", "/", "/", "--", "/bin/sh", "-c", "exit 0"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output()
                .map_err(|e| format!("linux-bwrap: failed to run {}: {e}", bwrap.display()))?;
            if out.status.success() {
                Ok(())
            } else {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                Err(format!(
                    "linux-bwrap probe failed using {} (exit {:?}): {}",
                    bwrap.display(),
                    out.status.code(),
                    if stderr.is_empty() {
                        "unprivileged user namespaces unavailable or blocked"
                    } else {
                        &stderr
                    }
                ))
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            Err("OS process confinement is not implemented for this platform".into())
        }
    }

    /// Check whether OS-level confinement is available in this runtime environment.
    pub fn probe_available(&self) -> bool {
        self.probe().is_ok()
    }

    /// Build a [`tokio::process::Command`] wrapped in this OS confinement policy.
    /// Fails closed (returns `Err`) if confinement was requested but the platform backend
    /// cannot be constructed — never silently downgrading to an unconfined launch.
    pub fn command(&self, program: &Path, args: &[OsString]) -> std::io::Result<Command> {
        if self.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "confinement policy is empty; refusing unconfined launch",
            ));
        }

        #[cfg(target_os = "macos")]
        {
            let sb = Path::new("/usr/bin/sandbox-exec");
            if !sb.is_file() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("macos-seatbelt: {} not found", sb.display()),
                ));
            }
            let mut cmd = Command::new(sb);
            cmd.arg("-p")
                .arg(self.seatbelt_profile())
                .arg(program)
                .args(args);
            Ok(cmd)
        }

        #[cfg(target_os = "linux")]
        {
            let bwrap = self.resolve_bwrap().ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "linux-bwrap: bwrap binary not found (set NIX3CODE_BWRAP or use the Nix package)",
                )
            })?;
            let mut cmd = Command::new(bwrap);
            cmd.args(self.bwrap_args(program, args));
            Ok(cmd)
        }

        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "OS process confinement is not implemented for this platform",
            ))
        }
    }
}

/// Build either a confined or explicitly unconfined [`Command`] depending on `confinement`.
/// Never silently falls back from `Some(policy)` to unconfined execution.
pub fn build_command(
    confinement: Option<&ConfinementPolicy>,
    program: &Path,
    args: &[OsString],
) -> std::io::Result<Command> {
    match confinement {
        Some(policy) => policy.command(program, args),
        None => {
            let mut cmd = Command::new(program);
            cmd.args(args);
            Ok(cmd)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);
    impl Scratch {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "nc-confine-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn seatbelt_profile_orders_deny_before_allow_and_escapes_quotes() {
        let policy = ConfinementPolicy {
            deny_write_dirs: vec![
                PathBuf::from("/tmp/repo/.provable"),
                PathBuf::from("/home/u/.nix3code"),
            ],
            deny_write_files: vec![PathBuf::from("/tmp/repo \"q\"/.git/config")],
            deny_unlink_dirs: vec![PathBuf::from("/tmp/repo/.git")],
            allow_write_dirs: vec![PathBuf::from("/home/u/.nix3code/accounts/a1")],
            bwrap: None,
        };
        let profile = policy.seatbelt_profile();
        assert!(profile.starts_with("(version 1)\n(allow default)\n"));
        let deny_pos = profile.find("(deny file-write*").unwrap();
        let unlink_pos = profile.find("(deny file-write-unlink").unwrap();
        let allow_pos = profile.find("(allow file-write*").unwrap();
        assert!(deny_pos < unlink_pos);
        assert!(unlink_pos < allow_pos);
        assert!(profile.contains("\\\"q\\\"/.git/config"));
        assert!(profile.contains("(subpath \"/home/u/.nix3code/accounts/a1\")"));
    }

    #[test]
    fn bwrap_args_overlays_ro_bind_before_rw_allow_subtrees() {
        let tmp = Scratch::new("bwrap-args");
        let home = tmp.0.join("nix3code");
        let acct = home.join("accounts/a1");
        let git_dir = tmp.0.join("repo/.git");
        let prov = tmp.0.join("repo/.provable");
        std::fs::create_dir_all(&acct).unwrap();
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::create_dir_all(&prov).unwrap();
        let git_cfg = git_dir.join("config");
        std::fs::write(&git_cfg, "[core]\n").unwrap();

        let policy = ConfinementPolicy {
            deny_write_dirs: vec![prov.clone(), home.clone()],
            deny_write_files: vec![git_cfg.clone(), tmp.0.join("repo/.provable-missing")],
            deny_unlink_dirs: vec![git_dir.clone()],
            allow_write_dirs: vec![acct.clone()],
            bwrap: Some(PathBuf::from("/usr/bin/bwrap")),
        };
        assert_eq!(
            policy.missing_linux_paths(),
            vec![tmp.0.join("repo/.provable-missing")]
        );
        let args = policy.bwrap_args(Path::new("/bin/sh"), &[OsString::from("-c")]);
        let strs: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let first_bind_idx = strs.iter().position(|s| s == "--bind").unwrap();
        let ro_idx = strs.iter().position(|s| s == "--ro-bind").unwrap();
        let last_bind_idx = strs.iter().rposition(|s| s == "--bind").unwrap();
        let sep_idx = strs.iter().position(|s| s == "--").unwrap();
        assert!(
            first_bind_idx < ro_idx,
            "deny_unlink_dirs must be bound as mountpoints before --ro-bind"
        );
        assert!(
            ro_idx < last_bind_idx,
            "allow_write_dirs must be re-bound after --ro-bind"
        );
        assert!(last_bind_idx < sep_idx);
        assert_eq!(strs[sep_idx + 1], "/bin/sh");
    }

    #[tokio::test]
    async fn live_kernel_confinement_blocks_protected_writes_and_allows_worktree() {
        let policy_probe = ConfinementPolicy::default();
        if !policy_probe.probe_available() {
            // Inside a nested provable/CI sandbox where OS kernels forbid nested confinement.
            return;
        }

        let tmp = Scratch::new("live");
        let repo = tmp.0.join("repo");
        let git_dir = repo.join(".git");
        let hooks = git_dir.join("hooks");
        let provable_dir = repo.join(".provable");
        let cache_dir = tmp.0.join("provable-cache");
        let home = tmp.0.join("nix3code");
        let acct = home.join("accounts/a1");
        let target = home.join("cargo-target/p1");
        for d in [&hooks, &provable_dir, &cache_dir, &acct, &target] {
            std::fs::create_dir_all(d).unwrap();
        }
        let git_config = git_dir.join("config");
        std::fs::write(&git_config, "[core]\n\trepositoryformatversion = 0\n").unwrap();
        let state_db = home.join("state.sqlite");
        std::fs::write(&state_db, "db").unwrap();

        let policy = ConfinementPolicy {
            deny_write_dirs: vec![
                provable_dir.clone(),
                repo.join(".provable-future"),
                hooks.clone(),
                cache_dir.clone(),
                home.clone(),
            ],
            deny_write_files: vec![git_config.clone(), git_dir.join("config.lock")],
            deny_unlink_dirs: vec![git_dir.clone()],
            allow_write_dirs: vec![acct.clone(), target.clone()],
            bwrap: None,
        };

        // Pure POSIX shell builtins/redirections so this works with minimal PATH.
        let script = format!(
            "set -u\n\
             (echo ok > \"{repo}/src.txt\") 2>/dev/null || exit 11\n\
             (echo ok > \"{git}/index.lock\") 2>/dev/null || exit 12\n\
             (echo ok > \"{acct}/token.json\") 2>/dev/null || exit 13\n\
             (echo ok > \"{target}/artifact\") 2>/dev/null || exit 14\n\
             (echo evil >> \"{cfg}\") 2>/dev/null && exit 21\n\
             (echo evil > \"{hooks}/pre-commit\") 2>/dev/null && exit 22\n\
             (echo evil > \"{prov}/forged.json\") 2>/dev/null && exit 23\n\
             (echo evil > \"{cache}/forged\") 2>/dev/null && exit 24\n\
             (echo evil >> \"{db}\") 2>/dev/null && exit 25\n\
             {extra_macos}\
             exit 0\n",
            repo = repo.display(),
            git = git_dir.display(),
            acct = acct.display(),
            target = target.display(),
            cfg = git_config.display(),
            hooks = hooks.display(),
            prov = provable_dir.display(),
            cache = cache_dir.display(),
            db = state_db.display(),
            extra_macos = if cfg!(target_os = "macos") {
                format!(
                    "(mkdir \"{repo}/.provable-future\") 2>/dev/null && exit 26\n\
                     (mv \"{git}\" \"{repo}/.git.bak\") 2>/dev/null && exit 27\n",
                    repo = repo.display(),
                    git = git_dir.display(),
                )
            } else {
                String::new()
            },
        );

        let mut cmd = policy
            .command(
                Path::new("/bin/sh"),
                &[OsString::from("-c"), OsString::from(script)],
            )
            .expect("confined command builds");
        let status = cmd.status().await.unwrap();
        assert!(
            status.success(),
            "live confinement check failed with code {:?}",
            status.code()
        );
    }

    #[test]
    fn empty_policy_refuses_silent_unconfined_command_construction() {
        let policy = ConfinementPolicy::default();
        let err = policy
            .command(Path::new("/bin/sh"), &[])
            .expect_err("empty policy must fail closed");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }
}
