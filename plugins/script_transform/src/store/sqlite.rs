//! The state in a SQLite file in the node's folder (`state.db`).
//!
//! **Space.** The outbox is partitioned into tables of the same file
//! (`outbox_1`, `outbox_2`, …; one file, so a commit stays atomic): old
//! partitions are retired whole (`DROP TABLE`) once they're outside
//! `applied_window`, and also when the file (with its WAL) reaches 90 % of
//! `max_file_bytes`. The file uses incremental auto-vacuum, so the space goes
//! back to the OS. The node's own keys are never dropped: when they alone
//! fill the file, commits that would add data fail.

use super::{Changes, CommitError, StateBackend, StateSettings, Sync, now_ms};
use flwrs_plugin::plugin::trace;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};

/// How often expired keys are swept (in commits).
const SWEEP_EVERY: u64 = 1_000;
/// Outbox partitions per `applied_window` (each holds a share of it).
const PARTITIONS_PER_WINDOW: u64 = 8;
/// A partition is also closed at this share of `max_file_bytes`, so the size
/// limit always has old partitions to drop.
const PARTITIONS_PER_FILE: u64 = 16;
/// Old outbox partitions start going at this share of `max_file_bytes`.
const RECLAIM_AT_PERCENT: u64 = 90;

#[derive(Debug, Clone, Copy)]
struct Partition {
    number: u64,
    rows: u64,
    /// Bytes of its stored outputs.
    bytes: u64,
}

/// A node's state in SQLite.
pub(super) struct SqliteState {
    conn: Connection,
    /// The file (`None` in memory), to measure its size.
    path: Option<PathBuf>,
    settings: StateSettings,
    /// Outbox partitions, oldest first.
    partitions: VecDeque<Partition>,
    /// The file is at its limit and nothing more can be reclaimed.
    pub(super) full: bool,
    /// Live keys and their bytes (expired ones until swept), kept in step
    /// with the file so the limits don't need a full count per commit.
    pub(super) keys: u64,
    bytes: u64,
    commits: u64,
}

fn sql(e: rusqlite::Error) -> String {
    format!("state store: {e}")
}

impl SqliteState {
    fn commit_all(
        &mut self,
        changes: &Changes,
        outbox: Option<(&str, &[u8])>,
        now: i64,
    ) -> Result<(), CommitError> {
        // Recorded before (in any partition): nothing of this one applies.
        if let Some((event_id, _)) = outbox
            && self.applied(event_id)?.is_some()
        {
            return Err(CommitError::AlreadyApplied);
        }
        let (mut keys, mut bytes) = (self.keys, self.bytes);
        let partition_rows = self.partition_rows();
        let partition_bytes = (self.settings.max_file_bytes / PARTITIONS_PER_FILE).max(1);
        let tx = self.conn.transaction().map_err(sql)?;
        for (key, change) in changes {
            let old: Option<i64> = tx
                .query_row(
                    "SELECT length(value) FROM kv WHERE key = ?1",
                    params![key],
                    |r| r.get(0),
                )
                .optional()
                .map_err(sql)?;
            if let Some(old) = old {
                keys -= 1;
                bytes -= old as u64;
            }
            match change {
                Some(stored) => {
                    tx.execute(
                        "INSERT INTO kv (key, value, update_time, expire_time) VALUES (?1, ?2, ?3, ?4)
                         ON CONFLICT (key) DO UPDATE SET value = excluded.value,
                             update_time = excluded.update_time, expire_time = excluded.expire_time",
                        params![key, stored.bytes, now, stored.expire_time],
                    )
                    .map_err(sql)?;
                    keys += 1;
                    bytes += stored.bytes.len() as u64;
                }
                None => {
                    tx.execute("DELETE FROM kv WHERE key = ?1", params![key])
                        .map_err(sql)?;
                }
            }
        }
        if keys > self.settings.max_keys {
            return Err(CommitError::Failed(format!(
                "the state would hold {keys} keys; the limit is {} (state.max_keys)",
                self.settings.max_keys
            )));
        }
        if bytes > self.settings.max_bytes {
            return Err(CommitError::Failed(format!(
                "the state would hold {bytes} bytes; the limit is {} (state.max_bytes)",
                self.settings.max_bytes
            )));
        }
        if self.full && bytes > self.bytes {
            return Err(CommitError::Failed(format!(
                "the state file is at its limit of {} bytes (state.max_file_bytes); delete keys to make room",
                self.settings.max_file_bytes
            )));
        }
        let mut partitions = self.partitions.clone();
        if let Some((event_id, blob)) = outbox {
            let current = *partitions.back().expect("there's always one");
            if current.rows >= partition_rows || current.bytes >= partition_bytes {
                tx.execute_batch(&create_partition(current.number + 1))
                    .map_err(sql)?;
                partitions.push_back(Partition {
                    number: current.number + 1,
                    rows: 0,
                    bytes: 0,
                });
            }
            let current = partitions.back_mut().expect("there's always one");
            tx.execute(
                &format!(
                    "INSERT INTO outbox_{} (event_id, outputs, create_time) VALUES (?1, ?2, ?3)",
                    current.number
                ),
                params![event_id, blob, now],
            )
            .map_err(sql)?;
            current.rows += 1;
            current.bytes += blob.len() as u64;
            // Partitions wholly outside the window go.
            while partitions.len() > 1 {
                let total: u64 = partitions.iter().map(|p| p.rows).sum();
                let oldest = partitions.front().expect("more than one");
                if total - oldest.rows < self.settings.applied_window {
                    break;
                }
                let number = oldest.number;
                partitions.pop_front();
                tx.execute_batch(&format!("DROP TABLE outbox_{number}"))
                    .map_err(sql)?;
            }
        }
        tx.commit().map_err(sql)?;
        (self.keys, self.bytes) = (keys, bytes);
        self.partitions = partitions;
        self.commits += 1;
        if self.commits.is_multiple_of(SWEEP_EVERY) {
            self.sweep()?;
        }
        self.reclaim()?;
        Ok(())
    }

