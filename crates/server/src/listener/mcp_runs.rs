//! Automatic per-session MCP bridge provisioning, background + synchronous token rotation,
//! per-run credential directory management, and fail-closed revocation cleanup.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime};

use crate::engine::{McpBridgeFactory, McpSessionGuard};

use super::{ActiveAgentRun, AgentRunGrant, DEFAULT_AGENT_RUN_TTL, Server};

impl Server {
    /// Wire automatic per-session MCP bridge provisioning into [`crate::engine::Engine`]: every
    /// spawned agent session receives a short-lived thread-attenuated Biscuit token written to a
    /// `0600` file under `<home>/mcp-runs/<run-id>/creds.json`, pointed at `mcp_addr`, renewed
    /// automatically while the session and its authorization remain active, and revoked + deleted
    /// on exit.
    pub fn attach_mcp_bridge(self: &Arc<Self>, mcp_addr: SocketAddr, bridge_exe: PathBuf) {
        self.attach_mcp_bridge_with_ttl(mcp_addr, bridge_exe, DEFAULT_AGENT_RUN_TTL);
    }

    /// Like [`Server::attach_mcp_bridge`], with a custom per-token TTL (used by tests to verify
    /// live credential rotation and revocation without waiting 24 hours).
    pub fn attach_mcp_bridge_with_ttl(
        self: &Arc<Self>,
        mcp_addr: SocketAddr,
        bridge_exe: PathBuf,
        ttl: Duration,
    ) {
        // Sweep any stale credential files or run directories left behind by an unclean shutdown.
        let dir = self.engine.home().join("mcp-runs");
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    let _ = std::fs::remove_dir_all(entry.path());
                } else {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
        let factory = Arc::new(ServerMcpFactory {
            server: Arc::downgrade(self),
            mcp_addr,
            bridge_exe,
            ttl: ttl.max(Duration::from_millis(200)),
        });
        self.engine.set_mcp_factory(factory);
    }
}

struct ServerMcpFactory {
    server: Weak<Server>,
    mcp_addr: SocketAddr,
    bridge_exe: PathBuf,
    ttl: Duration,
}

struct McpRunState {
    closed: bool,
    expires_at: SystemTime,
    /// Non-revoked tokens minted for this session: `(revocation_id, revoke_after)`.
    /// `None` marks the currently active token; `Some(at)` marks a superseded token in its
    /// brief overlap grace window.
    active_tokens: Vec<(Vec<u8>, Option<SystemTime>)>,
}

struct McpRunRotator {
    server: Weak<Server>,
    mcp_addr: SocketAddr,
    thread_id: String,
    initial_domain: Option<String>,
    run_dir: PathBuf,
    creds_path: PathBuf,
    tmp_path: PathBuf,
    ttl: Duration,
    renew_margin: Duration,
    overlap_grace: Duration,
    wake: Arc<tokio::sync::Notify>,
    state: Mutex<McpRunState>,
}

enum RenewError {
    /// Permanent authority or lifecycle denial: fail closed and stop background renewal.
    Fatal(String),
    /// Transient I/O failure: preserve the background worker and retry after backoff.
    Transient(String),
}

impl RenewError {
    fn into_message(self) -> String {
        match self {
            Self::Fatal(msg) | Self::Transient(msg) => msg,
        }
    }
}

impl McpRunRotator {
    fn write_tmp_creds(&self, grant: &AgentRunGrant) -> Result<(), String> {
        let creds = crate::mcp::BridgeCreds {
            addr: self.mcp_addr.to_string(),
            thread_id: self.thread_id.clone(),
            token: grant.token.clone(),
            key_hex: hex::encode(grant.key.to_bytes()),
        };
        let bytes = serde_json::to_vec(&creds).map_err(|e| e.to_string())?;
        let _ = std::fs::remove_file(&self.tmp_path);
        write_private_file(&self.tmp_path, &bytes).map_err(|e| e.to_string())?;
        Ok(())
    }

