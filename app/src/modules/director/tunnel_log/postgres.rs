//! Tunnel logs in a Postgres store, in `[director] tunnel_schema`: a
//! registry `tunnels` (store, broadcast id, the last seq, the bytes kept,
//! the writer's epoch; `tunnel_slots`: those of a partitioned sink's slots
//! but 0) and per tunnel two tables of its own,
//! `tunnel_<tag>` (the events) and `tunnel_<tag>_readers` (positions), so
//! trimming one tunnel (deletes, vacuum) leaves the others alone.

use super::{LogFigures, Read, ReaderRow, TunnelLog, TunnelLogBackend, fenced, raised, tag};
use crate::modules::director::queue::codec::encode_header;
use crate::modules::hub::wire::DataEvent;
use crate::modules::tunnel::StartFrom;
use async_trait::async_trait;
use flwrs_core::postgres::{GenericClient, Pool};
use flwrs_core::store::{PostgresStore, StoreError};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::OnceCell;

const REGISTRY: &str = "
CREATE TABLE IF NOT EXISTS ~.tunnels (
    store        TEXT        NOT NULL,
    broadcast_id TEXT        NOT NULL,
    tag          TEXT        NOT NULL,
    last_seq     BIGINT      NOT NULL DEFAULT 0,
    bytes        BIGINT      NOT NULL DEFAULT 0,
    writer_epoch BIGINT      NOT NULL DEFAULT 0,
    create_time  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (store, broadcast_id)
);
CREATE TABLE IF NOT EXISTS ~.tunnel_slots (
    store        TEXT    NOT NULL,
    broadcast_id TEXT    NOT NULL,
    slot         INTEGER NOT NULL,
    epoch        BIGINT  NOT NULL,
    PRIMARY KEY (store, broadcast_id, slot)
);
";

/// Serializes set-up across servers sharing the schema.
const INIT_LOCK: &str =
    "SELECT pg_advisory_xact_lock(hashtextextended('flwrs-tunnels:~schema~', 0))";

fn pg(e: impl Into<StoreError>) -> StoreError {
    e.into()
}

/// A Postgres store's tunnel logs.
pub(crate) struct PostgresLogs {
    name: String,
    store: PostgresStore,
    schema: String,
    pool: OnceCell<Pool>,
}

impl PostgresLogs {
    pub(crate) fn new(name: &str, store: PostgresStore, schema: &str) -> Self {
        Self {
            name: name.to_string(),
            store,
            schema: schema.to_string(),
            pool: OnceCell::new(),
        }
    }

    async fn pool(&self) -> Result<&Pool, StoreError> {
        self.pool
            .get_or_try_init(|| async {
                let pool = flwrs_core::postgres::open(&self.store, &self.schema).await?;
                let mut client = pool.get().await.map_err(pg)?;
                let tx = client.transaction().await.map_err(pg)?;
                tx.batch_execute(INIT_LOCK).await.map_err(pg)?;
                tx.batch_execute(REGISTRY).await.map_err(pg)?;
                tx.commit().await.map_err(pg)?;
                Ok::<_, StoreError>(pool)
            })
            .await
    }
}

#[async_trait]
impl TunnelLogBackend for PostgresLogs {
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
            let mut client = pool.get().await.map_err(pg)?;
            let tx = client.transaction().await.map_err(pg)?;
            tx.batch_execute(INIT_LOCK).await.map_err(pg)?;
            tx.execute(
                "INSERT INTO ~.tunnels (store, broadcast_id, tag) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
                &[&self.name, &broadcast_id, &tag],
            )
            .await
            .map_err(pg)?;
            tx.batch_execute(&format!(
                "CREATE TABLE IF NOT EXISTS {events} (
                    seq         BIGINT PRIMARY KEY,
                    append_time BIGINT NOT NULL,
                    size        BIGINT NOT NULL,
                    header      BYTEA  NOT NULL,
                    event       BYTEA  NOT NULL
                );
                CREATE TABLE IF NOT EXISTS {readers} (
                    reader      TEXT        PRIMARY KEY,
                    position    BIGINT      NOT NULL,
                    epoch       BIGINT      NOT NULL DEFAULT 0,
                    update_time TIMESTAMPTZ NOT NULL DEFAULT now()
                );
                COMMENT ON TABLE {events} IS '{}';",
                format!("tunnel {broadcast_id} (store {})", self.name).replace('\'', "''")
            ))
            .await
            .map_err(pg)?;
            tx.commit().await.map_err(pg)?;
        }
        Ok(Arc::new(PostgresLog {
            pool,
            store: self.name.clone(),
            broadcast_id: broadcast_id.to_string(),
            events,
            readers,
            schema: self.schema.clone(),
        }))
    }

    async fn tunnels(&self) -> Result<Vec<String>, StoreError> {
        let client = self.pool().await?.get().await.map_err(pg)?;
        Ok(client
            .query(
                "SELECT broadcast_id FROM ~.tunnels WHERE store = $1 ORDER BY broadcast_id",
                &[&self.name],
            )
            .await
            .map_err(pg)?
            .iter()
            .map(|r| r.get(0))
            .collect())
    }

    async fn drop_tunnel(&self, broadcast_id: &str) -> Result<(), StoreError> {
        let tag = tag(&self.name, broadcast_id);
        let mut client = self.pool().await?.get().await.map_err(pg)?;
        let tx = client.transaction().await.map_err(pg)?;
        tx.batch_execute(INIT_LOCK).await.map_err(pg)?;
        tx.batch_execute(&format!(
            "DROP TABLE IF EXISTS ~.tunnel_{tag}; DROP TABLE IF EXISTS ~.tunnel_{tag}_readers;"
        ))
        .await
        .map_err(pg)?;
        for table in ["tunnel_slots", "tunnels"] {
            tx.execute(
                &format!("DELETE FROM ~.{table} WHERE store = $1 AND broadcast_id = $2"),
                &[&self.name, &broadcast_id],
            )
            .await
            .map_err(pg)?;
        }
        tx.commit().await.map_err(pg)
    }
}

