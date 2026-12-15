//! A background command against the real, pinned `claude` on Haiku: the turn ends while the
//! command runs, and the turn the CLI starts by itself when it finishes must be recorded.
//!
//! nix develop -c cargo run -p nc-server --example background -- ~/.nix-code/accounts/recorder

use std::sync::Arc;
use std::time::Duration;

use nc_protocol::{Event, Stored};
use nc_server::{Config, Engine, ProcessLauncher, Push};

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt().with_env_filter("info").init();
    let account = std::env::args()
        .nth(1)
        .expect("a signed-in account directory");
    let base = std::env::temp_dir().join(format!("nc-background-{}", std::process::id()));
    let project = base.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();
    let cfg = Config {
        home: base.join("home"),
        git: nc_server::testkit::git(),
        claude: std::env::var("NIX_CODE_CLAUDE")
            .expect("NIX_CODE_CLAUDE (run inside nix develop)")
            .into(),
        env: std::env::vars().collect(),
        permission_mode: "default".into(),
        interrupt_grace: Duration::from_secs(10),
    };
    let e = Engine::open(cfg, Arc::new(ProcessLauncher)).unwrap();
    let p = e.add_project(&project, "scratch").unwrap();
    let a = e.add_account("recorder", Some(account.into())).unwrap();
    let t = e.create_thread(&p, &a, "background", "haiku").unwrap();
    let mut rx = e.subscribe();
    e.send(
        &t,
        "Run `sleep 6; echo finished-ok` with the Bash tool, run_in_background true. Then reply \
         just 'started' and end your turn; do not wait for it.",
    )
    .await
    .unwrap();
    let wait = async {
        let mut ended = 0;
        while ended < 2 {
            match rx.recv().await.unwrap() {
                Push::Event(Stored {
                    event: Event::RequestOpened { request_id, .. },
                    ..
                }) => e.respond(&t, &request_id, true).await.unwrap(),
                Push::Event(Stored {
                    event: Event::TurnEnded { .. },
                    ..
                }) => ended += 1,
                _ => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(120), wait)
        .await
        .expect("both turns finished");
    let d = e.thread(&t).unwrap().unwrap();
    for turn in &d.turns {
        println!(
            "turn {} {:?} origin={:?} cost={:?}",
            turn.ordinal, turn.status, turn.origin, turn.cost_usd
        );
        for i in d.items.iter().filter(|i| i.turn_id == turn.id) {
            println!("  {:?}: {:?}", i.kind, i.text);
        }
    }
    assert_eq!(d.turns.len(), 2);
    assert!(d.turns[1].origin.is_some());
    let _ = std::fs::remove_dir_all(&base);
}
