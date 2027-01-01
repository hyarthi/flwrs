//! Tunnel logs in a MySQL / MariaDB store, in the `[director]
//! tunnel_schema` database: as in Postgres (`postgres.rs`), a registry
//! `tunnels` and two tables per tunnel. DDL commits on its own, so a
//! tunnel's registry row is written before its tables are made and removed
//! after they're dropped: a crash between leaves a row whose tables `open`
//! makes again, never tables no row names.

use super::{LogFigures, Read, ReaderRow, TunnelLog, TunnelLogBackend, fenced, raised, tag};
use crate::modules::director::queue::codec::encode_header;
use crate::modules::hub::wire::DataEvent;
use crate::modules::tunnel::StartFrom;
use async_trait::async_trait;
use flwrs_core::mysql::Pool;
use flwrs_core::mysql::Queryable;
use flwrs_core::mysql::mysql_async::Value;
use flwrs_core::store::{MysqlStore, StoreError};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::OnceCell;

const REGISTRY: &str = "
CREATE TABLE IF NOT EXISTS ~.tunnels (
    store        VARCHAR(191) NOT NULL,
    broadcast_id VARCHAR(191) NOT NULL,
    tag          VARCHAR(32)  NOT NULL,
    last_seq     BIGINT       NOT NULL DEFAULT 0,
    bytes        BIGINT       NOT NULL DEFAULT 0,
    writer_epoch BIGINT       NOT NULL DEFAULT 0,
    create_time  DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    PRIMARY KEY (store, broadcast_id)
) ENGINE = InnoDB
";

const SLOTS: &str = "
CREATE TABLE IF NOT EXISTS ~.tunnel_slots (
    store        VARCHAR(191) NOT NULL,
    broadcast_id VARCHAR(191) NOT NULL,
    slot         INT          NOT NULL,
    epoch        BIGINT       NOT NULL,
    PRIMARY KEY (store, broadcast_id, slot)
) ENGINE = InnoDB
";

/// One multi-row insert stays under this many bytes of events.
const INSERT_BYTES: usize = 4 * 1024 * 1024;

/// A MySQL / MariaDB store's tunnel logs.
pub(crate) struct MysqlLogs {
    name: String,
    store: MysqlStore,
    database: String,
    pool: OnceCell<Pool>,
}

impl MysqlLogs {
    pub(crate) fn new(name: &str, store: MysqlStore, database: &str) -> Self {
        Self {
            name: name.to_string(),
            store,
            database: database.to_string(),
            pool: OnceCell::new(),
        }
    }

    async fn pool(&self) -> Result<&Pool, StoreError> {
        self.pool
            .get_or_try_init(|| async {
                let pool = flwrs_core::mysql::open(&self.store, &self.database).await?;
                let mut c = pool.get().await?;
                c.query_drop(REGISTRY).await?;
                c.query_drop(SLOTS).await?;
                Ok::<_, StoreError>(pool)
            })
            .await
    }
}

#[async_trait]
impl TunnelLogBackend for MysqlLogs {
    fn name(&self) -> &str {
        &self.name
    }

    async fn init(&self) -> Result<(), StoreError> {
        self.pool().await.map(|_| ())
    }

    async fn open(&self, broadcast_id: &str) -> Result<Arc<dyn TunnelLog>, StoreError> {
        let pool = self.pool().await?.clone();
        let tag = tag(&self.name, broadcast_id);
        let events = format!("~.tunnel_{tag}");
        let readers = format!("~.tunnel_{tag}_readers");
        {
            let mut c = pool.get().await?;
            c.exec_drop(
                "INSERT IGNORE INTO ~.tunnels (store, broadcast_id, tag) VALUES (?, ?, ?)",
                (&self.name, broadcast_id, &tag),
            )
            .await?;
            c.query_drop(format!(
                "CREATE TABLE IF NOT EXISTS {events} (
                    seq         BIGINT   NOT NULL PRIMARY KEY,
                    append_time BIGINT   NOT NULL,
                    size        BIGINT   NOT NULL,
                    header      LONGBLOB NOT NULL,
                    event       LONGBLOB NOT NULL
                ) ENGINE = InnoDB COMMENT = '{}'",
                format!("tunnel {broadcast_id} (store {})", self.name)
                    .replace('\'', "''")
                    .chars()
                    .take(1000)
                    .collect::<String>()
            ))
            .await?;
            c.query_drop(format!(
                "CREATE TABLE IF NOT EXISTS {readers} (
                    reader      VARCHAR(255) NOT NULL PRIMARY KEY,
                    position    BIGINT       NOT NULL,
                    epoch       BIGINT       NOT NULL DEFAULT 0,
                    update_time DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6)
                ) ENGINE = InnoDB"
            ))
            .await?;
        }
        Ok(Arc::new(MysqlLog {
            pool,
            store: self.name.clone(),
            broadcast_id: broadcast_id.to_string(),
            events,
            readers,
            database: self.database.clone(),
        }))
    }

    async fn tunnels(&self) -> Result<Vec<String>, StoreError> {
        let mut c = self.pool().await?.get().await?;
        Ok(c.exec(
            "SELECT broadcast_id FROM ~.tunnels WHERE store = ? ORDER BY broadcast_id",
            (&self.name,),
        )
        .await?)
    }

    async fn drop_tunnel(&self, broadcast_id: &str) -> Result<(), StoreError> {
        let tag = tag(&self.name, broadcast_id);
        let mut c = self.pool().await?.get().await?;
        c.query_drop(format!(
            "DROP TABLE IF EXISTS ~.tunnel_{tag}, ~.tunnel_{tag}_readers"
        ))
        .await?;
        for table in ["tunnel_slots", "tunnels"] {
            c.exec_drop(
                format!("DELETE FROM ~.{table} WHERE store = ? AND broadcast_id = ?"),
                (&self.name, broadcast_id),
            )
            .await?;
        }
        Ok(())
    }
}