    /// Opens (or creates) the file at `path`.
    pub(super) fn open(path: &Path, settings: &StateSettings) -> Result<Self, String> {
        let conn = Connection::open(path).map_err(sql)?;
        Self::with_connection(conn, Some(path.to_path_buf()), settings.clone())
    }

    /// In memory.
    pub(super) fn memory(settings: &StateSettings) -> Result<Self, String> {
        Self::with_connection(
            Connection::open_in_memory().map_err(sql)?,
            None,
            settings.clone(),
        )
    }

    fn with_connection(
        conn: Connection,
        path: Option<PathBuf>,
        settings: StateSettings,
    ) -> Result<Self, String> {
        let sync = match settings.sync {
            Sync::Normal => "NORMAL",
            Sync::Full => "FULL",
        };
        // auto_vacuum only takes effect before the first table is created.
        conn.execute_batch(&format!(
            "PRAGMA auto_vacuum = INCREMENTAL;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = {sync};
             CREATE TABLE IF NOT EXISTS kv (
                 key TEXT PRIMARY KEY,
                 value BLOB NOT NULL,
                 update_time INTEGER NOT NULL,
                 expire_time INTEGER
             );"
        ))
        .map_err(sql)?;
        let mut numbers: Vec<u64> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE 'outbox_%'")
            .and_then(|mut stmt| {
                stmt.query_map([], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .map_err(sql)?
            .iter()
            .filter_map(|name| name.strip_prefix("outbox_")?.parse().ok())
            .collect();
        numbers.sort_unstable();
        let mut partitions = VecDeque::new();
        for number in numbers {
            let (rows, bytes): (i64, Option<i64>) = conn
                .query_row(
                    &format!("SELECT COUNT(*), SUM(length(outputs)) FROM outbox_{number}"),
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(sql)?;
            partitions.push_back(Partition {
                number,
                rows: rows as u64,
                bytes: bytes.unwrap_or(0) as u64,
            });
        }
        if partitions.is_empty() {
            conn.execute_batch(&create_partition(1)).map_err(sql)?;
            partitions.push_back(Partition {
                number: 1,
                rows: 0,
                bytes: 0,
            });
        }
        Ok(Self {
            conn,
            path,
            settings,
            partitions,
            full: false,
            keys: 0,
            bytes: 0,
            commits: 0,
        })
    }

    /// Rows per outbox partition.
    fn partition_rows(&self) -> u64 {
        (self.settings.applied_window / PARTITIONS_PER_WINDOW).max(1)
    }

    /// The file's size on disk, with its WAL.
    pub(super) fn file_bytes(&self) -> u64 {
        match &self.path {
            Some(path) => {
                let size = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
                let mut wal = path.as_os_str().to_owned();
                wal.push("-wal");
                size(path) + size(Path::new(&wal))
            }
            None => self
                .conn
                .query_row(
                    "SELECT page_count * page_size FROM pragma_page_count(), pragma_page_size()",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .map(|n| n as u64)
                .unwrap_or(0),
        }
    }

    /// At 90 % of `max_file_bytes`: drops the oldest outbox partitions (all
    /// but the current one) until it's below, and gives the space back.
    /// Marks the store full if that isn't enough.
    fn reclaim(&mut self) -> Result<(), String> {
        let limit = self.settings.max_file_bytes;
        let threshold = limit / 100 * RECLAIM_AT_PERCENT;
        if self.file_bytes() < threshold {
            self.full = false;
            return Ok(());
        }
        while self.partitions.len() > 1 && self.file_bytes() >= threshold {
            let Partition { number, rows, .. } =
                self.partitions.pop_front().expect("more than one");
            self.conn
                .execute_batch(&format!("DROP TABLE outbox_{number}"))
                .map_err(sql)?;
            self.shrink()?;
            log::info!(
                "state file at {} of {limit} bytes: dropped {rows} old outbox records (the redelivery window shrinks)",
                self.file_bytes()
            );
        }
        if self.file_bytes() >= threshold {
            self.shrink()?;
        }
        self.full = self.file_bytes() >= limit;
        if self.full {
            log::warn!(
                "the state file is at its limit ({limit} bytes, state.max_file_bytes) with the node's own keys: commits that add data fail until keys are deleted"
            );
        }
        Ok(())
    }

    /// Gives free pages back to the OS and folds the WAL in.
    fn shrink(&self) -> Result<(), String> {
        self.conn
            .execute_batch("PRAGMA incremental_vacuum; PRAGMA wal_checkpoint(TRUNCATE);")
            .map_err(sql)
    }

    /// Removes expired keys and recounts.
    fn sweep(&mut self) -> Result<(), String> {
        self.conn
            .execute(
                "DELETE FROM kv WHERE expire_time IS NOT NULL AND expire_time <= ?1",
                params![now_ms()],
            )
            .map_err(sql)?;
        let (keys, bytes): (i64, Option<i64>) = self
            .conn
            .query_row("SELECT COUNT(*), SUM(length(value)) FROM kv", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .map_err(sql)?;
        self.keys = keys as u64;
        self.bytes = bytes.unwrap_or(0) as u64;
        Ok(())
    }
}

impl StateBackend for SqliteState {
    fn init(&mut self) -> Result<(), String> {
        self.sweep()?;
        self.reclaim()
    }

    fn get(&self, key: &str, now: i64) -> Result<Option<Vec<u8>>, String> {
        self.conn
            .query_row(
                "SELECT value FROM kv WHERE key = ?1 AND (expire_time IS NULL OR expire_time > ?2)",
                params![key, now],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .optional()
            .map_err(sql)
    }

    fn scan(
        &self,
        from: &str,
        to: &str,
        limit: usize,
        now: i64,
    ) -> Result<Vec<(String, Vec<u8>)>, String> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT key, value FROM kv WHERE key >= ?1 AND key < ?2
                 AND (expire_time IS NULL OR expire_time > ?3) ORDER BY key LIMIT ?4",
            )
            .map_err(sql)?;
        stmt.query_map(params![from, to, now, limit as i64], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
        })
        .map_err(sql)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(sql)
    }

    fn applied(&self, event_id: &str) -> Result<Option<Vec<u8>>, String> {
        for p in self.partitions.iter().rev().filter(|p| p.rows > 0) {
            let blob: Option<Vec<u8>> = self
                .conn
                .query_row(
                    &format!(
                        "SELECT outputs FROM outbox_{} WHERE event_id = ?1",
                        p.number
                    ),
                    params![event_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(sql)?;
            if blob.is_some() {
                return Ok(blob);
            }
        }
        Ok(None)
    }

    fn commit(
        &mut self,
        changes: &Changes,
        outbox: Option<(&str, &[u8])>,
        now: i64,
    ) -> Result<(), CommitError> {
        let mut span = trace::client("state commit").with("db.system.name", "sqlite");
        let result = self.commit_all(changes, outbox, now);
        match &result {
            Err(CommitError::AlreadyApplied) => span.set("already_applied", true),
            Err(e) => span.fail(format!("{e:?}")),
            Ok(()) => {}
        }
        result
    }

    #[cfg(test)]
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn create_partition(n: u64) -> String {
    format!(
        "CREATE TABLE IF NOT EXISTS outbox_{n} (
             event_id TEXT PRIMARY KEY,
             outputs BLOB NOT NULL,
             create_time INTEGER NOT NULL
         );"
    )
}
