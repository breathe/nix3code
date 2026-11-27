//! Minimal Tailscale LocalAPI client: discovery plus `whois`.
//!
//! Discovery mirrors Tailscale's own `safesocket` package (safesocket_darwin.go, paths.go).

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

use base64::Engine;
use http_body_util::{BodyExt, Empty};
use hyper::body::Bytes;
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncWrite};

pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// Where LocalAPI lives on this machine, and how to authenticate to it.
#[derive(Debug, Clone)]
pub enum Endpoint {
    /// tailscaled's unix socket (Linux, or open-source tailscaled on macOS).
    /// Authorization is by peer credentials; any local user may read.
    Unix(PathBuf),
    /// macOS GUI variants (App Store, standalone): 127.0.0.1:<port> plus a token sent
    /// as the password of HTTP Basic auth.
    Tcp { port: u16, token: String },
}

#[derive(Debug)]
pub struct Peer {
    /// `UserProfile.LoginName`. For tagged nodes this is `tagged-devices`.
    pub login: String,
    /// `Node.Name`: the node's MagicDNS FQDN (with trailing dot).
    pub node: String,
    /// `Node.Tags`, e.g. `tag:server`. Empty for user-owned nodes.
    pub tags: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct WhoIsResponse {
    node: WhoIsNode,
    user_profile: WhoIsUser,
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
struct WhoIsUser {
    login_name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Status {
    #[serde(rename = "TailscaleIPs", default)]
    tailscale_ips: Option<Vec<IpAddr>>,
}

impl Endpoint {
    pub async fn discover() -> Result<Self, Error> {
        #[cfg(target_os = "macos")]
        {
            if let Some(ep) = macos_app_store().await {
                return Ok(ep);
            }
            if let Some(ep) = macos_standalone() {
                return Ok(ep);
            }
            let sock = PathBuf::from("/var/run/tailscaled.socket");
            if sock.exists() {
                return Ok(Endpoint::Unix(sock));
            }
            Err("no Tailscale LocalAPI found (App Store, standalone, or tailscaled)".into())
        }
        #[cfg(target_os = "linux")]
        {
            for p in ["/var/run/tailscale/tailscaled.sock", "/run/tailscale/tailscaled.sock"] {
                let sock = PathBuf::from(p);
                if sock.exists() {
                    return Ok(Endpoint::Unix(sock));
                }
            }
            Err("tailscaled socket not found".into())
        }
    }

    pub async fn whois(&self, addr: SocketAddr) -> Result<Peer, Error> {
        let body = self.get(&format!("/localapi/v0/whois?addr={addr}")).await?;
        let r: WhoIsResponse = serde_json::from_slice(&body)?;
        Ok(Peer {
            login: r.user_profile.login_name,
            node: r.node.name,
            tags: r.node.tags.unwrap_or_default(),
        })
    }

    /// This node's own tailnet addresses.
    pub async fn self_ips(&self) -> Result<Vec<IpAddr>, Error> {
        let body = self.get("/localapi/v0/status?peers=false").await?;
        let s: Status = serde_json::from_slice(&body)?;
        Ok(s.tailscale_ips.unwrap_or_default())
    }

    async fn get(&self, path_and_query: &str) -> Result<Bytes, Error> {
        // LocalAPI insists on this Host header regardless of transport.
        let mut req = Request::get(path_and_query).header("Host", "local-tailscaled.sock");
        match self {
            Endpoint::Unix(path) => {
                let io = tokio::net::UnixStream::connect(path).await?;
                send(io, req.body(Empty::new())?).await
            }
            Endpoint::Tcp { port, token } => {
                let cred = base64::engine::general_purpose::STANDARD.encode(format!(":{token}"));
                req = req.header("Authorization", format!("Basic {cred}"));
                let io = tokio::net::TcpStream::connect(("127.0.0.1", *port)).await?;
                send(io, req.body(Empty::new())?).await
            }
        }
    }
}

async fn send<IO>(io: IO, req: Request<Empty<Bytes>>) -> Result<Bytes, Error>
where
    IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(io)).await?;
    tokio::spawn(conn);
    let res = sender.send_request(req).await?;
    let status = res.status();
    let body = res.into_body().collect().await?.to_bytes();
    if status != StatusCode::OK {
        return Err(format!("LocalAPI {status}: {}", String::from_utf8_lossy(&body).trim()).into());
    }
    Ok(body)
}

/// App Store variant: the network extension (process `IPNExtension`) keeps a file named
/// `sameuserproof-<port>-<token>` open inside its group container. The container itself is
/// TCC-protected, so like Tailscale's CLI we read the name from `lsof` instead of listing it.
#[cfg(target_os = "macos")]
async fn macos_app_store() -> Option<Endpoint> {
    let uid = unsafe { libc::getuid() };
    let out = tokio::process::Command::new("/usr/sbin/lsof")
        .args(["-n", "-a", &format!("-u{uid}"), "-c", "IPNExtension", "-F", "n"])
        .output()
        .await
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines().find_map(|line| {
        let (_, rest) = line.split_once(".tailscale.ipn.macos/sameuserproof-")?;
        let (port, token) = rest.split_once('-')?;
        Some(Endpoint::Tcp { port: port.parse().ok()?, token: token.to_owned() })
    })
}

/// Standalone (notarized, system extension) variant: `/Library/Tailscale/ipnport` is a symlink
/// whose target is the port; `/Library/Tailscale/sameuserproof-<port>` holds the token and is
/// readable by the `admin` group.
#[cfg(target_os = "macos")]
fn macos_standalone() -> Option<Endpoint> {
    let dir = std::path::Path::new("/Library/Tailscale");
    let port = std::fs::read_link(dir.join("ipnport")).ok()?;
    let port = port.to_str()?;
    let token = std::fs::read_to_string(dir.join(format!("sameuserproof-{port}"))).ok()?;
    let token = token.trim();
    if token.is_empty() {
        return None;
    }
    // Files can be stale after a crash; Tailscale's CLI dials the port first, so do we.
    std::net::TcpStream::connect(("127.0.0.1", port.parse().ok()?)).ok()?;
    Some(Endpoint::Tcp { port: port.parse().ok()?, token: token.to_owned() })
}