/// One tunnel's tables.
struct MysqlLog {
    pool: Pool,
    store: String,
    broadcast_id: String,
    events: String,
    readers: String,
    database: String,
}

impl MysqlLog {
    async fn last_seq(&self, c: &mut impl Queryable) -> Result<i64, StoreError> {
        c.exec_first(
            "SELECT last_seq FROM ~.tunnels WHERE store = ? AND broadcast_id = ?",
            (&self.store, &self.broadcast_id),
        )
        .await?
        .ok_or(StoreError::NotFound)
    }

    /// Appends `events` after seq `last`, in `tx` (which holds the registry
    /// row's lock); the new last seq.
    async fn insert(
        &self,
        tx: &mut impl Queryable,
        events: &[(DataEvent, usize)],
        time: i64,
        last: i64,
    ) -> Result<i64, StoreError> {
        let mut seq = last;
        let mut total = 0i64;
        let mut rows = events.iter().peekable();
        while rows.peek().is_some() {
            let (mut values, mut params, mut bytes) = (vec![], Vec::<Value>::new(), 0usize);
            while let Some((event, size)) = rows.peek() {
                let header = encode_header(event);
                let len = header.len() + event.body.len();
                if !values.is_empty() && bytes + len > INSERT_BYTES {
                    break;
                }
                bytes += len;
                seq += 1;
                let size = i64::try_from(*size).unwrap_or(i64::MAX);
                total += size;
                values.push("(?, ?, ?, ?, ?)");
                params.extend([
                    Value::from(seq),
                    Value::from(time),
                    Value::from(size),
                    Value::from(header),
                    Value::from(&event.body[..]),
                ]);
                rows.next();
            }
            tx.exec_drop(
                format!(
                    "INSERT INTO {} (seq, append_time, size, header, event) VALUES {}",
                    self.events,
                    values.join(", ")
                ),
                params,
            )
            .await?;
        }
        tx.exec_drop(
            "UPDATE ~.tunnels SET last_seq = ?, bytes = bytes + ? WHERE store = ? AND broadcast_id = ?",
            (seq, total, &self.store, &self.broadcast_id),
        )
        .await?;
        Ok(seq)
    }
}

#[async_trait]
impl TunnelLog for MysqlLog {
    fn describe(&self) -> String {
        self.events.replace("~", &self.database)
    }

    async fn claim_writer(&self, fence: Option<i64>) -> Result<(), StoreError> {
        let Some(fence) = fence else {
            return Ok(());
        };
        if fence < 1 {
            return Err(fenced("tunnel log", fence, None));
        }
        let mut c = self.pool.get().await?;
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        tx.exec_drop(
            "UPDATE ~.tunnels SET writer_epoch = GREATEST(writer_epoch, ?) WHERE store = ? AND broadcast_id = ?",
            (fence, &self.store, &self.broadcast_id),
        )
        .await?;
        let now: i64 = tx
            .exec_first(
                "SELECT writer_epoch FROM ~.tunnels WHERE store = ? AND broadcast_id = ?",
                (&self.store, &self.broadcast_id),
            )
            .await?
            .ok_or(StoreError::NotFound)?;
        tx.commit().await?;
        if now == fence {
            Ok(())
        } else {
            Err(fenced("tunnel log", fence, Some(now)))
        }
    }

    async fn append(
        &self,
        events: &[(DataEvent, usize)],
        time: i64,
        fence: Option<i64>,
    ) -> Result<i64, StoreError> {
        let mut c = self.pool.get().await?;
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        let (last, epoch): (i64, i64) = tx
            .exec_first(
                "SELECT last_seq, writer_epoch FROM ~.tunnels WHERE store = ? AND broadcast_id = ? FOR UPDATE",
                (&self.store, &self.broadcast_id),
            )
            .await?
            .ok_or(StoreError::NotFound)?;
        if let Some(f) = fence
            && (f < 1 || f != epoch)
        {
            return Err(fenced("tunnel log", f, Some(epoch)));
        }
        let seq = self.insert(&mut tx, events, time, last).await?;
        tx.commit().await?;
        Ok(seq)
    }

