//! The broker queues' ledger (see [`super::ledger`]) in a SQLite main DB.

use super::ledger::{Claim, LedgerQueue, PartRow, QueueLedger, ReaderRow};
use async_trait::async_trait;
use flwrs_core::sqlite::Pool;
use flwrs_core::sqlite::rusqlite::{self, TransactionBehavior, params};
use flwrs_core::store::StoreError;

pub(crate) struct SqliteLedger {
    pool: Pool,
}

impl SqliteLedger {
    pub(crate) fn new(pool: Pool) -> Self {
        Self { pool }
    }

    async fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&rusqlite::Transaction<'_>) -> rusqlite::Result<Result<T, StoreError>>
        + Send
        + 'static,
    ) -> Result<T, StoreError> {
        self.pool
            .call(move |c| {
                let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let out = f(&tx)?;
                if out.is_ok() {
                    tx.commit()?;
                }
                Ok(out)
            })
            .await?
    }
}

fn part_row(
    tx: &rusqlite::Transaction<'_>,
    s: &str,
    k: &str,
    part: i64,
) -> rusqlite::Result<PartRow> {
    tx.execute(
        "INSERT INTO queue_ledger_parts (store, queue_key, part) VALUES (?1, ?2, ?3) \
         ON CONFLICT DO NOTHING",
        params![s, k, part],
    )?;
    tx.query_row(
        "SELECT part, epoch, mark, committed FROM queue_ledger_parts \
         WHERE store = ?1 AND queue_key = ?2 AND part = ?3",
        params![s, k, part],
        |r| {
            Ok(PartRow {
                part: r.get(0)?,
                epoch: r.get(1)?,
                mark: r.get(2)?,
                committed: r.get(3)?,
            })
        },
    )
}

#[async_trait]
impl QueueLedger for SqliteLedger {
    async fn register(&self, q: &LedgerQueue) -> Result<(), StoreError> {
        let q = q.clone();
        self.call(move |tx| {
            tx.execute(
                "INSERT INTO queue_ledger_queues (store, queue_key, scene_id, node_id, kind, owner) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT DO NOTHING",
                params![q.store, q.key, q.scene, q.node, q.kind, q.owner],
            )?;
            Ok(Ok(()))
        })
        .await
    }

