//! Single-host Provable evidence readers (`docs/design.md`, "Evidence panels").
//!
//! - `evidence_overview` reads this host's local `status.json` (`provable.status.v4`) directly
//!   with zero network and zero subprocesses.
//! - `evidence_change` (`provable show change --json`, `provable.change.v2`) and
//!   `evidence_detail` (`provable show evidence --json`, `provable.evidence.v1`) run strictly
//!   on demand when the user opens a repository row, use the server-pinned `provable` binary
//!   with a clean host environment, and are refused while `machine.held` is non-empty so they
//!   never contend with exclusive machine locks.
//! - Every schema string is checked strictly; unknown schema versions fail visibly rather than
//!   silently degrading. `said` fields are human prose and are always preserved verbatim.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use nc_protocol::wire::ops;
use serde::Deserialize;
use serde_json::Value;
use tokio::process::Command;

use crate::engine::{Engine, Error, Result};
use crate::provable_ops::{HOST_PROVABLE_ENV_KEYS, validate_target_name};

pub const STATUS_SCHEMA: &str = "provable.status.v4";
pub const CHANGE_SCHEMA: &str = "provable.change.v2";
pub const EVIDENCE_SCHEMA: &str = "provable.evidence.v1";
const MACHINE_SCHEMA: &str = "provable.machine.v1";
const SHOW_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Deserialize)]
struct MachineCacheConfig {
    schema: String,
    #[serde(default)]
    cache: Option<String>,
}

fn env_nonempty<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
    env.iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
        .filter(|v| !v.is_empty())
}

fn machine_file(env: &[(String, String)]) -> Option<PathBuf> {
    let dir = env_nonempty(env, "XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| env_nonempty(env, "HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(dir.join("provable/machine.json"))
}

fn read_machine_cache_dir(file: &Path) -> Result<Option<PathBuf>> {
    let bytes = match std::fs::read(file) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(Error::Invalid(format!(
                "cannot read {}: {e}",
                file.display()
            )));
        }
    };
    let parsed: MachineCacheConfig = serde_json::from_slice(&bytes)
        .map_err(|e| Error::Invalid(format!("invalid {}: {e}", file.display())))?;
    if parsed.schema != MACHINE_SCHEMA {
        return Err(Error::Invalid(format!(
            "unsupported provable machine schema {:?} in {}; expected {MACHINE_SCHEMA}",
            parsed.schema,
            file.display()
        )));
    }
    Ok(parsed
        .cache
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from))
}

/// Locate this host's `status.json`: `machine.json`'s `cache` field if configured, else
/// `$XDG_CACHE_HOME/provable/status.json`, else `$HOME/.cache/provable/status.json`.
pub fn locate_status_file(env: &[(String, String)]) -> Result<PathBuf> {
    if let Some(mfile) = machine_file(env)
        && let Some(cache_dir) = read_machine_cache_dir(&mfile)?
    {
        return Ok(cache_dir.join("status.json"));
    }
    let cache_dir = env_nonempty(env, "XDG_CACHE_HOME")
        .map(|d| PathBuf::from(d).join("provable"))
        .or_else(|| env_nonempty(env, "HOME").map(|h| PathBuf::from(h).join(".cache/provable")))
        .ok_or_else(|| {
            Error::Invalid(
                "cannot locate provable status.json: HOME and XDG_CACHE_HOME unset".into(),
            )
        })?;
    Ok(cache_dir.join("status.json"))
}

fn stringify_entry(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Object(map) => {
            for key in ["name", "who", "holder", "text", "said", "why", "kind", "id"] {
                if let Some(Value::String(s)) = map.get(key)
                    && !s.is_empty()
                {
                    if let Some(Value::String(why)) = map.get("why").or_else(|| map.get("said"))
                        && key != "why"
                        && key != "said"
                        && !why.is_empty()
                    {
                        return format!("{s}: {why}");
                    }
                    return s.clone();
                }
            }
            v.to_string()
        }
        other => other.to_string(),
    }
}

#[derive(Deserialize)]
struct RawStatus {
    schema: String,
    #[serde(default)]
    at: String,
    #[serde(default)]
    level: String,
    #[serde(default)]
    reasons: Vec<RawReason>,
    #[serde(default)]
    machine: RawMachine,
    #[serde(default)]
    repositories: Vec<RawRepository>,
}

