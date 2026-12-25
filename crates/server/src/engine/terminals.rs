//! Interactive PTY terminal sessions managed by the server.
//!
//! Terminals are ephemeral live shell processes (not stored in the SQLite event log). Each
//! terminal runs in a thread's working directory (worktree when present) or an explicit server
//! directory, inherits that directory's authorization domain environment, keeps a bounded 64 KiB
//! scrollback ring buffer with a monotonic byte offset for gapless/duplicate-free attach and
//! reconnect, and is cleaned up on close, thread deletion, or server shutdown.

use std::collections::VecDeque;
use std::os::unix::process::ExitStatusExt as _;
use std::path::Path;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64_STD;
use nc_protocol::wire::ops;
use provable_trust::Acquired;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::checkpoints::workdir;
use super::{Engine, Error, Inner, Push, Result, new_id};

/// Bounded raw-byte scrollback retained per terminal for attach / reconnect.
const MAX_SCROLLBACK: usize = 64 * 1024;
/// Upper bound on concurrent open terminals per server.
const MAX_TERMINALS: usize = 32;
/// Maximum input chunk accepted per command (64 KiB).
const MAX_INPUT_BYTES: usize = 64 * 1024;
/// Allowed terminal grid bounds.
const MAX_COLS: u16 = 500;
const MAX_ROWS: u16 = 200;

struct TerminalState {
    cols: u16,
    rows: u16,
    status: ops::TerminalStatus,
    /// Total bytes appended to the stream so far.
    offset: u64,
    /// Tail bytes of the stream (up to [`MAX_SCROLLBACK`]).
    scrollback: VecDeque<u8>,
}

pub(super) struct TerminalSession {
    id: String,
    thread_id: Option<String>,
    cwd: String,
    shell: String,
    state: Mutex<TerminalState>,
    writer: tokio::sync::Mutex<Option<pty_process::OwnedWritePty>>,
    child: tokio::sync::Mutex<Option<tokio::process::Child>>,
    /// Kept alive while the shell runs so any sealed domain credentials remain on disk and
    /// are cleaned up automatically once the process exits or is closed.
    held: Mutex<Vec<Acquired>>,
}

impl TerminalSession {
    fn info(&self) -> ops::TerminalInfo {
        let s = self.state.lock().unwrap();
        ops::TerminalInfo {
            terminal_id: self.id.clone(),
            thread_id: self.thread_id.clone(),
            cwd: self.cwd.clone(),
            shell: self.shell.clone(),
            cols: s.cols,
            rows: s.rows,
            status: s.status.clone(),
        }
    }

    fn snapshot(&self) -> ops::TerminalOpened {
        let s = self.state.lock().unwrap();
        let bytes: Vec<u8> = s.scrollback.iter().copied().collect();
        ops::TerminalOpened {
            info: ops::TerminalInfo {
                terminal_id: self.id.clone(),
                thread_id: self.thread_id.clone(),
                cwd: self.cwd.clone(),
                shell: self.shell.clone(),
                cols: s.cols,
                rows: s.rows,
                status: s.status.clone(),
            },
            offset: s.offset,
            data_b64: B64_STD.encode(&bytes),
        }
    }

    async fn close(&self) {
        // Drop the writer half first so EOF/HUP propagates to the child PTY.
        self.writer.lock().await.take();
        let mut child_guard = self.child.lock().await;
        if let Some(mut child) = child_guard.take() {
            let _ = child.kill().await;
            if let Ok(status) = child.wait().await {
                let mut s = self.state.lock().unwrap();
                if matches!(s.status, ops::TerminalStatus::Running) {
                    s.status = ops::TerminalStatus::Exited {
                        code: status.code(),
                        signal: status.signal(),
                    };
                }
            }
        }
        drop(child_guard);
        self.held.lock().unwrap().clear();
    }
}

fn validate_size(cols: u16, rows: u16) -> Result<()> {
    if cols == 0 || rows == 0 || cols > MAX_COLS || rows > MAX_ROWS {
        return Err(Error::Invalid(format!(
            "terminal size {cols}x{rows} out of range (1..={MAX_COLS} x 1..={MAX_ROWS})"
        )));
    }
    Ok(())
}

fn default_shell(env: &[(String, String)]) -> String {
    env.iter()
        .find(|(k, _)| k == "SHELL")
        .map(|(_, v)| v.as_str())
        .filter(|s| !s.is_empty() && Path::new(s).is_file())
        .unwrap_or("/bin/sh")
        .to_owned()
}

impl Engine {
    /// The thread a live terminal belongs to, if any (used by the listener for thread-scoped
    /// Biscuit authorization).
    pub fn terminal_thread(&self, terminal_id: &str) -> Option<String> {
        self.inner
            .terminals
            .lock()
            .unwrap()
            .get(terminal_id)
            .and_then(|t| t.thread_id.clone())
    }

