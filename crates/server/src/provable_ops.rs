//! High-authority Provable boundary operations (`provable_prove`, `provable_admit`), flake
//! privileged-declaration diffing (`host`, `network`, `borrows`), and revocable time-/resource-
//! scoped capability grants.
//!
//! Security invariants:
//! - `provable` runs strictly from the server-pinned absolute path with a clean host environment
//!   (never inherits the agent's resolved devShell env or `DYLD_*`/`LD_*`/`GIT_*`/`SSH_*`).
//! - Arguments (`target`, `checks`, `rev`) are strictly validated to prevent flag smuggling.
//! - `provable_admit` is ALWAYS pinned to an explicit commit SHA (`--rev <sha>`), never the
//!   mutable worktree, eliminating TOCTOU between human approval and admission.
//! - Any new or changed `host`, `network`, or `borrows` declaration in `*.nix` since the last
//!   admitted commit forces fresh human approval even when a scoped grant exists.
//! - Scoped capability grants live in SQLite and are checked live against `revoked_at`,
//!   `expires_at`, and `max_uses` on every call.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use nc_protocol::{Event, Resolution};
use nc_store::CapabilityGrant;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::oneshot;

use crate::engine::{Engine, Error, Result};

/// Maximum time to wait for a human approval response on a boundary operation.
pub const APPROVAL_TIMEOUT: Duration = Duration::from_secs(300);
/// Maximum time to wait for synchronous proof checks.
const PROVABLE_TIMEOUT: Duration = Duration::from_secs(900);
/// Maximum stdout/stderr tail retained in structured MCP results.
const MAX_OUTPUT_BYTES: usize = 16 * 1024;

/// Host environment keys allowed when executing host-side `provable` commands.
/// Excludes `DYLD_*`, `LD_*`, `GIT_*`, `SSH_*`, and anything from the agent's devShell.
pub(crate) const HOST_PROVABLE_ENV_KEYS: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "TMPDIR",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "NIX_PROFILES",
    "NIX_SSL_CERT_FILE",
    "SSL_CERT_FILE",
    "PROVABLE_AUTHORITIES",
    "PROVABLE_BINARY_CACHE",
];

/// Decision delivered from `Engine::respond_with` to an awaiting host boundary operation.
#[derive(Debug, Clone)]
pub(crate) struct ApprovalDecision {
    pub allow: bool,
    pub updated_input: Option<Value>,
    pub message: Option<String>,
}

/// One privileged check declaration (`host`, `network`, or `borrows`) found in a `.nix` file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PrivilegedDecl {
    pub file: String,
    pub attribute: String,
    pub statement: String,
}

/// Comparison of privileged flake declarations against the last admitted baseline commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclarationDiff {
    pub baseline_rev: Option<String>,
    pub added_or_changed: Vec<PrivilegedDecl>,
    pub requires_approval: bool,
}

/// Structured output returned by `provable_prove`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvableRunResult {
    pub ok: bool,
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grant_id: Option<String>,
    pub declaration_diff: DeclarationDiff,
    pub stdout_tail: String,
    pub stderr_tail: String,
}

