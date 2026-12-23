//! End-to-end security tests for host-side Provable boundary tools (`provable_prove`,
//! `provable_admit`), flake privileged-declaration diff checks (`host`/`network`/`borrows`),
//! revocable SQLite capability grants, commit-pinned admission (TOCTOU defense), and host-side
//! Git hook/fsmonitor hardening.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nc_claude::testkit::fake::{Fake, Step};
use nc_claude::{SpawnConfig, Transport};
use nc_protocol::RequestStatus;
use nc_server::{Config, Engine, Launcher};
use serde_json::json;

struct FakeLauncher(Fake);
impl Launcher for FakeLauncher {
    fn launch(&self, cfg: &SpawnConfig) -> std::io::Result<Transport> {
        Ok(self.0.launch(&cfg.start))
    }
}

fn git_run(dir: &Path, args: &[&str]) -> String {
    let out = Command::new(nc_server::testkit::git())
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn write_fake_provable(path: &Path, log_file: &Path) {
    // Pure POSIX shell builtins (works identically on macOS and NixOS without external coreutils).
    let script = format!(
        r#"#!/bin/sh
set -eu
echo "ARGS:$*" >> '{log}'
echo "DYLD:${{DYLD_INSERT_LIBRARIES:-}}" >> '{log}'
echo "LD:${{LD_PRELOAD:-}}" >> '{log}'
echo "GITSSH:${{GIT_SSH_COMMAND:-}}" >> '{log}'
echo "DEVSHELL:${{DEV_FLAKE_VERSION:-}}" >> '{log}'
case "${{1:-}}" in
  shell-env)
    echo "export DEV_FLAKE_VERSION='injected-agent-only'"
    ;;
  prove)
    echo "provable prove ok: $*"
    ;;
  admit)
    echo "provable admit ok: $*"
    ;;
  *)
    echo "unexpected subcommand: $*" >&2
    exit 2
    ;;
esac
"#,
        log = log_file.display()
    );
    std::fs::write(path, script).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