    /// Open a new interactive PTY terminal in `thread_id`'s working directory (worktree when
    /// present) or at `path`.
    pub async fn open_terminal(
        &self,
        thread_id: Option<&str>,
        path: Option<&Path>,
        cols: u16,
        rows: u16,
    ) -> Result<ops::TerminalOpened> {
        validate_size(cols, rows)?;
        if self.inner.terminals.lock().unwrap().len() >= MAX_TERMINALS {
            return Err(Error::Invalid(format!(
                "too many open terminals (limit {MAX_TERMINALS})"
            )));
        }

        let shell_snap = self.execution_shell()?;
        let (cwd, domain) = match (thread_id, path) {
            (Some(tid), None) => {
                let detail = self
                    .thread(tid)?
                    .ok_or_else(|| Error::NotFound(format!("thread {tid}")))?;
                super::agent_tools::thread_domain_id(&shell_snap, &detail.thread)?;
                let project = self.project_of(&detail.thread)?;
                let dir = workdir(&shell_snap, &detail.thread)?;
                let dom = shell_snap.domain_of(&project.path).cloned();
                (dir, dom)
            }
            (None, Some(p)) => {
                if !p.is_absolute() || !p.is_dir() {
                    return Err(Error::NotFound(format!("directory {}", p.display())));
                }
                let p_str = p.to_string_lossy();
                let dom = shell_snap.domain_of(&p_str).cloned();
                (p.to_path_buf(), dom)
            }
            (Some(_), Some(_)) => {
                return Err(Error::Invalid(
                    "specify either thread_id or path, not both".into(),
                ));
            }
            (None, None) => {
                return Err(Error::Invalid(
                    "terminal.open requires either thread_id or path".into(),
                ));
            }
        };

        if !cwd.is_dir() {
            return Err(Error::NotFound(format!("directory {}", cwd.display())));
        }

        let devshell = self.inner.devshell.resolve(&cwd, &self.inner.cfg.env).await;
        let base_with_devshell = crate::devshell::merge_env(&self.inner.cfg.env, &devshell);
        let dom_env = crate::domain::environment(domain.as_ref(), &base_with_devshell);
        let shell_bin = default_shell(&dom_env.env);

        let (pty, pts) = pty_process::open()
            .map_err(|e| Error::Io(std::io::Error::other(format!("pty open: {e}"))))?;
        pty.resize(pty_process::Size::new(rows, cols))
            .map_err(|e| Error::Io(std::io::Error::other(format!("pty resize: {e}"))))?;

        let mut cmd = pty_process::Command::new(&shell_bin)
            .current_dir(&cwd)
            .env_clear();
        for (k, v) in &dom_env.env {
            cmd = cmd.env(k, v);
        }
        cmd = cmd
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor");

        let child = cmd
            .spawn(pts)
            .map_err(|e| Error::Io(std::io::Error::other(format!("pty spawn: {e}"))))?;
        let (read_pty, write_pty) = pty.into_split();

        let id = new_id();
        let cwd_str = cwd.to_string_lossy().into_owned();
        let session = Arc::new(TerminalSession {
            id: id.clone(),
            thread_id: thread_id.map(str::to_owned),
            cwd: cwd_str,
            shell: shell_bin,
            state: Mutex::new(TerminalState {
                cols,
                rows,
                status: ops::TerminalStatus::Running,
                offset: 0,
                scrollback: VecDeque::new(),
            }),
            writer: tokio::sync::Mutex::new(Some(write_pty)),
            child: tokio::sync::Mutex::new(Some(child)),
            held: Mutex::new(dom_env.held),
        });

        self.inner
            .terminals
            .lock()
            .unwrap()
            .insert(id.clone(), session.clone());

        let snapshot = session.snapshot();
        tokio::spawn(read_pty_loop(self.inner.clone(), session, read_pty));
        Ok(snapshot)
    }

    pub fn list_terminals(&self, thread_id: Option<&str>) -> ops::TerminalListReply {
        let mut terminals: Vec<ops::TerminalInfo> = self
            .inner
            .terminals
            .lock()
            .unwrap()
            .values()
            .filter(|t| thread_id.is_none_or(|wanted| t.thread_id.as_deref() == Some(wanted)))
            .map(|t| t.info())
            .collect();
        terminals.sort_by(|a, b| a.terminal_id.cmp(&b.terminal_id));
        ops::TerminalListReply { terminals }
    }

    pub fn terminal_snapshot(&self, terminal_id: &str) -> Result<ops::TerminalOpened> {
        let session = self.terminal_session(terminal_id)?;
        Ok(session.snapshot())
    }

