//! `nix3code`: the server, and the local half of device enrollment.
//!
//!   nix3code serve [--port N] [--owner LOGIN]
//!                                      serve on this node's tailnet address; a tagged node
//!                                      (a server joined by tag) needs --owner once
//!   nix3code devices list
//!   nix3code devices approve <code>    approve the device showing this code
//!   nix3code devices revoke <key>      revoke a device by (a prefix of) its key
//!   nix3code service install           run the server at login: a launchd user agent on
//!                                      macOS, a systemd user service on Linux
//!   nix3code service uninstall
//!
//! State lives in `$NIX3CODE_HOME` (default `~/.nix3code`). The agent binary is the pinned
//! `claude` whose store path the Nix package compiles in; `NIX3CODE_CLAUDE` (set by the dev
//! shell) names another absolute path. `git` is found the same way (`NIX3CODE_GIT`).

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use nc_acp::AntigravityProvider;
use nc_agent::Provider;
use nc_claude::ClaudeProvider;
use nc_codex::CodexProvider;
use nc_server::listener::{self, Server};
use nc_server::tailnet::{Identify, LocalApi};
use nc_server::{Config, ConfinementMode, Engine};
use nc_store::Store;
use nc_trust::{Authority, Verifier, unix_now};

mod service;

const DEFAULT_PORT: u16 = 7341;

type Error = Box<dyn std::error::Error + Send + Sync>;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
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
        ["grants", "external", thread, key] => (|| -> Result<(), Error> {
            let key = hex::decode(key)?;
            let grant = store()?.grant_external(thread, &key, now_ms())?;
            println!(
                "Granted {} for 30 minutes on thread {}. Revoke with nix3code grants revoke {}",
                grant.id, thread, grant.id
            );
            Ok(())
        })(),
        ["grants", "list"] => grants_list(),
        ["grants", "revoke", id] => grants_revoke(id),
        ["turns"] => turns(),
        ["usage", rest @ ..] => usage_report(rest),
        ["schedules", rest @ ..] => schedules_cmd(rest),
        ["domains"] => domains_list(),
        ["domain", "run", name, "--", command @ ..] if !command.is_empty() => {
            domain_run(name, command)
        }
        ["service", "install"] => service_install(),
        ["service", "uninstall"] => service::uninstall(),
        ["shell-refresh", mode @ ("current" | "last")] => {
            nc_server::mcp::refresh_shell(*mode == "last").await
        }
        ["mcp-bridge"] => nc_server::mcp::run_bridge().await,
        _ => {
            eprintln!(
                "usage: nix3code serve [--port N] [--owner LOGIN] [--config PATH] [--allow-unconfined] | devices list | devices approve <code> | devices revoke <key> | grants external <thread> <public-key> | grants list | grants revoke <id> | turns | usage [--hours N] | schedules [--all] [--thread <id>] | schedules cancel <id> | domains | domain run <name> -- <command> | service install | service uninstall | mcp-bridge"
            );
            std::process::exit(2);
        }
    };
    if let Err(e) = result {
        eprintln!("nix3code: {e}");
        std::process::exit(1);
    }
}

fn home() -> PathBuf {
    match std::env::var_os("NIX3CODE_HOME") {
        Some(h) => PathBuf::from(h),
        None => PathBuf::from(std::env::var_os("HOME").expect("HOME")).join(".nix3code"),
    }
}

/// Stable tool paths compiled in by the Nix package. Provable is pinned separately.
const PINNED_CLAUDE: Option<&str> = option_env!("NIX3CODE_PINNED_CLAUDE");
const PINNED_AGY: Option<&str> = option_env!("NIX3CODE_PINNED_AGY");
const PINNED_CODEX: Option<&str> = option_env!("NIX3CODE_PINNED_CODEX");
const PINNED_GIT: Option<&str> = option_env!("NIX3CODE_PINNED_GIT");
const PINNED_BWRAP: Option<&str> = option_env!("NIX3CODE_PINNED_BWRAP");

/// A tool the server runs: the path in `variable`, or the one this build pins; always an
/// absolute path, never a PATH lookup.
fn tool(name: &str, variable: &str, pinned: Option<&str>) -> Result<PathBuf, Error> {
    let path = match std::env::var(variable) {
        Ok(p) => PathBuf::from(p),
        Err(_) => PathBuf::from(pinned.ok_or_else(|| {
            format!(
                "no {name}: this build pins none and {variable} is not set \
                 (use the Nix package or the dev shell)"
            )
        })?),
    };
    if !path.is_absolute() {
        return Err(format!("{variable} must be an absolute path").into());
    }
    Ok(path)
}

