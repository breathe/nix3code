//! Enrollments and devices.

use rusqlite::{OptionalExtension, params};

use crate::{Result, Store};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Enrollment {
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

/// Enrollments wait this long for approval.
pub const ENROLLMENT_TTL_MS: i64 = 10 * 60 * 1000;

const ENROLLMENT_COLS: &str = "id, code, device_key, user, label, created_at, approved_at, token";

fn enrollment(r: &rusqlite::Row) -> rusqlite::Result<Enrollment> {
    Ok(Enrollment {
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
    pub fn create_enrollment(&self, e: &Enrollment) -> Result<()> {
        self.conn.execute(
            "INSERT INTO enrollments (id, code, device_key, user, label, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![e.id, e.code, e.device_key, e.user, e.label, e.created_at],
        )?;
        Ok(())
    }

    pub fn enrollment(&self, id: &str) -> Result<Option<Enrollment>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {ENROLLMENT_COLS} FROM enrollments WHERE id = ?1"),
                [id],
                enrollment,
            )
            .optional()?)
    }

    /// Approve the pending, unexpired enrollment with this code. `None` if there is none.
    pub fn approve_enrollment(&self, code: &str, now: i64) -> Result<Option<Enrollment>> {
        let found = self
            .conn
            .query_row(
                &format!(
                    "SELECT {ENROLLMENT_COLS} FROM enrollments
                     WHERE code = ?1 AND approved_at IS NULL AND created_at > ?2
                     ORDER BY created_at DESC LIMIT 1"
                ),
                params![code.to_uppercase(), now - ENROLLMENT_TTL_MS],
                enrollment,
            )
            .optional()?;
        let Some(mut e) = found else { return Ok(None) };
        self.conn.execute(
            "UPDATE enrollments SET approved_at = ?2 WHERE id = ?1",
            params![e.id, now],
        )?;
        e.approved_at = Some(now);
        Ok(Some(e))
    }

    /// Enrollments still waiting for approval, oldest first.
    pub fn pending_enrollments(&self, now: i64) -> Result<Vec<Enrollment>> {
        Ok(self
            .conn
            .prepare(&format!(
                "SELECT {ENROLLMENT_COLS} FROM enrollments
                 WHERE approved_at IS NULL AND created_at > ?1 ORDER BY created_at"
            ))?
            .query_map([now - ENROLLMENT_TTL_MS], enrollment)?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Record the token issued for an approved enrollment, and the device it enrolls.
    pub fn complete_enrollment(
        &self,
        id: &str,
        token: &str,
        revocation_id: &[u8],
        now: i64,
    ) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE enrollments SET token = ?2 WHERE id = ?1",
            params![id, token],
        )?;
        tx.execute(
            "INSERT INTO devices (key, user, label, revocation_id, enrolled_at)
             SELECT device_key, user, label, ?2, ?3 FROM enrollments WHERE id = ?1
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