    pub async fn terminal_input(&self, terminal_id: &str, data_b64: &str) -> Result<()> {
        let bytes = B64_STD
            .decode(data_b64)
            .map_err(|e| Error::Invalid(format!("bad base64 input: {e}")))?;
        if bytes.len() > MAX_INPUT_BYTES {
            return Err(Error::Invalid(format!(
                "terminal input exceeds {MAX_INPUT_BYTES} bytes"
            )));
        }
        let session = self.terminal_session(terminal_id)?;
        let mut writer = session.writer.lock().await;
        let Some(w) = writer.as_mut() else {
            return Err(Error::NotRunning(format!("terminal {terminal_id}")));
        };
        w.write_all(&bytes).await?;
        w.flush().await?;
        Ok(())
    }

    pub async fn terminal_resize(&self, terminal_id: &str, cols: u16, rows: u16) -> Result<()> {
        validate_size(cols, rows)?;
        let session = self.terminal_session(terminal_id)?;
        let writer = session.writer.lock().await;
        let Some(w) = writer.as_ref() else {
            return Err(Error::NotRunning(format!("terminal {terminal_id}")));
        };
        w.resize(pty_process::Size::new(rows, cols))
            .map_err(|e| Error::Io(std::io::Error::other(format!("pty resize: {e}"))))?;
        let mut s = session.state.lock().unwrap();
        s.cols = cols;
        s.rows = rows;
        Ok(())
    }

    pub async fn close_terminal(&self, terminal_id: &str) -> Result<()> {
        let session = self
            .inner
            .terminals
            .lock()
            .unwrap()
            .remove(terminal_id)
            .ok_or_else(|| Error::NotFound(format!("terminal {terminal_id}")))?;
        session.close().await;
        Ok(())
    }

    pub(super) async fn close_thread_terminals(&self, thread_id: &str) {
        let sessions: Vec<Arc<TerminalSession>> = {
            let mut map = self.inner.terminals.lock().unwrap();
            let ids: Vec<String> = map
                .iter()
                .filter(|(_, s)| s.thread_id.as_deref() == Some(thread_id))
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter().filter_map(|id| map.remove(&id)).collect()
        };
        for s in sessions {
            s.close().await;
        }
    }

    pub(super) async fn close_all_terminals(&self) {
        let sessions: Vec<Arc<TerminalSession>> = self
            .inner
            .terminals
            .lock()
            .unwrap()
            .drain()
            .map(|(_, s)| s)
            .collect();
        for s in sessions {
            s.close().await;
        }
    }

    fn terminal_session(&self, terminal_id: &str) -> Result<Arc<TerminalSession>> {
        self.inner
            .terminals
            .lock()
            .unwrap()
            .get(terminal_id)
            .cloned()
            .ok_or_else(|| Error::NotFound(format!("terminal {terminal_id}")))
    }
}

async fn read_pty_loop(
    inner: Arc<Inner>,
    session: Arc<TerminalSession>,
    mut reader: pty_process::OwnedReadPty,
) {
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                let chunk = buf[..n].to_vec();
                let start_offset = {
                    let mut s = session.state.lock().unwrap();
                    let start = s.offset;
                    s.offset += n as u64;
                    if chunk.len() >= MAX_SCROLLBACK {
                        s.scrollback.clear();
                        s.scrollback.extend(&chunk[chunk.len() - MAX_SCROLLBACK..]);
                    } else {
                        let overflow =
                            (s.scrollback.len() + chunk.len()).saturating_sub(MAX_SCROLLBACK);
                        if overflow > 0 {
                            s.scrollback.drain(..overflow);
                        }
                        s.scrollback.extend(&chunk);
                    }
                    start
                };
                let _ = inner.pushes.send(Push::TerminalOutput {
                    terminal_id: session.id.clone(),
                    offset: start_offset,
                    data: chunk,
                });
            }
            Err(_) => {
                // On Linux, reading from a PTY master after the slave closes returns EIO.
                break;
            }
        }
    }

    // Reap child and determine exit code or signal, preserving any exit status already
    // recorded by `TerminalSession::close`.
    let reaped = {
        let mut guard = session.child.lock().await;
        match guard.take() {
            Some(mut child) => child.wait().await.ok().map(|st| (st.code(), st.signal())),
            None => None,
        }
    };
    session.writer.lock().await.take();
    session.held.lock().unwrap().clear();
    let (code, signal) = {
        let mut s = session.state.lock().unwrap();
        if let Some((code, signal)) = reaped {
            s.status = ops::TerminalStatus::Exited { code, signal };
        }
        match s.status {
            ops::TerminalStatus::Exited { code, signal } => (code, signal),
            ops::TerminalStatus::Running => {
                s.status = ops::TerminalStatus::Exited {
                    code: None,
                    signal: None,
                };
                (None, None)
            }
        }
    };
    let _ = inner.pushes.send(Push::TerminalExit {
        terminal_id: session.id.clone(),
        code,
        signal,
    });
}
