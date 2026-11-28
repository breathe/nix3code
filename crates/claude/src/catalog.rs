//! The models the pinned `claude` offers, as it listed them when the fixtures were recorded.
//!
//! The CLI reports its models in the reply to `initialize`. The recorded fixtures hold that
//! reply, and `scripts/bump-claude` re-records them, so this list follows the pin.

use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Model {
    /// What `--model` takes.
    #[serde(rename = "value")]
    pub id: String,
    #[serde(rename = "displayName")]
    pub name: String,
    #[serde(default)]
    pub description: String,
}

/// The CLI's own default choice.
pub const DEFAULT_MODEL: &str = "default";

pub fn models() -> Vec<Model> {
    include_str!("../fixtures/allow.ndjson")
        .lines()
        .filter(|l| l.contains("\"models\""))
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find_map(|v| find(&v))
        .expect("the recorded initialize reply lists models")
}

fn find(v: &Value) -> Option<Vec<Model>> {
    match v {
        Value::Object(o) => o
            .get("models")
            .and_then(|m| serde_json::from_value(m.clone()).ok())
            .or_else(|| o.values().find_map(find)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_recording_lists_models_including_the_default_and_haiku() {
        let m = models();
        assert!(m.iter().any(|m| m.id == DEFAULT_MODEL));
        assert!(m.iter().any(|m| m.id == "haiku" && !m.name.is_empty()));
    }
}
