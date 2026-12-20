//! Property-based tests for `nc-claude`'s stream-json wire deserialization: additive drift
//! and malformed or unexpected lines must never panic.

use nc_claude::wire::Incoming;
use proptest::prelude::*;
use serde_json::json;

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn incoming_never_panics_on_arbitrary_lines(s in "\\PC{0,256}") {
        let _ = serde_json::from_str::<Incoming>(&s);
    }

    #[test]
    fn unknown_types_and_extra_fields_deserialize_as_other(
        ty in "[a-z_]{1,24}".prop_filter("not a known variant", |s| {
            !matches!(
                s.as_str(),
                "system"
                    | "stream_event"
                    | "assistant"
                    | "user"
                    | "result"
                    | "control_request"
                    | "control_response"
                    | "control_cancel_request"
            )
        }),
        extra_key in "[a-z_]{1,12}",
        extra_val in "[a-zA-Z0-9]{0,20}",
    ) {
        let line = json!({ "type": ty, extra_key: extra_val }).to_string();
        let parsed: Incoming = serde_json::from_str(&line).expect("unknown type is Other");
        prop_assert!(matches!(parsed, Incoming::Other));
    }
}
