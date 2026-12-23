//! Declarative, read-only client host list (`nix3code.client.v1`), deployed by Nix
//! (`nixos-home` / home-manager) to `~/.config/nix3code/client.json` (or `NIX3CODE_CLIENT_CONFIG`).
//!
//! When present, desktop apps (macOS SwiftUI and Linux Iced) load the declared hosts directly
//! so the user never types `host:7341` manually — unpaired hosts simply show a one-click
//! **Enroll** button that displays the 6-character approval code.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::view::{DeclaredHost, DeclaredHostsView};

pub const CLIENT_CONFIG_SCHEMA: &str = "nix3code.client.v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ClientConfigFile {
    schema: String,
    #[serde(default)]
    hosts: Vec<RawDeclaredHost>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RawDeclaredHost {
    name: String,
    address: String,
}

fn default_client_config_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("NIX3CODE_CLIENT_CONFIG")
        && !p.is_empty()
    {
        return Some(PathBuf::from(p));
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".config"))
        })?;
    Some(base.join("nix3code/client.json"))
}

/// Parse and strictly validate a `nix3code.client.v1` JSON document.
pub fn parse_client_config(bytes: &[u8], source: &Path) -> Result<Vec<DeclaredHost>, String> {
    let parsed: ClientConfigFile =
        serde_json::from_slice(bytes).map_err(|e| format!("invalid {}: {e}", source.display()))?;
    if parsed.schema != CLIENT_CONFIG_SCHEMA {
        return Err(format!(
            "unsupported client config schema {:?} in {}; expected {CLIENT_CONFIG_SCHEMA}",
            parsed.schema,
            source.display()
        ));
    }
    Ok(parsed
        .hosts
        .into_iter()
        .filter(|h| !h.address.trim().is_empty())
        .map(|h| DeclaredHost {
            name: if h.name.trim().is_empty() {
                h.address.clone()
            } else {
                h.name
            },
            address: h.address,
        })
        .collect())
}

/// Load the declarative client host list from `NIX3CODE_CLIENT_CONFIG` or
/// `~/.config/nix3code/client.json`.
///
/// - File absent (and `NIX3CODE_CLIENT_CONFIG` unset): `managed: false, hosts: [], error: None`.
/// - Valid `nix3code.client.v1`: `managed: true, hosts: [...], error: None`.
/// - Explicitly named missing file or invalid JSON/schema: `managed: true, hosts: [], error: Some(...)`.
pub fn load_declared_hosts() -> DeclaredHostsView {
    let explicit = std::env::var("NIX3CODE_CLIENT_CONFIG")
        .ok()
        .filter(|s| !s.is_empty())
        .is_some();
    let Some(path) = default_client_config_path() else {
        return DeclaredHostsView {
            managed: false,
            hosts: vec![],
            error: None,
        };
    };
    if !path.exists() {
        return DeclaredHostsView {
            managed: explicit,
            hosts: vec![],
            error: explicit
                .then(|| format!("declarative client config {} not found", path.display())),
        };
    }
    match std::fs::read(&path) {
        Ok(bytes) => match parse_client_config(&bytes, &path) {
            Ok(hosts) => DeclaredHostsView {
                managed: true,
                hosts,
                error: None,
            },
            Err(err) => DeclaredHostsView {
                managed: true,
                hosts: vec![],
                error: Some(err),
            },
        },
        Err(e) => DeclaredHostsView {
            managed: true,
            hosts: vec![],
            error: Some(format!("cannot read {}: {e}", path.display())),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_client_v1_and_rejects_unknown_schema() {
        let ok = parse_client_config(
            br#"{"schema":"nix3code.client.v1","hosts":[{"name":"mac","address":"m5-max-toast:7341"},{"name":"linux","address":"max-framework:7341"}]}"#,
            Path::new("client.json"),
        )
        .unwrap();
        assert_eq!(ok.len(), 2);
        assert_eq!(ok[0].name, "mac");
        assert_eq!(ok[1].address, "max-framework:7341");

        let err = parse_client_config(
            br#"{"schema":"nix3code.client.v99","hosts":[]}"#,
            Path::new("client.json"),
        )
        .unwrap_err();
        assert!(err.contains("nix3code.client.v99"));
        assert!(err.contains(CLIENT_CONFIG_SCHEMA));
    }
}
