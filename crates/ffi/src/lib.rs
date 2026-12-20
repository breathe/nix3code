//! The UniFFI surface of the client core, for Swift. Kept small and coarse: every change here
//! rewrites the generated header, and that recompiles every Swift file.
//!
//! - [`Core`]: one per app; every host it is enrolled with, as one set of views.
//! - [`DeviceSigner`]: implemented in Swift over the Secure Enclave key.
//! - [`Changes`]: a pull stream (`await next()`) of which view to re-read.
//!
//! Views are plain records with presentation already decided here (tool summaries, result
//! text), so the Swift side only draws them.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use nc_client::{Client, Connection, DeviceKey};
use nc_protocol::wire::ops;
use nc_protocol::{ItemKind, ItemStatus, RequestStatus, ThreadStatus, TurnStatus};
use serde_json::Value;
use tokio::sync::mpsc;

uniffi::setup_scaffolding!();

/// The core's own runtime: everything that does I/O or spawns runs here, whatever thread
/// Swift calls from.
fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("nix3code-core")
            .build()
            .expect("tokio runtime")
    })
}

async fn on_runtime<T: Send + 'static>(
    f: impl std::future::Future<Output = T> + Send + 'static,
) -> T {
    runtime().spawn(f).await.expect("core task panicked")
}

/// The device key, held by the platform.
#[uniffi::export(with_foreign)]
pub trait DeviceSigner: Send + Sync {
    /// SEC1 compressed P-256 public key (33 bytes).
    fn public_key(&self) -> Vec<u8>;
    /// ECDSA-P256-SHA256 over `message`, DER-encoded.
    fn sign(&self, message: Vec<u8>) -> Vec<u8>;
}

struct Signer(Arc<dyn DeviceSigner>);

impl DeviceKey for Signer {
    fn public_key(&self) -> Vec<u8> {
        self.0.public_key()
    }

    fn sign(&self, message: &[u8]) -> Vec<u8> {
        self.0.sign(message.to_vec())
    }
}

#[derive(Debug, uniffi::Error)]
pub enum CoreError {
    NotEnrolled,
    Offline { message: String },
    Refused { message: String },
    Server { code: String, message: String },
    Expired,
    Other { message: String },
}

impl std::fmt::Display for CoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CoreError::NotEnrolled => f.write_str("This device isn't enrolled."),
            CoreError::Offline { message } => write!(f, "Can't reach the server: {message}"),
            CoreError::Refused { message } => {
                write!(f, "The server refused this device: {message}")
            }
            CoreError::Server { message, .. } => f.write_str(message),
            CoreError::Expired => f.write_str("The enrollment code expired. Start again."),
            CoreError::Other { message } => f.write_str(message),
        }
    }
}

impl std::error::Error for CoreError {}

impl From<nc_client::Error> for CoreError {
    fn from(e: nc_client::Error) -> Self {
        use nc_client::Error as E;
        match e {
            E::NotEnrolled => CoreError::NotEnrolled,
            E::Connect(m) => CoreError::Offline { message: m },
            E::Refused(m) => CoreError::Refused { message: m },
            E::Server { code, message } => CoreError::Server {
                code: format!("{code:?}"),
                message,
            },
            E::Expired => CoreError::Expired,
            E::Io(m) => CoreError::Other { message: m },
        }
    }
}

type Result<T> = std::result::Result<T, CoreError>;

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

/// The app's core: every host this device is enrolled with, shown as one set of views.
#[derive(uniffi::Object)]
pub struct Core {
    dir: PathBuf,
    key: Arc<dyn DeviceKey>,
    hosts: Mutex<Vec<Arc<Host>>>,
    tx: mpsc::UnboundedSender<Change>,
    rx: Mutex<Option<mpsc::UnboundedReceiver<Change>>>,
}

impl Core {
    fn host(&self, id: &str) -> Result<Arc<Host>> {
        self.hosts
            .lock()
            .unwrap()
            .iter()
            .find(|h| h.id == id)
            .cloned()
            .ok_or(CoreError::Other {
                message: "no such host".into(),
            })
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
            .ok_or(CoreError::Other {
                message: "no such thread".into(),
            })
    }

    /// Connect to an enrolled host and pass its changes on.
    fn adopt(&self, host: Arc<Host>) {
        let _rt = runtime().enter();
        host.client.start();
        if let Some(mut changes) = host.client.changes() {
            let tx = self.tx.clone();
            // Weak, so forgetting the host lets it go.
            let h = Arc::downgrade(&host);
            tokio::spawn(async move {
                while let Some(change) = changes.recv().await {
                    let Some(h) = h.upgrade() else { return };
                    let out = match change {
                        nc_client::Change::Shell => Change::Shell,
                        nc_client::Change::Thread(id) => Change::Thread { id },
                        nc_client::Change::Connection => {
                            if h.client.connection().0 == Connection::Online
                                && let Ok(catalog) = h.client.catalog().await
                            {
                                *h.catalog.lock().unwrap() = Some(catalog);
                                // Names in the shell come from the catalog.
                                let _ = tx.send(Change::Shell);
                            }
                            Change::Hosts
                        }
                    };
                    if tx.send(out).is_err() {
                        return;
                    }
                }
            });
        }
        self.hosts.lock().unwrap().push(host);
        let _ = self.tx.send(Change::Hosts);
    }
}

