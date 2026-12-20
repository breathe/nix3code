//! The restart path against the real, pinned `claude` on Haiku: start a turn, kill the
//! server mid-turn (dropping the engine kills the child, like a crash), then recover.
//!
//! nix develop -c cargo run -p nc-server --example restart -- ~/.nix3code/accounts/recorder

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
    let base = std::env::temp_dir().join(format!("nc-restart-{}", std::process::id()));
    let project = base.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();
    let open = || {
        let cfg = Config {
            home: base.join("home"),
            git: nc_server::testkit::git(),
            claude: std::env::var("NIX3CODE_CLAUDE")
                .expect("NIX3CODE_CLAUDE (run inside nix develop)")
                .into(),
            env: std::env::vars().collect(),
            permission_mode: "default".into(),
            interrupt_grace: Duration::from_secs(10),
        };
        Engine::open(cfg, Arc::new(ProcessLauncher)).unwrap()
    };

    let e = open();
    let p = e.add_project(&project, "scratch").unwrap();
    let a = e.add_account("recorder", Some(account.into())).unwrap();
    let t = e.create_thread(&p, &a, "restart", "haiku").unwrap();
    let mut rx = e.subscribe();
    e.send(&t, "Count from 1 to 60, one number per line, nothing else.")
        .await
        .unwrap();
    loop {
        if let Push::Event(Stored {
            event: Event::ItemTextAppended { text, .. },
            ..
        }) = rx.recv().await.unwrap()
        {
            println!("[before the crash, streamed: {:?}]", text);
            break;
        }
    }
    drop(rx);
    drop(e);
    println!("[server killed mid-turn]");
    tokio::time::sleep(Duration::from_millis(500)).await;

    let e = open();
    let mut rx = e.subscribe();
    e.recover().await.unwrap();
    let wait = async {
        loop {
            if let Push::Event(Stored {
                event: Event::TurnEnded { cause: None, .. },
                ..
            }) = rx.recv().await.unwrap()
            {
                break;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(120), wait)
        .await
        .expect("continuation finished");
    let d = e.thread(&t).unwrap().unwrap();
    for turn in &d.turns {
        println!(
            "turn {} {:?} continues={:?} cause={:?} cost={:?}",
            turn.ordinal,
            turn.status,
            turn.continues.is_some(),
            turn.cause,
            turn.cost_usd
        );
    }
    for item in &d.items {
        let text: String = item.text.chars().take(120).collect();
        println!("  {:?} {:?}: {:?}", item.kind, item.status, text);
    }
    e.shutdown().await;
    let _ = std::fs::remove_dir_all(&base);
}
