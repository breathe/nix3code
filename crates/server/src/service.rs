//! `nix-code service install|uninstall`: run the server as a launchd user agent on macOS, or
//! a systemd user service on Linux.
//!
//! The agent runs this very binary (`serve`), starts at login, and is restarted whenever it
//! exits. Upgrading is installing the new package and running `service install`
//! again, which points the agent at the new binary and restarts it.

use std::path::{Path, PathBuf};
use std::process::Command;

pub const LABEL: &str = "dev.nix-code.server";

type Error = Box<dyn std::error::Error + Send + Sync>;

/// What the agent runs. `env` holds only what the binary can't work out for itself.
pub struct Agent {
    pub program: PathBuf,
    pub log: PathBuf,
    pub env: Vec<(String, String)>,
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub fn plist(agent: &Agent) -> String {
    let mut env = String::new();
    if !agent.env.is_empty() {
        env.push_str("  <key>EnvironmentVariables</key>\n  <dict>\n");
        for (k, v) in &agent.env {
            env.push_str(&format!(
                "    <key>{}</key>\n    <string>{}</string>\n",
                xml(k),
                xml(v)
            ));
        }
        env.push_str("  </dict>\n");
    }
    let program = xml(&agent.program.to_string_lossy());
    let log = xml(&agent.log.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{program}</string>
    <string>serve</string>
  </array>
{env}  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
</dict>
</plist>
"#
    )
}

/// The systemd user unit for the same agent. Output goes to the journal.
pub fn unit(agent: &Agent) -> String {
    // systemd reads `%` as a specifier and splits on spaces; quote and escape.
    let esc = |s: &str| {
        s.replace('%', "%%")
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
    };
    let mut env = String::new();
    for (k, v) in &agent.env {
        env.push_str(&format!("Environment=\"{}={}\"\n", esc(k), esc(v)));
    }
    format!(
        "[Unit]\nDescription=nix-code server\nAfter=network-online.target\n\n\
         [Service]\nExecStart=\"{}\" serve\n{env}Restart=always\nRestartSec=2\n\n\
         [Install]\nWantedBy=default.target\n",
        esc(&agent.program.to_string_lossy())
    )
}

const UNIT: &str = "nix-code.service";

fn unit_path() -> PathBuf {
    let config = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(c) => PathBuf::from(c),
        None => PathBuf::from(std::env::var_os("HOME").expect("HOME")).join(".config"),
    };
    config.join("systemd/user").join(UNIT)
}

fn systemctl(args: &[&str]) -> Result<std::process::Output, Error> {
    Ok(Command::new("systemctl")
        .arg("--user")
        .args(args)
        .output()?)
}

fn install_systemd(agent: &Agent) -> Result<(), Error> {
    let path = unit_path();
    std::fs::create_dir_all(path.parent().expect("unit has a parent"))?;
    let restarted = systemctl(&["is-active", "--quiet", UNIT])?.status.success();
    std::fs::write(&path, unit(agent))?;
    for args in [
        &["daemon-reload"][..],
        &["enable", UNIT],
        &["restart", UNIT],
    ] {
        let out = systemctl(args)?;
        if !out.status.success() {
            return Err(format!(
                "systemctl --user {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            )
            .into());
        }
    }
    println!(
        "{} {UNIT}",
        if restarted { "restarted" } else { "installed" }
    );
    println!("  runs  {} serve", agent.program.display());
    println!("  log   journalctl --user -u {UNIT}");
    println!("  to keep it running while you are logged out: loginctl enable-linger");
    Ok(())
}

fn uninstall_systemd() -> Result<(), Error> {
    let path = unit_path();
    if !path.exists() {
        println!("{UNIT} was not installed");
        return Ok(());
    }
    let _ = systemctl(&["disable", "--now", UNIT])?;
    std::fs::remove_file(&path)?;
    let _ = systemctl(&["daemon-reload"])?;
    println!("uninstalled {UNIT} (state in ~/.nix-code is kept)");
    Ok(())
}

fn plist_path() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").expect("HOME"))
        .join("Library/LaunchAgents")
        .join(format!("{LABEL}.plist"))
}

fn domain() -> String {
    // SAFETY: getuid has no preconditions.
    #[allow(unsafe_code)]
    let uid = unsafe { libc::getuid() };
    format!("gui/{uid}")
}

