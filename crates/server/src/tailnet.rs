//! Who is on the other end: Tailscale's LocalAPI, on the system daemon.
//!
//! Discovery mirrors Tailscale's own CLI (see `spikes/tailscale-whois/README.md`): on macOS the
//! App Store extension's `sameuserproof` port and token from `lsof`, then the standalone
//! variant's files, then the open-source daemon's socket; on Linux the daemon's socket. The
//! endpoint is cached and found again after a failure (the port and token change when the
//! extension restarts).

use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Mutex;

use base64::Engine as _;
use http_body_util::{BodyExt, Empty};
use hyper::body::Bytes;
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use nc_trust::Peer;
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncWrite};

pub type Error = Box<dyn std::error::Error + Send + Sync>;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Tells the listener who a connection's peer is. Tests use a fixed answer.
pub trait Identify: Send + Sync + 'static {
    fn whois(&self, addr: SocketAddr) -> BoxFuture<'_, Result<Peer, Error>>;
}

/// This node, as Tailscale sees it.
#[derive(Debug, Clone)]
pub struct SelfNode {
    pub ips: Vec<IpAddr>,
    /// The login of the user this node belongs to. For a tagged node this is Tailscale's
    /// placeholder (`tagged-devices`): such a node has no owner of its own.
    pub login: String,
    pub tags: Vec<String>,
}

#[derive(Debug, Clone)]
enum Endpoint {
    Unix(PathBuf),
    /// macOS GUI variants: 127.0.0.1:<port>, with the token as Basic auth's password.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Tcp {
        port: u16,
        token: String,
    },
}

/// The system daemon's LocalAPI.
#[derive(Default)]
pub struct LocalApi {
    endpoint: Mutex<Option<Endpoint>>,
}

impl Identify for LocalApi {
    fn whois(&self, addr: SocketAddr) -> BoxFuture<'_, Result<Peer, Error>> {
        Box::pin(async move {
            let body = self.get(&format!("/localapi/v0/whois?addr={addr}")).await?;
            let r: WhoIs = serde_json::from_slice(&body)?;
            let tags = r.node.tags.unwrap_or_default();
            Ok(Peer {
                node: r.node.name,
                // Tagged nodes have no user; their profile says "tagged-devices".
                user: tags.is_empty().then_some(r.user_profile.login_name),
                tags,
            })
        })
    }
}

impl LocalApi {
    pub async fn self_node(&self) -> Result<SelfNode, Error> {
        let body = self.get("/localapi/v0/status?peers=false").await?;
        let s: Status = serde_json::from_slice(&body)?;
        let me = s.self_.ok_or("LocalAPI status has no Self")?;
        let login = s
            .user
            .and_then(|users| {
                users
                    .into_iter()
                    .find(|(id, _)| *id == me.user_id.to_string())
                    .map(|(_, u)| u.login_name)
            })
            .ok_or("LocalAPI status names no user for this node")?;
        Ok(SelfNode {
            ips: me.tailscale_ips.unwrap_or_default(),
            login,
            tags: me.tags.unwrap_or_default(),
        })
    }

    async fn get(&self, path: &str) -> Result<Bytes, Error> {
        let cached = self.endpoint.lock().unwrap().clone();
        let endpoint = match cached {
            Some(e) => e,
            None => discover().await?,
        };
        match request(&endpoint, path).await {
            Ok(body) => {
                *self.endpoint.lock().unwrap() = Some(endpoint);
                Ok(body)
            }
            Err(Failure::Status(code, msg)) if code == StatusCode::NOT_FOUND => {
                Err(format!("not a tailnet peer: {msg}").into())
            }
            Err(_) => {
                // The extension may have restarted with a new port and token.
                let endpoint = discover().await?;
                let body = request(&endpoint, path)
                    .await
                    .map_err(Failure::into_error)?;
                *self.endpoint.lock().unwrap() = Some(endpoint);
                Ok(body)
            }
        }
    }
}

enum Failure {
    Io(Error),
    Status(StatusCode, String),
}

impl Failure {
    fn into_error(self) -> Error {
        match self {
            Failure::Io(e) => e,
            Failure::Status(code, msg) => format!("LocalAPI {code}: {msg}").into(),
        }
    }
}

