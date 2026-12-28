//! The broker queues' ledger (see [`super::ledger`]) in Postgres: the main
//! DB's schema, or the cluster DB's in cluster mode.

use super::ledger::{Claim, LedgerQueue, PartRow, QueueLedger, ReaderRow};
use async_trait::async_trait;
use flwrs_core::postgres::{GenericClient, Pool};
use flwrs_core::store::StoreError;

pub(crate) struct PostgresLedger {
    pool: Pool,
}

impl PostgresLedger {
    pub(crate) fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

/// The part's row, made if missing, locked for the transaction.
async fn part_row(
    c: &impl GenericClient,
    s: &str,
    k: &str,
    part: i64,
) -> Result<PartRow, StoreError> {
    c.execute(
        "INSERT INTO ~.queue_ledger_parts (store, queue_key, part) VALUES ($1, $2, $3) \
         ON CONFLICT DO NOTHING",
        &[&s, &k, &part],
    )
    .await?;
    let r = c
        .query_one(
            "SELECT part, epoch, mark, committed FROM ~.queue_ledger_parts \
             WHERE store = $1 AND queue_key = $2 AND part = $3 FOR UPDATE",
            &[&s, &k, &part],
        )
        .await?;
    Ok(PartRow {
        part: r.get(0),
        epoch: r.get(1),
        mark: r.get(2),
        committed: r.get(3),
    })
}

#[async_trait]
impl QueueLedger for PostgresLedger {
    async fn register(&self, q: &LedgerQueue) -> Result<(), StoreError> {
        self.pool
            .get()
            .await?
            .execute(
                "INSERT INTO ~.queue_ledger_queues (store, queue_key, scene_id, node_id, kind, owner) \
                 VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT DO NOTHING",
                &[&q.store, &q.key, &q.scene, &q.node, &q.kind, &q.owner],
            )
            .await?;
        Ok(())
    }

    async fn queues(&self, store: &str) -> Result<Vec<LedgerQueue>, StoreError> {
        let rows = self
            .pool
            .get()
            .await?
            .query(
                "SELECT store, queue_key, scene_id, node_id, kind, owner FROM ~.queue_ledger_queues \
                 WHERE store = $1 ORDER BY queue_key",
                &[&store],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| LedgerQueue {
                store: r.get(0),
                key: r.get(1),
                scene: r.get(2),
                node: r.get(3),
                kind: r.get(4),
                owner: r.get(5),
            })
            .collect())
    }