#[derive(Deserialize)]
struct RawReason {
    #[serde(default)]
    kind: String,
    #[serde(default)]
    text: String,
}

#[derive(Deserialize, Default)]
struct RawMachine {
    #[serde(default)]
    held: Vec<Value>,
    #[serde(default)]
    waiting: Vec<Value>,
    #[serde(default)]
    deploying: Vec<RawDeploying>,
}

#[derive(Deserialize)]
struct RawDeploying {
    #[serde(default)]
    name: String,
    #[serde(default)]
    repository: Option<String>,
    #[serde(default)]
    target: String,
    #[serde(default)]
    commit: String,
    #[serde(default)]
    in_place: bool,
    #[serde(default)]
    wanted: Option<String>,
    #[serde(default)]
    waiting: Option<RawDeployWaiting>,
}

#[derive(Deserialize)]
struct RawDeployWaiting {
    #[serde(default)]
    since: Option<String>,
    #[serde(default)]
    why: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Deserialize)]
struct RawRepository {
    #[serde(default)]
    folder: String,
    #[serde(default)]
    level: String,
    #[serde(default)]
    updated_at: String,
    #[serde(default)]
    checks: Vec<RawCheck>,
    #[serde(default)]
    takes: Vec<RawTake>,
    #[serde(default)]
    running: Vec<Value>,
    #[serde(default)]
    targets: Vec<RawTarget>,
}

#[derive(Deserialize)]
struct RawCheck {
    #[serde(default)]
    level: String,
}

#[derive(Deserialize)]
struct RawTake {
    #[serde(default)]
    input: String,
    #[serde(default)]
    level: String,
    #[serde(default)]
    commit: String,
    #[serde(default)]
    ended: String,
    #[serde(default)]
    at: String,
    #[serde(default)]
    said: String,
}

#[derive(Deserialize)]
struct RawTarget {
    #[serde(default)]
    target: String,
    #[serde(default)]
    level: String,
    #[serde(default)]
    commit: String,
    #[serde(default)]
    at: String,
    #[serde(default)]
    behind: Vec<Value>,
}

/// Strictly parse `provable.status.v4` JSON from disk. Unknown schema versions are refused visibly.
pub fn parse_status_json(bytes: &[u8]) -> Result<ops::EvidenceOverview> {
    let raw: RawStatus = serde_json::from_slice(bytes)
        .map_err(|e| Error::Invalid(format!("invalid provable status.json: {e}")))?;
    if raw.schema != STATUS_SCHEMA {
        return Err(Error::Invalid(format!(
            "unsupported provable status schema {:?}; expected {STATUS_SCHEMA}",
            raw.schema
        )));
    }
    let deploying = raw
        .machine
        .deploying
        .into_iter()
        .map(|d| {
            let (waiting_why, waiting_since) = match d.waiting {
                Some(w) => (w.why.or(w.reason), w.since),
                None => (None, None),
            };
            ops::DeploymentRow {
                name: d.name,
                repository: d.repository,
                target: d.target,
                commit: d.commit,
                in_place: d.in_place,
                wanted: d.wanted,
                waiting_why,
                waiting_since,
            }
        })
        .collect();

    let repositories = raw
        .repositories
        .into_iter()
        .map(|r| {
            let mut checks_ok = 0u32;
            let mut checks_attention = 0u32;
            let mut checks_failing = 0u32;
            for c in &r.checks {
                match c.level.as_str() {
                    "ok" => checks_ok += 1,
                    "attention" => checks_attention += 1,
                    "failing" => checks_failing += 1,
                    _ => checks_attention += 1,
                }
            }
            let name = Path::new(&r.folder)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| r.folder.clone());
            let targets = r
                .targets
                .into_iter()
                .map(|t| ops::TargetRow {
                    target: t.target,
                    level: t.level,
                    commit: t.commit,
                    at: t.at,
                    behind: t.behind.iter().map(stringify_entry).collect(),
                })
                .collect();
            let takes = r
                .takes
                .into_iter()
                .map(|t| ops::TakeRow {
                    input: t.input,
                    level: t.level,
                    commit: t.commit,
                    ended: t.ended,
                    at: t.at,
                    said: t.said,
                })
                .collect();
            ops::RepoOverviewRow {
                folder: r.folder,
                name,
                level: r.level,
                updated_at: r.updated_at,
                checks_ok,
                checks_attention,
                checks_failing,
                running_count: r.running.len() as u32,
                targets,
                takes,
            }
        })
        .collect();

    Ok(ops::EvidenceOverview {
        schema: raw.schema,
        at: raw.at,
        level: raw.level,
        reasons: raw
            .reasons
            .into_iter()
            .map(|r| ops::EvidenceReason {
                kind: r.kind,
                text: r.text,
            })
            .collect(),
        held: raw.machine.held.iter().map(stringify_entry).collect(),
        waiting: raw.machine.waiting.iter().map(stringify_entry).collect(),
        deploying,
        repositories,
    })
}

