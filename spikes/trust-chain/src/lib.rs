//! Spike: a device-bound, attenuable Biscuit chain as nix-code's one trust model.
//!
//! Links, each of which can only narrow what the previous one allowed:
//! 1. federated identity: `user(..)` asserted by the server in the authority block;
//! 2. Tailscale peer: `peer_*` facts supplied by the verifier from the tailnet, never the token;
//! 3. possession: every request is signed by the P-256 device key named in the token;
//! 4. capabilities: `right(..)` in the authority block, narrowed by appended `check`s.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use biscuit_auth::builder::{Algorithm, Term};
use biscuit_auth::{AuthorizerBuilder, Biscuit, BlockBuilder, KeyPair, PublicKey};
use p256::ecdsa::signature::{Signer, Verifier};
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};

pub use biscuit_auth;
pub use p256;

/// How far a request timestamp may drift from the server clock.
pub const MAX_SKEW: Duration = Duration::from_secs(30);

/// Rights a freshly enrolled device gets. Narrower tokens are derived from this.
pub const DEVICE_RIGHTS: &[&str] = &["thread.read", "turn.start", "tool.call"];

/// The one authorizer policy. Every request goes through it.
pub const POLICY: &str = r#"
// A device-user peer must be logged in to Tailscale as the token's user;
// an untagged foreign peer, or a peer of someone else, is refused.
peer_ok($u) <- user($u), peer_user($u);
// Tagged nodes (servers, CI) have no Tailscale user; trust only our tag.
peer_ok($u) <- user($u), peer_tag("tag:nix-code");

allow if user($u), peer_ok($u), device($k), request_key($k), operation($op), right($op);
deny if true;
"#;

#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    Token(String),
    Revoked,
    BadSignature,
    BodyMismatch,
    Stale,
    Replay,
    UnknownRoute,
    Denied(String),
}

/// Ways to narrow a token. Each becomes one appended block.
#[derive(Clone, Debug)]
pub enum Restriction {
    ExpiresAt(SystemTime),
    Operations(Vec<String>),
    Thread(String),
    Tool(String),
    PeerTag(String),
    /// Raw Datalog, used by tests to try to widen a token.
    Raw(String),
}

pub fn root_key() -> KeyPair {
    KeyPair::new_with_algorithm(Algorithm::Ed25519)
}

pub fn device_key() -> SigningKey {
    SigningKey::random(&mut p256::elliptic_curve::rand_core::OsRng)
}

/// SEC1 compressed point: 33 bytes, also what CryptoKit's `compressedRepresentation` returns.
pub fn device_pubkey_bytes(key: &VerifyingKey) -> Vec<u8> {
    key.to_encoded_point(true).as_bytes().to_vec()
}

/// Issued by the server after federated login and Tailscale enrolment.
pub fn issue(root: &KeyPair, user: &str, device_pubkey: &[u8]) -> Result<Biscuit, Refusal> {
    let rights = DEVICE_RIGHTS
        .iter()
        .map(|r| format!("right(\"{r}\");"))
        .collect::<String>();
    let source = format!(
        r#"
        user({{user}});
        device({{device}});
        {rights}
        // The binding lives in the token, so even a lax verifier policy enforces it.
        check if device($k), request_key($k);
        "#
    );
    let params = HashMap::from([
        ("user".to_string(), Term::from(user)),
        ("device".to_string(), Term::from(device_pubkey)),
    ]);
    Biscuit::builder()
        .code_with_params(source, params, HashMap::new())
        .and_then(|b| b.build(root))
        .map_err(|e| Refusal::Token(e.to_string()))
}

