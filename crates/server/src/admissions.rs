//! The task ID is also the Provable attempt name. Recovery observes it, never
//! submits a second admission. A task may eventually report several run IDs.
use crate::engine::{Engine, Error, Push, Result, new_id, now_ms};
use crate::provable_ops::HOST_PROVABLE_ENV_KEYS;
use nc_protocol::{Event, Sender};
use nc_store::Admission;
use serde_json::{Value, json};
use std::{path::Path, process::Stdio, sync::atomic::Ordering, time::Duration};
use tokio::io::AsyncReadExt;
use tokio::{process::Command, sync::oneshot};

mod run_view;

struct RunRequest<'a> {
    run: &'a str,
    sample: Option<(&'a str, u64)>,
}

fn command(bin: &Path, job: &Admission, engine: &Engine) -> Command {
    let mut cmd = Command::new(bin);
    cmd.current_dir(&job.cwd)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (k, v) in &engine.inner.cfg.env {
        if HOST_PROVABLE_ENV_KEYS.contains(&k.as_str()) {
            cmd.env(k, v);
        }
    }
    cmd
}

// Commands read project-controlled records. Bound the response before parsing it.
async fn read_json(mut cmd: Command) -> std::result::Result<Value, Option<i32>> {
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut child = cmd
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| None)?;
        let mut bytes = Vec::new();
        const LIMIT: u64 = 4 * 1024 * 1024;
        child
            .stdout
            .take()
            .ok_or(None)?
            .take(LIMIT + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| None)?;
        if bytes.len() as u64 > LIMIT {
            return Err(None);
        }
        let exit = child.wait().await.map_err(|_| None)?;
        if !exit.success() {
            return Err(exit.code());
        }
        serde_json::from_slice(&bytes).map_err(|_| None)
    })
    .await
    .map_err(|_| None)?
}

async fn show(
    bin: &Path,
    job: &Admission,
    engine: &Engine,
) -> std::result::Result<Value, Option<i32>> {
    let mut cmd = command(bin, job, engine);
    cmd.args(["show", "attempt", &job.target, &job.id, "--json"]);
    read_json(cmd).await
}

fn run_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn timestamp(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| {
        s.len() <= 40
            && s.bytes()
                .all(|b| b.is_ascii_digit() || b"T:+-.Z".contains(&b))
    })
}

// Expose progress, never log content, arbitrary event payloads or host paths.
fn sample_summary(v: &Value, run: &str, check: &str, after: u64) -> Result<Value> {
    if v["run"] != run
        || v["check"] != check
        || !matches!(
            v["step"].as_str(),
            Some("not started" | "running" | "ended" | "reused")
        )
    {
        return Err(Error::Invalid("unrecognized Provable sample".into()));
    }
    let events = v["events"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["index"].as_u64().is_some_and(|i| i > after))
        .take(64)
        .map(|e| {
            let by = e["by"]
                .as_str()
                .filter(|s| matches!(*s, "provable" | "command"));
            let kind = e["event"]["kind"].as_str().filter(|s| {
                matches!(
                    *s,
                    "step"
                        | "wait"
                        | "reused"
                        | "test"
                        | "metric"
                        | "fetch"
                        | "service"
                        | "command"
                )
            });
            json!({"index": e["index"].as_u64(), "at": timestamp(&e["at"]),
                   "by": by, "kind": kind, "unreadable": !e["unreadable"].is_null()})
        })
        .collect::<Vec<_>>();
    Ok(
        json!({"run":run,"check":check,"at":timestamp(&v["at"]),"step":v["step"],
        "state":step_state(&v["state"]),
        "log_bytes":v["log_bytes"].as_u64(),"log_events":v["log_events"].as_u64(),
        "next_after":events.last().and_then(|e| e["index"].as_u64()).unwrap_or(after),
        "events":events,"removed":!v["removed"].is_null(),
        "reused_run":v["reused"]["run"].as_str().filter(|s| run_id(s))}),
    )
}

