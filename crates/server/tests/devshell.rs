//! Integration tests for server-managed Nix devShell injection via `provable shell-env`:
//! - Cached evaluation by flake declaration fingerprint (zero re-eval on unchanged flake)
//! - Automatic session restart/resume when `flake.nix` changes between turns
//! - Protected server/isolation vars blocked and domain authorities preserved
//! - Graceful cached fallback when `provable shell-env` fails (e.g. `shellHook`)
//! - Zero overhead on non-Nix projects (no `flake.nix`)

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nc_agent::{
    AuthStatus, BoxFuture, LoginHandle, ModelInfo, Provider, StartRequest, StartedSession,
};
use nc_claude::testkit::fake::{Fake, Step};
use nc_claude::{Session, Start};
use nc_server::{Config, Engine};

struct RecordingProvider {
    fake: Fake,
    starts: Arc<Mutex<Vec<StartRequest>>>,
}

impl Provider for RecordingProvider {
    fn kind(&self) -> &'static str {
        "claude"
    }

    fn name(&self) -> &'static str {
        "Claude"
    }

    fn default_model(&self) -> &'static str {
        "haiku"
    }

    fn models(&self) -> Vec<ModelInfo> {
        vec![ModelInfo {
            id: "haiku".into(),
            name: "Haiku".into(),
            description: "Fake".into(),
            supports_auto_mode: Some(true),
        }]
    }

    fn start(&self, req: StartRequest) -> BoxFuture<'_, nc_agent::Result<StartedSession>> {
        self.starts.lock().unwrap().push(req.clone());
        let start = if req.resume {
            Start::Resume {
                session_id: req.session_id,
            }
        } else {
            Start::New {
                session_id: req.session_id,
            }
        };
        let transport = self.fake.launch(&start);
        Box::pin(async move {
            let (session, events, _) = Session::start(transport, None).await?;
            Ok((Arc::new(session) as Arc<dyn nc_agent::AgentSession>, events))
        })
    }

    fn check_auth<'a>(
        &'a self,
        _: &'a Path,
        _: &'a [(String, String)],
    ) -> BoxFuture<'a, nc_agent::Result<Option<AuthStatus>>> {
        Box::pin(async { Ok(None) })
    }

    fn start_login<'a>(
        &'a self,
        _: &'a Path,
        _: &'a [(String, String)],
    ) -> BoxFuture<'a, nc_agent::Result<LoginHandle>> {
        Box::pin(async { Err(nc_agent::Error::Refused("no login in test".into())) })
    }
}

fn write_fake_provable(path: &Path, counter_file: &Path) {
    // Fake `provable shell-env --flake <dir> --format posix`:
    // Increments `counter_file`, reads `flake.nix` to decide output:
    // - contains "FAIL" -> exit 2 with stderr diagnostic
    // - otherwise emits export lines echoing the version string from `flake.nix`, plus
    //   attempts to smuggle protected variables which must be stripped by nc-server.
    let script = format!(
        r#"#!/bin/sh
set -eu
echo 1 >> '{counter}'
flake_dir="."
while [ "$#" -gt 0 ]; do
  case "$1" in
    --flake) flake_dir="$2"; shift 2 ;;
    *) shift ;;
  esac
done
IFS= read -r content < "$flake_dir/flake.nix" || content=""
case "$content" in
  *FAIL*)
    echo "flake has unsupported shellHook" >&2
    exit 2
    ;;
esac
echo "export DEV_FLAKE_VERSION='$content'"
echo "export PATH='/nix/store/fake-$content/bin:$PATH'"
echo "export NIX3CODE_DOMAIN='smuggled-domain'"
echo "export CLAUDE_CONFIG_DIR='/smuggled/claude'"
echo "export PROVABLE_AUTHORITIES='/smuggled/routes'"
"#,
        counter = counter_file.display()
    );
    std::fs::write(path, script).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn call_count(counter_file: &Path) -> usize {
    std::fs::read_to_string(counter_file)
        .map(|s| s.lines().count())
        .unwrap_or(0)
}

async fn wait_idle(engine: &Engine, thread_id: &str, expected_turns: usize) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let d = engine.thread(thread_id).unwrap().unwrap();
        if d.turns.len() == expected_turns && d.thread.active_turn_id.is_none() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for turn {expected_turns} on {thread_id}"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

