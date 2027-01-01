//! Tunnel logs in SQLite files: `<root>/<tag>.db` per tunnel (`root` =
//! `<spool_dir>/tunnels/` of the store's `dir`; WAL, `synchronous` FULL,
//! incremental vacuum), with `meta` (one row: the broadcast id, the last
//! seq, the bytes kept, the writer's epoch), `events` and `readers`. Per
//! instance, so cluster mode refuses it; its fences work all the same.

use super::Fence;
use super::{LogFigures, Read, ReaderRow, TunnelLog, TunnelLogBackend, fenced, fitting, tag};
use crate::modules::director::queue::codec::{decode, encode_header};
use crate::modules::director::queue::store::Row;
use crate::modules::hub::wire::DataEvent;
use crate::modules::tunnel::StartFrom;
use async_trait::async_trait;
use flwrs_core::sqlite::rusqlite::{self, OptionalExtension, params};
use flwrs_core::sqlite::{Options, Pool, Synchronous};
use flwrs_core::store::StoreError;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS meta (
    id           INTEGER PRIMARY KEY CHECK (id = 1),
    broadcast_id TEXT    NOT NULL,
    last_seq     INTEGER NOT NULL DEFAULT 0,
    bytes        INTEGER NOT NULL DEFAULT 0,
    writer_epoch INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS events (
    seq         INTEGER PRIMARY KEY,
    append_time INTEGER NOT NULL,
    size        INTEGER NOT NULL,
    header      BLOB    NOT NULL,
    event       BLOB    NOT NULL
);
CREATE TABLE IF NOT EXISTS readers (
    reader      TEXT    PRIMARY KEY,
    position    INTEGER NOT NULL,
    epoch       INTEGER NOT NULL DEFAULT 0,
    update_time INTEGER NOT NULL
);
";

/// A SQLite store's tunnel logs: files under `root`.
pub(crate) struct SqliteLogs {
    name: String,
    root: PathBuf,
    open: Mutex<HashMap<String, Arc<SqliteLog>>>,
}

impl SqliteLogs {
    pub(crate) fn new(name: &str, root: PathBuf) -> Self {
        Self {
            name: name.to_string(),
            root,
            open: Mutex::default(),
        }
    }

    fn file(&self, broadcast_id: &str) -> PathBuf {
        self.root
            .join(format!("{}.db", tag(&self.name, broadcast_id)))
    }
}

async fn pool_of(file: &std::path::Path, create: bool) -> Result<Pool, StoreError> {
    let pool = Pool::open(
        Options::new(file)
            .create_if_missing(create)
            .wal(true)
            .synchronous(Synchronous::Full)
            .auto_vacuum_incremental(true)
            .max_connections(2),
    )
    .await
    .map_err(|e| StoreError::Unavailable(format!("{}: {e}", file.display())))?;
    Ok(pool)
}

#[async_trait]
impl TunnelLogBackend for SqliteLogs {
    fn name(&self) -> &str {
        &self.name
    }

    async fn init(&self) -> Result<(), StoreError> {
        tokio::fs::create_dir_all(&self.root).await.map_err(|e| {
            StoreError::Unavailable(format!("tunnel logs' folder {}: {e}", self.root.display()))
        })
    }

    async fn open(&self, broadcast_id: &str) -> Result<Arc<dyn TunnelLog>, StoreError> {
        let file = self.file(broadcast_id);
        let key = file.display().to_string();
        if let Some(log) = self.open.lock().get(&key) {
            return Ok(log.clone());
        }
        self.init().await?;
        let pool = pool_of(&file, true).await?;
        let id = broadcast_id.to_string();
        pool.call(move |c| {
            c.execute_batch(SCHEMA)?;
            c.execute(
                "INSERT INTO meta (id, broadcast_id) VALUES (1, ?1) ON CONFLICT (id) DO NOTHING",
                [id],
            )?;
            Ok(())
        })
        .await?;
        let log = Arc::new(SqliteLog { pool, file });
        Ok(self.open.lock().entry(key).or_insert(log).clone())
    }

    async fn tunnels(&self) -> Result<Vec<String>, StoreError> {
        let Ok(mut entries) = tokio::fs::read_dir(&self.root).await else {
            return Ok(vec![]);
        };
        let mut ids = vec![];
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("db") {
                continue;
            }
            let Ok(pool) = pool_of(&path, false).await else {
                continue;
            };
            let id: Option<String> = pool
                .call(|c| {
                    c.query_row("SELECT broadcast_id FROM meta", [], |r| r.get(0))
                        .optional()
                })
                .await
                .ok()
                .flatten();
            ids.extend(id);
        }
        ids.sort();
        Ok(ids)
    }

    async fn drop_tunnel(&self, broadcast_id: &str) -> Result<(), StoreError> {
        let file = self.file(broadcast_id);
        let open = self.open.lock().remove(&file.display().to_string());
        if let Some(log) = open {
            log.pool.close();
        }
        flwrs_core::sqlite::delete_files(&file)
            .await
            .map_err(|e| StoreError::Unavailable(format!("{}: {e}", file.display())))
    }
}

