//! Thin UniFFI surface over [`nc_client::Hub`] and [`nc_client::view`], for Swift.
//! Kept small and logic-free: every change here rewrites the generated header and recompiles
//! every Swift file. All multi-host orchestration and view assembly live in `nc-client` so
//! SwiftUI and GPUI share them directly.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use nc_client::{DeviceKey, Hub, HubChange, view};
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

/// The app's core: thin UniFFI handle over [`nc_client::Hub`].
#[derive(uniffi::Object)]
pub struct Core {
    hub: Arc<Hub>,
}

#[uniffi::export]
impl Core {
    /// `state_dir`: the app's data directory for the core. Each host it enrolls with gets a
    /// directory under `hosts/` holding that server's address and token.
    #[uniffi::constructor]
    pub fn new(state_dir: String, signer: Arc<dyn DeviceSigner>) -> Arc<Core> {
        let _rt = runtime().enter();
        Arc::new(Core {
            hub: Hub::new(PathBuf::from(state_dir), Arc::new(Signer(signer))),
        })
    }

    pub fn forget_host(&self, host_id: String) {
        let _rt = runtime().enter();
        self.hub.forget_host(&host_id);
    }

    pub fn hosts(&self) -> Vec<HostView> {
        self.hub.hosts().into_iter().map(Into::into).collect()
    }

    pub async fn enroll(
        self: Arc<Self>,
        server: String,
        label: String,
    ) -> Result<Arc<PendingEnrollment>> {
        let hub = self.hub.clone();
        let inner = on_runtime(async move { hub.enroll(&server, &label).await }).await?;
        Ok(Arc::new(PendingEnrollment {
            inner: Arc::new(inner),
        }))
    }

    pub fn changes(&self) -> Option<Arc<Changes>> {
        let rx = self.hub.changes()?;
        Some(Arc::new(Changes {
            rx: tokio::sync::Mutex::new(rx),
        }))
    }

    pub fn shell(&self) -> Option<ShellView> {
        self.hub.shell().map(Into::into)
    }

    pub fn thread(&self, id: String) -> Option<ThreadView> {
        self.hub.thread(&id).map(Into::into)
    }

    pub async fn open_thread(&self, id: String) -> Result<()> {
        let hub = self.hub.clone();
        Ok(on_runtime(async move { hub.open_thread(&id).await }).await?)
    }

    pub async fn close_thread(&self, id: String) {
        let hub = self.hub.clone();
        on_runtime(async move { hub.close_thread(&id).await }).await;
    }

    pub async fn list_dir(&self, host_id: String, path: Option<String>) -> Result<DirListingView> {
        let hub = self.hub.clone();
        let l = on_runtime(async move { hub.list_dir(&host_id, path.as_deref()).await }).await?;
        Ok(l.into())
    }

    pub async fn search_files(
        &self,
        host_id: String,
        path: String,
        query: String,
        limit: Option<u32>,
    ) -> Result<Vec<String>> {
        let hub = self.hub.clone();
        Ok(
            on_runtime(async move { hub.search_files(&host_id, &path, &query, limit).await })
                .await?,
        )
    }

    pub async fn read_file(
        &self,
        host_id: String,
        path: String,
        start_line: Option<u32>,
        end_line: Option<u32>,
    ) -> Result<FileReadView> {
        let hub = self.hub.clone();
        let r =
            on_runtime(async move { hub.read_file(&host_id, &path, start_line, end_line).await })
                .await?;
        Ok(r.into())
    }

    pub async fn add_account(
        &self,
        host_id: String,
        provider: String,
        label: String,
        config_dir: Option<String>,
    ) -> Result<String> {
        let hub = self.hub.clone();
        Ok(on_runtime(async move {
            hub.add_account(&host_id, &provider, &label, config_dir.as_deref())
                .await
        })
        .await?)
    }

    pub async fn assign_account(
        &self,
        host_id: String,
        account_id: String,
        domain_id: Option<String>,
    ) -> Result<()> {
        let hub = self.hub.clone();
        Ok(on_runtime(async move {
            hub.assign_account(&host_id, &account_id, domain_id.as_deref())
                .await
        })
        .await?)
    }

    pub async fn set_domain(
        &self,
        host_id: String,
        domain_id: Option<String>,
        name: String,
        roots: Vec<String>,
        authorities: Vec<AuthorityView>,
    ) -> Result<String> {
        let hub = self.hub.clone();
        let authorities: Vec<view::AuthorityView> =
            authorities.into_iter().map(Into::into).collect();
        Ok(on_runtime(async move {
            hub.set_domain(&host_id, domain_id.as_deref(), &name, &roots, &authorities)
                .await
        })
        .await?)
    }

    pub async fn check_domain(
        &self,
        host_id: String,
        domain_id: String,
    ) -> Result<DomainCheckView> {
        let hub = self.hub.clone();
        let checked =
            on_runtime(async move { hub.check_domain(&host_id, &domain_id).await }).await?;
        Ok(checked.into())
    }

    pub async fn start_sign_in(&self, host_id: String, account_id: String) -> Result<String> {
        let hub = self.hub.clone();
        Ok(on_runtime(async move { hub.start_sign_in(&host_id, &account_id).await }).await?)
    }

    pub async fn finish_sign_in(
        &self,
        host_id: String,
        account_id: String,
        code: String,
    ) -> Result<bool> {
        let hub = self.hub.clone();
        Ok(
            on_runtime(async move { hub.finish_sign_in(&host_id, &account_id, &code).await })
                .await?,
        )
    }

    pub async fn start_thread(&self, new: NewThread) -> Result<String> {
        let hub = self.hub.clone();
        let new: view::NewThread = new.into();
        Ok(on_runtime(async move { hub.start_thread(&new).await }).await?)
    }