fn claude() -> Result<PathBuf, Error> {
    tool("claude", "NIX3CODE_CLAUDE", PINNED_CLAUDE)
}

fn agy() -> Result<PathBuf, Error> {
    tool("agy", "NIX3CODE_AGY", PINNED_AGY)
}

fn codex() -> Result<PathBuf, Error> {
    tool("codex", "NIX3CODE_CODEX", PINNED_CODEX)
}

fn git() -> Result<PathBuf, Error> {
    tool("git", "NIX3CODE_GIT", PINNED_GIT)
}

fn provable() -> Result<Option<PathBuf>, Error> {
    resolve_provable(
        std::env::var_os("NIX3CODE_PROVABLE").map(PathBuf::from),
        option_env!("NIX3CODE_PACKAGED").is_some(),
        std::env::current_exe,
    )
}

fn resolve_provable(
    explicit: Option<PathBuf>,
    packaged: bool,
    executable: impl FnOnce() -> std::io::Result<PathBuf>,
) -> Result<Option<PathBuf>, Error> {
    if let Some(path) = explicit {
        if !path.is_absolute() {
            return Err("NIX3CODE_PROVABLE must be an absolute path".into());
        }
        return Ok(Some(path));
    }
    if !packaged {
        return Ok(None);
    }
    // Resolve profile links before locating the package's own immutable pin.
    let exe = executable()?.canonicalize()?;
    let pin = exe
        .parent()
        .and_then(Path::parent)
        .ok_or("missing package root")?
        .join("libexec/provable");
    let target = std::fs::read_link(&pin)
        .map_err(|e| format!("cannot read packaged Provable pin {}: {e}", pin.display()))?;
    if !target.is_absolute() || !target.is_file() {
        return Err(format!("invalid packaged Provable pin {}", pin.display()).into());
    }
    Ok(Some(target))
}

fn bwrap() -> Result<Option<PathBuf>, Error> {
    match std::env::var("NIX3CODE_BWRAP") {
        Ok(p) if !p.is_empty() => {
            let path = PathBuf::from(p);
            if !path.is_absolute() {
                return Err("NIX3CODE_BWRAP must be an absolute path".into());
            }
            Ok(Some(path))
        }
        _ => Ok(PINNED_BWRAP.filter(|s| !s.is_empty()).map(PathBuf::from)),
    }
}

fn service_install() -> Result<(), Error> {
    // Only a tool this build does not pin needs its path written into the service.
    let mut tools = vec![];
    for (variable, path, pinned) in [
        ("NIX3CODE_CLAUDE", claude()?, PINNED_CLAUDE),
        ("NIX3CODE_AGY", agy()?, PINNED_AGY),
        ("NIX3CODE_CODEX", codex()?, PINNED_CODEX),
        ("NIX3CODE_GIT", git()?, PINNED_GIT),
    ] {
        if pinned.map(Path::new) != Some(path.as_path()) {
            tools.push((variable.to_owned(), path.to_string_lossy().into_owned()));
        }
    }
    if let Some(p) = provable()?
        && std::env::var_os("NIX3CODE_PROVABLE").is_some()
    {
        tools.push((
            "NIX3CODE_PROVABLE".to_owned(),
            p.to_string_lossy().into_owned(),
        ));
    }
    service::install(&home(), tools, std::env::var_os("NIX3CODE_HOME").is_some())
}

fn now_ms() -> i64 {
    (unix_now() * 1000) as i64
}

