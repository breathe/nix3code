//! Codex CLI (`codex app-server --stdio`) adapter and provider.

pub mod provider;
pub mod session;
pub mod wire;

pub use provider::CodexProvider;
pub use session::{CodexSession, SessionOptions};

/// The `codex` version this adapter is tested against; `nix/agents/codex/manifest.json` pins it.
pub const PINNED_VERSION: &str = "0.179.0";

#[cfg(test)]
mod tests {
    use crate::provider;

    #[test]
    fn pin_matches_the_nix_manifest() {
        let manifest: serde_json::Value =
            serde_json::from_str(include_str!("../../../nix/agents/codex/manifest.json")).unwrap();
        assert_eq!(manifest["version"], super::PINNED_VERSION);
    }

    #[test]
    fn child_env_strips_ambient_openai_credentials_and_isolates_codex_home() {
        let base = vec![
            ("PATH".into(), "/usr/bin".into()),
            ("OPENAI_API_KEY".into(), "sk-leaked".into()),
            ("CODEX_API_KEY".into(), "sk-codex-leaked".into()),
            ("CODEX_ACCESS_TOKEN".into(), "tok-leaked".into()),
            ("CODEX_HOME".into(), "/Users/me/.codex".into()),
        ];
        let dir = std::env::temp_dir().join("nix3code-codex-env-test");
        let env = provider::child_env(&base, &dir);
        let get = |k: &str| env.iter().find(|(ek, _)| ek == k).map(|(_, v)| v.as_str());
        assert_eq!(get("PATH"), Some("/usr/bin"));
        assert_eq!(get("OPENAI_API_KEY"), None);
        assert_eq!(get("CODEX_API_KEY"), None);
        assert_eq!(get("CODEX_ACCESS_TOKEN"), None);
        assert_eq!(get("CODEX_HOME"), Some(dir.to_string_lossy().as_ref()));
        assert!(get("TMPDIR").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_url_extracts_signin_link() {
        assert_eq!(provider::find_url("Enter code ABCD-1234"), None);
        assert_eq!(
            provider::find_url("Open (https://auth.openai.com/codex/device) in your browser"),
            Some("https://auth.openai.com/codex/device")
        );
    }
}