/// One tunnel's tables.
struct PostgresLog {
    pool: Pool,
    store: String,
    broadcast_id: String,
    events: String,
    readers: String,
    schema: String,
}

impl PostgresLog {
    /// Its registry row, locked in `c`'s transaction: last seq, writer epoch.
    async fn lock(&self, c: &impl GenericClient) -> Result<(i64, i64), StoreError> {
        let row = c
            .query_opt(
                "SELECT last_seq, writer_epoch FROM ~.tunnels WHERE store = $1 AND broadcast_id = $2 FOR UPDATE",
                &[&self.store, &self.broadcast_id],
            )
            .await
            .map_err(pg)?
            .ok_or(StoreError::NotFound)?;
        Ok((row.get(0), row.get(1)))
    }

    async fn last_seq(&self, c: &impl GenericClient) -> Result<i64, StoreError> {
        Ok(c.query_opt(
            "SELECT last_seq FROM ~.tunnels WHERE store = $1 AND broadcast_id = $2",
            &[&self.store, &self.broadcast_id],
        )
        .await
        .map_err(pg)?
        .ok_or(StoreError::NotFound)?
        .get(0))
    }

    /// Appends `events` after seq `last`, in `tx` (which holds the registry
    /// row's lock); the new last seq.
    async fn insert(
        &self,
        tx: &impl GenericClient,
        events: &[(DataEvent, usize)],
        time: i64,
        last: i64,
    ) -> Result<i64, StoreError> {
        let n = i64::try_from(events.len()).unwrap_or(i64::MAX);
        let seqs: Vec<i64> = (last + 1..=last + n).collect();
        let times = vec![time; events.len()];
        let sizes: Vec<i64> = events
            .iter()
            .map(|(_, s)| i64::try_from(*s).unwrap_or(i64::MAX))
            .collect();
        let headers: Vec<Vec<u8>> = events.iter().map(|(e, _)| encode_header(e)).collect();
        let bodies: Vec<&[u8]> = events.iter().map(|(e, _)| &e.body[..]).collect();
        tx.execute(
            &format!(
                "INSERT INTO {} (seq, append_time, size, header, event) \
                 SELECT * FROM unnest($1::bigint[], $2::bigint[], $3::bigint[], $4::bytea[], $5::bytea[])",
                self.events
            ),
            &[&seqs, &times, &sizes, &headers, &bodies],
        )
        .await
        .map_err(pg)?;
        let bytes: i64 = sizes.iter().sum();
        tx.execute(
            "UPDATE ~.tunnels SET last_seq = $3, bytes = bytes + $4 WHERE store = $1 AND broadcast_id = $2",
            &[&self.store, &self.broadcast_id, &(last + n), &bytes],
        )
        .await
        .map_err(pg)?;
        Ok(last + n)
    }
}

#[async_trait]
impl TunnelLog for PostgresLog {
    fn describe(&self) -> String {
        self.events.replace("~", &self.schema)
    }