#[derive(Deserialize)]
struct RawChange {
    schema: String,
    #[serde(default)]
    target: String,
    #[serde(default)]
    commit: String,
    #[serde(default)]
    subject: String,
    #[serde(default)]
    stands: String,
    #[serde(default)]
    stages: Vec<RawStage>,
}

#[derive(Deserialize)]
struct RawStage {
    #[serde(default)]
    stage: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    said: String,
    #[serde(default)]
    parts: Vec<RawStagePart>,
}

#[derive(Deserialize)]
struct RawStagePart {
    #[serde(default)]
    who: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    at: Option<String>,
    #[serde(default)]
    said: String,
}

/// Strictly parse `provable.change.v2` JSON (`provable show change --json`).
pub fn parse_change_json(folder: &str, bytes: &[u8]) -> Result<ops::ChangeDetail> {
    let raw: RawChange = serde_json::from_slice(bytes)
        .map_err(|e| Error::Invalid(format!("invalid provable show change JSON: {e}")))?;
    if raw.schema != CHANGE_SCHEMA {
        return Err(Error::Invalid(format!(
            "unsupported provable change schema {:?}; expected {CHANGE_SCHEMA}",
            raw.schema
        )));
    }
    Ok(ops::ChangeDetail {
        schema: raw.schema,
        folder: folder.to_owned(),
        target: raw.target,
        commit: raw.commit,
        subject: raw.subject,
        stands: raw.stands,
        stages: raw
            .stages
            .into_iter()
            .map(|s| ops::StageRow {
                stage: s.stage,
                state: s.state,
                said: s.said,
                parts: s
                    .parts
                    .into_iter()
                    .map(|p| ops::StagePartRow {
                        who: p.who,
                        state: p.state,
                        at: p.at,
                        said: p.said,
                    })
                    .collect(),
            })
            .collect(),
    })
}

#[derive(Deserialize)]
struct RawEvidence {
    schema: String,
    #[serde(default)]
    complete: bool,
    #[serde(default)]
    gaps: Vec<Value>,
    chain: RawChain,
}

#[derive(Deserialize)]
struct RawChain {
    #[serde(default)]
    target: String,
    #[serde(default)]
    commit: String,
    #[serde(default)]
    admitted: bool,
    #[serde(default)]
    admission: Option<String>,
    #[serde(default)]
    admission_commit: Option<String>,
    #[serde(default)]
    require_confined: bool,
    #[serde(default)]
    channel: Option<RawChannel>,
    #[serde(default)]
    requirements: Vec<RawRequirement>,
}

#[derive(Deserialize)]
struct RawChannel {
    #[serde(default)]
    at: Option<String>,
    #[serde(default)]
    names: Option<String>,
    #[serde(default)]
    signed: bool,
    #[serde(default)]
    signed_by: Vec<String>,
}

#[derive(Deserialize)]
struct RawRequirement {
    #[serde(default)]
    name: String,
    #[serde(default)]
    met: bool,
    #[serde(default)]
    said: String,
    #[serde(default)]
    pass: Option<RawPass>,
}

#[derive(Deserialize)]
struct RawPass {
    /// How the check run was confined (`"provable"`, `"inherited"`, `"none"`), or absent/null
    /// for remote passes and host checks (`provable.evidence.v1`).
    #[serde(default)]
    confined: Option<String>,
    #[serde(default)]
    signed_by: Option<String>,
    #[serde(default)]
    run: Option<String>,
    #[serde(default)]
    newest_failed: Option<bool>,
}

