//! Shared pull queues in Postgres (see [`super::pull`]), in `[director]
//! queue_schema` with the other node queues: a registry row per queue in
//! `pull_queues` (store, scene, node, layout), and its rows by `[director]
//! queue_tables`: a table of its own, `pull_<registry id>` (created and
//! dropped with its row, with a `COMMENT` naming it), or the shared
//! `pull_events` keyed by `(queue_id, seq)`. Times are the database's.

use super::codec::decode;
use super::pull::{Leased, NewRow, Parts, PullBackend, PullPlace, PullQueue};
use super::store_postgres::{PostgresQueues, layout_name};
use async_trait::async_trait;
use flwrs_core::postgres::GenericClient;
use flwrs_core::store::StoreError;
use std::time::Duration;

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// Makes a per-queue table (nothing for the shared layout).
async fn create(
    c: &impl GenericClient,
    place: PullPlace,
    describe: &str,
) -> Result<(), StoreError> {
    if !place.per_queue {
        return Ok(());
    }
    let table = place.table();
    c.batch_execute(&format!(
        "CREATE TABLE IF NOT EXISTS {table} (
            seq          BIGINT      PRIMARY KEY DEFAULT nextval('~.queue_seq'),
            enqueue_time BIGINT      NOT NULL,
            size         BIGINT      NOT NULL,
            header       BYTEA       NOT NULL,
            event        BYTEA       NOT NULL,
            attempt      INTEGER     NOT NULL,
            visible_time TIMESTAMPTZ NOT NULL DEFAULT now(),
            lease_token  TEXT,
            part         INTEGER     NOT NULL DEFAULT 0
        );
        COMMENT ON TABLE {table} IS '{}';",
        describe.replace('\'', "''")
    ))
    .await?;
    Ok(())
}

#[async_trait]
impl PullBackend for PostgresQueues {
    async fn open_pull(
        &self,
        scene: &str,
        node: &str,
        _mode: &super::pull::PullMode,
    ) -> Result<PullPlace, StoreError> {
        let mut client = self.pool().await?.get().await?;
        let tx = client.transaction().await?;
        tx.execute(
            "INSERT INTO ~.pull_queues (store, scene_id, node_id, layout) VALUES ($1, $2, $3, $4) \
             ON CONFLICT (store, scene_id, node_id) DO NOTHING",
            &[&self.name, &scene, &node, &layout_name(self.tables)],
        )
        .await?;
        // A queue made under the other layout stays in it.
        let row = tx
            .query_one(
                "SELECT id, layout FROM ~.pull_queues WHERE store = $1 AND scene_id = $2 AND node_id = $3",
                &[&self.name, &scene, &node],
            )
            .await?;
        let place = PullPlace {
            id: row.get(0),
            per_queue: row.get::<_, &str>(1) == "per_queue",
        };
        create(
            &tx,
            place,
            &format!(
                "flwrs pull queue: store {}, scene {scene}, node {node}",
                self.name
            ),
        )
        .await?;
        tx.commit().await?;
        Ok(place)
    }

