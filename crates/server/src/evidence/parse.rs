//! Strict JSON parsers for Provable evidence schemas (`provable.status.v4`,
//! `provable.change.v2`, `provable.evidence.v1`).

use std::path::Path;

use nc_protocol::wire::ops;
use serde::Deserialize;
use serde_json::Value;

use super::{CHANGE_SCHEMA, EVIDENCE_SCHEMA, STATUS_SCHEMA};
use crate::engine::{Error, Result};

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
    reasons: Vec<ops::EvidenceReason>,
    #[serde(default)]
    machine: RawMachine,
    #[serde(default)]
    repositories: Vec<RawRepository>,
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
    takes: Vec<ops::TakeRow>,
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
                takes: r.takes,
            }
        })
        .collect();

    Ok(ops::EvidenceOverview {
        schema: raw.schema,
        at: raw.at,
        level: raw.level,
        reasons: raw.reasons,
        held: raw.machine.held.iter().map(stringify_entry).collect(),
        waiting: raw.machine.waiting.iter().map(stringify_entry).collect(),
        deploying,
        repositories,
    })
}

/// Strictly parse `provable.change.v2` JSON (`provable show change --json`).
/// Deserializes directly into `ops::ChangeDetail` without duplicating intermediate structs.
pub fn parse_change_json(folder: &str, bytes: &[u8]) -> Result<ops::ChangeDetail> {
    let mut detail: ops::ChangeDetail = serde_json::from_slice(bytes)
        .map_err(|e| Error::Invalid(format!("invalid provable show change JSON: {e}")))?;
    if detail.schema != CHANGE_SCHEMA {
        return Err(Error::Invalid(format!(
            "unsupported provable change schema {:?}; expected {CHANGE_SCHEMA}",
            detail.schema
        )));
    }
    detail.folder = folder.to_owned();
    Ok(detail)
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
    channel: Option<ops::ChannelEvidence>,
    #[serde(default)]
    requirements: Vec<RawRequirement>,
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
        channel: c.channel,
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