async fn request(endpoint: &Endpoint, path: &str) -> Result<Bytes, Failure> {
    // LocalAPI insists on this Host header on every transport.
    let mut req = Request::get(path).header("Host", "local-tailscaled.sock");
    let io_err = |e: std::io::Error| Failure::Io(e.into());
    match endpoint {
        Endpoint::Unix(path) => {
            let io = tokio::net::UnixStream::connect(path)
                .await
                .map_err(io_err)?;
            send(
                io,
                req.body(Empty::new()).map_err(|e| Failure::Io(e.into()))?,
            )
            .await
        }
        Endpoint::Tcp { port, token } => {
            let cred = base64::engine::general_purpose::STANDARD.encode(format!(":{token}"));
            req = req.header("Authorization", format!("Basic {cred}"));
            let io = tokio::net::TcpStream::connect(("127.0.0.1", *port))
                .await
                .map_err(io_err)?;
            send(
                io,
                req.body(Empty::new()).map_err(|e| Failure::Io(e.into()))?,
            )
            .await
        }
    }
}

async fn send<IO>(io: IO, req: Request<Empty<Bytes>>) -> Result<Bytes, Failure>
where
    IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(io))
        .await
        .map_err(|e| Failure::Io(e.into()))?;
    tokio::spawn(conn);
    let res = sender
        .send_request(req)
        .await
        .map_err(|e| Failure::Io(e.into()))?;
    let status = res.status();
    let body = res
        .into_body()
        .collect()
        .await
        .map_err(|e| Failure::Io(e.into()))?
        .to_bytes();
    if status != StatusCode::OK {
        return Err(Failure::Status(
            status,
            String::from_utf8_lossy(&body).trim().to_owned(),
        ));
    }
    Ok(body)
}

async fn discover() -> Result<Endpoint, Error> {
    #[cfg(target_os = "macos")]
    {
        if let Some(e) = macos_app_store().await {
            return Ok(e);
        }
        if let Some(e) = macos_standalone() {
            return Ok(e);
        }
        let sock = PathBuf::from("/var/run/tailscaled.socket");
        if sock.exists() {
            return Ok(Endpoint::Unix(sock));
        }
        Err("no Tailscale LocalAPI found (App Store, standalone, or tailscaled)".into())
    }
    #[cfg(not(target_os = "macos"))]
    {
        for p in [
            "/var/run/tailscale/tailscaled.sock",
            "/run/tailscale/tailscaled.sock",
        ] {
            if std::path::Path::new(p).exists() {
                return Ok(Endpoint::Unix(p.into()));
            }
        }
        Err("tailscaled socket not found".into())
    }
}

/// The App Store extension keeps `…/sameuserproof-<port>-<token>` open in its TCC-protected
/// group container; `lsof` on the extension is the only way to read the name.
#[cfg(target_os = "macos")]
async fn macos_app_store() -> Option<Endpoint> {
    // SAFETY: getuid has no preconditions and cannot fail.
    #[allow(unsafe_code)]
    let uid = unsafe { libc::getuid() };
    let out = tokio::process::Command::new("/usr/sbin/lsof")
        .args([
            "-n",
            "-a",
            &format!("-u{uid}"),
            "-c",
            "IPNExtension",
            "-F",
            "n",
        ])
        .output()
        .await
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|line| {
            let (_, rest) = line.split_once(".tailscale.ipn.macos/sameuserproof-")?;
            let (port, token) = rest.split_once('-')?;
            Some(Endpoint::Tcp {
                port: port.parse().ok()?,
                token: token.to_owned(),
            })
        })
}

#[cfg(target_os = "macos")]
fn macos_standalone() -> Option<Endpoint> {
    let dir = std::path::Path::new("/Library/Tailscale");
    let port = std::fs::read_link(dir.join("ipnport")).ok()?;
    let port = port.to_str()?.to_owned();
    let token = std::fs::read_to_string(dir.join(format!("sameuserproof-{port}"))).ok()?;
    let port: u16 = port.parse().ok()?;
    // The files can be stale after a crash; dial first, as Tailscale's CLI does.
    std::net::TcpStream::connect(("127.0.0.1", port)).ok()?;
    Some(Endpoint::Tcp {
        port,
        token: token.trim().to_owned(),
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct WhoIs {
    node: WhoIsNode,
    user_profile: Profile,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct WhoIsNode {
    name: String,
    #[serde(default)]
    tags: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Profile {
    login_name: String,
}

#[derive(Deserialize)]
struct Status {
    #[serde(rename = "Self")]
    self_: Option<StatusSelf>,
    #[serde(rename = "User")]
    user: Option<std::collections::HashMap<String, Profile>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct StatusSelf {
    #[serde(rename = "UserID")]
    user_id: u64,
    #[serde(rename = "TailscaleIPs", default)]
    tailscale_ips: Option<Vec<IpAddr>>,
    #[serde(default)]
    tags: Option<Vec<String>>,
}
