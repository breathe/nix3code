//! The table of allowed and refused chains. Every narrowing rule and every way to forge a link
//! gets a row before anything depends on it.

use std::time::{Duration, UNIX_EPOCH};

use nc_trust::{
    Authority, FileKey, OPERATIONS, Operation, Peer, Proof, Refusal, Restriction, Signer, Verifier,
    attenuate, prove, revocation_ids,
};

const NOW: u64 = 1_800_000_000;
const ME: &str = "me@example.com";

struct Case {
    auth: Authority,
    device: FileKey,
    token: String,
    verifier: Verifier,
}

fn case() -> Case {
    let auth = Authority::generate();
    let device = FileKey::generate();
    let token = auth.issue(ME, &device.public_key(), OPERATIONS).unwrap();
    let verifier = Verifier::new(auth.public(), NOW - 60);
    Case {
        auth,
        device,
        token,
        verifier,
    }
}

fn me() -> Peer {
    Peer {
        node: "mac.tailnet.ts.net.".into(),
        user: Some(ME.into()),
        tags: vec![],
    }
}

fn op(name: &str, thread: Option<&str>) -> Operation {
    Operation {
        name: name.into(),
        thread: thread.map(str::to_owned),
    }
}

const BODY: &[u8] = br#"{"thread_id":"t1","text":"hi"}"#;

fn send(
    c: &Case,
    token: &str,
    proof: &Proof,
    peer: &Peer,
    operation: &Operation,
) -> Result<String, Refusal> {
    c.verifier
        .authorize(
            token,
            proof,
            "CMD",
            &operation.name,
            BODY,
            peer,
            operation,
            &|_| false,
            NOW,
        )
        .map(|g| g.user)
}

fn signed(_c: &Case, signer: &dyn Signer, token: &str, operation: &Operation) -> Proof {
    prove(signer, Some(token), "CMD", &operation.name, BODY, NOW).unwrap()
}

fn denied(r: Result<String, Refusal>) {
    assert!(
        matches!(r, Err(Refusal::Denied(_))),
        "wanted a policy refusal, got {r:?}"
    );
}

#[test]
fn a_device_command_is_allowed_and_names_the_user() {
    let c = case();
    let o = op("thread.send", Some("t1"));
    let p = signed(&c, &c.device, &c.token, &o);
    assert_eq!(send(&c, &c.token, &p, &me(), &o).unwrap(), ME);
}

#[test]
fn a_right_the_token_lacks_is_refused() {
    let c = case();
    let token = c
        .auth
        .issue(ME, &c.device.public_key(), &["thread.subscribe"])
        .unwrap();
    let o = op("thread.send", Some("t1"));
    denied(send(
        &c,
        &token,
        &signed(&c, &c.device, &token, &o),
        &me(),
        &o,
    ));
}

/// An owner's device holds every right, including operations added after it enrolled; a
/// holder can still narrow it, and operations the server doesn't have stay refused.
#[test]
fn an_owner_token_allows_every_operation_and_still_narrows() {
    let c = case();
    let token = c
        .auth
        .issue(ME, &c.device.public_key(), nc_trust::ALL_RIGHTS)
        .unwrap();
    for name in OPERATIONS {
        let o = op(name, Some("t1"));
        assert_eq!(
            send(&c, &token, &signed(&c, &c.device, &token, &o), &me(), &o).unwrap(),
            ME,
            "{name}"
        );
    }
    let unknown = op("server.shutdown", None);
    assert!(matches!(
        send(
            &c,
            &token,
            &signed(&c, &c.device, &token, &unknown),
            &me(),
            &unknown,
        ),
        Err(Refusal::UnknownOperation(_))
    ));
    let narrow = attenuate(
        &token,
        c.auth.public(),
        &[Restriction::Operations(vec!["thread.subscribe".into()])],
    )
    .unwrap();
    let o = op("thread.send", Some("t1"));
    denied(send(
        &c,
        &narrow,
        &signed(&c, &c.device, &narrow, &o),
        &me(),
        &o,
    ));
}

#[test]
fn unknown_operations_are_refused_before_the_policy() {
    let c = case();
    let o = op("server.shutdown", None);
    let r = send(
        &c,
        &c.token,
        &signed(&c, &c.device, &c.token, &o),
        &me(),
        &o,
    );
    assert!(matches!(r, Err(Refusal::UnknownOperation(_))), "{r:?}");
}