    async fn claim_writer(&self, fence: Option<i64>) -> Result<(), StoreError> {
        let Some(fence) = fence else {
            return Ok(());
        };
        if fence < 1 {
            return Err(fenced("tunnel log", fence, None));
        }
        let client = self.pool.get().await.map_err(pg)?;
        let now: i64 = client
            .query_opt(
                "UPDATE ~.tunnels SET writer_epoch = GREATEST(writer_epoch, $3) \
                 WHERE store = $1 AND broadcast_id = $2 RETURNING writer_epoch",
                &[&self.store, &self.broadcast_id, &fence],
            )
            .await
            .map_err(pg)?
            .ok_or(StoreError::NotFound)?
            .get(0);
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
        let mut client = self.pool.get().await.map_err(pg)?;
        let tx = client.transaction().await.map_err(pg)?;
        let (last, epoch) = self.lock(&tx).await?;
        if let Some(f) = fence
            && (f < 1 || f != epoch)
        {
            return Err(fenced("tunnel log", f, Some(epoch)));
        }
        let last = self.insert(&tx, events, time, last).await?;
        tx.commit().await.map_err(pg)?;
        Ok(last)
    }

    async fn append_slots(
        &self,
        events: &[(DataEvent, usize)],
        time: i64,
        slots: &[(i32, i64)],
    ) -> Result<i64, StoreError> {
        let mut client = self.pool.get().await.map_err(pg)?;
        let tx = client.transaction().await.map_err(pg)?;
        // The registry row's lock is every writer's: one at a time.
        let (last, epoch) = self.lock(&tx).await?;
        let ids: Vec<i32> = slots.iter().map(|(slot, _)| *slot).collect();
        let mut now: HashMap<i32, i64> = tx
            .query(
                "SELECT slot, epoch FROM ~.tunnel_slots \
                 WHERE store = $1 AND broadcast_id = $2 AND slot = ANY($3)",
                &[&self.store, &self.broadcast_id, &ids],
            )
            .await
            .map_err(pg)?
            .iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        now.insert(0, epoch);
        for (slot, epoch) in raised(slots, &now)? {
            if slot == 0 {
                tx.execute(
                    "UPDATE ~.tunnels SET writer_epoch = $3 WHERE store = $1 AND broadcast_id = $2",
                    &[&self.store, &self.broadcast_id, &epoch],
                )
                .await
                .map_err(pg)?;
            } else {
                tx.execute(
                    "INSERT INTO ~.tunnel_slots (store, broadcast_id, slot, epoch) \
                     VALUES ($1, $2, $3, $4) \
                     ON CONFLICT (store, broadcast_id, slot) DO UPDATE SET epoch = EXCLUDED.epoch",
                    &[&self.store, &self.broadcast_id, &slot, &epoch],
                )
                .await
                .map_err(pg)?;
            }
        }
        let last = self.insert(&tx, events, time, last).await?;
        tx.commit().await.map_err(pg)?;
        Ok(last)
    }

    async fn read(&self, after: i64, limit: usize, max_bytes: u64) -> Result<Read, StoreError> {
        let client = self.pool.get().await.map_err(pg)?;
        let limit = i64::try_from(limit.max(1)).unwrap_or(i64::MAX);
        // Before the rows: one appended in between is then found, or read
        // next time, never taken for a gap.
        let last = self.last_seq(&client).await?;
        let raw: Vec<(i64, i64, Vec<u8>, Vec<u8>)> = client
            .query(
                &format!(
                    "SELECT seq, size, header, event FROM {} WHERE seq > $1 ORDER BY seq LIMIT $2",
                    self.events
                ),
                &[&after, &limit],
            )
            .await
            .map_err(pg)?
            .iter()
            .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
            .collect();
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
        let client = self.pool.get().await.map_err(pg)?;
        let last = self.last_seq(&client).await?;
        let start_at: i64 = match start {
            StartFrom::Latest => last,
            StartFrom::Earliest => {
                let first: Option<i64> = client
                    .query_one(&format!("SELECT MIN(seq) FROM {}", self.events), &[])
                    .await
                    .map_err(pg)?
                    .get(0);
                first.map_or(last, |f| f - 1)
            }
        };
        let epoch = fence.unwrap_or(0);
        let row = client
            .query_one(
                &format!(
                    "INSERT INTO {r} (reader, position, epoch) VALUES ($1, $2, $3) \
                     ON CONFLICT (reader) DO UPDATE SET epoch = GREATEST({r}.epoch, EXCLUDED.epoch) \
                     RETURNING position, epoch",
                    r = self.readers
                ),
                &[&reader, &start_at, &epoch],
            )
            .await
            .map_err(pg)?;
        let (position, claimed): (i64, i64) = (row.get(0), row.get(1));
        match fence {
            Some(f) if claimed != f => Err(fenced("tunnel reader", f, Some(claimed))),
            _ => Ok(position),
        }
    }