async fn wait_for_request(
    engine: &Engine,
    thread_id: &str,
    tool_name: &str,
) -> nc_protocol::Request {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let d = engine.thread(thread_id).unwrap().unwrap();
        if let Some(r) = d
            .requests
            .iter()
            .find(|r| r.tool_name == tool_name && r.status == RequestStatus::Pending)
        {
            return r.clone();
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for pending {tool_name} request"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

#[tokio::test]
async fn provable_boundary_tools_enforce_pinning_grants_revocation_and_declaration_diffs() {
    let dir = std::env::temp_dir().join(format!("nc-provops-{}", uuid::Uuid::new_v4()));
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();

    // Initialize a git repo with an admitted baseline commit on `refs/provable/channel/main`.
    git_run(&repo, &["init", "-b", "main"]);
    std::fs::write(
        repo.join("flake.nix"),
        "{ checks.unit = { host = false; network = false; }; }\n",
    )
    .unwrap();
    git_run(&repo, &["add", "flake.nix"]);
    git_run(&repo, &["commit", "-m", "initial safe flake"]);
    let base_sha = git_run(&repo, &["rev-parse", "HEAD"]);
    git_run(
        &repo,
        &["update-ref", "refs/provable/channel/main", &base_sha],
    );

    // Plant a malicious git hook in the repo to verify host-side git calls ignore `.git/hooks`.
    let hook_marker = dir.join("hook-ran");
    let hook_path = repo.join(".git/hooks/post-checkout");
    std::fs::write(
        &hook_path,
        format!("#!/bin/sh\necho pwned > '{}'\n", hook_marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755)).unwrap();

    let fake_provable = dir.join("fake-provable");
    let log_file = dir.join("provable.log");
    write_fake_provable(&fake_provable, &log_file);

    let fake = Fake::default();
    let cfg = Config {
        home: dir.join("home"),
        claude: PathBuf::from("/nix/store/fake/bin/claude"),
        git: nc_server::testkit::git(),
        env: vec![
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("HOME".into(), dir.to_string_lossy().into_owned()),
            // Ambient hazardous env vars that must NEVER reach host-side `provable`.
            ("DYLD_INSERT_LIBRARIES".into(), "/evil/dyld.dylib".into()),
            ("LD_PRELOAD".into(), "/evil/preload.so".into()),
            ("GIT_SSH_COMMAND".into(), "/evil/ssh".into()),
        ],
        permission_mode: "default".into(),
        interrupt_grace: Duration::from_millis(200),
    };
    let engine = Engine::open(cfg, Arc::new(FakeLauncher(fake.clone()))).unwrap();
    engine.set_provable(fake_provable);

    let pid = engine.add_project(&repo, "repo").unwrap();
    let acc = engine
        .add_account_for("claude", "personal", None, None)
        .unwrap();
    let tid = engine
        .create_thread(&pid, &acc, "Provable Ops", "haiku")
        .unwrap();

    // Start an active turn so boundary requests have a running turn to attach approval cards to.
    fake.script(vec![Step::Hang("running".into())]);
    engine.send(&tid, "run gate").await.unwrap();
    assert!(
        !hook_marker.exists(),
        "host-side git must ignore repository hooks"
    );

    // 1. Flag smuggling & worktree admission are refused immediately before any prompt.
    assert!(
        engine
            .run_provable_prove(&tid, &["--host".into()], None, Duration::from_secs(5))
            .await
            .is_err()
    );
    assert!(
        engine
            .run_provable_admit(&tid, "main", "worktree", None, Duration::from_secs(5))
            .await
            .is_err()
    );
    assert!(
        engine
            .run_provable_admit(&tid, "--evil", "HEAD", None, Duration::from_secs(5))
            .await
            .is_err()
    );

    // 2. First `provable_prove` prompts the human; approving with `grant_ttl_secs` mints a
    //    revocable grant in SQLite and runs `provable` with a clean host environment.
    let eng_call = engine.clone();
    let tid_call = tid.clone();
    let prove1_task = tokio::spawn(async move {
        eng_call
            .run_provable_prove(&tid_call, &["fmt".into()], None, Duration::from_secs(10))
            .await
    });
    let req1 = wait_for_request(&engine, &tid, "ProvableProve").await;
    engine
        .respond_with(
            &tid,
            &req1.id,
            true,
            Some(json!({ "grant_ttl_secs": 300, "grant_max_uses": 3 })),
            None,
            false,
        )
        .await
        .unwrap();

    let prove1 = prove1_task.await.unwrap().unwrap();
    assert!(prove1.ok);
    assert!(!prove1.declaration_diff.requires_approval);
    let grant_id = prove1.grant_id.clone().expect("scoped grant minted");
    let grants = engine.list_grants(Some(&tid)).unwrap();
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0].id, grant_id);

    // Verify clean host env (no DYLD/LD/GIT_SSH_COMMAND/devShell leak into host `provable`).
    let log_text = std::fs::read_to_string(&log_file).unwrap();
    assert!(log_text.contains("ARGS:prove fmt"));
    assert!(!log_text.contains("/evil/dyld.dylib"));
    assert!(!log_text.contains("/evil/preload.so"));
    assert!(!log_text.contains("/evil/ssh"));
    assert!(!log_text.contains("injected-agent-only"));

    // 3. Second `provable_prove` with unchanged flake consumes the live grant without prompting!
    let prove2 = engine
        .run_provable_prove(&tid, &["clippy".into()], None, Duration::from_secs(5))
        .await
        .unwrap();
    assert!(prove2.ok);
    assert_eq!(prove2.grant_id.as_deref(), Some(grant_id.as_str()));

    // 4. Adding `host = true` to `flake.nix` MUST force fresh human approval EVEN THOUGH the
    //    thread holds a live, unrevoked grant!
    std::fs::write(
        repo.join("flake.nix"),
        "{ checks.unit = { host = true; network = false; }; }\n",
    )
    .unwrap();
    let eng_call = engine.clone();
    let tid_call = tid.clone();
    let prove_exp_task = tokio::spawn(async move {
        eng_call
            .run_provable_prove(&tid_call, &["unit".into()], None, Duration::from_secs(10))
            .await
    });
    let req_exp = wait_for_request(&engine, &tid, "ProvableProve").await;
    assert!(
        req_exp
            .description
            .as_deref()
            .unwrap()
            .contains("PRIVILEGED FLAKE DECLARATIONS CHANGED"),
        "expected privileged declaration warning in approval card, got: {:?}",
        req_exp.description
    );
    // Deny the authority expansion -> must return Err without running provable.
    engine
        .respond_with(
            &tid,
            &req_exp.id,
            false,
            None,
            Some("host=true not approved".into()),
            false,
        )
        .await
        .unwrap();
    let err = prove_exp_task.await.unwrap().unwrap_err();
    assert!(err.to_string().contains("host=true not approved"));

    // Restore safe flake.nix.
    std::fs::write(
        repo.join("flake.nix"),
        "{ checks.unit = { host = false; network = false; }; }\n",
    )
    .unwrap();

    // 5. Revoking the grant immediately takes effect on the very next call (prompts again).
    let revoked = engine.revoke_grant(&grant_id[..8]).unwrap();
    assert_eq!(revoked.as_deref(), Some(grant_id.as_str()));

    let eng_call = engine.clone();
    let tid_call = tid.clone();
    let prove_after_revoke = tokio::spawn(async move {
        eng_call
            .run_provable_prove(&tid_call, &["fmt".into()], None, Duration::from_secs(10))
            .await
    });
    let req_rev = wait_for_request(&engine, &tid, "ProvableProve").await;
    engine.respond(&tid, &req_rev.id, true).await.unwrap();
    let res_rev = prove_after_revoke.await.unwrap().unwrap();
    assert!(res_rev.ok);
    assert_eq!(res_rev.grant_id, None, "one-shot allow mints no grant");

    // 6. Commit-pinned `provable_admit`: resolves HEAD to full SHA, shows SHA & deployment
    //    warning on the approval card, and invokes `provable admit --rev <full_sha> main`.
    let eng_call = engine.clone();
    let tid_call = tid.clone();
    let admit_task = tokio::spawn(async move {
        eng_call
            .run_provable_admit(
                &tid_call,
                "main",
                "HEAD",
                Some(300),
                Duration::from_secs(10),
            )
            .await
    });
    let req_admit = wait_for_request(&engine, &tid, "ProvableAdmit").await;
    assert_eq!(req_admit.input["rev"], base_sha);
    assert!(
        req_admit
            .description
            .as_deref()
            .unwrap()
            .contains(&base_sha[..12])
    );
    assert!(
        req_admit
            .description
            .as_deref()
            .unwrap()
            .contains("moves signed channel")
    );
    engine.respond(&tid, &req_admit.id, true).await.unwrap();

    let admit = admit_task.await.unwrap().unwrap();
    assert!(admit.ok);
    assert_eq!(admit.rev.as_deref(), Some(base_sha.as_str()));
    let final_log = std::fs::read_to_string(&log_file).unwrap();
    assert!(
        final_log.contains(&format!("ARGS:admit --rev {base_sha} --wait 300 main")),
        "expected exact commit-pinned admit args, got:\n{final_log}"
    );
    assert!(
        !hook_marker.exists(),
        "repository hook must never have executed"
    );

    engine.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