async fn serve(rest: &[&str]) -> Result<(), Error> {
    let mut port = DEFAULT_PORT;
    let mut owner_arg = None;
    let mut config_arg: Option<PathBuf> = None;
    let mut allow_unconfined = false;
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        match *a {
            "--port" => {
                let p = it.next().ok_or("--port requires a value")?;
                port = p.parse()?;
            }
            "--owner" => {
                let o = it.next().ok_or("--owner requires a value")?;
                owner_arg = Some(o.to_string());
            }
            "--config" => {
                let c = it.next().ok_or("--config requires a path")?;
                config_arg = Some(PathBuf::from(c));
            }
            "--allow-unconfined" => {
                allow_unconfined = true;
            }
            _ => {
                return Err(
                    "serve takes --port N, --owner LOGIN, --config PATH, and optional --allow-unconfined"
                        .into(),
                );
            }
        }
    }
    let home = home();
    std::fs::create_dir_all(&home)?;
    let claude = claude()?;
    let agy = agy()?;
    let codex = codex()?;
    let git = git()?;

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
    let owner = owner(&home, &me, owner_arg)?;

    let providers: Vec<Arc<dyn Provider>> = vec![
        Arc::new(ClaudeProvider::new(claude.clone(), home.join("shims"))),
        Arc::new(AntigravityProvider::new(agy)),
        Arc::new(CodexProvider::new(codex)),
    ];
    let env = login_env().await;
    let declarative = nc_server::config_file::load_server_config(config_arg.as_deref(), &env)?;
    let cfg = Config {
        home: home.clone(),
        claude,
        git,
        env,
        permission_mode: "default".into(),
        interrupt_grace: Duration::from_secs(10),
    };
    let engine = Engine::open_with_providers(cfg, providers)?;
    if let Some(provable_bin) = provable()? {
        engine.set_provable(provable_bin);
    }
    if let Some(bwrap_bin) = bwrap()? {
        engine.set_bwrap(bwrap_bin);
    }
    if allow_unconfined {
        tracing::warn!(
            "starting nix3code with --allow-unconfined: agent CLIs will NOT be OS-confined"
        );
        engine.set_confinement_mode(ConfinementMode::Disabled);
    }
    if let Some((path, server_cfg)) = declarative {
        engine.apply_declarative_config(&server_cfg)?;
        tracing::info!(config = %path.display(), "applied declarative nix3code.server.v1 config (Settings read-only)");
    }
    engine.recover().await?;
    engine.check_accounts();

    let authority = root_key(&home.join("root.key"))?;
    let verifier = Verifier::new(authority.public(), unix_now());
    let identify: Arc<dyn Identify> = tailnet;
    let server = Arc::new(Server::new(
        engine.clone(),
        authority,
        verifier,
        owner.clone(),
        identify,
    ));

    let mcp_listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await?;
    let mcp_addr = mcp_listener.local_addr()?;
    if let Ok(exe) = std::env::current_exe() {
        server.attach_mcp_bridge(mcp_addr, exe);
    }
    let mcp_server = server.clone();
    tokio::spawn(async move {
        if let Err(e) = listener::serve_mcp(mcp_listener, mcp_server).await {
            tracing::warn!(error = %e, "local MCP listener exited");
        }
    });

    let addr = SocketAddr::new(ip, port);
    let socket = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(%addr, %mcp_addr, %owner, home = %home.display(), "serving");
    listener::serve(socket, server, shutdown_signal()).await?;
    tracing::info!("shutting down: leaving running turns for the next start");
    engine.shutdown().await;
    Ok(())
}

/// Who may enroll devices. A user-owned node belongs to its Tailscale user. A tagged node (a
/// server joined by tag, with no user of its own) is told once with `--owner` and remembers it
/// in `<home>/owner`; a later `--owner` that differs is refused rather than silently handing
/// the server to someone else.
fn owner(
    home: &Path,
    me: &nc_server::tailnet::SelfNode,
    arg: Option<String>,
) -> Result<String, Error> {
    let file = home.join("owner");
    let saved = std::fs::read_to_string(&file)
        .ok()
        .map(|s| s.trim().to_owned());
    if me.tags.is_empty() {
        if let Some(arg) = arg.filter(|a| *a != me.login) {
            return Err(format!(
                "this node belongs to {}; --owner {arg} doesn't match",
                me.login
            )
            .into());
        }
        return Ok(me.login.clone());
    }
    match (saved, arg) {
        (Some(s), Some(a)) if s != a => Err(format!("this server's owner is {s} ({}); refusing --owner {a}", file.display()).into()),
        (Some(s), _) => Ok(s),
        (None, Some(a)) => {
            std::fs::write(&file, &a)?;
            tracing::info!(owner = %a, tags = ?me.tags, "tagged node: recorded the owner");
            Ok(a)
        }
        (None, None) => Err(format!(
            "this node is tagged ({}) and has no user of its own; start it once with --owner <your tailnet login>",
            me.tags.join(", ")
        )
        .into()),
    }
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
            "no nix3code state at {} (start the server once first)",
            path.display()
        )
        .into());
    }
    Ok(Store::open(&path)?)
}

