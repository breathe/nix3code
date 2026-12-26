//! The HTTP/WebSocket listener and shared server state. Every connection is checked at the
//! upgrade and every command after it by the one policy in `nc-trust`; a connection without a
//! token may only enroll.

mod external;
mod mcp_runs;
mod ws;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::Router;
use axum::routing::{get, post};
use nc_protocol::wire::{Command, ErrorCode, WS_PATH};
use nc_trust::{
    Authority, FileKey, Operation, Peer, Proof, Refusal, Signer, Verifier, revocation_ids,
};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::engine::{Engine, Error as EngineError};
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

    /// Authorize a local MCP agent-run request and return the grant's pinned authorization domain.
    /// In addition to full Biscuit + P-256 verification and persistent store revocations, requires
    /// the token's root revocation id to be in THIS server process's live `active_runs` map AND
    /// verifies the thread is still active in the exact authorization domain pinned when the grant
    /// was minted.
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
    ) -> Result<Option<String>, Refusal> {
        let pinned_domain = Mutex::new(None::<Option<String>>);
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
            *pinned_domain.lock().unwrap() = Some(run.domain_id);
            self.engine
                .with_store(|s| s.is_revoked(ids))
                .unwrap_or(true)
        };
        self.verifier
            .authorize_all(token, proof, method, path, body, peer, ops, &revoked, now)?;
        pinned_domain.into_inner().unwrap().ok_or(Refusal::Revoked)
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

pub fn router(server: Arc<Server>) -> Router {
    Router::new()
        .route(WS_PATH, get(ws::upgrade))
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

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn store_fail(e: nc_store::Error) -> Fail {
    Fail(ErrorCode::Internal, e.to_string())
}