    async fn append_slots(
        &self,
        events: &[(DataEvent, usize)],
        time: i64,
        slots: &[(i32, i64)],
    ) -> Result<i64, StoreError> {
        // The registry row's lock is every writer's: one at a time.
        let mut c = self.pool.get().await?;
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        let (last, epoch): (i64, i64) = tx
            .exec_first(
                "SELECT last_seq, writer_epoch FROM ~.tunnels WHERE store = ? AND broadcast_id = ? FOR UPDATE",
                (&self.store, &self.broadcast_id),
            )
            .await?
            .ok_or(StoreError::NotFound)?;
        let mut now: HashMap<i32, i64> = HashMap::from([(0, epoch)]);
        let others: Vec<i32> = slots.iter().map(|(s, _)| *s).filter(|s| *s != 0).collect();
        if !others.is_empty() {
            let mut params = vec![Value::from(&self.store), Value::from(&self.broadcast_id)];
            params.extend(others.iter().map(|s| Value::from(*s)));
            let rows: Vec<(i32, i64)> = tx
                .exec(
                    format!(
                        "SELECT slot, epoch FROM ~.tunnel_slots \
                         WHERE store = ? AND broadcast_id = ? AND slot IN ({})",
                        vec!["?"; others.len()].join(", ")
                    ),
                    params,
                )
                .await?;
            now.extend(rows);
        }
        for (slot, epoch) in raised(slots, &now)? {
            if slot == 0 {
                tx.exec_drop(
                    "UPDATE ~.tunnels SET writer_epoch = ? WHERE store = ? AND broadcast_id = ?",
                    (epoch, &self.store, &self.broadcast_id),
                )
                .await?;
            } else {
                tx.exec_drop(
                    "INSERT INTO ~.tunnel_slots (store, broadcast_id, slot, epoch) \
                     VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE epoch = VALUES(epoch)",
                    (&self.store, &self.broadcast_id, slot, epoch),
                )
                .await?;
            }
        }
        let seq = self.insert(&mut tx, events, time, last).await?;
        tx.commit().await?;
        Ok(seq)
    }

    async fn read(&self, after: i64, limit: usize, max_bytes: u64) -> Result<Read, StoreError> {
        let mut c = self.pool.get().await?;
        let limit = u64::try_from(limit.max(1)).unwrap_or(u64::MAX);
        // Before the rows: one appended in between is then found, or read
        // next time, never taken for a gap.
        let last = self.last_seq(&mut c).await?;
        let raw: Vec<(i64, i64, Vec<u8>, Vec<u8>)> = c
            .exec(
                format!(
                    "SELECT seq, size, header, event FROM {} WHERE seq > ? ORDER BY seq LIMIT ?",
                    self.events
                ),
                (after, limit),
            )
            .await?;
        Ok(super::sqlite::read_of(raw, after, last, max_bytes))
    }

    async fn open_reader(
        &self,
        reader: &str,
        start: StartFrom,
        fence: Option<i64>,
    ) -> Result<i64, StoreError> {
        if let Some(f) = fence
            && f < 1
        {
            return Err(fenced("tunnel reader", f, None));
        }
        let mut c = self.pool.get().await?;
        let last = self.last_seq(&mut c).await?;
        let start_at = match start {
            StartFrom::Latest => last,
            StartFrom::Earliest => {
                let first: Option<Option<i64>> = c
                    .query_first(format!("SELECT MIN(seq) FROM {}", self.events))
                    .await?;
                first.flatten().map_or(last, |f| f - 1)
            }
        };
        let epoch = fence.unwrap_or(0);
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        tx.exec_drop(
            format!(
                "INSERT INTO {} (reader, position, epoch) VALUES (?, ?, ?) \
                 ON DUPLICATE KEY UPDATE epoch = GREATEST(epoch, VALUES(epoch))",
                self.readers
            ),
            (reader, start_at, epoch),
        )
        .await?;
        let (position, claimed): (i64, i64) = tx
            .exec_first(
                format!(
                    "SELECT position, epoch FROM {} WHERE reader = ?",
                    self.readers
                ),
                (reader,),
            )
            .await?
            .ok_or(StoreError::NotFound)?;
        tx.commit().await?;
        match fence {
            Some(f) if claimed != f => Err(fenced("tunnel reader", f, Some(claimed))),
            _ => Ok(position),
        }
    }

