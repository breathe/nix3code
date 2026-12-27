//! nix3code's one trust model. Every request is allowed by a chain of proofs, and each link can
//! only narrow what the one before allowed:
//!
//! 1. **identity**: `user(..)` in the token's authority block, issued by the server after the
//!    device's Tailscale login matched the server's owner at enrollment;
//! 2. **peer**: `peer_*` facts the verifier gets from Tailscale for the connection, never from
//!    the token;
//! 3. **possession**: every request is signed by the P-256 device key the token names;
//! 4. **capability**: `right(..)` in the authority block, narrowed by appended `check`s.
//!
//! One Datalog policy ([`POLICY`]) decides every request. See `spikes/trust-chain/README.md`.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use biscuit_auth::builder::{Algorithm, Term};
use biscuit_auth::{
    AuthorizerBuilder, AuthorizerLimits, Biscuit, BlockBuilder, KeyPair, PrivateKey, PublicKey,
};
use p256::ecdsa::signature::{Signer as _, Verifier as _};
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};

/// How far a request's timestamp may be from the server's clock.
pub const MAX_SKEW: Duration = Duration::from_secs(30);

/// How long the policy may run for one request. biscuit's default is 1 ms of wall time, which
/// a loaded machine can exceed, refusing a request that is allowed. The facts and iterations
/// limits, which do not depend on load, are what bound the work; this is only a backstop.
const POLICY_TIME: Duration = Duration::from_secs(1);

/// The operations a device may be granted, one per client command. A command's name is its
/// operation, so the route table is the identity map; [`Operation::thread`] carries the thread
/// a command is about, for thread-narrowed tokens.
pub const OPERATIONS: &[&str] = &[
    "connect",
    "shell.subscribe",
    "external.read",
    "external.send",
    "thread.subscribe",
    "thread.admissions",
    "thread.unsubscribe",
    "project.add",
    "account.add",
    "account.check",
    "account.login.start",
    "account.login.finish",
    "account.assign",
    "domain.set",
    "domain.check",
    "thread.create",
    "thread.start",
    "thread.mode",
    "thread.rename",
    "thread.pin",
    "thread.archive",
    "thread.delete",
    "catalog",
    "fs.list",
    "fs.search",
    "fs.read",
    "thread.send",
    "thread.steer",
    "thread.queue.edit",
    "thread.queue.move",
    "thread.unqueue",
    "thread.review.cancel",
    "thread.interrupt",
    "thread.override_guardian",
    "usage.summary",
    "schedule.list",
    "schedule.cancel",
    "turn.diff",
    "turn.rollback",
    "request.respond",
    "terminal.open",
    "terminal.list",
    "terminal.subscribe",
    "terminal.unsubscribe",
    "terminal.input",
    "terminal.resize",
    "terminal.close",
    "evidence.overview",
    "evidence.change",
    "evidence.detail",
    "mcp.initialize",
    "mcp.shell.refresh",
    "mcp.thread.list",
    "mcp.thread.read",
    "mcp.thread.search",
    "mcp.thread.send",
    "mcp.review.cancel",
    "mcp.thread.title",
    "mcp.usage",
    "mcp.delegate",
    "mcp.task.status",
    "mcp.task.cancel",
    "mcp.schedule.create",
    "mcp.schedule.list",
    "mcp.schedule.cancel",
    "mcp.secret.request",
    "mcp.provable.prove",
    "mcp.provable.admit",
    "mcp.provable.admission.status",
    "mcp.provable.admission.cancel",
    "grant.list",
    "grant.revoke",
];

/// The operations granted to an attenuated per-run agent token for local MCP calls.
/// Never includes destructive, admin, account, domain, or raw terminal operations.
pub const AGENT_OPERATIONS: &[&str] = &[
    "mcp.initialize",
    "mcp.shell.refresh",
    "mcp.thread.list",
    "mcp.thread.read",
    "mcp.thread.search",
    "mcp.thread.send",
    "mcp.review.cancel",
    "mcp.thread.title",
    "mcp.usage",
    "mcp.delegate",
    "mcp.task.status",
    "mcp.task.cancel",
    "mcp.schedule.create",
    "mcp.schedule.list",
    "mcp.schedule.cancel",
    "mcp.secret.request",
    "mcp.provable.prove",
    "mcp.provable.admit",
    "mcp.provable.admission.status",
    "mcp.provable.admission.cancel",
];