    async fn queues(&self, store: &str) -> Result<Vec<LedgerQueue>, StoreError> {
        let store = store.to_string();
        self.call(move |tx| {
            let mut st = tx.prepare(
                "SELECT store, queue_key, scene_id, node_id, kind, owner FROM queue_ledger_queues \
                 WHERE store = ?1 ORDER BY queue_key",
            )?;
            let rows = st
                .query_map(params![store], |r| {
                    Ok(LedgerQueue {
                        store: r.get(0)?,
                        key: r.get(1)?,
                        scene: r.get(2)?,
                        node: r.get(3)?,
                        kind: r.get(4)?,
                        owner: r.get(5)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(Ok(rows))
        })
        .await
    }

    async fn forget(&self, store: &str, keys: &[String]) -> Result<(), StoreError> {
        let (store, keys) = (store.to_string(), keys.to_vec());
        self.call(move |tx| {
            for key in &keys {
                for table in [
                    "queue_ledger_readers",
                    "queue_ledger_acks",
                    "queue_ledger_parts",
                    "queue_ledger_queues",
                ] {
                    tx.execute(
                        &format!("DELETE FROM {table} WHERE store = ?1 AND queue_key = ?2"),
                        params![store, key],
                    )?;
                }
            }
            Ok(Ok(()))
        })
        .await
    }

    async fn claim(
        &self,
        store: &str,
        key: &str,
        part: i64,
        epoch: i64,
        mark: i64,
    ) -> Result<Claim, StoreError> {
        let (s, k) = (store.to_string(), key.to_string());
        self.call(move |tx| {
            let mut row = part_row(tx, &s, &k, part)?;
            if row.epoch > epoch {
                return Ok(Ok(Claim::Refused { theirs: row.epoch }));
            }
            if row.epoch < epoch {
                tx.execute(
                    "UPDATE queue_ledger_parts SET epoch = ?4, mark = ?5 \
                     WHERE store = ?1 AND queue_key = ?2 AND part = ?3",
                    params![s, k, part, epoch, mark],
                )?;
                row.epoch = epoch;
                row.mark = mark;
            }
            Ok(Ok(Claim::Taken(row)))
        })
        .await
    }

    async fn parts(&self, store: &str, key: &str) -> Result<Vec<PartRow>, StoreError> {
        let (s, k) = (store.to_string(), key.to_string());
        self.call(move |tx| {
            let mut st = tx.prepare(
                "SELECT part, epoch, mark, committed FROM queue_ledger_parts \
                 WHERE store = ?1 AND queue_key = ?2 ORDER BY part",
            )?;
            let rows = st
                .query_map(params![s, k], |r| {
                    Ok(PartRow {
                        part: r.get(0)?,
                        epoch: r.get(1)?,
                        mark: r.get(2)?,
                        committed: r.get(3)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(Ok(rows))
        })
        .await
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
        let (s, k, acked) = (store.to_string(), key.to_string(), acked.to_vec());
        self.call(move |tx| {
            let row = part_row(tx, &s, &k, part)?;
            if let Some(epoch) = epoch
                && row.epoch > epoch
            {
                return Ok(Err(StoreError::Fenced(format!(
                    "queue {k} part {part}: claimed at epoch {} (this holder's {epoch})",
                    row.epoch
                ))));
            }
            let committed = row.committed.max(committed);
            tx.execute(
                "UPDATE queue_ledger_parts SET committed = ?4 \
                 WHERE store = ?1 AND queue_key = ?2 AND part = ?3",
                params![s, k, part, committed],
            )?;
            let mut insert = tx.prepare(
                "INSERT INTO queue_ledger_acks (store, queue_key, part, seq) \
                 VALUES (?1, ?2, ?3, ?4) ON CONFLICT DO NOTHING",
            )?;
            for seq in acked.iter().filter(|seq| **seq >= committed) {
                insert.execute(params![s, k, part, seq])?;
            }
            tx.execute(
                "DELETE FROM queue_ledger_acks \
                 WHERE store = ?1 AND queue_key = ?2 AND part = ?3 AND seq < ?4",
                params![s, k, part, committed],
            )?;
            Ok(Ok(()))
        })
        .await
    }

    async fn acked(&self, store: &str, key: &str, part: i64) -> Result<Vec<i64>, StoreError> {
        let (s, k) = (store.to_string(), key.to_string());
        self.call(move |tx| {
            let mut st = tx.prepare(
                "SELECT seq FROM queue_ledger_acks \
                 WHERE store = ?1 AND queue_key = ?2 AND part = ?3 ORDER BY seq",
            )?;
            let rows = st
                .query_map(params![s, k, part], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<i64>>>()?;
            Ok(Ok(rows))
        })
        .await
    }

    async fn open_reader(
        &self,
        store: &str,
        key: &str,
        reader: &str,
        start: i64,
    ) -> Result<i64, StoreError> {
        let (s, k, r) = (store.to_string(), key.to_string(), reader.to_string());
        self.call(move |tx| {
            tx.execute(
                "INSERT INTO queue_ledger_readers (store, queue_key, reader, place) \
                 VALUES (?1, ?2, ?3, ?4) ON CONFLICT DO NOTHING",
                params![s, k, r, start],
            )?;
            let place = tx.query_row(
                "SELECT place FROM queue_ledger_readers \
                 WHERE store = ?1 AND queue_key = ?2 AND reader = ?3",
                params![s, k, r],
                |row| row.get(0),
            )?;
            Ok(Ok(place))
        })
        .await
    }

    async fn confirm(
        &self,
        store: &str,
        key: &str,
        reader: &str,
        place: i64,
    ) -> Result<(), StoreError> {
        let (s, k, r) = (store.to_string(), key.to_string(), reader.to_string());
        self.call(move |tx| {
            tx.execute(
                "INSERT INTO queue_ledger_readers (store, queue_key, reader, place) \
                 VALUES (?1, ?2, ?3, ?4) \
                 ON CONFLICT (store, queue_key, reader) DO UPDATE SET \
                 place = max(place, excluded.place), update_time = CURRENT_TIMESTAMP",
                params![s, k, r, place],
            )?;
            Ok(Ok(()))
        })
        .await
    }

    async fn readers(&self, store: &str, key: &str) -> Result<Vec<ReaderRow>, StoreError> {
        let (s, k) = (store.to_string(), key.to_string());
        self.call(move |tx| {
            let mut st = tx.prepare(
                "SELECT reader, place, \
                 CAST((julianday('now') - julianday(update_time)) * 86400000 AS INTEGER) \
                 FROM queue_ledger_readers WHERE store = ?1 AND queue_key = ?2 ORDER BY reader",
            )?;
            let rows = st
                .query_map(params![s, k], |r| {
                    Ok(ReaderRow {
                        reader: r.get(0)?,
                        place: r.get(1)?,
                        idle_ms: u64::try_from(r.get::<_, i64>(2)?).unwrap_or(0),
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(Ok(rows))
        })
        .await
    }

    async fn drop_readers(
        &self,
        store: &str,
        key: &str,
        readers: &[String],
    ) -> Result<(), StoreError> {
        let (s, k, readers) = (store.to_string(), key.to_string(), readers.to_vec());
        self.call(move |tx| {
            for r in &readers {
                tx.execute(
                    "DELETE FROM queue_ledger_readers \
                     WHERE store = ?1 AND queue_key = ?2 AND reader = ?3",
                    params![s, k, r],
                )?;
            }
            Ok(Ok(()))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    /// The ledger on SQLite and every database the test variables name.
    #[tokio::test]
    async fn conformance() {
        let dir = tempfile::tempdir().unwrap();
        for (label, db, _cleanup) in crate::db::test_databases(&dir.path().join("main.db")).await {
            eprintln!("ledger on {label}");
            let ledger = super::super::ledger::of_database(&db).unwrap();
            super::super::ledger::check_ledger(ledger.as_ref()).await;
        }
    }
}