    async fn append(&self, queue: PullPlace, rows: Vec<NewRow>) -> Result<(), StoreError> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut times = Vec::with_capacity(rows.len());
        let mut sizes = Vec::with_capacity(rows.len());
        let mut headers = Vec::with_capacity(rows.len());
        let mut events = Vec::with_capacity(rows.len());
        let mut attempts = Vec::with_capacity(rows.len());
        let mut parts = Vec::with_capacity(rows.len());
        for r in rows {
            parts.push(i32::try_from(r.part).unwrap_or(i32::MAX));
            times.push(r.enqueue_time);
            sizes.push(i64::try_from(r.size).unwrap_or(i64::MAX));
            headers.push(r.header);
            events.push(r.event);
            attempts.push(i32::try_from(r.attempt).unwrap_or(i32::MAX));
        }
        let (column, value) = queue.insert();
        let client = self.pool().await?.get().await?;
        // In the order given: seqs follow it.
        client
            .execute(
                &format!(
                    "INSERT INTO {} ({column}enqueue_time, size, header, event, attempt, part) \
                     SELECT {value}t, s, h, e, a, p FROM unnest($1::bigint[], $2::bigint[], \
                         $3::bytea[], $4::bytea[], $5::int[], $6::int[]) \
                         WITH ORDINALITY AS r(t, s, h, e, a, p, n) ORDER BY n",
                    queue.table()
                ),
                &[&times, &sizes, &headers, &events, &attempts, &parts],
            )
            .await?;
        Ok(())
    }

    async fn lease(
        &self,
        queue: PullPlace,
        parts: Parts<'_>,
        max: usize,
        max_bytes: usize,
        visibility: Duration,
        token: &str,
    ) -> Result<Vec<Leased>, StoreError> {
        let (table, scope) = (queue.table(), queue.scope());
        let mut client = self.pool().await?.get().await?;
        let tx = client.transaction().await?;
        let limit = i64::try_from(max).unwrap_or(i64::MAX);
        // A keyed holder's partitions whose fences still stand at its
        // epochs, kept so (a claim past them waits) while it leases.
        let held: Option<Vec<i32>> = match parts {
            Parts::All => None,
            Parts::Held(held) => {
                let (ps, es): (Vec<i32>, Vec<i64>) = held
                    .iter()
                    .map(|(p, e)| (i32::try_from(*p).unwrap_or(i32::MAX), *e))
                    .unzip();
                Some(
                    tx.query(
                        "SELECT f.part FROM ~.pull_fences f \
                         JOIN unnest($2::int[], $3::bigint[]) AS h(p, e) ON f.part = h.p AND f.epoch = h.e \
                         WHERE f.queue_id = $1 FOR SHARE OF f",
                        &[&queue.id, &ps, &es],
                    )
                    .await?
                    .iter()
                    .map(|r| r.get(0))
                    .collect(),
                )
            }
        };
        if held.as_ref().is_some_and(Vec::is_empty) {
            tx.commit().await?;
            return Ok(vec![]);
        }
        let candidates: Vec<(i64, i64)> = match &held {
            None => {
                tx.query(
                    &format!(
                        "SELECT seq, size FROM {table} WHERE {scope} AND visible_time <= now() \
                         ORDER BY seq LIMIT $1 FOR UPDATE SKIP LOCKED"
                    ),
                    &[&limit],
                )
                .await?
            }
            Some(held) => {
                tx.query(
                    &format!(
                        "SELECT seq, size FROM {table} WHERE {scope} AND visible_time <= now() \
                         AND part = ANY($2) ORDER BY seq LIMIT $1 FOR UPDATE SKIP LOCKED"
                    ),
                    &[&limit, held],
                )
                .await?
            }
        }
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();
        let mut seqs = vec![];
        let mut bytes = 0u64;
        for (seq, size) in candidates {
            let size = u64::try_from(size).unwrap_or(0);
            if !seqs.is_empty() && bytes + size > max_bytes as u64 {
                break;
            }
            bytes += size;
            seqs.push(seq);
        }
        if seqs.is_empty() {
            tx.commit().await?;
            return Ok(vec![]);
        }
        let rows = tx
            .query(
                &format!(
                    "UPDATE {table} SET \
                         attempt = CASE WHEN lease_token IS NULL THEN attempt ELSE attempt + 1 END, \
                         lease_token = $2, \
                         visible_time = now() + $3 * interval '1 millisecond' \
                     WHERE {scope} AND seq = ANY($1) \
                     RETURNING seq, size, header, event, attempt, part"
                ),
                &[&seqs, &token, &ms(visibility)],
            )
            .await?;
        tx.commit().await?;
        let mut out: Vec<Leased> = rows
            .into_iter()
            .map(|r| {
                let attempt: i32 = r.get(4);
                let mut event = decode(r.get::<_, &[u8]>(2), r.get::<_, Vec<u8>>(3));
                if let Some(e) = &mut event {
                    e.attempt = u32::try_from(attempt).unwrap_or(1);
                }
                Leased {
                    seq: r.get(0),
                    size: usize::try_from(r.get::<_, i64>(1)).unwrap_or(0),
                    part: u32::try_from(r.get::<_, i32>(5)).unwrap_or(0),
                    event,
                }
            })
            .collect();
        out.sort_by_key(|l| l.seq);
        Ok(out)
    }

    async fn claim_parts(
        &self,
        queue: PullPlace,
        held: &[(u32, i64)],
    ) -> Result<Vec<u32>, StoreError> {
        if held.is_empty() {
            return Ok(vec![]);
        }
        let (ps, es): (Vec<i32>, Vec<i64>) = held
            .iter()
            .map(|(p, e)| (i32::try_from(*p).unwrap_or(i32::MAX), *e))
            .unzip();
        let client = self.pool().await?.get().await?;
        let refused = client
            .query(
                "WITH claimed AS ( \
                     INSERT INTO ~.pull_fences (queue_id, part, epoch) \
                     SELECT $1, p, e FROM unnest($2::int[], $3::bigint[]) AS h(p, e) \
                     ON CONFLICT (queue_id, part) \
                         DO UPDATE SET epoch = GREATEST(pull_fences.epoch, EXCLUDED.epoch) \
                     RETURNING part, epoch) \
                 SELECT c.part FROM claimed c JOIN unnest($2::int[], $3::bigint[]) AS h(p, e) \
                     ON c.part = h.p WHERE c.epoch > h.e ORDER BY c.part",
                &[&queue.id, &ps, &es],
            )
            .await?;
        Ok(refused
            .iter()
            .map(|r| u32::try_from(r.get::<_, i32>(0)).unwrap_or(0))
            .collect())
    }

    async fn open_reader(&self, queue: PullPlace, reader: &str) -> Result<i64, StoreError> {
        let client = self.pool().await?.get().await?;
        // A new reader starts after the newest row.
        client
            .execute(
                &format!(
                    "INSERT INTO ~.pull_readers (queue_id, reader, seq) \
                     SELECT $1, $2, COALESCE(MAX(seq), 0) FROM {} WHERE {} \
                     ON CONFLICT (queue_id, reader) DO NOTHING",
                    queue.table(),
                    queue.scope()
                ),
                &[&queue.id, &reader],
            )
            .await?;
        Ok(client
            .query_one(
                "SELECT seq FROM ~.pull_readers WHERE queue_id = $1 AND reader = $2",
                &[&queue.id, &reader],
            )
            .await?
            .get(0))
    }

    async fn read(
        &self,
        queue: PullPlace,
        after: i64,
        max: usize,
        max_bytes: usize,
    ) -> Result<Vec<Leased>, StoreError> {
        let client = self.pool().await?.get().await?;
        let limit = i64::try_from(max).unwrap_or(i64::MAX);
        let rows = client
            .query(
                &format!(
                    "SELECT seq, size, header, event, attempt, part FROM {} \
                     WHERE {} AND seq > $1 ORDER BY seq LIMIT $2",
                    queue.table(),
                    queue.scope()
                ),
                &[&after, &limit],
            )
            .await?;
        let mut out = vec![];
        let mut bytes = 0usize;
        for r in rows {
            let size = usize::try_from(r.get::<_, i64>(1)).unwrap_or(0);
            if !out.is_empty() && bytes + size > max_bytes {
                break;
            }
            bytes += size;
            let mut event = decode(r.get::<_, &[u8]>(2), r.get::<_, Vec<u8>>(3));
            if let Some(e) = &mut event {
                e.attempt = u32::try_from(r.get::<_, i32>(4)).unwrap_or(1);
            }
            out.push(Leased {
                seq: r.get(0),
                size,
                part: u32::try_from(r.get::<_, i32>(5)).unwrap_or(0),
                event,
            });
        }
        Ok(out)
    }

    async fn confirm(&self, queue: PullPlace, reader: &str, seq: i64) -> Result<(), StoreError> {
        let client = self.pool().await?.get().await?;
        client
            .execute(
                "INSERT INTO ~.pull_readers (queue_id, reader, seq) VALUES ($1, $2, $3) \
                 ON CONFLICT (queue_id, reader) \
                     DO UPDATE SET seq = GREATEST(pull_readers.seq, EXCLUDED.seq), update_time = now()",
                &[&queue.id, &reader, &seq],
            )
            .await?;
        Ok(())
    }

    async fn trim(
        &self,
        queue: PullPlace,
        live: &[String],
        grace: Duration,
    ) -> Result<u64, StoreError> {
        let client = self.pool().await?.get().await?;
        if !live.is_empty() {
            client
                .execute(
                    "DELETE FROM ~.pull_readers WHERE queue_id = $1 AND reader <> ALL($2) \
                     AND update_time < now() - $3 * interval '1 millisecond'",
                    &[&queue.id, &live, &ms(grace)],
                )
                .await?;
        }
        Ok(client
            .execute(
                &format!(
                    "DELETE FROM {} WHERE {} AND seq <= \
                         (SELECT MIN(seq) FROM ~.pull_readers WHERE queue_id = $1)",
                    queue.table(),
                    queue.scope()
                ),
                &[&queue.id],
            )
            .await?)
    }

    async fn extend(
        &self,
        queue: PullPlace,
        seqs: &[i64],
        token: &str,
        visibility: Duration,
    ) -> Result<(), StoreError> {
        let client = self.pool().await?.get().await?;
        client
            .execute(
                &format!(
                    "UPDATE {} SET visible_time = now() + $3 * interval '1 millisecond' \
                     WHERE {} AND seq = ANY($1) AND lease_token = $2",
                    queue.table(),
                    queue.scope()
                ),
                &[&seqs, &token, &ms(visibility)],
            )
            .await?;
        Ok(())
    }

    async fn ack(&self, queue: PullPlace, seqs: &[i64], token: &str) -> Result<(), StoreError> {
        let client = self.pool().await?.get().await?;
        client
            .execute(
                &format!(
                    "DELETE FROM {} WHERE {} AND seq = ANY($1) AND lease_token = $2",
                    queue.table(),
                    queue.scope()
                ),
                &[&seqs, &token],
            )
            .await?;
        Ok(())
    }

    async fn release(
        &self,
        queue: PullPlace,
        rows: &[(i64, u32)],
        token: &str,
    ) -> Result<(), StoreError> {
        let (seqs, attempts): (Vec<i64>, Vec<i32>) = rows
            .iter()
            .map(|(s, a)| (*s, i32::try_from(*a).unwrap_or(i32::MAX)))
            .unzip();
        let client = self.pool().await?.get().await?;
        client
            .execute(
                &format!(
                    "UPDATE {table} SET lease_token = NULL, visible_time = now(), attempt = r.a \
                     FROM unnest($1::bigint[], $2::int[]) AS r(s, a) \
                     WHERE {} AND {table}.seq = r.s AND lease_token = $3",
                    queue.scope(),
                    table = queue.table(),
                ),
                &[&seqs, &attempts, &token],
            )
            .await?;
        Ok(())
    }

    async fn depth(&self, queue: PullPlace) -> Result<(u64, u64), StoreError> {
        let client = self.pool().await?.get().await?;
        let row = client
            .query_one(
                &format!(
                    "SELECT COUNT(*), COALESCE(SUM(size), 0)::bigint FROM {} WHERE {}",
                    queue.table(),
                    queue.scope()
                ),
                &[],
            )
            .await?;
        let (n, b): (i64, i64) = (row.get(0), row.get(1));
        Ok((u64::try_from(n).unwrap_or(0), u64::try_from(b).unwrap_or(0)))
    }

    async fn shared_depth(
        &self,
        queue: PullPlace,
        every: std::time::Duration,
    ) -> Result<(u64, u64), StoreError> {
        let every_ms = i64::try_from(every.as_millis()).unwrap_or(i64::MAX);
        let stored = {
            let client = self.pool().await?.get().await?;
            // The next count claimed, else the stored one; a queue without
            // a row yet gets one, claimed.
            let claimed = client
                .query_opt(
                    "UPDATE ~.pull_depths SET count_time = now() \
                     WHERE queue_id = $1 AND count_time < now() - $2::bigint * interval '1 millisecond' \
                     RETURNING 1",
                    &[&queue.id, &every_ms],
                )
                .await?
                .is_some();
            if claimed {
                None
            } else {
                match client
                    .query_opt(
                        "SELECT events, bytes FROM ~.pull_depths WHERE queue_id = $1",
                        &[&queue.id],
                    )
                    .await?
                {
                    Some(row) => Some((row.get::<_, i64>(0), row.get::<_, i64>(1))),
                    None => {
                        client
                            .execute(
                                "INSERT INTO ~.pull_depths (queue_id, count_time) VALUES ($1, now()) \
                                 ON CONFLICT (queue_id) DO NOTHING",
                                &[&queue.id],
                            )
                            .await?;
                        None
                    }
                }
            }
        };
        if let Some((n, b)) = stored {
            return Ok((u64::try_from(n).unwrap_or(0), u64::try_from(b).unwrap_or(0)));
        }
        let depth = self.depth(queue).await?;
        let client = self.pool().await?.get().await?;
        client
            .execute(
                "UPDATE ~.pull_depths SET events = $2, bytes = $3 WHERE queue_id = $1",
                &[
                    &queue.id,
                    &i64::try_from(depth.0).unwrap_or(i64::MAX),
                    &i64::try_from(depth.1).unwrap_or(i64::MAX),
                ],
            )
            .await?;
        Ok(depth)
    }

    async fn purge(&self, queue: PullPlace) -> Result<u64, StoreError> {
        let client = self.pool().await?.get().await?;
        let n = client
            .execute(
                &format!("DELETE FROM {} WHERE {}", queue.table(), queue.scope()),
                &[],
            )
            .await?;
        client
            .execute(
                "UPDATE ~.pull_depths SET events = 0, bytes = 0 WHERE queue_id = $1",
                &[&queue.id],
            )
            .await?;
        Ok(n)
    }

    async fn pull_queues(&self) -> Result<Vec<PullQueue>, StoreError> {
        let client = self.pool().await?.get().await?;
        Ok(client
            .query(
                "SELECT id, layout, scene_id, node_id FROM ~.pull_queues WHERE store = $1 ORDER BY id",
                &[&self.name],
            )
            .await?
            .iter()
            .map(|r| PullQueue {
                place: PullPlace {
                    id: r.get(0),
                    per_queue: r.get::<_, &str>(1) == "per_queue",
                },
                scene: r.get(2),
                node: r.get(3),
            })
            .collect())
    }

    async fn drop_pull(&self, queues: &[PullPlace]) -> Result<u64, StoreError> {
        let mut client = self.pool().await?.get().await?;
        let tx = client.transaction().await?;
        let mut n = 0;
        for place in queues {
            if place.per_queue {
                let table = place.table();
                let exists: bool = tx
                    .query_one(&format!("SELECT to_regclass('{table}') IS NOT NULL"), &[])
                    .await?
                    .get(0);
                if exists {
                    let c: i64 = tx
                        .query_one(&format!("SELECT COUNT(*) FROM {table}"), &[])
                        .await?
                        .get(0);
                    n += u64::try_from(c).unwrap_or(0);
                    tx.batch_execute(&format!("DROP TABLE {table}")).await?;
                }
            } else {
                n += tx
                    .execute(
                        "DELETE FROM ~.pull_events WHERE queue_id = $1",
                        &[&place.id],
                    )
                    .await?;
            }
            tx.execute(
                "DELETE FROM ~.pull_fences WHERE queue_id = $1",
                &[&place.id],
            )
            .await?;
            tx.execute(
                "DELETE FROM ~.pull_readers WHERE queue_id = $1",
                &[&place.id],
            )
            .await?;
            tx.execute(
                "DELETE FROM ~.pull_depths WHERE queue_id = $1",
                &[&place.id],
            )
            .await?;
            tx.execute(
                "DELETE FROM ~.pull_queues WHERE store = $1 AND id = $2",
                &[&self.name, &place.id],
            )
            .await?;
        }
        tx.commit().await?;
        Ok(n)
    }
}