/// Strip `# ...` line comments and `/* ... */` block comments from Nix source while keeping
/// string literals intact so commented lines do not trigger false positives.
fn strip_nix_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0usize;
    let mut in_str = false;
    let mut in_indented_str = false;

    while i < bytes.len() {
        if in_str {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                out.push(bytes[i] as char);
                out.push(bytes[i + 1] as char);
                i += 2;
                continue;
            }
            if bytes[i] == b'"' {
                in_str = false;
            }
            out.push(bytes[i] as char);
            i += 1;
            continue;
        }
        if in_indented_str {
            if i + 1 < bytes.len() && bytes[i] == b'\'' && bytes[i + 1] == b'\'' {
                if i + 2 < bytes.len() && matches!(bytes[i + 2], b'\'' | b'$' | b'\\') {
                    out.push_str("''");
                    out.push(bytes[i + 2] as char);
                    i += 3;
                    continue;
                }
                in_indented_str = false;
                out.push_str("''");
                i += 2;
                continue;
            }
            out.push(bytes[i] as char);
            i += 1;
            continue;
        }
        if bytes[i] == b'"' {
            in_str = true;
            out.push('"');
            i += 1;
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'\'' && bytes[i + 1] == b'\'' {
            in_indented_str = true;
            out.push_str("''");
            i += 2;
            continue;
        }
        if bytes[i] == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

/// Extract non-benign `host`, `network`, and `borrows` attribute assignments from a Nix file.
/// Assignments like `host = false;`, `network = false;`, `borrows = [];`, `borrows = {};`
/// are treated as non-privileged; everything else (including computed expressions) is flagged.
pub fn scan_nix_privileged_declarations(file: &str, src: &str) -> Vec<PrivilegedDecl> {
    let clean = strip_nix_comments(src);
    let bytes = clean.as_bytes();
    let mut found = BTreeSet::new();

    for attr in ["host", "network", "borrows"] {
        let ab = attr.as_bytes();
        let mut i = 0usize;
        while i + ab.len() <= bytes.len() {
            if &bytes[i..i + ab.len()] == ab {
                let prev_ok = i == 0 || !is_ident_char(bytes[i - 1]);
                let after = i + ab.len();
                let next_ok = after >= bytes.len() || !is_ident_char(bytes[after]);
                if prev_ok && next_ok {
                    // Skip whitespace after attribute name and check for `=` (not `==`).
                    let mut j = after;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < bytes.len()
                        && bytes[j] == b'='
                        && (j + 1 >= bytes.len() || bytes[j + 1] != b'=')
                    {
                        let rhs_start = j + 1;
                        let mut k = rhs_start;
                        let mut depth = 0i32;
                        while k < bytes.len() {
                            match bytes[k] {
                                b'{' | b'[' | b'(' => depth += 1,
                                b'}' | b']' | b')' => {
                                    if depth == 0 {
                                        break;
                                    }
                                    depth -= 1;
                                }
                                b';' if depth == 0 => break,
                                _ => {}
                            }
                            k += 1;
                        }
                        let rhs_norm: String = clean[rhs_start..k]
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" ");
                        let benign = match attr {
                            "host" | "network" => rhs_norm == "false",
                            "borrows" => matches!(rhs_norm.as_str(), "[]" | "[ ]" | "{}" | "{ }"),
                            _ => false,
                        };
                        if !benign && !rhs_norm.is_empty() {
                            found.insert(PrivilegedDecl {
                                file: file.to_owned(),
                                attribute: attr.to_owned(),
                                statement: format!("{attr} = {rhs_norm}"),
                            });
                        }
                    }
                }
            }
            i += 1;
        }
    }

    found.into_iter().collect()
}

/// Compare privileged declarations in `current` against `baseline` (if an admitted baseline exists).
pub fn compare_privileged_declarations(
    baseline_rev: Option<String>,
    baseline: &[PrivilegedDecl],
    current: &[PrivilegedDecl],
) -> DeclarationDiff {
    let base_set: BTreeSet<&PrivilegedDecl> = baseline.iter().collect();
    let added_or_changed: Vec<PrivilegedDecl> = current
        .iter()
        .filter(|d| baseline_rev.is_none() || !base_set.contains(d))
        .cloned()
        .collect();
    let requires_approval = !added_or_changed.is_empty();
    DeclarationDiff {
        baseline_rev,
        added_or_changed,
        requires_approval,
    }
}

fn collect_worktree_nix_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 4 || out.len() >= 512 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= 512 {
            break;
        }
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            if name_str.starts_with('.')
                || matches!(
                    name_str.as_ref(),
                    "target" | "node_modules" | "build" | "dist" | "DerivedData"
                )
                || name_str.starts_with("result")
            {
                continue;
            }
            collect_worktree_nix_files(&path, depth + 1, out);
        } else if ft.is_file() && name_str.ends_with(".nix") {
            out.push(path);
        }
    }
}

