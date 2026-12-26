//! The WebSocket listener. Every connection is checked at the upgrade and every command after
//! it, by the one policy in `nc-trust`; a connection without a token may only enroll.

mod external;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime};

use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as B64_STD, URL_SAFE_NO_PAD as B64};
use futures_util::{SinkExt, StreamExt};
use nc_protocol::wire::{
    COMMAND_METHOD, Command, ErrorCode, ServerFrame, UPGRADE_METHOD, WS_PATH, header, ops,
};
use nc_protocol::{Event, Stored};
use nc_trust::{
    Authority, ENROLL_OPERATIONS, FileKey, Operation, Peer, Proof, Refusal, Signer, Verifier,
    revocation_ids, unix_now,
};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::broadcast::error::RecvError;

use crate::engine::{Engine, Error as EngineError, McpBridgeFactory, McpSessionGuard, Push};
use crate::tailnet::Identify;

/// Short-lived, thread-scoped credentials minted for one agent run's local MCP calls.
pub struct AgentRunGrant {
    pub token: String,
    pub key: FileKey,
    pub revocation_id: Vec<u8>,
}

/// Metadata bound to a live ephemeral agent-run token minted by this server process.
#[derive(Debug, Clone)]
pub(crate) struct ActiveAgentRun {
    thread_id: String,
    /// Original authorization domain pinned when the session/grant was minted.
    domain_id: Option<String>,
}

/// What every connection shares.
pub struct Server {
    pub engine: Engine,
    pub authority: Authority,
    pub verifier: Verifier,
    /// The Tailscale login that may enroll devices: the owner of the server's node.
    pub owner: String,
    pub identify: Arc<dyn Identify>,
    /// Live (non-revoked) ephemeral agent-run root token ids minted by THIS server process,
    /// pinned to their thread and original authorization domain. Starts empty on restart so
    /// prior-process tokens (including copied superseded tokens) are immediately rejected.
    active_runs: Mutex<HashMap<Vec<u8>, ActiveAgentRun>>,
    /// Set when the server stops: every connection closes, so a graceful shutdown finishes.
    stop: tokio::sync::watch::Sender<bool>,
}

/// Default lifetime of a per-session MCP bridge Biscuit token before automatic rotation.
pub const DEFAULT_AGENT_RUN_TTL: Duration = Duration::from_secs(24 * 60 * 60);

impl Server {
    pub fn new(
        engine: Engine,
        authority: Authority,
        verifier: Verifier,
        owner: String,
        identify: Arc<dyn Identify>,
    ) -> Server {
        Server {
            engine,
            authority,
            verifier,
            owner,
            identify,
            active_runs: Mutex::default(),
            stop: tokio::sync::watch::channel(false).0,
        }
    }

    /// Issue an ephemeral P-256 key and thread-attenuated Biscuit token WITHOUT activating it
    /// in `active_runs` yet. Callers activate it either immediately (`mint_agent_run`) or
    /// atomically against still-active predecessors (`activate_replacement_run`).
    fn issue_unregistered_agent_run(
        &self,
        thread_id: &str,
        ttl: Duration,
    ) -> Result<AgentRunGrant, Refusal> {
        let key = FileKey::generate();
        let expires_at = SystemTime::now() + ttl;
        let token = self.authority.issue_agent_run(
            &self.owner,
            &key.public_key(),
            thread_id,
            expires_at,
        )?;
        let ids = revocation_ids(&token, self.authority.public())?;
        let revocation_id = ids
            .into_iter()
            .next()
            .ok_or_else(|| Refusal::Token("no revocation id".into()))?;
        Ok(AgentRunGrant {
            token,
            key,
            revocation_id,
        })
    }

    /// Mint an ephemeral P-256 key and a short-lived Biscuit token attenuated to
    /// `AGENT_OPERATIONS` and `thread_id`, verifying the thread still belongs to
    /// `expected_domain` and pinning the grant to that exact domain.
    pub(crate) fn mint_agent_run_in_domain(
        &self,
        thread_id: &str,
        expected_domain: Option<&str>,
        ttl: Duration,
    ) -> Result<AgentRunGrant, Refusal> {
        let current_domain = self
            .engine
            .verify_active_thread_domain(thread_id)
            .map_err(|e| Refusal::Denied(e.to_string()))?;
        if current_domain.as_deref() != expected_domain {
            return Err(Refusal::Denied(
                "thread authorization domain changed during session startup".into(),
            ));
        }
        let grant = self.issue_unregistered_agent_run(thread_id, ttl)?;
        self.active_runs.lock().unwrap().insert(
            grant.revocation_id.clone(),
            ActiveAgentRun {
                thread_id: thread_id.to_owned(),
                domain_id: current_domain,
            },
        );
        Ok(grant)
    }