    async fn confirm(&self, reader: &str, seq: i64, fence: Option<i64>) -> Result<(), StoreError> {
        let client = self.pool.get().await.map_err(pg)?;
        let n = client
            .execute(
                &format!(
                    "UPDATE {} SET position = GREATEST(position, $2), update_time = now() \
                     WHERE reader = $1 AND ($3::bigint IS NULL OR epoch = $3)",
                    self.readers
                ),
                &[&reader, &seq, &fence],
            )
            .await
            .map_err(pg)?;
        if n > 0 {
            return Ok(());
        }
        let epoch: Option<i64> = client
            .query_opt(
                &format!("SELECT epoch FROM {} WHERE reader = $1", self.readers),
                &[&reader],
            )
            .await
            .map_err(pg)?
            .map(|r| r.get(0));
        match (fence, epoch) {
            (Some(f), Some(e)) => Err(fenced("tunnel reader", f, Some(e))),
            _ => Err(StoreError::NotFound),
        }
    }

    async fn readers(&self) -> Result<Vec<ReaderRow>, StoreError> {
        let client = self.pool.get().await.map_err(pg)?;
        Ok(client
            .query(
                &format!(
                    "SELECT reader, position FROM {} ORDER BY reader",
                    self.readers
                ),
                &[],
            )
            .await
            .map_err(pg)?
            .iter()
            .map(|r| ReaderRow {
                reader: r.get(0),
                position: r.get(1),
            })
            .collect())
    }

    async fn drop_readers(&self, readers: &[String]) -> Result<(), StoreError> {
        let client = self.pool.get().await.map_err(pg)?;
        client
            .execute(
                &format!(
                    "DELETE FROM {} WHERE reader = ANY($1::text[])",
                    self.readers
                ),
                &[&readers.to_vec()],
            )
            .await
            .map_err(pg)?;
        Ok(())
    }

    async fn trim(&self, before: i64, max_bytes: u64) -> Result<u64, StoreError> {
        let max_bytes = i64::try_from(max_bytes).unwrap_or(i64::MAX);
        let mut client = self.pool.get().await.map_err(pg)?;
        let tx = client.transaction().await.map_err(pg)?;
        self.lock(&tx).await?;
        let mut dropped = tx
            .execute(
                &format!("DELETE FROM {} WHERE append_time < $1", self.events),
                &[&before],
            )
            .await
            .map_err(pg)?;
        let cut: Option<i64> = tx
            .query_opt(
                &format!(
                    "SELECT seq FROM (SELECT seq, (SUM(size) OVER (ORDER BY seq DESC))::bigint AS kept FROM {}) k \
                     WHERE kept > $1 ORDER BY seq DESC LIMIT 1",
                    self.events
                ),
                &[&max_bytes],
            )
            .await
            .map_err(pg)?
            .map(|r| r.get(0));
        if let Some(cut) = cut {
            dropped += tx
                .execute(
                    &format!("DELETE FROM {} WHERE seq <= $1", self.events),
                    &[&cut],
                )
                .await
                .map_err(pg)?;
        }
        if dropped > 0 {
            tx.execute(
                &format!(
                    "UPDATE ~.tunnels SET bytes = (SELECT COALESCE(SUM(size), 0)::bigint FROM {}) \
                     WHERE store = $1 AND broadcast_id = $2",
                    self.events
                ),
                &[&self.store, &self.broadcast_id],
            )
            .await
            .map_err(pg)?;
        }
        tx.commit().await.map_err(pg)?;
        Ok(dropped)
    }

    async fn figures(&self) -> Result<LogFigures, StoreError> {
        let client = self.pool.get().await.map_err(pg)?;
        let row = client
            .query_opt(
                "SELECT last_seq, bytes FROM ~.tunnels WHERE store = $1 AND broadcast_id = $2",
                &[&self.store, &self.broadcast_id],
            )
            .await
            .map_err(pg)?
            .ok_or(StoreError::NotFound)?;
        Ok(LogFigures {
            last_seq: row.get(0),
            bytes: row.get(1),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn conformance() {
        let Some(store) = flwrs_core::postgres::test_store() else {
            eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set");
            return;
        };
        let (schema, _cleanup) = flwrs_core::postgres::test_schema(&store);
        let a = PostgresLogs::new("pg", store.clone(), &schema);
        let b = PostgresLogs::new("pg", store.clone(), &schema);
        a.init().await.unwrap();
        b.init().await.unwrap();
        super::super::conformance::run(&a, &b).await;
        super::super::conformance::check_reading_while_appending(&a, &b).await;
        super::super::conformance::check_writers(&a).await;
        // Another store in the same schema: its own tunnels.
        let other = PostgresLogs::new("other", store, &schema);
        other.open("x").await.unwrap();
        assert_eq!(other.tunnels().await.unwrap(), ["x"]);
        assert!(!a.tunnels().await.unwrap().contains(&"x".to_string()));
    }
}