/// The rights of an owner's enrolled device: everything, so a server that gains an operation
/// doesn't strand the devices already enrolled.
pub const ALL_RIGHTS: &[&str] = &["*"];

/// What a device without a token may do: enroll, nothing else.
pub const ENROLL_OPERATIONS: &[&str] = &["enroll.start", "enroll.poll", "external.claim"];

/// The one authorizer policy.
pub const POLICY: &str = r#"
// The Tailscale peer must be logged in as the token's user. Tagged nodes get their own
// service tokens (not in phase 1), so there is no rule that lets a tag stand in for a user.
peer_ok($u) <- user($u), peer_user($u);
allow if user($u), peer_ok($u), device($k), request_key($k), operation($op), right($op);
// An enrolled owner device holds `right("*")`: every operation the server has, including ones
// added after the token was issued. Appended checks still narrow it.
allow if user($u), peer_ok($u), device($k), request_key($k), right("*");
deny if true;
"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    Token(String),
    Revoked,
    BadSignature,
    /// Outside the clock window, or signed before this server started (replay protection
    /// doesn't survive a restart, so older signatures are refused).
    Stale,
    Replay,
    UnknownOperation(String),
    Denied(String),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::Token(e) => write!(f, "bad token: {e}"),
            Refusal::Revoked => f.write_str("token revoked"),
            Refusal::BadSignature => f.write_str("bad request signature"),
            Refusal::Stale => f.write_str("stale request"),
            Refusal::Replay => f.write_str("replayed request"),
            Refusal::UnknownOperation(op) => write!(f, "unknown operation {op}"),
            Refusal::Denied(e) => write!(f, "denied: {e}"),
        }
    }
}

impl std::error::Error for Refusal {}

