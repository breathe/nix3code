//! Token sizes and verify time. Run with `--release`.

use std::time::{Duration, Instant, SystemTime};

use trust_chain::biscuit_auth::builder::Algorithm;
use trust_chain::biscuit_auth::{Biscuit, BlockBuilder, KeyPair};
use trust_chain::*;

fn chain(root: &KeyPair, device: &[u8], block_alg: Algorithm) -> Vec<Biscuit> {
    let base = issue(root, "alice@example", device).unwrap();
    let blocks = [
        "check if thread(\"t1\"); check if time($t), $t <= 2030-01-01T00:00:00Z;",
        "check if tool(\"read_file\");",
        "check if time($t), $t <= 2029-01-01T00:00:00Z;",
    ];
    let mut out = vec![base];
    for src in blocks {
        let next = out
            .last()
            .unwrap()
            .append_with_keypair(&KeyPair::new_with_algorithm(block_alg), BlockBuilder::new().code(src).unwrap())
            .unwrap();
        out.push(next);
    }
    out
}

fn main() {
    let now = SystemTime::now();
    let device = device_key();
    let device_pub = device_pubkey_bytes(device.verifying_key());

    println!("token sizes in bytes (raw / base64url), blocks after authority:");
    for (root_alg, block_alg) in [
        (Algorithm::Ed25519, Algorithm::Ed25519),
        (Algorithm::Secp256r1, Algorithm::Secp256r1),
    ] {
        let root = KeyPair::new_with_algorithm(root_alg);
        let sizes: Vec<String> = chain(&root, &device_pub, block_alg)
            .iter()
            .enumerate()
            .map(|(i, t)| format!("+{i}: {}/{}", t.to_vec().unwrap().len(), t.to_base64().unwrap().len()))
            .collect();
        println!("  root {root_alg}, block keys {block_alg}: {}", sizes.join(", "));
    }

    for (root_alg, block_alg) in [
        (Algorithm::Ed25519, Algorithm::Ed25519),
        (Algorithm::Secp256r1, Algorithm::Secp256r1),
    ] {
        let root = KeyPair::new_with_algorithm(root_alg);
        let tokens = chain(&root, &device_pub, block_alg);
        for (depth, token) in [(0, &tokens[0]), (3, &tokens[3])] {
            let bytes = token.to_vec().unwrap();
            let path = if depth == 0 { "/threads/t1" } else { "/threads/t1/tools/read_file" };
            let method = if depth == 0 { "GET" } else { "POST" };
            let n = 2000u32;
            let mut store = ReplayStore::default();
            let reqs: Vec<_> = (0..n)
                .map(|i| {
                    let mut nonce = [0u8; 16];
                    nonce[..4].copy_from_slice(&i.to_le_bytes());
                    sign_request(&device, token, method, path, body_hash(b""), unix(now), nonce)
                })
                .collect();
            let peer = PeerFacts { node: "alice-mac".into(), user: Some("alice@example".into()), tags: vec![] };
            let start = Instant::now();
            for r in &reqs {
                verify(root.public(), &bytes, r, b"", &peer, now, &mut store).unwrap();
            }
            let per = start.elapsed() / n;

            let start = Instant::now();
            for _ in 0..n {
                Biscuit::from(&bytes, root.public()).unwrap();
            }
            let parse = start.elapsed() / n;
            println!(
                "verify, root {root_alg}/blocks {block_alg}, +{depth} blocks: {} per request (token parse + signature chain alone: {})",
                us(per),
                us(parse)
            );
        }
    }

    let root = KeyPair::new_with_algorithm(Algorithm::Ed25519);
    let base = issue(&root, "alice@example", &device_pub).unwrap();
    let n = 2000u32;
    let start = Instant::now();
    for _ in 0..n {
        attenuate(&base, &[Restriction::Tool("read_file".into())]).unwrap();
    }
    println!("attenuate (one Ed25519 block): {}", us(start.elapsed() / n));

    use trust_chain::p256::ecdsa::signature::{Signer, Verifier};
    let sig: trust_chain::p256::ecdsa::Signature = device.sign(b"request bytes");
    let start = Instant::now();
    for _ in 0..n {
        device.verifying_key().verify(b"request bytes", &sig).unwrap();
    }
    println!("P-256 request signature verify alone: {}", us(start.elapsed() / n));
}

fn us(d: Duration) -> String {
    format!("{:.1} us", d.as_secs_f64() * 1e6)
}
