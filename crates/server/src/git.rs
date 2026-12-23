//! What the server does with git: a worktree for a thread, a snapshot of a working directory
//! on a hidden ref, and what differs between two snapshots. Always the pinned `git`, by path.
//!
//! A snapshot is built in a copy of the checkout's index, so the user's index, branch and
//! stash are never touched. It holds every file `git add -A` would: tracked and untracked,
//! not ignored ones.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use nc_protocol::{Change, FileChange};

/// A file's patch larger than this is not shown, only counted.
const MAX_PATCH: usize = 512 * 1024;

#[derive(Debug)]
pub struct Error(pub String);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

type Result<T> = std::result::Result<T, Error>;

pub struct Git {
    bin: PathBuf,
    /// Where temporary index files go.
    scratch: PathBuf,
}

/// One file of a diff: what changed, and its patch unless too large to show.
pub struct FileDiff {
    pub change: FileChange,
    pub patch: Option<String>,
}

impl Git {
    pub fn new(bin: PathBuf, scratch: PathBuf) -> Git {
        Git { bin, scratch }
    }

    fn command(&self, dir: &Path) -> Command {
        let mut c = Command::new(&self.bin);
        c.current_dir(dir)
            // Hardening: never execute repository-supplied hooks, fsmonitor, or ambient
            // git/SSH overrides during host-side git operations.
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
            ])
            // Nothing of the server's own environment chooses the repository.
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_SSH_COMMAND")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_GLOBAL")
            .env_remove("GIT_CONFIG_SYSTEM")
            .env_remove("GIT_EXTERNAL_DIFF")
            .env_remove("GIT_EXEC_PATH")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null());
        c
    }

    fn output(&self, mut c: Command) -> Result<Vec<u8>> {
        let out = c
            .output()
            .map_err(|e| Error(format!("git could not run: {e}")))?;
        if !out.status.success() {
            return Err(Error(format!(
                "git failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(out.stdout)
    }

    fn line(&self, dir: &Path, args: &[&str]) -> Result<String> {
        let mut c = self.command(dir);
        c.args(args);
        let out = self.output(c)?;
        Ok(String::from_utf8_lossy(&out).trim().to_owned())
    }

    /// The top of the checkout holding `dir`; `None` when it is in none.
    pub fn toplevel(&self, dir: &Path) -> Option<PathBuf> {
        self.line(dir, &["rev-parse", "--show-toplevel"])
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    }

    /// Resolve `rev` to its full commit SHA (refuses non-commits and unknown refs).
    pub fn resolve_rev(&self, dir: &Path, rev: &str) -> Result<String> {
        let spec = format!("{rev}^{{commit}}");
        let sha = self.line(dir, &["rev-parse", "--verify", &spec])?;
        if sha.len() < 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Error(format!("invalid commit id {sha:?}")));
        }
        Ok(sha)
    }

    /// One-line subject of commit `rev`.
    pub fn commit_subject(&self, dir: &Path, rev: &str) -> Result<String> {
        self.line(dir, &["show", "-s", "--format=%s", rev])
    }

    /// List all `*.nix` file paths tracked in commit `rev`.
    pub fn list_nix_files(&self, dir: &Path, rev: &str) -> Result<Vec<String>> {
        let mut c = self.command(dir);
        c.args(["ls-tree", "-r", "--name-only", rev]);
        let out = self.output(c)?;
        let mut files: Vec<String> = String::from_utf8_lossy(&out)
            .lines()
            .filter(|p| p.ends_with(".nix"))
            .map(str::to_owned)
            .collect();
        files.sort();
        Ok(files)
    }

    /// Read a tracked file's contents at commit `rev`, or `None` if absent in that commit.
    pub fn show_file(&self, dir: &Path, rev: &str, rel_path: &str) -> Result<Option<String>> {
        let spec = format!("{rev}:{rel_path}");
        let mut c = self.command(dir);
        c.args(["show", &spec]);
        let out = c
            .output()
            .map_err(|e| Error(format!("git could not run: {e}")))?;
        if !out.status.success() {
            return Ok(None);
        }
        Ok(Some(String::from_utf8_lossy(&out.stdout).into_owned()))
    }

    /// Make a worktree at `path` on a new `branch` from what `repo` has checked out. Returns
    /// the commit it was made from.
    pub fn worktree_add(&self, repo: &Path, path: &Path, branch: &str) -> Result<String> {
        let base = self
            .line(repo, &["rev-parse", "--verify", "HEAD^{commit}"])
            .map_err(|_| Error("the repository has no commit to start a worktree from".into()))?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| Error(e.to_string()))?;
        }
        let mut c = self.command(repo);
        c.args(["worktree", "add", "--quiet", "-b", branch])
            .arg(path)
            .arg(&base);
        self.output(c)?;
        Ok(base)
    }

    /// Snapshot the working directory `dir` is in as a commit, kept by `refname`. `None` when
    /// `dir` is in no git checkout.
    pub fn capture(&self, dir: &Path, refname: &str) -> Result<Option<String>> {
        let Some(top) = self.toplevel(dir) else {
            return Ok(None);
        };
        let index = self.line(
            &top,
            &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        )?;
        std::fs::create_dir_all(&self.scratch).map_err(|e| Error(e.to_string()))?;
        let scratch = Scratch(
            self.scratch
                .join(format!("index-{}", uuid::Uuid::new_v4().simple())),
        );
        // Starting from the checkout's own index, only what changed since is read again. A
        // repository with nothing ever added has none: git then starts from an empty one.
        match std::fs::copy(&index, &scratch.0) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error(format!("copying the index: {e}"))),
        }
        let with_index = |args: &[&str]| -> Result<String> {
            let mut c = self.command(&top);
            c.env("GIT_INDEX_FILE", &scratch.0).args(args);
            Ok(String::from_utf8_lossy(&self.output(c)?).trim().to_owned())
        };
        with_index(&["add", "--all", "--", "."])?;
        let tree = with_index(&["write-tree"])?;
        let head = self
            .line(&top, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
            .ok()
            .filter(|h| !h.is_empty());
        let mut c = self.command(&top);
        c.args(["commit-tree", &tree, "-m", "nix3code checkpoint"])
            .env("GIT_AUTHOR_NAME", "nix3code")
            .env("GIT_AUTHOR_EMAIL", "nix3code@localhost")
            .env("GIT_COMMITTER_NAME", "nix3code")
            .env("GIT_COMMITTER_EMAIL", "nix3code@localhost");
        if let Some(head) = &head {
            c.args(["-p", head]);
        }
        let commit = String::from_utf8_lossy(&self.output(c)?).trim().to_owned();
        self.line(&top, &["update-ref", refname, &commit])?;
        Ok(Some(commit))
    }

    /// The files that differ between two snapshots, in path order.
    pub fn changes(&self, dir: &Path, from: &str, to: &str) -> Result<Vec<FileChange>> {
        let mut names = self.command(dir);
        names.args(diff_args(&["--name-status", "-z"], from, to));
        let names = self.output(names)?;
        let mut counts = self.command(dir);
        counts.args(diff_args(&["--numstat", "-z"], from, to));
        let counts = self.output(counts)?;
        let mut files = parse_name_status(&names)?;
        let counts = parse_numstat(&counts)?;
        if counts.len() != files.len() {
            return Err(Error("git's two lists of changed files differ".into()));
        }
        for (f, (added, removed)) in files.iter_mut().zip(counts) {
            f.added = added;
            f.removed = removed;
        }
        Ok(files)
    }

    /// The changes between two snapshots with each file's patch.
    pub fn diff(&self, dir: &Path, from: &str, to: &str) -> Result<Vec<FileDiff>> {
        let files = self.changes(dir, from, to)?;
        let mut c = self.command(dir);
        c.args(diff_args(&["--patch"], from, to));
        let patch = self.output(c)?;
        let patches = split_patch(&patch);
        if patches.len() != files.len() {
            return Err(Error("git's patch does not match its list of files".into()));
        }
        Ok(files
            .into_iter()
            .zip(patches)
            .map(|(change, p)| FileDiff {
                change,
                patch: (p.len() <= MAX_PATCH).then(|| String::from_utf8_lossy(p).into_owned()),
            })
            .collect())
    }

    /// Restore the working tree holding `dir` to the exact tree of `commit`, leaving `HEAD`,
    /// the checkout's own git index, and ignored files untouched.
    pub fn restore(&self, dir: &Path, commit: &str) -> Result<()> {
        let top = self
            .toplevel(dir)
            .ok_or_else(|| Error(format!("{} is in no git repository", dir.display())))?;
        std::fs::create_dir_all(&self.scratch).map_err(|e| Error(e.to_string()))?;
        let scratch = Scratch(
            self.scratch
                .join(format!("restore-{}", uuid::Uuid::new_v4().simple())),
        );
        let run_with_index = |args: &[&str]| -> Result<Vec<u8>> {
            let mut c = self.command(&top);
            c.env("GIT_INDEX_FILE", &scratch.0).args(args);
            self.output(c)
        };
        run_with_index(&["read-tree", commit])?;
        // Any non-ignored file on disk absent from `commit` was added after it; remove it.
        let extras = run_with_index(&["ls-files", "--others", "--exclude-standard", "-z"])?;
        for rel in extras.split(|b| *b == 0).filter(|s| !s.is_empty()) {
            let rel = String::from_utf8_lossy(rel);
            let path = top.join(rel.as_ref());
            if path.is_file() || path.is_symlink() {
                let _ = std::fs::remove_file(&path);
                let mut cur = path.parent();
                while let Some(dir) = cur {
                    if dir == top || std::fs::remove_dir(dir).is_err() {
                        break;
                    }
                    cur = dir.parent();
                }
            }
        }
        run_with_index(&["checkout-index", "--all", "--force"])?;
        Ok(())
    }

    /// Remove a thread's worktree and delete its branch (best-effort when already gone).
    pub fn worktree_remove(&self, repo: &Path, worktree_path: &Path, branch: &str) -> Result<()> {
        let Some(top) = self.toplevel(repo) else {
            return Ok(());
        };
        if worktree_path.exists() {
            let mut c = self.command(&top);
            c.args(["worktree", "remove", "--force"]).arg(worktree_path);
            let _ = self.output(c);
        }
        let _ = self.line(&top, &["worktree", "prune"]);
        let _ = self.line(&top, &["branch", "-D", branch]);
        Ok(())
    }

    /// Delete every hidden ref under `prefix` (e.g. `refs/nix3code/checkpoints/<thread>`).
    pub fn prune_refs(&self, repo: &Path, prefix: &str) -> Result<usize> {
        let Some(top) = self.toplevel(repo) else {
            return Ok(0);
        };
        let mut c = self.command(&top);
        c.args(["for-each-ref", "--format=%(refname)", prefix]);
        let out = self.output(c)?;
        let mut removed = 0;
        for line in String::from_utf8_lossy(&out).lines() {
            let r = line.trim();
            if !r.is_empty() && self.line(&top, &["update-ref", "-d", r]).is_ok() {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Tracked and non-ignored untracked files under `dir`, relative to `dir`. `None` when
    /// `dir` is not inside a git checkout.
    pub fn list_files(&self, dir: &Path) -> Result<Option<Vec<String>>> {
        if self.toplevel(dir).is_none() {
            return Ok(None);
        }
        let mut c = self.command(dir);
        c.args([
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ]);
        let out = self.output(c)?;
        let files = out
            .split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        Ok(Some(files))
    }
}

/// A temporary index, removed when dropped (with the lock git may have left beside it).
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).ok();
        std::fs::remove_file(self.0.with_extension("lock")).ok();
    }
}

