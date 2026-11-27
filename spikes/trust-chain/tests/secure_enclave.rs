//! End to end with a real Secure Enclave key: the token is bound to the SE public key and
//! the request is signed inside the SE by `swift/se-sign`. Skipped unless SE_SIGN (the
//! compiled probe) and SE_BLOB (a key blob from `se-sign create`) are set.

use std::process::Command;
use std::time::SystemTime;

use trust_chain::*;

fn se_sign(message: &str) -> Option<(Vec<u8>, Vec<u8>)> {
    let bin = std::env::var("SE_SIGN").ok()?;
    let blob = std::env::var("SE_BLOB").ok()?;
    let out = Command::new(bin).args(["sign", &blob, message]).output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(out.status.success(), "se-sign failed: {text}");
    let field = |k: &str| {
        let line = text.lines().find(|l| l.starts_with(k)).unwrap();
        hex::decode(&line[k.len()..]).unwrap()
    };
    Some((field("pub="), field("sig=")))
}

#[test]
fn secure_enclave_signed_request_passes_the_policy() {
    let Some((pubkey, _)) = se_sign("probe") else {
        eprintln!("SE_SIGN/SE_BLOB not set; skipping");
        return;
    };
    let root = root_key();
    let now = SystemTime::now();
    let token = issue(&root, "alice@example", &pubkey).unwrap();
    let child = attenuate(&token, &[Restriction::Thread("t1".into()), Restriction::Tool("read_file".into())]).unwrap();
    let peer = PeerFacts { node: "alice-mac".into(), user: Some("alice@example".into()), tags: vec![] };
    let mut store = ReplayStore::default();

    for (i, (tok, method, path, allowed)) in [
        (&token, "GET", "/threads/t1", true),
        (&child, "POST", "/threads/t1/tools/read_file", true),
        (&child, "POST", "/threads/t1/tools/bash", false),
    ]
    .into_iter()
    .enumerate()
    {
        let nonce = [i as u8; 16];
        let hash = body_hash(b"{}");
        let input = signing_input(method, path, &hash, unix(now), &nonce, &token_binding(tok));
        let (pk, sig) = se_sign(std::str::from_utf8(&input).unwrap()).unwrap();
        let req = SignedRequest {
            method: method.into(),
            path: path.into(),
            body_hash: hash,
            timestamp: unix(now),
            nonce,
            device_pubkey: pk,
            signature: sig,
        };
        let got = verify(root.public(), &tok.to_vec().unwrap(), &req, b"{}", &peer, now, &mut store);
        println!("{method} {path}: {got:?}");
        assert_eq!(got.is_ok(), allowed, "{method} {path}: {got:?}");
    }
}