    async fn confirm(&self, reader: &str, seq: i64, fence: Option<i64>) -> Result<(), StoreError> {
        let mut c = self.pool.get().await?;
        // With the session's found-rows off, an unchanged row counts 0:
        // read it back instead of counting.
        c.exec_drop(
            format!(
                "UPDATE {} SET position = GREATEST(position, ?), update_time = CURRENT_TIMESTAMP(6) \
                 WHERE reader = ? AND (? IS NULL OR epoch = ?)",
                self.readers
            ),
            (seq, reader, fence, fence),
        )
        .await?;
        let epoch: Option<i64> = c
            .exec_first(
                format!("SELECT epoch FROM {} WHERE reader = ?", self.readers),
                (reader,),
            )
            .await?;
        match (fence, epoch) {
            (_, None) => Err(StoreError::NotFound),
            (Some(f), Some(e)) if e != f => Err(fenced("tunnel reader", f, Some(e))),
            _ => Ok(()),
        }
    }

    async fn readers(&self) -> Result<Vec<ReaderRow>, StoreError> {
        let mut c = self.pool.get().await?;
        let rows: Vec<(String, i64)> = c
            .query(format!(
                "SELECT reader, position FROM {} ORDER BY reader",
                self.readers
            ))
            .await?;
        Ok(rows
            .into_iter()
            .map(|(reader, position)| ReaderRow { reader, position })
            .collect())
    }

    async fn drop_readers(&self, readers: &[String]) -> Result<(), StoreError> {
        let mut c = self.pool.get().await?;
        for r in readers {
            c.exec_drop(
                format!("DELETE FROM {} WHERE reader = ?", self.readers),
                (r,),
            )
            .await?;
        }
        Ok(())
    }

    async fn trim(&self, before: i64, max_bytes: u64) -> Result<u64, StoreError> {
        let max_bytes = i64::try_from(max_bytes).unwrap_or(i64::MAX);
        let mut c = self.pool.get().await?;
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        let _: Option<i64> = tx
            .exec_first(
                "SELECT last_seq FROM ~.tunnels WHERE store = ? AND broadcast_id = ? FOR UPDATE",
                (&self.store, &self.broadcast_id),
            )
            .await?;
        tx.exec_drop(
            format!("DELETE FROM {} WHERE append_time < ?", self.events),
            (before,),
        )
        .await?;
        let mut dropped = tx.affected_rows();
        let cut: Option<i64> = tx
            .exec_first(
                format!(
                    "SELECT seq FROM (SELECT seq, SUM(size) OVER (ORDER BY seq DESC) AS kept FROM {}) k \
                     WHERE kept > ? ORDER BY seq DESC LIMIT 1",
                    self.events
                ),
                (max_bytes,),
            )
            .await?;
        if let Some(cut) = cut {
            tx.exec_drop(
                format!("DELETE FROM {} WHERE seq <= ?", self.events),
                (cut,),
            )
            .await?;
            dropped += tx.affected_rows();
        }
        if dropped > 0 {
            tx.exec_drop(
                format!(
                    "UPDATE ~.tunnels SET bytes = (SELECT COALESCE(SUM(size), 0) FROM {}) \
                     WHERE store = ? AND broadcast_id = ?",
                    self.events
                ),
                (&self.store, &self.broadcast_id),
            )
            .await?;
        }
        tx.commit().await?;
        Ok(dropped)
    }

    async fn figures(&self) -> Result<LogFigures, StoreError> {
        let mut c = self.pool.get().await?;
        let (last_seq, bytes): (i64, i64) = c
            .exec_first(
                "SELECT last_seq, bytes FROM ~.tunnels WHERE store = ? AND broadcast_id = ?",
                (&self.store, &self.broadcast_id),
            )
            .await?
            .ok_or(StoreError::NotFound)?;
        Ok(LogFigures { last_seq, bytes })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn conformance() {
        let mut ran = false;
        for var in ["FLWRS_TEST_MYSQL", "FLWRS_TEST_MARIADB"] {
            let Some(store) = flwrs_core::mysql::test_store_from(var) else {
                continue;
            };
            ran = true;
            let (database, _cleanup) = flwrs_core::mysql::test_database(&store);
            let a = MysqlLogs::new("my", store.clone(), &database);
            let b = MysqlLogs::new("my", store.clone(), &database);
            a.init().await.unwrap();
            b.init().await.unwrap();
            super::super::conformance::run(&a, &b).await;
            super::super::conformance::check_reading_while_appending(&a, &b).await;
            super::super::conformance::check_writers(&a).await;
            let other = MysqlLogs::new("other", store, &database);
            other.open("x").await.unwrap();
            assert_eq!(other.tunnels().await.unwrap(), ["x"], "{var}");
        }
        if !ran {
            eprintln!("skipped: neither FLWRS_TEST_MYSQL nor FLWRS_TEST_MARIADB is set");
        }
    }
}