fn step_state(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| {
        matches!(
            *s,
            "Succeeded" | "Failed" | "Reused" | "Blocked" | "NotStarted" | "Uncertain"
        )
    })
}

fn step_name(name: &str) -> bool {
    name.len() <= 255
        && !matches!(name, "." | "..")
        && crate::provable_ops::validate_check_name(name).is_ok()
}

fn run_link(r: &Value) -> Option<Value> {
    let run = r["run"].as_str().filter(|s| run_id(s))?;
    let command = r["command"]
        .as_str()
        .filter(|s| matches!(*s, "admit" | "build" | "take"));
    let state = r["state"].as_str().filter(|s| {
        matches!(
            *s,
            "beginning" | "running" | "ended" | "cut_short" | "stopped" | "unread"
        )
    })?;
    let checks = r["checks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|s| step_name(s))
        .collect::<Vec<_>>();
    let steps = r["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let step = entry["step"].as_str().filter(|name| step_name(name))?;
            Some(json!({"step": step, "state": step_state(&entry["state"])}))
        })
        .collect::<Vec<_>>();
    Some(json!({
        "run": run, "command": command, "state": state,
        "started": timestamp(&r["started"]), "checks": checks, "steps": steps
    }))
}

fn has_run_links(v: &Value) -> bool {
    matches!(
        v["schema"].as_str(),
        Some("provable.attempt_shown.v2" | "provable.attempt_shown.v3")
    )
}