/// One tunnel's file.
struct SqliteLog {
    pool: Pool,
    file: PathBuf,
}

/// The writer epoch check: `fence` must be the epoch claimed.
fn check_writer(c: &rusqlite::Connection, fence: Fence) -> Result<(), StoreError> {
    let Some(fence) = fence else {
        return Ok(());
    };
    let now: i64 = c
        .query_row("SELECT writer_epoch FROM meta", [], |r| r.get(0))
        .map_err(StoreError::from)?;
    if fence < 1 || now != fence {
        return Err(fenced("tunnel log", fence, Some(now)));
    }
    Ok(())
}

#[async_trait]
impl TunnelLog for SqliteLog {
    fn describe(&self) -> String {
        self.file.display().to_string()
    }

    async fn claim_writer(&self, fence: Fence) -> Result<(), StoreError> {
        let Some(fence) = fence else {
            return Ok(());
        };
        if fence < 1 {
            return Err(fenced("tunnel log", fence, None));
        }
        let now: i64 = self
            .pool
            .call(move |c| {
                c.execute(
                    "UPDATE meta SET writer_epoch = MAX(writer_epoch, ?1)",
                    [fence],
                )?;
                c.query_row("SELECT writer_epoch FROM meta", [], |r| r.get(0))
            })
            .await?;
        if now == fence {
            Ok(())
        } else {
            Err(fenced("tunnel log", fence, Some(now)))
        }
    }

    async fn append_slots(
        &self,
        _: &[(DataEvent, usize)],
        _: i64,
        _: &[(i32, i64)],
    ) -> Result<i64, StoreError> {
        Err(StoreError::Refused(
            "a SQLite log has one writer: only a cluster's scenes have several, and those need a \
             store every instance shares"
                .into(),
        ))
    }

    async fn append(
        &self,
        events: &[(DataEvent, usize)],
        time: i64,
        fence: Fence,
    ) -> Result<i64, StoreError> {
        let rows: Vec<(i64, Vec<u8>, bytes::Bytes)> = events
            .iter()
            .map(|(e, size)| {
                (
                    i64::try_from(*size).unwrap_or(i64::MAX),
                    encode_header(e),
                    e.body.clone(),
                )
            })
            .collect();
        self.pool
            .call(move |c| -> Result<Result<i64, StoreError>, rusqlite::Error> {
                let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                if let Err(e) = check_writer(&tx, fence) {
                    return Ok(Err(e));
                }
                let mut seq: i64 = tx.query_row("SELECT last_seq FROM meta", [], |r| r.get(0))?;
                let mut bytes = 0i64;
                {
                    let mut insert = tx.prepare_cached(
                        "INSERT INTO events (seq, append_time, size, header, event) VALUES (?1, ?2, ?3, ?4, ?5)",
                    )?;
                    for (size, header, body) in &rows {
                        seq += 1;
                        bytes += size;
                        insert.execute(params![seq, time, size, header, &body[..]])?;
                    }
                }
                tx.execute(
                    "UPDATE meta SET last_seq = ?1, bytes = bytes + ?2",
                    [seq, bytes],
                )?;
                tx.commit()?;
                Ok(Ok(seq))
            })
            .await?
    }

