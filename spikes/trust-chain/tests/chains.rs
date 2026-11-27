//! Table of allowed and refused chains. Each row builds a token chain and one request.

use std::time::{Duration, SystemTime};

use trust_chain::biscuit_auth::{Biscuit, KeyPair};
use trust_chain::p256::ecdsa::SigningKey;
use trust_chain::*;

struct Fx {
    root: KeyPair,
    device: SigningKey,
    attacker: SigningKey,
    token: Biscuit,
    now: SystemTime,
}

impl Fx {
    fn new() -> Self {
        let root = root_key();
        let device = device_key();
        let token = issue(&root, "alice@example", &device_pubkey_bytes(device.verifying_key())).unwrap();
        Fx { root, attacker: device_key(), device, token, now: SystemTime::now() }
    }
}

fn alice() -> PeerFacts {
    PeerFacts { node: "alice-mac".into(), user: Some("alice@example".into()), tags: vec![] }
}

fn nonce(n: u8) -> [u8; 16] {
    [n; 16]
}

/// One request: sign with `key` under `token`, send `body` from `peer`.
struct Req<'a> {
    token: &'a Biscuit,
    key: &'a SigningKey,
    method: &'a str,
    path: &'a str,
    body: &'a [u8],
    peer: PeerFacts,
}

impl<'a> Req<'a> {
    fn new(fx: &'a Fx, token: &'a Biscuit, method: &'a str, path: &'a str) -> Self {
        Req { token, key: &fx.device, method, path, body: b"", peer: alice() }
    }

    fn send(self, fx: &Fx, store: &mut ReplayStore) -> Result<(), Refusal> {
        let ts = unix(fx.now);
        let signed = sign_request(self.key, self.token, self.method, self.path, body_hash(self.body), ts, nonce(1));
        verify(fx.root.public(), &self.token.to_vec().unwrap(), &signed, self.body, &self.peer, fx.now, store)
    }
}

fn send(req: Req, fx: &Fx) -> Result<(), Refusal> {
    req.send(fx, &mut ReplayStore::default())
}

#[derive(Debug)]
enum Expect {
    Allow,
    Denied,
    Revoked,
    BadSignature,
    BodyMismatch,
    Stale,
    Replay,
    TokenError,
}

fn matches(expect: &Expect, got: &Result<(), Refusal>) -> bool {
    matches!(
        (expect, got),
        (Expect::Allow, Ok(()))
            | (Expect::Denied, Err(Refusal::Denied(_)))
            | (Expect::Revoked, Err(Refusal::Revoked))
            | (Expect::BadSignature, Err(Refusal::BadSignature))
            | (Expect::BodyMismatch, Err(Refusal::BodyMismatch))
            | (Expect::Stale, Err(Refusal::Stale))
            | (Expect::Replay, Err(Refusal::Replay))
            | (Expect::TokenError, Err(Refusal::Token(_)))
    )
}

