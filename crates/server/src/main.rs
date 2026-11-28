//! `nix-code`: the server, and the local half of device enrolment.
//!
//!   nix-code serve [--port N]          serve on this node's tailnet address
//!   nix-code devices list
//!   nix-code devices approve <code>    approve the device showing this code
//!   nix-code devices revoke <key>      revoke a device by (a prefix of) its key
//!
//! State lives in `$NIX_CODE_HOME` (default `~/.nix-code`). The agent binary comes from
//! `NIX_CODE_CLAUDE`, an absolute store path set by the Nix package or the dev shell.

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use nc_server::listener::{self, Server};
use nc_server::tailnet::{Identify, LocalApi};
use nc_server::{Config, Engine, ProcessLauncher};
use nc_store::Store;
use nc_trust::{Authority, Verifier, unix_now};

const DEFAULT_PORT: u16 = 7341;

type Error = Box<dyn std::error::Error + Send + Sync>;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args.as_slice() {
        ["serve", rest @ ..] => serve(rest).await,
        ["devices", "list"] => devices_list(),
        ["devices", "approve", code] => devices_approve(code),
        ["devices", "revoke", key] => devices_revoke(key),
        _ => {
            eprintln!(
                "usage: nix-code serve [--port N] | devices list | devices approve <code> | devices revoke <key>"
            );
            std::process::exit(2);
        }
    };
    if let Err(e) = result {
        eprintln!("nix-code: {e}");
        std::process::exit(1);
    }
}

fn home() -> PathBuf {
    match std::env::var_os("NIX_CODE_HOME") {
        Some(h) => PathBuf::from(h),
        None => PathBuf::from(std::env::var_os("HOME").expect("HOME")).join(".nix-code"),
    }
}

fn now_ms() -> i64 {
    (unix_now() * 1000) as i64
}

async fn serve(rest: &[&str]) -> Result<(), Error> {
    let port = match rest {
        [] => DEFAULT_PORT,
        ["--port", p] => p.parse()?,
        _ => return Err("serve takes only --port N".into()),
    };
    let home = home();
    std::fs::create_dir_all(&home)?;
    let claude = PathBuf::from(
        std::env::var("NIX_CODE_CLAUDE")
            .map_err(|_| "NIX_CODE_CLAUDE is not set (the Nix package or dev shell sets it)")?,
    );
    if !claude.is_absolute() {
        return Err("NIX_CODE_CLAUDE must be an absolute path".into());
    }

    let tailnet = Arc::new(LocalApi::default());
    let me = tailnet
        .self_node()
        .await
        .map_err(|e| format!("asking Tailscale about this node: {e}"))?;
    let ip = me
        .ips
        .iter()
        .find(|ip| matches!(ip, IpAddr::V4(_)))
        .copied()
        .ok_or("this node has no tailnet IPv4 address")?;

    let cfg = Config {
        home: home.clone(),
        claude,
        env: login_env().await,
        permission_mode: "default".into(),
        interrupt_grace: Duration::from_secs(10),
    };
    let engine = Engine::open(cfg, Arc::new(ProcessLauncher))?;
    engine.recover().await?;

    let authority = root_key(&home.join("root.key"))?;
    let verifier = Verifier::new(authority.public(), unix_now());
    let identify: Arc<dyn Identify> = tailnet;
    let server = Arc::new(Server {
        engine: engine.clone(),
        authority,
        verifier,
        owner: me.login.clone(),
        identify,
    });

    let addr = SocketAddr::new(ip, port);
    let socket = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(%addr, owner = %me.login, home = %home.display(), "serving");
    listener::serve(socket, server, shutdown_signal()).await?;
    tracing::info!("shutting down: leaving running turns for the next start");
    engine.shutdown().await;
    Ok(())
}

async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
    let mut int = signal(SignalKind::interrupt()).expect("SIGINT handler");
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
}

