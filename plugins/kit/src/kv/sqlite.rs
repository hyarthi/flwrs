//! The SQLite backend: one file (WAL), a `kv` table of values with their
//! expiry, an `applied` table of idempotency keys with their results, each
//! batch one `BEGIN IMMEDIATE` transaction. Expired rows are swept now and
//! then.

use super::{KvBackend, KvError, Number, Op, Step, StepResult, Sync, When};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub struct SqliteKv {
    path: PathBuf,
    conn: Connection,
    /// Batches since the last sweep of expired rows.
    since_sweep: u32,
}

/// A sweep every this many batches.
const SWEEP_EVERY: u32 = 1000;
/// Rows removed per table and sweep, at most (a long sweep blocks batches).
const SWEEP_ROWS: u32 = 10_000;

fn error(path: &Path, e: rusqlite::Error) -> KvError {
    use rusqlite::ErrorCode as C;
    let retryable = matches!(
        e.sqlite_error_code(),
        Some(
            C::DatabaseBusy | C::DatabaseLocked | C::DiskFull | C::SystemIoFailure | C::CannotOpen
        )
    );
    KvError {
        message: format!("{}: {e}", path.display()),
        retryable,
    }
}

fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

fn ms(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

impl SqliteKv {
    pub fn open(path: &Path, sync: Sync) -> Result<SqliteKv, KvError> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| KvError {
                message: format!("{}: {e}", parent.display()),
                retryable: true,
            })?;
        }
        let conn = Connection::open(path).map_err(|e| error(path, e))?;
        let pragmas = format!(
            "PRAGMA journal_mode = WAL; PRAGMA busy_timeout = 5000; PRAGMA synchronous = {};
             CREATE TABLE IF NOT EXISTS kv (
                 namespace TEXT NOT NULL, key TEXT NOT NULL, value BLOB NOT NULL,
                 expire_time INTEGER, PRIMARY KEY (namespace, key)) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS kv__expire_time_idx ON kv (expire_time)
                 WHERE expire_time IS NOT NULL;
             CREATE TABLE IF NOT EXISTS applied (
                 namespace TEXT NOT NULL, id TEXT NOT NULL, results TEXT NOT NULL,
                 expire_time INTEGER NOT NULL, PRIMARY KEY (namespace, id)) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS applied__expire_time_idx ON applied (expire_time);",
            match sync {
                Sync::Normal => "NORMAL",
                Sync::Full => "FULL",
            }
        );
        conn.execute_batch(&pragmas).map_err(|e| error(path, e))?;
        Ok(SqliteKv {
            path: path.to_path_buf(),
            conn,
            since_sweep: 0,
        })
    }

    fn sweep(&mut self) -> Result<(), rusqlite::Error> {
        let now = now_ms();
        for (table, id) in [("kv", "key"), ("applied", "id")] {
            self.conn.execute(
                &format!(
                    "DELETE FROM {table} WHERE (namespace, {id}) IN (SELECT namespace, {id}
                     FROM {table} WHERE expire_time <= ?1 LIMIT ?2)"
                ),
                params![now, SWEEP_ROWS],
            )?;
        }
        Ok(())
    }
}

