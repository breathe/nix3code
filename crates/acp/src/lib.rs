//! ACP (Agent Client Protocol) adapter and Antigravity provider.

pub mod antigravity;
pub mod session;
pub mod wire;

pub use antigravity::AntigravityProvider;
pub use session::{AcpSession, SessionOptions};

/// The `agy` version this adapter is tested against; `nix/agents/antigravity/manifest.json` pins it.
pub const PINNED_VERSION: &str = "1.6.1";

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::antigravity;

    #[test]
    fn pin_matches_the_nix_manifest() {
        let manifest: serde_json::Value = serde_json::from_str(include_str!(
            "../../../nix/agents/antigravity/manifest.json"
        ))
        .unwrap();
        assert_eq!(manifest["version"], super::PINNED_VERSION);
    }

    #[test]
    fn child_env_strips_ambient_google_credentials_and_isolates_profile() {
        let base = vec![
            ("PATH".into(), "/usr/bin".into()),
            ("HOME".into(), "/Users/me".into()),
            ("XDG_CONFIG_HOME".into(), "/Users/me/.config".into()),
            ("GEMINI_API_KEY".into(), "leaked".into()),
            (
                "GOOGLE_APPLICATION_CREDENTIALS".into(),
                "/etc/gcp.json".into(),
            ),
            ("GEMINI_HOME".into(), "/Users/me/.gemini".into()),
        ];
        let dir = std::env::temp_dir().join("nix3code-acp-env-test");
        let env = antigravity::child_env(&base, &dir);
        let get = |k: &str| env.iter().find(|(ek, _)| ek == k).map(|(_, v)| v.as_str());
        assert_eq!(get("PATH"), Some("/usr/bin"));
        assert_eq!(get("GEMINI_API_KEY"), None);
        assert_eq!(get("GOOGLE_APPLICATION_CREDENTIALS"), None);
        assert_eq!(get("HOME"), Some(dir.to_string_lossy().as_ref()));
        assert_eq!(get("XDG_CONFIG_HOME"), None);
        assert_eq!(get("GEMINI_HOME"), Some(dir.to_string_lossy().as_ref()));
        assert_eq!(get("AGY_ACP_FORCE_FILE_STORAGE"), Some("1"));
        assert_eq!(get("AGY_CLI_DISABLE_AUTO_UPDATE"), Some("true"));
        assert!(get("SSH_CONNECTION").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_url_extracts_oauth_link() {
        assert_eq!(
            antigravity::find_url("Open this link in a browser to log in with Google:"),
            None
        );
        assert_eq!(
            antigravity::find_url("  https://accounts.google.com/o/oauth2/auth?x=1 "),
            Some("https://accounts.google.com/o/oauth2/auth?x=1")
        );
        assert!(antigravity::is_sign_in_required(&nc_agent::Error::Refused(
            "ACP error -32603: No browser is available here".into()
        )));
        assert!(!antigravity::is_sign_in_required(&nc_agent::Error::Timeout));
        let _ = Path::new("/tmp");
    }

    #[test]
    fn acp_args_always_pin_gemini_dir_and_app_data_dir() {
        let cfg = Path::new("/tmp/nix3code/accounts/a1");
        let add = vec![std::path::PathBuf::from("/tmp/extra")];
        let stdio_args: Vec<String> = antigravity::acp_args(cfg, &add, false)
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            stdio_args,
            vec![
                "acp",
                "--stdio",
                "--disable-telemetry",
                "--gemini-dir",
                "/tmp/nix3code/accounts/a1",
                "--app-data-dir",
                antigravity::APP_DATA_DIR_NAME,
                "--add-dir",
                "/tmp/extra",
            ]
        );

        let login_args: Vec<String> = antigravity::acp_args(cfg, &[], true)
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            login_args,
            vec![
                "acp",
                "--login",
                "--gemini-dir",
                "/tmp/nix3code/accounts/a1",
                "--app-data-dir",
                antigravity::APP_DATA_DIR_NAME,
            ]
        );
    }
}
