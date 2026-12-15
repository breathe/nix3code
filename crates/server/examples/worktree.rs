//! A worktree thread against the real, pinned `claude` on Haiku: it writes a file in its
//! own worktree, and the turn's snapshot and diff say so.
//!
//! nix develop -c cargo run -p nc-server --example worktree -- ~/.nix-code/accounts/recorder

use std::process::Command;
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
    let base = std::env::temp_dir().join(format!("nc-worktree-{}", std::process::id()));
    let repo = base.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let repo = repo.canonicalize().unwrap();
    let git = nc_server::testkit::git();
    let run = |args: &[&str]| {
        let ok = Command::new(&git)
            .current_dir(&repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    };
    std::fs::write(repo.join("README.md"), "# scratch\n").unwrap();
    run(&["init", "--quiet", "--initial-branch=main"]);
    run(&["add", "-A"]);
    run(&["commit", "--quiet", "-m", "first"]);

    let cfg = Config {
        home: base.join("home"),
        git,
        claude: std::env::var("NIX_CODE_CLAUDE")
            .expect("NIX_CODE_CLAUDE (run inside nix develop)")
            .into(),
        env: std::env::vars().collect(),
        // Edits need no approval here, so the turn runs on its own.
        permission_mode: "acceptEdits".into(),
        interrupt_grace: Duration::from_secs(10),
    };
    let e = Engine::open(cfg, Arc::new(ProcessLauncher)).unwrap();
    let a = e.add_account("recorder", Some(account.into())).unwrap();
    let mut rx = e.subscribe();
    let (t, turn) = e
        .start_thread(
            &repo,
            &[],
            &a,
            "haiku",
            "Create a file hello.txt containing the single line: hello from the worktree. Then add a second line to README.md saying: Edited by Claude. Use your file tools, and reply with one short sentence.",
            true,
        )
        .await
        .unwrap();
    let wait = async {
        loop {
            if let Push::Event(Stored {
                event: Event::TurnCheckpointed { checkpoint, .. },
                ..
            }) = rx.recv().await.unwrap()
            {
                return checkpoint;
            }
        }
    };
    let c = tokio::time::timeout(Duration::from_secs(180), wait)
        .await
        .expect("the turn was snapshotted");
    let d = e.thread(&t).unwrap().unwrap();
    let wt = d.thread.worktree.clone().unwrap();
    println!("worktree {} on {}", wt.path, wt.branch);
    println!("turn {:?}, files: {:?}", d.turns[0].status, c.files);
    for f in e.turn_diff(&t, &turn).await.unwrap().files {
        println!("{}", f.patch.unwrap_or_default());
    }
    let main = Command::new(nc_server::testkit::git())
        .current_dir(&repo)
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    println!(
        "the project's own checkout: {:?}",
        String::from_utf8_lossy(&main.stdout)
    );
    e.shutdown().await;
    std::fs::remove_dir_all(&base).ok();
}
