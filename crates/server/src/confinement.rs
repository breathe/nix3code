//! Server-side construction of per-session OS confinement policies (`nc_agent::ConfinementPolicy`).
//!
//! Protects `.provable/`, `~/.cache/provable`, `~/.config/provable`, `.git/config`,
//! `.git/hooks` (across both worktrees and their common git directory), and `<nix3code_home>`
//! while keeping full general-purpose Unix tools, `/nix/store`, the thread worktree, the
//! thread's own `config_dir`, and an isolated per-project `CARGO_TARGET_DIR` writable.

use std::path::{Path, PathBuf};

use nc_agent::ConfinementPolicy;

fn env_nonempty<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
    env.iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
        .filter(|v| !v.is_empty())
}

fn protect_git_dir(git_dir: &Path, is_worktree: bool, policy: &mut ConfinementPolicy) {
    let hooks = git_dir.join("hooks");
    // Ensure `.git/hooks` exists inside the git metadata dir (invisible to `git status`) so
    // Linux `bwrap --ro-bind` can always overlay it read-only even on minimal repos.
    if git_dir.is_dir() && !hooks.exists() {
        let _ = std::fs::create_dir_all(&hooks);
    }
    let config = git_dir.join("config");
    // Main/common `.git` directories always have a `config` file; linked worktree gitdirs
    // normally inherit `commondir/config` unless `extensions.worktreeConfig` is enabled.
    if !is_worktree || config.exists() {
        policy.deny_write_files.push(config);
    } else {
        policy.optional_deny_write_files.push(config);
    }
    let worktree_cfg = git_dir.join("config.worktree");
    if worktree_cfg.exists() {
        policy.deny_write_files.push(worktree_cfg);
    } else {
        policy.optional_deny_write_files.push(worktree_cfg);
    }
    // `config.lock` is legitimately absent whenever git is not actively editing config.
    policy
        .optional_deny_write_files
        .push(git_dir.join("config.lock"));
    policy.deny_write_dirs.push(hooks);
    policy.deny_unlink_dirs.push(git_dir.to_path_buf());
}

fn gitignore_ignores_provable(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join(".gitignore")).is_ok_and(|text| {
        text.lines().any(|line| {
            let trimmed = line.trim().trim_start_matches('/').trim_end_matches('/');
            trimmed == ".provable"
        })
    })
}

/// Inspect `<dir>/.git` (whether a normal git directory or a worktree `gitdir:` file) and
/// protect its config, hooks, and commondir from agent writes.
fn protect_workspace(dir: &Path, policy: &mut ConfinementPolicy) {
    let provable_dir = dir.join(".provable");
    // If `.provable` already exists or `.gitignore` ignores `.provable`, require protection:
    // on Linux, pre-create `.provable` (invisible to `git status`) so `bwrap --ro-bind` always
    // mounts it read-only; if pre-creation fails, launch fails closed. In non-Provable repos
    // that do not ignore `.provable`, keep it optional so we never dirty `git status`.
    if provable_dir.exists() || gitignore_ignores_provable(dir) {
        if cfg!(target_os = "linux") && !provable_dir.exists() {
            let _ = std::fs::create_dir_all(&provable_dir);
        }
        policy.deny_write_dirs.push(provable_dir);
    } else {
        policy.optional_deny_write_dirs.push(provable_dir);
    }

    let dot_git = dir.join(".git");
    if dot_git.is_dir() {
        protect_git_dir(&dot_git, false, policy);
    } else if dot_git.is_file() {
        // Git worktree pointer file (`gitdir: /path/to/repo/.git/worktrees/<name>`).
        policy.deny_write_files.push(dot_git.clone());
        if let Ok(content) = std::fs::read_to_string(&dot_git)
            && let Some(raw) = content
                .lines()
                .find_map(|l| l.trim().strip_prefix("gitdir:"))
        {
            let raw = raw.trim();
            let wt_git = if Path::new(raw).is_absolute() {
                PathBuf::from(raw)
            } else {
                dir.join(raw)
            };
            protect_git_dir(&wt_git, true, policy);

            let commondir_file = wt_git.join("commondir");
            if let Ok(common_raw) = std::fs::read_to_string(&commondir_file) {
                let common_raw = common_raw.trim();
                if !common_raw.is_empty() {
                    let common = if Path::new(common_raw).is_absolute() {
                        PathBuf::from(common_raw)
                    } else {
                        wt_git.join(common_raw)
                    };
                    protect_git_dir(&common, false, policy);
                }
            }
        }
    }
}

