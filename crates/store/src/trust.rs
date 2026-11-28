//! Enrolments and devices.

use rusqlite::{OptionalExtension, params};

use crate::{Result, Store};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Enrolment {
    pub id: String,
    pub code: String,
    pub device_key: Vec<u8>,
    pub user: String,
    pub label: String,
    pub created_at: i64,
    pub approved_at: Option<i64>,
    pub token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub key: Vec<u8>,
    pub user: String,
    pub label: String,
    pub enrolled_at: i64,
    pub revoked_at: Option<i64>,
}

/// Enrolments wait this long for approval.
pub const ENROLMENT_TTL_MS: i64 = 10 * 60 * 1000;

const ENROLMENT_COLS: &str = "id, code, device_key, user, label, created_at, approved_at, token";

fn enrolment(r: &rusqlite::Row) -> rusqlite::Result<Enrolment> {
    Ok(Enrolment {
        id: r.get(0)?,
        code: r.get(1)?,
        device_key: r.get(2)?,
        user: r.get(3)?,
        label: r.get(4)?,
        created_at: r.get(5)?,
        approved_at: r.get(6)?,
        token: r.get(7)?,
    })
}

impl Store {
    pub fn create_enrolment(&self, e: &Enrolment) -> Result<()> {
        self.conn.execute(
            "INSERT INTO enrolments (id, code, device_key, user, label, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![e.id, e.code, e.device_key, e.user, e.label, e.created_at],
        )?;
        Ok(())
    }

    pub fn enrolment(&self, id: &str) -> Result<Option<Enrolment>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {ENROLMENT_COLS} FROM enrolments WHERE id = ?1"),
                [id],
                enrolment,
            )
            .optional()?)
    }

    /// Approve the pending, unexpired enrolment with this code. `None` if there is none.
    pub fn approve_enrolment(&self, code: &str, now: i64) -> Result<Option<Enrolment>> {
        let found = self
            .conn
            .query_row(
                &format!(
                    "SELECT {ENROLMENT_COLS} FROM enrolments
                     WHERE code = ?1 AND approved_at IS NULL AND created_at > ?2
                     ORDER BY created_at DESC LIMIT 1"
                ),
                params![code.to_uppercase(), now - ENROLMENT_TTL_MS],
                enrolment,
            )
            .optional()?;
        let Some(mut e) = found else { return Ok(None) };
        self.conn.execute(
            "UPDATE enrolments SET approved_at = ?2 WHERE id = ?1",
            params![e.id, now],
        )?;
        e.approved_at = Some(now);
        Ok(Some(e))
    }

    /// Enrolments still waiting for approval, oldest first.
    pub fn pending_enrolments(&self, now: i64) -> Result<Vec<Enrolment>> {
        Ok(self
            .conn
            .prepare(&format!(
                "SELECT {ENROLMENT_COLS} FROM enrolments
                 WHERE approved_at IS NULL AND created_at > ?1 ORDER BY created_at"
            ))?
            .query_map([now - ENROLMENT_TTL_MS], enrolment)?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Record the token issued for an approved enrolment, and the device it enrols.
    pub fn complete_enrolment(
        &self,
        id: &str,
        token: &str,
        revocation_id: &[u8],
        now: i64,
    ) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE enrolments SET token = ?2 WHERE id = ?1",
            params![id, token],
        )?;
        tx.execute(
            "INSERT INTO devices (key, user, label, revocation_id, enrolled_at)
             SELECT device_key, user, label, ?2, ?3 FROM enrolments WHERE id = ?1
             ON CONFLICT (key) DO UPDATE SET revocation_id = excluded.revocation_id,
               enrolled_at = excluded.enrolled_at, revoked_at = NULL, label = excluded.label",
            params![id, revocation_id, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn devices(&self) -> Result<Vec<Device>> {
        Ok(self
            .conn
            .prepare("SELECT key, user, label, enrolled_at, revoked_at FROM devices ORDER BY enrolled_at")?
            .query_map([], |r| {
                Ok(Device { key: r.get(0)?, user: r.get(1)?, label: r.get(2)?, enrolled_at: r.get(3)?, revoked_at: r.get(4)? })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Revoke the device with this key. Returns whether one was revoked.
    pub fn revoke_device(&self, key: &[u8], now: i64) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE devices SET revoked_at = ?2 WHERE key = ?1 AND revoked_at IS NULL",
            params![key, now],
        )?;
        Ok(n > 0)
    }

    /// Whether any of a token's revocation ids belongs to a revoked device.
    pub fn is_revoked(&self, ids: &[Vec<u8>]) -> Result<bool> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT 1 FROM devices WHERE revocation_id = ?1 AND revoked_at IS NOT NULL",
        )?;
        for id in ids {
            if stmt.exists([id])? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