/// Strictly parse `provable.evidence.v1` JSON (`provable show evidence --json`).
pub fn parse_evidence_json(folder: &str, bytes: &[u8]) -> Result<ops::EvidenceDetail> {
    let raw: RawEvidence = serde_json::from_slice(bytes)
        .map_err(|e| Error::Invalid(format!("invalid provable show evidence JSON: {e}")))?;
    if raw.schema != EVIDENCE_SCHEMA {
        return Err(Error::Invalid(format!(
            "unsupported provable evidence schema {:?}; expected {EVIDENCE_SCHEMA}",
            raw.schema
        )));
    }
    let c = raw.chain;
    Ok(ops::EvidenceDetail {
        schema: raw.schema,
        folder: folder.to_owned(),
        target: c.target,
        commit: c.commit,
        complete: raw.complete,
        admitted: c.admitted,
        admission: c.admission,
        admission_commit: c.admission_commit,
        require_confined: c.require_confined,
        gaps: raw.gaps.iter().map(stringify_entry).collect(),
        channel: c.channel.map(|ch| ops::ChannelEvidence {
            at: ch.at,
            names: ch.names,
            signed: ch.signed,
            signed_by: ch.signed_by,
        }),
        requirements: c
            .requirements
            .into_iter()
            .map(|r| {
                let (confined, signed_by, run, newest_failed) = match r.pass {
                    Some(p) => (p.confined, p.signed_by, p.run, p.newest_failed),
                    None => (None, None, None, None),
                };
                ops::RequirementRow {
                    name: r.name,
                    met: r.met,
                    said: r.said,
                    confined,
                    signed_by,
                    run,
                    newest_failed,
                }
            })
            .collect(),
    })
}

async fn run_provable_json(
    provable_bin: &Path,
    cwd: &Path,
    args: &[String],
    host_env: &[(String, String)],
) -> Result<(Vec<u8>, String, Option<i32>)> {
    let allowed: HashSet<&str> = HOST_PROVABLE_ENV_KEYS.iter().copied().collect();
    let mut cmd = Command::new(provable_bin);
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in host_env {
        if allowed.contains(k.as_str()) {
            cmd.env(k, v);
        }
    }
    let output = tokio::time::timeout(SHOW_TIMEOUT, cmd.output())
        .await
        .map_err(|_| {
            Error::Invalid(format!(
                "provable {} timed out after {}s",
                args.join(" "),
                SHOW_TIMEOUT.as_secs()
            ))
        })?
        .map_err(|e| Error::Invalid(format!("failed to run {}: {e}", provable_bin.display())))?;
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    Ok((output.stdout, stderr, output.status.code()))
}

impl Engine {
    /// Override the host `status.json` path (for hermetic tests).
    pub fn set_status_path_override(&self, path: Option<PathBuf>) {
        *self.inner.status_path_override.lock().unwrap() = path;
    }

    fn status_file_path(&self) -> Result<PathBuf> {
        if let Some(p) = self.inner.status_path_override.lock().unwrap().clone() {
            return Ok(p);
        }
        locate_status_file(&self.inner.cfg.env)
    }

    /// Read this host's cached Provable status (`provable.status.v4`) directly from disk.
    /// Zero network calls, zero subprocesses.
    pub fn evidence_overview(&self) -> Result<ops::EvidenceOverview> {
        let path = self.status_file_path()?;
        let bytes = std::fs::read(&path).map_err(|e| {
            Error::NotFound(format!(
                "provable status file {} unavailable: {e}",
                path.display()
            ))
        })?;
        parse_status_json(&bytes)
    }

