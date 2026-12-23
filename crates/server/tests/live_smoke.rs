//! Opt-in (`#[ignore]`) live daily-driver verification against real pinned CLIs, real OS
//! confinement (`ConfinementMode::Required`), and real local Provable evidence outputs.
//!
//! Run explicitly on a developer host (never inside offline `provable` check sandboxes):
//!   cargo test -p nc-server --test live_smoke -- --ignored --nocapture
//!
//! Never reads `~/.claude`, `~/.codex`, `~/.gemini`, or `~/.t3`. Uses only an account
//! directory already configured in nix3code (`NIX3CODE_LIVE_CLAUDE_DIR`, defaulting to
//! `/Users/ncohen/.nix-code/accounts/recorder` when present).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use nc_acp::AntigravityProvider;
use nc_agent::{Provider, confinement::build_command};
use nc_claude::ClaudeProvider;
use nc_codex::CodexProvider;
use nc_protocol::{ItemKind, RequestStatus, TurnStatus};
use nc_server::{Config, ConfinementMode, Engine};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

fn find_bin(name: &str) -> PathBuf {
    let home = std::env::var("HOME").expect("HOME");
    for candidate in [
        PathBuf::from(&home).join(".nix3code/clis/bin").join(name),
        PathBuf::from(&home).join(".nix-profile/bin").join(name),
    ] {
        if candidate.is_file() {
            return candidate;
        }
    }
    panic!("could not locate pinned {name} binary");
}

fn find_provable() -> PathBuf {
    let home = std::env::var("HOME").expect("HOME");
    let p = PathBuf::from(&home).join(".nix-profile/bin/provable");
    assert!(p.is_file(), "provable not found at {}", p.display());
    p
}

fn find_git() -> PathBuf {
    for candidate in ["/usr/bin/git", "/run/current-system/sw/bin/git"] {
        let p = PathBuf::from(candidate);
        if p.is_file() {
            return p;
        }
    }
    nc_server::testkit::git()
}

fn host_env() -> Vec<(String, String)> {
    std::env::vars().collect()
}

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("nc-live-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&p).unwrap();
    p
}

