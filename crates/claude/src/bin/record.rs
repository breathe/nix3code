//! Record the adapter's fixtures against the real, pinned `claude` on Haiku.
//!
//! nix develop -c cargo run -p nc-claude --bin record -- --config-dir ~/.nix3code/accounts/recorder [scenario…]
//!
//! Writes redacted NDJSON to `crates/claude/fixtures/`. Each scenario checks its own outcome,
//! so a run that prints "ok" for all of them produced fixtures the tests can replay.

use std::path::{Path, PathBuf};

use nc_claude::testkit::{self, Driver, fixture};
use nc_claude::{Event, Session, SpawnConfig, Start};

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter("warn")
        .with_writer(std::io::stderr)
        .init();
    let mut args = std::env::args().skip(1);
    let mut config_dir = None;
    let mut out = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures");
    let mut only = vec![];
    while let Some(a) = args.next() {
        match a.as_str() {
            "--config-dir" => config_dir = args.next().map(PathBuf::from),
            "--out" => out = args.next().map(PathBuf::from).expect("--out DIR"),
            s => only.push(s.to_owned()),
        }
    }
    let config_dir = config_dir.expect("--config-dir DIR (a signed-in nix3code account directory)");
    assert!(
        config_dir.is_absolute(),
        "--config-dir must be absolute: it keys the keychain login"
    );
    // The dev shell's pinned claude. `record` is a dev tool; the server never searches PATH.
    let claude = which("claude").expect("claude on PATH: run inside `nix develop`");
    std::fs::create_dir_all(&out).expect("create fixture dir");

    let mut failed = 0;
    for &(name, runs) in testkit::SCENARIOS {
        if !only.is_empty() && !only.iter().any(|o| o == name) {
            continue;
        }
        let scratch = scratch_dir(name);
        let mut session_id = uuid::Uuid::new_v4().to_string();
        let mut cost = 0.0;
        let mut result = Ok(());
        for run in 0..runs {
            let start = if run == 0 {
                Start::New {
                    session_id: session_id.clone(),
                }
            } else {
                Start::Resume {
                    session_id: session_id.clone(),
                }
            };
            let path = out.join(testkit::fixture_name(name, run, runs));
            let tap = fixture::recorder(&path, replacements(&scratch, &config_dir))
                .expect("create fixture");
            let cfg = SpawnConfig {
                claude: claude.clone(),
                cwd: scratch.clone(),
                add_dirs: vec![],
                config_dir: config_dir.clone(),
                model: "haiku".into(),
                permission_mode: "default".into(),
                start,
                env: std::env::vars().collect(),
                mcp_servers: vec![],
                confinement: None,
            };
            let t = cfg.spawn().expect("spawn claude");
            let (session, events, _init) = match Session::start(t, Some(tap)).await {
                Ok(s) => s,
                Err(e) => {
                    result = Err(format!("initialize: {e}"));
                    break;
                }
            };
            let mut d = Driver::new(session, events);
            let r = testkit::run(name, run, &mut d).await;
            let log = d.close().await;
            cost += log
                .iter()
                .filter_map(|e| match e {
                    Event::TurnEnded(t) => t.cost_usd,
                    _ => None,
                })
                .sum::<f64>();
            match r {
                Ok(id) => session_id = id.unwrap_or(session_id),
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        let _ = std::fs::remove_dir_all(&scratch);
        match result {
            Ok(()) => println!("ok    {name} (${cost:.4})"),
            Err(e) => {
                failed += 1;
                println!("FAIL  {name}: {e}");
            }
        }
    }
    std::process::exit(if failed == 0 { 0 } else { 1 });
}

/// Local strings that must not reach a committed fixture, longest first.
fn replacements(scratch: &Path, config_dir: &Path) -> Vec<(String, String)> {
    let s = scratch.to_string_lossy().into_owned();
    let c = config_dir.to_string_lossy().into_owned();
    let home = std::env::var("HOME").unwrap_or_default();
    let user = std::env::var("USER").unwrap_or_default();
    let mut r = vec![
        // The CLI names session folders after the cwd with / turned into -.
        (s.replace('/', "-"), "-$SCRATCH".to_owned()),
        (s, "$SCRATCH".to_owned()),
        (c, "$CONFIG".to_owned()),
        (home, "~".to_owned()),
    ];
    if user.len() > 2 {
        r.push((user, "$USER".to_owned()));
    }
    r
}

fn scratch_dir(name: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!("nc-record-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&base).expect("create scratch dir");
    base.canonicalize().expect("canonical scratch dir")
}

fn which(bin: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")?
        .to_str()?
        .split(':')
        .map(|d| Path::new(d).join(bin))
        .find(|p| p.is_file())
}