/// One batch inside a transaction.
fn run(
    tx: &rusqlite::Transaction,
    namespace: &str,
    steps: &[Step],
    now: i64,
) -> Result<Vec<StepResult>, rusqlite::Error> {
    let mut results = Vec::with_capacity(steps.len());
    let get = |key: &str| -> Result<Option<Vec<u8>>, rusqlite::Error> {
        tx.query_row(
            "SELECT value FROM kv WHERE namespace = ?1 AND key = ?2
             AND (expire_time IS NULL OR expire_time > ?3)",
            params![namespace, key, now],
            |r| r.get(0),
        )
        .optional()
    };
    let put = |key: &str, value: &[u8], expire: Option<i64>| {
        tx.execute(
            "INSERT INTO kv (namespace, key, value, expire_time) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (namespace, key) DO UPDATE SET value = ?3, expire_time = ?4",
            params![namespace, key, value, expire],
        )
    };
    let remove = |key: &str| {
        tx.execute(
            "DELETE FROM kv WHERE namespace = ?1 AND key = ?2",
            params![namespace, key],
        )
    };
    for step in steps {
        let key = step.key.as_str();
        let result = match &step.op {
            Op::Get { required } => match get(key)? {
                Some(v) => StepResult::Value(Some(v)),
                None if *required => StepResult::Stopped(format!("{key}: missing")),
                None => StepResult::Value(None),
            },
            Op::Set { value, ttl, when } => {
                let there = get(key)?.is_some();
                let write = match when {
                    When::Always => true,
                    When::IfAbsent => !there,
                    When::IfPresent => there,
                };
                if write {
                    put(key, value, ttl.map(|t| now + ms(t)))?;
                }
                StepResult::Done(write)
            }
            Op::Delete => {
                let there = get(key)?.is_some();
                remove(key)?;
                StepResult::Done(there)
            }
            Op::Exists => StepResult::Done(get(key)?.is_some()),
            Op::Incr { by, ttl } => {
                let current: Option<(Vec<u8>, Option<i64>)> = tx
                    .query_row(
                        "SELECT value, expire_time FROM kv WHERE namespace = ?1 AND key = ?2
                         AND (expire_time IS NULL OR expire_time > ?3)",
                        params![namespace, key, now],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                let (old, expire) = match &current {
                    None => (
                        Some(match by {
                            Number::Int(_) => Number::Int(0),
                            Number::Float(_) => Number::Float(0.0),
                        }),
                        ttl.map(|t| now + ms(t)),
                    ),
                    Some((v, expire)) => (
                        std::str::from_utf8(v).ok().and_then(|t| by.parse_like(t)),
                        *expire,
                    ),
                };
                let new = match (old, by) {
                    (Some(Number::Int(a)), Number::Int(b)) => a.checked_add(*b).map(Number::Int),
                    (Some(Number::Float(a)), Number::Float(b)) => Some(Number::Float(a + b))
                        .filter(|n| matches!(n, Number::Float(f) if f.is_finite())),
                    _ => None,
                };
                match new {
                    Some(n) => {
                        put(key, n.text().as_bytes(), expire)?;
                        StepResult::Number(n)
                    }
                    None if old.is_none() => StepResult::Stopped(format!(
                        "{key}: not {}",
                        match by {
                            Number::Int(_) => "an integer",
                            Number::Float(_) => "a number",
                        }
                    )),
                    None => StepResult::Stopped(format!("{key}: the number would overflow")),
                }
            }
        };
        let stop = matches!(result, StepResult::Stopped(_));
        results.push(result);
        if stop {
            break;
        }
    }
    Ok(results)
}

impl KvBackend for SqliteKv {
    fn describe(&self) -> String {
        format!("sqlite {}", self.path.display())
    }

    fn apply(
        &mut self,
        namespace: &str,
        idempotency_key: Option<&str>,
        window: Duration,
        steps: &[Step],
    ) -> Result<Vec<StepResult>, KvError> {
        let path = self.path.clone();
        let now = now_ms();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| error(&path, e))?;
        let key = idempotency_key.filter(|_| !window.is_zero());
        if let Some(id) = key {
            let done: Option<String> = tx
                .query_row(
                    "SELECT results FROM applied WHERE namespace = ?1 AND id = ?2 AND expire_time > ?3",
                    params![namespace, id, now],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| error(&path, e))?;
            if let Some(done) = done {
                return stored::decode(&done)
                    .ok_or_else(|| KvError::refused(format!("{id}: stored results unreadable")));
            }
        }
        let results = run(&tx, namespace, steps, now).map_err(|e| error(&path, e))?;
        if let Some(id) = key {
            tx.execute(
                "INSERT INTO applied (namespace, id, results, expire_time) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (namespace, id) DO UPDATE SET results = ?3, expire_time = ?4",
                params![namespace, id, stored::encode(&results), now + ms(window)],
            )
            .map_err(|e| error(&path, e))?;
        }
        tx.commit().map_err(|e| error(&path, e))?;
        self.since_sweep += 1;
        if self.since_sweep >= SWEEP_EVERY {
            self.since_sweep = 0;
            if let Err(e) = self.sweep() {
                log::warn!("{}: expired keys not swept: {e}", path.display());
            }
        }
        Ok(results)
    }

    fn health(&mut self) -> Result<(), KvError> {
        let path = self.path.clone();
        self.conn
            .query_row("SELECT 1", [], |_| Ok(()))
            .map_err(|e| error(&path, e))
    }
}

