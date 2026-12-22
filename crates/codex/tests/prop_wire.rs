//! Property-based tests for `nc-codex` JSON-RPC wire framing.

use nc_codex::wire::{self, Incoming};
use proptest::prelude::*;
use serde_json::{Value, json};

proptest! {
    #[test]
    fn parse_line_never_panics_on_arbitrary_input(line in ".*") {
        let _ = wire::parse_line(&line);
    }

    #[test]
    fn requests_round_trip(id in any::<u64>(), method in "[a-zA-Z0-9/_-]{1,32}", text in ".*") {
        let frame = wire::request(id, &method, json!({ "text": text }));
        let parsed = wire::parse_line(&frame.to_string()).expect("valid request");
        match parsed {
            Incoming::Request { id: got_id, method: got_method, params } => {
                prop_assert_eq!(got_id, json!(id));
                prop_assert_eq!(got_method, method);
                prop_assert_eq!(params["text"].as_str(), Some(text.as_str()));
            }
            other => prop_assert!(false, "expected Request, got {other:?}"),
        }
    }

    #[test]
    fn notifications_round_trip_with_or_without_jsonrpc(
        method in "[a-zA-Z0-9/_-]{1,32}",
        delta in ".*",
        include_jsonrpc in any::<bool>(),
    ) {
        let frame = if include_jsonrpc {
            wire::notification(&method, json!({ "delta": delta }))
        } else {
            json!({ "method": method, "params": { "delta": delta } })
        };
        let parsed = wire::parse_line(&frame.to_string()).expect("valid notification");
        match parsed {
            Incoming::Notification { method: got_method, params } => {
                prop_assert_eq!(got_method, method);
                prop_assert_eq!(params["delta"].as_str(), Some(delta.as_str()));
            }
            other => prop_assert!(false, "expected Notification, got {other:?}"),
        }
    }

    #[test]
    fn responses_round_trip(id in any::<u64>(), is_err in any::<bool>(), msg in ".*") {
        let frame: Value = if is_err {
            wire::response_err(json!(id), -32000, &msg)
        } else {
            wire::response_ok(json!(id), json!({ "msg": msg }))
        };
        let parsed = wire::parse_line(&frame.to_string()).expect("valid response");
        match parsed {
            Incoming::Response { id: got_id, result, error } => {
                prop_assert_eq!(got_id, id);
                if is_err {
                    prop_assert_eq!(error.unwrap().message, msg);
                } else {
                    prop_assert!(error.is_none());
                    let val = result.unwrap();
                    prop_assert_eq!(val["msg"].as_str(), Some(msg.as_str()));
                }
            }
            other => prop_assert!(false, "expected Response, got {other:?}"),
        }
    }
}