    /// Mint an ephemeral P-256 key and a short-lived Biscuit token attenuated to
    /// `AGENT_OPERATIONS` and `thread_id`, pinned to the thread's current authorization domain.
    pub fn mint_agent_run(&self, thread_id: &str, ttl: Duration) -> Result<AgentRunGrant, Refusal> {
        let domain_id = self
            .engine
            .verify_active_thread_domain(thread_id)
            .map_err(|e| Refusal::Denied(e.to_string()))?;
        let grant = self.issue_unregistered_agent_run(thread_id, ttl)?;
        self.active_runs.lock().unwrap().insert(
            grant.revocation_id.clone(),
            ActiveAgentRun {
                thread_id: thread_id.to_owned(),
                domain_id,
            },
        );
        Ok(grant)
    }

    /// Atomically verify that every `required_active` root token id is still present in
    /// `active_runs` (and not persistently revoked) and, under the same lock, activate `new_id`.
    /// Prevents a concurrent `revoke_agent_run` from racing between checking the old grant and
    /// activating its replacement.
    pub(crate) fn activate_replacement_run(
        &self,
        required_active: &[Vec<u8>],
        new_id: Vec<u8>,
        run: ActiveAgentRun,
    ) -> bool {
        if required_active.is_empty() {
            return false;
        }
        if self
            .engine
            .with_store(|s| s.is_revoked(required_active))
            .unwrap_or(true)
        {
            return false;
        }
        let mut runs = self.active_runs.lock().unwrap();
        if !required_active.iter().all(|id| runs.contains_key(id)) {
            return false;
        }
        runs.insert(new_id, run);
        true
    }

    /// Immediately revoke an ephemeral agent-run token (for example when its turn ends).
    pub fn revoke_agent_run(&self, revocation_id: &[u8]) {
        self.active_runs.lock().unwrap().remove(revocation_id);
    }

    /// True when `revocation_id` is still an active, non-revoked agent-run grant on this server.
    pub(crate) fn is_agent_run_active(&self, revocation_id: &[u8]) -> bool {
        let in_mem = self.active_runs.lock().unwrap().contains_key(revocation_id);
        if !in_mem {
            return false;
        }
        !self
            .engine
            .with_store(|s| s.is_revoked(&[revocation_id.to_vec()]))
            .unwrap_or(true)
    }

    /// Wire automatic per-session MCP bridge provisioning into [`Engine`]: every spawned agent
    /// session receives a short-lived thread-attenuated Biscuit token written to a `0600` file
    /// under `<home>/mcp-runs/<run-id>/creds.json`, pointed at `mcp_addr`, renewed automatically
    /// while the session and its authorization remain active, and revoked + deleted on exit.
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

pub fn router(server: Arc<Server>) -> Router {
    Router::new()
        .route(WS_PATH, get(upgrade))
        .route(crate::mcp::MCP_PATH, post(crate::mcp::handle))
        .with_state(server)
}

/// Loopback-only MCP router (served on `127.0.0.1:0` so child agent CLIs on tagged servers
/// always authenticate locally via attenuated Biscuit tokens without Tailscale whois confusion).
pub fn mcp_router(server: Arc<Server>) -> Router {
    Router::new()
        .route(crate::mcp::MCP_PATH, post(crate::mcp::handle))
        .with_state(server)
}

/// Serve the loopback MCP listener until `server`'s shutdown signal fires.
pub async fn serve_mcp(
    listener: tokio::net::TcpListener,
    server: Arc<Server>,
) -> std::io::Result<()> {
    let mut stopped = server.stop.subscribe();
    axum::serve(
        listener,
        mcp_router(server).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let _ = stopped.wait_for(|s| *s).await;
    })
    .await
}

