//! Property-based tests for ACP JSON-RPC 2.0 wire parsing and framing.

use nc_acp::wire::{self, Incoming};
use proptest::prelude::*;
use serde_json::json;

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn parse_line_never_panics_on_arbitrary_input(s in "\\PC{0,256}") {
        let _ = wire::parse_line(&s);
    }

    #[test]
    fn requests_round_trip(
        id in any::<u64>(),
        method in "[a-zA-Z0-9/_-]{1,32}",
        val in "[a-zA-Z0-9 _-]{0,32}",
    ) {
        let frame = wire::request(id, &method, json!({ "v": val }));
        let parsed = wire::parse_line(&frame.to_string()).expect("valid request");
        match parsed {
            Incoming::Request { id: got_id, method: got_method, params } => {
                prop_assert_eq!(got_id, json!(id));
                prop_assert_eq!(got_method, method);
                prop_assert_eq!(&params["v"], &json!(val));
            }
            other => prop_assert!(false, "expected Request, got {other:?}"),
        }
    }

    #[test]
    fn notifications_round_trip(
        method in "[a-zA-Z0-9/_-]{1,32}",
        val in "[a-zA-Z0-9 _-]{0,32}",
    ) {
        let frame = wire::notification(&method, json!({ "v": val }));
        let parsed = wire::parse_line(&frame.to_string()).expect("valid notification");
        match parsed {
            Incoming::Notification { method: got_method, params } => {
                prop_assert_eq!(got_method, method);
                prop_assert_eq!(&params["v"], &json!(val));
            }
            other => prop_assert!(false, "expected Notification, got {other:?}"),
        }
    }

    #[test]
    fn responses_round_trip(
        id in any::<u64>(),
        code in -50000i64..=50000i64,
        msg in "[a-zA-Z0-9 _:-]{0,40}",
    ) {
        let ok_frame = wire::response_ok(json!(id), json!({ "ok": true }));
        match wire::parse_line(&ok_frame.to_string()) {
            Some(Incoming::Response { id: got_id, result: Some(r), error: None }) => {
                prop_assert_eq!(got_id, id);
                prop_assert_eq!(&r["ok"], &json!(true));
            }
            other => prop_assert!(false, "expected ok Response, got {other:?}"),
        }

        let err_frame = wire::response_err(json!(id), code, &msg);
        match wire::parse_line(&err_frame.to_string()) {
            Some(Incoming::Response { id: got_id, error: Some(e), .. }) => {
                prop_assert_eq!(got_id, id);
                prop_assert_eq!(e.code, code);
                prop_assert_eq!(e.message, msg);
            }
            other => prop_assert!(false, "expected err Response, got {other:?}"),
        }
    }
}
