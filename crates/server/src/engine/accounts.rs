//! Provider accounts, authorization domains, auth probes, and interactive browser sign-in.

use std::path::{Path, PathBuf};

use nc_protocol::{Event, Shell, wire::ops};

use super::{AUTH_TIMEOUT, Engine, Error, Result, new_id};

pub(super) struct MachineProfile(pub PathBuf);

impl Drop for MachineProfile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(super) struct Login {
    pub provider: std::sync::Arc<dyn nc_agent::Provider>,
    pub dir: PathBuf,
    pub profile: Option<MachineProfile>,
}

impl super::Inner {
    pub(super) fn restrict_subscriptions(&self, mut shell: Shell) -> Shell {
        if let Some(slots) = self.subscriptions.lock().unwrap().as_ref() {
            shell
                .accounts
                .retain(|a| slots.get(&a.id).is_some_and(|s| s.domain == a.domain_id));
        }
        shell
    }
}

impl Engine {
    pub(crate) fn execution_shell(&self) -> Result<Shell> {
        Ok(self.inner.restrict_subscriptions(self.shell()?))
    }

    fn import_binding(&self, account: &nc_protocol::Account) -> Result<Option<String>> {
        let bindings = self.inner.subscriptions.lock().unwrap();
        let Some(slots) = bindings.as_ref() else {
            return Ok(None);
        };
        let slot = slots
            .get(&account.id)
            .filter(|s| s.domain == account.domain_id)
            .ok_or_else(|| Error::Invalid("subscription is not allowed in this domain".into()))?;
        Ok(slot.import_workspace.clone())
    }