    fn validate_evidence_folder(
        &self,
        overview: &ops::EvidenceOverview,
        folder: &str,
    ) -> Result<PathBuf> {
        if !overview.held.is_empty() {
            return Err(Error::Busy(format!(
                "machine is held ({}); on-demand provable inspection is paused",
                overview.held.join(", ")
            )));
        }
        let known_in_status = overview.repositories.iter().any(|r| r.folder == folder);
        let known_in_projects = self
            .shell()
            .ok()
            .is_some_and(|s| s.projects.iter().any(|p| p.path == folder));
        if !known_in_status && !known_in_projects {
            return Err(Error::Invalid(format!(
                "folder {folder:?} is not a known repository on this host"
            )));
        }
        let path = PathBuf::from(folder);
        if !path.is_dir() {
            return Err(Error::NotFound(format!(
                "repository folder {} does not exist",
                path.display()
            )));
        }
        Ok(path)
    }

    /// Run `provable show change --flake <folder> --json` on demand.
    /// Refused while `machine.held` is non-empty. Parses valid `provable.change.v2` stdout even
    /// when `provable` exits non-zero (for example, exit code 1 when `stands == "waiting"`).
    pub async fn evidence_change(
        &self,
        folder: &str,
        target: Option<&str>,
    ) -> Result<ops::ChangeDetail> {
        let overview = self.evidence_overview()?;
        let cwd = self.validate_evidence_folder(&overview, folder)?;
        if let Some(t) = target {
            validate_target_name(t)?;
        }
        let provable_bin = self.inner.devshell.provable_path().ok_or_else(|| {
            Error::Invalid("provable binary is not configured on this server".into())
        })?;
        let mut args = vec![
            "show".into(),
            "change".into(),
            "--flake".into(),
            folder.to_owned(),
            "--json".into(),
        ];
        if let Some(t) = target {
            args.push("--target".into());
            args.push(t.to_owned());
        }
        let (stdout, stderr, code) =
            run_provable_json(&provable_bin, &cwd, &args, &self.inner.cfg.env).await?;
        if stdout.iter().all(|b| b.is_ascii_whitespace()) {
            return Err(Error::Invalid(format!(
                "provable show change produced no JSON (exit {:?}): {stderr}",
                code
            )));
        }
        parse_change_json(folder, &stdout)
    }

