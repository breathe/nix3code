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

fn protect_git_dir(git_dir: &Path, policy: &mut ConfinementPolicy) {
    let hooks = git_dir.join("hooks");
    // Ensure `.git/hooks` exists inside the git metadata dir (invisible to `git status`) so
    // Linux `bwrap --ro-bind` can always overlay it read-only even on minimal repos.
    if git_dir.is_dir() && !hooks.exists() {
        let _ = std::fs::create_dir_all(&hooks);
    }
    policy.deny_write_files.push(git_dir.join("config"));
    policy.deny_write_files.push(git_dir.join("config.lock"));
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
    // On Linux, `bwrap --ro-bind` requires an existing mountpoint. If the repo already ignores
    // `.provable` in `.gitignore` and has a `flake.nix`, pre-create `.provable` cleanly (without
    // dirtying `git status`) so `bwrap` locks it read-only immediately.
    if cfg!(target_os = "linux")
        && !provable_dir.exists()
        && dir.join("flake.nix").is_file()
        && gitignore_ignores_provable(dir)
    {
        let _ = std::fs::create_dir_all(&provable_dir);
    }
    policy.deny_write_dirs.push(provable_dir);

    let dot_git = dir.join(".git");
    if dot_git.is_dir() {
        protect_git_dir(&dot_git, policy);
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
            protect_git_dir(&wt_git, policy);

            let commondir_file = wt_git.join("commondir");
            if let Ok(common_raw) = std::fs::read_to_string(&commondir_file) {
                let common_raw = common_raw.trim();
                if !common_raw.is_empty() {
                    let common = if Path::new(common_raw).is_absolute() {
                        PathBuf::from(common_raw)
                    } else {
                        wt_git.join(common_raw)
                    };
                    protect_git_dir(&common, policy);
                }
            }
        }
    }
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

    // 2. Protect Provable's cache dir (unsigned local pass store) and config dir (machine.json).
    if let Ok(status_file) = crate::evidence::locate_status_file(host_env)
        && let Some(cache_dir) = status_file.parent()
    {
        if cfg!(target_os = "linux")
            && !cache_dir.exists()
            && cache_dir.parent().is_some_and(Path::is_dir)
        {
            let _ = std::fs::create_dir_all(cache_dir);
        }
        policy.deny_write_dirs.push(cache_dir.to_path_buf());
    }
    if let Some(cfg_dir) = env_nonempty(host_env, "XDG_CONFIG_HOME")
        .map(|d| PathBuf::from(d).join("provable"))
        .or_else(|| {
            env_nonempty(host_env, "HOME").map(|h| PathBuf::from(h).join(".config/provable"))
        })
    {
        if cfg!(target_os = "linux")
            && !cfg_dir.exists()
            && cfg_dir.parent().is_some_and(Path::is_dir)
        {
            let _ = std::fs::create_dir_all(&cfg_dir);
        }
        policy.deny_write_dirs.push(cfg_dir);
    }
    // Protect declarative nix3code config directory (`~/.config/nix3code/{server,client}.json`).
    if let Some(nc_cfg_dir) = env_nonempty(host_env, "XDG_CONFIG_HOME")
        .map(|d| PathBuf::from(d).join("nix3code"))
        .or_else(|| {
            env_nonempty(host_env, "HOME").map(|h| PathBuf::from(h).join(".config/nix3code"))
        })
    {
        policy.deny_write_dirs.push(nc_cfg_dir);
    }

    // 3. Protect nix3code server state (`state.sqlite`, `root.key`, sibling accounts), re-allowing
    //    only this session's account config dir and isolated Cargo target directory.
    policy.deny_write_dirs.push(server_home.to_path_buf());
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
        let wt_dir = tmp.0.join("worktrees/wt1");
        let server_home = tmp.0.join("nix3code-home");
        let acct = server_home.join("accounts/acct1");
        std::fs::create_dir_all(common_git.join("hooks")).unwrap();
        std::fs::create_dir_all(wt_git.join("hooks")).unwrap();
        std::fs::create_dir_all(&wt_dir).unwrap();
        std::fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            wt_dir.join(".git"),
            format!("gitdir: {}\n", wt_git.display()),
        )
        .unwrap();

        let env = vec![("HOME".into(), tmp.0.to_string_lossy().into_owned())];
        let (policy, cargo_target) = build_session_policy(
            &server_home,
            "proj1",
            &main_repo,
            &wt_dir,
            &[],
            &acct,
            &env,
            None,
        );

        assert!(policy.deny_write_dirs.contains(&wt_dir.join(".provable")));
        assert!(
            policy
                .deny_write_dirs
                .contains(&main_repo.join(".provable"))
        );
        assert!(policy.deny_write_files.contains(&wt_dir.join(".git")));
        assert!(policy.deny_write_files.contains(&wt_git.join("config")));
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
        assert!(policy.deny_write_dirs.contains(&server_home));
        assert!(policy.allow_write_dirs.contains(&acct));
        assert!(policy.allow_write_dirs.contains(&cargo_target));
        assert!(cargo_target.is_dir());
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

        let acct = engine.add_account("work", None).unwrap();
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
}
