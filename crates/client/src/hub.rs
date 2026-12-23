//! Multi-host client coordinator shared by every native app: manages enrollment with any
//! number of servers, merges their shells and catalogs into one set of [`crate::view`] records,
//! routes thread and host commands to the right server, and emits coalesced [`HubChange`]s.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use nc_protocol::wire::ops;
use tokio::sync::mpsc;

use crate::view::{
    AuthorityView, ConnectionView, DirListingView, DomainCheckView, FileDiffView, FileReadView,
    HostView, NewThread, SharedThreadView, ShellView, TerminalInfoView, TerminalView, ThreadView,
    catalog_view, dir_listing_view, domain_check_view, file_diff_view, file_read_view, shell_view,
    terminal_info_view, terminal_view,
};
use crate::{Client, Connection, DeviceKey, Enrollment, Error, Result};

/// Something the app should re-read from [`Hub`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubChange {
    /// The list of hosts, a host's connection, or what a host can run.
    Hosts,
    Shell,
    Thread {
        id: String,
    },
    Terminal {
        id: String,
    },
}

/// One server this device is enrolled with.
struct Host {
    /// The name of its directory under `hosts/`.
    id: String,
    client: Client,
    /// What the server said it can run, fetched each time the connection comes up.
    catalog: Mutex<Option<ops::CatalogReply>>,
}

impl Host {
    fn address(&self) -> String {
        self.client.server().unwrap_or_default()
    }

    /// What the server calls itself, or its address until it has said.
    fn name(&self) -> String {
        match &*self.catalog.lock().unwrap() {
            Some(c) => c.host.clone(),
            None => {
                let address = self.address();
                address
                    .rsplit_once(':')
                    .map_or(address.clone(), |(h, _)| h.to_owned())
            }
        }
    }
}

/// Every host this device is enrolled with, exposed as one unified set of views and commands.
pub struct Hub {
    dir: PathBuf,
    key: Arc<dyn DeviceKey>,
    hosts: Mutex<Vec<Arc<Host>>>,
    tx: mpsc::UnboundedSender<HubChange>,
    rx: Mutex<Option<mpsc::UnboundedReceiver<HubChange>>>,
}