    pub async fn set_thread_mode(&self, thread_id: String, permission_mode: String) -> Result<()> {
        let hub = self.hub.clone();
        Ok(
            on_runtime(async move { hub.set_thread_mode(&thread_id, &permission_mode).await })
                .await?,
        )
    }

    pub async fn turn_diff(&self, thread_id: String, turn_id: String) -> Result<Vec<FileDiffView>> {
        let hub = self.hub.clone();
        let files = on_runtime(async move { hub.turn_diff(&thread_id, &turn_id).await }).await?;
        Ok(files.into_iter().map(Into::into).collect())
    }

    pub async fn rollback_turn(
        &self,
        thread_id: String,
        turn_id: String,
        to_before: bool,
    ) -> Result<()> {
        let hub = self.hub.clone();
        Ok(
            on_runtime(async move { hub.rollback_turn(&thread_id, &turn_id, to_before).await })
                .await?,
        )
    }

    pub async fn rename_thread(&self, thread_id: String, title: String) -> Result<()> {
        let hub = self.hub.clone();
        Ok(on_runtime(async move { hub.rename_thread(&thread_id, &title).await }).await?)
    }

    pub async fn pin_thread(&self, thread_id: String, pinned: bool) -> Result<()> {
        let hub = self.hub.clone();
        Ok(on_runtime(async move { hub.pin_thread(&thread_id, pinned).await }).await?)
    }

    pub async fn archive_thread(&self, thread_id: String, archived: bool) -> Result<()> {
        let hub = self.hub.clone();
        Ok(on_runtime(async move { hub.archive_thread(&thread_id, archived).await }).await?)
    }

    pub async fn delete_thread(&self, thread_id: String) -> Result<()> {
        let hub = self.hub.clone();
        Ok(on_runtime(async move { hub.delete_thread(&thread_id).await }).await?)
    }

    pub async fn send(&self, thread_id: String, text: String) -> Result<String> {
        let hub = self.hub.clone();
        Ok(on_runtime(async move { hub.send(&thread_id, &text).await }).await?)
    }

    pub async fn send_with_attachments(
        &self,
        thread_id: String,
        text: String,
        attachments: Vec<AttachmentInput>,
    ) -> Result<String> {
        let hub = self.hub.clone();
        let list: Vec<view::AttachmentInput> = attachments.into_iter().map(Into::into).collect();
        Ok(
            on_runtime(async move { hub.send_with_attachments(&thread_id, &text, &list).await })
                .await?,
        )
    }

    pub async fn steer(&self, thread_id: String, text: String) -> Result<String> {
        let hub = self.hub.clone();
        Ok(on_runtime(async move { hub.steer(&thread_id, &text).await }).await?)
    }

    pub async fn steer_with_attachments(
        &self,
        thread_id: String,
        text: String,
        attachments: Vec<AttachmentInput>,
    ) -> Result<String> {
        let hub = self.hub.clone();
        let list: Vec<view::AttachmentInput> = attachments.into_iter().map(Into::into).collect();
        Ok(
            on_runtime(async move { hub.steer_with_attachments(&thread_id, &text, &list).await })
                .await?,
        )
    }

    pub async fn override_guardian_denial(&self, thread_id: String, item_id: String) -> Result<()> {
        let hub = self.hub.clone();
        Ok(
            on_runtime(async move { hub.override_guardian_denial(&thread_id, &item_id).await })
                .await?,
        )
    }

    pub async fn edit_queued(
        &self,
        thread_id: String,
        message_id: String,
        text: String,
    ) -> Result<()> {
        let hub = self.hub.clone();
        Ok(
            on_runtime(async move { hub.edit_queued(&thread_id, &message_id, &text).await })
                .await?,
        )
    }

    pub async fn move_queued(
        &self,
        thread_id: String,
        message_id: String,
        index: u32,
    ) -> Result<()> {
        let hub = self.hub.clone();
        Ok(
            on_runtime(async move { hub.move_queued(&thread_id, &message_id, index).await })
                .await?,
        )
    }

    pub async fn unqueue(&self, thread_id: String, message_id: String) -> Result<()> {
        let hub = self.hub.clone();
        Ok(on_runtime(async move { hub.unqueue(&thread_id, &message_id).await }).await?)
    }

    pub async fn interrupt(&self, thread_id: String) -> Result<()> {
        let hub = self.hub.clone();
        Ok(on_runtime(async move { hub.interrupt(&thread_id).await }).await?)
    }

    pub async fn respond(&self, thread_id: String, request_id: String, allow: bool) -> Result<()> {
        let hub = self.hub.clone();
        Ok(on_runtime(async move { hub.respond(&thread_id, &request_id, allow).await }).await?)
    }

    pub async fn respond_questions(
        &self,
        thread_id: String,
        request_id: String,
        answers: HashMap<String, String>,
    ) -> Result<()> {
        let hub = self.hub.clone();
        Ok(on_runtime(async move {
            hub.respond_questions(&thread_id, &request_id, answers)
                .await
        })
        .await?)
    }

    pub async fn respond_secret(
        &self,
        thread_id: String,
        request_id: String,
        secret: Option<String>,
    ) -> Result<()> {
        let hub = self.hub.clone();
        Ok(on_runtime(async move {
            hub.respond_secret(&thread_id, &request_id, secret.as_deref())
                .await
        })
        .await?)
    }

    pub fn terminal(&self, terminal_id: String) -> Option<TerminalView> {
        self.hub.terminal(&terminal_id).map(Into::into)
    }

    pub async fn open_terminal_for_thread(
        &self,
        thread_id: String,
        cols: u16,
        rows: u16,
    ) -> Result<TerminalView> {
        let hub = self.hub.clone();
        let v =
            on_runtime(async move { hub.open_terminal_for_thread(&thread_id, cols, rows).await })
                .await?;
        Ok(v.into())
    }