#[test]
fn another_devices_key_is_refused() {
    let c = case();
    let thief = FileKey::generate();
    let o = op("thread.send", Some("t1"));
    // Signed correctly, but by a key the token doesn't name: the token's own check fails.
    denied(send(
        &c,
        &c.token,
        &signed(&c, &thief, &c.token, &o),
        &me(),
        &o,
    ));
}

#[test]
fn a_block_cannot_widen_the_token() {
    let c = case();
    let thief = FileKey::generate();
    let widened = attenuate(
        &c.token,
        c.auth.public(),
        &[Restriction::Raw(format!(
            "user(\"root@example.com\"); right(\"server.shutdown\"); device(hex:{}); right($op) <- operation($op);",
            hex(&thief.public_key())
        ))],
    )
    .unwrap();
    let o = op("thread.send", Some("t1"));
    // The attacker's key, asserted by a block, is not trusted by the policy.
    denied(send(
        &c,
        &widened,
        &signed(&c, &thief, &widened, &o),
        &me(),
        &o,
    ));
    // The real device still gets its own identity, not the injected one.
    assert_eq!(
        send(
            &c,
            &widened,
            &signed(&c, &c.device, &widened, &o),
            &me(),
            &o
        )
        .unwrap(),
        ME
    );
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[test]
fn narrowing_by_operation_and_thread() {
    let c = case();
    let narrow = attenuate(
        &c.token,
        c.auth.public(),
        &[
            Restriction::Operations(vec!["thread.subscribe".into(), "thread.send".into()]),
            Restriction::Thread("t1".into()),
        ],
    )
    .unwrap();
    let ok = op("thread.send", Some("t1"));
    assert!(
        send(
            &c,
            &narrow,
            &signed(&c, &c.device, &narrow, &ok),
            &me(),
            &ok
        )
        .is_ok()
    );
    let other_thread = op("thread.send", Some("t2"));
    denied(send(
        &c,
        &narrow,
        &signed(&c, &c.device, &narrow, &other_thread),
        &me(),
        &other_thread,
    ));
    let other_op = op("project.add", None);
    denied(send(
        &c,
        &narrow,
        &signed(&c, &c.device, &narrow, &other_op),
        &me(),
        &other_op,
    ));
    // A later block can't undo an earlier narrowing.
    let undo = attenuate(
        &narrow,
        c.auth.public(),
        &[Restriction::Raw(
            "operation(\"project.add\"); thread(\"t2\");".into(),
        )],
    )
    .unwrap();
    denied(send(
        &c,
        &undo,
        &signed(&c, &c.device, &undo, &other_op),
        &me(),
        &other_op,
    ));
}

#[test]
fn expiry() {
    let c = case();
    let at = |s| UNIX_EPOCH + Duration::from_secs(s);
    let o = op("thread.send", Some("t1"));
    let expired = attenuate(
        &c.token,
        c.auth.public(),
        &[Restriction::ExpiresAt(at(NOW - 1))],
    )
    .unwrap();
    denied(send(
        &c,
        &expired,
        &signed(&c, &c.device, &expired, &o),
        &me(),
        &o,
    ));
    let fresh = attenuate(
        &c.token,
        c.auth.public(),
        &[Restriction::ExpiresAt(at(NOW + 60))],
    )
    .unwrap();
    assert!(send(&c, &fresh, &signed(&c, &c.device, &fresh, &o), &me(), &o).is_ok());
}

#[test]
fn the_tailscale_peer_must_be_the_tokens_user() {
    let c = case();
    let o = op("thread.send", Some("t1"));
    let someone_else = Peer {
        user: Some("other@example.com".into()),
        ..me()
    };
    denied(send(
        &c,
        &c.token,
        &signed(&c, &c.device, &c.token, &o),
        &someone_else,
        &o,
    ));
    // A tagged node can't stand in for the user, even with nix-code's tag.
    let tagged = Peer {
        node: "ci.".into(),
        user: None,
        tags: vec!["tag:nix-code".into()],
    };
    denied(send(
        &c,
        &c.token,
        &signed(&c, &c.device, &c.token, &o),
        &tagged,
        &o,
    ));
}

#[test]
fn replay_staleness_and_tampering() {
    let c = case();
    let o = op("thread.send", Some("t1"));
    let p = signed(&c, &c.device, &c.token, &o);
    assert!(send(&c, &c.token, &p, &me(), &o).is_ok());
    assert_eq!(send(&c, &c.token, &p, &me(), &o), Err(Refusal::Replay));

    let old = prove(&c.device, Some(&c.token), "CMD", &o.name, BODY, NOW - 120).unwrap();
    assert_eq!(send(&c, &c.token, &old, &me(), &o), Err(Refusal::Stale));

    // Signed before this server started: within the skew, but refused.
    let restarted = Verifier::new(c.auth.public(), NOW);
    let before = prove(&c.device, Some(&c.token), "CMD", &o.name, BODY, NOW - 5).unwrap();
    let r = restarted.authorize(
        &c.token,
        &before,
        "CMD",
        &o.name,
        BODY,
        &me(),
        &o,
        &|_| false,
        NOW,
    );
    assert_eq!(r, Err(Refusal::Stale));

    let p = signed(&c, &c.device, &c.token, &o);
    let r = c.verifier.authorize(
        &c.token,
        &p,
        "CMD",
        &o.name,
        br#"{"thread_id":"t1","text":"rm -rf"}"#,
        &me(),
        &o,
        &|_| false,
        NOW,
    );
    assert_eq!(r, Err(Refusal::BadSignature), "a changed body");

    let other = op("thread.interrupt", Some("t1"));
    let r = c.verifier.authorize(
        &c.token,
        &p,
        "CMD",
        &other.name,
        BODY,
        &me(),
        &other,
        &|_| false,
        NOW,
    );
    assert_eq!(
        r,
        Err(Refusal::BadSignature),
        "the signature names its operation"
    );
}

#[test]
fn a_signature_under_a_narrow_token_cant_be_sent_with_the_wide_one() {
    let c = case();
    let narrow = attenuate(
        &c.token,
        c.auth.public(),
        &[Restriction::Thread("t1".into())],
    )
    .unwrap();
    let o = op("thread.send", Some("t1"));
    let p = signed(&c, &c.device, &narrow, &o);
    assert_eq!(
        send(&c, &c.token, &p, &me(), &o),
        Err(Refusal::BadSignature)
    );
}

#[test]
fn revocation() {
    let c = case();
    let child = attenuate(
        &c.token,
        c.auth.public(),
        &[Restriction::Thread("t1".into())],
    )
    .unwrap();
    let o = op("thread.send", Some("t1"));
    let device_id = revocation_ids(&c.token, c.auth.public()).unwrap()[0].clone();
    let child_id = revocation_ids(&child, c.auth.public()).unwrap()[1].clone();

    let revoke_device = |ids: &[Vec<u8>]| ids.contains(&device_id);
    let p = signed(&c, &c.device, &child, &o);
    let r = c.verifier.authorize(
        &child,
        &p,
        "CMD",
        &o.name,
        BODY,
        &me(),
        &o,
        &revoke_device,
        NOW,
    );
    assert_eq!(
        r,
        Err(Refusal::Revoked),
        "revoking the device kills its derived tokens"
    );

    let revoke_child = |ids: &[Vec<u8>]| ids.contains(&child_id);
    let p = signed(&c, &c.device, &c.token, &o);
    let r = c.verifier.authorize(
        &c.token,
        &p,
        "CMD",
        &o.name,
        BODY,
        &me(),
        &o,
        &revoke_child,
        NOW,
    );
    assert!(r.is_ok(), "revoking a child leaves the parent");
}

#[test]
fn a_token_from_another_root_is_refused() {
    let c = case();
    let foreign = Authority::generate()
        .issue(ME, &c.device.public_key(), OPERATIONS)
        .unwrap();
    let o = op("thread.send", Some("t1"));
    let p = signed(&c, &c.device, &foreign, &o);
    assert!(matches!(
        send(&c, &foreign, &p, &me(), &o),
        Err(Refusal::Token(_))
    ));
}

#[test]
fn the_root_key_round_trips() {
    let c = case();
    let again = Authority::from_bytes(&c.auth.to_bytes()).unwrap();
    assert_eq!(again.public(), c.auth.public());
    let key = FileKey::from_bytes(&c.device.to_bytes()).unwrap();
    assert_eq!(key.public_key(), c.device.public_key());
}

#[test]
fn enrollment_proofs_have_no_token() {
    let c = case();
    let p = prove(&c.device, None, "CMD", "enroll.start", b"{}", NOW).unwrap();
    assert!(
        c.verifier
            .check_proof(&p, "CMD", "enroll.start", b"{}", &[], NOW)
            .is_ok()
    );
    // The same proof can't be bound to a token after the fact.
    let p = prove(&c.device, None, "CMD", "thread.send", BODY, NOW).unwrap();
    let o = op("thread.send", Some("t1"));
    assert_eq!(
        send(&c, &c.token, &p, &me(), &o),
        Err(Refusal::BadSignature)
    );
}
