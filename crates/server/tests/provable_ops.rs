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

/// Generous bound for async conditions in this file that end as soon as the expected state
/// arrives (keeps tests fast when idle while avoiding false timeouts under background CPU load).
const WAIT_LIMIT: Duration = Duration::from_secs(60);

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
    trap 'echo stopped >> "{log}"; exit 130' TERM
    echo "$3" > '{log}.sha'
    echo "$5" > '{log}.started'
    i=0
    while [ ! -f '{log}.finish' ]; do i=$((i+1)); [ "$i" -lt 2000000 ] || exit 2; done
    ;;
  sample)
    [ "$*" = "sample clippy --run check-1 --after 7 --lines 0" ] || exit 2
    echo '{{"run":"check-1","check":"clippy","step":"running","log_bytes":351,"log_events":8,"events":[{{"by":"command","index":8,"event":{{"kind":"test","name":"private"}}}}],"log":"private","tail":"private"}}'
    ;;
  show)
    if [ "$2" = run ]; then
        [ "$*" = "show run check-1 --json" ] || exit 2
        read -r view < '{log}.view'
        echo "$view"
        exit 0
    fi
    if [ -f '{log}.shown' ]; then
        read -r shown < '{log}.shown'
        echo "$shown"
        exit 0
    fi
    read -r sha < '{log}.sha'
    echo '{{"schema":"provable.attempt_shown.v1","state":"ended","began":{{"name":"'"$4"'","commit":"'"$sha"'","target":"main"}},"end":{{"came":"admitted","channel":"yes","branch":"yes","runs":["check-1","build-2"]}}}}'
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
    let deadline = Instant::now() + WAIT_LIMIT;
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
    let acc = engine.add_account_for("claude", "personal", None).unwrap();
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
            .run_provable_admit(
                &tid,
                "main",
                "worktree",
                None,
                "bad",
                Duration::from_secs(5)
            )
            .await
            .is_err()
    );
    assert!(
        engine
            .run_provable_admit(&tid, "--evil", "HEAD", None, "bad", Duration::from_secs(5))
            .await
            .is_err()
    );

    // 2. First `provable_prove` prompts the human; approving with `grant_ttl_secs` mints a
    //    revocable grant in SQLite and runs `provable` with a clean host environment.
    let eng_call = engine.clone();
    let tid_call = tid.clone();
    let prove1_task = tokio::spawn(async move {
        eng_call
            .run_provable_prove(&tid_call, &["fmt".into()], None, WAIT_LIMIT)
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
            .run_provable_prove(&tid_call, &["unit".into()], None, WAIT_LIMIT)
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
            .run_provable_prove(&tid_call, &["fmt".into()], None, WAIT_LIMIT)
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
                "admission-one",
                WAIT_LIMIT,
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
    let id = admit["task_id"].as_str().unwrap();
    assert_eq!(admit["rev"], base_sha);
    assert!(engine.admission_status("other", id, false).is_err());
    let retry = engine
        .run_provable_admit(
            &tid,
            "main",
            "HEAD",
            Some(300),
            "admission-one",
            Duration::from_secs(1),
        )
        .await
        .unwrap();
    assert_eq!(retry["task_id"], id);
    assert_eq!(
        engine.admission_status(&tid, id, false).unwrap()["state"],
        "running"
    );
    std::fs::write(dir.join("provable.log.finish"), "").unwrap();
    let result = tokio::time::timeout(WAIT_LIMIT, async {
        loop {
            let state = engine.admission_status(&tid, id, false).unwrap();
            if state["state"] == "ended" {
                break state;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(result["result"]["runs"], json!(["check-1", "build-2"]));
    assert_eq!(engine.thread(&tid).unwrap().unwrap().queued.len(), 1);
    let final_log = std::fs::read_to_string(&log_file).unwrap();
    assert_eq!(final_log.matches("ARGS:admit ").count(), 1);
    assert!(final_log.contains(&format!(
        "ARGS:admit --rev {base_sha} --attempt {id} --wait 300 main"
    )));
    assert!(
        !hook_marker.exists(),
        "repository hook must never have executed"
    );

    // A late cancellation must not override an observed successful landing.
    std::fs::remove_file(dir.join("provable.log.finish")).unwrap();
    let eng = engine.clone();
    let owner = tid.clone();
    let second = tokio::spawn(async move {
        eng.run_provable_admit(&owner, "main", "HEAD", None, "cancel", WAIT_LIMIT)
            .await
            .unwrap()
    });
    let approval = wait_for_request(&engine, &tid, "ProvableAdmit").await;
    engine.respond(&tid, &approval.id, true).await.unwrap();
    let task = second.await.unwrap();
    let task_id = task["task_id"].as_str().unwrap();
    tokio::time::timeout(WAIT_LIMIT, async {
        while std::fs::read_to_string(dir.join("provable.log.started"))
            .unwrap_or_default()
            .trim()
            != task_id
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(engine.admission_status("other", task_id, true).is_err());
    assert_eq!(
        engine.admission_status(&tid, task_id, true).unwrap()["state"],
        "cancel_requested"
    );
    tokio::time::timeout(WAIT_LIMIT, async {
        loop {
            let state = engine.admission_status(&tid, task_id, false).unwrap();
            if state["state"] == "ended" {
                assert_eq!(state["result"]["branch"], "yes");
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        std::fs::read_to_string(&log_file)
            .unwrap()
            .contains("stopped")
    );
    engine.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn restart_observes_one_shared_attempt_without_resubmitting() {
    let dir = std::env::temp_dir().join(format!("nc-recover-admission-{}", uuid::Uuid::new_v4()));
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git_run(&repo, &["init", "-b", "main"]);
    let cfg = Config {
        home: dir.join("home"),
        claude: "/nix/store/fake/bin/claude".into(),
        git: nc_server::testkit::git(),
        env: vec![],
        permission_mode: "default".into(),
        interrupt_grace: Duration::from_millis(200),
    };
    let fake = Fake::default();
    let open = || Engine::open(cfg.clone(), Arc::new(FakeLauncher(fake.clone()))).unwrap();
    let e = open();
    let project = e.add_project(&repo, "project").unwrap();
    let account = e.add_account("test").unwrap();
    let thread = |title| e.create_thread(&project, &account, title, "haiku").unwrap();
    let first = thread("Primary");
    let other = thread("Watcher");
    drop(e);
    let mut store = nc_store::Store::open(&cfg.home.join("state.sqlite")).unwrap();
    let mut job = nc_store::Admission {
        id: "original".into(),
        project,
        cwd: repo.to_string_lossy().into_owned(),
        target: "main".into(),
        rev: "a".repeat(40),
        owner: first.clone(),
        started: 1,
        state: "starting".into(),
        result: None,
    };
    assert!(store.claim_admission(&job, "req").unwrap().1);
    job.owner = other.clone();
    job.id = "join".into();
    let (joined, launch) = store.claim_admission(&job, "req").unwrap();
    assert!(!launch);
    assert_eq!(joined.id, "original");
    job.rev = "b".repeat(40);
    assert!(store.claim_admission(&job, "different").is_err());
    drop(store);
    let bin = dir.join("provable");
    let log = dir.join("log");
    write_fake_provable(&bin, &log);
    std::fs::write(dir.join("log.sha"), format!("{}\n", joined.rev)).unwrap();
    let e = open();
    e.set_provable(bin.clone());
    let record = dir.join("log.shown");
    let mut shown = serde_json::json!({
        "schema":"provable.attempt_shown.v2", "state":"running",
        "began":{"name":"original","target":"main","commit":joined.rev},
        "runs":[{"run":"check-1","command":"admit","state":"running","steps":[{"step":"clippy","state":null}],"started":"2026-12-24T00:32:06.998Z"}]
    });
    std::fs::write(&record, format!("{shown}\n")).unwrap();
    let read = |t| e.admission_progress(t, "original", Some(("check-1", "clippy", 7)));
    assert!(read("stranger").await.is_err());
    assert!(
        e.admission_progress(&first, "original", Some(("unrelated", "clippy", 7)))
            .await
            .is_err()
    );
    assert!(
        e.admission_progress(&first, "original", Some(("check-1", "../x", 7)))
            .await
            .is_err()
    );
    let live = read(&other).await.unwrap();
    assert_eq!(live["runs"][0]["state"], "running");
    assert_eq!(live["runs"][0]["steps"][0]["step"], "clippy");
    assert_eq!(live["sample"]["next_after"], 8);
    assert_eq!(live["sample"]["events"][0]["kind"], "test");
    assert!(!live.to_string().contains("private"));
    assert!(
        e.admission_run("stranger", "original", "check-1")
            .await
            .is_err()
    );
    assert!(
        e.admission_run(&other, "original", "unrelated")
            .await
            .is_err()
    );
    let inspect = || e.admission_run(&other, "original", "check-1");
    assert_eq!(inspect().await.unwrap()["inspection"]["available"], false);
    let mut view = json!({"schema":"provable.run_shown.v1","run":"check-1","state":"ended",
        "attempt":{"name":"original","target":"main"},
        "steps":[{"step":"compile","record":"read","state":"Reused","output":{"reuse":{"run":"earlier","pass":"private"}}},
        {"step":"clippy","record":"read","state":"Failed","cause":"service_not_returned","summary":"private",
         "output":{"consumes":{"IN":{"check":"compile","path":"private"}},
         "scheduled":{"waited_for":[{"for":"resource","held_by":"compile","resource":"private"}]},
         "usage":{"user_seconds":0.5,"covered":0.75,"extra":"private"},"borrows":{"not_returned":["private"]},"supervision":{"strays":true,"gone":false,"outside":[{"name":"private","pid":12345}]}}},
        {"step":"later","record":"pending"},{"step":"unknown","record":"unread","why":"private"}]});
    let write =
        |v: &serde_json::Value| std::fs::write(dir.join("log.view"), format!("{v}\n")).unwrap();
    write(&view);
    let got = inspect().await.unwrap();
    let steps = &got["inspection"]["steps"];
    assert_eq!(steps[0]["cause"], "service_not_returned");
    assert_eq!(steps[0]["inputs"], json!(["compile"]));
    assert_eq!(steps[0]["supervision"]["outside_count"], 1);
    assert_eq!(steps[0]["tree_usage"]["covered"], 0.75);
    assert!(steps[0]["tree_usage"]["system_seconds"].is_null());
    assert!(steps[1].get("tree_usage").is_none());
    assert_eq!(steps[0]["supervision"]["gone"], false);
    assert_eq!(steps[0]["waited_for"][0]["held_by"], "compile");
    assert_eq!(steps[0]["not_returned_at_handoff"], 1);
    assert_eq!(steps[1]["reused_from_run"], "earlier");
    assert_eq!(steps[2]["record"], "pending");
    assert_eq!(steps[3]["record"], "unread");
    assert!(!got.to_string().contains("private"));
    assert!(!got.to_string().contains("12345"));
    for field in ["/attempt/name", "/attempt/target", "/run", "/schema"] {
        let mut wrong = view.clone();
        *wrong.pointer_mut(field).unwrap() = json!("wrong");
        write(&wrong);
        assert!(inspect().await.is_err());
    }
    let mut many = vec![view["steps"][1].clone(); 80];
    many.push(view["steps"][0].clone());
    view["steps"] = json!(many);
    write(&view);
    assert_eq!(inspect().await.unwrap()["inspection"]["omitted"], 17);
    shown["schema"] = serde_json::json!("provable.attempt_shown.v3");
    shown["began"] =
        serde_json::json!({"name":"original","kind":"admission","of":"main","commit":joined.rev});
    std::fs::write(&record, format!("{shown}\n")).unwrap();
    let updated = read(&other).await.unwrap();
    assert_eq!(updated["runs"], live["runs"]);
    assert_eq!(updated["sample"], live["sample"]);
    shown["began"]["kind"] = serde_json::json!("take");
    std::fs::write(&record, format!("{shown}\n")).unwrap();
    assert!(read(&other).await.is_err());
    shown["schema"] = serde_json::json!("provable.attempt_shown.v9");
    std::fs::write(&record, format!("{shown}\n")).unwrap();
    e.recover().await.unwrap();
    tokio::time::timeout(WAIT_LIMIT, async {
        loop {
            let status = e.admission_status(&first, "original", false).unwrap();
            if status["state"] == "unsupported_schema" {
                assert_eq!(status["schema"], shown["schema"]);
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(&log)
            .unwrap()
            .matches("ARGS:sample")
            .count(),
        2 // One authorized sample each for v2 and v3.
    );
    e.shutdown().await;
    drop(e);
    std::fs::remove_file(record).unwrap();
    std::fs::write(&log, "").unwrap();
    let e = open();
    e.set_provable(bin);
    fake.script(vec![Step::Text("received".into())]);
    fake.script(vec![Step::Text("received".into())]);
    e.recover().await.unwrap();
    tokio::time::timeout(WAIT_LIMIT, async {
        while fake.prompts().len() < 2 {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    for t in [&first, &other] {
        assert_eq!(
            e.admission_status(t, "original", false).unwrap()["result"]["came"],
            "admitted"
        );
    }
    assert!(
        fake.prompts()
            .iter()
            .all(|s| s.contains("original") && s.contains("no user approval"))
    );
    let calls = std::fs::read_to_string(log).unwrap();
    assert!(!calls.contains("ARGS:admit"));
    assert_eq!(
        calls
            .matches("ARGS:show attempt main original --json")
            .count(),
        1
    );
    assert!(e.with_store(|s| s.open_admissions().unwrap()).is_empty());
    e.shutdown().await;
    let _ = std::fs::remove_dir_all(dir);
}