impl Hub {
    /// Load every enrolled host under `state_dir/hosts/`, migrating legacy single-host
    /// `client.json` files automatically. Must be called inside a tokio runtime.
    pub fn new(state_dir: PathBuf, key: Arc<dyn DeviceKey>) -> Arc<Hub> {
        let hosts_dir = state_dir.join("hosts");
        let _ = std::fs::create_dir_all(&hosts_dir);
        // Before there were several hosts, the one host's file sat in `state_dir` itself.
        if state_dir.join("client.json").exists() {
            let first = hosts_dir.join("first");
            let _ = std::fs::create_dir_all(&first);
            let _ = std::fs::rename(state_dir.join("client.json"), first.join("client.json"));
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let hub = Arc::new(Hub {
            dir: state_dir,
            key,
            hosts: Mutex::default(),
            tx,
            rx: Mutex::new(Some(rx)),
        });
        let mut ids: Vec<String> = std::fs::read_dir(&hosts_dir)
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .collect();
        ids.sort();
        for id in ids {
            let client = Client::new(hosts_dir.join(&id), hub.key.clone());
            if client.enrolled() {
                hub.adopt(Arc::new(Host {
                    id,
                    client,
                    catalog: Mutex::default(),
                }));
            } else {
                // An enrollment that was never approved.
                let _ = std::fs::remove_dir_all(hosts_dir.join(&id));
            }
        }
        hub
    }

    fn host(&self, id: &str) -> Result<Arc<Host>> {
        self.hosts
            .lock()
            .unwrap()
            .iter()
            .find(|h| h.id == id)
            .cloned()
            .ok_or_else(|| Error::Io("no such host".into()))
    }

    /// The host a thread lives on.
    fn host_of(&self, thread_id: &str) -> Result<Arc<Host>> {
        self.hosts
            .lock()
            .unwrap()
            .iter()
            .find(|h| {
                h.client
                    .shell()
                    .is_some_and(|s| s.threads.iter().any(|t| t.id == thread_id))
            })
            .cloned()
            .ok_or_else(|| Error::Io("no such thread".into()))
    }

    /// Connect to an enrolled host and forward its changes.
    fn adopt(&self, host: Arc<Host>) {
        host.client.start();
        if let Some(mut changes) = host.client.changes() {
            let tx = self.tx.clone();
            // Weak, so forgetting the host lets it go.
            let h = Arc::downgrade(&host);
            tokio::spawn(async move {
                while let Some(change) = changes.recv().await {
                    let Some(h) = h.upgrade() else { return };
                    let out = match change {
                        crate::Change::Shell => HubChange::Shell,
                        crate::Change::Thread(id) => HubChange::Thread { id },
                        crate::Change::Terminal(id) => HubChange::Terminal { id },
                        crate::Change::Connection => {
                            if h.client.connection().0 == Connection::Online
                                && let Ok(catalog) = h.client.catalog().await
                            {
                                *h.catalog.lock().unwrap() = Some(catalog);
                                // Names in the shell come from the catalog.
                                let _ = tx.send(HubChange::Shell);
                            }
                            HubChange::Hosts
                        }
                    };
                    if tx.send(out).is_err() {
                        return;
                    }
                }
            });
        }
        self.hosts.lock().unwrap().push(host);
        let _ = self.tx.send(HubChange::Hosts);
    }

    /// Stop talking to a host and delete this device's token for it. The server still lists
    /// the device until it is revoked there (`nix3code devices revoke`).
    pub fn forget_host(&self, host_id: &str) {
        let host = {
            let mut hosts = self.hosts.lock().unwrap();
            let Some(i) = hosts.iter().position(|h| h.id == host_id) else {
                return;
            };
            hosts.remove(i)
        };
        host.client.stop();
        let _ = std::fs::remove_dir_all(self.dir.join("hosts").join(&host.id));
        let _ = self.tx.send(HubChange::Hosts);
        let _ = self.tx.send(HubChange::Shell);
    }

    /// Declarative host list loaded from `~/.config/nix3code/client.json` (`nix3code.client.v1`).
    pub fn declared_hosts(&self) -> crate::view::DeclaredHostsView {
        crate::config_file::load_declared_hosts()
    }

    /// The hosts this device is enrolled with, in the order they were added.
    pub fn hosts(&self) -> Vec<HostView> {
        self.hosts
            .lock()
            .unwrap()
            .iter()
            .map(|h| {
                let (state, message) = h.client.connection();
                HostView {
                    id: h.id.clone(),
                    name: h.name(),
                    address: h.address(),
                    connection: ConnectionView {
                        state: state.into(),
                        message,
                    },
                    catalog: h.catalog.lock().unwrap().as_ref().map(catalog_view),
                }
            })
            .collect()
    }

    /// Start enrolling with the server at `server` (`host:port`). Show the code, then `wait`.
    pub async fn enroll(self: &Arc<Self>, server: &str, label: &str) -> Result<PendingEnrollment> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        // The clock alone isn't unique: two enrollments can start in the same tick.
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let id = format!("{nanos:x}-{n}");
        let dir = self.dir.join("hosts").join(&id);
        let client = Client::new(dir.clone(), self.key.clone());
        let enrollment = match client.enroll(server, label).await {
            Ok(e) => e,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(e);
            }
        };
        Ok(PendingEnrollment {
            code: enrollment.code().to_owned(),
            enrollment: Mutex::new(Some(enrollment)),
            hub: self.clone(),
            host: Arc::new(Host {
                id,
                client,
                catalog: Mutex::default(),
            }),
        })
    }

    /// The stream of changes; there is one, for the app's main loop.
    pub fn changes(&self) -> Option<mpsc::UnboundedReceiver<HubChange>> {
        self.rx.lock().unwrap().take()
    }

    /// Every host's threads, logins and projects together. `None` until a host has answered.
    pub fn shell(&self) -> Option<ShellView> {
        let hosts = self.hosts.lock().unwrap();
        let mut out: Option<ShellView> = None;
        for h in hosts.iter() {
            let Some(shell) = h.client.shell() else {
                continue;
            };
            let catalog = h.catalog.lock().unwrap().clone();
            let part = shell_view(&shell, &h.id, &h.name(), catalog.as_ref());
            match &mut out {
                None => out = Some(part),
                Some(all) => {
                    all.projects.extend(part.projects);
                    all.accounts.extend(part.accounts);
                    all.domains.extend(part.domains);
                    all.threads.extend(part.threads);
                }
            }
        }
        if let Some(all) = &mut out {
            all.threads
                .sort_by_key(|t| (std::cmp::Reverse(t.pinned), std::cmp::Reverse(t.updated_at)));
        }
        out
    }

    /// Shared zero-copy thread view backed by per-item caching (used by native Rust clients).
    pub fn thread_shared(&self, id: &str) -> Option<SharedThreadView> {
        let h = self.host_of(id).ok()?;
        let catalog = h.catalog.lock().unwrap().clone();
        h.client
            .thread_shared(id, &h.id, &h.name(), catalog.as_ref())
    }

    pub fn thread(&self, id: &str) -> Option<ThreadView> {
        self.thread_shared(id).map(|v| v.to_thread_view())
    }

    pub async fn open_thread(&self, id: &str) -> Result<()> {
        let c = self.host_of(id)?.client.clone();
        c.open_thread(id).await
    }

    pub async fn close_thread(&self, id: &str) {
        if let Ok(h) = self.host_of(id) {
            h.client.close_thread(id).await;
        }
    }

    pub async fn list_dir(&self, host_id: &str, path: Option<&str>) -> Result<DirListingView> {
        let c = self.host(host_id)?.client.clone();
        Ok(dir_listing_view(c.list_dir(path).await?))
    }

    pub async fn search_files(
        &self,
        host_id: &str,
        path: &str,
        query: &str,
        limit: Option<u32>,
    ) -> Result<Vec<String>> {
        let c = self.host(host_id)?.client.clone();
        Ok(c.search_files(path, query, limit).await?.files)
    }

    pub async fn read_file(
        &self,
        host_id: &str,
        path: &str,
        start_line: Option<u32>,
        end_line: Option<u32>,
    ) -> Result<FileReadView> {
        let c = self.host(host_id)?.client.clone();
        Ok(file_read_view(
            c.read_file(path, start_line, end_line).await?,
        ))
    }

    pub async fn add_account(
        &self,
        host_id: &str,
        provider: &str,
        label: &str,
        config_dir: Option<&str>,
    ) -> Result<String> {
        let c = self.host(host_id)?.client.clone();
        c.add_account_for(provider, label, config_dir).await
    }

    pub async fn assign_account(
        &self,
        host_id: &str,
        account_id: &str,
        domain_id: Option<&str>,
    ) -> Result<()> {
        let c = self.host(host_id)?.client.clone();
        c.assign_account(account_id, domain_id).await
    }

    pub async fn set_domain(
        &self,
        host_id: &str,
        domain_id: Option<&str>,
        name: &str,
        roots: &[String],
        authorities: &[AuthorityView],
    ) -> Result<String> {
        let c = self.host(host_id)?.client.clone();
        let authorities: Vec<nc_protocol::DomainAuthority> = authorities
            .iter()
            .map(|a| nc_protocol::DomainAuthority {
                name: a.name.clone(),
                family: a.family.clone(),
            })
            .collect();
        c.set_domain(domain_id, name, roots, &authorities).await
    }

    pub async fn check_domain(&self, host_id: &str, domain_id: &str) -> Result<DomainCheckView> {
        let c = self.host(host_id)?.client.clone();
        Ok(domain_check_view(c.check_domain(domain_id).await?))
    }

    pub async fn start_sign_in(
        &self,
        host_id: &str,
        account_id: &str,
    ) -> Result<crate::view::LoginChallenge> {
        let c = self.host(host_id)?.client.clone();
        let started = c.login_start(account_id).await?;
        Ok(crate::view::LoginChallenge {
            url: started.url,
            user_code: started.user_code,
        })
    }

    pub async fn finish_sign_in(
        &self,
        host_id: &str,
        account_id: &str,
        code: &str,
    ) -> Result<bool> {
        let c = self.host(host_id)?.client.clone();
        Ok(c.login_finish(account_id, code).await?.signed_in)
    }

    pub async fn start_thread(&self, new: &NewThread) -> Result<String> {
        let c = self.host(&new.host_id)?.client.clone();
        let mode = (!new.permission_mode.is_empty()).then_some(new.permission_mode.as_str());
        Ok(c.start_thread(
            &new.path,
            &new.add_dirs,
            &new.account_id,
            &new.model,
            &new.text,
            new.worktree,
            mode,
        )
        .await?
        .thread_id)
    }

    pub async fn set_thread_mode(&self, thread_id: &str, permission_mode: &str) -> Result<()> {
        let c = self.host_of(thread_id)?.client.clone();
        c.set_thread_mode(thread_id, permission_mode).await
    }

    pub async fn turn_diff(&self, thread_id: &str, turn_id: &str) -> Result<Vec<FileDiffView>> {
        let c = self.host_of(thread_id)?.client.clone();
        let d = c.turn_diff(thread_id, turn_id).await?;
        Ok(d.files.into_iter().map(file_diff_view).collect())
    }

    pub async fn rollback_turn(
        &self,
        thread_id: &str,
        turn_id: &str,
        to_before: bool,
    ) -> Result<()> {
        let c = self.host_of(thread_id)?.client.clone();
        c.rollback_turn(thread_id, turn_id, to_before).await
    }

    pub async fn rename_thread(&self, thread_id: &str, title: &str) -> Result<()> {
        let c = self.host_of(thread_id)?.client.clone();
        c.rename_thread(thread_id, title).await
    }

    pub async fn pin_thread(&self, thread_id: &str, pinned: bool) -> Result<()> {
        let c = self.host_of(thread_id)?.client.clone();
        c.pin_thread(thread_id, pinned).await
    }

    pub async fn archive_thread(&self, thread_id: &str, archived: bool) -> Result<()> {
        let c = self.host_of(thread_id)?.client.clone();
        c.archive_thread(thread_id, archived).await
    }

    pub async fn delete_thread(&self, thread_id: &str) -> Result<()> {
        let c = self.host_of(thread_id)?.client.clone();
        c.delete_thread(thread_id).await
    }

    pub async fn send(&self, thread_id: &str, text: &str) -> Result<String> {
        let c = self.host_of(thread_id)?.client.clone();
        c.send(thread_id, text).await
    }

    pub async fn send_with_attachments(
        &self,
        thread_id: &str,
        text: &str,
        attachments: &[crate::view::AttachmentInput],
    ) -> Result<String> {
        let c = self.host_of(thread_id)?.client.clone();
        let wire: Vec<nc_protocol::wire::ops::Attachment> = attachments
            .iter()
            .map(|a| nc_protocol::wire::ops::Attachment {
                name: a.name.clone(),
                mime_type: a.mime_type.clone(),
                data_b64: a.data_b64.clone(),
            })
            .collect();
        c.send_with_attachments(thread_id, text, &wire).await
    }

    pub async fn steer(&self, thread_id: &str, text: &str) -> Result<String> {
        let c = self.host_of(thread_id)?.client.clone();
        c.steer(thread_id, text).await
    }

    pub async fn steer_with_attachments(
        &self,
        thread_id: &str,
        text: &str,
        attachments: &[crate::view::AttachmentInput],
    ) -> Result<String> {
        let c = self.host_of(thread_id)?.client.clone();
        let wire: Vec<nc_protocol::wire::ops::Attachment> = attachments
            .iter()
            .map(|a| nc_protocol::wire::ops::Attachment {
                name: a.name.clone(),
                mime_type: a.mime_type.clone(),
                data_b64: a.data_b64.clone(),
            })
            .collect();
        c.steer_with_attachments(thread_id, text, &wire).await
    }

    pub async fn override_guardian_denial(&self, thread_id: &str, item_id: &str) -> Result<()> {
        let c = self.host_of(thread_id)?.client.clone();
        c.override_guardian_denial(thread_id, item_id).await
    }

    pub async fn edit_queued(&self, thread_id: &str, message_id: &str, text: &str) -> Result<()> {
        let c = self.host_of(thread_id)?.client.clone();
        c.edit_queued(thread_id, message_id, text).await
    }

    pub async fn move_queued(&self, thread_id: &str, message_id: &str, index: u32) -> Result<()> {
        let c = self.host_of(thread_id)?.client.clone();
        c.move_queued(thread_id, message_id, index).await
    }

    pub async fn unqueue(&self, thread_id: &str, message_id: &str) -> Result<()> {
        let c = self.host_of(thread_id)?.client.clone();
        c.unqueue(thread_id, message_id).await
    }

    pub async fn interrupt(&self, thread_id: &str) -> Result<()> {
        let c = self.host_of(thread_id)?.client.clone();
        c.interrupt(thread_id).await
    }

    pub async fn respond(&self, thread_id: &str, request_id: &str, allow: bool) -> Result<()> {
        let c = self.host_of(thread_id)?.client.clone();
        c.respond(thread_id, request_id, allow).await
    }

    /// Answer an `AskUserQuestion` permission request by merging `answers` into the original
    /// tool input and allowing it.
    pub async fn respond_questions(
        &self,
        thread_id: &str,
        request_id: &str,
        answers: HashMap<String, String>,
    ) -> Result<()> {
        let c = self.host_of(thread_id)?.client.clone();
        let mut updated = c
            .thread(thread_id)
            .and_then(|d| {
                d.requests
                    .into_iter()
                    .find(|r| r.id == request_id)
                    .map(|r| r.input)
            })
            .unwrap_or_else(|| serde_json::json!({}));
        if let Some(obj) = updated.as_object_mut() {
            obj.insert(
                "answers".into(),
                serde_json::to_value(answers).unwrap_or_default(),
            );
        }
        c.respond_with(thread_id, request_id, true, Some(updated), None, false)
            .await
    }

    /// Answer an in-memory `RequestSecret` prompt (when `secret` is `Some`, delivers it directly
    /// to the waiting MCP call without persisting it; when `None`, declines the request).
    pub async fn respond_secret(
        &self,
        thread_id: &str,
        request_id: &str,
        secret: Option<&str>,
    ) -> Result<()> {
        let c = self.host_of(thread_id)?.client.clone();
        match secret {
            Some(value) => {
                c.respond_with(
                    thread_id,
                    request_id,
                    true,
                    Some(serde_json::json!({ "secret": value })),
                    None,
                    false,
                )
                .await
            }
            None => {
                c.respond_with(
                    thread_id,
                    request_id,
                    false,
                    None,
                    Some("The user declined the secret request."),
                    false,
                )
                .await
            }
        }
    }

    fn host_of_terminal(&self, terminal_id: &str) -> Result<Arc<Host>> {
        self.hosts
            .lock()
            .unwrap()
            .iter()
            .find(|h| h.client.terminal(terminal_id).is_some())
            .cloned()
            .ok_or_else(|| Error::Io("no such terminal".into()))
    }

    pub fn terminal(&self, terminal_id: &str) -> Option<TerminalView> {
        let h = self.host_of_terminal(terminal_id).ok()?;
        let (info, raw) = h.client.terminal(terminal_id)?;
        Some(terminal_view(&h.id, info, &raw))
    }

    pub async fn open_terminal_for_thread(
        &self,
        thread_id: &str,
        cols: u16,
        rows: u16,
    ) -> Result<TerminalView> {
        let h = self.host_of(thread_id)?;
        let opened = h
            .client
            .open_terminal(Some(thread_id), None, cols, rows)
            .await?;
        let id = opened.info.terminal_id.clone();
        self.terminal(&id)
            .ok_or_else(|| Error::Io("terminal disappeared".into()))
    }

    pub async fn open_terminal_at(
        &self,
        host_id: &str,
        path: &str,
        cols: u16,
        rows: u16,
    ) -> Result<TerminalView> {
        let h = self.host(host_id)?;
        let opened = h.client.open_terminal(None, Some(path), cols, rows).await?;
        let id = opened.info.terminal_id.clone();
        self.terminal(&id)
            .ok_or_else(|| Error::Io("terminal disappeared".into()))
    }

    pub async fn list_terminals(
        &self,
        host_id: &str,
        thread_id: Option<&str>,
    ) -> Result<Vec<TerminalInfoView>> {
        let h = self.host(host_id)?;
        let reply = h.client.list_terminals(thread_id).await?;
        Ok(reply
            .terminals
            .into_iter()
            .map(|t| terminal_info_view(&h.id, t))
            .collect())
    }

    pub async fn subscribe_terminal(
        &self,
        host_id: &str,
        terminal_id: &str,
    ) -> Result<TerminalView> {
        let h = self.host(host_id)?;
        let _ = h.client.subscribe_terminal(terminal_id).await?;
        self.terminal(terminal_id)
            .ok_or_else(|| Error::Io("terminal disappeared".into()))
    }

    pub async fn unsubscribe_terminal(&self, terminal_id: &str) {
        if let Ok(h) = self.host_of_terminal(terminal_id) {
            h.client.unsubscribe_terminal(terminal_id).await;
        }
    }

    pub async fn terminal_input(&self, terminal_id: &str, bytes: &[u8]) -> Result<()> {
        let c = self.host_of_terminal(terminal_id)?.client.clone();
        c.terminal_input(terminal_id, bytes).await
    }

    pub async fn terminal_resize(&self, terminal_id: &str, cols: u16, rows: u16) -> Result<()> {
        let c = self.host_of_terminal(terminal_id)?.client.clone();
        c.terminal_resize(terminal_id, cols, rows).await
    }

    pub async fn close_terminal(&self, terminal_id: &str) -> Result<()> {
        let c = self.host_of_terminal(terminal_id)?.client.clone();
        c.close_terminal(terminal_id).await
    }

    /// Read one host's cached Provable status (`provable.status.v4`, zero network).
    pub async fn evidence_overview(
        &self,
        host_id: &str,
    ) -> Result<crate::view::EvidenceOverviewPanel> {
        let h = self.host(host_id)?;
        let raw = h.client.evidence_overview().await?;
        Ok(crate::view::evidence_overview_panel(&h.id, &h.name(), raw))
    }

    /// Fetch on-demand change progress (`provable show change --json`, `provable.change.v2`).
    pub async fn evidence_change(
        &self,
        host_id: &str,
        folder: &str,
        target: Option<&str>,
    ) -> Result<crate::view::EvidenceSectionPanel> {
        let h = self.host(host_id)?;
        let raw = h.client.evidence_change(folder, target).await?;
        Ok(crate::view::change_detail_panel(&h.id, raw))
    }

    /// Fetch on-demand judgement & evidence chain (`provable show evidence --json`, `provable.evidence.v1`).
    pub async fn evidence_detail(
        &self,
        host_id: &str,
        folder: &str,
        target: &str,
    ) -> Result<crate::view::EvidenceSectionPanel> {
        let h = self.host(host_id)?;
        let raw = h.client.evidence_detail(folder, target).await?;
        Ok(crate::view::evidence_detail_panel(&h.id, raw))
    }
}

/// An enrollment with one host waiting for owner approval.
pub struct PendingEnrollment {
    code: String,
    enrollment: Mutex<Option<Enrollment>>,
    hub: Arc<Hub>,
    host: Arc<Host>,
}

impl PendingEnrollment {
    pub fn code(&self) -> &str {
        &self.code
    }

    /// Wait for approval (the host then joins [`Hub`]), or fail when the code expires.
    pub async fn wait(&self) -> Result<()> {
        let e = self
            .enrollment
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| Error::Io("already waited".into()))?;
        match e.wait().await {
            Ok(()) => {
                self.hub.adopt(self.host.clone());
                Ok(())
            }
            Err(err) => {
                let _ = std::fs::remove_dir_all(self.hub.dir.join("hosts").join(&self.host.id));
                Err(err)
            }
        }
    }
}