/// Says how many turns are running and exits 75 when any is: what puts a new build into
/// place asks first, so a restart never ends an agent's turn.
fn turns() -> Result<(), Error> {
    let path = home().join("state.sqlite");
    let running = if path.exists() {
        Store::running_turns(&path)?
    } else {
        0
    };
    println!("{running} running");
    if running > 0 {
        std::process::exit(75);
    }
    Ok(())
}

fn domains_list() -> Result<(), Error> {
    let shell = store()?.shell()?;
    let here: Vec<(String, String)> = std::env::vars().collect();
    for d in &shell.domains {
        let logins: Vec<&str> = shell
            .accounts
            .iter()
            .filter(|a| a.domain_id.as_deref() == Some(d.id.as_str()))
            .map(|a| a.label.as_str())
            .collect();
        println!("{}", d.name);
        println!("  logins       {}", logins.join(", "));
        for a in nc_server::domain::check(d, &here).authorities {
            let state = if a.had { "had" } else { "not had" };
            println!(
                "  authority    {} ({}): {state}: {}",
                a.name, a.family, a.detail
            );
        }
        for root in &d.roots {
            println!("  directory    {root}");
        }
    }
    Ok(())
}

/// Run a command as an agent of the domain would: with the domain's authorities and none
/// of this shell's credentials. For seeing what its agents see.
fn domain_run(name: &str, command: &[&str]) -> Result<(), Error> {
    use std::os::unix::process::CommandExt;
    let shell = store()?.shell()?;
    let domain = shell
        .domains
        .iter()
        .find(|d| d.name == name)
        .ok_or_else(|| format!("no domain named {name}"))?;
    let here: Vec<(String, String)> = std::env::vars().collect();
    let run = nc_server::domain::environment(Some(domain), &here);
    for missing in &run.missing {
        eprintln!("nix3code: not given {missing}");
    }
    let failed = std::process::Command::new(command[0])
        .args(&command[1..])
        .env_clear()
        .envs(run.env)
        .exec();
    Err(format!("{}: {failed}", command[0]).into())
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

fn usage_report(args: &[&str]) -> Result<(), Error> {
    let window_hours: Option<u32> = match args {
        [] => None,
        ["--hours", raw] => {
            let n: u32 = raw
                .parse()
                .map_err(|_| format!("invalid --hours value {raw:?}"))?;
            if !(1..=8760).contains(&n) {
                return Err("--hours must be between 1 and 8760".into());
            }
            Some(n)
        }
        _ => return Err("usage: nix3code usage [--hours N]".into()),
    };
    let since_ms = window_hours.map(|h| now_ms().saturating_sub(i64::from(h) * 3_600_000));
    let u = store()?.usage_summary(since_ms, None, None)?;
    match window_hours {
        Some(h) => println!("Usage (last {h}h):"),
        None => println!("Usage (all time):"),
    }
    println!(
        "  turns: {} total ({} completed, {} failed, {} interrupted, {} running)",
        u.total_turns, u.completed_turns, u.failed_turns, u.interrupted_turns, u.running_turns
    );
    println!(
        "  cost:  ${:.4} ({} of {} turns reported cost)",
        u.total_cost_usd, u.turns_with_cost, u.total_turns
    );
    if !u.by_provider.is_empty() {
        println!("  by provider:");
        for p in &u.by_provider {
            println!(
                "    {:<12} {:>5} turns  ${:.4} ({} with cost)",
                p.provider, p.turns, p.cost_usd, p.turns_with_cost
            );
        }
    }
    if !u.by_model.is_empty() {
        println!("  by model:");
        for m in &u.by_model {
            println!(
                "    {:<12} {:<28} {:>5} turns  ${:.4}",
                m.provider, m.model, m.turns, m.cost_usd
            );
        }
    }
    if !u.by_project.is_empty() {
        println!("  by project:");
        for p in &u.by_project {
            println!(
                "    {:<24} {:>5} turns  ${:.4}",
                p.project_name, p.turns, p.cost_usd
            );
        }
    }
    Ok(())
}

fn schedules_cmd(args: &[&str]) -> Result<(), Error> {
    if let ["cancel", id] = args {
        let cancelled = store()?.cancel_schedule(id, None, None, now_ms(), "user_cancelled")?;
        if cancelled {
            println!("cancelled schedule {id}");
            return Ok(());
        }
        return Err(format!("no active schedule with id {id:?}").into());
    }
    let mut include_inactive = false;
    let mut thread_id: Option<&str> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "--all" => {
                include_inactive = true;
                i += 1;
            }
            "--thread" => {
                let Some(tid) = args.get(i + 1) else {
                    return Err("usage: nix3code schedules [--all] [--thread <id>]".into());
                };
                thread_id = Some(tid);
                i += 2;
            }
            _ => {
                return Err(
                    "usage: nix3code schedules [--all] [--thread <id>] | schedules cancel <id>"
                        .into(),
                );
            }
        }
    }
    let tasks = store()?.list_schedules(thread_id, None, include_inactive)?;
    for t in tasks {
        let state = t.cancel_reason.as_deref().unwrap_or("active");
        let cadence = if t.recurring {
            match t.max_runs {
                Some(m) => format!("every {}s ({}/{m})", t.interval_secs, t.runs),
                None => format!("every {}s ({}/∞)", t.interval_secs, t.runs),
            }
        } else {
            format!("once {}s ({}/1)", t.interval_secs, t.runs)
        };
        let snippet: String = t.prompt.chars().take(60).collect();
        println!(
            "{}  {state:<15}  {cadence:<20}  thread={}  {snippet:?}",
            t.id, t.thread_id
        );
    }
    Ok(())
}

