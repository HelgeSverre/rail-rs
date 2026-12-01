//! SQLite persistence. Yes, every RAIL instance has its own database. Redundancy.

use std::sync::{Mutex, MutexGuard, PoisonError};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::otel::hex;

#[derive(Debug, Clone, Default, Serialize)]
pub struct Link {
    pub id: String,
    pub target: String,
    pub created_at: i64,
    pub mirrors: Vec<Mirror>,
    pub status: LinkStatus,
    /// Who provisioned it: an API key name, or `anonymous` when RBAC is off.
    pub requested_by: String,
    /// Change Advisory Board approvals, in order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub approvals: Vec<Approval>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkStatus {
    #[default]
    Active,
    /// Submitted, not yet fanned out: waiting for the Change Advisory Board.
    PendingApproval,
}

impl LinkStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::PendingApproval => "pending_approval",
        }
    }

    fn parse(s: &str) -> Self {
        if s == "pending_approval" {
            Self::PendingApproval
        } else {
            Self::Active
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Approval {
    pub approver: String,
    pub at: i64,
}

/// One entry in the tamper-evident audit log. `hash` covers every other field and the previous
/// entry's hash, so editing or deleting any entry breaks every hash after it.
#[derive(Debug, Clone, Serialize)]
pub struct AuditEvent {
    pub seq: i64,
    pub at: i64,
    /// Correlates the same event across tiers: the W3C trace id of the request that caused it.
    pub event_id: String,
    pub kind: String,
    pub actor: String,
    pub link_id: Option<String>,
    pub detail: Value,
    pub prev_hash: String,
    pub hash: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AuditVerification {
    pub ok: bool,
    pub entries: usize,
    /// The first entry whose hash does not match its contents or its predecessor.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broken_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

const GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// One copy of a link, minted by one upstream.
#[derive(Debug, Clone, Serialize)]
pub struct Mirror {
    pub upstream: String,
    pub short_url: String,
    pub healthy: bool,
    pub latency_ms: Option<u64>,
    pub last_checked: Option<i64>,
    pub last_error: Option<String>,
}

impl Mirror {
    /// A freshly minted mirror is presumed healthy until the health checker says otherwise.
    pub fn new(upstream: impl Into<String>, short_url: impl Into<String>) -> Self {
        Self {
            upstream: upstream.into(),
            short_url: short_url.into(),
            healthy: true,
            latency_ms: None,
            last_checked: None,
            last_error: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CheckOutcome {
    pub healthy: bool,
    pub latency_ms: Option<u64>,
    pub error: Option<String>,
    pub checked_at: i64,
}

pub struct Store {
    conn: Mutex<Connection>,
}

const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS links (
        id         TEXT PRIMARY KEY,
        target     TEXT NOT NULL,
        created_at INTEGER NOT NULL
    );
    CREATE INDEX IF NOT EXISTS links_target ON links(target);
    CREATE TABLE IF NOT EXISTS mirrors (
        link_id      TEXT NOT NULL REFERENCES links(id),
        upstream     TEXT NOT NULL,
        short_url    TEXT NOT NULL,
        healthy      INTEGER NOT NULL DEFAULT 1,
        latency_ms   INTEGER,
        last_checked INTEGER,
        last_error   TEXT,
        PRIMARY KEY (link_id, upstream)
    );
    CREATE TABLE IF NOT EXISTS approvals (
        link_id  TEXT NOT NULL REFERENCES links(id),
        approver TEXT NOT NULL,
        at       INTEGER NOT NULL,
        PRIMARY KEY (link_id, approver)
    );
    CREATE TABLE IF NOT EXISTS audit (
        seq       INTEGER PRIMARY KEY,
        at        INTEGER NOT NULL,
        event_id  TEXT NOT NULL,
        kind      TEXT NOT NULL,
        actor     TEXT NOT NULL,
        link_id   TEXT,
        detail    TEXT NOT NULL,
        prev_hash TEXT NOT NULL,
        hash      TEXT NOT NULL
    );
";

/// Columns added after 0.3.0, for databases created before them.
const MIGRATIONS: [(&str, &str); 2] = [
    (
        "status",
        "ALTER TABLE links ADD COLUMN status TEXT NOT NULL DEFAULT 'active'",
    ),
    (
        "requested_by",
        "ALTER TABLE links ADD COLUMN requested_by TEXT NOT NULL DEFAULT 'anonymous'",
    ),
];

#[allow(clippy::too_many_arguments)]
fn audit_hash(
    prev_hash: &str,
    seq: i64,
    at: i64,
    event_id: &str,
    kind: &str,
    actor: &str,
    link_id: Option<&str>,
    detail: &str,
) -> String {
    let mut h = Sha256::new();
    for field in [
        prev_hash,
        &seq.to_string(),
        &at.to_string(),
        event_id,
        kind,
        actor,
        link_id.unwrap_or(""),
        detail,
    ] {
        h.update(field.as_bytes());
        h.update([0x1f]);
    }
    hex(&h.finalize())
}

impl Store {
    /// Open (or create) the database at `path`. `:memory:` works for tests.
    pub fn open(path: &str) -> Result<Self> {
        let conn = Connection::open(path).with_context(|| format!("opening database {path}"))?;
        conn.execute_batch(SCHEMA).context("creating schema")?;
        let columns = conn
            .prepare("SELECT name FROM pragma_table_info('links')")?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (column, ddl) in MIGRATIONS {
            if !columns.iter().any(|c| c == column) {
                conn.execute_batch(ddl)
                    .with_context(|| format!("migrating links.{column}"))?;
            }
        }
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        // A panic mid-query leaves nothing half-written that SQLite didn't already roll back.
        self.conn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn insert(&self, link: &Link) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO links (id, target, created_at, status, requested_by)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                link.id,
                link.target,
                link.created_at,
                link.status.as_str(),
                if link.requested_by.is_empty() {
                    "anonymous"
                } else {
                    &link.requested_by
                },
            ],
        )?;
        insert_mirrors(&tx, &link.id, &link.mirrors)?;
        tx.commit()?;
        Ok(())
    }

    /// Fan-out finished for a link that was waiting for approval: store its mirrors and put it
    /// into service.
    pub fn activate(&self, id: &str, mirrors: &[Mirror]) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        insert_mirrors(&tx, id, mirrors)?;
        tx.execute("UPDATE links SET status = 'active' WHERE id = ?1", [id])?;
        tx.commit()?;
        Ok(())
    }

    /// Record `approver`'s approval. Returns `false` if they had already approved.
    pub fn approve(&self, id: &str, approver: &str, at: i64) -> Result<bool> {
        let added = self.conn().execute(
            "INSERT OR IGNORE INTO approvals (link_id, approver, at) VALUES (?1, ?2, ?3)",
            params![id, approver, at],
        )?;
        Ok(added == 1)
    }

    /// Remove a link, its mirrors and its approvals. The audit log keeps its entries.
    pub fn delete(&self, id: &str) -> Result<bool> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM mirrors WHERE link_id = ?1", [id])?;
        tx.execute("DELETE FROM approvals WHERE link_id = ?1", [id])?;
        let removed = tx.execute("DELETE FROM links WHERE id = ?1", [id])?;
        tx.commit()?;
        Ok(removed == 1)
    }

    /// Append to the audit log, chaining the new entry's hash to the last one.
    pub fn audit(
        &self,
        event_id: &str,
        kind: &str,
        actor: &str,
        link_id: Option<&str>,
        detail: &Value,
    ) -> Result<AuditEvent> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let (last_seq, prev_hash) = tx
            .query_row(
                "SELECT seq, hash FROM audit ORDER BY seq DESC LIMIT 1",
                [],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?
            .unwrap_or((0, GENESIS.to_owned()));
        let seq = last_seq + 1;
        let at = crate::now();
        let detail_json = detail.to_string();
        let hash = audit_hash(
            &prev_hash,
            seq,
            at,
            event_id,
            kind,
            actor,
            link_id,
            &detail_json,
        );
        tx.execute(
            "INSERT INTO audit (seq, at, event_id, kind, actor, link_id, detail, prev_hash, hash)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                seq,
                at,
                event_id,
                kind,
                actor,
                link_id,
                detail_json,
                prev_hash,
                hash
            ],
        )?;
        tx.commit()?;
        Ok(AuditEvent {
            seq,
            at,
            event_id: event_id.to_owned(),
            kind: kind.to_owned(),
            actor: actor.to_owned(),
            link_id: link_id.map(str::to_owned),
            detail: detail.clone(),
            prev_hash,
            hash,
        })
    }

    /// Audit entries after `after`, oldest first.
    pub fn audit_log(&self, after: i64, limit: u32) -> Result<Vec<AuditEvent>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT seq, at, event_id, kind, actor, link_id, detail, prev_hash, hash
             FROM audit WHERE seq > ?1 ORDER BY seq LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![after, limit], |row| {
                let detail: String = row.get(6)?;
                Ok(AuditEvent {
                    seq: row.get(0)?,
                    at: row.get(1)?,
                    event_id: row.get(2)?,
                    kind: row.get(3)?,
                    actor: row.get(4)?,
                    link_id: row.get(5)?,
                    detail: serde_json::from_str(&detail).unwrap_or(Value::String(detail)),
                    prev_hash: row.get(7)?,
                    hash: row.get(8)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Recompute every hash in the audit log.
    pub fn verify_audit(&self) -> Result<AuditVerification> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT seq, at, event_id, kind, actor, link_id, detail, prev_hash, hash
             FROM audit ORDER BY seq",
        )?;
        let mut rows = stmt.query([])?;
        let mut expected_prev = GENESIS.to_owned();
        let mut expected_seq = 1;
        let mut entries = 0;
        while let Some(row) = rows.next()? {
            entries += 1;
            let seq: i64 = row.get(0)?;
            let prev_hash: String = row.get(7)?;
            let hash: String = row.get(8)?;
            let link_id: Option<String> = row.get(5)?;
            let recomputed = audit_hash(
                &prev_hash,
                seq,
                row.get(1)?,
                &row.get::<_, String>(2)?,
                &row.get::<_, String>(3)?,
                &row.get::<_, String>(4)?,
                link_id.as_deref(),
                &row.get::<_, String>(6)?,
            );
            let reason = if seq != expected_seq {
                Some(format!("entry {expected_seq} is missing"))
            } else if prev_hash != expected_prev {
                Some("does not chain to the entry before it".to_owned())
            } else if recomputed != hash {
                Some("contents do not match its hash".to_owned())
            } else {
                None
            };
            if let Some(reason) = reason {
                return Ok(AuditVerification {
                    ok: false,
                    entries,
                    broken_at: Some(seq),
                    reason: Some(reason),
                });
            }
            expected_prev = hash;
            expected_seq = seq + 1;
        }
        Ok(AuditVerification {
            ok: true,
            entries,
            broken_at: None,
            reason: None,
        })
    }

    /// Whether the database answers at all.
    pub fn ping(&self) -> Result<()> {
        self.conn().query_row("SELECT 1", [], |_| Ok(()))?;
        Ok(())
    }

    pub fn get(&self, id: &str) -> Result<Option<Link>> {
        let conn = self.conn();
        load(&conn, id)
    }

    pub fn find_by_target(&self, target: &str) -> Result<Option<Link>> {
        let conn = self.conn();
        let id: Option<String> = conn
            .query_row(
                "SELECT id FROM links WHERE target = ?1 ORDER BY created_at LIMIT 1",
                [target],
                |row| row.get(0),
            )
            .optional()?;
        id.map_or(Ok(None), |id| load(&conn, &id))
    }

    pub fn all(&self) -> Result<Vec<Link>> {
        let conn = self.conn();
        let ids = conn
            .prepare("SELECT id FROM links ORDER BY created_at DESC")?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ids.iter()
            .filter_map(|id| load(&conn, id).transpose())
            .collect()
    }

    pub fn record_check(
        &self,
        link_id: &str,
        upstream: &str,
        outcome: &CheckOutcome,
    ) -> Result<()> {
        self.conn().execute(
            "UPDATE mirrors SET healthy = ?3, latency_ms = ?4, last_checked = ?5, last_error = ?6
             WHERE link_id = ?1 AND upstream = ?2",
            params![
                link_id,
                upstream,
                outcome.healthy,
                outcome.latency_ms.and_then(|ms| i64::try_from(ms).ok()),
                outcome.checked_at,
                outcome.error,
            ],
        )?;
        Ok(())
    }
}

fn insert_mirrors(tx: &rusqlite::Transaction<'_>, id: &str, mirrors: &[Mirror]) -> Result<()> {
    for m in mirrors {
        tx.execute(
            "INSERT INTO mirrors (link_id, upstream, short_url, healthy) VALUES (?1, ?2, ?3, ?4)",
            params![id, m.upstream, m.short_url, m.healthy],
        )?;
    }
    Ok(())
}

fn load(conn: &Connection, id: &str) -> Result<Option<Link>> {
    let Some((target, created_at, status, requested_by)) = conn
        .query_row(
            "SELECT target, created_at, status, requested_by FROM links WHERE id = ?1",
            [id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    let approvals = conn
        .prepare("SELECT approver, at FROM approvals WHERE link_id = ?1 ORDER BY at, approver")?
        .query_map([id], |row| {
            Ok(Approval {
                approver: row.get(0)?,
                at: row.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mirrors = conn
        .prepare(
            "SELECT upstream, short_url, healthy, latency_ms, last_checked, last_error
             FROM mirrors WHERE link_id = ?1 ORDER BY upstream",
        )?
        .query_map([id], |row| {
            Ok(Mirror {
                upstream: row.get(0)?,
                short_url: row.get(1)?,
                healthy: row.get(2)?,
                latency_ms: row
                    .get::<_, Option<i64>>(3)?
                    .and_then(|ms| u64::try_from(ms).ok()),
                last_checked: row.get(4)?,
                last_error: row.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Some(Link {
        id: id.to_owned(),
        target,
        created_at,
        mirrors,
        status: LinkStatus::parse(&status),
        requested_by,
        approvals,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stores_and_updates_mirrors() -> Result<()> {
        let store = Store::open(":memory:")?;
        let link = Link {
            id: "abc".into(),
            target: "https://example.com/".into(),
            created_at: 1,
            mirrors: vec![
                Mirror::new("is.gd", "https://is.gd/x"),
                Mirror::new("v.gd", "https://v.gd/y"),
            ],
            ..Link::default()
        };
        store.insert(&link)?;
        store.record_check(
            "abc",
            "v.gd",
            &CheckOutcome {
                healthy: false,
                latency_ms: Some(42),
                error: Some("gone".into()),
                checked_at: 2,
            },
        )?;

        let loaded = store
            .find_by_target("https://example.com/")?
            .expect("link exists");
        assert_eq!(loaded.mirrors.len(), 2);
        let vgd = loaded
            .mirrors
            .iter()
            .find(|m| m.upstream == "v.gd")
            .expect("v.gd mirror");
        assert!(!vgd.healthy);
        assert_eq!(vgd.latency_ms, Some(42));
        assert!(store.get("nope")?.is_none());
        Ok(())
    }

    #[test]
    fn the_audit_log_detects_tampering() -> Result<()> {
        let store = Store::open(":memory:")?;
        for kind in ["link.provisioned", "mirror.evicted", "mirror.recovered"] {
            store.audit(
                "trace",
                kind,
                "tester",
                Some("abc"),
                &serde_json::json!({ "n": 1 }),
            )?;
        }
        assert!(store.verify_audit()?.ok);

        store
            .conn()
            .execute("UPDATE audit SET actor = 'mallory' WHERE seq = 2", [])?;
        let report = store.verify_audit()?;
        assert!(!report.ok);
        assert_eq!(report.broken_at, Some(2));

        store
            .conn()
            .execute("UPDATE audit SET actor = 'tester' WHERE seq = 2", [])?;
        store
            .conn()
            .execute("DELETE FROM audit WHERE seq = 2", [])?;
        let report = store.verify_audit()?;
        assert_eq!(report.broken_at, Some(3), "{report:?}");
        Ok(())
    }

    #[test]
    fn migrates_a_0_3_database() -> Result<()> {
        let path = std::env::temp_dir().join(format!("rail-migrate-{}.db", rand::random::<u64>()));
        let path = path.to_str().unwrap();
        Connection::open(path)?.execute_batch(
            "CREATE TABLE links (id TEXT PRIMARY KEY, target TEXT NOT NULL, created_at INTEGER NOT NULL);
             INSERT INTO links VALUES ('old', 'https://example.com/', 1);",
        )?;
        let store = Store::open(path)?;
        let link = store.get("old")?.expect("old link survives");
        assert_eq!(link.status, LinkStatus::Active);
        assert_eq!(link.requested_by, "anonymous");
        drop(store);
        let _ = std::fs::remove_file(path);
        Ok(())
    }
}