    async fn read(&self, after: i64, limit: usize, max_bytes: u64) -> Result<Read, StoreError> {
        let limit = i64::try_from(limit.max(1)).unwrap_or(i64::MAX);
        let (raw, last_seq): (Vec<(i64, i64, Vec<u8>, Vec<u8>)>, i64) = self
            .pool
            .call(move |c| {
                // Before the rows: one appended in between is then found, or read
                // next time, never taken for a gap.
                let last: i64 = c.query_row("SELECT last_seq FROM meta", [], |r| r.get(0))?;
                let rows = c
                    .prepare_cached(
                        "SELECT seq, size, header, event FROM events WHERE seq > ?1 ORDER BY seq LIMIT ?2",
                    )?
                    .query_map([after, limit], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok((rows, last))
            })
            .await?;
        Ok(read_of(raw, after, last_seq, max_bytes))
    }

    async fn open_reader(
        &self,
        reader: &str,
        start: StartFrom,
        fence: Fence,
    ) -> Result<i64, StoreError> {
        if let Some(f) = fence
            && f < 1
        {
            return Err(fenced(&format!("tunnel reader {reader}"), f, None));
        }
        let reader = reader.to_string();
        let epoch = fence.unwrap_or(0);
        let now = super::now_ms();
        let (position, claimed): (i64, i64) = self
            .pool
            .call(move |c| {
                let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                let start_at: i64 = match start {
                    StartFrom::Latest => {
                        tx.query_row("SELECT last_seq FROM meta", [], |r| r.get(0))?
                    }
                    StartFrom::Earliest => tx.query_row(
                        "SELECT COALESCE((SELECT MIN(seq) - 1 FROM events), (SELECT last_seq FROM meta))",
                        [],
                        |r| r.get(0),
                    )?,
                };
                tx.execute(
                    "INSERT INTO readers (reader, position, epoch, update_time) VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT (reader) DO UPDATE SET epoch = MAX(epoch, excluded.epoch)",
                    params![reader, start_at, epoch, now],
                )?;
                let row = tx.query_row(
                    "SELECT position, epoch FROM readers WHERE reader = ?1",
                    [&reader],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                tx.commit()?;
                Ok(row)
            })
            .await?;
        match fence {
            Some(f) if claimed != f => Err(fenced("tunnel reader", f, Some(claimed))),
            _ => Ok(position),
        }
    }

    async fn confirm(&self, reader: &str, seq: i64, fence: Fence) -> Result<(), StoreError> {
        let r = reader.to_string();
        let now = super::now_ms();
        let epoch: Option<i64> = self
            .pool
            .call(move |c| {
                c.execute(
                    "UPDATE readers SET position = MAX(position, ?2), update_time = ?3
                     WHERE reader = ?1 AND (?4 IS NULL OR epoch = ?4)",
                    params![r, seq, now, fence],
                )?;
                c.query_row("SELECT epoch FROM readers WHERE reader = ?1", [&r], |r| {
                    r.get(0)
                })
                .optional()
            })
            .await?;
        match (fence, epoch) {
            (_, None) => Err(StoreError::NotFound),
            (Some(f), Some(e)) if e != f => Err(fenced("tunnel reader", f, Some(e))),
            _ => Ok(()),
        }
    }

    async fn readers(&self) -> Result<Vec<ReaderRow>, StoreError> {
        Ok(self
            .pool
            .call(|c| {
                c.prepare_cached("SELECT reader, position FROM readers ORDER BY reader")?
                    .query_map([], |r| {
                        Ok(ReaderRow {
                            reader: r.get(0)?,
                            position: r.get(1)?,
                        })
                    })?
                    .collect()
            })
            .await?)
    }

    async fn drop_readers(&self, readers: &[String]) -> Result<(), StoreError> {
        let readers = readers.to_vec();
        Ok(self
            .pool
            .call(move |c| {
                let tx = c.transaction()?;
                for r in &readers {
                    tx.execute("DELETE FROM readers WHERE reader = ?1", [r])?;
                }
                tx.commit()
            })
            .await?)
    }

    async fn trim(&self, before: i64, max_bytes: u64) -> Result<u64, StoreError> {
        let max_bytes = i64::try_from(max_bytes).unwrap_or(i64::MAX);
        let dropped = self
            .pool
            .call(move |c| {
                let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                let mut dropped = tx.execute("DELETE FROM events WHERE append_time < ?1", [before])?;
                let cut: Option<i64> = tx
                    .query_row(
                        "SELECT seq FROM (SELECT seq, SUM(size) OVER (ORDER BY seq DESC) AS kept FROM events)
                         WHERE kept > ?1 ORDER BY seq DESC LIMIT 1",
                        [max_bytes],
                        |r| r.get(0),
                    )
                    .optional()?;
                if let Some(cut) = cut {
                    dropped += tx.execute("DELETE FROM events WHERE seq <= ?1", [cut])?;
                }
                if dropped > 0 {
                    tx.execute(
                        "UPDATE meta SET bytes = (SELECT COALESCE(SUM(size), 0) FROM events)",
                        [],
                    )?;
                }
                tx.commit()?;
                if dropped > 0 {
                    c.execute_batch("PRAGMA incremental_vacuum")?;
                }
                Ok(dropped)
            })
            .await?;
        Ok(dropped as u64)
    }

    async fn figures(&self) -> Result<LogFigures, StoreError> {
        Ok(self
            .pool
            .call(|c| {
                c.query_row("SELECT last_seq, bytes FROM meta", [], |r| {
                    Ok(LogFigures {
                        last_seq: r.get(0)?,
                        bytes: r.get(1)?,
                    })
                })
            })
            .await?)
    }
}

/// Raw rows (seq, size, header, body) after `after` into a [`Read`]: cut to
/// `max_bytes`, the gap before the first one counted (or up to `last_seq`
/// when none is left after it).
pub(crate) fn read_of(
    raw: Vec<(i64, i64, Vec<u8>, Vec<u8>)>,
    after: i64,
    last_seq: i64,
    max_bytes: u64,
) -> Read {
    let skipped = match raw.first() {
        Some((first, ..)) => (first - after - 1).max(0),
        None => (last_seq - after).max(0),
    };
    let newest = raw.last().map(|(seq, ..)| *seq);
    let keep = fitting(
        raw.iter()
            .map(|(_, size, ..)| usize::try_from(*size).unwrap_or(0)),
        max_bytes,
    );
    let rows = raw
        .into_iter()
        .take(keep)
        .map(|(seq, size, header, body)| Row {
            seq,
            size: usize::try_from(size).unwrap_or(0),
            event: decode(&header, body),
        })
        .collect();
    Read {
        rows,
        skipped: u64::try_from(skipped).unwrap_or(0),
        // (Rows may have come since it was read.)
        last_seq: newest.unwrap_or(0).max(last_seq),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn conformance() {
        let dir = tempfile::tempdir().unwrap();
        let logs = SqliteLogs::new("files", dir.path().join("tunnels"));
        logs.init().await.unwrap();
        super::super::conformance::run(&logs, &logs).await;
        super::super::conformance::check_reading_while_appending(&logs, &logs).await;
    }
}