    /// Run `provable show evidence --flake <folder> --json <target>` on demand.
    /// Refused while `machine.held` is non-empty.
    pub async fn evidence_detail(&self, folder: &str, target: &str) -> Result<ops::EvidenceDetail> {
        let overview = self.evidence_overview()?;
        let cwd = self.validate_evidence_folder(&overview, folder)?;
        validate_target_name(target)?;
        let provable_bin = self.inner.devshell.provable_path().ok_or_else(|| {
            Error::Invalid("provable binary is not configured on this server".into())
        })?;
        let args = vec![
            "show".into(),
            "evidence".into(),
            "--flake".into(),
            folder.to_owned(),
            "--json".into(),
            target.to_owned(),
        ];
        let (stdout, stderr, code) =
            run_provable_json(&provable_bin, &cwd, &args, &self.inner.cfg.env).await?;
        if stdout.iter().all(|b| b.is_ascii_whitespace()) {
            return Err(Error::Invalid(format!(
                "provable show evidence produced no JSON (exit {:?}): {stderr}",
                code
            )));
        }
        parse_evidence_json(folder, &stdout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn parse_status_v4_and_reject_unknown_schema() {
        let sample = br#"{
            "schema": "provable.status.v4",
            "at": "2026-12-23T01:02:00Z",
            "level": "attention",
            "reasons": [{"kind": "check", "text": "one check waiting"}],
            "machine": {
                "held": [],
                "waiting": ["gc"],
                "deploying": [{
                    "name": "nix3code-server",
                    "repository": "/repos/nix-code",
                    "target": "main",
                    "commit": "c84ac2efa1de",
                    "in_place": true,
                    "wanted": "c84ac2efa1de",
                    "waiting": {"since": "2026-12-23T01:00:00Z", "why": "settling"}
                }]
            },
            "repositories": [{
                "folder": "/repos/nix-code",
                "level": "ok",
                "updated_at": "2026-12-23T01:02:00Z",
                "checks": [
                    {"check": "fmt", "level": "ok"},
                    {"check": "clippy", "level": "ok"},
                    {"check": "slow", "level": "attention"},
                    {"check": "broken", "level": "failing"}
                ],
                "takes": [{
                    "input": "provable",
                    "level": "ok",
                    "commit": "abcdef12",
                    "ended": "2026-12-23T00:50:00Z",
                    "at": "2026-12-23T00:50:00Z",
                    "said": "admitted 12m ago"
                }],
                "running": [{"check": "linux"}],
                "targets": [{
                    "target": "main",
                    "level": "ok",
                    "commit": "c84ac2efa1de",
                    "at": "2026-12-23T01:02:00Z",
                    "behind": []
                }]
            }]
        }"#;
        let parsed = parse_status_json(sample).unwrap();
        assert_eq!(parsed.schema, "provable.status.v4");
        assert_eq!(parsed.level, "attention");
        assert_eq!(parsed.reasons.len(), 1);
        assert_eq!(parsed.reasons[0].text, "one check waiting");
        assert!(parsed.held.is_empty());
        assert_eq!(parsed.waiting, vec!["gc"]);
        assert_eq!(parsed.deploying.len(), 1);
        assert_eq!(parsed.deploying[0].waiting_why.as_deref(), Some("settling"));
        assert_eq!(parsed.repositories.len(), 1);
        let r = &parsed.repositories[0];
        assert_eq!(r.name, "nix-code");
        assert_eq!(r.checks_ok, 2);
        assert_eq!(r.checks_attention, 1);
        assert_eq!(r.checks_failing, 1);
        assert_eq!(r.running_count, 1);
        assert_eq!(r.takes[0].said, "admitted 12m ago");

        let unknown = br#"{"schema": "provable.status.v99", "at": "", "level": "ok"}"#;
        let err = parse_status_json(unknown).unwrap_err().to_string();
        assert!(err.contains("provable.status.v99"));
        assert!(err.contains("provable.status.v4"));
    }

    #[test]
    fn parse_change_v2_preserves_all_five_states_and_verbatim_said() {
        let sample = br#"{
            "schema": "provable.change.v2",
            "target": "main",
            "commit": "c84ac2efa1de",
            "subject": "Guardian override and attachments",
            "stands": "waiting",
            "stages": [
                {
                    "stage": "prove",
                    "state": "done",
                    "said": "all 48 checks passed here",
                    "parts": [
                        {"who": "mac", "state": "done", "at": "2026-12-23T01:01:00Z", "said": "48 passed"},
                        {"who": "max-framework", "state": "waiting", "at": "2026-12-23T01:01:30Z", "said": "building x86_64-linux"},
                        {"who": "bench", "state": "held", "said": "macmon holds the machine"},
                        {"who": "mirror", "state": "not_seen", "said": "asked and has no record"},
                        {"who": "offline-box", "state": "unread", "said": "could not ask (ssh refused)"}
                    ]
                }
            ]
        }"#;
        let parsed = parse_change_json("/repos/nix-code", sample).unwrap();
        assert_eq!(parsed.stands, "waiting");
        assert_eq!(parsed.stages[0].parts.len(), 5);
        let states: Vec<&str> = parsed.stages[0]
            .parts
            .iter()
            .map(|p| p.state.as_str())
            .collect();
        assert_eq!(
            states,
            vec!["done", "waiting", "held", "not_seen", "unread"]
        );
        assert_eq!(parsed.stages[0].parts[3].said, "asked and has no record");
        assert_eq!(
            parsed.stages[0].parts[4].said,
            "could not ask (ssh refused)"
        );

        let unknown = br#"{"schema": "provable.change.v99"}"#;
        let err = parse_change_json("/repos/nix-code", unknown)
            .unwrap_err()
            .to_string();
        assert!(err.contains("provable.change.v99"));
    }