pub(crate) fn validate_target_name(target: &str) -> Result<()> {
    if target.is_empty()
        || target.starts_with('-')
        || target.contains("..")
        || !target
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'))
    {
        return Err(Error::Invalid(format!(
            "invalid provable target name {target:?}"
        )));
    }
    Ok(())
}

pub(crate) fn validate_check_name(check: &str) -> Result<()> {
    if check.is_empty()
        || check.starts_with('-')
        || !check
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(Error::Invalid(format!(
            "invalid provable check name {check:?}"
        )));
    }
    Ok(())
}

fn validate_rev_input(rev: &str) -> Result<()> {
    let rev = rev.trim();
    if rev.is_empty()
        || rev.starts_with('-')
        || rev.eq_ignore_ascii_case("worktree")
        || rev.contains("..")
        || rev.chars().any(char::is_whitespace)
    {
        return Err(Error::Invalid(format!(
            "provable_admit requires an explicit commit rev (not {rev:?})"
        )));
    }
    Ok(())
}

fn tail_utf8(bytes: &[u8], max_bytes: usize) -> String {
    let s = String::from_utf8_lossy(bytes);
    if s.len() <= max_bytes {
        return s.into_owned();
    }
    let mut start = s.len() - max_bytes;
    while !s.is_char_boundary(start) && start < s.len() {
        start += 1;
    }
    format!("…{}", &s[start..])
}

impl Engine {
    /// List revocable capability grants (optionally filtered to one thread).
    pub fn list_grants(&self, thread_id: Option<&str>) -> Result<Vec<CapabilityGrant>> {
        Ok(self.inner.store.lock().unwrap().list_grants(thread_id)?)
    }

    /// Immediately revoke a capability grant by exact id or unambiguous prefix.
    /// Checked live on every boundary operation call and persisted in SQLite.
    pub fn revoke_grant(&self, id_or_prefix: &str) -> Result<Option<String>> {
        Ok(self
            .inner
            .store
            .lock()
            .unwrap()
            .revoke_grant(id_or_prefix, super::engine::now_ms())?)
    }

    /// Issue a revocable, time- and resource-scoped capability grant for a thread.
    /// Intended for owner/human approval flows only; never called by an agent on itself.
    #[allow(clippy::too_many_arguments)]
    pub fn issue_grant(
        &self,
        thread_id: &str,
        operation: &str,
        target: Option<&str>,
        ttl: Duration,
        max_uses: Option<u32>,
    ) -> Result<CapabilityGrant> {
        let shell = self.shell()?;
        let thread = shell
            .threads
            .iter()
            .find(|t| t.id == thread_id)
            .ok_or_else(|| Error::NotFound(format!("thread {thread_id}")))?;
        let project = shell
            .projects
            .iter()
            .find(|p| p.id == thread.project_id)
            .ok_or_else(|| Error::NotFound(format!("project {}", thread.project_id)))?;
        let domain_id = shell.domain_of(&project.path).map(|d| d.id.clone());
        let now = super::engine::now_ms();
        let grant = CapabilityGrant {
            id: super::engine::new_id(),
            thread_id: thread_id.to_owned(),
            domain_id,
            project_id: project.id.clone(),
            operation: operation.to_owned(),
            target: target.map(str::to_owned),
            max_uses,
            uses: 0,
            expires_at: now.saturating_add(ttl.as_millis() as i64),
            revoked_at: None,
            created_at: now,
        };
        self.inner.store.lock().unwrap().insert_grant(&grant)?;
        Ok(grant)
    }