/// Derived offline by whoever holds the token. Blocks can only add checks that must all pass.
pub fn attenuate(token: &Biscuit, restrictions: &[Restriction]) -> Result<Biscuit, Refusal> {
    let mut block = BlockBuilder::new();
    for r in restrictions {
        let (source, params) = match r {
            Restriction::ExpiresAt(t) => (
                "check if time($t), $t <= {exp};".to_string(),
                vec![("exp", Term::from(*t))],
            ),
            Restriction::Operations(ops) => {
                let set = ops.iter().map(|o| Term::from(o.as_str())).collect();
                (
                    "check if operation($op), {ops}.contains($op);".to_string(),
                    vec![("ops", Term::Set(set))],
                )
            }
            Restriction::Thread(id) => (
                "check if thread({id});".to_string(),
                vec![("id", Term::from(id.as_str()))],
            ),
            Restriction::Tool(name) => (
                "check if tool({name});".to_string(),
                vec![("name", Term::from(name.as_str()))],
            ),
            Restriction::PeerTag(tag) => (
                "check if peer_tag({tag});".to_string(),
                vec![("tag", Term::from(tag.as_str()))],
            ),
            Restriction::Raw(src) => (src.clone(), vec![]),
        };
        let params = params
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        block = block
            .code_with_params(source, params, HashMap::new())
            .map_err(|e| Refusal::Token(e.to_string()))?;
    }
    token
        .append(block)
        .map_err(|e| Refusal::Token(e.to_string()))
}

#[derive(Clone, Debug)]
pub struct SignedRequest {
    pub method: String,
    pub path: String,
    pub body_hash: [u8; 32],
    pub timestamp: u64,
    pub nonce: [u8; 16],
    /// Lets the server check the signature before running Datalog; the token's
    /// `check if device($k), request_key($k)` ties it back to the token.
    pub device_pubkey: Vec<u8>,
    /// DER ECDSA-SHA256, the format CryptoKit's `derRepresentation` produces.
    pub signature: Vec<u8>,
}

/// Bytes the device signs. Binding the token's last block signature means a request
/// signed under a narrow token cannot be replayed with a wider sibling token.
pub fn signing_input(
    method: &str,
    path: &str,
    body_hash: &[u8; 32],
    timestamp: u64,
    nonce: &[u8; 16],
    token_binding: &[u8],
) -> Vec<u8> {
    format!(
        "nix-code-request-v1\n{method}\n{path}\n{}\n{timestamp}\n{}\n{}",
        hex::encode(body_hash),
        hex::encode(nonce),
        hex::encode(token_binding)
    )
    .into_bytes()
}

/// The last block's revocation id is that block's signature: unique per derived token.
pub fn token_binding(token: &Biscuit) -> Vec<u8> {
    token
        .revocation_identifiers()
        .pop()
        .expect("a token has at least an authority block")
}

pub fn body_hash(body: &[u8]) -> [u8; 32] {
    Sha256::digest(body).into()
}

pub fn sign_request(
    device_key: &SigningKey,
    token: &Biscuit,
    method: &str,
    path: &str,
    body_hash: [u8; 32],
    timestamp: u64,
    nonce: [u8; 16],
) -> SignedRequest {
    let input = signing_input(method, path, &body_hash, timestamp, &nonce, &token_binding(token));
    let signature: Signature = device_key.sign(&input);
    SignedRequest {
        method: method.into(),
        path: path.into(),
        body_hash,
        timestamp,
        nonce,
        device_pubkey: device_pubkey_bytes(device_key.verifying_key()),
        signature: signature.to_der().as_bytes().to_vec(),
    }
}

/// What the server learns from Tailscale (WhoIs on the connection's peer address).
#[derive(Clone, Debug, Default)]
pub struct PeerFacts {
    pub node: String,
    /// Absent for tagged nodes, which have no user identity in Tailscale.
    pub user: Option<String>,
    pub tags: Vec<String>,
}

/// Nonces seen inside the freshness window, keyed by device key.
#[derive(Default)]
pub struct ReplayStore {
    seen: HashMap<(Vec<u8>, [u8; 16]), u64>,
    pub revoked: HashSet<Vec<u8>>,
}

impl ReplayStore {
    fn insert(&mut self, key: &[u8], nonce: [u8; 16], now: u64) -> bool {
        let horizon = now.saturating_sub(MAX_SKEW.as_secs() * 2);
        self.seen.retain(|_, t| *t >= horizon);
        self.seen.insert((key.to_vec(), nonce), now).is_none()
    }
}