/// The same diff, however it is printed: renames found, no tool of the user's run.
fn diff_args<'a>(how: &[&'a str], from: &'a str, to: &'a str) -> Vec<&'a str> {
    let mut args = vec![
        "-c",
        "core.quotepath=off",
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--find-renames",
    ];
    args.extend_from_slice(how);
    args.extend([from, to, "--"]);
    args
}

fn fields(out: &[u8]) -> impl Iterator<Item = String> + '_ {
    out.split(|b| *b == 0)
        .filter(|f| !f.is_empty())
        .map(|f| String::from_utf8_lossy(f).into_owned())
}

/// `--name-status -z`: a status, then one path, or two for a rename or copy.
fn parse_name_status(out: &[u8]) -> Result<Vec<FileChange>> {
    let mut it = fields(out);
    let mut files = Vec::new();
    while let Some(status) = it.next() {
        let bad = || Error(format!("unexpected git status {status:?}"));
        let (change, old_path) = match status.chars().next() {
            Some('A') => (Change::Added, None),
            Some('M' | 'T') => (Change::Modified, None),
            Some('D') => (Change::Deleted, None),
            Some('R' | 'C') => (Change::Renamed, Some(it.next().ok_or_else(bad)?)),
            _ => return Err(bad()),
        };
        let path = it.next().ok_or_else(bad)?;
        files.push(FileChange {
            path,
            old_path,
            change,
            added: None,
            removed: None,
        });
    }
    Ok(files)
}