    /// Compare privileged `*.nix` declarations (`host`, `network`, `borrows`) in `cwd` (either at
    /// explicit commit `rev` or in the current working tree) against the last admitted baseline
    /// (`refs/provable/channel/<target>` or `refs/remotes/origin/<target>`).
    pub fn check_flake_declaration_diff(
        &self,
        cwd: &Path,
        target: &str,
        rev: Option<&str>,
    ) -> Result<DeclarationDiff> {
        let git = &self.inner.git;
        let baseline_rev = git
            .resolve_rev(cwd, &format!("refs/provable/channel/{target}"))
            .or_else(|_| git.resolve_rev(cwd, &format!("refs/remotes/origin/{target}")))
            .ok();

        let mut baseline_decls = Vec::new();
        if let Some(ref base) = baseline_rev
            && let Ok(files) = git.list_nix_files(cwd, base)
        {
            for rel in files {
                if let Ok(Some(text)) = git.show_file(cwd, base, &rel) {
                    baseline_decls.extend(scan_nix_privileged_declarations(&rel, &text));
                }
            }
        }

        let mut current_decls = Vec::new();
        if let Some(target_rev) = rev {
            let files = git
                .list_nix_files(cwd, target_rev)
                .map_err(|e| Error::Invalid(e.to_string()))?;
            for rel in files {
                if let Ok(Some(text)) = git.show_file(cwd, target_rev, &rel) {
                    current_decls.extend(scan_nix_privileged_declarations(&rel, &text));
                }
            }
        } else {
            let mut files = Vec::new();
            collect_worktree_nix_files(cwd, 0, &mut files);
            files.sort();
            for abs in files {
                let rel = abs
                    .strip_prefix(cwd)
                    .unwrap_or(&abs)
                    .to_string_lossy()
                    .into_owned();
                if let Ok(text) = std::fs::read_to_string(&abs) {
                    current_decls.extend(scan_nix_privileged_declarations(&rel, &text));
                }
            }
        }

        Ok(compare_privileged_declarations(
            baseline_rev,
            &baseline_decls,
            &current_decls,
        ))
    }

    /// Run `provable prove` on the host on behalf of `caller_thread_id`.
    /// Requires a live scoped `provable.prove` grant OR explicit human approval, and ALWAYS
    /// requires fresh human approval if any privileged flake declaration changed since the last
    /// admitted commit.
    pub async fn run_provable_prove(
        &self,
        caller_thread_id: &str,
        checks: &[String],
        target_for_baseline: Option<&str>,
        timeout: Duration,
    ) -> Result<ProvableRunResult> {
        let provable_bin = self.inner.devshell.provable_path().ok_or_else(|| {
            Error::Invalid("provable binary is not configured on this server".into())
        })?;
        for c in checks {
            validate_check_name(c)?;
        }
        let baseline_target = target_for_baseline.unwrap_or("main");
        validate_target_name(baseline_target)?;

        let (cwd, project_id, domain_id, active_turn_id) =
            self.boundary_thread_context(caller_thread_id)?;

        let cwd_for_diff = cwd.clone();
        let target_owned = baseline_target.to_owned();
        let this = self.clone();
        let diff = tokio::task::spawn_blocking(move || {
            this.check_flake_declaration_diff(&cwd_for_diff, &target_owned, None)
        })
        .await
        .map_err(|e| Error::Invalid(format!("declaration diff failed: {e}")))??;

        let grant_id = self
            .authorize_boundary_op(
                caller_thread_id,
                &active_turn_id,
                &project_id,
                domain_id.as_deref(),
                "provable.prove",
                None,
                "ProvableProve",
                json!({
                    "checks": checks,
                    "cwd": cwd.to_string_lossy(),
                    "declaration_diff": &diff,
                }),
                build_prove_description(checks, &diff),
                &diff,
                timeout,
                Duration::from_secs(3600),
            )
            .await?;

        let mut args: Vec<String> = vec!["prove".into()];
        args.extend(checks.iter().cloned());
        let (ok, exit_code, stdout_tail, stderr_tail) =
            run_provable_host(&provable_bin, &cwd, &args, &self.inner.cfg.env).await?;

        Ok(ProvableRunResult {
            ok,
            exit_code,
            target: None,
            rev: None,
            grant_id,
            declaration_diff: diff,
            stdout_tail,
            stderr_tail,
        })
    }