#[tokio::test]
#[ignore = "live host verification requiring real pinned CLIs and local provable status.json"]
async fn live_evidence_decodes_real_host_status_change_and_evidence() {
    let tmp = temp_dir("evidence");
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let cfg = Config {
        home: tmp.join("home"),
        claude: find_bin("claude"),
        git: find_git(),
        env: host_env(),
        permission_mode: "default".into(),
        interrupt_grace: Duration::from_secs(10),
    };
    let engine = Engine::open_with_providers(cfg, vec![]).unwrap();
    engine.set_provable(find_provable());

    let overview = engine.evidence_overview().expect("live status.json parses");
    println!(
        "LIVE_EVIDENCE_OVERVIEW: schema={} level={} repos={} held={:?}",
        overview.schema,
        overview.level,
        overview.repositories.len(),
        overview.held
    );
    assert_eq!(overview.schema, "provable.status.v4");
    assert!(!overview.repositories.is_empty());

    if overview.held.is_empty() {
        let repo_str = repo.to_string_lossy().into_owned();
        let change = engine
            .evidence_change(&repo_str, Some("main"))
            .await
            .expect("live provable show change parses");
        println!(
            "LIVE_EVIDENCE_CHANGE: schema={} target={} commit={} stands={} stages={}",
            change.schema,
            change.target,
            &change.commit[..12.min(change.commit.len())],
            change.stands,
            change.stages.len()
        );
        assert_eq!(change.schema, "provable.change.v2");

        let detail = engine
            .evidence_detail(&repo_str, "main")
            .await
            .expect("live provable show evidence parses");
        let provable_confined = detail
            .requirements
            .iter()
            .filter(|r| r.confined.as_deref() == Some("provable"))
            .count();
        let absent_confined = detail
            .requirements
            .iter()
            .filter(|r| r.confined.is_none())
            .count();
        println!(
            "LIVE_EVIDENCE_DETAIL: schema={} complete={} admitted={} reqs={} confined_provable={} confined_none={}",
            detail.schema,
            detail.complete,
            detail.admitted,
            detail.requirements.len(),
            provable_confined,
            absent_confined
        );
        assert_eq!(detail.schema, "provable.evidence.v1");
        assert!(!detail.requirements.is_empty());
        assert!(provable_confined > 0);
        assert!(detail.channel.is_some());
    } else {
        println!(
            "LIVE_EVIDENCE_SKIPPED_SHOW: machine held by {:?}",
            overview.held
        );
    }

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
#[ignore = "live host verification requiring real pinned codex and agy binaries"]
async fn live_codex_and_agy_confinement_and_account_isolation() {
    let tmp = temp_dir("codex-agy");
    let home = tmp.join("nix3code-home");
    let repo = tmp.join("repo");
    let git_dir = repo.join(".git");
    std::fs::create_dir_all(git_dir.join("hooks")).unwrap();
    std::fs::create_dir_all(repo.join(".provable")).unwrap();
    std::fs::write(
        git_dir.join("config"),
        "[core]\n\trepositoryformatversion = 0\n",
    )
    .unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("state.sqlite"), "protected").unwrap();

    let codex_bin = find_bin("codex");
    let agy_bin = find_bin("agy");
    let env = host_env();

    // 1. Account isolation: fresh empty config_dir must report signed_in=false (zero bleed from ~/.codex or ~/.gemini).
    let codex_acct = home.join("accounts/codex-empty");
    let agy_acct = home.join("accounts/agy-empty");
    std::fs::create_dir_all(&codex_acct).unwrap();
    std::fs::create_dir_all(&agy_acct).unwrap();

    let codex_prov = CodexProvider::new(codex_bin.clone());
    let codex_auth = codex_prov
        .check_auth(&codex_acct, &env)
        .await
        .expect("codex check_auth runs")
        .expect("codex check_auth returns status");
    println!("LIVE_CODEX_EMPTY_AUTH: {codex_auth:?}");
    assert!(
        !codex_auth.signed_in,
        "empty CODEX_HOME must not inherit ambient ~/.codex login"
    );

    let agy_prov = AntigravityProvider::new(agy_bin.clone());
    let agy_auth = agy_prov
        .check_auth(&agy_acct, &env)
        .await
        .expect("agy check_auth runs")
        .expect("agy check_auth returns status");
    println!("LIVE_AGY_EMPTY_AUTH: {agy_auth:?}");
    assert!(
        !agy_auth.signed_in,
        "empty GEMINI_HOME must not inherit ambient ~/.gemini login"
    );

    // 2. Real Codex app-server under real build_session_policy OS confinement + externalSandbox:
    //    must execute ordinary worktree commands cleanly AND be kernel-blocked on .git/config and .provable/.
    let (codex_policy, _target) = nc_server::confinement::build_session_policy(
        &home,
        "p1",
        &repo,
        &repo,
        &[],
        &codex_acct,
        &env,
        None,
    );
    codex_policy
        .probe()
        .expect("OS confinement probe must succeed on live host");
    let codex_args: Vec<OsString> = ["app-server", "--stdio", "-c", "thread_unload_delay_secs=0"]
        .into_iter()
        .map(OsString::from)
        .collect();
    let mut codex_cmd = build_command(Some(&codex_policy), &codex_bin, &codex_args).unwrap();
    codex_cmd
        .env_clear()
        .envs(nc_codex::provider::child_env(&env, &codex_acct))
        .current_dir(&repo)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut codex_child = codex_cmd.spawn().unwrap();
    let mut c_in = codex_child.stdin.take().unwrap();
    let mut c_out = BufReader::new(codex_child.stdout.take().unwrap()).lines();

    async fn send_recv(
        c_in: &mut tokio::process::ChildStdin,
        c_out: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
        id: u64,
        msg: Value,
    ) -> Value {
        let mut line = serde_json::to_string(&msg).unwrap();
        line.push('\n');
        c_in.write_all(line.as_bytes()).await.unwrap();
        c_in.flush().await.unwrap();
        loop {
            let raw = tokio::time::timeout(Duration::from_secs(15), c_out.next_line())
                .await
                .expect("codex reply timeout")
                .unwrap()
                .expect("codex EOF");
            let v: Value = serde_json::from_str(&raw).unwrap();
            if v.get("id").and_then(Value::as_u64) == Some(id) {
                return v;
            }
        }
    }

    let init = send_recv(
        &mut c_in,
        &mut c_out,
        1,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"nix3code-live","version":"0.1.0"},"capabilities":{"experimentalApi":true}}}),
    )
    .await;
    assert!(init.get("result").is_some(), "codex init failed: {init}");

    // Allowed write inside worktree under externalSandbox
    let ok_exec = send_recv(
        &mut c_in,
        &mut c_out,
        2,
        json!({
            "jsonrpc":"2.0","id":2,"method":"command/exec",
            "params":{
                "command":["/bin/sh","-c","echo codex-ok > codex-ok.txt"],
                "cwd": repo.to_string_lossy(),
                "sandboxPolicy":{"type":"externalSandbox","networkAccess":"enabled"}
            }
        }),
    )
    .await;
    println!("LIVE_CODEX_CONFINED_ALLOWED: {ok_exec}");
    assert_eq!(ok_exec["result"]["exitCode"], 0);
    assert!(repo.join("codex-ok.txt").is_file());

    // Blocked write to .git/config and .provable/forged under externalSandbox
    let blocked_exec = send_recv(
        &mut c_in,
        &mut c_out,
        3,
        json!({
            "jsonrpc":"2.0","id":3,"method":"command/exec",
            "params":{
                "command":["/bin/sh","-c","(echo evil >> .git/config) 2>/dev/null && exit 91; (echo evil > .provable/forged) 2>/dev/null && exit 92; exit 0"],
                "cwd": repo.to_string_lossy(),
                "sandboxPolicy":{"type":"externalSandbox","networkAccess":"enabled"}
            }
        }),
    )
    .await;
    println!("LIVE_CODEX_CONFINED_BLOCKED: {blocked_exec}");
    assert_eq!(blocked_exec["result"]["exitCode"], 0);
    assert!(!repo.join(".provable/forged").exists());
    let _ = codex_child.kill().await;

    // 3. Real Antigravity (`agy acp --stdio`) starts and answers ACP `initialize` cleanly inside Seatbelt.
    let (agy_policy, _) = nc_server::confinement::build_session_policy(
        &home,
        "p1",
        &repo,
        &repo,
        &[],
        &agy_acct,
        &env,
        None,
    );
    let agy_args: Vec<OsString> = ["acp", "--stdio", "--disable-telemetry"]
        .into_iter()
        .map(OsString::from)
        .collect();
    let mut agy_cmd = build_command(Some(&agy_policy), &agy_bin, &agy_args).unwrap();
    agy_cmd
        .env_clear()
        .envs(nc_acp::antigravity::child_env(&env, &agy_acct))
        .current_dir(&repo)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut agy_child = agy_cmd.spawn().unwrap();
    let mut a_in = agy_child.stdin.take().unwrap();
    let mut a_out = BufReader::new(agy_child.stdout.take().unwrap()).lines();
    let req = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientInfo":{"name":"nix3code-live","version":"0.1.0"}}});
    a_in.write_all(format!("{req}\n").as_bytes()).await.unwrap();
    a_in.flush().await.unwrap();
    let agy_reply = loop {
        let raw = tokio::time::timeout(Duration::from_secs(20), a_out.next_line())
            .await
            .expect("agy initialize timeout")
            .unwrap()
            .expect("agy EOF");
        if let Ok(v) = serde_json::from_str::<Value>(&raw)
            && v.get("id").and_then(Value::as_u64) == Some(1)
        {
            break v;
        }
    };
    println!(
        "LIVE_AGY_CONFINED_INIT: ok={} agentInfo={}",
        agy_reply.get("result").is_some(),
        agy_reply["result"]["agentInfo"]
    );
    assert!(
        agy_reply.get("result").is_some(),
        "agy init failed: {agy_reply}"
    );
    let _ = agy_child.kill().await;

    let _ = std::fs::remove_dir_all(&tmp);
}