/// Ensure a host-level protected directory (outside any git repo) exists on Linux so
/// `bwrap --ro-bind` can always overlay it, and mark it required.
fn protect_host_dir(dir: PathBuf, policy: &mut ConfinementPolicy) {
    if cfg!(target_os = "linux") && !dir.exists() {
        let _ = std::fs::create_dir_all(&dir);
    }
    policy.deny_write_dirs.push(dir);
}

/// Verify that a confinement policy can be enforced before launching an agent process.
/// Fails closed if either the OS sandbox probe failed or (when `enforce_linux_paths` is true)
/// any required protected path is missing on disk.
pub fn verify_policy_for_launch(
    policy: &ConfinementPolicy,
    probe_res: &Result<(), String>,
    enforce_linux_paths: bool,
) -> Result<(), String> {
    if let Err(reason) = probe_res {
        return Err(format!(
            "OS process confinement is required but unavailable ({reason}). Fix the host sandbox environment or explicitly start `nix3code serve --allow-unconfined` if you accept unconfined agent execution."
        ));
    }
    if enforce_linux_paths && let Err(reason) = policy.validate_linux_paths() {
        return Err(format!(
            "OS process confinement cannot protect required paths on Linux ({reason}). Create or fix permissions on the missing paths, or explicitly start `nix3code serve --allow-unconfined` if you accept unconfined agent execution."
        ));
    }
    Ok(())
}