/// Serve until the listener fails or `shutdown` resolves.
pub async fn serve(
    listener: tokio::net::TcpListener,
    server: Arc<Server>,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let stop = server.stop.clone();
    let mut stopped = stop.subscribe();
    tokio::spawn(async move {
        shutdown.await;
        let _ = stop.send(true);
    });
    axum::serve(
        listener,
        router(server).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let _ = stopped.wait_for(|s| *s).await;
    })
    .await
}

/// Who is on a connection, once the upgrade checked out.
struct Caller {
    peer: Peer,
    key: Vec<u8>,
    /// `None`: an unenrolled device, which may only enroll.
    token: Option<String>,
}

fn refuse(why: impl std::fmt::Display) -> Response {
    tracing::info!(%why, "refused a connection");
    (StatusCode::UNAUTHORIZED, why.to_string()).into_response()
}

async fn upgrade(
    State(server): State<Arc<Server>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let h = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let proof = match (|| {
        let key = hex::decode(h(header::KEY)?).ok()?;
        let ts = h(header::TS)?.parse().ok()?;
        let nonce: [u8; 16] = hex::decode(h(header::NONCE)?).ok()?.try_into().ok()?;
        let sig = B64.decode(h(header::SIG)?).ok()?;
        Some(Proof {
            key,
            ts,
            nonce,
            sig,
        })
    })() {
        Some(p) => p,
        None => return refuse("missing or malformed proof headers"),
    };
    let peer = match server.identify.whois(addr).await {
        Ok(p) => p,
        Err(e) => return refuse(format!("not a tailnet peer: {e}")),
    };
    let token = h(header::TOKEN);
    let now = unix_now();
    let checked = match &token {
        Some(t) => {
            let op = Operation {
                name: "connect".into(),
                thread: None,
            };
            server
                .authorize(t, &proof, UPGRADE_METHOD, WS_PATH, b"", &peer, &op, now)
                .map(drop)
        }
        None => server.may_enroll(&peer).and_then(|()| {
            server
                .verifier
                .check_proof(&proof, UPGRADE_METHOD, WS_PATH, b"", &[], now)
        }),
    };
    if let Err(e) = checked {
        return refuse(e);
    }
    let caller = Caller {
        peer,
        key: proof.key,
        token,
    };
    ws.on_upgrade(move |socket| connection(server, caller, socket))
}

