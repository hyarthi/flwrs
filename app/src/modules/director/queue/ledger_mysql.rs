//! The broker queues' ledger (see [`super::ledger`]) in MySQL / MariaDB:
//! the main DB's database, or the cluster DB's in cluster mode.

use super::ledger::{Claim, LedgerQueue, PartRow, QueueLedger, ReaderRow};
use async_trait::async_trait;
use flwrs_core::mysql::Pool;
use flwrs_core::mysql::Queryable;
use flwrs_core::mysql::mysql_async::Value;
use flwrs_core::store::StoreError;

pub(crate) struct MysqlLedger {
    pool: Pool,
}

impl MysqlLedger {
    pub(crate) fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

fn marks(n: usize) -> String {
    vec!["?"; n].join(", ")
}

/// The part's row, made if missing, locked for the transaction.
async fn part_row(
    c: &mut impl Queryable,
    s: &str,
    k: &str,
    part: i64,
) -> Result<PartRow, StoreError> {
    c.exec_drop(
        "INSERT IGNORE INTO ~.queue_ledger_parts (store, queue_key, part) VALUES (?, ?, ?)",
        (s, k, part),
    )
    .await?;
    let (part, epoch, mark, committed): (i64, i64, i64, i64) = c
        .exec_first(
            "SELECT part, epoch, mark, committed FROM ~.queue_ledger_parts \
             WHERE store = ? AND queue_key = ? AND part = ? FOR UPDATE",
            (s, k, part),
        )
        .await?
        .ok_or_else(|| StoreError::other("queue_ledger_parts: the row didn't stay"))?;
    Ok(PartRow {
        part,
        epoch,
        mark,
        committed,
    })
}

#[async_trait]
impl QueueLedger for MysqlLedger {
    async fn register(&self, q: &LedgerQueue) -> Result<(), StoreError> {
        self.pool
            .get()
            .await?
            .exec_drop(
                "INSERT IGNORE INTO ~.queue_ledger_queues \
                 (store, queue_key, scene_id, node_id, kind, owner) VALUES (?, ?, ?, ?, ?, ?)",
                (&q.store, &q.key, &q.scene, &q.node, &q.kind, &q.owner),
            )
            .await?;
        Ok(())
    }

    async fn queues(&self, store: &str) -> Result<Vec<LedgerQueue>, StoreError> {
        let rows: Vec<(String, String, String, String, String, Option<String>)> = self
            .pool
            .get()
            .await?
            .exec(
                "SELECT store, queue_key, scene_id, node_id, kind, owner FROM ~.queue_ledger_queues \
                 WHERE store = ? ORDER BY queue_key",
                (store,),
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|(store, key, scene, node, kind, owner)| LedgerQueue {
                store,
                key,
                scene,
                node,
                kind,
                owner,
            })
            .collect())
    }

