use super::{Event, Result, Store, Stored, append_event, invariant};
use rusqlite::{OptionalExtension, params};
use serde_json::Value;

#[derive(Debug, Clone)]
pub struct Admission {
    pub id: String,
    pub project: String,
    pub cwd: String,
    pub target: String,
    pub rev: String,
    pub owner: String,
    pub started: i64,
    pub state: String,
    pub result: Option<Value>,
}

impl Store {
    pub fn admission(&self, id: &str) -> Result<Option<Admission>> {
        let row = self.conn.query_row(
            "SELECT project,cwd,target,rev,owner,started,state,result FROM admissions WHERE id=?1",
            [id],
            |r| {
                let job = Admission {
                    id: id.into(),
                    project: r.get(0)?,
                    cwd: r.get(1)?,
                    target: r.get(2)?,
                    rev: r.get(3)?,
                    owner: r.get(4)?,
                    started: r.get(5)?,
                    state: r.get(6)?,
                    result: None,
                };
                Ok((job, r.get::<_,Option<String>>(7)?))
            },
        ).optional()?;
        let Some((mut job, result)) = row else {
            return Ok(None);
        };
        job.result = result.map(|s| serde_json::from_str(&s)).transpose()?;
        Ok(Some(job))
    }

    pub fn admission_for(&self, thread: &str, key: &str) -> Result<Option<Admission>> {
        let id: Option<String> = self
            .conn
            .query_row(
                "SELECT attempt FROM admission_requests WHERE thread=?1 AND request=?2",
                params![thread, key],
                |r| r.get(0),
            )
            .optional()?;
        match id {
            Some(id) => self.admission(&id),
            None => Ok(None),
        }
    }

    /// Show active tasks first, then the most recent result. A retry can
    /// create several request receipts for the same watched task.
    pub fn thread_admissions(&self, thread: &str) -> Result<Vec<String>> {
        Ok(self
            .conn
            .prepare(
                "SELECT id FROM admissions WHERE id IN
             (SELECT attempt FROM admission_requests WHERE thread=?1)
             ORDER BY result IS NULL DESC, started DESC, id LIMIT 3",
            )?
            .query_map([thread], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn open_admissions(&self) -> Result<Vec<String>> {
        Ok(self
            .conn
            .prepare("SELECT id FROM admissions WHERE result IS NULL")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Claim the target before spawning. Only independently authorized callers
    /// in the same checkout may join an existing publication.
    pub fn claim_admission(&mut self, job: &Admission, key: &str) -> Result<(Admission, bool)> {
        let tx = self.conn.transaction()?;
        let inserted = tx.execute(
            "INSERT INTO admissions(id,project,cwd,target,rev,owner,started,state)
            VALUES(?1,?2,?3,?4,?5,?6,?7,'starting')
            ON CONFLICT(project,target) WHERE result IS NULL DO NOTHING",
            params![
                job.id,
                job.project,
                job.cwd,
                job.target,
                job.rev,
                job.owner,
                job.started
            ],
        )?;
        let id: String = tx
            .query_row(
                "SELECT id FROM admissions WHERE project=?1 AND target=?2
             AND result IS NULL AND rev=?3 AND cwd=?4",
                params![job.project, job.target, job.rev, job.cwd],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                super::Error::Invariant("another admission is open for this target".into())
            })?;
        tx.execute(
            "INSERT INTO admission_requests(thread,request,attempt) VALUES(?1,?2,?3)",
            params![job.owner, key, id],
        )?;
        tx.commit()?;
        Ok((self.admission(&id)?.expect("just claimed"), inserted == 1))
    }

    pub fn admission_progress(&self, id: &str, state: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE admissions SET state=?2 WHERE id=?1 AND result IS NULL
             AND state<>?2 AND (state<>'cancel_requested' OR ?2='unknown' OR ?2 GLOB 'unsupported_schema:*')",
            params![id, state],
        )?;
        Ok(())
    }

    pub fn admission_watchers(&self, id: &str) -> Result<Vec<String>> {
        Ok(self
            .conn
            .prepare("SELECT DISTINCT thread FROM admission_requests WHERE attempt=?1")?
            .query_map([id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// A crash leaves either an open attempt or both a result and its queued notifications.
    pub fn finish_admission(
        &mut self,
        id: &str,
        result: &Value,
        at: i64,
        events: Vec<Event>,
    ) -> Result<Vec<Stored>> {
        let tx = self.conn.transaction()?;
        if tx.execute(
            "UPDATE admissions SET state='ended',result=?2 WHERE id=?1 AND result IS NULL",
            params![id, serde_json::to_string(result)?],
        )? == 0
        {
            return Ok(vec![]);
        }
        let mut stored = Vec::new();
        for event in events {
            if !matches!(event, Event::MessageQueued { review: false, .. }) {
                return invariant("invalid admission notification");
            }
            stored.push(Stored {
                seq: append_event(&tx, at, &event)?,
                at,
                event,
            });
        }
        tx.commit()?;
        Ok(stored)
    }
}
