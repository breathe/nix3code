//! Property-based tests for `nc-trust`: Biscuit attenuation monotonicity, expiry/thread/op
//! narrowing, request-binding tamper resistance, nonce replay rejection, and revocation finality.

use std::time::{Duration, UNIX_EPOCH};

use nc_trust::{
    Authority, FileKey, OPERATIONS, Operation, Peer, Refusal, Restriction, Signer, Verifier,
    attenuate, prove, revocation_ids,
};
use proptest::prelude::*;

const BASE_NOW: u64 = 1_800_000_000;
const OWNER: &str = "owner@example.com";

#[derive(Debug, Clone)]
enum GenRestriction {
    ExpiresOffset(i64),
    Operations(Vec<usize>),
    Thread(u8),
}

fn restriction_strategy() -> impl Strategy<Value = GenRestriction> {
    prop_oneof![
        (-120i64..=120i64).prop_map(GenRestriction::ExpiresOffset),
        prop::collection::vec(0usize..OPERATIONS.len(), 1..=6).prop_map(GenRestriction::Operations),
        (0u8..4).prop_map(GenRestriction::Thread),
    ]
}

fn peer_owner() -> Peer {
    Peer {
        node: "mac.tailnet.ts.net.".into(),
        user: Some(OWNER.into()),
        tags: vec![],
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 48,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// Attenuation can ONLY narrow what the parent token allowed, never widen it, and every
    /// applied restriction (expiry, operations, thread) is strictly enforced.
    #[test]
    fn attenuation_only_narrows_and_enforces_every_restriction(
        initial_ops in prop::collection::vec(0usize..OPERATIONS.len(), 1..=8),
        chain in prop::collection::vec(restriction_strategy(), 1..=4),
        query_op_idx in 0usize..OPERATIONS.len(),
        query_thread in prop::option::of(0u8..4),
        body in prop::collection::vec(any::<u8>(), 0..64),
    ) {
        let auth = Authority::generate();
        let device = FileKey::generate();
        let verifier = Verifier::new(auth.public(), BASE_NOW - 60);

        let rights: Vec<&str> = initial_ops.iter().map(|&i| OPERATIONS[i]).collect();
        let parent_token = auth.issue(OWNER, &device.public_key(), &rights).unwrap();

        let mut narrowed = parent_token.clone();
        let mut expected_exp: Option<u64> = None;
        let mut required_threads: Vec<String> = Vec::new();
        let mut allowed_op_sets: Vec<Vec<&'static str>> = Vec::new();

        for r in &chain {
            let restriction = match r {
                GenRestriction::ExpiresOffset(off) => {
                    let exp = (BASE_NOW as i64 + *off) as u64;
                    expected_exp = Some(expected_exp.map_or(exp, |cur| cur.min(exp)));
                    Restriction::ExpiresAt(UNIX_EPOCH + Duration::from_secs(exp))
                }
                GenRestriction::Operations(idxs) => {
                    let ops: Vec<&'static str> = idxs.iter().map(|&i| OPERATIONS[i]).collect();
                    allowed_op_sets.push(ops.clone());
                    Restriction::Operations(ops.into_iter().map(str::to_owned).collect())
                }
                GenRestriction::Thread(t) => {
                    let tid = format!("t{t}");
                    required_threads.push(tid.clone());
                    Restriction::Thread(tid)
                }
            };
            narrowed = attenuate(&narrowed, auth.public(), &[restriction]).unwrap();
        }

        let op_name = OPERATIONS[query_op_idx];
        let op = Operation {
            name: op_name.into(),
            thread: query_thread.map(|t| format!("t{t}")),
        };
        let peer = peer_owner();

        let parent_proof = prove(&device, Some(&parent_token), "CMD", op_name, &body, BASE_NOW).unwrap();
        let parent_ok = verifier
            .authorize(&parent_token, &parent_proof, "CMD", op_name, &body, &peer, &op, &|_| false, BASE_NOW)
            .is_ok();

        let child_proof = prove(&device, Some(&narrowed), "CMD", op_name, &body, BASE_NOW).unwrap();
        let child_res = verifier.authorize(&narrowed, &child_proof, "CMD", op_name, &body, &peer, &op, &|_| false, BASE_NOW);

        // Monotonicity: if the attenuated token succeeded, the parent MUST have succeeded.
        if child_res.is_ok() {
            prop_assert!(parent_ok, "attenuated token allowed what parent refused");
        }

        // Exact policy expectations.
        let mut should_allow = rights.contains(&op_name);
        if let Some(exp) = expected_exp
            && BASE_NOW > exp
        {
            should_allow = false;
        }
        for set in &allowed_op_sets {
            if !set.contains(&op_name) {
                should_allow = false;
            }
        }
        for req_t in &required_threads {
            if op_name != "connect" && op.thread.as_deref() != Some(req_t.as_str()) {
                should_allow = false;
            }
        }

        prop_assert_eq!(child_res.is_ok(), should_allow);
    }

    /// Flipping any byte of the request body or replaying the exact same proof always fails,
    /// and revoking any revocation id in the chain always denies authorization.
    #[test]
    fn tamper_replay_and_revocation_always_fail(
        body in prop::collection::vec(any::<u8>(), 1..64),
        flip_idx in any::<prop::sample::Index>(),
        flip_mask in 1u8..=255u8,
        extra_blocks in 0usize..=3,
    ) {
        let auth = Authority::generate();
        let device = FileKey::generate();
        let verifier = Verifier::new(auth.public(), BASE_NOW - 60);

        let mut token = auth.issue(OWNER, &device.public_key(), nc_trust::ALL_RIGHTS).unwrap();
        for _ in 0..extra_blocks {
            token = attenuate(
                &token,
                auth.public(),
                &[Restriction::ExpiresAt(UNIX_EPOCH + Duration::from_secs(BASE_NOW + 600))],
            )
            .unwrap();
        }

        let op = Operation {
            name: "thread.send".into(),
            thread: Some("t1".into()),
        };
        let peer = peer_owner();
        let proof = prove(&device, Some(&token), "CMD", &op.name, &body, BASE_NOW).unwrap();

        // 1. Tampered body must fail signature check.
        let mut tampered = body.clone();
        let pos = flip_idx.index(tampered.len());
        tampered[pos] ^= flip_mask;
        let tampered_res = verifier.authorize(&token, &proof, "CMD", &op.name, &tampered, &peer, &op, &|_| false, BASE_NOW);
        prop_assert!(tampered_res.is_err());

        // 2. Valid request succeeds once, then exact replay fails.
        prop_assert!(
            verifier
                .authorize(&token, &proof, "CMD", &op.name, &body, &peer, &op, &|_| false, BASE_NOW)
                .is_ok()
        );
        let replay = verifier.authorize(&token, &proof, "CMD", &op.name, &body, &peer, &op, &|_| false, BASE_NOW);
        prop_assert!(matches!(replay, Err(Refusal::Replay)));

        // 3. Revoking any revocation id along the chain denies a fresh valid proof.
        let ids = revocation_ids(&token, auth.public()).unwrap();
        prop_assert_eq!(ids.len(), 1 + extra_blocks);
        for revoked_id in &ids {
            let fresh = prove(&device, Some(&token), "CMD", &op.name, &body, BASE_NOW).unwrap();
            let res = verifier.authorize(
                &token,
                &fresh,
                "CMD",
                &op.name,
                &body,
                &peer,
                &op,
                &|chain_ids| chain_ids.iter().any(|x| x == revoked_id),
                BASE_NOW,
            );
            prop_assert!(matches!(res, Err(Refusal::Revoked)));
        }
    }
}