fn token_err(e: impl std::fmt::Display) -> Refusal {
    Refusal::Token(e.to_string())
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

// ---------- the server's root key and the tokens it issues ----------

/// The server's Ed25519 root key. Kept as a file in nix3code's home (mode 0600).
pub struct Authority {
    root: KeyPair,
}

impl Authority {
    pub fn generate() -> Authority {
        Authority {
            root: KeyPair::new_with_algorithm(Algorithm::Ed25519),
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Authority, Refusal> {
        let key = PrivateKey::from_bytes(bytes, Algorithm::Ed25519).map_err(token_err)?;
        Ok(Authority {
            root: KeyPair::from(&key),
        })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        self.root.private().to_bytes().to_vec()
    }

    pub fn public(&self) -> PublicKey {
        self.root.public()
    }

    /// The token for an enrolled device: its user, its key, and its rights (`ALL_RIGHTS` for the
    /// owner's own devices). The binding to the
    /// key is a check in the token itself, so no verifier policy can drop it.
    pub fn issue(&self, user: &str, device_key: &[u8], rights: &[&str]) -> Result<String, Refusal> {
        let rights: String = rights
            .iter()
            .map(|r| format!("right(\"{r}\");\n"))
            .collect();
        let source = format!(
            "user({{user}});\ndevice({{device}});\n{rights}check if device($k), request_key($k);\n"
        );
        let params = HashMap::from([
            ("user".to_owned(), Term::from(user)),
            ("device".to_owned(), Term::from(device_key)),
        ]);
        let token = Biscuit::builder()
            .code_with_params(source, params, HashMap::new())
            .and_then(|b| b.build(&self.root))
            .map_err(token_err)?;
        encode(&token)
    }

    /// Mint a short-lived, thread-scoped Biscuit token for one agent run's ephemeral key,
    /// granting only [`AGENT_OPERATIONS`] and expiring at `expires_at`.
    pub fn issue_agent_run(
        &self,
        user: &str,
        run_key: &[u8],
        thread_id: &str,
        expires_at: SystemTime,
    ) -> Result<String, Refusal> {
        let base = self.issue(user, run_key, AGENT_OPERATIONS)?;
        attenuate(
            &base,
            self.public(),
            &[
                Restriction::Thread(thread_id.to_owned()),
                Restriction::ExpiresAt(expires_at),
            ],
        )
    }
}

fn encode(token: &Biscuit) -> Result<String, Refusal> {
    Ok(B64.encode(token.to_vec().map_err(token_err)?))
}

/// Ways to narrow a token, offline, by whoever holds it. Each call appends one block.
#[derive(Debug, Clone)]
pub enum Restriction {
    ExpiresAt(SystemTime),
    Operations(Vec<String>),
    Thread(String),
    /// Raw Datalog, for tests that try to widen a token.
    Raw(String),
}

pub fn attenuate(
    token: &str,
    root: PublicKey,
    restrictions: &[Restriction],
) -> Result<String, Refusal> {
    let token = parse(token, root)?;
    let mut block = BlockBuilder::new();
    for r in restrictions {
        let (source, params): (String, Vec<(&str, Term)>) = match r {
            Restriction::ExpiresAt(t) => (
                "check if time($t), $t <= {exp};".into(),
                vec![("exp", Term::from(*t))],
            ),
            Restriction::Operations(ops) => (
                "check if operation($op), {ops}.contains($op);".into(),
                vec![(
                    "ops",
                    Term::Set(ops.iter().map(|o| Term::from(o.as_str())).collect()),
                )],
            ),
            Restriction::Thread(id) => (
                "check if thread({id}) or operation(\"connect\");".into(),
                vec![("id", Term::from(id.as_str()))],
            ),
            Restriction::Raw(src) => (src.clone(), vec![]),
        };
        let params = params.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
        block = block
            .code_with_params(source, params, HashMap::new())
            .map_err(token_err)?;
    }
    encode(&token.append(block).map_err(token_err)?)
}

fn parse(token: &str, root: PublicKey) -> Result<Biscuit, Refusal> {
    let bytes = B64.decode(token).map_err(token_err)?;
    Biscuit::from(bytes, root).map_err(token_err)
}

/// Every block's revocation id: revoking the first kills the device and all its derived tokens.
pub fn revocation_ids(token: &str, root: PublicKey) -> Result<Vec<Vec<u8>>, Refusal> {
    Ok(parse(token, root)?.revocation_identifiers())
}

// ---------- signing requests ----------

/// Holds a device's private key: a file key here, the Secure Enclave in the Apple app.
pub trait Signer {
    /// SEC1 compressed P-256 point (33 bytes).
    fn public_key(&self) -> Vec<u8>;
    /// ECDSA-P256-SHA256, DER-encoded.
    fn sign(&self, message: &[u8]) -> Vec<u8>;
}

/// A P-256 key kept in a file: possession, but not non-exportability.
pub struct FileKey(SigningKey);

impl FileKey {
    pub fn generate() -> FileKey {
        FileKey(SigningKey::random(
            &mut p256::elliptic_curve::rand_core::OsRng,
        ))
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<FileKey> {
        SigningKey::from_slice(bytes).ok().map(FileKey)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        self.0.to_bytes().to_vec()
    }
}

impl Signer for FileKey {
    fn public_key(&self) -> Vec<u8> {
        self.0
            .verifying_key()
            .to_encoded_point(true)
            .as_bytes()
            .to_vec()
    }

    fn sign(&self, message: &[u8]) -> Vec<u8> {
        let sig: Signature = self.0.sign(message);
        sig.to_der().as_bytes().to_vec()
    }
}

/// A request's proof of possession, sent next to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proof {
    pub key: Vec<u8>,
    pub ts: u64,
    pub nonce: [u8; 16],
    pub sig: Vec<u8>,
}

/// The bytes a device signs. `binding` is the token's last revocation id (empty without a
/// token), so a signature made under a narrow token can't be sent with a wider one.
pub fn signing_input(
    method: &str,
    path: &str,
    body: &[u8],
    ts: u64,
    nonce: &[u8; 16],
    binding: &[u8],
) -> Vec<u8> {
    let body_hash: [u8; 32] = Sha256::digest(body).into();
    format!(
        "nix3code-request-v1\n{method}\n{path}\n{}\n{ts}\n{}\n{}",
        hex::encode(body_hash),
        hex::encode(nonce),
        hex::encode(binding)
    )
    .into_bytes()
}

/// The binding for `token`: its last block's revocation id. Computed without the root key, as
/// a client has to. (The server re-derives it from the verified token.)
pub fn binding(token: Option<&str>) -> Result<Vec<u8>, Refusal> {
    let Some(token) = token else {
        return Ok(vec![]);
    };
    let bytes = B64.decode(token).map_err(token_err)?;
    let unverified = biscuit_auth::UnverifiedBiscuit::from(bytes).map_err(token_err)?;
    unverified
        .revocation_identifiers()
        .pop()
        .ok_or_else(|| Refusal::Token("no blocks".into()))
}

pub fn prove(
    signer: &dyn Signer,
    token: Option<&str>,
    method: &str,
    path: &str,
    body: &[u8],
    ts: u64,
) -> Result<Proof, Refusal> {
    let mut nonce = [0u8; 16];
    getrandom(&mut nonce);
    let input = signing_input(method, path, body, ts, &nonce, &binding(token)?);
    Ok(Proof {
        key: signer.public_key(),
        ts,
        nonce,
        sig: signer.sign(&input),
    })
}

fn getrandom(buf: &mut [u8]) {
    use p256::elliptic_curve::rand_core::RngCore;
    p256::elliptic_curve::rand_core::OsRng.fill_bytes(buf);
}

// ---------- verifying ----------

/// What Tailscale says about the connection's peer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Peer {
    /// The node's MagicDNS name.
    pub node: String,
    /// The login of a user-owned node; `None` for a tagged node.
    pub user: Option<String>,
    pub tags: Vec<String>,
}

/// What a command is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Operation {
    pub name: String,
    pub thread: Option<String>,
}

/// What a verified, authorized request may act as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    pub user: String,
    pub device_key: Vec<u8>,
}

