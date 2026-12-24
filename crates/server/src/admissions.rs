//! The task ID is also the Provable attempt name. Recovery observes it, never
//! submits a second admission. A task may eventually report several run IDs.
use crate::engine::{Engine, Error, Push, Result, new_id, now_ms};
use crate::provable_ops::HOST_PROVABLE_ENV_KEYS;
use nc_protocol::{Event, Sender};
use nc_store::Admission;
use serde_json::{Value, json};
use std::{path::Path, process::Stdio, sync::atomic::Ordering, time::Duration};
use tokio::{process::Command, sync::oneshot};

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

fn status(job: &Admission) -> Value {
    json!({"task_id":job.id,"target":job.target,"rev":job.rev,"started_at":job.started,
        "state":job.state,"result":job.result})
}

enum Observation {
    Running,
    Unknown,
    Ended(Value),
}

// Attempt files reside in project state. Never forward arbitrary diagnostics,
// paths, keys or PIDs to agents, or use a PID from disk to signal a process.
fn parse(job: &Admission, v: &Value) -> Observation {
    let b = &v["began"];
    if v["schema"] != "provable.attempt_shown.v1"
        || b["name"] != job.id
        || b["target"] != job.target
        || b["commit"] != job.rev
    {
        return Observation::Unknown;
    }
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
    let runs: Vec<_> = end["runs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|s| s.len() <= 128 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        .collect();
    Observation::Ended(
        json!({"came":end["came"],"channel":end["channel"],"branch":end["branch"],"runs":runs}),
    )
}

impl Engine {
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

    pub fn admission_status(&self, thread: &str, id: &str, cancel: bool) -> Result<Value> {
        let store = self.inner.store.lock().unwrap();
        let missing = || Error::NotFound("admission task".into());
        if !store.admission_watchers(id)?.iter().any(|t| t == thread) {
            return Err(missing());
        }
        let mut job = store.admission(id)?.ok_or_else(missing)?;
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
            store.admission_progress(id, "cancel_requested")?;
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
            let mut cmd = command(&bin, &job, self);
            cmd.args(["show", "attempt", &job.target, &job.id, "--json"])
                .stdout(Stdio::piped())
                .kill_on_drop(true);
            let observation =
                match tokio::time::timeout(Duration::from_secs(30), cmd.output()).await {
                    Ok(Ok(out)) if out.status.success() => serde_json::from_slice(&out.stdout)
                        .map(|v| parse(&job, &v))
                        .unwrap_or(Observation::Unknown),
                    Ok(Ok(out)) if out.status.code() == Some(1) && exit == Some(2) => {
                        Observation::Ended(json!({"came":"not_started","runs":[]}))
                    }
                    _ => Observation::Unknown,
                };
            let result = match observation {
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
        shown["state"] = json!("running");
        shown["end"] = Value::Null;
        assert!(matches!(parse(&job, &shown), Observation::Running));
        shown["schema"] = json!("future");
        assert!(matches!(parse(&job, &shown), Observation::Unknown));
    }
}