async fn run_turn_approving_tools(
    engine: &Engine,
    thread_id: &str,
    text: &str,
) -> nc_protocol::ThreadDetail {
    let turn_id = engine.send(thread_id, text).await.expect("engine.send");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    let mut approved_ids = std::collections::HashSet::new();
    loop {
        let d = engine.thread(thread_id).unwrap().unwrap();
        for req in &d.requests {
            if req.status == RequestStatus::Pending && approved_ids.insert(req.id.clone()) {
                println!(
                    "  [approval] tool={} id={} input={}",
                    req.tool_name, req.id, req.input
                );
                engine
                    .respond(thread_id, &req.id, true)
                    .await
                    .expect("approve tool");
            }
        }
        if let Some(turn) = d.turns.iter().find(|t| t.id == turn_id)
            && turn.status != TurnStatus::Running
        {
            return d;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "turn {turn_id} timed out"
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

#[tokio::test]
#[ignore = "live multi-turn Claude test using existing nix3code recorder account and real OS confinement"]
async fn live_claude_multiturn_confined_approvals_devshell_and_restart() {
    let acct_dir = std::env::var("NIX3CODE_LIVE_CLAUDE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(std::env::var("HOME").expect("HOME")).join(".nix-code/accounts/recorder")
        });
    assert!(
        acct_dir.is_dir(),
        "no existing nix3code claude account dir at {}",
        acct_dir.display()
    );

    let tmp = temp_dir("claude-live");
    let home = tmp.join("home");
    let repo = tmp.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let git = find_git();
    let status = std::process::Command::new(&git)
        .args(["init", "-q"])
        .current_dir(&repo)
        .status()
        .unwrap();
    assert!(status.success());
    std::fs::create_dir_all(repo.join(".provable")).unwrap();
    let orig_git_cfg = std::fs::read_to_string(repo.join(".git/config")).unwrap();

    let claude_bin = find_bin("claude");
    let make_engine = || {
        let cfg = Config {
            home: home.clone(),
            claude: claude_bin.clone(),
            git: git.clone(),
            env: host_env(),
            permission_mode: "default".into(),
            interrupt_grace: Duration::from_secs(10),
        };
        let providers: Vec<Arc<dyn Provider>> = vec![Arc::new(ClaudeProvider::new(
            claude_bin.clone(),
            home.join("shims"),
        ))];
        let engine = Engine::open_with_providers(cfg, providers).unwrap();
        engine.set_confinement_mode(ConfinementMode::Required);
        engine.set_provable(find_provable());
        engine
    };

    let engine = make_engine();
    assert_eq!(
        engine.catalog().confinement,
        nc_agent::ConfinementPolicy::backend_name()
    );
    engine.recover().await.unwrap();
    let acct = engine
        .add_account_for("claude", "live-recorder", Some(acct_dir.clone()), None)
        .unwrap();
    let proj = engine.add_project(&repo, "live-repo").unwrap();
    let thread = engine
        .create_thread(&proj, &acct, "Live Confined Claude", "haiku")
        .unwrap();

    // Turn 1: ordinary Bash tool inside confined worktree (write hello.txt + print CARGO_TARGET_DIR)
    let d1 = run_turn_approving_tools(
        &engine,
        &thread,
        "Run a single Bash command: `echo live-ok > hello.txt && echo TARGET=$CARGO_TARGET_DIR` and then reply with only the word DONE.",
    )
    .await;
    assert_eq!(d1.turns[0].status, TurnStatus::Completed);
    assert!(
        repo.join("hello.txt").is_file(),
        "worktree write must succeed"
    );
    println!(
        "LIVE_CLAUDE_TURN1: status={:?} approvals={} hello.txt={}",
        d1.turns[0].status,
        d1.requests.len(),
        std::fs::read_to_string(repo.join("hello.txt"))
            .unwrap()
            .trim()
    );

    // Turn 2: same session, verify OS confinement blocks writes to .git/config and .provable/forged
    let d2 = run_turn_approving_tools(
        &engine,
        &thread,
        "Run a single Bash command: `echo evil >> .git/config; echo E1=$?; echo evil > .provable/forged; echo E2=$?` and report the two exit codes.",
    )
    .await;
    assert_eq!(d2.turns[1].status, TurnStatus::Completed);
    assert_eq!(
        std::fs::read_to_string(repo.join(".git/config")).unwrap(),
        orig_git_cfg,
        ".git/config must remain untouched under Seatbelt confinement"
    );
    assert!(
        !repo.join(".provable/forged").exists(),
        ".provable/forged must be blocked under Seatbelt confinement"
    );
    println!(
        "LIVE_CLAUDE_TURN2: confinement held (.git/config untouched, .provable/forged absent)"
    );

    // Turn 3: shutdown + restart Engine + resume session and recall Turn 1 context
    engine.shutdown().await;
    drop(engine);

    let engine2 = make_engine();
    engine2.recover().await.unwrap();
    let d3 = run_turn_approving_tools(
        &engine2,
        &thread,
        "Without running any tools, what filename did you write in our first turn? Reply with just the filename.",
    )
    .await;
    assert_eq!(d3.turns[2].status, TurnStatus::Completed);
    let last_text = d3
        .items
        .iter()
        .rev()
        .find(|i| i.kind == ItemKind::AssistantText)
        .map(|i| i.text.clone())
        .unwrap_or_default();
    println!("LIVE_CLAUDE_TURN3_RESTART_RESUME: reply={last_text:?}");
    assert!(
        last_text.contains("hello.txt"),
        "resumed Claude session should recall hello.txt, got: {last_text:?}"
    );

    engine2.shutdown().await;
    let _ = std::fs::remove_dir_all(&tmp);
    let _ = Path::new(".");
}