    pub async fn open_terminal_at(
        &self,
        host_id: String,
        path: String,
        cols: u16,
        rows: u16,
    ) -> Result<TerminalView> {
        let hub = self.hub.clone();
        let v = on_runtime(async move { hub.open_terminal_at(&host_id, &path, cols, rows).await })
            .await?;
        Ok(v.into())
    }

    pub async fn list_terminals(
        &self,
        host_id: String,
        thread_id: Option<String>,
    ) -> Result<Vec<TerminalInfoView>> {
        let hub = self.hub.clone();
        let list =
            on_runtime(async move { hub.list_terminals(&host_id, thread_id.as_deref()).await })
                .await?;
        Ok(list.into_iter().map(Into::into).collect())
    }

    pub async fn subscribe_terminal(
        &self,
        host_id: String,
        terminal_id: String,
    ) -> Result<TerminalView> {
        let hub = self.hub.clone();
        let v =
            on_runtime(async move { hub.subscribe_terminal(&host_id, &terminal_id).await }).await?;
        Ok(v.into())
    }

    pub async fn unsubscribe_terminal(&self, terminal_id: String) {
        let hub = self.hub.clone();
        on_runtime(async move { hub.unsubscribe_terminal(&terminal_id).await }).await;
    }

    pub async fn terminal_input(&self, terminal_id: String, data: Vec<u8>) -> Result<()> {
        let hub = self.hub.clone();
        Ok(on_runtime(async move { hub.terminal_input(&terminal_id, &data).await }).await?)
    }

    pub async fn terminal_resize(&self, terminal_id: String, cols: u16, rows: u16) -> Result<()> {
        let hub = self.hub.clone();
        Ok(on_runtime(async move { hub.terminal_resize(&terminal_id, cols, rows).await }).await?)
    }

    pub async fn close_terminal(&self, terminal_id: String) -> Result<()> {
        let hub = self.hub.clone();
        Ok(on_runtime(async move { hub.close_terminal(&terminal_id).await }).await?)
    }

    pub async fn evidence_overview(&self, host_id: String) -> Result<EvidenceOverviewView> {
        let hub = self.hub.clone();
        Ok(
            on_runtime(async move { hub.evidence_overview(&host_id).await })
                .await?
                .into(),
        )
    }

    pub async fn evidence_change(
        &self,
        host_id: String,
        folder: String,
        target: Option<String>,
    ) -> Result<ChangeDetailView> {
        let hub = self.hub.clone();
        Ok(on_runtime(async move {
            hub.evidence_change(&host_id, &folder, target.as_deref())
                .await
        })
        .await?
        .into())
    }

    pub async fn evidence_detail(
        &self,
        host_id: String,
        folder: String,
        target: String,
    ) -> Result<EvidenceDetailView> {
        let hub = self.hub.clone();
        Ok(
            on_runtime(async move { hub.evidence_detail(&host_id, &folder, &target).await })
                .await?
                .into(),
        )
    }
}

#[derive(uniffi::Object)]
pub struct PendingEnrollment {
    inner: Arc<nc_client::PendingEnrollment>,
}

#[uniffi::export]
impl PendingEnrollment {
    pub fn code(&self) -> String {
        self.inner.code().to_owned()
    }

    pub async fn wait(&self) -> Result<()> {
        let inner = self.inner.clone();
        Ok(on_runtime(async move { inner.wait().await }).await?)
    }
}

#[derive(uniffi::Object)]
pub struct Changes {
    rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<HubChange>>,
}

#[uniffi::export]
impl Changes {
    pub async fn next(&self) -> Option<Change> {
        self.rx.lock().await.recv().await.map(Into::into)
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Enum)]
pub enum Change {
    Hosts,
    Shell,
    Thread { id: String },
    Terminal { id: String },
}