    fn write_creds(&self, grant: &AgentRunGrant) -> Result<(), String> {
        self.write_tmp_creds(grant)?;
        std::fs::rename(&self.tmp_path, &self.creds_path).map_err(|e| e.to_string())?;
        Ok(())
    }

    fn revoke_due_locked(&self, st: &mut McpRunState, now: SystemTime) {
        let server = self.server.upgrade();
        st.active_tokens.retain(|(rev_id, revoke_after)| {
            if revoke_after.is_some_and(|at| at <= now) {
                if let Some(ref s) = server {
                    s.revoke_agent_run(rev_id);
                }
                false
            } else {
                true
            }
        });
    }

    fn revoke_all_locked(&self, st: &mut McpRunState) {
        st.closed = true;
        if let Some(s) = self.server.upgrade() {
            for (rev_id, _) in st.active_tokens.drain(..) {
                s.revoke_agent_run(&rev_id);
            }
        } else {
            st.active_tokens.clear();
        }
    }

    /// Re-verify live authority (never extending explicitly revoked credentials or changed
    /// domains), revoke any due superseded tokens, and rotate when within `renew_margin` of
    /// expiry (or already past expiry, e.g. after host sleep).
    fn refresh_if_needed(&self) -> Result<(), RenewError> {
        let mut st = self.state.lock().unwrap();
        if st.closed {
            return Err(RenewError::Fatal(
                "MCP session credentials already closed".into(),
            ));
        }
        let now = SystemTime::now();
        self.revoke_due_locked(&mut st, now);
        let Some(server) = self.server.upgrade() else {
            st.closed = true;
            return Err(RenewError::Fatal("server shut down".into()));
        };

        // Never mint a replacement after an explicit external revocation of the active grant.
        let current_active_ids: Vec<Vec<u8>> = st
            .active_tokens
            .iter()
            .filter(|(_, revoke_after)| revoke_after.is_none())
            .map(|(rev_id, _)| rev_id.clone())
            .collect();
        if current_active_ids.is_empty()
            || !current_active_ids
                .iter()
                .all(|rev_id| server.is_agent_run_active(rev_id))
        {
            self.revoke_all_locked(&mut st);
            return Err(RenewError::Fatal("MCP session grant was revoked".into()));
        }

        // Always verify domain invariants before allowing session reuse or token renewal so
        // moving both project and login to another domain immediately invalidates the old run.
        match server.engine.verify_active_thread_domain(&self.thread_id) {
            Ok(current_domain) if current_domain == self.initial_domain => {}
            Ok(_) => {
                self.revoke_all_locked(&mut st);
                return Err(RenewError::Fatal(
                    "thread authorization domain changed".into(),
                ));
            }
            Err(e) => {
                self.revoke_all_locked(&mut st);
                return Err(RenewError::Fatal(format!(
                    "thread authority no longer valid: {e}"
                )));
            }
        }

        if now + self.renew_margin < st.expires_at {
            return Ok(());
        }
        // Issue the candidate token without activating it yet, stage the private temp file,
        // then atomically verify predecessors are still active while activating the replacement.
        let grant = server
            .issue_unregistered_agent_run(&self.thread_id, self.ttl)
            .map_err(|e| RenewError::Fatal(e.to_string()))?;
        if let Err(e) = self.write_tmp_creds(&grant) {
            let _ = std::fs::remove_file(&self.tmp_path);
            return Err(RenewError::Transient(e));
        }
        let activated = server.activate_replacement_run(
            &current_active_ids,
            grant.revocation_id.clone(),
            ActiveAgentRun {
                thread_id: self.thread_id.clone(),
                domain_id: self.initial_domain.clone(),
            },
        );
        if !activated {
            let _ = std::fs::remove_file(&self.tmp_path);
            self.revoke_all_locked(&mut st);
            return Err(RenewError::Fatal("MCP session grant was revoked".into()));
        }
        if let Err(e) = std::fs::rename(&self.tmp_path, &self.creds_path) {
            server.revoke_agent_run(&grant.revocation_id);
            let _ = std::fs::remove_file(&self.tmp_path);
            return Err(RenewError::Transient(e.to_string()));
        }
        let revoke_old_at = now + self.overlap_grace;
        for (_, revoke_after) in &mut st.active_tokens {
            if revoke_after.is_none() {
                *revoke_after = Some(revoke_old_at);
            }
        }
        st.active_tokens.push((grant.revocation_id, None));
        st.expires_at = now + self.ttl;
        self.wake.notify_one();
        Ok(())
    }