fn launchctl(args: &[&str]) -> Result<std::process::Output, Error> {
    Ok(Command::new("/bin/launchctl").args(args).output()?)
}

/// Stop the agent if it is loaded, and wait until launchd has let go of it.
fn bootout() -> Result<bool, Error> {
    let target = format!("{}/{LABEL}", domain());
    if !launchctl(&["print", &target])?.status.success() {
        return Ok(false);
    }
    launchctl(&["bootout", &target])?;
    for _ in 0..150 {
        if !launchctl(&["print", &target])?.status.success() {
            return Ok(true);
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    Err("the running server did not stop within 30 seconds".into())
}

pub fn install(home: &Path, claude: Option<&Path>, home_overridden: bool) -> Result<(), Error> {
    let program = std::env::current_exe()?.canonicalize()?;
    let logs = home.join("logs");
    std::fs::create_dir_all(&logs)?;
    let mut env = vec![];
    // A packaged binary knows its own agent; a dev build has to be told.
    if let Some(claude) = claude {
        env.push((
            "NIX_CODE_CLAUDE".to_owned(),
            claude.to_string_lossy().into_owned(),
        ));
    }
    if home_overridden {
        env.push((
            "NIX_CODE_HOME".to_owned(),
            home.to_string_lossy().into_owned(),
        ));
    }
    let agent = Agent {
        program,
        log: logs.join("server.log"),
        env,
    };
    if !cfg!(target_os = "macos") {
        return install_systemd(&agent);
    }
    let path = plist_path();
    std::fs::create_dir_all(path.parent().expect("plist has a parent"))?;
    let restarted = bootout()?;
    std::fs::write(&path, plist(&agent))?;
    let out = launchctl(&["bootstrap", &domain(), &path.to_string_lossy()])?;
    if !out.status.success() {
        return Err(format!(
            "launchctl bootstrap failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )
        .into());
    }
    println!(
        "{} {LABEL}",
        if restarted { "restarted" } else { "installed" }
    );
    println!("  runs  {} serve", agent.program.display());
    println!("  log   {}", agent.log.display());
    Ok(())
}

pub fn uninstall() -> Result<(), Error> {
    if !cfg!(target_os = "macos") {
        return uninstall_systemd();
    }
    let stopped = bootout()?;
    let path = plist_path();
    let removed = match std::fs::remove_file(&path) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    if stopped || removed {
        println!("uninstalled {LABEL} (state in ~/.nix-code is kept)");
    } else {
        println!("{LABEL} was not installed");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_plist_runs_serve_and_escapes_paths() {
        let p = plist(&Agent {
            program: "/nix/store/abc-nix-code/bin/nix-code".into(),
            log: "/Users/a&b/.nix-code/logs/server.log".into(),
            env: vec![("NIX_CODE_HOME".into(), "/tmp/<x>".into())],
        });
        assert!(p.contains(
            "<string>/nix/store/abc-nix-code/bin/nix-code</string>\n    <string>serve</string>"
        ));
        assert!(p.contains("/Users/a&amp;b/.nix-code/logs/server.log"));
        assert!(p.contains("<key>NIX_CODE_HOME</key>\n    <string>/tmp/&lt;x&gt;</string>"));
        assert!(p.contains("<key>KeepAlive</key>\n  <true/>"));
    }

    #[test]
    fn the_unit_runs_serve_restarts_and_escapes() {
        let u = unit(&Agent {
            program: "/nix/store/abc-nix-code/bin/nix-code".into(),
            log: "/unused".into(),
            env: vec![("NIX_CODE_HOME".into(), "/srv/100% mine".into())],
        });
        assert!(u.contains("ExecStart=\"/nix/store/abc-nix-code/bin/nix-code\" serve\n"));
        assert!(u.contains("Environment=\"NIX_CODE_HOME=/srv/100%% mine\"\n"));
        assert!(u.contains("Restart=always"));
        assert!(u.contains("WantedBy=default.target"));
    }

    #[test]
    fn no_environment_section_when_there_is_nothing_to_say() {
        let p = plist(&Agent {
            program: "/x".into(),
            log: "/y".into(),
            env: vec![],
        });
        assert!(!p.contains("EnvironmentVariables"));
    }
}