    /// Run commit-pinned `provable admit --rev <full_sha> <target>` on the host on behalf of
    /// `caller_thread_id`. Refuses mutable `"worktree"` admissions: `rev` must resolve to an
    /// explicit commit SHA, and the approval prompt names the exact SHA, subject, deployment
    /// impact, and any privileged flake declaration changes.
    pub async fn run_provable_admit(
        &self,
        caller_thread_id: &str,
        target: &str,
        rev: &str,
        wait_secs: Option<u32>,
        request_id: &str,
        timeout: Duration,
    ) -> Result<Value> {
        let provable_bin = self.inner.devshell.provable_path().ok_or_else(|| {
            Error::Invalid("provable binary is not configured on this server".into())
        })?;
        validate_target_name(target)?;
        let request_id = request_id.trim();
        if request_id.is_empty() || request_id.len() > 128 || target.contains('/') {
            return Err(Error::Invalid(
                "expected a plain target and client_request_id of 1–128 bytes".into(),
            ));
        }
        validate_rev_input(rev)?;

        let (cwd, project_id, domain_id, active_turn_id) =
            self.boundary_thread_context(caller_thread_id)?;

        // Resolve rev to a full immutable commit SHA before approval (TOCTOU defense).
        let cwd_for_git = cwd.clone();
        let rev_owned = rev.trim().to_owned();
        let target_owned = target.to_owned();
        let this = self.clone();
        let (full_sha, subject, diff) = tokio::task::spawn_blocking(move || {
            let sha = this
                .inner
                .git
                .resolve_rev(&cwd_for_git, &rev_owned)
                .map_err(|e| Error::Invalid(format!("cannot resolve rev {rev_owned:?}: {e}")))?;
            let subj = this
                .inner
                .git
                .commit_subject(&cwd_for_git, &sha)
                .unwrap_or_default();
            let diff =
                this.check_flake_declaration_diff(&cwd_for_git, &target_owned, Some(&sha))?;
            Ok::<_, Error>((sha, subj, diff))
        })
        .await
        .map_err(|e| Error::Invalid(format!("rev resolution failed: {e}")))??;

        // Resolve HEAD in the calling worktree, but keep attempt records in
        // the project checkout so deleting that worktree cannot erase them.
        let cwd = self
            .shell()?
            .projects
            .into_iter()
            .find(|p| p.id == project_id)
            .ok_or_else(|| Error::NotFound("admission project".into()))?
            .path;
        if let Some(previous) =
            self.with_store(|s| s.admission_for(caller_thread_id, request_id))?
        {
            return self.replay_admission(&previous, target, &full_sha);
        }
        self
            .authorize_boundary_op(
                caller_thread_id,
                &active_turn_id,
                &project_id,
                domain_id.as_deref(),
                "provable.admit",
                Some(target),
                "ProvableAdmit",
                json!({
                    "target": target,
                    "rev": &full_sha,
                    "subject": &subject,
                    "cwd": &cwd,
                    "warning": "Admission moves the signed channel, pushes the branch, and triggers deployment on follower machines.",
                    "declaration_diff": &diff,
                }),
                build_admit_description(target, &full_sha, &subject, &diff),
                &diff,
                timeout,
                Duration::from_secs(900),
            )
            .await?;

        if self.inner.active_turn(caller_thread_id).as_deref() != Some(&active_turn_id) {
            return Err(Error::NotRunning("admission request expired".into()));
        }
        let job = nc_store::Admission {
            id: super::engine::new_id(),
            project: project_id,
            cwd,
            target: target.into(),
            rev: full_sha,
            owner: caller_thread_id.into(),
            started: super::engine::now_ms(),
            state: "starting".into(),
            result: None,
        };
        self.launch_admission(job, request_id, &provable_bin, wait_secs)
    }

