//! The event log and its projections, in one SQLite database.
//!
//! [`Store::append`] writes events and updates the projections in one transaction, and checks
//! the invariants the projections rely on (a turn starts only on an idle thread, text is only
//! appended to a streaming item, …). A violation rolls the whole batch back. Ending a turn
//! settles everything it left open: pending requests expire and streaming items are aborted.

use std::path::Path;

use nc_protocol::{
    Account, Domain, Event, Item, ItemKind, ItemStatus, Project, Request, RequestStatus,
    Resolution, Shell, Stored, Thread, ThreadDetail, ToolCall, Turn, TurnStatus,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Serialize;
use serde::de::DeserializeOwned;

mod admissions;
pub use admissions::Admission;
mod schedules;
pub use schedules::ScheduledTask;
mod trust;

pub use trust::{Device, ENROLLMENT_TTL_MS, Enrollment};

/// Embedded SQLite schema migrations, in version order (`user_version = 1..=MIGRATIONS.len()`).
pub const MIGRATIONS: &[&str] = &[
    include_str!("migrations/001_init.sql"),
    include_str!("migrations/002_trust.sql"),
    include_str!("migrations/003_add_dirs.sql"),
    include_str!("migrations/004_enrollments.sql"),
    include_str!("migrations/005_turn_origin.sql"),
    include_str!("migrations/006_account_sign_in.sql"),
    include_str!("migrations/007_queued.sql"),
    include_str!("migrations/008_domains.sql"),
    include_str!("migrations/009_domain_authorities.sql"),
    include_str!("migrations/010_worktrees_checkpoints.sql"),
    include_str!("migrations/011_lifecycle_rollback.sql"),
    include_str!("migrations/012_modes_queue_order.sql"),
    include_str!("migrations/013_orchestration.sql"),
    include_str!("migrations/014_send_receipts.sql"),
    include_str!("migrations/015_grants.sql"),
    include_str!("migrations/016_review.sql"),
    include_str!("migrations/017_admissions.sql"),
    include_str!("migrations/018_wakeup_state.sql"),
    include_str!("migrations/019_schedules.sql"),
    include_str!("migrations/020_schedule_pins.sql"),
];

#[derive(Debug)]
pub enum Error {
    Sqlite(rusqlite::Error),
    Json(serde_json::Error),
    /// The events don't fit the current state; nothing was written.
    Invariant(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Sqlite(e) => write!(f, "sqlite: {e}"),
            Error::Json(e) => write!(f, "json: {e}"),
            Error::Invariant(e) => write!(f, "invariant: {e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Error::Sqlite(e)
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Json(e)
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

fn invariant<T>(msg: impl Into<String>) -> Result<T> {
    Err(Error::Invariant(msg.into()))
}

pub struct Store {
    conn: Connection,
}

/// A revocable, time- and resource-scoped capability grant held in SQLite.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CapabilityGrant {
    pub id: String,
    pub thread_id: String,
    pub domain_id: Option<String>,
    pub project_id: String,
    pub operation: String,
    pub target: Option<String>,
    pub max_uses: Option<u32>,
    pub uses: u32,
    pub expires_at: i64,
    pub revoked_at: Option<i64>,
    pub created_at: i64,
}

/// A search hit across threads (title and item text).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ThreadSearchHit {
    pub thread_id: String,
    pub project_id: String,
    pub title: String,
    pub snippet: Option<String>,
    pub updated_at: i64,
}

/// Durable wakeup accounting updates committed atomically with an event batch.
#[derive(Debug, Default, Clone)]
pub struct WakeupCommit {
    /// `(thread_id, hop)` for direct agent-initiated turn starts: sets `thread_wakeup_state`
    /// and records a rolling-window wakeup event.
    pub wakeups: Vec<(String, u8)>,
    /// `(thread_id, message_id, hop)` for queued agent messages/notices: persists the hop on
    /// the queued message until promotion and records a rolling-window wakeup event at intake
    /// without overwriting the target thread's currently running turn hop.
    pub queued_wakeups: Vec<(String, String, u8)>,
    /// Threads whose hop counter resets to `0` on a genuine human turn start/promotion.
    pub reset_hops: Vec<String>,
    /// `(thread_id, hop)` monotonic hop raises (`MAX(hop, excluded.hop)`) without charging a
    /// new wakeup event (used when promoting a queued agent message with its intake hop).
    pub raise_hops: Vec<(String, u8)>,
    /// `(thread_id, turn_id)` turns to mark cancelled/suppressed atomically in the same
    /// transaction (requires `turn_id` to currently be `active_turn_id` on `thread_id`).
    pub suppress_turns: Vec<(String, String)>,
    /// Turn IDs whose cancellation-suppression rows clear once their `TurnEnded` commits.
    pub clear_suppressed: Vec<String>,
    /// When `wakeups` or `queued_wakeups` is non-empty, prune `wakeup_events` strictly older
    /// than this unix-ms cutoff.
    pub prune_before_ms: Option<i64>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Store> {
        Self::init(Connection::open(path)?)
    }

    /// How many turns the database at `path` marks running, read without opening it as a
    /// store: nothing is migrated or written, so any build may ask while a server of
    /// another build runs on it.
    pub fn running_turns(path: &Path) -> Result<usize> {
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        Ok(conn.query_row(
            "SELECT COUNT(*) FROM threads WHERE active_turn_id IS NOT NULL",
            [],
            |r| r.get(0),
        )?)
    }

    pub fn open_in_memory() -> Result<Store> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Store> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;",
        )?;
        let mut store = Store { conn };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&mut self) -> Result<()> {
        let version: usize = self
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version > MIGRATIONS.len() {
            return invariant(format!(
                "database is at schema {version}, newer than this build ({})",
                MIGRATIONS.len()
            ));
        }
        let tx = self.conn.transaction()?;
        for (i, sql) in MIGRATIONS.iter().enumerate().skip(version) {
            tx.execute_batch(sql)?;
            tx.pragma_update(None, "user_version", i + 1)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Append events written at `at` (unix ms). Returns the seq of the last one.
    pub fn append(&mut self, at: i64, events: &[Event]) -> Result<u64> {
        self.append_with_send_receipt(at, events, None)
    }

    /// A receipt acknowledges durable intake, not provider execution. Derive
    /// sender, destination and delivery ID from the events that actually won.
    pub fn append_with_send_receipt(
        &mut self,
        at: i64,
        events: &[Event],
        request_id: Option<&str>,
    ) -> Result<u64> {
        self.append_with_receipt_and_wakeup(at, events, request_id, &WakeupCommit::default())
    }

    /// Atomically commit events, optional `thread_send` receipt, and durable wakeup accounting
    /// (hop depth, rolling budget timestamps, and cancellation-suppression cleanup) in one SQLite
    /// transaction so any invariant violation or receipt conflict rolls back everything together.
    pub fn append_with_receipt_and_wakeup(
        &mut self,
        at: i64,
        events: &[Event],
        request_id: Option<&str>,
        wakeup: &WakeupCommit,
    ) -> Result<u64> {
        let review = events
            .iter()
            .any(|e| matches!(e, Event::MessageQueued { review: true, .. }));
        if review && (request_id.is_none() || !matches!(events, [Event::MessageQueued { .. }])) {
            return invariant("a review requires a queued receipt");
        }
        let tx = self.conn.transaction()?;
        // A checkpoint may take long enough for a queued prompt to be edited,
        // moved or withdrawn. Claim only the same head that we prepared.
        let promotion = if let [
            Event::TurnStarted {
                thread_id, turn_id, ..
            },
            Event::ItemStarted { text, .. },
            ..,
            Event::MessageUnqueued {
                thread_id: target,
                message_id,
                started_turn,
            },
        ] = events
        {
            let current = tx.query_row(
                "SELECT id = ?2 AND text = ?3 FROM queued WHERE thread_id = ?1 ORDER BY position, seq LIMIT 1",
                params![thread_id, message_id, text], |r| r.get::<_,bool>(0)
            ).optional()?;
            if target != thread_id
                || current != Some(true)
                || started_turn.as_ref() != Some(turn_id)
            {
                return invariant("queue head changed before turn start");
            }
            Some(events.len() - 1)
        } else {
            None
        };
        let mut seq = 0;
        for (index, e) in events.iter().enumerate() {
            if matches!(
                e,
                Event::MessageUnqueued {
                    started_turn: Some(_),
                    ..
                }
            ) && promotion != Some(index)
            {
                return invariant("a promotion must start its turn in the same batch");
            }
            seq = append_event(&tx, at, e)?;
            // Receipts survive rebuilds. Advance them only on live writes.
            match e.review_change() {
                Some(nc_protocol::ReviewChange::Bind { reviewer, from, to }) => {
                    move_review(&tx, reviewer, from, to.unwrap_or_default())?
                }
                Some(nc_protocol::ReviewChange::CancelThread(thread_id)) => {
                    tx.execute("UPDATE mcp_send_receipts SET review_binding='' WHERE review_binding <> '' AND (caller_thread_id=?1 OR target_thread_id=?1)",[thread_id])?;
                }
                _ => {}
            }
            if let Event::TurnStarted {
                turn_id,
                continues: Some(prev_turn_id),
                ..
            } = e
            {
                tx.execute(
                    "INSERT OR REPLACE INTO turn_schedule_pins (turn_id, thread_id, pinned_domain) \
                     SELECT ?1, thread_id, pinned_domain FROM turn_schedule_pins WHERE turn_id = ?2",
                    params![turn_id, prev_turn_id],
                )?;
                tx.execute(
                    "DELETE FROM turn_schedule_pins WHERE turn_id = ?1",
                    [prev_turn_id],
                )?;
            }
            if let Event::TurnEnded { turn_id, cause, .. } = e
                && !matches!(cause.as_deref(), Some("server_restart" | "server_shutdown"))
            {
                tx.execute(
                    "DELETE FROM turn_schedule_pins WHERE turn_id = ?1",
                    [turn_id],
                )?;
            }
            if let Event::MessageUnqueued {
                message_id,
                started_turn,
                ..
            } = e
            {
                if let Some(turn_id) = started_turn {
                    tx.execute(
                        "INSERT OR REPLACE INTO turn_schedule_pins (turn_id, thread_id, pinned_domain) \
                         SELECT ?1, thread_id, pinned_domain FROM queued_schedule_pins WHERE message_id = ?2",
                        params![turn_id, message_id],
                    )?;
                }
                tx.execute(
                    "DELETE FROM queued_wakeup_hops WHERE message_id = ?1",
                    [message_id],
                )?;
                tx.execute(
                    "DELETE FROM queued_schedule_pins WHERE message_id = ?1",
                    [message_id],
                )?;
            }
            if let Event::ThreadArchived {
                thread_id,
                archived: true,
            } = e
            {
                tx.execute(
                    "UPDATE scheduled_tasks SET cancelled_at = ?1, cancel_reason = 'thread_archived'
                     WHERE thread_id = ?2 AND cancelled_at IS NULL",
                    params![at, thread_id],
                )?;
            }
            if let Event::ThreadDeleted { thread_id } = e {
                tx.execute(
                    "DELETE FROM thread_wakeup_state WHERE thread_id = ?1",
                    [thread_id],
                )?;
                tx.execute(
                    "DELETE FROM queued_wakeup_hops WHERE thread_id = ?1",
                    [thread_id],
                )?;
                tx.execute(
                    "DELETE FROM wakeup_events WHERE thread_id = ?1",
                    [thread_id],
                )?;
                tx.execute(
                    "DELETE FROM suppressed_turn_wakeups WHERE thread_id = ?1",
                    [thread_id],
                )?;
                tx.execute(
                    "DELETE FROM scheduled_tasks WHERE thread_id = ?1",
                    [thread_id],
                )?;
                tx.execute(
                    "DELETE FROM queued_schedule_pins WHERE thread_id = ?1",
                    [thread_id],
                )?;
                tx.execute(
                    "DELETE FROM turn_schedule_pins WHERE thread_id = ?1",
                    [thread_id],
                )?;
            }
        }
        if let Some(request_id) = request_id {
            use nc_protocol::Sender;
            let (caller, target, id, delivery) = match events {
                [
                    Event::MessageQueued {
                        thread_id,
                        message_id,
                        sender:
                            Some(Sender::Agent {
                                thread_id: caller, ..
                            }),
                        ..
                    },
                    rest @ ..,
                ] => {
                    let kind = match rest {
                        [] => "queued",
                        [
                            Event::MessageReordered {
                                thread_id: t,
                                message_id: m,
                                index: 0,
                            },
                        ] if t == thread_id && m == message_id => "steered",
                        _ => return invariant("invalid thread_send queue batch"),
                    };
                    (caller, thread_id, message_id, kind)
                }
                [
                    Event::TurnStarted {
                        thread_id,
                        turn_id,
                        sender:
                            Some(Sender::Agent {
                                thread_id: caller, ..
                            }),
                        ..
                    },
                    ..,
                ] => (caller, thread_id, turn_id, "started"),
                _ => return invariant("thread_send requires a server-stamped agent delivery"),
            };
            // Never ignore a conflict: a losing writer must roll back its events too.
            tx.execute(
                "INSERT INTO mcp_send_receipts
                 (caller_thread_id,target_thread_id,client_request_id,delivery_id,delivery,created_at,review_binding)
                 VALUES (?1,?2,?3,?4,?5,?6,?7)",
                params![caller,target,request_id,id,delivery,at,review.then_some(id)],
            )?;
        }
        apply_wakeup_commit(&tx, at, wakeup)?;
        tx.commit()?;
        Ok(seq)
    }

    /// Consecutive agent-to-agent wakeup hop depth recorded for `thread_id` (0 if none).
    pub fn wakeup_hop(&self, thread_id: &str) -> Result<u8> {
        let hop: Option<i64> = self
            .conn
            .query_row(
                "SELECT hop FROM thread_wakeup_state WHERE thread_id = ?1",
                [thread_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(hop.unwrap_or(0).clamp(0, i64::from(u8::MAX)) as u8)
    }

    /// Persisted hop depth attached to queued agent message `message_id`, if any.
    pub fn queued_wakeup_hop(&self, message_id: &str) -> Result<Option<u8>> {
        let hop: Option<i64> = self
            .conn
            .query_row(
                "SELECT hop FROM queued_wakeup_hops WHERE message_id = ?1",
                [message_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(hop.map(|h| h.clamp(0, i64::from(u8::MAX)) as u8))
    }

    /// Count agent-initiated wakeups delivered to `thread_id` at or after `since_ms`.
    pub fn recent_wakeup_count(&self, thread_id: &str, since_ms: i64) -> Result<usize> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM wakeup_events WHERE thread_id = ?1 AND at_ms >= ?2",
            params![thread_id, since_ms],
            |r| r.get(0),
        )?;
        Ok(count.max(0) as usize)
    }

    /// Whether `turn_id` was explicitly cancelled by its parent and must suppress completion
    /// wakeups (and must not be auto-continued across a restart).
    pub fn is_turn_wakeup_suppressed(&self, turn_id: &str) -> Result<bool> {
        let found: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM suppressed_turn_wakeups WHERE turn_id = ?1",
                [turn_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    /// Persist cancellation suppression for `turn_id` only if it is currently the active turn of
    /// `thread_id`. Returns `true` if suppression is now recorded for the active turn.
    pub fn suppress_turn_wakeup(&self, thread_id: &str, turn_id: &str) -> Result<bool> {
        let active: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT active_turn_id FROM threads WHERE id = ?1",
                [thread_id],
                |r| r.get(0),
            )
            .optional()?;
        if active.flatten().as_deref() != Some(turn_id) {
            return Ok(false);
        }
        self.conn.execute(
            "INSERT OR IGNORE INTO suppressed_turn_wakeups (turn_id, thread_id) VALUES (?1, ?2)",
            params![turn_id, thread_id],
        )?;
        Ok(true)
    }

    /// Drop every projection and replay the whole log into it.
    pub fn rebuild(&mut self) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute_batch("DELETE FROM queued; DELETE FROM requests; DELETE FROM items; DELETE FROM turns; DELETE FROM threads; DELETE FROM accounts; DELETE FROM domains; DELETE FROM projects;")?;
        let log: Vec<(u64, i64, String)> = tx
            .prepare("SELECT seq, at, data FROM events ORDER BY seq")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (seq, at, data) in log {
            apply(&tx, seq, at, &serde_json::from_str(&data)?)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Look up a persisted `thread_send` idempotency receipt by `(caller, target, client_request_id)`.
    pub fn get_send_receipt(
        &self,
        caller_thread_id: &str,
        target_thread_id: &str,
        client_request_id: &str,
    ) -> Result<Option<(String, String, bool)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT delivery_id, delivery, review_binding IS NOT NULL FROM mcp_send_receipts \
                 WHERE caller_thread_id = ?1 AND target_thread_id = ?2 AND client_request_id = ?3",
                params![caller_thread_id, target_thread_id, client_request_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get(2)?)),
            )
            .optional()?)
    }

    /// Insert a new revocable capability grant.
    pub fn insert_grant(&self, g: &CapabilityGrant) -> Result<()> {
        self.conn.execute(
            "INSERT INTO capability_grants \
             (id, thread_id, domain_id, project_id, operation, target, max_uses, uses, expires_at, revoked_at, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                g.id,
                g.thread_id,
                g.domain_id,
                g.project_id,
                g.operation,
                g.target,
                g.max_uses,
                g.uses,
                g.expires_at,
                g.revoked_at,
                g.created_at,
            ],
        )?;
        Ok(())
    }

    /// List capability grants (optionally filtered to a single thread), newest first.
    pub fn list_grants(&self, thread_id: Option<&str>) -> Result<Vec<CapabilityGrant>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, thread_id, domain_id, project_id, operation, target, max_uses, uses, expires_at, revoked_at, created_at \
             FROM capability_grants \
             WHERE (?1 IS NULL OR thread_id = ?1) \
             ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map(params![thread_id], |r| {
            Ok(CapabilityGrant {
                id: r.get(0)?,
                thread_id: r.get(1)?,
                domain_id: r.get(2)?,
                project_id: r.get(3)?,
                operation: r.get(4)?,
                target: r.get(5)?,
                max_uses: r.get(6)?,
                uses: r.get(7)?,
                expires_at: r.get(8)?,
                revoked_at: r.get(9)?,
                created_at: r.get(10)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Immediately revoke a capability grant by exact id or unambiguous prefix.
    /// Returns the revoked grant id if matched.
    pub fn revoke_grant(&self, id_or_prefix: &str, now_ms: i64) -> Result<Option<String>> {
        let pattern = format!("{}%", escape_like(id_or_prefix));
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM capability_grants WHERE id LIKE ?1 ESCAPE '\\'")?;
        let matches: Vec<String> = stmt
            .query_map(params![pattern], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        match matches.as_slice() {
            [] => Ok(None),
            [only] => {
                self.conn.execute(
                    "UPDATE capability_grants SET revoked_at = COALESCE(revoked_at, ?1) WHERE id = ?2",
                    params![now_ms, only],
                )?;
                Ok(Some(only.clone()))
            }
            _ => invariant(format!(
                "grant prefix {id_or_prefix:?} matches {} grants",
                matches.len()
            )),
        }
    }

    /// Atomically find and consume one live (unrevoked, unexpired, under `max_uses`) grant
    /// matching `(thread_id, project_id, domain_id, operation, target)`.
    pub fn consume_matching_grant(
        &mut self,
        thread_id: &str,
        project_id: &str,
        domain_id: Option<&str>,
        operation: &str,
        target: Option<&str>,
        now_ms: i64,
    ) -> Result<Option<CapabilityGrant>> {
        let tx = self.conn.transaction()?;
        let found: Option<CapabilityGrant> = tx
            .query_row(
                "SELECT id, thread_id, domain_id, project_id, operation, target, max_uses, uses, expires_at, revoked_at, created_at \
                 FROM capability_grants \
                 WHERE thread_id = ?1 \
                   AND project_id = ?2 \
                   AND ((domain_id IS NULL AND ?3 IS NULL) OR domain_id = ?3) \
                   AND operation = ?4 \
                   AND (target IS NULL OR target = ?5) \
                   AND revoked_at IS NULL \
                   AND expires_at > ?6 \
                   AND (max_uses IS NULL OR uses < max_uses) \
                 ORDER BY created_at DESC \
                 LIMIT 1",
                params![thread_id, project_id, domain_id, operation, target, now_ms],
                |r| {
                    Ok(CapabilityGrant {
                        id: r.get(0)?,
                        thread_id: r.get(1)?,
                        domain_id: r.get(2)?,
                        project_id: r.get(3)?,
                        operation: r.get(4)?,
                        target: r.get(5)?,
                        max_uses: r.get(6)?,
                        uses: r.get(7)?,
                        expires_at: r.get(8)?,
                        revoked_at: r.get(9)?,
                        created_at: r.get(10)?,
                    })
                },
            )
            .optional()?;
        if let Some(mut grant) = found {
            tx.execute(
                "UPDATE capability_grants SET uses = uses + 1 WHERE id = ?1",
                params![grant.id],
            )?;
            grant.uses += 1;
            tx.commit()?;
            return Ok(Some(grant));
        }
        tx.commit()?;
        Ok(None)
    }

    pub fn last_seq(&self) -> Result<u64> {
        Ok(self
            .conn
            .query_row("SELECT COALESCE(MAX(seq), 0) FROM events", [], |r| r.get(0))?)
    }

    /// Events after `seq`, oldest first, optionally only one thread's.
    pub fn events_after(
        &self,
        seq: u64,
        thread_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Stored>> {
        let mut stmt = self.conn.prepare(
            "SELECT seq, at, data FROM events WHERE seq > ?1 AND (?2 IS NULL OR thread_id = ?2) ORDER BY seq LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![seq, thread_id, limit as i64], |r| {
            Ok((
                r.get::<_, u64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        rows.map(|r| {
            let (seq, at, data) = r?;
            Ok(Stored {
                seq,
                at,
                event: serde_json::from_str(&data)?,
            })
        })
        .collect()
    }

    pub fn shell(&self) -> Result<Shell> {
        let projects = self
            .conn
            .prepare("SELECT id, path, name FROM projects ORDER BY rowid")?
            .query_map([], |r| {
                Ok(Project {
                    id: r.get(0)?,
                    path: r.get(1)?,
                    name: r.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        let accounts = self
            .conn
            .prepare(
                "SELECT id, provider, label, config_dir, signed_in, email, domain_id FROM accounts ORDER BY rowid",
            )?
            .query_map([], |r| {
                Ok(Account {
                    id: r.get(0)?,
                    provider: r.get(1)?,
                    label: r.get(2)?,
                    config_dir: r.get(3)?,
                    signed_in: r.get(4)?,
                    email: r.get(5)?,
                    domain_id: r.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        let domains = self
            .conn
            .prepare("SELECT id, name, roots, authorities FROM domains ORDER BY rowid")?
            .query_map([], |r| {
                Ok(Domain {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    roots: json_col(r, 2)?.unwrap_or_default(),
                    authorities: json_col(r, 3)?.unwrap_or_default(),
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        let threads = self.threads("1 = 1 ORDER BY pinned DESC, updated_at DESC, id", [])?;
        let reviews = self
            .conn
            .prepare(
                "SELECT caller_thread_id, target_thread_id, delivery_id, review_binding
             FROM mcp_send_receipts WHERE review_binding <> '' ORDER BY rowid",
            )?
            .query_map([], |r| {
                Ok(nc_protocol::PendingReview {
                    caller: r.get(0)?,
                    reviewer: r.get(1)?,
                    message: r.get(2)?,
                    binding: r.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Shell {
            reviews,
            seq: self.last_seq()?,
            projects,
            accounts,
            domains,
            threads,
        })
    }

    /// The receipt's delivery id stays stable even as the turn changes.
    pub fn review_recipient(&self, target: &str, turn: &str) -> Result<Option<(String, String)>> {
        Ok(self.conn.query_row("SELECT caller_thread_id,delivery_id FROM mcp_send_receipts WHERE target_thread_id=?1 AND review_binding=?2 AND review_binding<>''",
        params![target,turn],|r| Ok((r.get(0)?,r.get(1)?))).optional()?)
    }

    /// Look up an active pending review binding on `target` by its receipt `delivery_id`
    /// (or current `review_binding`, so callers holding either the queued id or active turn id
    /// can cancel the return notice cleanly).
    pub fn pending_review_for(
        &self,
        target: &str,
        receipt_or_binding: &str,
    ) -> Result<Option<nc_protocol::PendingReview>> {
        Ok(self
            .conn
            .query_row(
                "SELECT caller_thread_id, target_thread_id, delivery_id, review_binding
                 FROM mcp_send_receipts
                 WHERE target_thread_id = ?1 AND review_binding <> ''
                   AND (delivery_id = ?2 OR review_binding = ?2)",
                params![target, receipt_or_binding],
                |r| {
                    Ok(nc_protocol::PendingReview {
                        caller: r.get(0)?,
                        reviewer: r.get(1)?,
                        message: r.get(2)?,
                        binding: r.get(3)?,
                    })
                },
            )
            .optional()?)
    }

    /// Aggregate recorded turn counts and reported USD costs across SQLite history, optionally
    /// bounded to a rolling start timestamp, a project, or a domain-scoped set of thread ids.
    pub fn usage_summary(
        &self,
        since_ms: Option<i64>,
        allowed_threads: Option<&std::collections::HashSet<String>>,
        project_id: Option<&str>,
    ) -> Result<nc_protocol::wire::ops::UsageSummary> {
        use nc_protocol::wire::ops::{ModelUsage, ProjectUsage, ProviderUsage, UsageSummary};
        use std::collections::BTreeMap;

        let mut stmt = self.conn.prepare(
            "SELECT turns.thread_id, turns.status, turns.cost_usd,
                    accounts.provider, threads.model,
                    projects.id, projects.name
             FROM turns
             JOIN threads ON threads.id = turns.thread_id
             JOIN accounts ON accounts.id = threads.account_id
             JOIN projects ON projects.id = threads.project_id
             WHERE (?1 IS NULL OR turns.started_at >= ?1)
               AND (?2 IS NULL OR threads.project_id = ?2)",
        )?;
        let rows = stmt.query_map(params![since_ms, project_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                dec_col::<TurnStatus>(r, 1)?,
                r.get::<_, Option<f64>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
            ))
        })?;

        let mut total_turns = 0u64;
        let mut completed_turns = 0u64;
        let mut failed_turns = 0u64;
        let mut interrupted_turns = 0u64;
        let mut running_turns = 0u64;
        let mut total_cost_usd = 0.0f64;
        let mut turns_with_cost = 0u64;

        let mut providers: BTreeMap<String, (u64, f64, u64)> = BTreeMap::new();
        let mut models: BTreeMap<(String, String), (u64, f64, u64)> = BTreeMap::new();
        let mut projects: BTreeMap<String, (String, u64, f64, u64)> = BTreeMap::new();

        for row in rows {
            let (tid, status, cost_usd, provider, model, pid, pname) = row?;
            if let Some(allowed) = allowed_threads
                && !allowed.contains(&tid)
            {
                continue;
            }
            total_turns += 1;
            match status {
                TurnStatus::Completed => completed_turns += 1,
                TurnStatus::Failed => failed_turns += 1,
                TurnStatus::Interrupted => interrupted_turns += 1,
                TurnStatus::Running => running_turns += 1,
            }
            let (c, has_cost) = match cost_usd {
                Some(v) if v.is_finite() && v >= 0.0 => (v, 1u64),
                _ => (0.0, 0u64),
            };
            total_cost_usd += c;
            turns_with_cost += has_cost;

            let p = providers.entry(provider.clone()).or_default();
            p.0 += 1;
            p.1 += c;
            p.2 += has_cost;

            let m = models.entry((provider, model)).or_default();
            m.0 += 1;
            m.1 += c;
            m.2 += has_cost;

            let pr = projects.entry(pid).or_insert_with(|| (pname, 0, 0.0, 0));
            pr.1 += 1;
            pr.2 += c;
            pr.3 += has_cost;
        }

        let mut by_provider: Vec<ProviderUsage> = providers
            .into_iter()
            .map(
                |(provider, (turns, cost_usd, turns_with_cost))| ProviderUsage {
                    provider,
                    turns,
                    cost_usd,
                    turns_with_cost,
                },
            )
            .collect();
        by_provider.sort_by(|a, b| {
            b.cost_usd
                .total_cmp(&a.cost_usd)
                .then_with(|| b.turns.cmp(&a.turns))
                .then_with(|| a.provider.cmp(&b.provider))
        });

        let mut by_model: Vec<ModelUsage> = models
            .into_iter()
            .map(
                |((provider, model), (turns, cost_usd, turns_with_cost))| ModelUsage {
                    provider,
                    model,
                    turns,
                    cost_usd,
                    turns_with_cost,
                },
            )
            .collect();
        by_model.sort_by(|a, b| {
            b.cost_usd
                .total_cmp(&a.cost_usd)
                .then_with(|| b.turns.cmp(&a.turns))
                .then_with(|| a.provider.cmp(&b.provider))
                .then_with(|| a.model.cmp(&b.model))
        });

        let mut by_project: Vec<ProjectUsage> = projects
            .into_iter()
            .map(
                |(project_id, (project_name, turns, cost_usd, turns_with_cost))| ProjectUsage {
                    project_id,
                    project_name,
                    turns,
                    cost_usd,
                    turns_with_cost,
                },
            )
            .collect();
        by_project.sort_by(|a, b| {
            b.cost_usd
                .total_cmp(&a.cost_usd)
                .then_with(|| b.turns.cmp(&a.turns))
                .then_with(|| a.project_name.cmp(&b.project_name))
        });

        Ok(UsageSummary {
            since_ms,
            total_turns,
            completed_turns,
            failed_turns,
            interrupted_turns,
            running_turns,
            total_cost_usd,
            turns_with_cost,
            by_provider,
            by_model,
            by_project,
        })
    }

    /// Read only the information needed to enqueue a linked child's result.
    /// Called under the engine's writer lock immediately before committing TurnEnded.
    pub fn completion_parent(&self, child_id: &str, turn_id: &str) -> Result<Option<String>> {
        Ok(self.conn.query_row(
            "SELECT parent.id FROM threads child JOIN threads parent ON parent.id = child.parent_thread_id
             WHERE child.id = ?1 AND child.active_turn_id = ?2 AND parent.archived = 0
             AND NOT EXISTS (SELECT 1 FROM queued WHERE thread_id = child.id)",
            params![child_id, turn_id], |row| row.get(0),
        ).optional()?)
    }

    pub fn thread(&self, id: &str) -> Result<Option<ThreadDetail>> {
        let Some(thread) = self.threads("id = ?1", [id])?.pop() else {
            return Ok(None);
        };
        let turns = self
            .conn
            .prepare("SELECT id, ordinal, status, continues, cause, error, cost_usd, started_at, ended_at, origin, checkpoint, rolled_back, sender FROM turns WHERE thread_id = ?1 ORDER BY ordinal")?
            .query_map([id], |r| {
                Ok(Turn {
                    id: r.get(0)?,
                    ordinal: r.get(1)?,
                    status: dec_col(r, 2)?,
                    continues: r.get(3)?,
                    origin: r.get(9)?,
                    sender: json_col(r, 12)?,
                    cause: r.get(4)?,
                    error: r.get(5)?,
                    cost_usd: r.get(6)?,
                    started_at: r.get(7)?,
                    ended_at: r.get(8)?,
                    checkpoint: json_col(r, 10)?,
                    rolled_back: r.get::<_, i64>(11)? != 0,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        let items = self
            .conn
            .prepare("SELECT id, turn_id, ordinal, kind, status, text, tool, result, is_error, sender FROM items WHERE thread_id = ?1 ORDER BY ordinal")?
            .query_map([id], |r| {
                Ok(Item {
                    id: r.get(0)?,
                    turn_id: r.get(1)?,
                    ordinal: r.get(2)?,
                    kind: dec_col(r, 3)?,
                    status: dec_col(r, 4)?,
                    text: r.get(5)?,
                    tool: json_col(r, 6)?,
                    result: json_col(r, 7)?,
                    is_error: r.get(8)?,
                    sender: json_col(r, 9)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        let requests = self
            .conn
            .prepare("SELECT id, turn_id, item_id, tool_name, input, description, status FROM requests WHERE thread_id = ?1 ORDER BY rowid")?
            .query_map([id], |r| {
                Ok(Request {
                    id: r.get(0)?,
                    turn_id: r.get(1)?,
                    item_id: r.get(2)?,
                    tool_name: r.get(3)?,
                    input: json_col(r, 4)?.unwrap_or_default(),
                    description: r.get(5)?,
                    status: dec_col(r, 6)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        let queued = self
            .conn
            .prepare(
                "SELECT id, text, sender FROM queued WHERE thread_id = ?1 ORDER BY position, seq",
            )?
            .query_map([id], |r| {
                Ok(nc_protocol::QueuedMessage {
                    id: r.get(0)?,
                    text: r.get(1)?,
                    sender: json_col(r, 2)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Some(ThreadDetail {
            thread,
            turns,
            items,
            requests,
            queued,
        }))
    }

    /// Threads with a turn still marked running: after a restart, the ones to recover.
    pub fn running_threads(&self) -> Result<Vec<Thread>> {
        self.threads("active_turn_id IS NOT NULL ORDER BY updated_at, id", [])
    }

    /// Search threads by case-insensitive substring across titles and item text, newest first.
    pub fn search_threads(&self, query: &str, limit: usize) -> Result<Vec<ThreadSearchHit>> {
        let needle = query.trim().to_lowercase();
        let limit = limit.clamp(1, 100) as i64;
        if needle.is_empty() {
            let mut stmt = self.conn.prepare(
                "SELECT id, project_id, title, updated_at FROM threads ORDER BY updated_at DESC, id LIMIT ?1",
            )?;
            let rows = stmt
                .query_map([limit], |r| {
                    Ok(ThreadSearchHit {
                        thread_id: r.get(0)?,
                        project_id: r.get(1)?,
                        title: r.get(2)?,
                        snippet: None,
                        updated_at: r.get(3)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?;
            return Ok(rows);
        }
        let pattern = format!("%{}%", escape_like(&needle));
        let mut stmt = self.conn.prepare(
            "SELECT t.id, t.project_id, t.title, t.updated_at,
                    (SELECT i.text FROM items i
                     WHERE i.thread_id = t.id AND lower(i.text) LIKE ?1 ESCAPE '\\'
                     ORDER BY i.ordinal DESC LIMIT 1) AS matched_text
             FROM threads t
             WHERE lower(t.title) LIKE ?1 ESCAPE '\\'
                OR EXISTS (SELECT 1 FROM items i WHERE i.thread_id = t.id AND lower(i.text) LIKE ?1 ESCAPE '\\')
             ORDER BY t.updated_at DESC, t.id
             LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![pattern, limit], |r| {
                let matched: Option<String> = r.get(4)?;
                let snippet = matched.map(|text| excerpt(&text, &needle, 180));
                Ok(ThreadSearchHit {
                    thread_id: r.get(0)?,
                    project_id: r.get(1)?,
                    title: r.get(2)?,
                    snippet,
                    updated_at: r.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    fn threads<P: rusqlite::Params>(&self, filter: &str, p: P) -> Result<Vec<Thread>> {
        let sql = format!(
            "SELECT id, project_id, account_id, title, model, provider_session_id, status, active_turn_id, last_seq, created_at, updated_at,
               (SELECT COUNT(*) FROM requests r WHERE r.thread_id = threads.id AND r.status = 'pending'), add_dirs, worktree, pinned, archived, permission_mode, parent_thread_id
             FROM threads WHERE {filter}"
        );
        Ok(self
            .conn
            .prepare(&sql)?
            .query_map(p, |r| {
                Ok(Thread {
                    id: r.get(0)?,
                    project_id: r.get(1)?,
                    account_id: r.get(2)?,
                    title: r.get(3)?,
                    model: r.get(4)?,
                    permission_mode: r.get(16)?,
                    provider_session_id: r.get(5)?,
                    status: dec_col(r, 6)?,
                    active_turn_id: r.get(7)?,
                    last_seq: r.get(8)?,
                    created_at: r.get(9)?,
                    updated_at: r.get(10)?,
                    pending_requests: r.get(11)?,
                    add_dirs: json_col(r, 12)?.unwrap_or_default(),
                    worktree: json_col(r, 13)?,
                    parent_thread_id: r.get(17)?,
                    pinned: r.get::<_, i64>(14)? != 0,
                    archived: r.get::<_, i64>(15)? != 0,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }
}

/// Fold one event into the projections.
fn apply_wakeup_commit(tx: &Transaction, at: i64, wakeup: &WakeupCommit) -> Result<()> {
    for thread_id in &wakeup.reset_hops {
        tx.execute(
            "INSERT INTO thread_wakeup_state (thread_id, hop) VALUES (?1, 0)
             ON CONFLICT(thread_id) DO UPDATE SET hop = 0",
            [thread_id],
        )?;
    }
    for (thread_id, hop) in &wakeup.raise_hops {
        tx.execute(
            "INSERT INTO thread_wakeup_state (thread_id, hop) VALUES (?1, ?2)
             ON CONFLICT(thread_id) DO UPDATE SET hop = MAX(thread_wakeup_state.hop, excluded.hop)",
            params![thread_id, i64::from(*hop)],
        )?;
    }
    if (!wakeup.wakeups.is_empty() || !wakeup.queued_wakeups.is_empty())
        && let Some(cutoff) = wakeup.prune_before_ms
    {
        tx.execute("DELETE FROM wakeup_events WHERE at_ms < ?1", [cutoff])?;
    }
    for (thread_id, hop) in &wakeup.wakeups {
        tx.execute(
            "INSERT INTO thread_wakeup_state (thread_id, hop) VALUES (?1, ?2)
             ON CONFLICT(thread_id) DO UPDATE SET hop = MAX(thread_wakeup_state.hop, excluded.hop)",
            params![thread_id, i64::from(*hop)],
        )?;
        tx.execute(
            "INSERT INTO wakeup_events (thread_id, at_ms) VALUES (?1, ?2)",
            params![thread_id, at],
        )?;
    }
    for (thread_id, message_id, hop) in &wakeup.queued_wakeups {
        tx.execute(
            "INSERT INTO queued_wakeup_hops (message_id, thread_id, hop) VALUES (?1, ?2, ?3)
             ON CONFLICT(message_id) DO UPDATE SET hop = excluded.hop",
            params![message_id, thread_id, i64::from(*hop)],
        )?;
        // Advance thread_wakeup_state monotonically at intake so immediate ping-pong
        // `mode="queue"` loops still hit MAX_WAKEUP_HOPS before promotion, without allowing
        // a lower-depth queued message to downgrade an active higher-depth turn.
        tx.execute(
            "INSERT INTO thread_wakeup_state (thread_id, hop) VALUES (?1, ?2)
             ON CONFLICT(thread_id) DO UPDATE SET hop = MAX(thread_wakeup_state.hop, excluded.hop)",
            params![thread_id, i64::from(*hop)],
        )?;
        tx.execute(
            "INSERT INTO wakeup_events (thread_id, at_ms) VALUES (?1, ?2)",
            params![thread_id, at],
        )?;
    }
    for (thread_id, turn_id) in &wakeup.suppress_turns {
        let active: Option<Option<String>> = tx
            .query_row(
                "SELECT active_turn_id FROM threads WHERE id = ?1",
                [thread_id],
                |r| r.get(0),
            )
            .optional()?;
        if active.flatten().as_deref() != Some(turn_id.as_str()) {
            return invariant(format!(
                "turn {turn_id} is not active on thread {thread_id}"
            ));
        }
        tx.execute(
            "INSERT OR IGNORE INTO suppressed_turn_wakeups (turn_id, thread_id) VALUES (?1, ?2)",
            params![turn_id, thread_id],
        )?;
    }
    for turn_id in &wakeup.clear_suppressed {
        tx.execute(
            "DELETE FROM suppressed_turn_wakeups WHERE turn_id = ?1",
            [turn_id],
        )?;
    }
    Ok(())
}

fn append_event(tx: &Transaction, at: i64, e: &Event) -> Result<u64> {
    tx.execute(
        "INSERT INTO events (at, thread_id, type, data) VALUES (?1, ?2, ?3, ?4)",
        params![at, e.thread_id(), e.kind(), serde_json::to_string(e)?],
    )?;
    let seq = tx.last_insert_rowid() as u64;
    apply(tx, seq, at, e)?;
    Ok(seq)
}

fn apply(tx: &Transaction, seq: u64, at: i64, e: &Event) -> Result<()> {
    if let Some(thread_id) = e.thread_id()
        && !matches!(e, Event::ThreadCreated { .. })
    {
        let n = tx.execute(
            "UPDATE threads SET last_seq = ?2, updated_at = ?3 WHERE id = ?1",
            params![thread_id, seq, at],
        )?;
        if n == 0 {
            return invariant(format!("{}: no thread {thread_id}", e.kind()));
        }
    }
    match e {
        Event::ProjectAdded {
            project_id,
            path,
            name,
        } => {
            tx.execute(
                "INSERT INTO projects (id, path, name, created_at) VALUES (?1, ?2, ?3, ?4)",
                params![project_id, path, name, at],
            )?;
        }
        Event::AccountAdded {
            account_id,
            provider,
            label,
            config_dir,
        } => {
            tx.execute(
                "INSERT INTO accounts (id, provider, label, config_dir, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![account_id, provider, label, config_dir, at],
            )?;
        }
        Event::AccountAssigned {
            account_id,
            domain_id,
        } => {
            tx.execute(
                "UPDATE accounts SET domain_id = ?2 WHERE id = ?1",
                params![account_id, domain_id],
            )?;
        }
        Event::DomainSet {
            domain_id,
            name,
            roots,
            authorities,
        } => {
            tx.execute(
                "INSERT INTO domains (id, name, roots, authorities, created_at) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (id) DO UPDATE SET name = ?2, roots = ?3, authorities = ?4",
                params![
                    domain_id,
                    name,
                    serde_json::to_string(roots)?,
                    serde_json::to_string(authorities)?,
                    at
                ],
            )?;
        }
        Event::AccountChecked {
            account_id,
            signed_in,
            email,
        } => {
            tx.execute(
                "UPDATE accounts SET signed_in = ?2, email = ?3 WHERE id = ?1",
                params![account_id, signed_in, email],
            )?;
        }
        Event::ThreadCreated {
            thread_id,
            project_id,
            account_id,
            title,
            model,
            permission_mode,
            provider_session_id,
            add_dirs,
            worktree,
            parent_thread_id,
        } => {
            let worktree = worktree.as_ref().map(serde_json::to_string).transpose()?;
            let mode = permission_mode.as_deref().unwrap_or("default");
            tx.execute(
                "INSERT INTO threads (id, project_id, account_id, title, model, permission_mode, provider_session_id, status, last_seq, created_at, updated_at, add_dirs, worktree, parent_thread_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'idle', ?8, ?9, ?9, ?10, ?11, ?12)",
                params![thread_id, project_id, account_id, title, model, mode, provider_session_id, seq, at, serde_json::to_string(add_dirs)?, worktree, parent_thread_id],
            )?;
        }
        Event::ThreadModeSet {
            thread_id,
            permission_mode,
        } => {
            tx.execute(
                "UPDATE threads SET permission_mode = ?2 WHERE id = ?1",
                params![thread_id, permission_mode],
            )?;
        }
        Event::TurnStarted {
            thread_id,
            turn_id,
            continues,
            origin,
            sender,
        } => {
            let active: Option<String> = tx.query_row(
                "SELECT active_turn_id FROM threads WHERE id = ?1",
                [thread_id],
                |r| r.get(0),
            )?;
            if let Some(active) = active {
                return invariant(format!(
                    "turn {turn_id}: thread {thread_id} is already running turn {active}"
                ));
            }
            let sender_json = sender.as_ref().map(serde_json::to_string).transpose()?;
            tx.execute(
                "INSERT INTO turns (id, thread_id, ordinal, status, continues, started_at, origin, sender)
                 VALUES (?1, ?2, (SELECT COUNT(*) + 1 FROM turns WHERE thread_id = ?2), 'running', ?3, ?4, ?5, ?6)",
                params![turn_id, thread_id, continues, at, origin, sender_json],
            )?;
            tx.execute(
                "UPDATE threads SET status = 'running', active_turn_id = ?2 WHERE id = ?1",
                params![thread_id, turn_id],
            )?;
        }
        Event::ItemStarted {
            thread_id,
            turn_id,
            item_id,
            kind,
            text,
            tool,
            sender,
        } => {
            running_turn(tx, thread_id, turn_id)?;
            if *kind == ItemKind::ToolCall && tool.is_none() {
                return invariant(format!("item {item_id}: a tool call needs its tool"));
            }
            let sender_json = sender.as_ref().map(serde_json::to_string).transpose()?;
            tx.execute(
                "INSERT INTO items (id, thread_id, turn_id, ordinal, kind, status, text, tool, sender)
                 VALUES (?1, ?2, ?3, (SELECT COUNT(*) + 1 FROM items WHERE thread_id = ?2), ?4, 'streaming', ?5, ?6, ?7)",
                params![item_id, thread_id, turn_id, enc(kind)?, text, tool.as_ref().map(serde_json::to_string).transpose()?, sender_json],
            )?;
        }
        Event::ItemTextAppended {
            thread_id,
            item_id,
            text,
        } => {
            let n = tx.execute(
                "UPDATE items SET text = text || ?3 WHERE id = ?1 AND thread_id = ?2 AND status = 'streaming'",
                params![item_id, thread_id, text],
            )?;
            if n == 0 {
                return invariant(format!(
                    "item {item_id}: not streaming in thread {thread_id}"
                ));
            }
        }
        Event::ItemFinished {
            thread_id,
            item_id,
            text,
            tool_input,
            aborted,
        } => {
            let tool: Option<Option<String>> = tx
                .query_row("SELECT tool FROM items WHERE id = ?1 AND thread_id = ?2 AND status = 'streaming'", params![item_id, thread_id], |r| r.get(0))
                .optional()?;
            let Some(tool) = tool else {
                return invariant(format!(
                    "item {item_id}: not streaming in thread {thread_id}"
                ));
            };
            let tool = match (tool, tool_input) {
                (Some(t), Some(input)) => {
                    let mut t: ToolCall = serde_json::from_str(&t)?;
                    t.input = input.clone();
                    Some(serde_json::to_string(&t)?)
                }
                (t, _) => t,
            };
            let status = if *aborted {
                ItemStatus::Aborted
            } else {
                ItemStatus::Done
            };
            tx.execute(
                "UPDATE items SET status = ?2, text = COALESCE(?3, text), tool = ?4 WHERE id = ?1",
                params![item_id, enc(&status)?, text, tool],
            )?;
        }
        Event::ToolResultRecorded {
            thread_id,
            item_id,
            content,
            is_error,
        } => {
            let n = tx.execute(
                "UPDATE items SET result = ?3, is_error = ?4 WHERE id = ?1 AND thread_id = ?2 AND kind = 'tool_call'",
                params![item_id, thread_id, serde_json::to_string(content)?, is_error],
            )?;
            if n == 0 {
                return invariant(format!(
                    "item {item_id}: no tool call in thread {thread_id}"
                ));
            }
        }
        Event::RequestOpened {
            thread_id,
            turn_id,
            request_id,
            item_id,
            tool_name,
            input,
            description,
        } => {
            running_turn(tx, thread_id, turn_id)?;
            tx.execute(
                "INSERT INTO requests (id, thread_id, turn_id, item_id, tool_name, input, description, status)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending')",
                params![request_id, thread_id, turn_id, item_id, tool_name, serde_json::to_string(input)?, description],
            )?;
            tx.execute(
                "UPDATE threads SET status = 'waiting' WHERE id = ?1",
                [thread_id],
            )?;
        }
        Event::SessionBound {
            thread_id,
            provider_session_id,
        } => {
            let n = tx.execute(
                "UPDATE threads SET provider_session_id = ?2 WHERE id = ?1",
                params![thread_id, provider_session_id],
            )?;
            if n == 0 {
                return invariant(format!("thread {thread_id}: not found for session_bound"));
            }
        }
        Event::MessageQueued {
            review: _,
            thread_id,
            message_id,
            text,
            sender,
        } => {
            let sender_json = sender.as_ref().map(serde_json::to_string).transpose()?;
            tx.execute(
                "INSERT INTO queued (id, thread_id, text, seq, position, sender)
                 VALUES (?1, ?2, ?3, ?4, (SELECT COALESCE(MAX(position), 0) + 1 FROM queued WHERE thread_id = ?2), ?5)",
                params![message_id, thread_id, text, seq, sender_json],
            )?;
        }
        Event::MessageEdited {
            thread_id,
            message_id,
            text,
        } => {
            tx.execute(
                "UPDATE queued SET text = ?3 WHERE id = ?1 AND thread_id = ?2",
                params![message_id, thread_id, text],
            )?;
        }
        Event::MessageReordered {
            thread_id,
            message_id,
            index,
        } => {
            let mut ids: Vec<String> = tx
                .prepare("SELECT id FROM queued WHERE thread_id = ?1 ORDER BY position, seq")?
                .query_map([thread_id], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            if let Some(pos) = ids.iter().position(|id| id == message_id) {
                let item = ids.remove(pos);
                let target = (*index as usize).min(ids.len());
                ids.insert(target, item);
                for (i, id) in ids.iter().enumerate() {
                    tx.execute(
                        "UPDATE queued SET position = ?3 WHERE id = ?1 AND thread_id = ?2",
                        params![id, thread_id, (i + 1) as i64],
                    )?;
                }
            }
        }
        Event::MessageUnqueued {
            started_turn: _,
            thread_id,
            message_id,
        } => {
            tx.execute(
                "DELETE FROM queued WHERE id = ?1 AND thread_id = ?2",
                params![message_id, thread_id],
            )?;
        }
        Event::RequestResolved {
            thread_id,
            request_id,
            resolution,
        } => {
            let status = match resolution {
                Resolution::Allowed => RequestStatus::Allowed,
                Resolution::Denied => RequestStatus::Denied,
                Resolution::Expired => RequestStatus::Expired,
            };
            let n = tx.execute(
                "UPDATE requests SET status = ?3 WHERE id = ?1 AND thread_id = ?2 AND status = 'pending'",
                params![request_id, thread_id, enc(&status)?],
            )?;
            if n == 0 {
                return invariant(format!(
                    "request {request_id}: not pending in thread {thread_id}"
                ));
            }
            refresh_status(tx, thread_id)?;
        }
        Event::TurnEnded {
            thread_id,
            turn_id,
            outcome,
            cause,
            error,
            cost_usd,
        } => {
            running_turn(tx, thread_id, turn_id)?;
            tx.execute(
                "UPDATE turns SET status = ?2, cause = ?3, error = ?4, cost_usd = ?5, ended_at = ?6 WHERE id = ?1",
                params![turn_id, enc(&TurnStatus::from(*outcome))?, cause, error, cost_usd, at],
            )?;
            // Settle what the turn left open.
            tx.execute(
                "UPDATE requests SET status = 'expired' WHERE turn_id = ?1 AND status = 'pending'",
                [turn_id],
            )?;
            tx.execute(
                "UPDATE items SET status = 'aborted' WHERE turn_id = ?1 AND status = 'streaming'",
                [turn_id],
            )?;
            tx.execute(
                "UPDATE threads SET status = 'idle', active_turn_id = NULL WHERE id = ?1",
                [thread_id],
            )?;
        }
        Event::TurnCheckpointed {
            thread_id,
            turn_id,
            checkpoint,
        } => {
            // Captured once, after the turn ended.
            let state: Option<(String, Option<String>)> = tx
                .query_row(
                    "SELECT status, checkpoint FROM turns WHERE id = ?1 AND thread_id = ?2",
                    [turn_id, thread_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            match state {
                None => return invariant(format!("turn {turn_id}: not in thread {thread_id}")),
                Some((status, _)) if status == "running" => {
                    return invariant(format!("turn {turn_id}: checkpointed while running"));
                }
                Some((_, Some(_))) => {
                    return invariant(format!("turn {turn_id}: already checkpointed"));
                }
                Some(_) => {}
            }
            tx.execute(
                "UPDATE turns SET checkpoint = ?2 WHERE id = ?1",
                params![turn_id, serde_json::to_string(checkpoint)?],
            )?;
        }
        Event::ThreadRenamed { thread_id, title } => {
            tx.execute(
                "UPDATE threads SET title = ?2 WHERE id = ?1",
                params![thread_id, title],
            )?;
        }
        Event::ThreadPinned { thread_id, pinned } => {
            tx.execute(
                "UPDATE threads SET pinned = ?2 WHERE id = ?1",
                params![thread_id, i64::from(*pinned)],
            )?;
        }
        Event::ThreadArchived {
            thread_id,
            archived,
        } => {
            tx.execute(
                "UPDATE threads SET archived = ?2 WHERE id = ?1",
                params![thread_id, i64::from(*archived)],
            )?;
        }
        Event::ThreadDeleted { thread_id } => {
            tx.execute("DELETE FROM queued WHERE thread_id = ?1", [thread_id])?;
            tx.execute("DELETE FROM requests WHERE thread_id = ?1", [thread_id])?;
            tx.execute("DELETE FROM items WHERE thread_id = ?1", [thread_id])?;
            tx.execute("DELETE FROM turns WHERE thread_id = ?1", [thread_id])?;
            tx.execute("DELETE FROM threads WHERE id = ?1", [thread_id])?;
        }
        Event::ReviewCancelled { .. } => {}
        Event::TurnRolledBack {
            thread_id,
            target_turn_id,
            to_before,
            ..
        } => {
            let ordinal: Option<u32> = tx
                .query_row(
                    "SELECT ordinal FROM turns WHERE id = ?1 AND thread_id = ?2",
                    [target_turn_id, thread_id],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(ordinal) = ordinal else {
                return invariant(format!("turn {target_turn_id}: not in thread {thread_id}"));
            };
            let sql = if *to_before {
                "UPDATE turns SET rolled_back = 1 WHERE thread_id = ?1 AND ordinal >= ?2"
            } else {
                "UPDATE turns SET rolled_back = 1 WHERE thread_id = ?1 AND ordinal > ?2"
            };
            tx.execute(sql, params![thread_id, ordinal])?;
        }
    }
    Ok(())
}

/// Fails unless `turn_id` is the thread's running turn.
fn running_turn(tx: &Transaction, thread_id: &str, turn_id: &str) -> Result<()> {
    let active: Option<String> = tx.query_row(
        "SELECT active_turn_id FROM threads WHERE id = ?1",
        [thread_id],
        |r| r.get(0),
    )?;
    if active.as_deref() != Some(turn_id) {
        return invariant(format!(
            "turn {turn_id} is not running in thread {thread_id} (active: {active:?})"
        ));
    }
    Ok(())
}

fn refresh_status(tx: &Transaction, thread_id: &str) -> Result<()> {
    tx.execute(
        "UPDATE threads SET status = CASE
           WHEN active_turn_id IS NULL THEN 'idle'
           WHEN EXISTS (SELECT 1 FROM requests WHERE thread_id = ?1 AND status = 'pending') THEN 'waiting'
           ELSE 'running' END
         WHERE id = ?1",
        [thread_id],
    )?;
    Ok(())
}

/// A unit enum as its serde name.
fn enc<T: Serialize>(v: &T) -> Result<String> {
    match serde_json::to_value(v)? {
        serde_json::Value::String(s) => Ok(s),
        other => invariant(format!("not a unit enum: {other}")),
    }
}

fn dec_col<T: DeserializeOwned>(r: &rusqlite::Row, i: usize) -> rusqlite::Result<T> {
    let s: String = r.get(i)?;
    serde_json::from_value(serde_json::Value::String(s)).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(i, rusqlite::types::Type::Text, Box::new(e))
    })
}

fn json_col<T: DeserializeOwned>(r: &rusqlite::Row, i: usize) -> rusqlite::Result<Option<T>> {
    let s: Option<String> = r.get(i)?;
    s.map(|s| serde_json::from_str(&s))
        .transpose()
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(i, rusqlite::types::Type::Text, Box::new(e))
        })
}

fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Extract a bounded UTF-8-safe snippet around the first case-insensitive occurrence of `needle`.
fn excerpt(text: &str, needle_lower: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.trim().to_owned();
    }
    let lower_chars: Vec<char> = text.to_lowercase().chars().collect();
    let needle_chars: Vec<char> = needle_lower.chars().collect();
    let match_pos = if !needle_chars.is_empty() && lower_chars.len() >= needle_chars.len() {
        lower_chars
            .windows(needle_chars.len())
            .position(|w| w == needle_chars.as_slice())
            .unwrap_or(0)
    } else {
        0
    };
    let half = max_chars / 2;
    let start = match_pos.saturating_sub(half).min(chars.len());
    let end = (start + max_chars).min(chars.len());
    let slice: String = chars[start..end].iter().collect();
    let mut out = slice.trim().to_owned();
    if start > 0 {
        out.insert(0, '…');
    }
    if end < chars.len() {
        out.push('…');
    }
    out
}

fn move_review(tx: &Transaction<'_>, target: &str, from: &str, to: &str) -> Result<()> {
    tx.execute("UPDATE mcp_send_receipts SET review_binding=?3 WHERE target_thread_id=?1 AND review_binding=?2 AND review_binding<>''",params![target,from,to])?;
    Ok(())
}