/// `--numstat -z`: `added\tremoved\tpath`, or for a rename `added\tremoved\t` then the two
/// paths as fields of their own; `-` for a binary file.
fn parse_numstat(out: &[u8]) -> Result<Vec<(Option<u32>, Option<u32>)>> {
    let mut it = fields(out);
    let mut counts = Vec::new();
    while let Some(f) = it.next() {
        let mut parts = f.splitn(3, '\t');
        let (Some(a), Some(r), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            return Err(Error(format!("unexpected git numstat {f:?}")));
        };
        if path.is_empty() {
            // A rename: its two paths follow.
            it.next();
            it.next();
        }
        counts.push((a.parse().ok(), r.parse().ok()));
    }
    Ok(counts)
}

/// A patch, cut where each file's part begins.
fn split_patch(patch: &[u8]) -> Vec<&[u8]> {
    let mut starts: Vec<usize> = Vec::new();
    let mut at = 0;
    for line in patch.split_inclusive(|b| *b == b'\n') {
        if line.starts_with(b"diff --git ") {
            starts.push(at);
        }
        at += line.len();
    }
    starts
        .iter()
        .enumerate()
        .map(|(i, &s)| &patch[s..starts.get(i + 1).copied().unwrap_or(patch.len())])
        .collect()
}