    fn boundary_thread_context(
        &self,
        thread_id: &str,
    ) -> Result<(PathBuf, String, Option<String>, String)> {
        let shell = self.shell()?;
        let detail = self
            .thread(thread_id)?
            .ok_or_else(|| Error::NotFound(format!("thread {thread_id}")))?;
        let Some(active_turn_id) = detail.thread.active_turn_id.clone() else {
            return Err(Error::NotRunning(format!(
                "thread {thread_id} has no running turn for boundary operation"
            )));
        };
        let project = shell
            .projects
            .iter()
            .find(|p| p.id == detail.thread.project_id)
            .ok_or_else(|| Error::NotFound(format!("project {}", detail.thread.project_id)))?;
        let domain_id = shell.domain_of(&project.path).map(|d| d.id.clone());
        let cwd = super::engine::checkpoints::workdir(&shell, &detail.thread)?;
        Ok((cwd, project.id.clone(), domain_id, active_turn_id))
    }

    #[allow(clippy::too_many_arguments)]
    async fn authorize_boundary_op(
        &self,
        thread_id: &str,
        turn_id: &str,
        project_id: &str,
        domain_id: Option<&str>,
        operation: &str,
        target: Option<&str>,
        tool_name: &str,
        input: Value,
        description: String,
        diff: &DeclarationDiff,
        timeout: Duration,
        max_grant_ttl: Duration,
    ) -> Result<Option<String>> {
        // Privileged flake declaration changes ALWAYS force fresh human approval, never
        // consuming or minting a standing grant.
        if !diff.requires_approval {
            let matched = self.inner.store.lock().unwrap().consume_matching_grant(
                thread_id,
                project_id,
                domain_id,
                operation,
                target,
                super::engine::now_ms(),
            )?;
            if let Some(grant) = matched {
                return Ok(Some(grant.id));
            }
        }

        let request_id = format!("{turn_id}/boundary-{}", super::engine::new_id());
        let (tx, rx) = oneshot::channel();
        self.inner
            .approval_waiters
            .lock()
            .unwrap()
            .insert(request_id.clone(), tx);

        if let Err(e) = self.inner.append(vec![Event::RequestOpened {
            thread_id: thread_id.to_owned(),
            turn_id: turn_id.to_owned(),
            request_id: request_id.clone(),
            item_id: None,
            tool_name: tool_name.to_owned(),
            input,
            description: Some(description),
        }]) {
            self.inner
                .approval_waiters
                .lock()
                .unwrap()
                .remove(&request_id);
            return Err(e);
        }

        let decision = match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(d)) => d,
            Ok(Err(_)) => return Err(Error::NotRunning("approval request cancelled".into())),
            Err(_) => {
                self.inner
                    .approval_waiters
                    .lock()
                    .unwrap()
                    .remove(&request_id);
                let _ = self.inner.append(vec![Event::RequestResolved {
                    thread_id: thread_id.to_owned(),
                    request_id,
                    resolution: Resolution::Expired,
                }]);
                return Err(Error::Invalid("approval request timed out".into()));
            }
        };

        if !decision.allow {
            let reason = decision
                .message
                .unwrap_or_else(|| format!("The user denied {operation}."));
            return Err(Error::Invalid(reason));
        }

        // If the human explicitly attached a bounded grant scope when approving (and no
        // privileged flake declarations changed), record a revocable scoped grant in SQLite.
        let mut minted_grant_id = None;
        if !diff.requires_approval
            && let Some(ref extra) = decision.updated_input
            && let Some(ttl_secs) = extra.get("grant_ttl_secs").and_then(Value::as_u64)
            && ttl_secs > 0
        {
            let ttl = Duration::from_secs(ttl_secs).min(max_grant_ttl);
            let max_uses = extra
                .get("grant_max_uses")
                .and_then(Value::as_u64)
                .map(|n| n.clamp(1, 100) as u32)
                .or_else(|| (operation == "provable.admit").then_some(1));
            let grant = self.issue_grant(thread_id, operation, target, ttl, max_uses)?;
            minted_grant_id = Some(grant.id);
        }
        Ok(minted_grant_id)
    }
}