fn run_links(v: &Value) -> Vec<Value> {
    if !has_run_links(v) {
        return vec![];
    }
    v["runs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(run_link)
        .collect()
}

fn status(job: &Admission) -> Value {
    let schema = job.state.strip_prefix("unsupported_schema:");
    let mut value = json!({"task_id":job.id,"target":job.target,"rev":job.rev,"started_at":job.started,
        "state":job.state,"result":job.result});
    if let Some(schema) = schema {
        value["state"] = json!("unsupported_schema");
        value["schema"] = json!(schema);
        value["action"] =
            json!("Update the server and restart to resume observation. Do not resubmit.");
    }
    value
}

enum Observation {
    Running,
    Unknown,
    Unsupported(String),
    Ended(Value),
}

// Attempt files reside in project state. Never forward arbitrary diagnostics,
// paths, keys or PIDs to agents, or use a PID from disk to signal a process.
fn validate_attempt(job: &Admission, v: &Value) -> std::result::Result<(), Observation> {
    let b = &v["began"];
    let target = match v["schema"].as_str() {
        Some("provable.attempt_shown.v1" | "provable.attempt_shown.v2") => &b["target"],
        Some("provable.attempt_shown.v3") => {
            if b["kind"] != "admission" {
                return Err(Observation::Unknown);
            }
            &b["of"]
        }
        Some(name)
            if name.len() <= 80
                && name.starts_with("provable.attempt_shown.v")
                && name["provable.attempt_shown.v".len()..]
                    .bytes()
                    .all(|b| b.is_ascii_digit()) =>
        {
            return Err(Observation::Unsupported(name.into()));
        }
        Some(_) => return Err(Observation::Unsupported("unrecognized".into())),
        None => return Err(Observation::Unknown),
    };
    if b["name"] != job.id || target.as_str() != Some(job.target.as_str()) || b["commit"] != job.rev
    {
        return Err(Observation::Unknown);
    }
    Ok(())
}

fn parse(job: &Admission, v: &Value) -> Observation {
    if let Err(issue) = validate_attempt(job, v) {
        return issue;
    }
    let b = &v["began"];
    let end = &v["end"];
    match v["state"].as_str() {
        Some("running") if end.is_null() => return Observation::Running,
        Some("ended" | "cut_short") => {}
        _ => return Observation::Unknown,
    }
    if !matches!(
        end["came"].as_str(),
        Some(
            "admitted"
                | "not_published"
                | "refused"
                | "checks_failed"
                | "builds_failed"
                | "off_line"
                | "interrupted"
                | "error"
                | "cut_short"
        )
    ) {
        return Observation::Unknown;
    }
    if v["state"] == "cut_short" && end["came"] != "cut_short" {
        return Observation::Unknown;
    }
    for field in ["channel", "branch"] {
        if !end[field].is_null() && !matches!(end[field].as_str(), Some("yes" | "no" | "unknown")) {
            return Observation::Unknown;
        }
        if end["came"] == "cut_short"
            && (!b[field].is_null() || !end[field].is_null())
            && !matches!(end[field].as_str(), Some("yes" | "no"))
        {
            return Observation::Unknown;
        }
    }
    let runs: Vec<_> = if has_run_links(v) {
        run_links(v)
            .into_iter()
            .map(|link| link["run"].clone())
            .collect()
    } else {
        end["runs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|s| s.as_str().is_some_and(run_id))
            .cloned()
            .collect()
    };
    let mut result = json!({"came":end["came"],"channel":end["channel"],"branch":end["branch"],"runs":runs,"unread":!v["unread"].is_null()});
    // The admission decision stands even when the optional explanation is
    // missing or newer than this reader. Never forward why, pass paths or keys.
    if let Some(unmet) = v["unmet"].as_array().filter(|items| !items.is_empty()) {
        let rows: Vec<_> = unmet
            .iter()
            .filter_map(|r| {
                let kind = r["kind"]
                    .as_str()
                    .filter(|s| matches!(*s, "check" | "build" | "channel" | "lock"))?;
                let system = r["system"].as_str().filter(|s| step_name(s))?;
                let name = r["name"].as_str().filter(|s| step_name(s))?;
                let reason = r["reason"].as_str().filter(|s| {
                    matches!(
                        *s,
                        "failed"
                            | "not_run"
                            | "blocked"
                            | "no_answer"
                            | "not_shared"
                            | "unreadable"
                    )
                });
                Some(json!({"kind":kind,"system":system,"name":name,"reason":reason}))
            })
            .take(64)
            .collect();
        result["unmet_omitted"] = json!(unmet.len() - rows.len());
        result["unmet"] = Value::Array(rows);
    }
    if v["schema"] == "provable.attempt_shown.v3" && !end["effect"].is_null() {
        if !matches!(
            end["effect"].as_str(),
            Some("kept" | "undone" | "uncertain")
        ) {
            return Observation::Unknown;
        }
        result["effect"] = end["effect"].clone();
    }
    Observation::Ended(result)
}

pub(crate) struct Snapshot {
    requested: std::time::Instant,
    progress: Option<Value>,
}

impl Engine {
    // WebSocket commands share the read loop with approvals and interrupts.
    // Always answer from SQLite plus a recent observation, refreshing off-loop.
    pub(crate) fn admission_rows(&self, thread: &str) -> Result<Vec<Value>> {
        let ids = self.with_store(|s| s.thread_admissions(thread))?;
        let mut rows = Vec::new();
        for id in ids {
            let mut row = self.admission_status(thread, &id, false)?;
            if row["result"].is_null() && row["state"] != "unsupported_schema" {
                let mut cache = self.inner.admission_views.lock().unwrap();
                cache.retain(|_, entry| entry.requested.elapsed() < Duration::from_secs(20));
                if let Some(progress) = cache.get(&id).and_then(|s| s.progress.as_ref()) {
                    for field in ["runs", "unread", "progress"] {
                        if let Some(value) = progress.get(field) {
                            row[field] = value.clone();
                        }
                    }
                } else {
                    row["progress"] = json!("refreshing");
                }
                if cache
                    .get(&id)
                    .is_none_or(|s| s.requested.elapsed() >= Duration::from_secs(4))
                {
                    let requested = std::time::Instant::now();
                    cache
                        .entry(id.clone())
                        .or_insert(Snapshot {
                            requested,
                            progress: None,
                        })
                        .requested = requested;
                    let engine = self.clone();
                    let thread = thread.to_owned();
                    tokio::spawn(async move {
                        let read = engine.admission_progress(&thread, &id, None);
                        let progress = tokio::time::timeout(Duration::from_secs(3), read)
                            .await
                            .ok()
                            .and_then(Result::ok)
                            .unwrap_or_else(|| json!({"progress":"unavailable"}));
                        if let Some(entry) =
                            engine.inner.admission_views.lock().unwrap().get_mut(&id)
                        {
                            entry.progress = Some(progress);
                        }
                    });
                }
            }
            rows.push(row);
        }
        Ok(rows)
    }

    pub(crate) fn replay_admission(
        &self,
        job: &Admission,
        target: &str,
        sha: &str,
    ) -> Result<Value> {
        if job.target != target || job.rev != sha {
            return Err(Error::Invalid(
                "client_request_id already used for another admission".into(),
            ));
        }
        Ok(status(job))
    }

    pub(crate) fn launch_admission(
        &self,
        job: Admission,
        key: &str,
        bin: &Path,
        wait: Option<u32>,
    ) -> Result<Value> {
        let (mut job, launch) = {
            let mut store = self.inner.store.lock().unwrap();
            if let Some(prev) = store.admission_for(&job.owner, key)? {
                return self.replay_admission(&prev, &job.target, &job.rev);
            }
            store.claim_admission(&job, key)?
        };
        if !launch {
            return Ok(status(&job));
        }
        let mut cmd = command(bin, &job, self);
        cmd.args(["admit", "--rev", &job.rev, "--attempt", &job.id]);
        if let Some(w) = wait {
            cmd.arg("--wait").arg(w.clamp(1, 3600).to_string());
        }
        // No stdio pipes or kill-on-drop dependency on the MCP connection.
        cmd.arg(&job.target).process_group(0).kill_on_drop(false);
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(e) => {
                self.complete_admission(&job, &json!({"came":"launch_failed","runs":[]}))?;
                return Err(Error::Io(e));
            }
        };
        let (tx, rx) = oneshot::channel();
        self.inner
            .admission_cancels
            .lock()
            .unwrap()
            .insert(job.id.clone(), tx);
        job.state = "running".into();
        let receipt = status(&job);
        let progress = self.with_store(|s| s.admission_progress(&job.id, "running"));
        let engine = self.clone();
        tokio::spawn(async move {
            let exit = tokio::select! {
                result = child.wait() => result,
                Ok(()) = rx => {
                    if let Some(pid) = child.id() {
                        // SAFETY: this is our unreaped child, never a recovered PID.
                        #[allow(unsafe_code)]
                        unsafe {
                            libc::kill(pid as libc::pid_t, libc::SIGTERM);
                        }
                    }
                    child.wait().await
                }
            };
            engine
                .inner
                .admission_cancels
                .lock()
                .unwrap()
                .remove(&job.id);
            engine
                .observe_admission(job, exit.ok().and_then(|s| s.code()))
                .await;
        });
        progress?;
        Ok(receipt)
    }

    /// Fetch live observations only for watchers, and only on request. The
    /// monitor remains the sole writer of terminal results.
    pub async fn admission_progress(
        &self,
        thread: &str,
        id: &str,
        sample: Option<(&str, &str, u64)>,
    ) -> Result<Value> {
        self.observe_progress(
            thread,
            id,
            sample.map(|(run, check, after)| RunRequest {
                run,
                sample: Some((check, after)),
            }),
        )
        .await
    }

    pub async fn admission_run(&self, thread: &str, id: &str, run: &str) -> Result<Value> {
        self.observe_progress(thread, id, Some(RunRequest { run, sample: None }))
            .await
    }

    async fn observe_progress(
        &self,
        thread: &str,
        id: &str,
        detail: Option<RunRequest<'_>>,
    ) -> Result<Value> {
        let job = self.watched_admission(thread, id)?;
        let bin = self.inner.devshell.provable_path();
        let mut reply = status(&job);
        let mut runs = reply["result"]["runs"].clone();
        if job.result.is_none() && reply["state"] != "unsupported_schema" {
            let shown = if let Some(bin) = &bin {
                show(bin, &job, self).await.ok()
            } else {
                None
            };
            let v = shown.unwrap_or_default();
            match validate_attempt(&job, &v) {
                Err(Observation::Unsupported(schema)) => {
                    let mut job = job.clone();
                    job.state = format!("unsupported_schema:{schema}");
                    reply = status(&job);
                }
                Err(_) => reply["progress"] = json!("unavailable"),
                Ok(()) => {
                    let links = run_links(&v);
                    runs = json!(links.iter().map(|r| &r["run"]).collect::<Vec<_>>());
                    reply["runs"] = Value::Array(links);
                    reply["unread"] = json!(!v["unread"].is_null());
                }
            }
        }
        if let Some(RunRequest { run, sample }) = detail {
            if !run_id(run)
                || !runs
                    .as_array()
                    .is_some_and(|ids| ids.iter().any(|id| id == run))
            {
                return Err(Error::Invalid("run is not linked to this admission".into()));
            }
            let bin = bin.ok_or_else(|| Error::NotFound("provable".into()))?;
            let mut cmd = command(&bin, &job, self);
            let Some((check, after)) = sample else {
                cmd.args(["show", "run", run, "--json"]);
                reply["inspection"] = match read_json(cmd).await {
                    Ok(v) => run_view::summary(&v, run, &job.id, &job.target)?,
                    Err(_) => json!({"available":false}),
                };
                return Ok(reply);
            };
            if !step_name(check) {
                return Err(Error::Invalid("invalid check".into()));
            }
            cmd.args([
                "sample",
                check,
                "--run",
                run,
                "--after",
                &after.to_string(),
                "--lines",
                "0",
            ]);
            let v = read_json(cmd)
                .await
                .map_err(|_| Error::Invalid("Provable sample unavailable".into()))?;
            reply["sample"] = sample_summary(&v, run, check, after)?;
        }
        Ok(reply)
    }

    fn watched_admission(&self, thread: &str, id: &str) -> Result<Admission> {
        let store = self.inner.store.lock().unwrap();
        let missing = || Error::NotFound("admission task".into());
        if !store.admission_watchers(id)?.iter().any(|t| t == thread) {
            return Err(missing());
        }
        store.admission(id)?.ok_or_else(missing)
    }

    pub fn admission_status(&self, thread: &str, id: &str, cancel: bool) -> Result<Value> {
        let mut job = self.watched_admission(thread, id)?;
        if cancel && job.result.is_none() && job.state != "cancel_requested" {
            if job.owner != thread {
                return Err(Error::Invalid(
                    "only the initiating thread may cancel".into(),
                ));
            }
            let tx = self
                .inner
                .admission_cancels
                .lock()
                .unwrap()
                .remove(id)
                .ok_or_else(|| {
                    Error::Invalid("no owned live process to cancel; check status".into())
                })?;
            tx.send(())
                .map_err(|_| Error::Invalid("process already ended".into()))?;
            self.with_store(|s| s.admission_progress(id, "cancel_requested"))?;
            job.state = "cancel_requested".into();
        }
        Ok(status(&job))
    }

    pub(crate) fn recover_admissions(&self) -> Result<()> {
        for id in self.with_store(|s| s.open_admissions())? {
            if let Some(job) = self.with_store(|s| s.admission(&id))? {
                let engine = self.clone();
                tokio::spawn(async move {
                    engine.observe_admission(job, None).await;
                });
            }
        }
        Ok(())
    }

    async fn observe_admission(&self, job: Admission, exit: Option<i32>) {
        let mut delay = 2;
        while !self.inner.shutting_down.load(Ordering::SeqCst) {
            let Some(bin) = self.inner.devshell.provable_path() else {
                let _ = self.with_store(|s| s.admission_progress(&job.id, "unknown"));
                return;
            };
            let observation = match show(&bin, &job, self).await {
                Ok(v) => parse(&job, &v),
                Err(Some(1)) if exit == Some(2) => {
                    Observation::Ended(json!({"came":"not_started","runs":[]}))
                }
                _ => Observation::Unknown,
            };
            let result = match observation {
                Observation::Unsupported(schema) => {
                    tracing::warn!(task=%job.id, %schema, "unsupported Provable attempt schema; upgrade and restart to reconcile");
                    if let Err(e) = self.with_store(|s| {
                        s.admission_progress(&job.id, &format!("unsupported_schema:{schema}"))
                    }) {
                        Err(Error::from(e))
                    } else {
                        return;
                    }
                }
                Observation::Running => self
                    .with_store(|s| s.admission_progress(&job.id, "running"))
                    .map_err(Error::from),
                Observation::Unknown => self
                    .with_store(|s| s.admission_progress(&job.id, "unknown"))
                    .map_err(Error::from),
                Observation::Ended(end) => match self.complete_admission(&job, &end) {
                    Ok(()) => return,
                    Err(e) => Err(e),
                },
            };
            if let Err(e) = result {
                tracing::warn!(task=%job.id,error=%e,"admission reconciliation failed");
            }
            tokio::time::sleep(Duration::from_secs(delay)).await;
            delay = (delay * 2).min(60);
        }
    }

    fn complete_admission(&self, job: &Admission, end: &Value) -> Result<()> {
        let mut store = self.inner.store.lock().unwrap();
        let shell = store.shell()?;
        let mut events = vec![];
        for thread in store.admission_watchers(&job.id)? {
            if !shell
                .threads
                .iter()
                .any(|t| t.id == thread && t.project_id == job.project && !t.archived)
            {
                continue;
            }
            let outcome = end["came"].as_str().unwrap_or("unknown");
            let mut text = format!(
                "Provable admission {} for {} at {} ended with outcome {outcome}.",
                job.id, job.target, job.rev
            );
            for (field, label) in [("channel", "Published"), ("branch", "Landed")] {
                if let Some(value) = end[field].as_str() {
                    text.push_str(&format!(" {label}: {value}."));
                }
            }
            text.push_str(" This report grants no approval to retry.");
            // Terminal admission reports are intentionally exempt from agent-to-agent wakeup
            // hop/budget caps: every admission is explicitly human-approved, and its one-shot
            // completion report must always reach watching threads. Because no queued_wakeup_hops
            // row is recorded for these system notices, promoting one preserves the thread's
            // existing hop counter rather than resetting it to 0.
            events.push(Event::MessageQueued {
                review: false,
                thread_id: thread.clone(),
                message_id: new_id(),
                text,
                sender: Some(Sender::Agent {
                    thread_id: thread,
                    title: "Provable admission".into(),
                }),
            });
        }
        for stored in store.finish_admission(&job.id, end, now_ms(), events)? {
            let thread = stored.event.thread_id().unwrap().to_owned();
            let _ = self.inner.pushes.send(Push::Event(stored));
            let _ = self.inner.idle.send(thread);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sample_cursor_preserves_unreadable_events_and_pagination() {
        let events = (1..=70)
            .map(|i| json!({"index":i,"unreadable":"private"}))
            .collect::<Vec<_>>();
        let v =
            json!({"run":"r","check":"c","step":"reused","reused":{"run":"prior"},"events":events});
        let page = sample_summary(&v, "r", "c", 2).unwrap();
        assert_eq!(page["next_after"], 66);
        assert_eq!(page["events"][0]["unreadable"], true);
        assert_eq!(page["reused_run"], "prior");
        assert!(!page.to_string().contains("private"));
        assert_eq!(sample_summary(&v, "r", "c", 66).unwrap()["next_after"], 70);
        assert!(sample_summary(&v, "wrong", "c", 2).is_err());
    }

    #[test]
    fn recovery_requires_matching_identity_and_definite_remote_observations() {
        let job = Admission {
            id: "id".into(),
            target: "main".into(),
            rev: "sha".into(),
            project: "p".into(),
            owner: "t".into(),
            cwd: "repo".into(),
            state: "running".into(),
            started: 0,
            result: None,
        };
        let mut shown = json!({"schema":"provable.attempt_shown.v1","began":{"name":"id","target":"main","commit":"sha","branch":{"branch":"main"}},"state":"cut_short","end":{"came":"cut_short","branch":"unknown","said":"private diagnostics"}});
        assert!(matches!(parse(&job, &shown), Observation::Unknown));
        shown["end"]["branch"] = json!("yes");
        let Observation::Ended(result) = parse(&job, &shown) else {
            panic!("expected definite result")
        };
        assert!(result.get("said").is_none());
        for field in ["commit", "target", "name"] {
            let mut mismatch = shown.clone();
            mismatch["began"][field] = json!("other");
            assert!(matches!(parse(&job, &mismatch), Observation::Unknown));
        }
        shown["schema"] = json!("provable.attempt_shown.v2");
        shown["runs"] = json!([{"run":"r","state":"cut_short","command":"admit"},{"run":"b","state":"unread","why":"private"}]);
        shown["end"]["runs"] = json!(["unrelated"]);
        let Observation::Ended(result) = parse(&job, &shown) else {
            panic!()
        };
        assert_eq!(result["runs"], json!(["r", "b"]));
        let mut v3 = shown.clone();
        v3["schema"] = json!("provable.attempt_shown.v3");
        v3["began"] = json!({"name":"id","kind":"admission","of":"main","commit":"sha"});
        assert!(matches!(parse(&job, &v3), Observation::Ended(ref value) if value == &result));
        let mut refused = v3.clone();
        refused["state"] = json!("ended");
        refused["end"] = json!({"came":"refused"});
        refused["unmet"] = json!([
            {"kind":"check","system":"x86_64-linux","name":"tests","reason":"no_answer","why":"private","pass":"/private"},
            {"kind":"build","system":"aarch64-darwin","name":"app","reason":"private"},
            {"kind":"check","system":"x86_64-linux","name":"../private","reason":"failed"}
        ]);
        let Observation::Ended(report) = parse(&job, &refused) else {
            panic!()
        };
        assert_eq!(report["unmet"][0]["reason"], "no_answer");
        assert_eq!(report["unmet"][1]["reason"], Value::Null);
        assert_eq!(report["unmet_omitted"], 1);
        assert!(!report.to_string().contains("private"));
        for field in ["name", "commit", "kind", "of"] {
            let mut wrong = v3.clone();
            wrong["began"]["target"] = json!("main");
            wrong["began"][field] = json!("other");
            assert!(matches!(parse(&job, &wrong), Observation::Unknown));
        }
        for effect in ["kept", "undone", "uncertain"] {
            v3["end"]["effect"] = json!(effect);
            assert!(
                matches!(parse(&job, &v3), Observation::Ended(value) if value["effect"] == effect)
            );
        }
        v3["end"]["effect"] = json!("private");
        assert!(matches!(parse(&job, &v3), Observation::Unknown));
        v3["state"] = json!("running");
        v3["end"] = Value::Null;
        assert!(matches!(parse(&job, &v3), Observation::Running));
        shown["state"] = json!("running");
        shown["end"] = Value::Null;
        assert!(matches!(parse(&job, &shown), Observation::Running));
        shown["schema"] = json!("provable.attempt_shown.v9");
        assert!(matches!(parse(&job, &shown), Observation::Unsupported(_)));
    }
}