    /// How long the background rotator should sleep before the next rotation or grace revocation.
    /// Returns `None` once closed.
    fn next_wake(&self) -> Option<Duration> {
        let st = self.state.lock().unwrap();
        if st.closed {
            return None;
        }
        let now = SystemTime::now();
        let mut earliest = st.expires_at.checked_sub(self.renew_margin).unwrap_or(now);
        for (_, revoke_after) in &st.active_tokens {
            if let Some(at) = *revoke_after
                && at < earliest
            {
                earliest = at;
            }
        }
        let wait = earliest.duration_since(now).unwrap_or(Duration::ZERO);
        Some(wait.max(Duration::from_millis(10)))
    }

    fn close(&self) {
        let mut st = self.state.lock().unwrap();
        self.revoke_all_locked(&mut st);
        drop(st);
        let _ = std::fs::remove_file(&self.tmp_path);
        crate::devshell::remove_startup(&self.creds_path.with_extension("shell"));
        let _ = std::fs::remove_file(&self.creds_path);
        let _ = std::fs::remove_dir(&self.run_dir);
    }
}

impl McpBridgeFactory for ServerMcpFactory {
    fn mint_for_thread(
        &self,
        thread_id: &str,
        expected_domain: Option<&str>,
    ) -> Result<McpSessionGuard, String> {
        let server = self
            .server
            .upgrade()
            .ok_or_else(|| "server shut down".to_owned())?;
        let now = SystemTime::now();
        let grant = server
            .mint_agent_run_in_domain(thread_id, expected_domain, self.ttl)
            .map_err(|e| e.to_string())?;
        let initial_domain = expected_domain.map(str::to_owned);
        let root_dir = server.engine.home().join("mcp-runs");
        std::fs::create_dir_all(&root_dir).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(&root_dir, std::fs::Permissions::from_mode(0o700));
        }
        let run_id = uuid::Uuid::new_v4().to_string();
        let run_dir = root_dir.join(&run_id);
        std::fs::create_dir(&run_dir).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(&run_dir, std::fs::Permissions::from_mode(0o700));
        }
        let creds_path = run_dir.join("creds.json");
        let tmp_path = root_dir.join(format!("{run_id}.tmp"));
        let renew_margin = self.ttl / 2;
        let overlap_grace = (self.ttl / 4).min(Duration::from_secs(60));
        let wake = Arc::new(tokio::sync::Notify::new());
        let rotator = Arc::new(McpRunRotator {
            server: self.server.clone(),
            mcp_addr: self.mcp_addr,
            thread_id: thread_id.to_owned(),
            initial_domain,
            run_dir,
            creds_path: creds_path.clone(),
            tmp_path,
            ttl: self.ttl,
            renew_margin,
            overlap_grace,
            wake: wake.clone(),
            state: Mutex::new(McpRunState {
                closed: false,
                expires_at: now + self.ttl,
                active_tokens: vec![(grant.revocation_id.clone(), None)],
            }),
        });
        if let Err(e) = rotator.write_creds(&grant) {
            rotator.close();
            return Err(e);
        }

        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        let transient_backoff =
            (self.ttl / 8).clamp(Duration::from_millis(50), Duration::from_secs(30));
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let bg = Arc::downgrade(&rotator);
            handle.spawn(async move {
                let mut retry_delay: Option<Duration> = None;
                loop {
                    let wait = match retry_delay.take() {
                        Some(backoff) => backoff,
                        None => {
                            let Some(r) = bg.upgrade() else { break };
                            let Some(w) = r.next_wake() else { break };
                            w
                        }
                    };
                    tokio::select! {
                        changed = stop_rx.changed() => {
                            if changed.is_err() || *stop_rx.borrow() {
                                break;
                            }
                        }
                        _ = wake.notified() => {}
                        _ = tokio::time::sleep(wait) => {
                            let Some(r) = bg.upgrade() else { break };
                            match r.refresh_if_needed() {
                                Ok(()) => {}
                                Err(RenewError::Fatal(e)) => {
                                    tracing::debug!(thread = %r.thread_id, error = %e, "MCP credential background renewal stopped");
                                    break;
                                }
                                Err(RenewError::Transient(e)) => {
                                    tracing::warn!(thread = %r.thread_id, error = %e, "transient MCP credential renewal failure; will retry");
                                    retry_delay = Some(transient_backoff);
                                }
                            }
                        }
                    }
                }
            });
        }

        let server_cfg = nc_agent::McpServerConfig {
            name: "nix3code".into(),
            command: self.bridge_exe.clone(),
            args: vec!["mcp-bridge".into()],
            env: vec![(
                crate::mcp::BRIDGE_CREDS_ENV.into(),
                creds_path.to_string_lossy().into_owned(),
            )],
        };
        let renew_rotator = rotator.clone();
        let renew_fn: crate::engine::McpRenewFn = Arc::new(move || {
            renew_rotator
                .refresh_if_needed()
                .map_err(RenewError::into_message)
        });
        Ok(McpSessionGuard::with_renew(
            server_cfg,
            renew_fn,
            move || {
                let _ = stop_tx.send(true);
                rotator.close();
            },
        ))
    }
}