fn grants_list() -> Result<(), Error> {
    let now = now_ms();
    for g in store()?.list_grants(None)? {
        let state = if g.revoked_at.is_some() {
            "revoked"
        } else if g.expires_at <= now {
            "expired"
        } else if g.max_uses.is_some_and(|m| g.uses >= m) {
            "spent"
        } else {
            "active"
        };
        let target = g.target.as_deref().unwrap_or("-");
        let uses = match g.max_uses {
            Some(m) => format!("{}/{m}", g.uses),
            None => format!("{}/∞", g.uses),
        };
        println!(
            "{}  {state:7}  {:<15}  target={target}  uses={uses}  thread={}",
            g.id, g.operation, g.thread_id
        );
    }
    Ok(())
}

fn grants_revoke(id: &str) -> Result<(), Error> {
    match store()?.revoke_grant(id, now_ms())? {
        Some(full) => {
            println!("revoked grant {full}");
            Ok(())
        }
        None => Err(format!("no grant matching {id:?}").into()),
    }
}

fn devices_approve(code: &str) -> Result<(), Error> {
    match store()?.approve_enrollment(code, now_ms())? {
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
            "no pending enrollment with code {code} (codes expire after 10 minutes)"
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

#[test]
fn provable_package_and_override() {
    use std::fs;
    use std::os::unix::fs::symlink;

    let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    fs::create_dir(&root).unwrap();
    let root = root.canonicalize().unwrap();
    fs::create_dir_all(root.join("package/bin")).unwrap();
    fs::create_dir(root.join("package/libexec")).unwrap();
    let exe = root.join("package/bin/nix3code");
    fs::write(&exe, []).unwrap();
    symlink(&exe, root.join("profile")).unwrap();
    let locate = || Ok(root.join("profile"));
    let pin = root.join("package/libexec/provable");
    assert!(resolve_provable(None, true, locate).is_err());
    symlink("relative", &pin).unwrap();
    assert!(resolve_provable(None, true, locate).is_err());
    fs::remove_file(&pin).unwrap();
    let cli = root.join("provable");
    symlink(&cli, &pin).unwrap();
    assert!(resolve_provable(None, true, locate).is_err());
    fs::write(&cli, []).unwrap();
    assert_eq!(resolve_provable(None, true, locate).unwrap(), Some(cli));
    assert_eq!(resolve_provable(None, false, locate).unwrap(), None);
    assert!(resolve_provable(Some("relative".into()), true, locate).is_err());
    let custom = Some(root.join("custom"));
    assert_eq!(
        resolve_provable(custom.clone(), true, locate).unwrap(),
        custom
    );
    fs::remove_dir_all(root).unwrap();
}