/// Results as stored for an idempotency key (SQLite), and read back.
mod stored {
    use super::super::{Number, StepResult};
    use serde_json::{Value as Json, json};

    pub fn encode(results: &[StepResult]) -> String {
        use base64::Engine as _;
        let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
        let items: Vec<Json> = results
            .iter()
            .map(|r| match r {
                StepResult::Value(Some(v)) => json!(["v", b64(v)]),
                StepResult::Value(None) => json!(["n"]),
                StepResult::Done(b) => json!(["b", b]),
                StepResult::Number(Number::Int(n)) => json!(["i", n]),
                StepResult::Number(Number::Float(f)) => json!(["f", f]),
                StepResult::Stopped(why) => json!(["s", why]),
            })
            .collect();
        Json::Array(items).to_string()
    }

    pub fn decode(text: &str) -> Option<Vec<StepResult>> {
        use base64::Engine as _;
        let items: Vec<Vec<Json>> = serde_json::from_str(text).ok()?;
        items
            .into_iter()
            .map(|item| {
                Some(match (item.first()?.as_str()?, item.get(1)) {
                    ("v", Some(Json::String(s))) => StepResult::Value(Some(
                        base64::engine::general_purpose::STANDARD.decode(s).ok()?,
                    )),
                    ("n", _) => StepResult::Value(None),
                    ("b", Some(b)) => StepResult::Done(b.as_bool()?),
                    ("i", Some(n)) => StepResult::Number(Number::Int(n.as_i64()?)),
                    ("f", Some(n)) => StepResult::Number(Number::Float(n.as_f64()?)),
                    ("s", Some(Json::String(s))) => StepResult::Stopped(s.clone()),
                    _ => return None,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conformance() {
        let dir = tempfile::tempdir().unwrap();
        let mut kv = SqliteKv::open(&dir.path().join("kv.db"), Sync::Normal).unwrap();
        crate::kv::conformance::run(&mut kv, "test");
        // Reopened: what was written is there.
        drop(kv);
        let mut kv = SqliteKv::open(&dir.path().join("kv.db"), Sync::Full).unwrap();
        let r = kv
            .apply(
                "test",
                None,
                Duration::ZERO,
                &[Step {
                    key: "kept".into(),
                    op: Op::Get { required: false },
                }],
            )
            .unwrap();
        assert_eq!(r, [StepResult::Value(Some(b"yes".to_vec()))]);
    }

    #[test]
    fn expired_rows_are_swept() {
        let dir = tempfile::tempdir().unwrap();
        let mut kv = SqliteKv::open(&dir.path().join("kv.db"), Sync::Normal).unwrap();
        let set = Step {
            key: "a".into(),
            op: Op::Set {
                value: b"1".to_vec(),
                ttl: Some(Duration::from_millis(1)),
                when: When::Always,
            },
        };
        kv.apply("ns", Some("e1"), Duration::from_millis(1), &[set])
            .unwrap();
        std::thread::sleep(Duration::from_millis(5));
        kv.sweep().unwrap();
        let rows: i64 = kv
            .conn
            .query_row(
                "SELECT (SELECT count(*) FROM kv) + (SELECT count(*) FROM applied)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0);
    }
}