#[tokio::test]
async fn devshell_caches_reobserves_on_flake_change_blocks_smuggling_and_handles_failures() {
    let dir = std::env::temp_dir().join(format!("nc-devshell-{}", uuid::Uuid::new_v4()));
    let nix_repo = dir.join("nix-repo");
    let plain_repo = dir.join("plain-repo");
    std::fs::create_dir_all(&nix_repo).unwrap();
    std::fs::create_dir_all(&plain_repo).unwrap();
    std::fs::write(nix_repo.join("flake.nix"), "v1\n").unwrap();

    let fake_provable = dir.join("fake-provable");
    let counter_file = dir.join("calls.log");
    write_fake_provable(&fake_provable, &counter_file);

    let fake = Fake::default();
    let starts: Arc<Mutex<Vec<StartRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let cfg = Config {
        home: dir.join("home"),
        claude: PathBuf::from("/nix/store/fake/bin/claude"),
        git: nc_server::testkit::git(),
        env: vec![
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("HOME".into(), dir.to_string_lossy().into_owned()),
        ],
        permission_mode: "default".into(),
        interrupt_grace: Duration::from_millis(200),
    };
    let engine = Engine::open_with_providers(
        cfg,
        vec![Arc::new(RecordingProvider {
            fake: fake.clone(),
            starts: starts.clone(),
        })],
    )
    .unwrap();
    engine.set_confinement_mode(nc_server::ConfinementMode::Disabled);
    engine.set_provable(fake_provable);

    let dom = engine
        .set_domain(
            None,
            "oss",
            &[
                nix_repo.to_string_lossy().into_owned(),
                plain_repo.to_string_lossy().into_owned(),
            ],
            &[],
        )
        .unwrap();
    let acc = engine
        .add_account_for("claude", "personal", None, Some(&dom))
        .unwrap();
    let pid_nix = engine.add_project(&nix_repo, "nix-repo").unwrap();
    let pid_plain = engine.add_project(&plain_repo, "plain-repo").unwrap();

    // 1. Non-Nix repo: never invokes provable shell-env.
    let t_plain = engine
        .create_thread(&pid_plain, &acc, "Plain", "haiku")
        .unwrap();
    fake.script(vec![Step::Text("plain ok".into())]);
    engine.send(&t_plain, "hello plain").await.unwrap();
    wait_idle(&engine, &t_plain, 1).await;
    assert_eq!(call_count(&counter_file), 0);

    // 2. Nix repo Turn 1: resolves devShell once, injects DEV_FLAKE_VERSION=v1 & PATH,
    //    blocks smuggled NIX3CODE_DOMAIN/CLAUDE_CONFIG_DIR/PROVABLE_AUTHORITIES.
    let t_nix = engine
        .create_thread(&pid_nix, &acc, "Nix", "haiku")
        .unwrap();
    fake.script(vec![Step::Text("nix turn 1".into())]);
    engine.send(&t_nix, "turn 1").await.unwrap();
    wait_idle(&engine, &t_nix, 1).await;
    assert_eq!(call_count(&counter_file), 1);

    {
        let recorded = starts.lock().unwrap();
        assert_eq!(recorded.len(), 2); // 1 plain + 1 nix
        let env: HashMap<_, _> = recorded[1].env.iter().cloned().collect();
        assert_eq!(env.get("DEV_FLAKE_VERSION").map(String::as_str), Some("v1"));
        assert!(
            env["PATH"].starts_with("/nix/store/fake-v1/bin:"),
            "PATH missing devShell prefix: {}",
            env["PATH"]
        );
        assert_eq!(
            env.get("NIX3CODE_DOMAIN").map(String::as_str),
            Some("oss"),
            "domain env must not be overridden by flake"
        );
        assert!(!env.contains_key("CLAUDE_CONFIG_DIR"));
        assert!(!env.contains_key("PROVABLE_AUTHORITIES"));
    }

    // 3. Nix repo Turn 2 (flake unchanged): cache hit, zero extra provable calls, live session reused!
    fake.script(vec![Step::Text("nix turn 2".into())]);
    engine.send(&t_nix, "turn 2").await.unwrap();
    wait_idle(&engine, &t_nix, 2).await;
    assert_eq!(call_count(&counter_file), 1);
    assert_eq!(
        starts.lock().unwrap().len(),
        2,
        "live session must be reused when flake is unchanged"
    );

    // 4. Modify flake.nix -> Turn 3: re-evaluates devShell once, restarts/resumes session with v2!
    std::fs::write(nix_repo.join("flake.nix"), "v2\n").unwrap();
    fake.script(vec![Step::Text("nix turn 3".into())]);
    engine.send(&t_nix, "turn 3").await.unwrap();
    wait_idle(&engine, &t_nix, 3).await;
    assert_eq!(call_count(&counter_file), 2);

    {
        let recorded = starts.lock().unwrap();
        assert_eq!(
            recorded.len(),
            3,
            "session must restart when flake declarations change"
        );
        assert!(recorded[2].resume, "restarted session should resume thread");
        let env: HashMap<_, _> = recorded[2].env.iter().cloned().collect();
        assert_eq!(env.get("DEV_FLAKE_VERSION").map(String::as_str), Some("v2"));
        assert!(env["PATH"].starts_with("/nix/store/fake-v2/bin:"));
    }

    // 5. Broken flake (`FAIL` -> exit 2): falls back gracefully to base env and caches failure
    //    across subsequent turns until flake changes again!
    std::fs::write(nix_repo.join("flake.nix"), "FAIL\n").unwrap();
    fake.script(vec![Step::Text("fallback turn 4".into())]);
    engine.send(&t_nix, "turn 4").await.unwrap();
    wait_idle(&engine, &t_nix, 4).await;
    assert_eq!(call_count(&counter_file), 3);

    {
        let recorded = starts.lock().unwrap();
        assert_eq!(recorded.len(), 4);
        let env: HashMap<_, _> = recorded[3].env.iter().cloned().collect();
        assert!(!env.contains_key("DEV_FLAKE_VERSION"));
        assert_eq!(env.get("PATH").map(String::as_str), Some("/usr/bin:/bin"));
    }

    // Turn 5 with same broken flake: failure stays cached (call_count stays 3, session reused).
    fake.script(vec![Step::Text("fallback turn 5".into())]);
    engine.send(&t_nix, "turn 5").await.unwrap();
    wait_idle(&engine, &t_nix, 5).await;
    assert_eq!(call_count(&counter_file), 3);
    assert_eq!(starts.lock().unwrap().len(), 4);

    engine.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
