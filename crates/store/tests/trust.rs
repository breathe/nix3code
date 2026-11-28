use nc_store::{ENROLLMENT_TTL_MS, Enrollment, Store};

fn pending(id: &str, code: &str, key: &[u8], at: i64) -> Enrollment {
    Enrollment {
        id: id.into(),
        code: code.into(),
        device_key: key.to_vec(),
        user: "me@example.com".into(),
        label: "Mac".into(),
        created_at: at,
        approved_at: None,
        token: None,
    }
}

#[test]
fn enroll_approve_complete_revoke() {
    let s = Store::open_in_memory().unwrap();
    s.create_enrollment(&pending("e1", "ABC234", b"key-1", 1000))
        .unwrap();

    assert_eq!(s.approve_enrollment("nope", 2000).unwrap(), None);
    let e = s
        .approve_enrollment("abc234", 2000)
        .unwrap()
        .expect("codes are case-insensitive");
    assert_eq!(e.approved_at, Some(2000));
    assert_eq!(
        s.approve_enrollment("ABC234", 2001).unwrap(),
        None,
        "approved once"
    );

    s.complete_enrollment("e1", "token", b"rev-1", 3000)
        .unwrap();
    assert_eq!(
        s.enrollment("e1").unwrap().unwrap().token.as_deref(),
        Some("token")
    );
    let d = s.devices().unwrap();
    assert_eq!(
        (d.len(), d[0].key.as_slice(), d[0].revoked_at),
        (1, &b"key-1"[..], None)
    );

    assert!(!s.is_revoked(&[b"rev-1".to_vec()]).unwrap());
    assert!(s.revoke_device(b"key-1", 4000).unwrap());
    assert!(
        s.is_revoked(&[b"other".to_vec(), b"rev-1".to_vec()])
            .unwrap()
    );
    assert!(!s.revoke_device(b"key-1", 4001).unwrap(), "revoked once");

    // Enrolling the same key again un-revokes it under its new token.
    s.create_enrollment(&pending("e2", "XYZ789", b"key-1", 5000))
        .unwrap();
    s.approve_enrollment("XYZ789", 5001).unwrap().unwrap();
    s.complete_enrollment("e2", "token-2", b"rev-2", 5002)
        .unwrap();
    assert_eq!(s.devices().unwrap().len(), 1);
    assert!(!s.is_revoked(&[b"rev-2".to_vec()]).unwrap());
    assert!(
        !s.is_revoked(&[b"rev-1".to_vec()]).unwrap(),
        "the old id is no longer recorded"
    );
}

#[test]
fn expired_enrollments_cannot_be_approved() {
    let s = Store::open_in_memory().unwrap();
    s.create_enrollment(&pending("e1", "ABC234", b"k", 0))
        .unwrap();
    assert_eq!(
        s.approve_enrollment("ABC234", ENROLLMENT_TTL_MS + 1)
            .unwrap(),
        None
    );
}