struct Route {
    operation: &'static str,
    thread: Option<String>,
    tool: Option<String>,
}

fn route(method: &str, path: &str) -> Option<Route> {
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    let r = |operation, thread: Option<&str>, tool: Option<&str>| Route {
        operation,
        thread: thread.map(String::from),
        tool: tool.map(String::from),
    };
    match (method, parts.as_slice()) {
        ("GET", ["threads", id]) => Some(r("thread.read", Some(id), None)),
        ("POST", ["threads", id, "turns"]) => Some(r("turn.start", Some(id), None)),
        ("POST", ["threads", id, "tools", tool]) => Some(r("tool.call", Some(id), Some(tool))),
        ("POST", ["admin", "shutdown"]) => Some(r("server.shutdown", None, None)),
        _ => None,
    }
}

pub fn unix(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).unwrap().as_secs()
}

pub fn verify(
    root_pubkey: PublicKey,
    token: &[u8],
    request: &SignedRequest,
    body: &[u8],
    peer: &PeerFacts,
    now: SystemTime,
    store: &mut ReplayStore,
) -> Result<(), Refusal> {
    let token = Biscuit::from(token, root_pubkey).map_err(|e| Refusal::Token(e.to_string()))?;
    if token
        .revocation_identifiers()
        .iter()
        .any(|id| store.revoked.contains(id))
    {
        return Err(Refusal::Revoked);
    }

    if body_hash(body) != request.body_hash {
        return Err(Refusal::BodyMismatch);
    }
    let key = VerifyingKey::from_sec1_bytes(&request.device_pubkey)
        .map_err(|_| Refusal::BadSignature)?;
    let signature = Signature::from_der(&request.signature).map_err(|_| Refusal::BadSignature)?;
    let input = signing_input(
        &request.method,
        &request.path,
        &request.body_hash,
        request.timestamp,
        &request.nonce,
        &token_binding(&token),
    );
    key.verify(&input, &signature)
        .map_err(|_| Refusal::BadSignature)?;

    let now_s = unix(now);
    if now_s.abs_diff(request.timestamp) > MAX_SKEW.as_secs() {
        return Err(Refusal::Stale);
    }
    if !store.insert(&request.device_pubkey, request.nonce, now_s) {
        return Err(Refusal::Replay);
    }

    let route = route(&request.method, &request.path).ok_or(Refusal::UnknownRoute)?;
    let mut ambient = String::from(
        "time({now}); request_key({key}); operation({op}); method({method}); path({path}); peer_node({node});\n",
    );
    let mut params: HashMap<String, Term> = HashMap::from([
        ("now".into(), Term::from(now)),
        ("key".into(), Term::from(request.device_pubkey.as_slice())),
        ("op".into(), Term::from(route.operation)),
        ("method".into(), Term::from(request.method.as_str())),
        ("path".into(), Term::from(request.path.as_str())),
        ("node".into(), Term::from(peer.node.as_str())),
    ]);
    if let Some(user) = &peer.user {
        ambient.push_str("peer_user({peer_user});\n");
        params.insert("peer_user".into(), Term::from(user.as_str()));
    }
    for (i, tag) in peer.tags.iter().enumerate() {
        ambient.push_str(&format!("peer_tag({{tag{i}}});\n"));
        params.insert(format!("tag{i}"), Term::from(tag.as_str()));
    }
    if let Some(thread) = &route.thread {
        ambient.push_str("thread({thread});\n");
        params.insert("thread".into(), Term::from(thread.as_str()));
    }
    if let Some(tool) = &route.tool {
        ambient.push_str("tool({tool});\n");
        params.insert("tool".into(), Term::from(tool.as_str()));
    }

    let mut authorizer = AuthorizerBuilder::new()
        .code_with_params(ambient, params, HashMap::new())
        .and_then(|b| b.code(POLICY))
        .and_then(|b| b.build(&token))
        .map_err(|e| Refusal::Token(e.to_string()))?;
    authorizer
        .authorize()
        .map(|_| ())
        .map_err(|e| Refusal::Denied(e.to_string()))
}
