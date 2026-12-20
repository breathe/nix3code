//! Worktrees and turn snapshots against real git repositories: what a turn changed is its
//! own, the user's index is never touched, and a worktree thread's agent works in its
//! worktree.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nc_claude::testkit::fake::{Fake, Step};
use nc_claude::{SpawnConfig, Transport};
use nc_protocol::{Change, Checkpoint, Event, ItemKind, Stored};
use nc_server::{Config, Engine, Launcher, Push};
use tokio::sync::broadcast;

/// The fake `claude`, noting the directory each process was started in.
struct Recording(Fake, Arc<Mutex<Vec<PathBuf>>>);

impl Launcher for Recording {
    fn launch(&self, cfg: &SpawnConfig) -> std::io::Result<Transport> {
        self.1.lock().unwrap().push(cfg.cwd.clone());
        Ok(self.0.launch(&cfg.start))
    }
}

struct World {
    base: PathBuf,
    project: PathBuf,
    cwds: Arc<Mutex<Vec<PathBuf>>>,
}

impl World {
    /// A project that is a git repository with one commit, unless `repo` is false.
    fn new(name: &str, repo: bool) -> World {
        let base =
            std::env::temp_dir().join(format!("nc-checkpoints-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let project = base.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let w = World {
            base,
            project,
            cwds: Arc::default(),
        };
        if repo {
            w.git(&["init", "--quiet", "--initial-branch=main"]);
            w.write("a.txt", "one\n");
            w.git(&["add", "a.txt"]);
            w.git(&[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "--quiet",
                "-m",
                "first",
            ]);
        }
        w
    }

    fn git(&self, args: &[&str]) -> String {
        git_in(&self.project, args)
    }

    fn write(&self, file: &str, text: &str) {
        std::fs::write(self.project.join(file), text).unwrap();
    }

    fn engine(&self, fake: &Fake) -> Engine {
        let cfg = Config {
            home: self.base.join("home"),
            claude: "/nix/store/fake-claude/bin/claude".into(),
            git: nc_server::testkit::git(),
            env: vec![],
            permission_mode: "default".into(),
            interrupt_grace: Duration::from_millis(200),
        };
        Engine::open(cfg, Arc::new(Recording(fake.clone(), self.cwds.clone()))).unwrap()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = Command::new(nc_server::testkit::git())
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

async fn until(
    rx: &mut broadcast::Receiver<Push>,
    what: &str,
    pred: impl Fn(&Event) -> bool,
) -> Event {
    let wait = async {
        loop {
            if let Push::Event(Stored { event, .. }) = rx.recv().await.expect("event stream")
                && pred(&event)
            {
                return event;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), wait)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

fn checkpointed(e: &Event) -> Option<Checkpoint> {
    match e {
        Event::TurnCheckpointed { checkpoint, .. } => Some(checkpoint.clone()),
        _ => None,
    }
}

async fn next_checkpoint(rx: &mut broadcast::Receiver<Push>) -> Checkpoint {
    checkpointed(&until(rx, "a snapshot", |e| checkpointed(e).is_some()).await).unwrap()
}

#[tokio::test]
async fn a_turn_records_what_it_changed_and_nothing_else() {
    let w = World::new("changes", true);
    let fake = Fake::default();
    fake.script(vec![Step::Hang("Working".into())]);
    fake.script(vec![Step::Text("Nothing to do".into())]);
    let e = w.engine(&fake);
    let p = e.add_project(&w.project, "project").unwrap();
    let a = e.add_account("Personal", None).unwrap();
    let t = e.create_thread(&p, &a, "A thread", "haiku").unwrap();
    let mut rx = e.subscribe();

    // Made before the turn: not the turn's.
    w.write("before.txt", "already here\n");
    let turn = e.send(&t, "change things").await.unwrap();
    until(&mut rx, "the agent at work", |e| {
        matches!(
            e,
            Event::ItemStarted {
                kind: ItemKind::AssistantText,
                ..
            }
        )
    })
    .await;
    // What the agent does while the turn runs.
    w.write("a.txt", "one\ntwo\n");
    w.write("b.txt", "new\n");
    e.interrupt(&t).await.unwrap();
    let c = next_checkpoint(&mut rx).await;

    let files: Vec<_> = c
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.change, f.added, f.removed))
        .collect();
    assert_eq!(
        files,
        [
            ("a.txt", Change::Modified, Some(1), Some(0)),
            ("b.txt", Change::Added, Some(1), Some(0)),
        ]
    );
    let d = e.thread(&t).unwrap().unwrap();
    assert_eq!(d.turns[0].checkpoint.as_ref(), Some(&c));

    let diff = e.turn_diff(&t, &turn).await.unwrap();
    assert_eq!(diff.files.len(), 2);
    let patch = diff.files[0].patch.as_deref().unwrap();
    assert!(patch.starts_with("diff --git a/a.txt b/a.txt"), "{patch}");
    assert!(patch.contains("\n+two\n"), "{patch}");

    // The user's own index is as it was: nothing staged.
    assert_eq!(
        w.git(&["status", "--porcelain"]),
        " M a.txt\n?? b.txt\n?? before.txt\n"
    );
    // The snapshots are kept on hidden refs, not branches.
    let refs = w.git(&["for-each-ref", "--format=%(refname)", "refs/nix3code"]);
    assert_eq!(refs.lines().count(), 2, "{refs}");
    assert_eq!(w.git(&["branch", "--format=%(refname:short)"]), "main\n");

    // A change made between turns is no turn's.
    w.write("between.txt", "mine\n");
    e.send(&t, "anything else?").await.unwrap();
    let c = next_checkpoint(&mut rx).await;
    assert_eq!(c.files, []);
}

#[tokio::test]
async fn a_worktree_thread_works_on_its_own_branch() {
    let w = World::new("worktree", true);
    let fake = Fake::default();
    fake.script(vec![Step::Text("Done".into())]);
    let e = w.engine(&fake);
    let a = e.add_account("Personal", None).unwrap();
    let mut rx = e.subscribe();

    let (t, _) = e
        .start_thread(&w.project, &[], &a, "haiku", "Fix the build", true)
        .await
        .unwrap();
    next_checkpoint(&mut rx).await;

    let thread = e.thread(&t).unwrap().unwrap().thread;
    let wt = thread.worktree.expect("a worktree");
    assert!(
        wt.branch.starts_with("nix3code/fix-the-build-"),
        "{}",
        wt.branch
    );
    assert_eq!(wt.base, w.git(&["rev-parse", "HEAD"]).trim());
    assert!(!wt.path.ends_with('/'), "{}", wt.path);
    let path = PathBuf::from(&wt.path);
    assert!(path.join("a.txt").is_file());
    assert_eq!(
        git_in(&path, &["branch", "--show-current"]).trim(),
        wt.branch
    );
    // The agent was started there, not in the project's checkout.
    assert_eq!(*w.cwds.lock().unwrap(), [path]);
    // The project's own checkout is where it was.
    assert_eq!(w.git(&["branch", "--show-current"]), "main\n");

    // A directory in no repository can't have one.
    let plain = w.base.join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    assert!(
        e.start_thread(&plain, &[], &a, "haiku", "x", true)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_directory_outside_git_records_no_snapshot() {
    let w = World::new("plain", false);
    let fake = Fake::default();
    fake.script(vec![Step::Text("Hello".into())]);
    fake.script(vec![Step::Text("Again".into())]);
    let e = w.engine(&fake);
    let p = e.add_project(&w.project, "project").unwrap();
    let a = e.add_account("Personal", None).unwrap();
    let t = e.create_thread(&p, &a, "A thread", "haiku").unwrap();
    let mut rx = e.subscribe();

    e.send(&t, "hi").await.unwrap();
    e.send(&t, "and again").await.unwrap();
    // The second turn runs once the first's snapshot is settled; it never comes.
    until(&mut rx, "the second turn's end", |e| {
        matches!(e, Event::TurnEnded { .. })
    })
    .await;
    until(&mut rx, "the second turn's end", |e| {
        matches!(e, Event::TurnEnded { .. })
    })
    .await;
    let d = e.thread(&t).unwrap().unwrap();
    assert_eq!(d.turns.len(), 2);
    assert!(d.turns.iter().all(|t| t.checkpoint.is_none()));
}

#[tokio::test]
async fn rolling_back_a_turn_restores_the_working_tree_and_keeps_ignored_files() {
    let w = World::new("rollback", true);
    w.write(".gitignore", "ignored.log\n");
    w.write("ignored.log", "keep me\n");
    w.write("keep.txt", "original\n");
    w.git(&["add", ".gitignore", "keep.txt"]);
    w.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "--quiet",
        "-m",
        "setup",
    ]);
    let head_before = w.git(&["rev-parse", "HEAD"]);

    let fake = Fake::default();
    fake.script(vec![Step::Hang("editing".into())]);
    let e = w.engine(&fake);
    let p = e.add_project(&w.project, "project").unwrap();
    let a = e.add_account("Personal", None).unwrap();
    let t = e.create_thread(&p, &a, "Rollback test", "haiku").unwrap();
    let mut rx = e.subscribe();

    let turn = e.send(&t, "mess up files").await.unwrap();
    until(&mut rx, "agent running", |ev| {
        matches!(
            ev,
            Event::ItemStarted {
                kind: ItemKind::AssistantText,
                ..
            }
        )
    })
    .await;
    // Modify an existing file, delete a file, and create a new nested file.
    w.write("a.txt", "corrupted\n");
    std::fs::remove_file(w.project.join("keep.txt")).unwrap();
    std::fs::create_dir_all(w.project.join("sub")).unwrap();
    w.write("sub/added.txt", "unwanted\n");

    e.interrupt(&t).await.unwrap();
    next_checkpoint(&mut rx).await;

    // An unrelated edit after the turn must survive in a recovery snapshot.
    w.write("notes.txt", "later work\n");
    let prefix = format!("refs/nix3code/checkpoints/{t}/{turn}/pre-rollback");
    // Block creation of the recovery ref. Nothing may be restored in this case.
    w.git(&["update-ref", &prefix, "HEAD"]);
    assert!(e.rollback_turn(&t, &turn, true).await.is_err());
    assert_eq!(
        std::fs::read_to_string(w.project.join("notes.txt")).unwrap(),
        "later work\n"
    );
    assert!(!e.thread(&t).unwrap().unwrap().turns[0].rolled_back);
    w.git(&["update-ref", "-d", &prefix]);

    // Roll back to before the turn.
    e.rollback_turn(&t, &turn, true).await.unwrap();

    assert_eq!(
        std::fs::read_to_string(w.project.join("a.txt")).unwrap(),
        "one\n"
    );
    assert_eq!(
        std::fs::read_to_string(w.project.join("keep.txt")).unwrap(),
        "original\n"
    );
    assert!(!w.project.join("sub/added.txt").exists());
    assert!(!w.project.join("sub").exists());
    assert_eq!(
        std::fs::read_to_string(w.project.join("ignored.log")).unwrap(),
        "keep me\n"
    );
    assert_eq!(w.git(&["rev-parse", "HEAD"]), head_before);

    let d = e.thread(&t).unwrap().unwrap();
    assert!(d.turns[0].rolled_back);
    let refs = w.git(&["for-each-ref", "--format=%(refname)", &prefix]);
    let recovery = refs.trim();
    assert_eq!(
        w.git(&["show", &format!("{recovery}:notes.txt")]),
        "later work\n"
    );
    assert_eq!(
        w.git(&["show", &format!("{recovery}:a.txt")]),
        "corrupted\n"
    );
    e.rollback_turn(&t, &turn, false).await.unwrap();
    assert_eq!(
        w.git(&["for-each-ref", "--format=%(refname)", &prefix])
            .lines()
            .count(),
        2
    );
    assert_eq!(
        w.git(&["show", &format!("{recovery}:notes.txt")]),
        "later work\n"
    );
}

#[tokio::test]
async fn lifecycle_and_deleting_a_worktree_thread_cleans_up_git_state() {
    let w = World::new("cleanup", true);
    let fake = Fake::default();
    fake.script(vec![Step::Text("Done".into())]);
    let e = w.engine(&fake);
    let a = e.add_account("Personal", None).unwrap();
    let mut rx = e.subscribe();

    let (t1, _) = e
        .start_thread(&w.project, &[], &a, "haiku", "First thread", true)
        .await
        .unwrap();
    next_checkpoint(&mut rx).await;

    let wt = e.thread(&t1).unwrap().unwrap().thread.worktree.unwrap();
    let wt_path = PathBuf::from(&wt.path);
    assert!(wt_path.is_dir());
    assert!(!w.git(&["for-each-ref", "refs/nix3code"]).is_empty());

    // Rename, pin, archive.
    e.rename_thread(&t1, "Renamed thread").unwrap();
    e.pin_thread(&t1, true).unwrap();
    e.archive_thread(&t1, true).await.unwrap();
    let th = e.thread(&t1).unwrap().unwrap().thread;
    assert_eq!(th.title, "Renamed thread");
    assert!(th.pinned);
    assert!(th.archived);

    // Delete cleans up projection, worktree dir, branch, and checkpoint refs.
    e.delete_thread(&t1).await.unwrap();
    assert!(e.thread(&t1).unwrap().is_none());
    assert!(e.shell().unwrap().threads.is_empty());
    assert!(!wt_path.exists());
    assert!(
        w.git(&["for-each-ref", "--format=%(refname)", "refs/nix3code"])
            .trim()
            .is_empty()
    );
    assert!(
        !w.git(&["branch", "--format=%(refname:short)"])
            .lines()
            .any(|b| b == wt.branch)
    );
}