    #[test]
    fn parse_evidence_v1_surfaces_channel_signed_by_and_rejects_unknown_schema() {
        let sample = br#"{
            "schema": "provable.evidence.v1",
            "complete": true,
            "gaps": [],
            "chain": {
                "target": "main",
                "commit": "c84ac2efa1de",
                "admitted": true,
                "admission": "20261223T010241953Z-66882.json",
                "admission_commit": "2ced26ed3683",
                "require_confined": true,
                "channel": {
                    "at": "2026-12-23T01:02:41Z",
                    "names": "c84ac2efa1de",
                    "signed": true,
                    "signed_by": ["ed25519 AAA", "mldsa65 BBB"]
                },
                "requirements": [
                    {
                        "name": "x86_64-linux:cargo-test",
                        "met": true,
                        "said": "signed pass from max-framework",
                        "pass": {
                            "confined": "provable",
                            "signed_by": "mldsa65 g0WV...",
                            "run": "run-123",
                            "newest_failed": false
                        }
                    }
                ]
            }
        }"#;
        let parsed = parse_evidence_json("/repos/nix-code", sample).unwrap();
        assert!(parsed.complete);
        assert!(parsed.admitted);
        let ch = parsed.channel.as_ref().unwrap();
        assert!(ch.signed);
        assert_eq!(ch.signed_by, vec!["ed25519 AAA", "mldsa65 BBB"]);
        assert_eq!(parsed.requirements.len(), 1);
        assert_eq!(parsed.requirements[0].confined.as_deref(), Some("provable"));
        assert_eq!(
            parsed.requirements[0].signed_by.as_deref(),
            Some("mldsa65 g0WV...")
        );

        let unknown = br#"{"schema": "provable.evidence.v99", "chain": {}}"#;
        let err = parse_evidence_json("/repos/nix-code", unknown)
            .unwrap_err()
            .to_string();
        assert!(err.contains("provable.evidence.v99"));
    }

    #[test]
    fn sanitized_producer_fixtures_parse_all_optional_and_confined_variants() {
        let status_bytes = include_bytes!("../fixtures/evidence/status.v4.json");
        let status = parse_status_json(status_bytes).unwrap();
        assert_eq!(status.schema, STATUS_SCHEMA);
        assert_eq!(status.level, "attention");
        assert_eq!(status.deploying.len(), 2);
        assert_eq!(
            status.deploying[1].waiting_why.as_deref(),
            Some("device unavailable")
        );
        assert_eq!(status.repositories[0].checks_ok, 2);

        let change_bytes = include_bytes!("../fixtures/evidence/change.v2.json");
        let change = parse_change_json("/repos/nix-code", change_bytes).unwrap();
        assert_eq!(change.schema, CHANGE_SCHEMA);
        assert_eq!(change.stands, "waiting");
        assert_eq!(change.stages[2].state, "not_seen");
        assert!(change.stages[2].parts.is_empty());
        let deploy_states: Vec<&str> = change.stages[3]
            .parts
            .iter()
            .map(|p| p.state.as_str())
            .collect();
        assert_eq!(deploy_states, vec!["done", "waiting", "held", "unread"]);

        let evidence_bytes = include_bytes!("../fixtures/evidence/evidence.v1.json");
        let ev = parse_evidence_json("/repos/nix-code", evidence_bytes).unwrap();
        assert_eq!(ev.schema, EVIDENCE_SCHEMA);
        assert!(ev.complete);
        assert!(ev.admitted);
        assert!(!ev.require_confined);
        assert_eq!(ev.channel.as_ref().unwrap().signed_by.len(), 2);
        let confined_vals: Vec<Option<&str>> = ev
            .requirements
            .iter()
            .map(|r| r.confined.as_deref())
            .collect();
        assert_eq!(
            confined_vals,
            vec![
                Some("provable"),
                Some("inherited"),
                Some("none"),
                None,
                None,
                None,
            ]
        );
    }

    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!("nc-evidence-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn locate_status_file_prefers_machine_json_cache() {
        let tmp = ScratchDir::new();
        let cfg = tmp.path().join("cfg/provable");
        std::fs::create_dir_all(&cfg).unwrap();
        let custom_cache = tmp.path().join("custom-cache");
        std::fs::write(
            cfg.join("machine.json"),
            serde_json::json!({
                "schema": "provable.machine.v1",
                "cache": custom_cache.to_string_lossy(),
            })
            .to_string(),
        )
        .unwrap();

        let env = vec![
            (
                "XDG_CONFIG_HOME".into(),
                tmp.path().join("cfg").to_string_lossy().into_owned(),
            ),
            ("HOME".into(), tmp.path().to_string_lossy().into_owned()),
        ];
        assert_eq!(
            locate_status_file(&env).unwrap(),
            custom_cache.join("status.json")
        );
    }

    #[tokio::test]
    async fn engine_evidence_enforces_hold_and_parses_nonzero_show_change() {
        let tmp = ScratchDir::new();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let status_path = tmp.path().join("status.json");
        let fake_provable = tmp.path().join("fake-provable.sh");

        // Pure POSIX shell builtins only (no `cat` or external coreutils inside NixOS sandboxes).
        let script = r#"#!/bin/sh
case "$2" in
  change)
    echo '{"schema":"provable.change.v2","target":"main","commit":"abc123","subject":"Test","stands":"waiting","stages":[{"stage":"admit","state":"waiting","said":"waiting on linux","parts":[{"who":"mac","state":"done","said":"passed"},{"who":"linux","state":"not_seen","said":"asked and has no record"},{"who":"offline","state":"unread","said":"could not ask"}]}]}'
    exit 1
    ;;
  evidence)
    echo '{"schema":"provable.evidence.v1","complete":true,"gaps":[],"chain":{"target":"main","commit":"abc123","admitted":true,"require_confined":true,"channel":{"signed":true,"signed_by":["ed25519 K1"]},"requirements":[{"name":"check-a","met":true,"said":"passed","pass":{"confined":"provable"}}]}}'
    exit 0
    ;;
  *)
    exit 2
    ;;
