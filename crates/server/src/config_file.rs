//! Declarative, read-only server configuration (`nix3code.server.v1`), typically emitted by
//! Nix (`nixos-home` / home-manager) into `/nix/store` or `~/.config/nix3code/server.json`.
//!
//! When active, the server reconciles its declared domains, fresh isolated account slots, and
//! seed projects on startup and marks Settings read-only (`CatalogReply.managed = true`) so
//! neither accidental UI edits nor agents can widen domains or alter account assignments.
//! Interactive provider sign-in (`account.login.*`) and device enrollment remain dynamic.

use std::path::{Path, PathBuf};

use nc_protocol::DomainAuthority;
use serde::{Deserialize, Serialize};

use crate::engine::{Engine, Error, Result};

pub const SERVER_CONFIG_SCHEMA: &str = "nix3code.server.v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclaredDomain {
    pub name: String,
    #[serde(default)]
    pub roots: Vec<String>,
    #[serde(default)]
    pub authorities: Vec<DomainAuthority>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeclaredAccount {
    pub provider: String,
    pub label: String,
    #[serde(default)]
    pub domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import_workspace: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclaredProject {
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerConfigFile {
    pub schema: String,
    #[serde(default)]
    pub domains: Vec<DeclaredDomain>,
    #[serde(default)]
    pub accounts: Vec<DeclaredAccount>,
    #[serde(default)]
    pub projects: Vec<DeclaredProject>,
}

fn env_nonempty<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
    env.iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
        .filter(|v| !v.is_empty())
}

/// Default location for the declarative server config when `--config` and `NIX3CODE_CONFIG`
/// are not explicitly set: `$XDG_CONFIG_HOME/nix3code/server.json` or
/// `$HOME/.config/nix3code/server.json`.
pub fn default_server_config_path(env: &[(String, String)]) -> Option<PathBuf> {
    let base = env_nonempty(env, "XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| env_nonempty(env, "HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("nix3code/server.json"))
}

/// Parse and strictly validate a `nix3code.server.v1` JSON document.
pub fn parse_server_config(bytes: &[u8], source: &Path) -> Result<ServerConfigFile> {
    let cfg: ServerConfigFile = serde_json::from_slice(bytes)
        .map_err(|e| Error::Invalid(format!("invalid {}: {e}", source.display())))?;
    if cfg.schema != SERVER_CONFIG_SCHEMA {
        return Err(Error::Invalid(format!(
            "unsupported server config schema {:?} in {}; expected {SERVER_CONFIG_SCHEMA}",
            cfg.schema,
            source.display()
        )));
    }
    Ok(cfg)
}

/// Load a declarative server config if explicitly specified (`explicit` or `NIX3CODE_CONFIG`)
/// or if the default `~/.config/nix3code/server.json` exists on disk.
/// An explicitly named file that does not exist or any file that fails validation is an error.
pub fn load_server_config(
    explicit: Option<&Path>,
    env: &[(String, String)],
) -> Result<Option<(PathBuf, ServerConfigFile)>> {
    if let Some(path) = explicit {
        let bytes = std::fs::read(path)
            .map_err(|e| Error::Invalid(format!("cannot read {}: {e}", path.display())))?;
        return Ok(Some((
            path.to_path_buf(),
            parse_server_config(&bytes, path)?,
        )));
    }
    if let Some(env_path) = env_nonempty(env, "NIX3CODE_CONFIG") {
        let path = PathBuf::from(env_path);
        let bytes = std::fs::read(&path)
            .map_err(|e| Error::Invalid(format!("cannot read {}: {e}", path.display())))?;
        return Ok(Some((path.clone(), parse_server_config(&bytes, &path)?)));
    }
    if let Some(default_path) = default_server_config_path(env)
        && default_path.exists()
    {
        let bytes = std::fs::read(&default_path)
            .map_err(|e| Error::Invalid(format!("cannot read {}: {e}", default_path.display())))?;
        return Ok(Some((
            default_path.clone(),
            parse_server_config(&bytes, &default_path)?,
        )));
    }
    Ok(None)
}

/// Runtime allowlist. Keep historical logins in the store for their transcripts.
pub(crate) struct Subscription {
    pub imported: Option<serde_json::Value>,
    pub domain: Option<String>,
    pub import_workspace: Option<String>,
}

impl Engine {
    /// Reconcile the store against a declarative `nix3code.server.v1` config and switch
    /// Settings into read-only managed mode (`CatalogReply.managed = true`).
    pub fn apply_declarative_config(&self, cfg: &ServerConfigFile) -> Result<()> {
        if cfg.schema != SERVER_CONFIG_SCHEMA {
            return Err(Error::Invalid(format!(
                "unsupported server config schema {:?}; expected {SERVER_CONFIG_SCHEMA}",
                cfg.schema
            )));
        }

        let mut workspaces = std::collections::HashSet::new();
        let mut labels = std::collections::HashSet::new();
        for a in &cfg.accounts {
            if !labels.insert((&a.provider, a.label.trim())) || a.label.trim() != a.label {
                return Err(Error::Invalid(
                    "duplicate or noncanonical account label".into(),
                ));
            }
            if let Some(identity) = &a.import_workspace
                && (a.domain.is_none()
                    || a.provider != "codex"
                    || identity.trim().is_empty()
                    || !workspaces.insert(identity))
            {
                return Err(Error::Invalid(
                    "Codex imports require a named domain and unique workspace ID".into(),
                ));
            }
        }
        let mut bindings = std::collections::HashMap::new();
        // 1. Reconcile domains (creating or updating by name).
        let mut domain_ids: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        {
            let shell = self.shell()?;
            for d in &cfg.domains {
                let existing = shell.domains.iter().find(|x| x.name == d.name);
                let existing_id = existing.map(|x| x.id.as_str());
                let unchanged =
                    existing.is_some_and(|x| x.roots == d.roots && x.authorities == d.authorities);
                let id = if unchanged {
                    existing.unwrap().id.clone()
                } else {
                    self.set_domain(existing_id, &d.name, &d.roots, &d.authorities)?
                };
                domain_ids.insert(d.name.clone(), id);
            }
        }

        // 2. Reconcile fresh isolated account slots by `(provider, label)` and domain binding.
        {
            let shell = self.shell()?;
            for a in &cfg.accounts {
                let want_domain_id = match &a.domain {
                    Some(name) => Some(
                        domain_ids
                            .get(name)
                            .cloned()
                            .or_else(|| {
                                shell
                                    .domains
                                    .iter()
                                    .find(|d| d.name == *name)
                                    .map(|d| d.id.clone())
                            })
                            .ok_or_else(|| {
                                Error::Invalid(format!(
                                    "declared account {} ({}) references unknown domain {:?}",
                                    a.provider, a.label, name
                                ))
                            })?,
                    ),
                    None => None,
                };

                let id = if let Some(existing) = shell
                    .accounts
                    .iter()
                    .find(|x| x.provider == a.provider && x.label == a.label)
                {
                    if existing.domain_id != want_domain_id {
                        self.assign_account(&existing.id, want_domain_id.as_deref())?;
                    }
                    existing.id.clone()
                } else {
                    self.add_account_for(&a.provider, &a.label, None, want_domain_id.as_deref())?
                };
                bindings.insert(
                    id,
                    Subscription {
                        imported: None,
                        domain: want_domain_id,
                        import_workspace: a.import_workspace.clone(),
                    },
                );
            }
        }

        // 3. Reconcile seed projects (skip missing directories cleanly so shared configs work
        //    across machines that only have a subset of repositories cloned).
        {
            let shell = self.shell()?;
            for p in &cfg.projects {
                if shell.projects.iter().any(|x| x.path == p.path) {
                    continue;
                }
                let path = Path::new(&p.path);
                if path.is_dir() {
                    self.add_project(path, &p.name)?;
                } else {
                    tracing::warn!(
                        project = %p.name,
                        path = %p.path,
                        "declared project directory does not exist on this host; skipping"
                    );
                }
            }
        }

        *self.inner.subscriptions.lock().unwrap() = Some(bindings);
        self.set_managed(true);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!("nc-cfg-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn retired_machine_login_is_never_silently_reinterpreted() {
        assert!(parse_server_config(br#"{"schema":"nix3code.server.v1","accounts":[{"provider":"codex","label":"old","machine_login":"workspace"}]}"#,Path::new("server.json")).is_err());
    }

    #[tokio::test]
    async fn codex_import_is_bound_to_a_workspace_and_lost_on_restart() {
        let tmp = Scratch::new();
        let config: ServerConfigFile = serde_json::from_value(serde_json::json!({
            "schema":"nix3code.server.v1","domains":[{"name":"oss","roots":[tmp.0]}],
            "accounts":[{"provider":"codex","label":"temp","domain":"oss","import_workspace":"one"}]
        }))
        .unwrap();
        let open = || {
            let e = Engine::open_with_providers(
                crate::Config {
                    home: tmp.0.join("home"),
                    claude: "false".into(),
                    git: "git".into(),
                    env: vec![],
                    permission_mode: "default".into(),
                    interrupt_grace: Duration::from_secs(1),
                },
                vec![Arc::new(nc_codex::CodexProvider::new("false".into()))],
            )
            .unwrap();
            e.apply_declarative_config(&config).unwrap();
            e
        };
        let e = open();
        let a = e.shell().unwrap().accounts.remove(0);
        let login = serde_json::json!({"auth_mode":"chatgpt","tokens":{"account_id":"one","access_token":"access","id_token":"id","refresh_token":"secret"}});
        let watcher = e.watch_imports().unwrap();
        crate::import::handoff(e.home(), &a.id, a.domain_id.as_ref().unwrap(), login)
            .await
            .unwrap();
        watcher.abort();
        watcher.await.ok();
        let imported = |e: &Engine| {
            e.inner.subscriptions.lock().unwrap().as_ref().unwrap()[&a.id]
                .imported
                .clone()
        };
        assert_eq!(imported(&e).unwrap()["tokens"]["refresh_token"], "");
        assert!(
            e.home()
                .join("imports")
                .read_dir()
                .unwrap()
                .next()
                .is_none()
        );
        e.shutdown().await;
        drop(e);
        let restarted = open();
        assert!(imported(&restarted).is_none());
        assert!(!restarted.check_account(&a.id).await.unwrap().signed_in);
        restarted.shutdown().await;
    }

    #[test]
    fn parse_rejects_unknown_schema() {
        let err = parse_server_config(
            br#"{"schema":"nix3code.server.v99"}"#,
            Path::new("server.json"),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("nix3code.server.v99"));
        assert!(err.contains(SERVER_CONFIG_SCHEMA));
    }

    #[tokio::test]
    async fn declarative_config_reconciles_idempotently_and_marks_managed() {
        let tmp = Scratch::new();
        let oss_root = tmp.0.join("oss");
        let repo = oss_root.join("nix-code");
        std::fs::create_dir_all(&repo).unwrap();

        let cfg_file = tmp.0.join("server.json");
        std::fs::write(
            &cfg_file,
            serde_json::json!({
                "schema": "nix3code.server.v1",
                "domains": [{
                    "name": "oss",
                    "roots": [oss_root.to_string_lossy()],
                    "authorities": [{ "name": "oss-git", "family": "git" }]
                }],
                "accounts": [
                    { "provider": "claude", "label": "personal", "domain": "oss" }
                ],
                "projects": [
                    { "name": "nix-code", "path": repo.to_string_lossy() },
                    { "name": "not-cloned", "path": tmp.0.join("missing").to_string_lossy() }
                ]
            })
            .to_string(),
        )
        .unwrap();

        let (_, parsed) = load_server_config(Some(&cfg_file), &[]).unwrap().unwrap();
        let engine_cfg = crate::Config {
            home: tmp.0.join("home"),
            claude: PathBuf::from("/usr/bin/false"),
            git: PathBuf::from("git"),
            env: vec![("HOME".into(), tmp.0.to_string_lossy().into_owned())],
            permission_mode: "default".into(),
            interrupt_grace: Duration::from_secs(1),
        };
        let engine = Engine::open(engine_cfg, Arc::new(crate::ProcessLauncher)).unwrap();
        assert!(!engine.catalog().managed);

        engine.apply_declarative_config(&parsed).unwrap();
        assert!(engine.catalog().managed);
        let shell1 = engine.shell().unwrap();
        assert_eq!(shell1.domains.len(), 1);
        assert_eq!(shell1.domains[0].name, "oss");
        assert_eq!(shell1.accounts.len(), 1);
        assert_eq!(shell1.accounts[0].label, "personal");
        assert_eq!(
            shell1.accounts[0].domain_id.as_deref(),
            Some(shell1.domains[0].id.as_str())
        );
        assert_eq!(shell1.projects.len(), 1);
        assert_eq!(shell1.projects[0].name, "nix-code");

        // Re-applying is a complete no-op (no duplicate events or accounts).
        let seq_before = shell1.seq;
        engine.apply_declarative_config(&parsed).unwrap();
        let shell2 = engine.shell().unwrap();
        assert_eq!(shell2.seq, seq_before);
        let mut config = parsed.clone();
        config.accounts[0].import_workspace = Some("system".into());
        assert!(engine.apply_declarative_config(&config).is_err());
        config.accounts[0].provider = "codex".into();
        config.accounts[0].domain = None;
        assert!(engine.apply_declarative_config(&config).is_err());
        config.accounts[0].domain = Some("oss".into());
        let mut duplicate = config.accounts[0].clone();
        duplicate.label = "duplicate".into();
        config.accounts.push(duplicate);
        assert!(engine.apply_declarative_config(&config).is_err());
        config.accounts.clear();
        engine.apply_declarative_config(&config).unwrap();
        assert!(engine.execution_shell().unwrap().accounts.is_empty());
        assert!(
            engine
                .create_thread(
                    &shell1.projects[0].id,
                    &shell1.accounts[0].id,
                    "removed",
                    "haiku"
                )
                .is_err()
        );
        assert_eq!(engine.shell().unwrap().accounts.len(), 1);
        engine.apply_declarative_config(&parsed).unwrap();
        assert_eq!(
            engine.execution_shell().unwrap().accounts[0].id,
            shell1.accounts[0].id
        );
    }
}