    async fn forget(&self, store: &str, keys: &[String]) -> Result<(), StoreError> {
        let mut c = self.pool.get().await?;
        let tx = c.transaction().await?;
        for table in [
            "queue_ledger_readers",
            "queue_ledger_acks",
            "queue_ledger_parts",
            "queue_ledger_queues",
        ] {
            tx.execute(
                &format!("DELETE FROM ~.{table} WHERE store = $1 AND queue_key = ANY($2)"),
                &[&store, &keys],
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
        let tx = c.transaction().await?;
        let mut row = part_row(&tx, store, key, part).await?;
        if row.epoch > epoch {
            return Ok(Claim::Refused { theirs: row.epoch });
        }
        if row.epoch < epoch {
            tx.execute(
                "UPDATE ~.queue_ledger_parts SET epoch = $4, mark = $5 \
                 WHERE store = $1 AND queue_key = $2 AND part = $3",
                &[&store, &key, &part, &epoch, &mark],
            )
            .await?;
            row.epoch = epoch;
            row.mark = mark;
        }
        tx.commit().await?;
        Ok(Claim::Taken(row))
    }

    async fn parts(&self, store: &str, key: &str) -> Result<Vec<PartRow>, StoreError> {
        let rows = self
            .pool
            .get()
            .await?
            .query(
                "SELECT part, epoch, mark, committed FROM ~.queue_ledger_parts \
                 WHERE store = $1 AND queue_key = $2 ORDER BY part",
                &[&store, &key],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| PartRow {
                part: r.get(0),
                epoch: r.get(1),
                mark: r.get(2),
                committed: r.get(3),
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
        let tx = c.transaction().await?;
        let row = part_row(&tx, store, key, part).await?;
        if let Some(epoch) = epoch
            && row.epoch > epoch
        {
            return Err(StoreError::Fenced(format!(
                "queue {key} part {part}: claimed at epoch {} (this holder's {epoch})",
                row.epoch
            )));
        }
        let committed = row.committed.max(committed);
        tx.execute(
            "UPDATE ~.queue_ledger_parts SET committed = $4 \
             WHERE store = $1 AND queue_key = $2 AND part = $3",
            &[&store, &key, &part, &committed],
        )
        .await?;
        let acked: Vec<i64> = acked.iter().copied().filter(|s| *s >= committed).collect();
        if !acked.is_empty() {
            tx.execute(
                "INSERT INTO ~.queue_ledger_acks (store, queue_key, part, seq) \
                 SELECT $1, $2, $3, unnest($4::BIGINT[]) ON CONFLICT DO NOTHING",
                &[&store, &key, &part, &acked],
            )
            .await?;
        }
        tx.execute(
            "DELETE FROM ~.queue_ledger_acks \
             WHERE store = $1 AND queue_key = $2 AND part = $3 AND seq < $4",
            &[&store, &key, &part, &committed],
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn acked(&self, store: &str, key: &str, part: i64) -> Result<Vec<i64>, StoreError> {
        let rows = self
            .pool
            .get()
            .await?
            .query(
                "SELECT seq FROM ~.queue_ledger_acks \
                 WHERE store = $1 AND queue_key = $2 AND part = $3 ORDER BY seq",
                &[&store, &key, &part],
            )
            .await?;
        Ok(rows.iter().map(|r| r.get(0)).collect())
    }

    async fn open_reader(
        &self,
        store: &str,
        key: &str,
        reader: &str,
        start: i64,
    ) -> Result<i64, StoreError> {
        let c = self.pool.get().await?;
        c.execute(
            "INSERT INTO ~.queue_ledger_readers (store, queue_key, reader, place) \
             VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
            &[&store, &key, &reader, &start],
        )
        .await?;
        let r = c
            .query_one(
                "SELECT place FROM ~.queue_ledger_readers \
                 WHERE store = $1 AND queue_key = $2 AND reader = $3",
                &[&store, &key, &reader],
            )
            .await?;
        Ok(r.get(0))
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
            .execute(
                "INSERT INTO ~.queue_ledger_readers (store, queue_key, reader, place) \
                 VALUES ($1, $2, $3, $4) \
                 ON CONFLICT (store, queue_key, reader) DO UPDATE SET \
                 place = GREATEST(queue_ledger_readers.place, EXCLUDED.place), update_time = now()",
                &[&store, &key, &reader, &place],
            )
            .await?;
        Ok(())
    }

    async fn readers(&self, store: &str, key: &str) -> Result<Vec<ReaderRow>, StoreError> {
        let rows = self
            .pool
            .get()
            .await?
            .query(
                "SELECT reader, place, \
                 (EXTRACT(EPOCH FROM (now() - update_time)) * 1000)::BIGINT \
                 FROM ~.queue_ledger_readers WHERE store = $1 AND queue_key = $2 ORDER BY reader",
                &[&store, &key],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| ReaderRow {
                reader: r.get(0),
                place: r.get(1),
                idle_ms: u64::try_from(r.get::<_, i64>(2)).unwrap_or(0),
            })
            .collect())
    }

    async fn drop_readers(
        &self,
        store: &str,
        key: &str,
        readers: &[String],
    ) -> Result<(), StoreError> {
        self.pool
            .get()
            .await?
            .execute(
                "DELETE FROM ~.queue_ledger_readers \
                 WHERE store = $1 AND queue_key = $2 AND reader = ANY($3)",
                &[&store, &key, &readers],
            )
            .await?;
        Ok(())
    }
}