#[uniffi::export]
impl Core {
    /// `state_dir`: the app's data directory for the core. Each host it enrolls with gets a
    /// directory under `hosts/` holding that server's address and token.
    #[uniffi::constructor]
    pub fn new(state_dir: String, signer: Arc<dyn DeviceSigner>) -> Arc<Core> {
        let _rt = runtime().enter();
        let dir = PathBuf::from(state_dir);
        let hosts_dir = dir.join("hosts");
        let _ = std::fs::create_dir_all(&hosts_dir);
        // Before there were several hosts, the one host's file sat in `state_dir` itself.
        if dir.join("client.json").exists() {
            let first = hosts_dir.join("first");
            let _ = std::fs::create_dir_all(&first);
            let _ = std::fs::rename(dir.join("client.json"), first.join("client.json"));
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let core = Arc::new(Core {
            dir,
            key: Arc::new(Signer(signer)),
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
            let client = Client::new(hosts_dir.join(&id), core.key.clone());
            if client.enrolled() {
                core.adopt(Arc::new(Host {
                    id,
                    client,
                    catalog: Mutex::default(),
                }));
            } else {
                // An enrollment that was never approved.
                let _ = std::fs::remove_dir_all(hosts_dir.join(&id));
            }
        }
        core
    }

    /// Stop talking to a host and delete this device's token for it. The server still lists
    /// the device until it is revoked there (`nix3code devices revoke`).
    pub fn forget_host(&self, host_id: String) {
        let _rt = runtime().enter();
        let host = {
            let mut hosts = self.hosts.lock().unwrap();
            let Some(i) = hosts.iter().position(|h| h.id == host_id) else {
                return;
            };
            hosts.remove(i)
        };
        host.client.stop();
        let _ = std::fs::remove_dir_all(self.dir.join("hosts").join(&host.id));
        let _ = self.tx.send(Change::Hosts);
        let _ = self.tx.send(Change::Shell);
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
                        state: match state {
                            Connection::Offline => ConnectionState::Offline,
                            Connection::Connecting => ConnectionState::Connecting,
                            Connection::Online => ConnectionState::Online,
                            Connection::Refused => ConnectionState::Refused,
                        },
                        message,
                    },
                    catalog: h.catalog.lock().unwrap().as_ref().map(catalog_view),
                }
            })
            .collect()
    }

    /// Start enrolling with the server at `server` (`host:port`). Show the code, then `wait`.
    pub async fn enroll(
        self: Arc<Self>,
        server: String,
        label: String,
    ) -> Result<Arc<PendingEnrollment>> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        // The clock alone isn't unique: two enrollments can start in the same tick.
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let id = format!("{nanos:x}-{n}");
        let dir = self.dir.join("hosts").join(&id);
        let key = self.key.clone();
        let started = on_runtime(async move {
            let client = Client::new(dir.clone(), key);
            match client.enroll(&server, &label).await {
                Ok(e) => Ok((client, e)),
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&dir);
                    Err(e)
                }
            }
        })
        .await;
        let (client, enrollment) = started?;
        Ok(Arc::new(PendingEnrollment {
            code: enrollment.code().to_owned(),
            enrollment: Mutex::new(Some(enrollment)),
            core: self.clone(),
            host: Arc::new(Host {
                id,
                client,
                catalog: Mutex::default(),
            }),
        }))
    }

    /// The stream of changes; there is one, for the app's main loop.
    pub fn changes(&self) -> Option<Arc<Changes>> {
        let rx = self.rx.lock().unwrap().take()?;
        Some(Arc::new(Changes {
            rx: tokio::sync::Mutex::new(rx),
        }))
    }

    /// Every host's threads, logins and projects together. `nil` until a host has answered.
    pub fn shell(&self) -> Option<ShellView> {
        let hosts = self.hosts.lock().unwrap();
        let mut out: Option<ShellView> = None;
        for h in hosts.iter() {
            let Some(shell) = h.client.shell() else {
                continue;
            };
            let part = shell_view(&shell, h);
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

    pub fn thread(&self, id: String) -> Option<ThreadView> {
        let h = self.host_of(&id).ok()?;
        let shell = h.client.shell();
        h.client
            .thread(&id)
            .map(|d| thread_view(d, shell.as_ref(), &h))
    }

    pub async fn open_thread(&self, id: String) -> Result<()> {
        let c = self.host_of(&id)?.client.clone();
        Ok(on_runtime(async move { c.open_thread(&id).await }).await?)
    }

    pub async fn close_thread(&self, id: String) {
        if let Ok(h) = self.host_of(&id) {
            let c = h.client.clone();
            on_runtime(async move { c.close_thread(&id).await }).await
        }
    }

    /// The directories inside a directory on a host (`None`: its home directory).
    pub async fn list_dir(&self, host_id: String, path: Option<String>) -> Result<DirListingView> {
        let c = self.host(&host_id)?.client.clone();
        let l = on_runtime(async move { c.list_dir(path.as_deref()).await }).await?;
        Ok(DirListingView {
            display: tilde(&l.path, &l.home),
            path: l.path,
            parent: l.parent,
            home: l.home,
            dirs: l.dirs,
        })
    }

    /// Add a login on a host. `config_dir` adopts a directory there that is already signed in.
    pub async fn add_account(
        &self,
        host_id: String,
        provider: String,
        label: String,
        config_dir: Option<String>,
    ) -> Result<String> {
        let c = self.host(&host_id)?.client.clone();
        Ok(on_runtime(async move {
            c.add_account_for(&provider, &label, config_dir.as_deref())
                .await
        })
        .await?)
    }

    /// Put a login in an authorization domain on its host, or (`nil`) take it out of every one.
    pub async fn assign_account(
        &self,
        host_id: String,
        account_id: String,
        domain_id: Option<String>,
    ) -> Result<()> {
        let c = self.host(&host_id)?.client.clone();
        Ok(
            on_runtime(async move { c.assign_account(&account_id, domain_id.as_deref()).await })
                .await?,
        )
    }

    /// Add an authorization domain on a host (`domain_id: nil`) or replace one whole.
    pub async fn set_domain(
        &self,
        host_id: String,
        domain_id: Option<String>,
        name: String,
        roots: Vec<String>,
        authorities: Vec<AuthorityView>,
    ) -> Result<String> {
        let c = self.host(&host_id)?.client.clone();
        let authorities: Vec<nc_protocol::DomainAuthority> = authorities
            .into_iter()
            .map(|a| nc_protocol::DomainAuthority {
                name: a.name,
                family: a.family,
            })
            .collect();
        Ok(on_runtime(async move {
            c.set_domain(domain_id.as_deref(), &name, &roots, &authorities)
                .await
        })
        .await?)
    }

    /// Whether the host has each credential a domain's agents are given, and which it has
    /// for the domain.
    pub async fn check_domain(
        &self,
        host_id: String,
        domain_id: String,
    ) -> Result<DomainCheckView> {
        let c = self.host(&host_id)?.client.clone();
        let checked = on_runtime(async move { c.check_domain(&domain_id).await }).await?;
        Ok(DomainCheckView {
            authorities: checked
                .authorities
                .into_iter()
                .map(|a| AuthorityStateView {
                    name: a.name,
                    family: a.family,
                    had: a.had,
                    detail: a.detail,
                })
                .collect(),
            available: checked.available,
        })
    }

    /// Start signing a login in to its provider, on its host. Returns the page to open in any
    /// browser; it ends by showing a code for [`Core::finish_sign_in`].
    pub async fn start_sign_in(&self, host_id: String, account_id: String) -> Result<String> {
        let c = self.host(&host_id)?.client.clone();
        Ok(on_runtime(async move { c.login_start(&account_id).await }).await?)
    }

    /// Give the sign-in its code. True once the login is signed in.
    pub async fn finish_sign_in(
        &self,
        host_id: String,
        account_id: String,
        code: String,
    ) -> Result<bool> {
        let c = self.host(&host_id)?.client.clone();
        Ok(
            on_runtime(async move { c.login_finish(&account_id, &code).await })
                .await?
                .signed_in,
        )
    }

    /// Start a thread on a host with its first message. Returns the thread's id.
    pub async fn start_thread(&self, new: NewThread) -> Result<String> {
        let c = self.host(&new.host_id)?.client.clone();
        Ok(on_runtime(async move {
            c.start_thread(
                &new.path,
                &new.add_dirs,
                &new.account_id,
                &new.model,
                &new.text,
                new.worktree,
            )
            .await
        })
        .await?
        .thread_id)
    }

    /// What a turn changed, file by file, as lines to draw.
    pub async fn turn_diff(&self, thread_id: String, turn_id: String) -> Result<Vec<FileDiffView>> {
        let c = self.host_of(&thread_id)?.client.clone();
        let d = on_runtime(async move { c.turn_diff(&thread_id, &turn_id).await }).await?;
        Ok(d.files.into_iter().map(file_diff_view).collect())
    }

    /// Restore the thread's working tree to a turn's checkpoint.
    pub async fn rollback_turn(
        &self,
        thread_id: String,
        turn_id: String,
        to_before: bool,
    ) -> Result<()> {
        let c = self.host_of(&thread_id)?.client.clone();
        Ok(
            on_runtime(async move { c.rollback_turn(&thread_id, &turn_id, to_before).await })
                .await?,
        )
    }

    pub async fn rename_thread(&self, thread_id: String, title: String) -> Result<()> {
        let c = self.host_of(&thread_id)?.client.clone();
        Ok(on_runtime(async move { c.rename_thread(&thread_id, &title).await }).await?)
    }

    pub async fn pin_thread(&self, thread_id: String, pinned: bool) -> Result<()> {
        let c = self.host_of(&thread_id)?.client.clone();
        Ok(on_runtime(async move { c.pin_thread(&thread_id, pinned).await }).await?)
    }

    pub async fn archive_thread(&self, thread_id: String, archived: bool) -> Result<()> {
        let c = self.host_of(&thread_id)?.client.clone();
        Ok(on_runtime(async move { c.archive_thread(&thread_id, archived).await }).await?)
    }

    pub async fn delete_thread(&self, thread_id: String) -> Result<()> {
        let c = self.host_of(&thread_id)?.client.clone();
        Ok(on_runtime(async move { c.delete_thread(&thread_id).await }).await?)
    }

    pub async fn send(&self, thread_id: String, text: String) -> Result<String> {
        let c = self.host_of(&thread_id)?.client.clone();
        Ok(on_runtime(async move { c.send(&thread_id, &text).await }).await?)
    }

    /// Withdraw a message that is waiting for the running turn to end.
    pub async fn unqueue(&self, thread_id: String, message_id: String) -> Result<()> {
        let c = self.host_of(&thread_id)?.client.clone();
        Ok(on_runtime(async move { c.unqueue(&thread_id, &message_id).await }).await?)
    }

    pub async fn interrupt(&self, thread_id: String) -> Result<()> {
        let c = self.host_of(&thread_id)?.client.clone();
        Ok(on_runtime(async move { c.interrupt(&thread_id).await }).await?)
    }

    pub async fn respond(&self, thread_id: String, request_id: String, allow: bool) -> Result<()> {
        let c = self.host_of(&thread_id)?.client.clone();
        Ok(on_runtime(async move { c.respond(&thread_id, &request_id, allow).await }).await?)
    }
}

#[derive(uniffi::Object)]
pub struct PendingEnrollment {
    code: String,
    enrollment: Mutex<Option<nc_client::Enrollment>>,
    core: Arc<Core>,
    host: Arc<Host>,
}

#[uniffi::export]
impl PendingEnrollment {
    /// Show this; the owner runs `nix3code devices approve <code>` on the server.
    pub fn code(&self) -> String {
        self.code.clone()
    }

    /// Wait for approval (the host then joins the others), or fail when the code expires.
    pub async fn wait(&self) -> Result<()> {
        let e = self
            .enrollment
            .lock()
            .unwrap()
            .take()
            .ok_or(CoreError::Other {
                message: "already waited".into(),
            })?;
        match on_runtime(e.wait()).await {
            Ok(()) => {
                self.core.adopt(self.host.clone());
                Ok(())
            }
            Err(err) => {
                let _ = std::fs::remove_dir_all(self.core.dir.join("hosts").join(&self.host.id));
                Err(err.into())
            }
        }
    }
}

#[derive(uniffi::Object)]
pub struct Changes {
    rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<Change>>,
}

#[uniffi::export]
impl Changes {
    /// The next view to re-read; `nil` once the core is gone.
    pub async fn next(&self) -> Option<Change> {
        self.rx.lock().await.recv().await
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Enum)]
pub enum Change {
    /// The list of hosts, a host's connection, or what a host can run.
    Hosts,
    Shell,
    Thread {
        id: String,
    },
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct HostView {
    pub id: String,
    /// What the server calls itself.
    pub name: String,
    /// `host:port`.
    pub address: String,
    pub connection: ConnectionView,
    /// What it can run; `nil` until it has answered once.
    pub catalog: Option<CatalogView>,
}

fn catalog_view(c: &ops::CatalogReply) -> CatalogView {
    CatalogView {
        host: c.host.clone(),
        providers: c
            .providers
            .iter()
            .map(|p| ProviderView {
                kind: p.kind.clone(),
                name: p.name.clone(),
                default_model: p.default_model.clone(),
                models: p
                    .models
                    .iter()
                    .map(|m| ModelView {
                        id: m.id.clone(),
                        name: m.name.clone(),
                        description: m.description.clone(),
                    })
                    .collect(),
            })
            .collect(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ConnectionState {
    Offline,
    Connecting,
    Online,
    Refused,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ConnectionView {
    pub state: ConnectionState,
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ShellView {
    pub projects: Vec<ProjectView>,
    pub accounts: Vec<AccountView>,
    pub domains: Vec<DomainView>,
    /// Most recently active first.
    pub threads: Vec<ThreadRow>,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ProjectView {
    pub id: String,
    pub host_id: String,
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct AccountView {
    pub id: String,
    pub host_id: String,
    /// The provider kind, as in the catalog: "claude".
    pub provider: String,
    /// The login's name: "work".
    pub label: String,
    /// "Claude (work)".
    pub name: String,
    /// False when the provider says this login is signed out, so threads can't run with it.
    /// A login that hasn't been checked yet counts as signed in.
    pub signed_in: bool,
    pub email: Option<String>,
    /// The authorization domain the login belongs to, if any.
    pub domain_id: Option<String>,
}

/// An authorization domain on a host: the logins, directories and credentials that go
/// together.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct DomainView {
    pub id: String,
    pub host_id: String,
    pub name: String,
    /// The directories whose threads belong to it.
    pub roots: Vec<String>,
    /// The credentials its agents are given, and nothing else of the host's.
    pub authorities: Vec<AuthorityView>,
}

/// A credential a domain's agents are given: the name the host has it under, and the family
/// of tools it is for ("ssh", "git", "aws", "kubernetes", "github", "gcloud", "docker").
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct AuthorityView {
    pub name: String,
    pub family: String,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct DomainCheckView {
    pub authorities: Vec<AuthorityStateView>,
    /// Authorities the host has for this domain, whether the domain names them or not.
    pub available: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct AuthorityStateView {
    pub name: String,
    pub family: String,
    pub had: bool,
    /// The chain it stands on when had; why not when not.
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct CatalogView {
    /// The server's host name.
    pub host: String,
    pub providers: Vec<ProviderView>,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ProviderView {
    pub kind: String,
    pub name: String,
    pub default_model: String,
    pub models: Vec<ModelView>,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ModelView {
    pub id: String,
    pub name: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct DirListingView {
    pub path: String,
    /// The path with the home directory as `~`.
    pub display: String,
    pub parent: Option<String>,
    pub home: String,
    pub dirs: Vec<String>,
}

/// A thread to start: where, who, which model, and its first message.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct NewThread {
    pub host_id: String,
    pub path: String,
    pub add_dirs: Vec<String>,
    pub account_id: String,
    pub model: String,
    pub text: String,
    /// In a git worktree of its own, on a new branch.
    pub worktree: bool,
}

/// Where and with what a thread runs, in words.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ThreadInfo {
    pub host_id: String,
    pub host_name: String,
    pub project_name: String,
    pub project_path: String,
    pub add_dirs: Vec<String>,
    pub account_id: String,
    /// "Claude (work)".
    pub account_name: String,
    pub model: String,
    /// "Haiku 5.5", or the model's id when the catalog doesn't know it.
    pub model_name: String,
    /// The branch of the thread's own worktree, when it has one.
    pub branch: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ThreadState {
    Idle,
    Running,
    /// An approval is waiting.
    Waiting,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ThreadRow {
    pub id: String,
    pub title: String,
    pub info: ThreadInfo,
    pub state: ThreadState,
    pub pending_requests: u32,
    pub pinned: bool,
    pub archived: bool,
    /// Unix ms.
    pub updated_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum TurnState {
    Running,
    Completed,
    Interrupted,
    Failed,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct TurnView {
    pub id: String,
    pub ordinal: u32,
    pub state: TurnState,
    /// Why the turn began, when the user didn't start it: the server continuing after a
    /// restart, or the agent reacting to a background command.
    pub heading: Option<String>,
    /// What ended it, in words, when it didn't simply complete.
    pub note: Option<String>,
    /// Unix ms.
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub cost_usd: Option<f64>,
    /// What the turn changed in the working directory; `None` when it changed nothing, or
    /// nothing is known yet.
    pub changes: Option<ChangesView>,
    /// True when the turn has a pre-turn snapshot that can be restored.
    pub can_rollback: bool,
    /// True once a rollback restored the working directory to before this turn's changes.
    pub rolled_back: bool,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ChangesView {
    /// "3 files changed".
    pub summary: String,
    pub added: u32,
    pub removed: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FileChangeKind {
    Added,
    Modified,
    Deleted,
    Renamed,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct FileDiffView {
    pub path: String,
    /// Where it was before, for a rename.
    pub old_path: Option<String>,
    pub change: FileChangeKind,
    /// `None` for a binary file.
    pub added: Option<u32>,
    pub removed: Option<u32>,
    pub lines: Vec<DiffLineView>,
    /// The patch was too large to show; only its counts are known.
    pub too_large: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum DiffLineKind {
    Hunk,
    Context,
    Added,
    Removed,
    Note,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct DiffLineView {
    pub kind: DiffLineKind,
    pub text: String,
    /// Its number in the file before and after.
    pub old: Option<u32>,
    pub new: Option<u32>,
}

fn changes_view(c: &nc_protocol::Checkpoint) -> Option<ChangesView> {
    let n = c.files.len();
    if n == 0 {
        return None;
    }
    Some(ChangesView {
        summary: if n == 1 {
            "1 file changed".into()
        } else {
            format!("{n} files changed")
        },
        added: c.files.iter().filter_map(|f| f.added).sum(),
        removed: c.files.iter().filter_map(|f| f.removed).sum(),
    })
}

fn file_diff_view(f: nc_protocol::wire::ops::FileDiff) -> FileDiffView {
    use nc_client::diff::LineKind;
    let lines = f
        .patch
        .as_deref()
        .map(nc_client::diff::lines)
        .unwrap_or_default()
        .into_iter()
        .map(|l| DiffLineView {
            kind: match l.kind {
                LineKind::Hunk => DiffLineKind::Hunk,
                LineKind::Context => DiffLineKind::Context,
                LineKind::Added => DiffLineKind::Added,
                LineKind::Removed => DiffLineKind::Removed,
                LineKind::Note => DiffLineKind::Note,
            },
            text: l.text,
            old: l.old,
            new: l.new,
        })
        .collect();
    FileDiffView {
        too_large: f.patch.is_none(),
        path: f.change.path,
        old_path: f.change.old_path,
        change: match f.change.change {
            nc_protocol::Change::Added => FileChangeKind::Added,
            nc_protocol::Change::Modified => FileChangeKind::Modified,
            nc_protocol::Change::Deleted => FileChangeKind::Deleted,
            nc_protocol::Change::Renamed => FileChangeKind::Renamed,
        },
        added: f.change.added,
        removed: f.change.removed,
        lines,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ItemKindView {
    User,
    Assistant,
    Thinking,
    Tool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ItemState {
    Streaming,
    Done,
    Aborted,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ItemView {
    pub id: String,
    pub turn_id: String,
    pub kind: ItemKindView,
    pub state: ItemState,
    /// Markdown for assistant text; plain for the rest.
    pub text: String,
    /// Assistant text, parsed: draw these instead of `text`. Empty for other kinds.
    pub blocks: Vec<MdBlock>,
    pub tool_name: Option<String>,
    /// One line about the call: the file, the command, the pattern.
    pub tool_summary: Option<String>,
    /// The call's input, pretty-printed JSON.
    pub tool_input: Option<String>,
    /// The tool's result as text.
    pub result: Option<String>,
    pub is_error: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum RequestState {
    Pending,
    Allowed,
    Denied,
    Expired,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct RequestView {
    pub id: String,
    pub item_id: Option<String>,
    pub tool_name: String,
    pub summary: String,
    pub input: String,
    pub state: RequestState,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ThreadView {
    pub id: String,
    pub title: String,
    pub info: ThreadInfo,
    pub state: ThreadState,
    pub pinned: bool,
    pub archived: bool,
    pub turns: Vec<TurnView>,
    pub items: Vec<ItemView>,
    pub requests: Vec<RequestView>,
    /// Messages sent during the running turn, waiting to be the next turns; oldest first.
    pub queued: Vec<QueuedView>,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct QueuedView {
    pub id: String,
    pub text: String,
}

fn thread_state(s: ThreadStatus) -> ThreadState {
    match s {
        ThreadStatus::Idle => ThreadState::Idle,
        ThreadStatus::Running => ThreadState::Running,
        ThreadStatus::Waiting => ThreadState::Waiting,
    }
}

fn tilde(path: &str, home: &str) -> String {
    match path.strip_prefix(home) {
        Some("") => "~".into(),
        Some(rest) if rest.starts_with('/') => format!("~{rest}"),
        _ => path.to_owned(),
    }
}

fn provider_name(kind: &str, catalog: Option<&ops::CatalogReply>) -> String {
    catalog
        .and_then(|c| c.providers.iter().find(|p| p.kind == kind))
        .map(|p| p.name.clone())
        .unwrap_or_else(|| {
            let mut c = kind.chars();
            c.next()
                .map(|f| f.to_uppercase().chain(c).collect())
                .unwrap_or_default()
        })
}

fn account_name(a: &nc_protocol::Account, catalog: Option<&ops::CatalogReply>) -> String {
    format!("{} ({})", provider_name(&a.provider, catalog), a.label)
}

fn thread_info(
    t: &nc_protocol::Thread,
    shell: Option<&nc_protocol::Shell>,
    host: &Host,
) -> ThreadInfo {
    let host_name = host.name();
    let catalog = host.catalog.lock().unwrap().clone();
    let catalog = catalog.as_ref();
    let project = shell.and_then(|s| s.projects.iter().find(|p| p.id == t.project_id));
    let account = shell.and_then(|s| s.accounts.iter().find(|a| a.id == t.account_id));
    let model_name = catalog
        .zip(account)
        .and_then(|(c, a)| c.providers.iter().find(|p| p.kind == a.provider))
        .and_then(|p| p.models.iter().find(|m| m.id == t.model))
        .map(|m| m.name.clone())
        .unwrap_or_else(|| t.model.clone());
    ThreadInfo {
        host_id: host.id.clone(),
        host_name,
        project_name: project.map(|p| p.name.clone()).unwrap_or_default(),
        project_path: project.map(|p| p.path.clone()).unwrap_or_default(),
        add_dirs: t.add_dirs.clone(),
        account_id: t.account_id.clone(),
        account_name: account
            .map(|a| account_name(a, catalog))
            .unwrap_or_default(),
        model: t.model.clone(),
        model_name,
        branch: t.worktree.as_ref().map(|w| w.branch.clone()),
    }
}

fn shell_view(s: &nc_protocol::Shell, host: &Host) -> ShellView {
    let catalog = host.catalog.lock().unwrap().clone();
    let catalog = catalog.as_ref();
    ShellView {
        threads: s
            .threads
            .iter()
            .map(|t| ThreadRow {
                id: t.id.clone(),
                title: t.title.clone(),
                info: thread_info(t, Some(s), host),
                state: thread_state(t.status),
                pending_requests: t.pending_requests,
                pinned: t.pinned,
                archived: t.archived,
                updated_at: t.updated_at,
            })
            .collect(),
        projects: s
            .projects
            .iter()
            .map(|p| ProjectView {
                id: p.id.clone(),
                host_id: host.id.clone(),
                name: p.name.clone(),
                path: p.path.clone(),
            })
            .collect(),
        accounts: s
            .accounts
            .iter()
            .map(|a| AccountView {
                id: a.id.clone(),
                host_id: host.id.clone(),
                provider: a.provider.clone(),
                label: a.label.clone(),
                name: account_name(a, catalog),
                signed_in: a.signed_in.unwrap_or(true),
                email: a.email.clone(),
                domain_id: a.domain_id.clone(),
            })
            .collect(),
        domains: s
            .domains
            .iter()
            .map(|d| DomainView {
                id: d.id.clone(),
                host_id: host.id.clone(),
                name: d.name.clone(),
                roots: d.roots.clone(),
                authorities: d
                    .authorities
                    .iter()
                    .map(|a| AuthorityView {
                        name: a.name.clone(),
                        family: a.family.clone(),
                    })
                    .collect(),
            })
            .collect(),
    }
}

fn turn_note(t: &nc_protocol::Turn) -> Option<String> {
    let cause = match t.cause.as_deref() {
        Some("server_restart") => Some("Cut short when the server restarted."),
        Some("server_shutdown") => Some("Cut short when the server stopped."),
        Some("provider_exited") => Some("The agent stopped unexpectedly."),
        Some("interrupt_unanswered") => Some("Stopped: the agent didn't respond to the interrupt."),
        _ => None,
    };
    match (t.status, cause, &t.error) {
        (TurnStatus::Completed | TurnStatus::Running, _, _) => None,
        (_, Some(c), _) => Some(c.to_owned()),
        (TurnStatus::Failed, None, Some(e)) => Some(e.clone()),
        (TurnStatus::Interrupted, None, _) => Some("Interrupted.".to_owned()),
        (TurnStatus::Failed, None, None) => Some("Failed.".to_owned()),
    }
}

fn thread_view(
    d: nc_protocol::ThreadDetail,
    shell: Option<&nc_protocol::Shell>,
    host: &Host,
) -> ThreadView {
    ThreadView {
        id: d.thread.id.clone(),
        title: d.thread.title.clone(),
        info: thread_info(&d.thread, shell, host),
        state: thread_state(d.thread.status),
        pinned: d.thread.pinned,
        archived: d.thread.archived,
        turns: d
            .turns
            .iter()
            .map(|t| TurnView {
                id: t.id.clone(),
                ordinal: t.ordinal,
                state: match t.status {
                    TurnStatus::Running => TurnState::Running,
                    TurnStatus::Completed => TurnState::Completed,
                    TurnStatus::Interrupted => TurnState::Interrupted,
                    TurnStatus::Failed => TurnState::Failed,
                },
                heading: t.origin.clone().or_else(|| {
                    t.continues
                        .is_some()
                        .then(|| "Continued after the server restarted".to_owned())
                }),
                note: turn_note(t),
                started_at: t.started_at,
                ended_at: t.ended_at,
                cost_usd: t.cost_usd,
                changes: t.checkpoint.as_ref().and_then(changes_view),
                can_rollback: t
                    .checkpoint
                    .as_ref()
                    .and_then(|c| c.before.as_ref())
                    .is_some(),
                rolled_back: t.rolled_back,
            })
            .collect(),
        items: d
            .items
            .iter()
            .map(|i| ItemView {
                id: i.id.clone(),
                turn_id: i.turn_id.clone(),
                kind: match i.kind {
                    ItemKind::UserText => ItemKindView::User,
                    ItemKind::AssistantText => ItemKindView::Assistant,
                    ItemKind::Thinking => ItemKindView::Thinking,
                    ItemKind::ToolCall => ItemKindView::Tool,
                },
                state: match i.status {
                    ItemStatus::Streaming => ItemState::Streaming,
                    ItemStatus::Done => ItemState::Done,
                    ItemStatus::Aborted => ItemState::Aborted,
                },
                text: i.text.clone(),
                blocks: if i.kind == ItemKind::AssistantText {
                    markdown(&i.text)
                } else {
                    vec![]
                },
                tool_name: i.tool.as_ref().map(|t| t.name.clone()),
                tool_summary: i.tool.as_ref().map(|t| tool_summary(&t.name, &t.input)),
                tool_input: i.tool.as_ref().map(|t| pretty(&t.input)),
                result: i.result.as_ref().map(result_text),
                is_error: i.is_error,
            })
            .collect(),
        requests: d
            .requests
            .iter()
            .map(|r| RequestView {
                id: r.id.clone(),
                item_id: r.item_id.clone(),
                tool_name: r.tool_name.clone(),
                summary: r
                    .description
                    .clone()
                    .unwrap_or_else(|| tool_summary(&r.tool_name, &r.input)),
                input: pretty(&r.input),
                state: match r.status {
                    RequestStatus::Pending => RequestState::Pending,
                    RequestStatus::Allowed => RequestState::Allowed,
                    RequestStatus::Denied => RequestState::Denied,
                    RequestStatus::Expired => RequestState::Expired,
                },
            })
            .collect(),
        queued: d
            .queued
            .iter()
            .map(|q| QueuedView {
                id: q.id.clone(),
                text: q.text.clone(),
            })
            .collect(),
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Enum)]
pub enum MdKind {
    Paragraph,
    Heading {
        level: u8,
    },
    Code {
        language: Option<String>,
    },
    ListItem {
        marker: String,
    },
    Rule,
    /// The cells are in `cells`, row by row, the header row first.
    Table {
        columns: u32,
    },
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct MdBlock {
    pub kind: MdKind,
    /// List nesting.
    pub depth: u32,
    pub quoted: bool,
    pub spans: Vec<MdSpan>,
    /// A code block's text.
    pub code: String,
    /// A table's cells.
    pub cells: Vec<Vec<MdSpan>>,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct MdSpan {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
    pub strike: bool,
    pub link: Option<String>,
}

fn markdown(text: &str) -> Vec<MdBlock> {
    use nc_client::markdown::{BlockKind, Span, parse};
    let spans = |spans: Vec<Span>| -> Vec<MdSpan> {
        spans
            .into_iter()
            .map(|s| MdSpan {
                text: s.text,
                bold: s.bold,
                italic: s.italic,
                code: s.code,
                strike: s.strike,
                link: s.link,
            })
            .collect()
    };
    parse(text)
        .into_iter()
        .map(|b| MdBlock {
            kind: match b.kind {
                BlockKind::Paragraph => MdKind::Paragraph,
                BlockKind::Heading { level } => MdKind::Heading { level },
                BlockKind::Code { language } => MdKind::Code { language },
                BlockKind::ListItem { marker } => MdKind::ListItem { marker },
                BlockKind::Rule => MdKind::Rule,
                BlockKind::Table { columns } => MdKind::Table { columns },
            },
            depth: b.depth,
            quoted: b.quoted,
            spans: spans(b.spans),
            code: b.code,
            cells: b.cells.into_iter().map(spans).collect(),
        })
        .collect()
}

fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default()
}

/// One line about a tool call, from the input fields that say what it does.
pub fn tool_summary(name: &str, input: &Value) -> String {
    let field = |k: &str| input.get(k).and_then(Value::as_str);
    let line = match name {
        "Bash" => field("command"),
        "Read" | "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => {
            field("file_path").or(field("notebook_path"))
        }
        "Grep" | "Glob" => field("pattern"),
        "WebFetch" => field("url"),
        "WebSearch" => field("query"),
        "Task" | "Agent" => field("description"),
        _ => None,
    }
    .or_else(|| {
        input
            .as_object()
            .and_then(|o| o.values().find_map(Value::as_str))
    });
    let line = line.unwrap_or_default().lines().next().unwrap_or_default();
    let mut s: String = line.chars().take(120).collect();
    if line.chars().count() > 120 {
        s.push('…');
    }
    s
}

/// A tool result as text: Claude sends a string, or a list of content blocks.
fn result_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tool_summaries() {
        assert_eq!(
            tool_summary("Bash", &json!({"command": "ls -la\necho"})),
            "ls -la"
        );
        assert_eq!(
            tool_summary("Write", &json!({"file_path": "/a/b.txt", "content": "x"})),
            "/a/b.txt"
        );
        assert_eq!(
            tool_summary("mcp__x__y", &json!({"n": 1, "q": "find"})),
            "find"
        );
        assert_eq!(
            tool_summary("Bash", &json!({"command": "x".repeat(200)}))
                .chars()
                .count(),
            121
        );
    }

    #[test]
    fn result_texts() {
        assert_eq!(result_text(&json!("ok")), "ok");
        assert_eq!(
            result_text(&json!([{"type": "text", "text": "a"}, {"type": "text", "text": "b"}])),
            "a\nb"
        );
    }
}