impl From<HubChange> for Change {
    fn from(c: HubChange) -> Self {
        match c {
            HubChange::Hosts => Change::Hosts,
            HubChange::Shell => Change::Shell,
            HubChange::Thread { id } => Change::Thread { id },
            HubChange::Terminal { id } => Change::Terminal { id },
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct HostView {
    pub id: String,
    pub name: String,
    pub address: String,
    pub connection: ConnectionView,
    pub catalog: Option<CatalogView>,
}

impl From<view::HostView> for HostView {
    fn from(v: view::HostView) -> Self {
        HostView {
            id: v.id,
            name: v.name,
            address: v.address,
            connection: v.connection.into(),
            catalog: v.catalog.map(Into::into),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ConnectionState {
    Offline,
    Connecting,
    Online,
    Refused,
}

impl From<view::ConnectionState> for ConnectionState {
    fn from(v: view::ConnectionState) -> Self {
        match v {
            view::ConnectionState::Offline => ConnectionState::Offline,
            view::ConnectionState::Connecting => ConnectionState::Connecting,
            view::ConnectionState::Online => ConnectionState::Online,
            view::ConnectionState::Refused => ConnectionState::Refused,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ConnectionView {
    pub state: ConnectionState,
    pub message: Option<String>,
}

impl From<view::ConnectionView> for ConnectionView {
    fn from(v: view::ConnectionView) -> Self {
        ConnectionView {
            state: v.state.into(),
            message: v.message,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ShellView {
    pub projects: Vec<ProjectView>,
    pub accounts: Vec<AccountView>,
    pub domains: Vec<DomainView>,
    pub threads: Vec<ThreadRow>,
}

impl From<view::ShellView> for ShellView {
    fn from(v: view::ShellView) -> Self {
        ShellView {
            projects: v.projects.into_iter().map(Into::into).collect(),
            accounts: v.accounts.into_iter().map(Into::into).collect(),
            domains: v.domains.into_iter().map(Into::into).collect(),
            threads: v.threads.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ProjectView {
    pub id: String,
    pub host_id: String,
    pub name: String,
    pub path: String,
}

impl From<view::ProjectView> for ProjectView {
    fn from(v: view::ProjectView) -> Self {
        ProjectView {
            id: v.id,
            host_id: v.host_id,
            name: v.name,
            path: v.path,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct AccountView {
    pub id: String,
    pub host_id: String,
    pub provider: String,
    pub label: String,
    pub name: String,
    pub signed_in: bool,
    pub email: Option<String>,
    pub domain_id: Option<String>,
}

impl From<view::AccountView> for AccountView {
    fn from(v: view::AccountView) -> Self {
        AccountView {
            id: v.id,
            host_id: v.host_id,
            provider: v.provider,
            label: v.label,
            name: v.name,
            signed_in: v.signed_in,
            email: v.email,
            domain_id: v.domain_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct DomainView {
    pub id: String,
    pub host_id: String,
    pub name: String,
    pub roots: Vec<String>,
    pub authorities: Vec<AuthorityView>,
}

impl From<view::DomainView> for DomainView {
    fn from(v: view::DomainView) -> Self {
        DomainView {
            id: v.id,
            host_id: v.host_id,
            name: v.name,
            roots: v.roots,
            authorities: v.authorities.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct AuthorityView {
    pub name: String,
    pub family: String,
}

impl From<view::AuthorityView> for AuthorityView {
    fn from(v: view::AuthorityView) -> Self {
        AuthorityView {
            name: v.name,
            family: v.family,
        }
    }
}

impl From<AuthorityView> for view::AuthorityView {
    fn from(v: AuthorityView) -> Self {
        view::AuthorityView {
            name: v.name,
            family: v.family,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct DomainCheckView {
    pub authorities: Vec<AuthorityStateView>,
    pub available: Vec<String>,
}

impl From<view::DomainCheckView> for DomainCheckView {
    fn from(v: view::DomainCheckView) -> Self {
        DomainCheckView {
            authorities: v.authorities.into_iter().map(Into::into).collect(),
            available: v.available,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct AuthorityStateView {
    pub name: String,
    pub family: String,
    pub had: bool,
    pub detail: String,
}

impl From<view::AuthorityStateView> for AuthorityStateView {
    fn from(v: view::AuthorityStateView) -> Self {
        AuthorityStateView {
            name: v.name,
            family: v.family,
            had: v.had,
            detail: v.detail,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct CatalogView {
    pub host: String,
    pub confinement: String,
    pub providers: Vec<ProviderView>,
}

impl From<view::CatalogView> for CatalogView {
    fn from(v: view::CatalogView) -> Self {
        CatalogView {
            host: v.host,
            confinement: v.confinement,
            providers: v.providers.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ProviderView {
    pub kind: String,
    pub name: String,
    pub default_model: String,
    pub models: Vec<ModelView>,
}

impl From<view::ProviderView> for ProviderView {
    fn from(v: view::ProviderView) -> Self {
        ProviderView {
            kind: v.kind,
            name: v.name,
            default_model: v.default_model,
            models: v.models.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ModelView {
    pub id: String,
    pub name: String,
    pub description: String,
    pub supports_auto_mode: Option<bool>,
}

impl From<view::ModelView> for ModelView {
    fn from(v: view::ModelView) -> Self {
        ModelView {
            id: v.id,
            name: v.name,
            description: v.description,
            supports_auto_mode: v.supports_auto_mode,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct DirListingView {
    pub path: String,
    pub display: String,
    pub parent: Option<String>,
    pub home: String,
    pub dirs: Vec<String>,
}

impl From<view::DirListingView> for DirListingView {
    fn from(v: view::DirListingView) -> Self {
        DirListingView {
            path: v.path,
            display: v.display,
            parent: v.parent,
            home: v.home,
            dirs: v.dirs,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct FileReadView {
    pub path: String,
    pub content: String,
    pub total_lines: u32,
    pub start_line: u32,
    pub end_line: u32,
    pub truncated: bool,
    pub binary: bool,
}

impl From<view::FileReadView> for FileReadView {
    fn from(v: view::FileReadView) -> Self {
        FileReadView {
            path: v.path,
            content: v.content,
            total_lines: v.total_lines,
            start_line: v.start_line,
            end_line: v.end_line,
            truncated: v.truncated,
            binary: v.binary,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct NewThread {
    pub host_id: String,
    pub path: String,
    pub add_dirs: Vec<String>,
    pub account_id: String,
    pub model: String,
    pub text: String,
    pub worktree: bool,
    pub permission_mode: String,
}

impl From<NewThread> for view::NewThread {
    fn from(v: NewThread) -> Self {
        view::NewThread {
            host_id: v.host_id,
            path: v.path,
            add_dirs: v.add_dirs,
            account_id: v.account_id,
            model: v.model,
            text: v.text,
            worktree: v.worktree,
            permission_mode: v.permission_mode,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ThreadInfo {
    pub host_id: String,
    pub host_name: String,
    pub project_name: String,
    pub project_path: String,
    pub add_dirs: Vec<String>,
    pub account_id: String,
    pub account_name: String,
    pub model: String,
    pub model_name: String,
    pub permission_mode: String,
    pub branch: Option<String>,
}

impl From<view::ThreadInfo> for ThreadInfo {
    fn from(v: view::ThreadInfo) -> Self {
        ThreadInfo {
            host_id: v.host_id,
            host_name: v.host_name,
            project_name: v.project_name,
            project_path: v.project_path,
            add_dirs: v.add_dirs,
            account_id: v.account_id,
            account_name: v.account_name,
            model: v.model,
            model_name: v.model_name,
            permission_mode: v.permission_mode,
            branch: v.branch,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ThreadState {
    Idle,
    Running,
    Waiting,
}

impl From<view::ThreadState> for ThreadState {
    fn from(v: view::ThreadState) -> Self {
        match v {
            view::ThreadState::Idle => ThreadState::Idle,
            view::ThreadState::Running => ThreadState::Running,
            view::ThreadState::Waiting => ThreadState::Waiting,
        }
    }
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
    pub updated_at: i64,
}

impl From<view::ThreadRow> for ThreadRow {
    fn from(v: view::ThreadRow) -> Self {
        ThreadRow {
            id: v.id,
            title: v.title,
            info: v.info.into(),
            state: v.state.into(),
            pending_requests: v.pending_requests,
            pinned: v.pinned,
            archived: v.archived,
            updated_at: v.updated_at,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum TurnState {
    Running,
    Completed,
    Interrupted,
    Failed,
}

impl From<view::TurnState> for TurnState {
    fn from(v: view::TurnState) -> Self {
        match v {
            view::TurnState::Running => TurnState::Running,
            view::TurnState::Completed => TurnState::Completed,
            view::TurnState::Interrupted => TurnState::Interrupted,
            view::TurnState::Failed => TurnState::Failed,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum TurnErrorKind {
    None,
    AuthExpired,
    RateLimited,
    Overloaded,
    Other,
}

impl From<view::TurnErrorKind> for TurnErrorKind {
    fn from(v: view::TurnErrorKind) -> Self {
        match v {
            view::TurnErrorKind::None => TurnErrorKind::None,
            view::TurnErrorKind::AuthExpired => TurnErrorKind::AuthExpired,
            view::TurnErrorKind::RateLimited => TurnErrorKind::RateLimited,
            view::TurnErrorKind::Overloaded => TurnErrorKind::Overloaded,
            view::TurnErrorKind::Other => TurnErrorKind::Other,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct TurnView {
    pub id: String,
    pub ordinal: u32,
    pub state: TurnState,
    pub heading: Option<String>,
    pub note: Option<String>,
    pub error_kind: TurnErrorKind,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub cost_usd: Option<f64>,
    pub changes: Option<ChangesView>,
    pub can_rollback: bool,
    pub rolled_back: bool,
}

impl From<view::TurnView> for TurnView {
    fn from(v: view::TurnView) -> Self {
        TurnView {
            id: v.id,
            ordinal: v.ordinal,
            state: v.state.into(),
            heading: v.heading,
            note: v.note,
            error_kind: v.error_kind.into(),
            started_at: v.started_at,
            ended_at: v.ended_at,
            cost_usd: v.cost_usd,
            changes: v.changes.map(Into::into),
            can_rollback: v.can_rollback,
            rolled_back: v.rolled_back,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ChangesView {
    pub summary: String,
    pub added: u32,
    pub removed: u32,
}

impl From<view::ChangesView> for ChangesView {
    fn from(v: view::ChangesView) -> Self {
        ChangesView {
            summary: v.summary,
            added: v.added,
            removed: v.removed,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FileChangeKind {
    Added,
    Modified,
    Deleted,
    Renamed,
}

impl From<view::FileChangeKind> for FileChangeKind {
    fn from(v: view::FileChangeKind) -> Self {
        match v {
            view::FileChangeKind::Added => FileChangeKind::Added,
            view::FileChangeKind::Modified => FileChangeKind::Modified,
            view::FileChangeKind::Deleted => FileChangeKind::Deleted,
            view::FileChangeKind::Renamed => FileChangeKind::Renamed,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct FileDiffView {
    pub path: String,
    pub old_path: Option<String>,
    pub change: FileChangeKind,
    pub added: Option<u32>,
    pub removed: Option<u32>,
    pub lines: Vec<DiffLineView>,
    pub too_large: bool,
}

impl From<view::FileDiffView> for FileDiffView {
    fn from(v: view::FileDiffView) -> Self {
        FileDiffView {
            path: v.path,
            old_path: v.old_path,
            change: v.change.into(),
            added: v.added,
            removed: v.removed,
            lines: v.lines.into_iter().map(Into::into).collect(),
            too_large: v.too_large,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum DiffLineKind {
    Hunk,
    Context,
    Added,
    Removed,
    Note,
}

impl From<view::DiffLineKind> for DiffLineKind {
    fn from(v: view::DiffLineKind) -> Self {
        match v {
            view::DiffLineKind::Hunk => DiffLineKind::Hunk,
            view::DiffLineKind::Context => DiffLineKind::Context,
            view::DiffLineKind::Added => DiffLineKind::Added,
            view::DiffLineKind::Removed => DiffLineKind::Removed,
            view::DiffLineKind::Note => DiffLineKind::Note,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct DiffLineView {
    pub kind: DiffLineKind,
    pub text: String,
    pub old: Option<u32>,
    pub new: Option<u32>,
}

impl From<view::DiffLineView> for DiffLineView {
    fn from(v: view::DiffLineView) -> Self {
        DiffLineView {
            kind: v.kind.into(),
            text: v.text,
            old: v.old,
            new: v.new,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ItemKindView {
    User,
    Assistant,
    Thinking,
    Tool,
}

impl From<view::ItemKindView> for ItemKindView {
    fn from(v: view::ItemKindView) -> Self {
        match v {
            view::ItemKindView::User => ItemKindView::User,
            view::ItemKindView::Assistant => ItemKindView::Assistant,
            view::ItemKindView::Thinking => ItemKindView::Thinking,
            view::ItemKindView::Tool => ItemKindView::Tool,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ItemState {
    Streaming,
    Done,
    Aborted,
}

impl From<view::ItemState> for ItemState {
    fn from(v: view::ItemState) -> Self {
        match v {
            view::ItemState::Streaming => ItemState::Streaming,
            view::ItemState::Done => ItemState::Done,
            view::ItemState::Aborted => ItemState::Aborted,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ItemView {
    pub id: String,
    pub turn_id: String,
    pub kind: ItemKindView,
    pub state: ItemState,
    pub text: String,
    pub blocks: Vec<MdBlock>,
    pub tool_name: Option<String>,
    pub tool_summary: Option<String>,
    pub tool_input: Option<String>,
    pub result: Option<String>,
    pub is_error: bool,
    pub sender_label: Option<String>,
    pub can_override_guardian: bool,
}

impl From<view::ItemView> for ItemView {
    fn from(v: view::ItemView) -> Self {
        ItemView {
            id: v.id,
            turn_id: v.turn_id,
            kind: v.kind.into(),
            state: v.state.into(),
            text: v.text,
            blocks: v.blocks.into_iter().map(Into::into).collect(),
            tool_name: v.tool_name,
            tool_summary: v.tool_summary,
            tool_input: v.tool_input,
            result: v.result,
            is_error: v.is_error,
            sender_label: v.sender_label,
            can_override_guardian: v.can_override_guardian,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AttachmentInput {
    pub name: String,
    pub mime_type: String,
    pub data_b64: String,
}

impl From<AttachmentInput> for view::AttachmentInput {
    fn from(a: AttachmentInput) -> Self {
        view::AttachmentInput {
            name: a.name,
            mime_type: a.mime_type,
            data_b64: a.data_b64,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum RequestState {
    Pending,
    Allowed,
    Denied,
    Expired,
}

impl From<view::RequestState> for RequestState {
    fn from(v: view::RequestState) -> Self {
        match v {
            view::RequestState::Pending => RequestState::Pending,
            view::RequestState::Allowed => RequestState::Allowed,
            view::RequestState::Denied => RequestState::Denied,
            view::RequestState::Expired => RequestState::Expired,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct QuestionOptionView {
    pub label: String,
    pub description: String,
}

impl From<view::QuestionOptionView> for QuestionOptionView {
    fn from(v: view::QuestionOptionView) -> Self {
        QuestionOptionView {
            label: v.label,
            description: v.description,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct QuestionView {
    pub header: String,
    pub question: String,
    pub multi_select: bool,
    pub options: Vec<QuestionOptionView>,
}

impl From<view::QuestionView> for QuestionView {
    fn from(v: view::QuestionView) -> Self {
        QuestionView {
            header: v.header,
            question: v.question,
            multi_select: v.multi_select,
            options: v.options.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct SecretPromptView {
    pub name: String,
    pub prompt: String,
}

impl From<view::SecretPromptView> for SecretPromptView {
    fn from(v: view::SecretPromptView) -> Self {
        SecretPromptView {
            name: v.name,
            prompt: v.prompt,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct RequestView {
    pub id: String,
    pub item_id: Option<String>,
    pub tool_name: String,
    pub summary: String,
    pub input: String,
    pub questions: Vec<QuestionView>,
    pub secret_prompt: Option<SecretPromptView>,
    pub state: RequestState,
}

impl From<view::RequestView> for RequestView {
    fn from(v: view::RequestView) -> Self {
        RequestView {
            id: v.id,
            item_id: v.item_id,
            tool_name: v.tool_name,
            summary: v.summary,
            input: v.input,
            questions: v.questions.into_iter().map(Into::into).collect(),
            secret_prompt: v.secret_prompt.map(Into::into),
            state: v.state.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct SlashCommandView {
    pub name: String,
    pub usage: String,
    pub description: String,
}

impl From<view::SlashCommandView> for SlashCommandView {
    fn from(v: view::SlashCommandView) -> Self {
        SlashCommandView {
            name: v.name,
            usage: v.usage,
            description: v.description,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Enum)]
pub enum SlashAction {
    SetMode { mode: String },
    Rename { title: String },
    Pin { pinned: bool },
    Archive,
    OpenTerminal,
    Interrupt,
}

impl From<view::SlashAction> for SlashAction {
    fn from(v: view::SlashAction) -> Self {
        match v {
            view::SlashAction::SetMode { mode } => SlashAction::SetMode { mode },
            view::SlashAction::Rename { title } => SlashAction::Rename { title },
            view::SlashAction::Pin { pinned } => SlashAction::Pin { pinned },
            view::SlashAction::Archive => SlashAction::Archive,
            view::SlashAction::OpenTerminal => SlashAction::OpenTerminal,
            view::SlashAction::Interrupt => SlashAction::Interrupt,
        }
    }
}

#[uniffi::export]
pub fn slash_commands(prefix: String) -> Vec<SlashCommandView> {
    view::slash_commands(&prefix)
        .into_iter()
        .map(Into::into)
        .collect()
}

#[uniffi::export]
pub fn parse_slash_command(input: String) -> Option<SlashAction> {
    view::parse_slash_command(&input).map(Into::into)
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
    pub queued: Vec<QueuedView>,
}

impl From<view::ThreadView> for ThreadView {
    fn from(v: view::ThreadView) -> Self {
        ThreadView {
            id: v.id,
            title: v.title,
            info: v.info.into(),
            state: v.state.into(),
            pinned: v.pinned,
            archived: v.archived,
            turns: v.turns.into_iter().map(Into::into).collect(),
            items: v.items.into_iter().map(Into::into).collect(),
            requests: v.requests.into_iter().map(Into::into).collect(),
            queued: v.queued.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct QueuedView {
    pub id: String,
    pub text: String,
}

impl From<view::QueuedView> for QueuedView {
    fn from(v: view::QueuedView) -> Self {
        QueuedView {
            id: v.id,
            text: v.text,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Enum)]
pub enum MdKind {
    Paragraph,
    Heading { level: u8 },
    Code { language: Option<String> },
    ListItem { marker: String },
    Rule,
    Table { columns: u32 },
}

impl From<view::MdKind> for MdKind {
    fn from(v: view::MdKind) -> Self {
        match v {
            view::MdKind::Paragraph => MdKind::Paragraph,
            view::MdKind::Heading { level } => MdKind::Heading { level },
            view::MdKind::Code { language } => MdKind::Code { language },
            view::MdKind::ListItem { marker } => MdKind::ListItem { marker },
            view::MdKind::Rule => MdKind::Rule,
            view::MdKind::Table { columns } => MdKind::Table { columns },
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct MdBlock {
    pub kind: MdKind,
    pub depth: u32,
    pub quoted: bool,
    pub spans: Vec<MdSpan>,
    pub code: String,
    pub cells: Vec<Vec<MdSpan>>,
}

impl From<view::MdBlock> for MdBlock {
    fn from(v: view::MdBlock) -> Self {
        MdBlock {
            kind: v.kind.into(),
            depth: v.depth,
            quoted: v.quoted,
            spans: v.spans.into_iter().map(Into::into).collect(),
            code: v.code,
            cells: v
                .cells
                .into_iter()
                .map(|c| c.into_iter().map(Into::into).collect())
                .collect(),
        }
    }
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

impl From<view::MdSpan> for MdSpan {
    fn from(v: view::MdSpan) -> Self {
        MdSpan {
            text: v.text,
            bold: v.bold,
            italic: v.italic,
            code: v.code,
            strike: v.strike,
            link: v.link,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum TerminalStateView {
    Running,
    Exited,
}

impl From<view::TerminalStateView> for TerminalStateView {
    fn from(s: view::TerminalStateView) -> Self {
        match s {
            view::TerminalStateView::Running => TerminalStateView::Running,
            view::TerminalStateView::Exited => TerminalStateView::Exited,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct TerminalInfoView {
    pub id: String,
    pub host_id: String,
    pub thread_id: Option<String>,
    pub cwd: String,
    pub shell: String,
    pub cols: u16,
    pub rows: u16,
    pub state: TerminalStateView,
    pub exit_code: Option<i32>,
    pub exit_signal: Option<i32>,
    pub status_label: String,
}

impl From<view::TerminalInfoView> for TerminalInfoView {
    fn from(v: view::TerminalInfoView) -> Self {
        TerminalInfoView {
            id: v.id,
            host_id: v.host_id,
            thread_id: v.thread_id,
            cwd: v.cwd,
            shell: v.shell,
            cols: v.cols,
            rows: v.rows,
            state: v.state.into(),
            exit_code: v.exit_code,
            exit_signal: v.exit_signal,
            status_label: v.status_label,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct TerminalView {
    pub info: TerminalInfoView,
    pub text: String,
    pub raw_b64: String,
}

impl From<view::TerminalView> for TerminalView {
    fn from(v: view::TerminalView) -> Self {
        TerminalView {
            info: v.info.into(),
            text: v.text,
            raw_b64: v.raw_b64,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum EvidenceLevel {
    Ok,
    Attention,
    Failing,
    Unknown,
}

impl From<view::EvidenceLevel> for EvidenceLevel {
    fn from(v: view::EvidenceLevel) -> Self {
        match v {
            view::EvidenceLevel::Ok => EvidenceLevel::Ok,
            view::EvidenceLevel::Attention => EvidenceLevel::Attention,
            view::EvidenceLevel::Failing => EvidenceLevel::Failing,
            view::EvidenceLevel::Unknown => EvidenceLevel::Unknown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum EvidenceState {
    Done,
    Waiting,
    Held,
    NotSeen,
    Unread,
    Unknown,
}

impl From<view::EvidenceState> for EvidenceState {
    fn from(v: view::EvidenceState) -> Self {
        match v {
            view::EvidenceState::Done => EvidenceState::Done,
            view::EvidenceState::Waiting => EvidenceState::Waiting,
            view::EvidenceState::Held => EvidenceState::Held,
            view::EvidenceState::NotSeen => EvidenceState::NotSeen,
            view::EvidenceState::Unread => EvidenceState::Unread,
            view::EvidenceState::Unknown => EvidenceState::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct EvidenceReasonView {
    pub kind: String,
    pub text: String,
}

impl From<view::EvidenceReasonView> for EvidenceReasonView {
    fn from(v: view::EvidenceReasonView) -> Self {
        Self {
            kind: v.kind,
            text: v.text,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct DeploymentView {
    pub name: String,
    pub repository: Option<String>,
    pub target: String,
    pub commit: String,
    pub short_commit: String,
    pub in_place: bool,
    pub wanted: Option<String>,
    pub waiting_why: Option<String>,
    pub waiting_since: Option<String>,
}

impl From<view::DeploymentView> for DeploymentView {
    fn from(v: view::DeploymentView) -> Self {
        Self {
            name: v.name,
            repository: v.repository,
            target: v.target,
            commit: v.commit,
            short_commit: v.short_commit,
            in_place: v.in_place,
            wanted: v.wanted,
            waiting_why: v.waiting_why,
            waiting_since: v.waiting_since,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct TargetView {
    pub target: String,
    pub level: EvidenceLevel,
    pub commit: String,
    pub short_commit: String,
    pub at: String,
    pub behind: Vec<String>,
}

impl From<view::TargetView> for TargetView {
    fn from(v: view::TargetView) -> Self {
        Self {
            target: v.target,
            level: v.level.into(),
            commit: v.commit,
            short_commit: v.short_commit,
            at: v.at,
            behind: v.behind,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct TakeView {
    pub input: String,
    pub level: EvidenceLevel,
    pub commit: String,
    pub short_commit: String,
    pub ended: String,
    pub at: String,
    pub said: String,
}

impl From<view::TakeView> for TakeView {
    fn from(v: view::TakeView) -> Self {
        Self {
            input: v.input,
            level: v.level.into(),
            commit: v.commit,
            short_commit: v.short_commit,
            ended: v.ended,
            at: v.at,
            said: v.said,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct RepoOverviewView {
    pub folder: String,
    pub name: String,
    pub level: EvidenceLevel,
    pub updated_at: String,
    pub checks_ok: u32,
    pub checks_attention: u32,
    pub checks_failing: u32,
    pub running_count: u32,
    pub default_target: String,
    pub targets: Vec<TargetView>,
    pub takes: Vec<TakeView>,
}

impl From<view::RepoOverviewView> for RepoOverviewView {
    fn from(v: view::RepoOverviewView) -> Self {
        Self {
            folder: v.folder,
            name: v.name,
            level: v.level.into(),
            updated_at: v.updated_at,
            checks_ok: v.checks_ok,
            checks_attention: v.checks_attention,
            checks_failing: v.checks_failing,
            running_count: v.running_count,
            default_target: v.default_target,
            targets: v.targets.into_iter().map(Into::into).collect(),
            takes: v.takes.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct EvidenceOverviewView {
    pub host_id: String,
    pub host_name: String,
    pub schema: String,
    pub at: String,
    pub level: EvidenceLevel,
    pub reasons: Vec<EvidenceReasonView>,
    pub held: Vec<String>,
    pub waiting: Vec<String>,
    pub deploying: Vec<DeploymentView>,
    pub repositories: Vec<RepoOverviewView>,
}

impl From<view::EvidenceOverviewView> for EvidenceOverviewView {
    fn from(v: view::EvidenceOverviewView) -> Self {
        Self {
            host_id: v.host_id,
            host_name: v.host_name,
            schema: v.schema,
            at: v.at,
            level: v.level.into(),
            reasons: v.reasons.into_iter().map(Into::into).collect(),
            held: v.held,
            waiting: v.waiting,
            deploying: v.deploying.into_iter().map(Into::into).collect(),
            repositories: v.repositories.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct StagePartView {
    pub who: String,
    pub state: EvidenceState,
    pub state_label: String,
    pub at: Option<String>,
    pub said: String,
}

impl From<view::StagePartView> for StagePartView {
    fn from(v: view::StagePartView) -> Self {
        Self {
            who: v.who,
            state: v.state.into(),
            state_label: v.state_label,
            at: v.at,
            said: v.said,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct StageView {
    pub stage: String,
    pub state: EvidenceState,
    pub state_label: String,
    pub said: String,
    pub parts: Vec<StagePartView>,
}

impl From<view::StageView> for StageView {
    fn from(v: view::StageView) -> Self {
        Self {
            stage: v.stage,
            state: v.state.into(),
            state_label: v.state_label,
            said: v.said,
            parts: v.parts.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ChangeDetailView {
    pub host_id: String,
    pub schema: String,
    pub folder: String,
    pub target: String,
    pub commit: String,
    pub short_commit: String,
    pub subject: String,
    pub stands: EvidenceState,
    pub stands_label: String,
    pub stages: Vec<StageView>,
}

impl From<view::ChangeDetailView> for ChangeDetailView {
    fn from(v: view::ChangeDetailView) -> Self {
        Self {
            host_id: v.host_id,
            schema: v.schema,
            folder: v.folder,
            target: v.target,
            commit: v.commit,
            short_commit: v.short_commit,
            subject: v.subject,
            stands: v.stands.into(),
            stands_label: v.stands_label,
            stages: v.stages.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ChannelEvidenceView {
    pub at: Option<String>,
    pub names: Option<String>,
    pub signed: bool,
    pub signed_by: Vec<String>,
}

impl From<view::ChannelEvidenceView> for ChannelEvidenceView {
    fn from(v: view::ChannelEvidenceView) -> Self {
        Self {
            at: v.at,
            names: v.names,
            signed: v.signed,
            signed_by: v.signed_by,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct RequirementView {
    pub name: String,
    pub met: bool,
    pub said: String,
    pub confined: Option<String>,
    pub signed_by: Option<String>,
    pub run: Option<String>,
    pub newest_failed: Option<bool>,
}

impl From<view::RequirementView> for RequirementView {
    fn from(v: view::RequirementView) -> Self {
        Self {
            name: v.name,
            met: v.met,
            said: v.said,
            confined: v.confined,
            signed_by: v.signed_by,
            run: v.run,
            newest_failed: v.newest_failed,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct EvidenceDetailView {
    pub host_id: String,
    pub schema: String,
    pub folder: String,
    pub target: String,
    pub commit: String,
    pub short_commit: String,
    pub complete: bool,
    pub admitted: bool,
    pub admission: Option<String>,
    pub admission_commit: Option<String>,
    pub require_confined: bool,
    pub gaps: Vec<String>,
    pub channel: Option<ChannelEvidenceView>,
    pub requirements: Vec<RequirementView>,
}

impl From<view::EvidenceDetailView> for EvidenceDetailView {
    fn from(v: view::EvidenceDetailView) -> Self {
        Self {
            host_id: v.host_id,
            schema: v.schema,
            folder: v.folder,
            target: v.target,
            commit: v.commit,
            short_commit: v.short_commit,
            complete: v.complete,
            admitted: v.admitted,
            admission: v.admission,
            admission_commit: v.admission_commit,
            require_confined: v.require_confined,
            gaps: v.gaps,
            channel: v.channel.map(Into::into),
            requirements: v.requirements.into_iter().map(Into::into).collect(),
        }
    }
}