/// The server's root key, created on first start, readable only by the user.
fn root_key(path: &Path) -> Result<Authority, Error> {
    if let Ok(hex_key) = std::fs::read_to_string(path) {
        return Ok(Authority::from_bytes(&hex::decode(hex_key.trim())?)?);
    }
    let auth = Authority::generate();
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(hex::encode(auth.to_bytes()).as_bytes())?;
    tracing::info!(path = %path.display(), "created the root key");
    Ok(auth)
}

/// The user's login-shell environment, so agents get the PATH a terminal would. Falls back to
/// this process's environment (a launchd agent's is minimal).
async fn login_env() -> Vec<(String, String)> {
    let shell = user_shell().unwrap_or_else(|| "/bin/sh".into());
    let run = tokio::process::Command::new(&shell)
        .args(["-l", "-c", "env -0"])
        .stdin(std::process::Stdio::null())
        .output();
    match tokio::time::timeout(Duration::from_secs(10), run).await {
        Ok(Ok(out)) if out.status.success() => {
            let env: Vec<(String, String)> = out
                .stdout
                .split(|b| *b == 0)
                .filter_map(|kv| {
                    let kv = std::str::from_utf8(kv).ok()?;
                    let (k, v) = kv.split_once('=')?;
                    Some((k.to_owned(), v.to_owned()))
                })
                .collect();
            tracing::info!(shell = %shell, vars = env.len(), "captured the login-shell environment");
            env
        }
        other => {
            tracing::warn!(shell = %shell, result = ?other.map(|r| r.map(|o| o.status)), "login shell failed; using this process's environment");
            std::env::vars().collect()
        }
    }
}

fn user_shell() -> Option<String> {
    // SAFETY: getpwuid returns a pointer into static storage or null; we copy the string out
    // before any other call could overwrite it.
    #[allow(unsafe_code)]
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if pw.is_null() || (*pw).pw_shell.is_null() {
            return None;
        }
        std::ffi::CStr::from_ptr((*pw).pw_shell)
            .to_str()
            .ok()
            .map(str::to_owned)
    }
}

fn store() -> Result<Store, Error> {
    let path = home().join("state.sqlite");
    if !path.exists() {
        return Err(format!(
            "no nix-code state at {} (start the server once first)",
            path.display()
        )
        .into());
    }
    Ok(Store::open(&path)?)
}

fn devices_list() -> Result<(), Error> {
    for d in store()?.devices()? {
        let state = if d.revoked_at.is_some() {
            "revoked"
        } else {
            "active"
        };
        println!(
            "{}  {state:7}  {}  {}",
            hex::encode(&d.key),
            d.user,
            d.label
        );
    }
    Ok(())
}

fn devices_approve(code: &str) -> Result<(), Error> {
    match store()?.approve_enrolment(code, now_ms())? {
        Some(e) => {
            println!(
                "approved {:?} for {} (key {}…)",
                e.label,
                e.user,
                &hex::encode(&e.device_key)[..16]
            );
            println!("the device finishes enrolling on its next poll");
            Ok(())
        }
        None => Err(format!(
            "no pending enrolment with code {code} (codes expire after 10 minutes)"
        )
        .into()),
    }
}

fn devices_revoke(prefix: &str) -> Result<(), Error> {
    let s = store()?;
    let prefix = prefix.to_lowercase();
    let matching: Vec<_> = s
        .devices()?
        .into_iter()
        .filter(|d| hex::encode(&d.key).starts_with(&prefix))
        .collect();
    match matching.as_slice() {
        [d] => {
            if s.revoke_device(&d.key, now_ms())? {
                println!("revoked {} ({})", d.label, d.user);
            } else {
                println!("{} was already revoked", d.label);
            }
            Ok(())
        }
        [] => Err(format!("no device key starts with {prefix}").into()),
        _ => Err(format!(
            "{} devices match {prefix}; give more of the key",
            matching.len()
        )
        .into()),
    }
}