impl Server {
    #[allow(clippy::too_many_arguments)]
    fn authorize(
        &self,
        token: &str,
        proof: &Proof,
        method: &str,
        path: &str,
        body: &[u8],
        peer: &Peer,
        op: &Operation,
        now: u64,
    ) -> Result<(), Refusal> {
        self.authorize_request(
            token,
            proof,
            method,
            path,
            body,
            peer,
            std::slice::from_ref(op),
            now,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn authorize_request(
        &self,
        token: &str,
        proof: &Proof,
        method: &str,
        path: &str,
        body: &[u8],
        peer: &Peer,
        ops: &[Operation],
        now: u64,
    ) -> Result<(), Refusal> {
        let revoked = |ids: &[Vec<u8>]| {
            self.engine
                .with_store(|s| s.is_revoked(ids))
                .unwrap_or(true)
        };
        self.verifier
            .authorize_all(token, proof, method, path, body, peer, ops, &revoked, now)
            .map(drop)
    }

    /// Authorize a local MCP agent-run request. In addition to full Biscuit + P-256 verification
    /// and persistent store revocations, requires the token's root revocation id to be in THIS
    /// server process's live `active_runs` map AND verifies the thread is still active in the
    /// exact authorization domain pinned when the grant was minted.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn authorize_mcp_request(
        &self,
        token: &str,
        proof: &Proof,
        method: &str,
        path: &str,
        body: &[u8],
        peer: &Peer,
        ops: &[Operation],
        now: u64,
    ) -> Result<(), Refusal> {
        let revoked = |ids: &[Vec<u8>]| {
            let active_run = {
                let runs = self.active_runs.lock().unwrap();
                ids.first().and_then(|root_id| runs.get(root_id).cloned())
            };
            let Some(run) = active_run else {
                return true;
            };
            let domain_ok = self
                .engine
                .verify_active_thread_domain(&run.thread_id)
                .is_ok_and(|current| current == run.domain_id);
            if !domain_ok {
                if let Some(root_id) = ids.first() {
                    self.active_runs.lock().unwrap().remove(root_id);
                }
                return true;
            }
            self.engine
                .with_store(|s| s.is_revoked(ids))
                .unwrap_or(true)
        };
        self.verifier
            .authorize_all(token, proof, method, path, body, peer, ops, &revoked, now)
            .map(drop)
    }

    /// Only the owner, from a user-owned node, may enroll a device.
    fn may_enroll(&self, peer: &Peer) -> Result<(), Refusal> {
        match &peer.user {
            Some(u) if *u == self.owner => Ok(()),
            _ => Err(Refusal::Denied(format!(
                "only {} may enroll devices",
                self.owner
            ))),
        }
    }
}

/// What a connection is subscribed to: each with the seq/offset its snapshot was taken at.
#[derive(Default)]
struct Subs {
    shell: Option<u64>,
    threads: HashMap<String, u64>,
    /// Subscribed terminals → byte offset already delivered to this connection.
    terminals: HashMap<String, u64>,
}

/// Events the sidebar needs: everything but item contents.
fn shell_event(e: &Event) -> bool {
    !matches!(
        e,
        Event::ItemStarted { .. }
            | Event::ItemTextAppended { .. }
            | Event::ItemFinished { .. }
            | Event::ToolResultRecorded { .. }
    )
}

async fn connection(server: Arc<Server>, caller: Caller, socket: WebSocket) {
    // Subscribe before any snapshot is read, so nothing between the two is missed.
    let mut pushes = server.engine.subscribe();
    let (mut tx, mut rx) = socket.split();
    let mut subs = Subs::default();
    let mut stopping = server.stop.subscribe();
    loop {
        let frame = tokio::select! {
            // The only change is to `true`: the server is stopping.
            _ = stopping.changed() => {
                let _ = tx.send(Message::Close(None)).await;
                break;
            }
            msg = rx.next() => match msg {
                Some(Ok(Message::Text(text))) => Some(command(&server, &caller, &mut subs, text.as_str()).await),
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                Some(Ok(_)) => None,
            },
            push = pushes.recv() => match push {
                Ok(Push::Event(stored)) => forward(&subs, stored),
                Ok(Push::Delta(delta)) => subs.threads.contains_key(&delta.thread_id).then_some(ServerFrame::Delta { delta }),
                Ok(Push::TerminalOutput { terminal_id, offset, data }) => forward_terminal(&mut subs, terminal_id, offset, &data),
                Ok(Push::TerminalExit { terminal_id, code, signal }) => subs.terminals.contains_key(&terminal_id).then_some(ServerFrame::TerminalExit { terminal_id, code, signal }),
                Err(RecvError::Lagged(_)) => {
                    subs = Subs::default();
                    Some(ServerFrame::Resync)
                }
                Err(RecvError::Closed) => break,
            },
        };
        if let Some(frame) = frame {
            let text = serde_json::to_string(&frame).expect("frames serialize");
            if tx.send(Message::Text(text.into())).await.is_err() {
                break;
            }
        }
    }
}

fn forward(subs: &Subs, stored: Stored) -> Option<ServerFrame> {
    let to_thread = stored
        .event
        .thread_id()
        .and_then(|t| subs.threads.get(t))
        .is_some_and(|&at| stored.seq > at);
    let to_shell = subs.shell.is_some_and(|at| stored.seq > at) && shell_event(&stored.event);
    (to_thread || to_shell).then_some(ServerFrame::Event { event: stored })
}

fn forward_terminal(
    subs: &mut Subs,
    terminal_id: String,
    start_offset: u64,
    data: &[u8],
) -> Option<ServerFrame> {
    let since = subs.terminals.get_mut(&terminal_id)?;
    let end_offset = start_offset.saturating_add(data.len() as u64);
    if end_offset <= *since {
        return None;
    }
    let (emit_offset, slice) = if start_offset < *since {
        let skip = (*since - start_offset) as usize;
        (*since, &data[skip..])
    } else {
        (start_offset, data)
    };
    *since = end_offset;
    Some(ServerFrame::TerminalOutput {
        terminal_id,
        offset: emit_offset,
        data_b64: B64_STD.encode(slice),
    })
}

/// A command's failure, as sent back.
struct Fail(ErrorCode, String);

impl From<EngineError> for Fail {
    fn from(e: EngineError) -> Self {
        let code = match e {
            EngineError::NotFound(_) => ErrorCode::NotFound,
            EngineError::Invalid(_) => ErrorCode::BadRequest,
            EngineError::Busy(_) => ErrorCode::Busy,
            EngineError::NotRunning(_) => ErrorCode::NotRunning,
            EngineError::Provider(_) => ErrorCode::Provider,
            EngineError::Store(_) | EngineError::Io(_) => ErrorCode::Internal,
        };
        Fail(code, e.to_string())
    }
}

fn args<T: DeserializeOwned>(body: &str) -> Result<T, Fail> {
    serde_json::from_str(body).map_err(|e| Fail(ErrorCode::BadRequest, format!("bad body: {e}")))
}

fn ok<T: serde::Serialize>(v: T) -> Result<Value, Fail> {
    Ok(serde_json::to_value(v).expect("replies serialize"))
}

async fn command(server: &Server, caller: &Caller, subs: &mut Subs, text: &str) -> ServerFrame {
    let cmd: Command = match serde_json::from_str(text) {
        Ok(c) => c,
        Err(e) => {
            return ServerFrame::Error {
                id: 0,
                code: ErrorCode::BadRequest,
                message: format!("bad command: {e}"),
            };
        }
    };
    let id = cmd.id;
    match run(server, caller, subs, &cmd).await {
        Ok(ok) => ServerFrame::Reply { id, ok },
        Err(Fail(code, message)) => ServerFrame::Error { id, code, message },
    }
}

async fn run(
    server: &Server,
    caller: &Caller,
    subs: &mut Subs,
    cmd: &Command,
) -> Result<Value, Fail> {
    let unauthorized = |e: Refusal| Fail(ErrorCode::Unauthorized, e.to_string());
    let proof = Proof {
        key: caller.key.clone(),
        ts: cmd.ts,
        nonce: hex::decode(&cmd.nonce)
            .ok()
            .and_then(|n| n.try_into().ok())
            .ok_or(Fail(ErrorCode::BadRequest, "bad nonce".into()))?,
        sig: B64
            .decode(&cmd.sig)
            .map_err(|_| Fail(ErrorCode::BadRequest, "bad signature encoding".into()))?,
    };
    let body = cmd.body.as_bytes();
    let now = unix_now();
    match &caller.token {
        Some(token) => {
            // The thread a command is about, for thread-narrowed tokens. Terminal commands that
            // reference a `terminal_id` inherit that terminal's owning thread.
            let thread = serde_json::from_str::<Value>(&cmd.body).ok().and_then(|v| {
                v["thread_id"].as_str().map(str::to_owned).or_else(|| {
                    v["terminal_id"]
                        .as_str()
                        .and_then(|tid| server.engine.terminal_thread(tid))
                })
            });
            let op = Operation {
                name: cmd.op.clone(),
                thread,
            };
            server
                .authorize(
                    token,
                    &proof,
                    COMMAND_METHOD,
                    &cmd.op,
                    body,
                    &caller.peer,
                    &op,
                    now,
                )
                .map_err(unauthorized)?;
        }
        None => {
            if !ENROLL_OPERATIONS.contains(&cmd.op.as_str()) {
                return Err(Fail(
                    ErrorCode::Unauthorized,
                    "enroll this device first".into(),
                ));
            }
            server
                .verifier
                .check_proof(&proof, COMMAND_METHOD, &cmd.op, body, &[], now)
                .map_err(unauthorized)?;
        }
    }

    let e = &server.engine;
    match cmd.op.as_str() {
        "external.claim" | "external.read" | "external.send" => {
            external::handle(server, caller, cmd)
        }
        "enroll.start" => enroll_start(server, caller, args(&cmd.body)?),
        "enroll.poll" => enroll_poll(server, caller, args(&cmd.body)?),
        "shell.subscribe" => {
            let _: ops::ShellSubscribe = args(&cmd.body)?;
            let shell = e.shell()?;
            subs.shell = Some(shell.seq);
            ok(shell)
        }
        "thread.subscribe" => {
            let a: ops::ThreadSubscribe = args(&cmd.body)?;
            let detail = e
                .thread(&a.thread_id)?
                .ok_or_else(|| Fail(ErrorCode::NotFound, format!("thread {}", a.thread_id)))?;
            subs.threads.insert(a.thread_id, detail.thread.last_seq);
            ok(detail)
        }
        "thread.admissions" => {
            let a: ops::ThreadSubscribe = args(&cmd.body)?;
            ok(e.admission_rows(&a.thread_id)?)
        }
        "thread.unsubscribe" => {
            let a: ops::ThreadUnsubscribe = args(&cmd.body)?;
            subs.threads.remove(&a.thread_id);
            ok(())
        }
        "project.add" => {
            let a: ops::ProjectAdd = args(&cmd.body)?;
            ok(ops::Created {
                id: e.add_project(std::path::Path::new(&a.path), &a.name)?,
            })
        }
        "account.add" => {
            if e.is_managed() {
                return Err(Fail(
                    ErrorCode::BadRequest,
                    "logins are managed declaratively by nix3code.server.v1; edit your Nix configuration instead".into(),
                ));
            }
            let a: ops::AccountAdd = args(&cmd.body)?;
            if a.config_dir.is_some() {
                return Err(Fail(
                    ErrorCode::BadRequest,
                    "Only nix3code-owned profiles are supported".into(),
                ));
            }
            let id = e.add_account_for(&a.provider, &a.label, a.domain_id.as_deref())?;
            let _ = e.check_account(&id).await;
            ok(ops::Created { id })
        }
        "account.assign" => {
            if e.is_managed() {
                return Err(Fail(
                    ErrorCode::BadRequest,
                    "domain assignments are managed declaratively by nix3code.server.v1; edit your Nix configuration instead".into(),
                ));
            }
            let a: ops::AccountAssign = args(&cmd.body)?;
            e.assign_account(&a.account_id, a.domain_id.as_deref())?;
            ok(())
        }
        "domain.set" => {
            if e.is_managed() {
                return Err(Fail(
                    ErrorCode::BadRequest,
                    "domains are managed declaratively by nix3code.server.v1; edit your Nix configuration instead".into(),
                ));
            }
            let a: ops::DomainSet = args(&cmd.body)?;
            ok(ops::Created {
                id: e.set_domain(a.domain_id.as_deref(), &a.name, &a.roots, &a.authorities)?,
            })
        }
        "domain.check" => {
            let a: ops::DomainCheck = args(&cmd.body)?;
            ok(e.check_domain(&a.domain_id)?)
        }
        "account.check" => {
            let a: ops::AccountCheck = args(&cmd.body)?;
            ok(e.check_account(&a.account_id).await?)
        }
        "account.login.start" => {
            let a: ops::AccountLoginStart = args(&cmd.body)?;
            ok(e.login_start(&a.account_id).await?)
        }
        "account.login.finish" => {
            let a: ops::AccountLoginFinish = args(&cmd.body)?;
            ok(e.login_finish(&a.account_id, &a.code).await?)
        }
        "thread.create" => {
            let a: ops::ThreadCreate = args(&cmd.body)?;
            ok(ops::Created {
                id: e.create_thread(&a.project_id, &a.account_id, &a.title, &a.model)?,
            })
        }
        "thread.start" => {
            let a: ops::ThreadStart = args(&cmd.body)?;
            let (thread_id, turn_id) = e
                .start_thread_with_attachments(
                    std::path::Path::new(&a.path),
                    &a.add_dirs,
                    &a.account_id,
                    &a.model,
                    &a.text,
                    &a.attachments,
                    a.worktree,
                    a.permission_mode.as_deref(),
                )
                .await?;
            ok(ops::Started { thread_id, turn_id })
        }
        "thread.mode" => {
            let a: ops::ThreadModeSet = args(&cmd.body)?;
            e.set_thread_mode(&a.thread_id, &a.permission_mode).await?;
            ok(())
        }
        "turn.diff" => {
            let a: ops::TurnDiffGet = args(&cmd.body)?;
            ok(e.turn_diff(&a.thread_id, &a.turn_id).await?)
        }
        "turn.rollback" => {
            let a: ops::TurnRollback = args(&cmd.body)?;
            e.rollback_turn(&a.thread_id, &a.turn_id, a.to_before)
                .await?;
            ok(())
        }
        "thread.rename" => {
            let a: ops::ThreadRename = args(&cmd.body)?;
            e.rename_thread(&a.thread_id, &a.title)?;
            ok(())
        }
        "thread.pin" => {
            let a: ops::ThreadPin = args(&cmd.body)?;
            e.pin_thread(&a.thread_id, a.pinned)?;
            ok(())
        }
        "thread.archive" => {
            let a: ops::ThreadArchive = args(&cmd.body)?;
            e.archive_thread(&a.thread_id, a.archived).await?;
            ok(())
        }
        "thread.delete" => {
            let a: ops::ThreadDelete = args(&cmd.body)?;
            e.delete_thread(&a.thread_id).await?;
            subs.threads.remove(&a.thread_id);
            ok(())
        }
        "catalog" => {
            let _: ops::Catalog = args(&cmd.body)?;
            ok(e.catalog())
        }
        "fs.list" => {
            let a: ops::FsList = args(&cmd.body)?;
            ok(e.list_dir(a.path.as_deref().map(std::path::Path::new))?)
        }
        "fs.search" => {
            let a: ops::FsSearch = args(&cmd.body)?;
            ok(
                e.search_files(std::path::Path::new(&a.path), &a.query, a.limit)
                    .await?,
            )
        }
        "fs.read" => {
            let a: ops::FsRead = args(&cmd.body)?;
            ok(e.read_file(std::path::Path::new(&a.path), a.start_line, a.end_line)?)
        }
        "thread.send" => {
            let a: ops::ThreadSend = args(&cmd.body)?;
            ok(ops::Created {
                id: e
                    .send_with_attachments(&a.thread_id, &a.text, &a.attachments)
                    .await?,
            })
        }
        "thread.steer" => {
            let a: ops::ThreadSteer = args(&cmd.body)?;
            ok(ops::Created {
                id: e
                    .steer_with_attachments(&a.thread_id, &a.text, &a.attachments)
                    .await?,
            })
        }
        "thread.override_guardian" => {
            let a: ops::ThreadOverrideGuardian = args(&cmd.body)?;
            e.override_guardian_denial(&a.thread_id, &a.item_id).await?;
            ok(())
        }
        "thread.queue.edit" => {
            let a: ops::ThreadQueueEdit = args(&cmd.body)?;
            e.edit_queued(&a.thread_id, &a.message_id, &a.text)?;
            ok(())
        }
        "thread.queue.move" => {
            let a: ops::ThreadQueueMove = args(&cmd.body)?;
            e.move_queued(&a.thread_id, &a.message_id, a.index)?;
            ok(())
        }
        "thread.unqueue" => {
            let a: ops::ThreadUnqueue = args(&cmd.body)?;
            e.unqueue(&a.thread_id, &a.message_id)?;
            ok(())
        }
        "thread.interrupt" => {
            let a: ops::ThreadInterrupt = args(&cmd.body)?;
            e.interrupt(&a.thread_id).await?;
            ok(())
        }
        "request.respond" => {
            let a: ops::RequestRespond = args(&cmd.body)?;
            e.respond_with(
                &a.thread_id,
                &a.request_id,
                a.allow,
                a.updated_input,
                a.message,
                a.interrupt.unwrap_or(false),
            )
            .await?;
            ok(())
        }
        "terminal.open" => {
            let a: ops::TerminalOpen = args(&cmd.body)?;
            let opened = e
                .open_terminal(
                    a.thread_id.as_deref(),
                    a.path.as_deref().map(std::path::Path::new),
                    a.cols,
                    a.rows,
                )
                .await?;
            subs.terminals
                .insert(opened.info.terminal_id.clone(), opened.offset);
            ok(opened)
        }
        "terminal.list" => {
            let a: ops::TerminalList = args(&cmd.body)?;
            ok(e.list_terminals(a.thread_id.as_deref()))
        }
        "terminal.subscribe" => {
            let a: ops::TerminalSubscribe = args(&cmd.body)?;
            let snap = e.terminal_snapshot(&a.terminal_id)?;
            subs.terminals.insert(a.terminal_id, snap.offset);
            ok(snap)
        }
        "terminal.unsubscribe" => {
            let a: ops::TerminalUnsubscribe = args(&cmd.body)?;
            subs.terminals.remove(&a.terminal_id);
            ok(())
        }
        "terminal.input" => {
            let a: ops::TerminalInput = args(&cmd.body)?;
            e.terminal_input(&a.terminal_id, &a.data_b64).await?;
            ok(())
        }
        "terminal.resize" => {
            let a: ops::TerminalResize = args(&cmd.body)?;
            e.terminal_resize(&a.terminal_id, a.cols, a.rows).await?;
            ok(())
        }
        "terminal.close" => {
            let a: ops::TerminalClose = args(&cmd.body)?;
            e.close_terminal(&a.terminal_id).await?;
            subs.terminals.remove(&a.terminal_id);
            ok(())
        }
        "evidence.overview" => {
            let _: ops::EvidenceOverviewGet = args(&cmd.body)?;
            ok(e.evidence_overview()?)
        }
        "evidence.change" => {
            let a: ops::EvidenceChangeGet = args(&cmd.body)?;
            ok(e.evidence_change(&a.folder, a.target.as_deref()).await?)
        }
        "evidence.detail" => {
            let a: ops::EvidenceDetailGet = args(&cmd.body)?;
            ok(e.evidence_detail(&a.folder, &a.target).await?)
        }
        other => Err(Fail(ErrorCode::BadRequest, format!("unknown op {other}"))),
    }
}

const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";

fn new_code() -> String {
    let bytes = uuid::Uuid::new_v4().into_bytes();
    bytes[..6]
        .iter()
        .map(|b| CODE_ALPHABET[*b as usize % CODE_ALPHABET.len()] as char)
        .collect()
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn store_fail(e: nc_store::Error) -> Fail {
    Fail(ErrorCode::Internal, e.to_string())
}

fn enroll_start(server: &Server, caller: &Caller, a: ops::EnrollStart) -> Result<Value, Fail> {
    let user = caller.peer.user.clone().ok_or(Fail(
        ErrorCode::Unauthorized,
        "tagged nodes can't enroll".into(),
    ))?;
    let enrollment = nc_store::Enrollment {
        id: uuid::Uuid::new_v4().to_string(),
        code: new_code(),
        device_key: caller.key.clone(),
        user,
        label: a.label,
        created_at: now_ms(),
        approved_at: None,
        token: None,
    };
    server
        .engine
        .with_store(|s| s.create_enrollment(&enrollment))
        .map_err(store_fail)?;
    tracing::info!(code = %enrollment.code, label = %enrollment.label, "enrollment waiting: run `nix3code devices approve {}`", enrollment.code);
    ok(ops::EnrollStarted {
        enrollment_id: enrollment.id,
        code: enrollment.code,
    })
}

fn enroll_poll(server: &Server, caller: &Caller, a: ops::EnrollPoll) -> Result<Value, Fail> {
    let found = server
        .engine
        .with_store(|s| s.enrollment(&a.enrollment_id))
        .map_err(store_fail)?;
    // Only the device that started it may see it.
    let e = found
        .filter(|e| e.device_key == caller.key)
        .ok_or(Fail(ErrorCode::NotFound, "no such enrollment".into()))?;
    if let Some(token) = e.token {
        return ok(ops::EnrollStatus::Approved { token });
    }
    if e.approved_at.is_none() {
        let expired = now_ms() - e.created_at > nc_store::ENROLLMENT_TTL_MS;
        return ok(if expired {
            ops::EnrollStatus::Expired
        } else {
            ops::EnrollStatus::Pending
        });
    }
    let token = server
        .authority
        .issue(&e.user, &e.device_key, nc_trust::ALL_RIGHTS)
        .map_err(|r| Fail(ErrorCode::Internal, r.to_string()))?;
    let ids = nc_trust::revocation_ids(&token, server.authority.public())
        .map_err(|r| Fail(ErrorCode::Internal, r.to_string()))?;
    server
        .engine
        .with_store(|s| s.complete_enrollment(&e.id, &token, &ids[0], now_ms()))
        .map_err(store_fail)?;
    tracing::info!(label = %e.label, user = %e.user, "device enrolled");
    ok(ops::EnrollStatus::Approved { token })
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