/// A nonce seen at a time, for a device key.
type Seen = (u64, Vec<u8>, [u8; 16]);

pub struct Verifier {
    root: PublicKey,
    /// Signatures made before this are refused: the nonce memory starts empty at startup.
    not_before: u64,
    seen: Mutex<VecDeque<Seen>>,
}

impl Verifier {
    pub fn new(root: PublicKey, not_before: u64) -> Verifier {
        Verifier {
            root,
            not_before,
            seen: Mutex::default(),
        }
    }

    pub fn root(&self) -> PublicKey {
        self.root
    }

    /// Possession only: the proof is fresh, unseen, and signed by `proof.key` over this request
    /// under `binding`. Used alone for enrollment, where there is no token yet.
    pub fn check_proof(
        &self,
        proof: &Proof,
        method: &str,
        path: &str,
        body: &[u8],
        binding: &[u8],
        now: u64,
    ) -> Result<(), Refusal> {
        let key = VerifyingKey::from_sec1_bytes(&proof.key).map_err(|_| Refusal::BadSignature)?;
        let sig = Signature::from_der(&proof.sig).map_err(|_| Refusal::BadSignature)?;
        // The Secure Enclave makes high-S signatures; `p256` accepts them, and so must we.
        key.verify(
            &signing_input(method, path, body, proof.ts, &proof.nonce, binding),
            &sig,
        )
        .map_err(|_| Refusal::BadSignature)?;
        if now.abs_diff(proof.ts) > MAX_SKEW.as_secs() || proof.ts < self.not_before {
            return Err(Refusal::Stale);
        }
        let mut seen = self.seen.lock().unwrap();
        let horizon = now.saturating_sub(MAX_SKEW.as_secs() * 2);
        while seen.front().is_some_and(|(t, _, _)| *t < horizon) {
            seen.pop_front();
        }
        if seen
            .iter()
            .any(|(_, k, n)| *k == proof.key && *n == proof.nonce)
        {
            return Err(Refusal::Replay);
        }
        seen.push_back((now, proof.key.clone(), proof.nonce));
        Ok(())
    }