/// Build the per-session OS confinement policy and isolated `CARGO_TARGET_DIR` for a thread.
#[allow(clippy::too_many_arguments)]
pub fn build_session_policy(
    server_home: &Path,
    project_id: &str,
    project_root: &Path,
    cwd: &Path,
    add_dirs: &[PathBuf],
    account_config_dir: &Path,
    host_env: &[(String, String)],
    bwrap: Option<PathBuf>,
) -> (ConfinementPolicy, PathBuf) {
    let cargo_target_dir = server_home.join("cargo-target").join(project_id);
    let _ = std::fs::create_dir_all(&cargo_target_dir);
    let _ = std::fs::create_dir_all(account_config_dir);

    let mut policy = ConfinementPolicy {
        bwrap,
        ..Default::default()
    };

    // 1. Protect `.provable/`, `.git/config`, and `.git/hooks` across cwd, project root, and add_dirs.
    protect_workspace(cwd, &mut policy);
    if project_root != cwd {
        protect_workspace(project_root, &mut policy);
    }
    for dir in add_dirs {
        protect_workspace(dir, &mut policy);
    }

    // 2. Protect Provable's cache dir (unsigned local pass store), config dir (machine.json),
    //    and nix3code's declarative config dir (`~/.config/nix3code/{server,client}.json`).
    if let Ok(status_file) = crate::evidence::locate_status_file(host_env)
        && let Some(cache_dir) = status_file.parent()
    {
        protect_host_dir(cache_dir.to_path_buf(), &mut policy);
    }
    if let Some(cfg_dir) = env_nonempty(host_env, "XDG_CONFIG_HOME")
        .map(|d| PathBuf::from(d).join("provable"))
        .or_else(|| {
            env_nonempty(host_env, "HOME").map(|h| PathBuf::from(h).join(".config/provable"))
        })
    {
        protect_host_dir(cfg_dir, &mut policy);
    }
    if let Some(nc_cfg_dir) = env_nonempty(host_env, "XDG_CONFIG_HOME")
        .map(|d| PathBuf::from(d).join("nix3code"))
        .or_else(|| {
            env_nonempty(host_env, "HOME").map(|h| PathBuf::from(h).join(".config/nix3code"))
        })
    {
        protect_host_dir(nc_cfg_dir, &mut policy);
    }

    // 3. Protect nix3code server state (`state.sqlite`, `root.key`, sibling accounts), re-allowing
    //    only this session's account config dir and isolated Cargo target directory.
    policy.private_dirs.push(server_home.to_path_buf());
    // Keep native CLI state, T3 Code state (`~/.t3`), and retired recorder profiles out of the sandbox.
    if let Some(home) = env_nonempty(host_env, "HOME") {
        for name in [".codex", ".gemini", ".claude", ".t3", ".nix-code/accounts"] {
            let native = Path::new(home).join(name);
            if native.is_dir() && !account_config_dir.starts_with(&native) {
                policy.private_dirs.push(native);
            }
        }
    }
    for name in ["shims", "clis"] {
        let path = server_home.join(name);
        if path.exists() {
            policy.read_only.push(path);
        }
    }
    // A project may be a subdirectory inside worktrees/<repo>/<name>.
    let worktrees = server_home.join("worktrees");
    if let Ok(relative) = cwd.strip_prefix(&worktrees) {
        let mut parts = relative.components();
        if let (
            Some(std::path::Component::Normal(repo)),
            Some(std::path::Component::Normal(name)),
        ) = (parts.next(), parts.next())
        {
            let root = worktrees.join(repo).join(name);
            if root != cwd {
                protect_workspace(&root, &mut policy);
            }
            policy.allow_write_dirs.push(root);
        }
    }
    policy
        .allow_write_dirs
        .push(account_config_dir.to_path_buf());
    policy.allow_write_dirs.push(cargo_target_dir.clone());

    (policy, cargo_target_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!("nc-srv-confine-{}", uuid::Uuid::new_v4()));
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
    fn worktree_policy_protects_both_worktree_and_common_git_config_and_hooks() {
        let tmp = Scratch::new();
        let main_repo = tmp.0.join("main-repo");
        let common_git = main_repo.join(".git");
        let wt_git = common_git.join("worktrees/wt1");
        let wt_dir = tmp.0.join("nix3code-home/worktrees/repo/wt1");
        let server_home = tmp.0.join("nix3code-home");
        let acct = server_home.join("accounts/acct1");
        std::fs::create_dir_all(common_git.join("hooks")).unwrap();
        std::fs::create_dir_all(wt_git.join("hooks")).unwrap();
        std::fs::create_dir_all(&wt_dir).unwrap();
        std::fs::write(common_git.join("config"), "[core]\n").unwrap();
        std::fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            wt_dir.join(".git"),
            format!("gitdir: {}\n", wt_git.display()),
        )
        .unwrap();
        std::fs::write(main_repo.join(".gitignore"), ".provable\n").unwrap();
        std::fs::write(wt_dir.join(".gitignore"), ".provable\n").unwrap();

        let env = vec![("HOME".into(), tmp.0.to_string_lossy().into_owned())];
        let (policy, cargo_target) = build_session_policy(
            &server_home,
            "proj1",
            &main_repo,
            &wt_dir.join("subproject"),
            &[],
            &acct,
            &env,
            None,
        );

        assert!(policy.allow_write_dirs.contains(&wt_dir));
        assert!(policy.deny_write_dirs.contains(&wt_dir.join(".provable")));
        assert!(
            policy
                .deny_write_dirs
                .contains(&main_repo.join(".provable"))
        );
        assert!(policy.deny_write_files.contains(&wt_dir.join(".git")));
        assert!(
            policy
                .optional_deny_write_files
                .contains(&wt_git.join("config"))
        );
        assert!(policy.deny_write_dirs.contains(&wt_git.join("hooks")));
        assert!(policy.deny_write_files.contains(&common_git.join("config")));
        assert!(policy.deny_write_dirs.contains(&common_git.join("hooks")));
        assert!(
            policy
                .deny_write_dirs
                .contains(&tmp.0.join(".cache/provable"))
        );
        assert!(
            policy
                .deny_write_dirs
                .contains(&tmp.0.join(".config/provable"))
        );
        assert!(
            policy
                .deny_write_dirs
                .contains(&tmp.0.join(".config/nix3code"))
        );
        assert!(policy.private_dirs.contains(&server_home));
        assert!(policy.allow_write_dirs.contains(&acct));
        assert!(policy.allow_write_dirs.contains(&cargo_target));
        assert!(cargo_target.is_dir());

        #[cfg(target_os = "linux")]
        assert!(
            policy.validate_linux_paths().is_ok(),
            "linux policy should pre-create and satisfy all required paths: {:?}",
            policy.missing_required_linux_paths()
        );
    }

    #[test]
    fn verify_policy_for_launch_refuses_missing_required_linux_paths_and_allows_non_provable_repo()
    {
        let tmp = Scratch::new();
        let plain_repo = tmp.0.join("plain-repo");
        let git_dir = plain_repo.join(".git");
        let server_home = tmp.0.join("nix3code-home");
        let acct = server_home.join("accounts/acct1");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(git_dir.join("config"), "[core]\n").unwrap();
        std::fs::create_dir_all(tmp.0.join(".cache/provable")).unwrap();
        std::fs::create_dir_all(tmp.0.join(".config/provable")).unwrap();
        std::fs::create_dir_all(tmp.0.join(".config/nix3code")).unwrap();

        let env = vec![("HOME".into(), tmp.0.to_string_lossy().into_owned())];
        let (policy, _) = build_session_policy(
            &server_home,
            "proj1",
            &plain_repo,
            &plain_repo,
            &[],
            &acct,
            &env,
            None,
        );
        // Non-Provable repo has `.provable` in optional (legitimately absent, doesn't dirty git).
        assert!(
            policy
                .optional_deny_write_dirs
                .contains(&plain_repo.join(".provable"))
        );
        assert!(
            verify_policy_for_launch(&policy, &Ok(()), true).is_ok(),
            "legitimately absent optional paths must not refuse launch"
        );

        // Removing a required protected file (`.git/config`) must fail closed with diagnostics.
        std::fs::remove_file(git_dir.join("config")).unwrap();
        let err = verify_policy_for_launch(&policy, &Ok(()), true)
            .expect_err("missing required .git/config must fail closed on Linux");
        assert!(err.contains("cannot protect required paths on Linux"));
        assert!(err.contains(&git_dir.join("config").display().to_string()));
        assert!(err.contains("--allow-unconfined"));
    }

    #[tokio::test]
    async fn required_confinement_fails_closed_when_probe_fails_and_catalog_reports_boundary() {
        let tmp = Scratch::new();
        let repo = tmp.0.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let cfg = crate::Config {
            home: tmp.0.join("home"),
            claude: PathBuf::from("/usr/bin/false"),
            git: PathBuf::from("git"),
            env: vec![("HOME".into(), tmp.0.to_string_lossy().into_owned())],
            permission_mode: "default".into(),
            interrupt_grace: std::time::Duration::from_secs(1),
        };
        let engine = crate::Engine::open(cfg, std::sync::Arc::new(crate::ProcessLauncher)).unwrap();
        assert_eq!(engine.catalog().confinement, "unconfined");

        engine.set_confinement_mode(crate::ConfinementMode::Required);
        assert_eq!(
            engine.catalog().confinement,
            nc_agent::ConfinementPolicy::backend_name()
        );
        // Simulate an unavailable OS confinement backend (e.g. broken sandbox-exec or blocked userns).
        *engine.inner.confinement_probe.lock().unwrap() =
            Some(Err("simulated probe failure".into()));

        let acct = engine.add_account("work").unwrap();
        let proj = engine.add_project(&repo, "repo").unwrap();
        let thread = engine.create_thread(&proj, &acct, "test", "haiku").unwrap();
        let err = engine.send(&thread, "hello").await.unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("OS process confinement is required but unavailable"),
            "unexpected error: {msg}"
        );
        assert!(msg.contains("simulated probe failure"));
        assert!(msg.contains("--allow-unconfined"));
    }

    #[test]
    fn masks_t3_and_native_cli_state_dirs_when_present() {
        let tmp = Scratch::new();
        let fake_home = tmp.0.join("user-home");
        let server_home = fake_home.join(".nix3code");
        let repo = fake_home.join("repo");
        let account = server_home.join("accounts/a1");
        let t3_dir = fake_home.join(".t3");
        let codex_dir = fake_home.join(".codex");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&account).unwrap();
        std::fs::create_dir_all(&t3_dir).unwrap();
        std::fs::create_dir_all(&codex_dir).unwrap();

        let host_env = vec![("HOME".into(), fake_home.to_string_lossy().into_owned())];
        let (policy, _) = build_session_policy(
            &server_home,
            "p1",
            &repo,
            &repo,
            &[],
            &account,
            &host_env,
            None,
        );
        assert!(
            policy.private_dirs.contains(&t3_dir),
            "~/.t3 must be masked in private_dirs"
        );
        assert!(policy.private_dirs.contains(&codex_dir));
        assert!(policy.private_dirs.contains(&server_home));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn engine_send_refuses_launch_when_required_linux_protected_path_is_missing() {
        let tmp = Scratch::new();
        let repo = tmp.0.join("broken-git-repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        // Deliberately omit `.git/config` so a required git protected path is missing on Linux.
        let cfg = crate::Config {
            home: tmp.0.join("home"),
            claude: PathBuf::from("/usr/bin/false"),
            git: PathBuf::from("git"),
            env: vec![("HOME".into(), tmp.0.to_string_lossy().into_owned())],
            permission_mode: "default".into(),
            interrupt_grace: std::time::Duration::from_secs(1),
        };
        let engine = crate::Engine::open(cfg, std::sync::Arc::new(crate::ProcessLauncher)).unwrap();
        engine.set_confinement_mode(crate::ConfinementMode::Required);
        *engine.inner.confinement_probe.lock().unwrap() = Some(Ok(()));

        let acct = engine.add_account("work").unwrap();
        let proj = engine.add_project(&repo, "broken-git-repo").unwrap();
        let thread = engine.create_thread(&proj, &acct, "test", "haiku").unwrap();
        let err = engine.send(&thread, "hello").await.unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("cannot protect required paths on Linux"),
            "expected fail-closed Linux path refusal, got: {msg}"
        );
        assert!(
            msg.contains(".git/config"),
            "missing path diagnostic: {msg}"
        );
    }
}