fn build_prove_description(checks: &[String], diff: &DeclarationDiff) -> String {
    let what = if checks.is_empty() {
        "provable prove".to_owned()
    } else {
        format!("provable prove {}", checks.join(" "))
    };
    if diff.requires_approval {
        let changed: Vec<String> = diff
            .added_or_changed
            .iter()
            .map(|d| format!("{}: {}", d.file, d.statement))
            .collect();
        format!(
            "{what} — PRIVILEGED FLAKE DECLARATIONS CHANGED ({})",
            changed.join("; ")
        )
    } else {
        what
    }
}

fn build_admit_description(
    target: &str,
    full_sha: &str,
    subject: &str,
    diff: &DeclarationDiff,
) -> String {
    let short = &full_sha[..12.min(full_sha.len())];
    let mut desc = format!(
        "provable admit --rev {short} {target} ({subject}) — moves signed channel, pushes branch, and deploys to followers"
    );
    if diff.requires_approval {
        let changed: Vec<String> = diff
            .added_or_changed
            .iter()
            .map(|d| format!("{}: {}", d.file, d.statement))
            .collect();
        desc.push_str(&format!(
            " | PRIVILEGED FLAKE DECLARATIONS CHANGED ({})",
            changed.join("; ")
        ));
    }
    desc
}

async fn run_provable_host(
    provable_bin: &Path,
    cwd: &Path,
    args: &[String],
    host_env: &[(String, String)],
) -> Result<(bool, Option<i32>, String, String)> {
    let mut cmd = Command::new(provable_bin);
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let allowed: HashSet<&str> = HOST_PROVABLE_ENV_KEYS.iter().copied().collect();
    for (k, v) in host_env {
        if allowed.contains(k.as_str()) {
            cmd.env(k, v);
        }
    }

    let output = tokio::time::timeout(PROVABLE_TIMEOUT, cmd.output())
        .await
        .map_err(|_| {
            Error::Invalid(format!(
                "provable timed out after {}s",
                PROVABLE_TIMEOUT.as_secs()
            ))
        })?
        .map_err(|e| Error::Io(std::io::Error::other(format!("spawn provable: {e}"))))?;

    Ok((
        output.status.success(),
        output.status.code(),
        tail_utf8(&output.stdout, MAX_OUTPUT_BYTES),
        tail_utf8(&output.stderr, MAX_OUTPUT_BYTES),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scanner_detects_privileged_declarations_and_ignores_comments_and_false() {
        let nix = r#"
        {
          # host = true;
          /* network = true; borrows = [ "ssh" ]; */
          checks.safe = {
            host = false;
            network = false;
            borrows = [];
            localhost = true;
          };
          checks.app = {
            host = true;
            network = true;
            borrows = [ "nix-cache" ];
          };
        }
        "#;
        let decls = scan_nix_privileged_declarations("flake.nix", nix);
        assert_eq!(decls.len(), 3);
        assert!(decls.iter().any(|d| d.statement == "host = true"));
        assert!(decls.iter().any(|d| d.statement == "network = true"));
        assert!(
            decls
                .iter()
                .any(|d| d.statement == "borrows = [ \"nix-cache\" ]")
        );
    }

    #[test]
    fn compare_flags_new_or_changed_declarations_and_passes_unchanged() {
        let base = scan_nix_privileged_declarations("flake.nix", "{ app = { host = true; }; }");
        let same = scan_nix_privileged_declarations("flake.nix", "{ app = { host = true; }; }");
        let diff_same = compare_privileged_declarations(Some("abc".into()), &base, &same);
        assert!(!diff_same.requires_approval);
        assert!(diff_same.added_or_changed.is_empty());

        let expanded = scan_nix_privileged_declarations(
            "flake.nix",
            "{ app = { host = true; network = true; }; }",
        );
        let diff_exp = compare_privileged_declarations(Some("abc".into()), &base, &expanded);
        assert!(diff_exp.requires_approval);
        assert_eq!(diff_exp.added_or_changed.len(), 1);
        assert_eq!(diff_exp.added_or_changed[0].attribute, "network");

        // No baseline admitted commit yet + privileged decl present -> requires approval.
        let diff_no_base = compare_privileged_declarations(None, &[], &base);
        assert!(diff_no_base.requires_approval);
    }
}