    pub(super) fn provider_login(&self, account: &nc_protocol::Account) -> Result<Login> {
        let provider = self.inner.provider(&account.provider)?;
        let Some(identity) = self.import_binding(account)? else {
            return Ok(Login {
                provider,
                dir: account.config_dir.clone().into(),
                profile: None,
            });
        };
        if account.domain_id.is_none()
            || *self.inner.confinement_mode.lock().unwrap() != super::ConfinementMode::Required
        {
            return Err(Error::Invalid(
                "import requires confinement and its declared domain".into(),
            ));
        }
        let slots = self.inner.subscriptions.lock().unwrap();
        let auth = slots
            .as_ref()
            .and_then(|s| s.get(&account.id))
            .filter(|s| {
                s.domain == account.domain_id && s.import_workspace.as_ref() == Some(&identity)
            })
            .and_then(|s| s.imported.as_ref())
            .ok_or_else(|| Error::Invalid("run nix3code import-codex on the server host".into()))?;
        use std::os::unix::fs::DirBuilderExt;
        let dir = self.home().join(format!("machine-login-{}", new_id()));
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let profile = MachineProfile(dir.clone());
        use std::os::unix::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join("auth.json"))?;
        serde_json::to_writer(file, auth)
            .map_err(|_| Error::Invalid("cannot stage Codex import".into()))?;
        Ok(Login {
            provider,
            dir,
            profile: Some(profile),
        })
    }

    /// Add a Claude account. Its directory defaults to `<home>/accounts/<id>`; an existing one
    /// (already signed in) can be adopted instead.
    pub fn add_account(&self, label: &str, config_dir: Option<PathBuf>) -> Result<String> {
        self.add_account_for("claude", label, config_dir, None)
    }

    /// The same, with the authorization domain the login starts in.
    pub fn add_account_in(
        &self,
        label: &str,
        config_dir: Option<PathBuf>,
        domain_id: Option<&str>,
    ) -> Result<String> {
        self.add_account_for("claude", label, config_dir, domain_id)
    }

    /// Add a provider login. `provider` is the provider kind from [`Engine::catalog`]
    /// (`"claude"`, `"antigravity"`, ...).
    pub fn add_account_for(
        &self,
        provider: &str,
        label: &str,
        config_dir: Option<PathBuf>,
        domain_id: Option<&str>,
    ) -> Result<String> {
        let prov = self.inner.provider(provider)?;
        if let Some(d) = domain_id {
            self.domain(d)?;
        }
        let label = label.trim();
        if label.is_empty() {
            return Err(Error::Invalid("a login needs a name".into()));
        }
        // A provider and a login name identify an account: "Claude (work)".
        if self
            .shell()?
            .accounts
            .iter()
            .any(|a| a.provider == prov.kind() && a.label == label)
        {
            return Err(Error::Invalid(format!(
                "a {} login named {label} already exists",
                prov.name()
            )));
        }
        let id = new_id();
        let dir = config_dir.unwrap_or_else(|| self.inner.cfg.home.join("accounts").join(&id));
        if !dir.is_absolute() {
            return Err(Error::NotFound(format!(
                "absolute directory, got {}",
                dir.display()
            )));
        }
        std::fs::create_dir_all(&dir)?;
        let mut events = vec![Event::AccountAdded {
            account_id: id.clone(),
            provider: prov.kind().to_owned(),
            label: label.to_owned(),
            config_dir: dir.to_string_lossy().into_owned(),
        }];
        if let Some(d) = domain_id {
            events.push(Event::AccountAssigned {
                account_id: id.clone(),
                domain_id: Some(d.to_owned()),
            });
        }
        self.inner.append(events)?;
        Ok(id)
    }

    fn domain(&self, id: &str) -> Result<nc_protocol::Domain> {
        self.shell()?
            .domains
            .into_iter()
            .find(|d| d.id == id)
            .ok_or_else(|| Error::NotFound(format!("domain {id}")))
    }

    /// Put a login in a domain, or take it out of every one. Its threads keep the login, and
    /// no longer run if their directory is in another domain.
    pub fn assign_account(&self, account_id: &str, domain_id: Option<&str>) -> Result<()> {
        self.account(account_id)?;
        if let Some(d) = domain_id {
            self.domain(d)?;
        }
        self.inner.append(vec![Event::AccountAssigned {
            account_id: account_id.to_owned(),
            domain_id: domain_id.map(str::to_owned),
        }])?;
        Ok(())
    }

    /// Add an authorization domain, or replace one whole.
    pub fn set_domain(
        &self,
        domain_id: Option<&str>,
        name: &str,
        roots: &[String],
        authorities: &[nc_protocol::DomainAuthority],
    ) -> Result<String> {
        let name = name.trim();
        if name.is_empty() {
            return Err(Error::Invalid("a domain needs a name".into()));
        }
        let shell = self.shell()?;
        if let Some(id) = domain_id {
            self.domain(id)?;
        }
        let others = || {
            shell
                .domains
                .iter()
                .filter(|d| Some(d.id.as_str()) != domain_id)
        };
        if others().any(|d| d.name == name) {
            return Err(Error::Invalid(format!(
                "a domain named {name} already exists"
            )));
        }
        let mut seen = Vec::new();
        for root in roots {
            let path = Path::new(root);
            if !path.is_absolute() || !path.is_dir() {
                return Err(Error::NotFound(format!("directory {root}")));
            }
            if let Some(d) = others().find(|d| d.roots.contains(root)) {
                return Err(Error::Invalid(format!(
                    "{root} already belongs to {}",
                    d.name
                )));
            }
            if !seen.contains(root) {
                seen.push(root.clone());
            }
        }
        // Whether the machine has an authority is not asked here: a domain may name one
        // before the machine is given it.
        let mut named: Vec<nc_protocol::DomainAuthority> = Vec::new();
        for authority in authorities {
            let a = nc_protocol::DomainAuthority {
                name: authority.name.trim().to_owned(),
                family: authority.family.clone(),
            };
            if a.name.is_empty() {
                return Err(Error::Invalid("an authority needs a name".into()));
            }
            if crate::domain::delivery(&a.family).is_none() {
                return Err(Error::Invalid(format!(
                    "{} is not a family of tools an authority can be for",
                    a.family
                )));
            }
            if named.iter().any(|n| n.name == a.name) {
                return Err(Error::Invalid(format!("{} is named twice", a.name)));
            }
            if named.iter().any(|n| n.family == a.family) {
                return Err(Error::Invalid(format!(
                    "two authorities are for {}; its tools take one",
                    a.family
                )));
            }
            named.push(a);
        }
        let id = domain_id.map(str::to_owned).unwrap_or_else(new_id);
        self.inner.append(vec![Event::DomainSet {
            domain_id: id.clone(),
            name: name.to_owned(),
            roots: seen,
            authorities: named,
        }])?;
        Ok(id)
    }

    /// Whether this server has each credential a domain's agents are given.
    pub fn check_domain(&self, domain_id: &str) -> Result<ops::DomainChecked> {
        Ok(crate::domain::check(
            &self.domain(domain_id)?,
            &self.inner.cfg.env,
        ))
    }

    /// A login runs only in directories of its own domain (a login in none, only in
    /// directories in none), so one party's work never runs under another's login.
    pub(super) fn same_domain<'a>(
        shell: &'a Shell,
        account: &nc_protocol::Account,
        dirs: impl Iterator<Item = &'a str>,
    ) -> Result<Option<&'a nc_protocol::Domain>> {
        let name =
            |d: Option<&str>| match d.and_then(|id| shell.domains.iter().find(|x| x.id == id)) {
                Some(d) => format!("the {} domain", d.name),
                None => "no domain".to_owned(),
            };
        let mut found = None;
        for dir in dirs {
            let domain = shell.domain_of(dir);
            if domain.map(|d| d.id.as_str()) != account.domain_id.as_deref() {
                return Err(Error::Invalid(format!(
                    "{dir} is in {}, and the login {} is in {}",
                    name(domain.map(|d| d.id.as_str())),
                    account.label,
                    name(account.domain_id.as_deref()),
                )));
            }
            found = domain;
        }
        Ok(found)
    }

    fn account(&self, id: &str) -> Result<nc_protocol::Account> {
        self.shell()?
            .accounts
            .into_iter()
            .find(|a| a.id == id)
            .ok_or_else(|| Error::NotFound(format!("account {id}")))
    }

    /// Ask the provider whether a login is signed in, and record the answer if it changed.
    pub async fn check_account(&self, id: &str) -> Result<ops::LoginState> {
        let account = self.account(id)?;
        let known = ops::LoginState {
            signed_in: account.signed_in.unwrap_or(false),
            email: account.email.clone(),
        };
        let waiting = self.import_binding(&account)?.is_some()
            && self
                .inner
                .subscriptions
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|s| s.get(id))
                .is_some_and(|s| s.imported.is_none());
        if waiting {
            if account.signed_in != Some(false) || account.email.is_some() {
                self.inner.append(vec![Event::AccountChecked {
                    account_id: id.to_owned(),
                    signed_in: false,
                    email: None,
                }])?;
            }
            return Ok(ops::LoginState {
                signed_in: false,
                email: None,
            });
        }
        let login = self.provider_login(&account)?;
        let Some(status) = login
            .provider
            .check_auth(&login.dir, &self.inner.cfg.env)
            .await
            .map_err(|e| Error::Provider(e.to_string()))?
        else {
            return Ok(known);
        };
        let state = ops::LoginState {
            signed_in: status.signed_in,
            email: status.email,
        };
        if account.signed_in != Some(state.signed_in) || account.email != state.email {
            self.inner.append(vec![Event::AccountChecked {
                account_id: id.to_owned(),
                signed_in: state.signed_in,
                email: state.email.clone(),
            }])?;
        }
        Ok(state)
    }

    /// Check every login, in the background (at start).
    pub fn check_accounts(&self) {
        let Ok(shell) = self.execution_shell() else {
            return;
        };
        for account in shell.accounts {
            let engine = self.clone();
            tokio::spawn(async move {
                if let Err(e) = engine.check_account(&account.id).await {
                    tracing::warn!(error = %e, login = %account.label, "sign-in check failed");
                }
            });
        }
    }

    /// Start the provider's sign-in for a login and return the page to open (plus an optional
    /// one-time device code for device-auth providers like Codex); see [`Engine::login_finish`].
    pub async fn login_start(&self, id: &str) -> Result<ops::LoginStarted> {
        let account = self.account(id)?;
        let prov = self.inner.provider(&account.provider)?;
        let dir = Path::new(&account.config_dir);
        if self.import_binding(&account)?.is_some() {
            return Err(Error::Invalid(
                "this slot requires a host-side Codex import".into(),
            ));
        }
        let handle = prov
            .start_login(dir, &self.inner.cfg.env)
            .await
            .map_err(|e| Error::Provider(e.to_string()))?;
        let started = ops::LoginStarted {
            url: handle.url.clone(),
            user_code: handle.user_code.clone(),
        };
        // Replacing an earlier attempt drops it, which kills its process.
        self.inner.logins.lock().await.insert(id.to_owned(), handle);
        Ok(started)
    }

    /// Finish a waiting sign-in: for paste-code providers (`user_code == None`), write `code`
    /// to stdin; for device-code providers (`user_code == Some(...)`), wait for the polling
    /// login process to complete after the user approved in their browser. Then check status.
    pub async fn login_finish(&self, id: &str, code: &str) -> Result<ops::LoginState> {
        use tokio::io::AsyncWriteExt as _;
        let login = self.inner.logins.lock().await.remove(id);
        let Some(mut login) = login else {
            return Err(Error::Invalid("no sign-in is waiting; start again".into()));
        };
        if login.user_code.is_none() {
            login
                .stdin
                .write_all(format!("{}\n", code.trim()).as_bytes())
                .await?;
            login.stdin.flush().await?;
        }
        // It exits once it has stored the credentials (or refused the code).
        if tokio::time::timeout(AUTH_TIMEOUT, login.child.wait())
            .await
            .is_err()
        {
            let _ = login.child.kill().await;
        }
        self.check_account(id).await
    }
}