type Case = (&'static str, Expect, fn(&Fx) -> Result<(), Refusal>);

fn att(fx: &Fx, r: &[Restriction]) -> Biscuit {
    attenuate(&fx.token, r).unwrap()
}

fn cases() -> Vec<Case> {
    use Restriction::*;
    vec![
        ("valid request", Expect::Allow, |fx| send(Req::new(fx, &fx.token, "GET", "/threads/t1"), fx)),
        ("right not granted at all", Expect::Denied, |fx| {
            send(Req::new(fx, &fx.token, "POST", "/admin/shutdown"), fx)
        }),
        ("token used from another device key", Expect::Denied, |fx| {
            let mut r = Req::new(fx, &fx.token, "GET", "/threads/t1");
            r.key = &fx.attacker;
            send(r, fx)
        }),
        ("block claims extra right, user and device: no widening", Expect::Denied, |fx| {
            let pk = hex::encode(device_pubkey_bytes(fx.attacker.verifying_key()));
            let t = att(fx, &[Raw(format!(
                r#"right("server.shutdown"); user("root@example"); device(hex:{pk});
                   right($op) <- operation($op); peer_ok("alice@example") <- operation($x);"#
            ))]);
            send(Req::new(fx, &t, "POST", "/admin/shutdown"), fx)
        }),
        ("block injects attacker device: still bound to the real one", Expect::Denied, |fx| {
            let pk = hex::encode(device_pubkey_bytes(fx.attacker.verifying_key()));
            let t = att(fx, &[Raw(format!("device(hex:{pk});"))]);
            let mut r = Req::new(fx, &t, "GET", "/threads/t1");
            r.key = &fx.attacker;
            send(r, fx)
        }),
        ("later block cannot undo an earlier narrowing", Expect::Denied, |fx| {
            let t = att(fx, &[Operations(vec!["thread.read".into()])]);
            let t = attenuate(&t, &[Raw(r#"right("turn.start"); check if true;"#.into())]).unwrap();
            send(Req::new(fx, &t, "POST", "/threads/t1/turns"), fx)
        }),
        ("operation restriction allows what it names", Expect::Allow, |fx| {
            let t = att(fx, &[Operations(vec!["thread.read".into()])]);
            send(Req::new(fx, &t, "GET", "/threads/t1"), fx)
        }),
        ("expired block", Expect::Denied, |fx| {
            let t = att(fx, &[ExpiresAt(fx.now - Duration::from_secs(1))]);
            send(Req::new(fx, &t, "GET", "/threads/t1"), fx)
        }),
        ("unexpired block", Expect::Allow, |fx| {
            let t = att(fx, &[ExpiresAt(fx.now + Duration::from_secs(60))]);
            send(Req::new(fx, &t, "GET", "/threads/t1"), fx)
        }),
        ("tool restriction: named tool allowed", Expect::Allow, |fx| {
            let t = att(fx, &[Thread("t1".into()), Tool("read_file".into())]);
            send(Req::new(fx, &t, "POST", "/threads/t1/tools/read_file"), fx)
        }),
        ("tool restriction: other tool refused", Expect::Denied, |fx| {
            let t = att(fx, &[Thread("t1".into()), Tool("read_file".into())]);
            send(Req::new(fx, &t, "POST", "/threads/t1/tools/bash"), fx)
        }),
        ("tool restriction: non-tool operation refused", Expect::Denied, |fx| {
            let t = att(fx, &[Tool("read_file".into())]);
            send(Req::new(fx, &t, "GET", "/threads/t1"), fx)
        }),
        ("thread restriction: other thread refused", Expect::Denied, |fx| {
            let t = att(fx, &[Thread("t1".into())]);
            send(Req::new(fx, &t, "GET", "/threads/t2"), fx)
        }),
        ("delegated child of an agent-run token: allowed", Expect::Allow, |fx| {
            let run = att(fx, &[Thread("t1".into()), ExpiresAt(fx.now + Duration::from_secs(3600))]);
            let child = attenuate(&run, &[Tool("read_file".into()), ExpiresAt(fx.now + Duration::from_secs(60))]).unwrap();
            send(Req::new(fx, &child, "POST", "/threads/t1/tools/read_file"), fx)
        }),
        ("delegated child cannot reach the parent's other thread", Expect::Denied, |fx| {
            let run = att(fx, &[Thread("t1".into())]);
            let child = attenuate(&run, &[Tool("read_file".into())]).unwrap();
            send(Req::new(fx, &child, "POST", "/threads/t2/tools/read_file"), fx)
        }),
        ("Tailscale peer is another user", Expect::Denied, |fx| {
            let mut r = Req::new(fx, &fx.token, "GET", "/threads/t1");
            r.peer = PeerFacts { node: "bob-mac".into(), user: Some("bob@example".into()), tags: vec![] };
            send(r, fx)
        }),
        ("tagged peer with the wrong tag", Expect::Denied, |fx| {
            let mut r = Req::new(fx, &fx.token, "GET", "/threads/t1");
            r.peer = PeerFacts { node: "ci-1".into(), user: None, tags: vec!["tag:ci".into()] };
            send(r, fx)
        }),
        ("tagged peer with the nix-code tag", Expect::Allow, |fx| {
            let mut r = Req::new(fx, &fx.token, "GET", "/threads/t1");
            r.peer = PeerFacts { node: "box-1".into(), user: None, tags: vec!["tag:nix-code".into()] };
            send(r, fx)
        }),
        ("token narrowed to a peer tag the peer lacks", Expect::Denied, |fx| {
            let t = att(fx, &[PeerTag("tag:agent-box".into())]);
            send(Req::new(fx, &t, "GET", "/threads/t1"), fx)
        }),
        ("replayed nonce", Expect::Replay, |fx| {
            let mut store = ReplayStore::default();
            Req::new(fx, &fx.token, "GET", "/threads/t1").send(fx, &mut store)?;
            Req::new(fx, &fx.token, "GET", "/threads/t1").send(fx, &mut store)
        }),
        ("tampered body", Expect::BodyMismatch, |fx| {
            let signed = sign_request(&fx.device, &fx.token, "POST", "/threads/t1/turns", body_hash(b"hi"), unix(fx.now), nonce(2));
            verify(fx.root.public(), &fx.token.to_vec().unwrap(), &signed, b"rm -rf /", &alice(), fx.now, &mut ReplayStore::default())
        }),
        ("tampered body hash in the signed request", Expect::BadSignature, |fx| {
            let mut signed = sign_request(&fx.device, &fx.token, "POST", "/threads/t1/turns", body_hash(b"hi"), unix(fx.now), nonce(2));
            signed.body_hash = body_hash(b"rm -rf /");
            verify(fx.root.public(), &fx.token.to_vec().unwrap(), &signed, b"rm -rf /", &alice(), fx.now, &mut ReplayStore::default())
        }),
        ("tampered path", Expect::BadSignature, |fx| {
            let mut signed = sign_request(&fx.device, &fx.token, "GET", "/threads/t1", body_hash(b""), unix(fx.now), nonce(2));
            signed.path = "/threads/t2".into();
            verify(fx.root.public(), &fx.token.to_vec().unwrap(), &signed, b"", &alice(), fx.now, &mut ReplayStore::default())
        }),
        ("stale timestamp", Expect::Stale, |fx| {
            let signed = sign_request(&fx.device, &fx.token, "GET", "/threads/t1", body_hash(b""), unix(fx.now) - 120, nonce(2));
            verify(fx.root.public(), &fx.token.to_vec().unwrap(), &signed, b"", &alice(), fx.now, &mut ReplayStore::default())
        }),
        ("signature made for a narrow token, sent with the wide one", Expect::BadSignature, |fx| {
            let narrow = att(fx, &[Operations(vec!["thread.read".into()])]);
            let signed = sign_request(&fx.device, &narrow, "POST", "/threads/t1/turns", body_hash(b""), unix(fx.now), nonce(2));
            verify(fx.root.public(), &fx.token.to_vec().unwrap(), &signed, b"", &alice(), fx.now, &mut ReplayStore::default())
        }),
        ("revoked token", Expect::Revoked, |fx| {
            let mut store = ReplayStore::default();
            store.revoked.insert(fx.token.revocation_identifiers()[0].clone());
            Req::new(fx, &fx.token, "GET", "/threads/t1").send(fx, &mut store)
        }),
        ("revoking a parent revokes its children", Expect::Revoked, |fx| {
            let child = att(fx, &[Tool("read_file".into())]);
            let mut store = ReplayStore::default();
            store.revoked.insert(fx.token.revocation_identifiers()[0].clone());
            Req::new(fx, &child, "POST", "/threads/t1/tools/read_file").send(fx, &mut store)
        }),
        ("revoking a child leaves the parent working", Expect::Allow, |fx| {
            let child = att(fx, &[Tool("read_file".into())]);
            let mut store = ReplayStore::default();
            store.revoked.insert(child.revocation_identifiers()[1].clone());
            Req::new(fx, &fx.token, "GET", "/threads/t1").send(fx, &mut store)
        }),
        ("token from another root key", Expect::TokenError, |fx| {
            let other = root_key();
            let t = issue(&other, "alice@example", &device_pubkey_bytes(fx.device.verifying_key())).unwrap();
            send(Req::new(fx, &t, "GET", "/threads/t1"), fx)
        }),
    ]
}

#[test]
fn trust_chain_table() {
    let fx = Fx::new();
    let mut failures = vec![];
    for (name, expect, run) in cases() {
        let got = run(&fx);
        let ok = matches(&expect, &got);
        println!("{} {name}: expected {expect:?}, got {got:?}", if ok { "ok  " } else { "FAIL" });
        if !ok {
            failures.push(name);
        }
    }
    assert!(failures.is_empty(), "failed: {failures:?}");
}