/// A branch name's last part from a thread's title: lower-case words joined by `-`.
pub fn slug(title: &str) -> String {
    let mut s = String::new();
    for c in title.chars() {
        if c.is_ascii_alphanumeric() {
            s.push(c.to_ascii_lowercase());
        } else if !s.ends_with('-') && !s.is_empty() {
            s.push('-');
        }
        if s.len() >= 40 {
            break;
        }
    }
    let s = s.trim_end_matches('-').to_owned();
    if s.is_empty() { "thread".into() } else { s }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_status_and_numstat_line_up() {
        let names = b"M\0a.txt\0R087\0old name.rs\0new name.rs\0A\0bin.png\0D\0gone\0";
        let counts = b"3\t1\ta.txt\0" as &[u8];
        let counts = [
            counts,
            b"2\t2\t\0old name.rs\0new name.rs\0",
            b"-\t-\tbin.png\0",
            b"0\t5\tgone\0",
        ]
        .concat();
        let files = parse_name_status(names).unwrap();
        let counts = parse_numstat(&counts).unwrap();
        assert_eq!(files.len(), 4);
        assert_eq!(files[1].change, Change::Renamed);
        assert_eq!(files[1].old_path.as_deref(), Some("old name.rs"));
        assert_eq!(files[1].path, "new name.rs");
        assert_eq!(
            counts,
            vec![
                (Some(3), Some(1)),
                (Some(2), Some(2)),
                (None, None),
                (Some(0), Some(5))
            ]
        );
    }

    #[test]
    fn slugs() {
        assert_eq!(slug("Fix the build, please!"), "fix-the-build-please");
        assert_eq!(slug("¿?"), "thread");
    }
}