    /// The whole chain: token, revocation, proof, then the policy.
    #[allow(clippy::too_many_arguments)]
    pub fn authorize(
        &self,
        token: &str,
        proof: &Proof,
        method: &str,
        path: &str,
        body: &[u8],
        peer: &Peer,
        op: &Operation,
        revoked: &dyn Fn(&[Vec<u8>]) -> bool,
        now: u64,
    ) -> Result<Grant, Refusal> {
        self.authorize_all(
            token,
            proof,
            method,
            path,
            body,
            peer,
            std::slice::from_ref(op),
            revoked,
            now,
        )
    }

    /// Check the possession proof once, then evaluate each required right
    /// separately. Combining operation facts would allow existential checks
    /// to be satisfied by just one of the rights.
    #[allow(clippy::too_many_arguments)]
    pub fn authorize_all(
        &self,
        token: &str,
        proof: &Proof,
        method: &str,
        path: &str,
        body: &[u8],
        peer: &Peer,
        ops: &[Operation],
        revoked: &dyn Fn(&[Vec<u8>]) -> bool,
        now: u64,
    ) -> Result<Grant, Refusal> {
        let token = parse(token, self.root)?;
        let ids = token.revocation_identifiers();
        if revoked(&ids) {
            return Err(Refusal::Revoked);
        }
        let binding = ids.last().cloned().unwrap_or_default();
        self.check_proof(proof, method, path, body, &binding, now)?;
        let (first, rest) = ops
            .split_first()
            .ok_or_else(|| Refusal::Denied("missing operation".into()))?;
        let grant = Self::evaluate(&token, proof, peer, first, now)?;
        for op in rest {
            Self::evaluate(&token, proof, peer, op, now)?;
        }
        Ok(grant)
    }

    fn evaluate(
        token: &Biscuit,
        proof: &Proof,
        peer: &Peer,
        op: &Operation,
        now: u64,
    ) -> Result<Grant, Refusal> {
        if !OPERATIONS.contains(&op.name.as_str()) {
            return Err(Refusal::UnknownOperation(op.name.clone()));
        }

        let mut facts = String::from(
            "time({now});\nrequest_key({key});\noperation({op});\npeer_node({node});\n",
        );
        let now_time = UNIX_EPOCH + Duration::from_secs(now);
        let mut params: HashMap<String, Term> = HashMap::from([
            ("now".into(), Term::from(now_time)),
            ("key".into(), Term::from(proof.key.as_slice())),
            ("op".into(), Term::from(op.name.as_str())),
            ("node".into(), Term::from(peer.node.as_str())),
        ]);
        if let Some(user) = &peer.user {
            facts.push_str("peer_user({peer_user});\n");
            params.insert("peer_user".into(), Term::from(user.as_str()));
        }
        for (i, tag) in peer.tags.iter().enumerate() {
            facts.push_str(&format!("peer_tag({{tag{i}}});\n"));
            params.insert(format!("tag{i}"), Term::from(tag.as_str()));
        }
        if let Some(thread) = &op.thread {
            facts.push_str("thread({thread});\n");
            params.insert("thread".into(), Term::from(thread.as_str()));
        }
        let mut authorizer = AuthorizerBuilder::new()
            .set_limits(AuthorizerLimits {
                max_time: POLICY_TIME,
                ..AuthorizerLimits::default()
            })
            .code_with_params(facts, params, HashMap::new())
            .and_then(|b| b.code(POLICY))
            .and_then(|b| b.build(token))
            .map_err(token_err)?;
        authorizer
            .authorize()
            .map_err(|e| Refusal::Denied(e.to_string()))?;
        let users: Vec<(String,)> = authorizer
            .query("data($u) <- user($u)")
            .map_err(token_err)?;
        let user = users
            .into_iter()
            .next()
            .map(|(u,)| u)
            .ok_or_else(|| Refusal::Token("no user".into()))?;
        Ok(Grant {
            user,
            device_key: proof.key.clone(),
        })
    }
}