    async fn forget(&self, store: &str, keys: &[String]) -> Result<(), StoreError> {
        if keys.is_empty() {
            return Ok(());
        }
        let mut c = self.pool.get().await?;
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        let mut params = vec![Value::from(store)];
        params.extend(keys.iter().map(Value::from));
        for table in [
            "queue_ledger_readers",
            "queue_ledger_acks",
            "queue_ledger_parts",
            "queue_ledger_queues",
        ] {
            tx.exec_drop(
                format!(
                    "DELETE FROM ~.{table} WHERE store = ? AND queue_key IN ({})",
                    marks(keys.len())
                ),
                params.clone(),
            )
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn claim(
        &self,
        store: &str,
        key: &str,
        part: i64,
        epoch: i64,
        mark: i64,
    ) -> Result<Claim, StoreError> {
        let mut c = self.pool.get().await?;
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        let mut row = part_row(&mut tx, store, key, part).await?;
        if row.epoch > epoch {
            return Ok(Claim::Refused { theirs: row.epoch });
        }
        if row.epoch < epoch {
            tx.exec_drop(
                "UPDATE ~.queue_ledger_parts SET epoch = ?, mark = ? \
                 WHERE store = ? AND queue_key = ? AND part = ?",
                (epoch, mark, store, key, part),
            )
            .await?;
            row.epoch = epoch;
            row.mark = mark;
        }
        tx.commit().await?;
        Ok(Claim::Taken(row))
    }

    async fn parts(&self, store: &str, key: &str) -> Result<Vec<PartRow>, StoreError> {
        let rows: Vec<(i64, i64, i64, i64)> = self
            .pool
            .get()
            .await?
            .exec(
                "SELECT part, epoch, mark, committed FROM ~.queue_ledger_parts \
                 WHERE store = ? AND queue_key = ? ORDER BY part",
                (store, key),
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|(part, epoch, mark, committed)| PartRow {
                part,
                epoch,
                mark,
                committed,
            })
            .collect())
    }

    async fn ack(
        &self,
        store: &str,
        key: &str,
        part: i64,
        epoch: Option<i64>,
        acked: &[i64],
        committed: i64,
    ) -> Result<(), StoreError> {
        let mut c = self.pool.get().await?;
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        let row = part_row(&mut tx, store, key, part).await?;
        if let Some(epoch) = epoch
            && row.epoch > epoch
        {
            return Err(StoreError::Fenced(format!(
                "queue {key} part {part}: claimed at epoch {} (this holder's {epoch})",
                row.epoch
            )));
        }
        let committed = row.committed.max(committed);
        tx.exec_drop(
            "UPDATE ~.queue_ledger_parts SET committed = ? \
             WHERE store = ? AND queue_key = ? AND part = ?",
            (committed, store, key, part),
        )
        .await?;
        let acked: Vec<i64> = acked.iter().copied().filter(|s| *s >= committed).collect();
        for chunk in acked.chunks(1000) {
            let mut params = vec![];
            for seq in chunk {
                params.extend([
                    Value::from(store),
                    Value::from(key),
                    Value::from(part),
                    Value::from(*seq),
                ]);
            }
            tx.exec_drop(
                format!(
                    "INSERT IGNORE INTO ~.queue_ledger_acks (store, queue_key, part, seq) VALUES {}",
                    vec!["(?, ?, ?, ?)"; chunk.len()].join(", ")
                ),
                params,
            )
            .await?;
        }
        tx.exec_drop(
            "DELETE FROM ~.queue_ledger_acks \
             WHERE store = ? AND queue_key = ? AND part = ? AND seq < ?",
            (store, key, part, committed),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn acked(&self, store: &str, key: &str, part: i64) -> Result<Vec<i64>, StoreError> {
        Ok(self
            .pool
            .get()
            .await?
            .exec(
                "SELECT seq FROM ~.queue_ledger_acks \
                 WHERE store = ? AND queue_key = ? AND part = ? ORDER BY seq",
                (store, key, part),
            )
            .await?)
    }

    async fn open_reader(
        &self,
        store: &str,
        key: &str,
        reader: &str,
        start: i64,
    ) -> Result<i64, StoreError> {
        let mut c = self.pool.get().await?;
        c.exec_drop(
            "INSERT IGNORE INTO ~.queue_ledger_readers (store, queue_key, reader, place) \
             VALUES (?, ?, ?, ?)",
            (store, key, reader, start),
        )
        .await?;
        c.exec_first(
            "SELECT place FROM ~.queue_ledger_readers WHERE store = ? AND queue_key = ? AND reader = ?",
            (store, key, reader),
        )
        .await?
        .ok_or_else(|| StoreError::other("queue_ledger_readers: the row didn't stay"))
    }

    async fn confirm(
        &self,
        store: &str,
        key: &str,
        reader: &str,
        place: i64,
    ) -> Result<(), StoreError> {
        self.pool
            .get()
            .await?
            .exec_drop(
                "INSERT INTO ~.queue_ledger_readers (store, queue_key, reader, place) \
                 VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE \
                 place = GREATEST(place, VALUES(place)), update_time = CURRENT_TIMESTAMP(6)",
                (store, key, reader, place),
            )
            .await?;
        Ok(())
    }

    async fn readers(&self, store: &str, key: &str) -> Result<Vec<ReaderRow>, StoreError> {
        let rows: Vec<(String, i64, i64)> = self
            .pool
            .get()
            .await?
            .exec(
                "SELECT reader, place, \
                 CAST(TIMESTAMPDIFF(MICROSECOND, update_time, CURRENT_TIMESTAMP(6)) / 1000 AS SIGNED) \
                 FROM ~.queue_ledger_readers WHERE store = ? AND queue_key = ? ORDER BY reader",
                (store, key),
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|(reader, place, idle)| ReaderRow {
                reader,
                place,
                idle_ms: u64::try_from(idle).unwrap_or(0),
            })
            .collect())
    }

    async fn drop_readers(
        &self,
        store: &str,
        key: &str,
        readers: &[String],
    ) -> Result<(), StoreError> {
        if readers.is_empty() {
            return Ok(());
        }
        let mut params = vec![Value::from(store), Value::from(key)];
        params.extend(readers.iter().map(Value::from));
        self.pool
            .get()
            .await?
            .exec_drop(
                format!(
                    "DELETE FROM ~.queue_ledger_readers WHERE store = ? AND queue_key = ? AND reader IN ({})",
                    marks(readers.len())
                ),
                params,
            )
            .await?;
        Ok(())
    }
}