esac
"#;
        std::fs::write(&fake_provable, script).unwrap();
        std::fs::set_permissions(&fake_provable, std::fs::Permissions::from_mode(0o755)).unwrap();

        let repo_str = repo.to_string_lossy().into_owned();
        let write_status = |held: &[&str]| {
            std::fs::write(
                &status_path,
                serde_json::json!({
                    "schema": "provable.status.v4",
                    "at": "2026-12-23T01:02:00Z",
                    "level": "ok",
                    "reasons": [],
                    "machine": { "held": held, "waiting": [], "deploying": [] },
                    "repositories": [{
                        "folder": repo_str,
                        "level": "ok",
                        "updated_at": "2026-12-23T01:02:00Z",
                        "checks": [{"check": "a", "level": "ok"}],
                        "takes": [],
                        "running": [],
                        "targets": [{"target": "main", "level": "ok", "commit": "abc123", "at": "2026-12-23T01:02:00Z", "behind": []}]
                    }]
                })
                .to_string(),
            )
            .unwrap();
        };

        let cfg = crate::Config {
            home: tmp.path().join("home"),
            claude: PathBuf::from("/usr/bin/false"),
            git: PathBuf::from("git"),
            env: vec![
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("HOME".into(), tmp.path().to_string_lossy().into_owned()),
            ],
            permission_mode: "default".into(),
            interrupt_grace: Duration::from_secs(2),
        };
        let engine = Engine::open(cfg, std::sync::Arc::new(crate::ProcessLauncher)).unwrap();
        engine.set_status_path_override(Some(status_path.clone()));
        engine.set_provable(fake_provable);

        // 1. Machine held -> on-demand show change & show evidence are refused.
        write_status(&["macmon"]);
        let overview = engine.evidence_overview().unwrap();
        assert_eq!(overview.held, vec!["macmon"]);
        let err = engine
            .evidence_change(&repo_str, Some("main"))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Busy(_)));
        assert!(err.to_string().contains("macmon"));
        let err2 = engine.evidence_detail(&repo_str, "main").await.unwrap_err();
        assert!(matches!(err2, Error::Busy(_)));

        // 2. Machine not held -> show change succeeds even on exit code 1, show evidence succeeds.
        write_status(&[]);
        let change = engine
            .evidence_change(&repo_str, Some("main"))
            .await
            .unwrap();
        assert_eq!(change.stands, "waiting");
        assert_eq!(change.stages[0].parts[1].state, "not_seen");
        assert_eq!(change.stages[0].parts[2].state, "unread");

        let detail = engine.evidence_detail(&repo_str, "main").await.unwrap();
        assert!(detail.complete);
        assert_eq!(
            detail.channel.unwrap().signed_by,
            vec!["ed25519 K1".to_owned()]
        );

        // 3. Unknown folder is rejected.
        let bad = engine
            .evidence_change("/nonexistent/repo", None)
            .await
            .unwrap_err();
        assert!(matches!(bad, Error::Invalid(_)));
    }
}