fn write_private_file(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{Config, Engine, Launcher};
    use crate::tailnet::Identify;
    use nc_claude::SpawnConfig;
    use nc_trust::{Authority, Peer, Verifier, unix_now};

    struct NoopLauncher;
    impl Launcher for NoopLauncher {
        fn launch(&self, _cfg: &SpawnConfig) -> std::io::Result<nc_agent::Transport> {
            Err(std::io::Error::other("unused"))
        }
    }

    struct DummyIdentify;
    impl Identify for DummyIdentify {
        fn whois(
            &self,
            _addr: SocketAddr,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Peer, crate::tailnet::Error>> + Send + '_>,
        > {
            Box::pin(async {
                Ok(Peer {
                    node: "local".into(),
                    user: Some("owner@example".into()),
                    tags: vec![],
                })
            })
        }
    }

    #[tokio::test]
    async fn rotator_handles_post_sleep_expiry_and_transient_write_failure() {
        let dir = std::env::temp_dir().join(format!(
            "nc-rotator-unit-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let proj = dir.join("repo");
        std::fs::create_dir_all(&proj).unwrap();

        let engine = Engine::open(
            Config {
                home: dir.join("home"),
                claude: PathBuf::from("/nonexistent"),
                git: PathBuf::from("/usr/bin/git"),
                env: vec![],
                permission_mode: "default".into(),
                interrupt_grace: Duration::from_millis(100),
            },
            Arc::new(NoopLauncher),
        )
        .unwrap();
        let authority = Authority::generate();
        let verifier = Verifier::new(authority.public(), unix_now() - 5);
        let server = Arc::new(Server::new(
            engine,
            authority,
            verifier,
            "owner@example".into(),
            Arc::new(DummyIdentify),
        ));

        let pid = server.engine.add_project(&proj, "repo").unwrap();
        let acc = server
            .engine
            .add_account_for("claude", "personal", None)
            .unwrap();
        let tid = server
            .engine
            .create_thread(&pid, &acc, "Sleep recovery", "haiku")
            .unwrap();

        let root_dir = server.engine.home().join("mcp-runs");
        let run_dir = root_dir.join("run-1");
        std::fs::create_dir_all(&run_dir).unwrap();
        let creds_path = run_dir.join("creds.json");
        let tmp_path = root_dir.join("run-1.tmp");

        let grant1 = server
            .mint_agent_run(&tid, Duration::from_secs(3600))
            .unwrap();
        let rotator = McpRunRotator {
            server: Arc::downgrade(&server),
            mcp_addr: "127.0.0.1:7341".parse().unwrap(),
            thread_id: tid.clone(),
            initial_domain: None,
            run_dir: run_dir.clone(),
            creds_path: creds_path.clone(),
            tmp_path: tmp_path.clone(),
            ttl: Duration::from_secs(3600),
            renew_margin: Duration::from_secs(1800),
            overlap_grace: Duration::from_secs(60),
            wake: Arc::new(tokio::sync::Notify::new()),
            state: Mutex::new(McpRunState {
                closed: false,
                expires_at: SystemTime::now() - Duration::from_secs(3600),
                active_tokens: vec![(grant1.revocation_id.clone(), None)],
            }),
        };
        rotator.write_creds(&grant1).unwrap();

        // 1. Forced post-sleep expiry: synchronous refresh rotates immediately.
        assert!(rotator.refresh_if_needed().is_ok());
        let after_sleep: crate::mcp::BridgeCreds =
            serde_json::from_slice(&std::fs::read(&creds_path).unwrap()).unwrap();
        assert_ne!(after_sleep.token, grant1.token);

        // Expire grace on grant1 and force a transient write failure (obstruct creds_path with a dir).
        {
            let mut st = rotator.state.lock().unwrap();
            for (_, revoke_after) in &mut st.active_tokens {
                if revoke_after.is_some() {
                    *revoke_after = Some(SystemTime::now() - Duration::from_secs(1));
                }
            }
            st.expires_at = SystemTime::now() - Duration::from_secs(1);
        }
        let backup = dir.join("creds.bak");
        std::fs::rename(&creds_path, &backup).unwrap();
        std::fs::create_dir(&creds_path).unwrap();

        let err = rotator
            .refresh_if_needed()
            .expect_err("obstructed target should fail transiently");
        assert!(
            matches!(err, RenewError::Transient(_)),
            "expected Transient error"
        );
        // No leaked untracked grant and no leftover temp file.
        assert_eq!(server.active_runs.lock().unwrap().len(), 1);
        assert!(!tmp_path.exists());

        // 2. Once the obstruction clears, a subsequent renewal succeeds cleanly.
        std::fs::remove_dir(&creds_path).unwrap();
        std::fs::rename(&backup, &creds_path).unwrap();
        assert!(rotator.refresh_if_needed().is_ok());
        let recovered: crate::mcp::BridgeCreds =
            serde_json::from_slice(&std::fs::read(&creds_path).unwrap()).unwrap();
        assert_ne!(recovered.token, after_sleep.token);

        // 3. Atomic compare-and-activate refuses replacement if predecessor was revoked concurrently.
        let current_rev_id = nc_trust::revocation_ids(&recovered.token, server.authority.public())
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        let candidate = server
            .issue_unregistered_agent_run(&tid, Duration::from_secs(60))
            .unwrap();
        server.revoke_agent_run(&current_rev_id);
        assert!(
            !server.activate_replacement_run(
                &[current_rev_id],
                candidate.revocation_id.clone(),
                ActiveAgentRun {
                    thread_id: tid.clone(),
                    domain_id: None,
                },
            ),
            "replacement must not activate once predecessor was revoked"
        );
        assert!(!server.is_agent_run_active(&candidate.revocation_id));

        // 4. Minting with a stale/mismatched expected_domain is refused without activating a grant.
        let active_before = server.active_runs.lock().unwrap().len();
        let mismatch =
            server.mint_agent_run_in_domain(&tid, Some("wrong-domain"), Duration::from_secs(60));
        assert!(
            mismatch.is_err(),
            "stale session domain must be refused at mint time"
        );
        assert_eq!(server.active_runs.lock().unwrap().len(), active_before);

        rotator.close();
        assert!(server.active_runs.lock().unwrap().is_empty());
        assert!(!run_dir.exists());

        server.engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
