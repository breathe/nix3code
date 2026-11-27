//! Verify a Secure Enclave signature with the `p256` crate.
//! Usage: verify_se <pubkey hex, SEC1 compressed or x9.63> <message> <DER signature hex>

use trust_chain::p256::ecdsa::signature::Verifier;
use trust_chain::p256::ecdsa::{Signature, VerifyingKey};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let [_, pubkey, message, sig] = args.as_slice() else {
        eprintln!("usage: verify_se <pubkey-hex> <message> <der-sig-hex>");
        std::process::exit(2);
    };
    let key = VerifyingKey::from_sec1_bytes(&hex::decode(pubkey).unwrap()).expect("public key");
    let sig = Signature::from_der(&hex::decode(sig).unwrap()).expect("DER signature");
    let high_s = sig.normalize_s().is_some();
    match key.verify(message.as_bytes(), &sig) {
        Ok(()) => println!("verified (high-S: {high_s})"),
        Err(e) => {
            println!("REJECTED: {e} (high-S: {high_s})");
            std::process::exit(1);
        }
    }
}
