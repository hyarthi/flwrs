//! Shared pull queues in MySQL / MariaDB (see [`super::pull`]), as in
//! Postgres: a registry row per queue in `pull_queues`, its rows in a table
//! of its own (`pull_<registry id>`, with a `COMMENT`) or the shared
//! `pull_events` by `[director] queue_tables`. DDL commits on its own: the
//! row is written before its table is made and removed before it's dropped
//! (`init` drops tables no row names). Seqs from the queues' counter.
//! `SKIP LOCKED` needs MySQL 8 or MariaDB 10.6. Times are the server's
//! (sessions in UTC).

use super::codec::decode;
use super::pull::{Leased, NewRow, Parts, PullBackend, PullPlace, PullQueue};
use super::store_mysql::{INSERT_BYTES, MysqlQueues, layout_name, take_seqs};
use async_trait::async_trait;
use flwrs_core::mysql::Queryable;
use flwrs_core::mysql::mysql_async::Value;
use flwrs_core::store::StoreError;
use std::time::Duration;

fn micros(d: Duration) -> i64 {
    i64::try_from(d.as_micros()).unwrap_or(i64::MAX)
}

fn marks(n: usize) -> String {
    vec!["?"; n].join(", ")
}

#[async_trait]
impl PullBackend for MysqlQueues {
    async fn open_pull(
        &self,
        scene: &str,
        node: &str,
        _mode: &super::pull::PullMode,
    ) -> Result<PullPlace, StoreError> {
        let mut c = self.pool().await?.get().await?;
        c.exec_drop(
            "INSERT IGNORE INTO ~.pull_queues (store, scene_id, node_id, layout) VALUES (?, ?, ?, ?)",
            (&self.name, scene, node, layout_name(self.tables)),
        )
        .await?;
        // A queue made under the other layout stays in it.
        let (id, layout): (i64, String) = c
            .exec_first(
                "SELECT id, layout FROM ~.pull_queues WHERE store = ? AND scene_id = ? AND node_id = ?",
                (&self.name, scene, node),
            )
            .await?
            .ok_or_else(|| StoreError::other("pull_queues: the row didn't stay"))?;
        let place = PullPlace {
            id,
            per_queue: layout == "per_queue",
        };
        if place.per_queue {
            let describe = format!(
                "flwrs pull queue: store {}, scene {scene}, node {node}",
                self.name
            );
            c.query_drop(format!(
                "CREATE TABLE IF NOT EXISTS {} (
                    seq          BIGINT      NOT NULL PRIMARY KEY,
                    enqueue_time BIGINT      NOT NULL,
                    size         BIGINT      NOT NULL,
                    header       LONGBLOB    NOT NULL,
                    event        LONGBLOB    NOT NULL,
                    attempt      INT         NOT NULL,
                    visible_time DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
                    lease_token  VARCHAR(64) NULL,
                    part         INT         NOT NULL DEFAULT 0
                ) ENGINE = InnoDB COMMENT = '{}'",
                place.table(),
                describe.replace('\\', "\\\\").replace('\'', "''")
            ))
            .await?;
        }
        Ok(place)
    }

    async fn append(&self, queue: PullPlace, rows: Vec<NewRow>) -> Result<(), StoreError> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut c = self.pool().await?.get().await?;
        let first = take_seqs(&mut c, rows.len() as u64).await?;
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        let mut rows = rows.into_iter().zip(first..).peekable();
        while rows.peek().is_some() {
            let (mut values, mut params, mut bytes) = (vec![], Vec::<Value>::new(), 0usize);
            while let Some((row, _)) = rows.peek() {
                let len = row.header.len() + row.event.len();
                if !values.is_empty() && bytes + len > INSERT_BYTES {
                    break;
                }
                bytes += len;
                let (row, seq) = rows.next().expect("peeked");
                if queue.per_queue {
                    values.push("(?, ?, ?, ?, ?, ?, ?)");
                } else {
                    values.push("(?, ?, ?, ?, ?, ?, ?, ?)");
                    params.push(Value::from(queue.id));
                }
                params.extend([
                    Value::from(seq),
                    Value::from(row.enqueue_time),
                    Value::from(i64::try_from(row.size).unwrap_or(i64::MAX)),
                    Value::from(row.header),
                    Value::from(row.event),
                    Value::from(row.attempt),
                    Value::from(row.part),
                ]);
            }
            tx.exec_drop(
                format!(
                    "INSERT INTO {} ({}seq, enqueue_time, size, header, event, attempt, part) VALUES {}",
                    queue.table(),
                    queue.insert().0,
                    values.join(", ")
                ),
                params,
            )
            .await?;
        }
        tx.commit().await?;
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
        let mut c = self.pool().await?.get().await?;
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        // A keyed holder's partitions whose fences still stand at its
        // epochs, kept so (a claim past them waits) while it leases.
        let mut filter = String::new();
        let mut params: Vec<Value> = vec![];
        if let Parts::Held(held) = parts {
            let valid: Vec<i64> = if held.is_empty() {
                vec![]
            } else {
                let mut fp: Vec<Value> = vec![Value::from(queue.id)];
                for (p, e) in held {
                    fp.push(Value::from(*p));
                    fp.push(Value::from(*e));
                }
                tx.exec(
                    format!(
                        "SELECT part FROM ~.pull_fences WHERE queue_id = ? AND (part, epoch) IN ({}) \
                         LOCK IN SHARE MODE",
                        vec!["(?, ?)"; held.len()].join(", ")
                    ),
                    fp,
                )
                .await?
            };
            if valid.is_empty() {
                tx.commit().await?;
                return Ok(vec![]);
            }
            filter = format!(" AND part IN ({})", marks(valid.len()));
            params.extend(valid.into_iter().map(Value::from));
        }
        params.push(Value::from(u64::try_from(max).unwrap_or(u64::MAX)));
        let candidates: Vec<(i64, i64)> = tx
            .exec(
                format!(
                    "SELECT seq, size FROM {table} WHERE {scope} AND visible_time <= NOW(6){filter} \
                     ORDER BY seq LIMIT ? FOR UPDATE SKIP LOCKED"
                ),
                params,
            )
            .await?;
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
        let mut params: Vec<Value> = vec![Value::from(token), Value::from(micros(visibility))];
        params.extend(seqs.iter().map(|s| Value::from(*s)));
        tx.exec_drop(
            format!(
                "UPDATE {table} SET \
                     attempt = CASE WHEN lease_token IS NULL THEN attempt ELSE attempt + 1 END, \
                     lease_token = ?, \
                     visible_time = TIMESTAMPADD(MICROSECOND, ?, NOW(6)) \
                 WHERE {scope} AND seq IN ({})",
                marks(seqs.len())
            ),
            params,
        )
        .await?;
        let params: Vec<Value> = seqs.iter().map(|s| Value::from(*s)).collect();
        let rows: Vec<(i64, i64, Vec<u8>, Vec<u8>, i64, i64)> = tx
            .exec(
                format!(
                    "SELECT seq, size, header, event, attempt, part FROM {table} \
                     WHERE {scope} AND seq IN ({}) ORDER BY seq",
                    marks(seqs.len())
                ),
                params,
            )
            .await?;
        tx.commit().await?;
        Ok(rows
            .into_iter()
            .map(|(seq, size, header, body, attempt, part)| {
                leased(seq, size, header, body, attempt, part)
            })
            .collect())
    }

    async fn claim_parts(
        &self,
        queue: PullPlace,
        held: &[(u32, i64)],
    ) -> Result<Vec<u32>, StoreError> {
        if held.is_empty() {
            return Ok(vec![]);
        }
        let mut c = self.pool().await?.get().await?;
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        let mut params: Vec<Value> = vec![];
        for (p, e) in held {
            params.extend([Value::from(queue.id), Value::from(*p), Value::from(*e)]);
        }
        tx.exec_drop(
            format!(
                "INSERT INTO ~.pull_fences (queue_id, part, epoch) VALUES {} \
                 ON DUPLICATE KEY UPDATE epoch = GREATEST(epoch, VALUES(epoch))",
                vec!["(?, ?, ?)"; held.len()].join(", ")
            ),
            params,
        )
        .await?;
        let mut params: Vec<Value> = vec![Value::from(queue.id)];
        params.extend(held.iter().map(|(p, _)| Value::from(*p)));
        let stood: Vec<(i64, i64)> = tx
            .exec(
                format!(
                    "SELECT part, epoch FROM ~.pull_fences WHERE queue_id = ? AND part IN ({})",
                    marks(held.len())
                ),
                params,
            )
            .await?;
        tx.commit().await?;
        let mut refused: Vec<u32> = stood
            .into_iter()
            .filter(|(p, e)| held.iter().any(|(hp, he)| i64::from(*hp) == *p && e > he))
            .map(|(p, _)| u32::try_from(p).unwrap_or(0))
            .collect();
        refused.sort_unstable();
        Ok(refused)
    }

    async fn open_reader(&self, queue: PullPlace, reader: &str) -> Result<i64, StoreError> {
        let mut c = self.pool().await?.get().await?;
        // A new reader starts after the newest row.
        c.exec_drop(
            format!(
                "INSERT IGNORE INTO ~.pull_readers (queue_id, reader, seq) \
                 SELECT ?, ?, COALESCE(MAX(seq), 0) FROM {} WHERE {}",
                queue.table(),
                queue.scope()
            ),
            (queue.id, reader),
        )
        .await?;
        let seq: Option<i64> = c
            .exec_first(
                "SELECT seq FROM ~.pull_readers WHERE queue_id = ? AND reader = ?",
                (queue.id, reader),
            )
            .await?;
        seq.ok_or_else(|| StoreError::other("pull_readers: the row didn't stay"))
    }

    async fn read(
        &self,
        queue: PullPlace,
        after: i64,
        max: usize,
        max_bytes: usize,
    ) -> Result<Vec<Leased>, StoreError> {
        let mut c = self.pool().await?.get().await?;
        let rows: Vec<(i64, i64, Vec<u8>, Vec<u8>, i64, i64)> = c
            .exec(
                format!(
                    "SELECT seq, size, header, event, attempt, part FROM {} \
                     WHERE {} AND seq > ? ORDER BY seq LIMIT ?",
                    queue.table(),
                    queue.scope()
                ),
                (after, u64::try_from(max).unwrap_or(u64::MAX)),
            )
            .await?;
        let mut out = vec![];
        let mut bytes = 0usize;
        for (seq, size, header, body, attempt, part) in rows {
            let n = usize::try_from(size).unwrap_or(0);
            if !out.is_empty() && bytes + n > max_bytes {
                break;
            }
            bytes += n;
            out.push(leased(seq, size, header, body, attempt, part));
        }
        Ok(out)
    }

    async fn confirm(&self, queue: PullPlace, reader: &str, seq: i64) -> Result<(), StoreError> {
        let mut c = self.pool().await?.get().await?;
        c.exec_drop(
            "INSERT INTO ~.pull_readers (queue_id, reader, seq) VALUES (?, ?, ?) \
             ON DUPLICATE KEY UPDATE seq = GREATEST(seq, VALUES(seq)), update_time = NOW(6)",
            (queue.id, reader, seq),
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
        let mut c = self.pool().await?.get().await?;
        if !live.is_empty() {
            let mut params: Vec<Value> = vec![Value::from(queue.id), Value::from(micros(grace))];
            params.extend(live.iter().map(|r| Value::from(r.as_str())));
            c.exec_drop(
                format!(
                    "DELETE FROM ~.pull_readers WHERE queue_id = ? \
                     AND update_time < TIMESTAMPADD(MICROSECOND, -?, NOW(6)) AND reader NOT IN ({})",
                    marks(live.len())
                ),
                params,
            )
            .await?;
        }
        let min: Option<Option<i64>> = c
            .exec_first(
                "SELECT MIN(seq) FROM ~.pull_readers WHERE queue_id = ?",
                (queue.id,),
            )
            .await?;
        let Some(min) = min.flatten() else {
            return Ok(0);
        };
        c.exec_drop(
            format!(
                "DELETE FROM {} WHERE {} AND seq <= ?",
                queue.table(),
                queue.scope()
            ),
            (min,),
        )
        .await?;
        Ok(c.affected_rows())
    }

    async fn extend(
        &self,
        queue: PullPlace,
        seqs: &[i64],
        token: &str,
        visibility: Duration,
    ) -> Result<(), StoreError> {
        let mut c = self.pool().await?.get().await?;
        for chunk in seqs.chunks(1000) {
            let mut params: Vec<Value> = vec![Value::from(micros(visibility)), Value::from(token)];
            params.extend(chunk.iter().map(|s| Value::from(*s)));
            c.exec_drop(
                format!(
                    "UPDATE {} SET visible_time = TIMESTAMPADD(MICROSECOND, ?, NOW(6)) \
                     WHERE {} AND lease_token = ? AND seq IN ({})",
                    queue.table(),
                    queue.scope(),
                    marks(chunk.len())
                ),
                params,
            )
            .await?;
        }
        Ok(())
    }

    async fn ack(&self, queue: PullPlace, seqs: &[i64], token: &str) -> Result<(), StoreError> {
        let mut c = self.pool().await?.get().await?;
        for chunk in seqs.chunks(1000) {
            let mut params: Vec<Value> = vec![Value::from(token)];
            params.extend(chunk.iter().map(|s| Value::from(*s)));
            c.exec_drop(
                format!(
                    "DELETE FROM {} WHERE {} AND lease_token = ? AND seq IN ({})",
                    queue.table(),
                    queue.scope(),
                    marks(chunk.len())
                ),
                params,
            )
            .await?;
        }
        Ok(())
    }

    async fn release(
        &self,
        queue: PullPlace,
        rows: &[(i64, u32)],
        token: &str,
    ) -> Result<(), StoreError> {
        let mut c = self.pool().await?.get().await?;
        for chunk in rows.chunks(500) {
            let mut params: Vec<Value> = vec![];
            let cases = chunk
                .iter()
                .map(|(seq, attempt)| {
                    params.push(Value::from(*seq));
                    params.push(Value::from(*attempt));
                    "WHEN ? THEN ?"
                })
                .collect::<Vec<_>>()
                .join(" ");
            params.push(Value::from(token));
            params.extend(chunk.iter().map(|(s, _)| Value::from(*s)));
            c.exec_drop(
                format!(
                    "UPDATE {} SET lease_token = NULL, visible_time = NOW(6), \
                         attempt = CASE seq {cases} ELSE attempt END \
                     WHERE {} AND lease_token = ? AND seq IN ({})",
                    queue.table(),
                    queue.scope(),
                    marks(chunk.len())
                ),
                params,
            )
            .await?;
        }
        Ok(())
    }

    async fn depth(&self, queue: PullPlace) -> Result<(u64, u64), StoreError> {
        let mut c = self.pool().await?.get().await?;
        let row: Option<(i64, Option<i64>)> = c
            .query_first(format!(
                "SELECT COUNT(*), CAST(SUM(size) AS SIGNED) FROM {} WHERE {}",
                queue.table(),
                queue.scope()
            ))
            .await?;
        let (n, b) = row.unwrap_or((0, None));
        Ok((
            u64::try_from(n).unwrap_or(0),
            u64::try_from(b.unwrap_or(0)).unwrap_or(0),
        ))
    }

    async fn shared_depth(
        &self,
        queue: PullPlace,
        every: std::time::Duration,
    ) -> Result<(u64, u64), StoreError> {
        let every_us = i64::try_from(every.as_micros()).unwrap_or(i64::MAX);
        let stored = {
            let mut c = self.pool().await?.get().await?;
            // The next count claimed, else the stored one; a queue without
            // a row yet gets one, claimed.
            c.exec_drop(
                "UPDATE ~.pull_depths SET count_time = UTC_TIMESTAMP(6) \
                 WHERE queue_id = ? AND count_time < UTC_TIMESTAMP(6) - INTERVAL ? MICROSECOND",
                (queue.id, every_us),
            )
            .await?;
            if c.affected_rows() > 0 {
                None
            } else {
                let row: Option<(i64, i64)> = c
                    .exec_first(
                        "SELECT events, bytes FROM ~.pull_depths WHERE queue_id = ?",
                        (queue.id,),
                    )
                    .await?;
                if row.is_none() {
                    c.exec_drop(
                        "INSERT IGNORE INTO ~.pull_depths (queue_id, count_time) \
                         VALUES (?, UTC_TIMESTAMP(6))",
                        (queue.id,),
                    )
                    .await?;
                }
                row
            }
        };
        if let Some((n, b)) = stored {
            return Ok((u64::try_from(n).unwrap_or(0), u64::try_from(b).unwrap_or(0)));
        }
        let depth = self.depth(queue).await?;
        let mut c = self.pool().await?.get().await?;
        c.exec_drop(
            "UPDATE ~.pull_depths SET events = ?, bytes = ? WHERE queue_id = ?",
            (
                i64::try_from(depth.0).unwrap_or(i64::MAX),
                i64::try_from(depth.1).unwrap_or(i64::MAX),
                queue.id,
            ),
        )
        .await?;
        Ok(depth)
    }

    async fn purge(&self, queue: PullPlace) -> Result<u64, StoreError> {
        let mut c = self.pool().await?.get().await?;
        c.query_drop(format!(
            "DELETE FROM {} WHERE {}",
            queue.table(),
            queue.scope()
        ))
        .await?;
        let n = c.affected_rows();
        c.exec_drop(
            "UPDATE ~.pull_depths SET events = 0, bytes = 0 WHERE queue_id = ?",
            (queue.id,),
        )
        .await?;
        Ok(n)
    }

    async fn pull_queues(&self) -> Result<Vec<PullQueue>, StoreError> {
        let mut c = self.pool().await?.get().await?;
        let rows: Vec<(i64, String, String, String)> = c
            .exec(
                "SELECT id, layout, scene_id, node_id FROM ~.pull_queues WHERE store = ? ORDER BY id",
                (&self.name,),
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|(id, layout, scene, node)| PullQueue {
                place: PullPlace {
                    id,
                    per_queue: layout == "per_queue",
                },
                scene,
                node,
            })
            .collect())
    }

    async fn drop_pull(&self, queues: &[PullPlace]) -> Result<u64, StoreError> {
        let mut c = self.pool().await?.get().await?;
        let mut n = 0;
        for place in queues {
            if place.per_queue {
                // The row first: a table no row names is dropped by `init`
                // if this stops halfway.
                c.exec_drop(
                    "DELETE FROM ~.pull_queues WHERE store = ? AND id = ?",
                    (&self.name, place.id),
                )
                .await?;
                forget(&mut c, place.id).await?;
                let table = place.table();
                let exists: Option<i64> = c
                    .exec_first(
                        "SELECT 1 FROM information_schema.tables \
                         WHERE table_schema = '~schema~' AND table_name = ?",
                        (place.table_name(),),
                    )
                    .await?;
                if exists.is_some() {
                    let rows: Option<i64> = c
                        .query_first(format!("SELECT COUNT(*) FROM {table}"))
                        .await?;
                    n += u64::try_from(rows.unwrap_or(0)).unwrap_or(0);
                    c.query_drop(format!("DROP TABLE IF EXISTS {table}"))
                        .await?;
                }
            } else {
                let mut tx = flwrs_core::mysql::begin(&mut c).await?;
                tx.exec_drop("DELETE FROM ~.pull_events WHERE queue_id = ?", (place.id,))
                    .await?;
                n += tx.affected_rows();
                tx.exec_drop(
                    "DELETE FROM ~.pull_queues WHERE store = ? AND id = ?",
                    (&self.name, place.id),
                )
                .await?;
                forget(&mut tx, place.id).await?;
                tx.commit().await?;
            }
        }
        Ok(n)
    }
}

/// A queue's fences and readers go with it.
async fn forget(c: &mut impl Queryable, id: i64) -> Result<(), StoreError> {
    c.exec_drop("DELETE FROM ~.pull_fences WHERE queue_id = ?", (id,))
        .await?;
    c.exec_drop("DELETE FROM ~.pull_readers WHERE queue_id = ?", (id,))
        .await?;
    c.exec_drop("DELETE FROM ~.pull_depths WHERE queue_id = ?", (id,))
        .await?;
    Ok(())
}

/// A row as read.
fn leased(seq: i64, size: i64, header: Vec<u8>, body: Vec<u8>, attempt: i64, part: i64) -> Leased {
    let mut event = decode(&header, body);
    if let Some(e) = &mut event {
        e.attempt = u32::try_from(attempt).unwrap_or(1);
    }
    Leased {
        seq,
        size: usize::try_from(size).unwrap_or(0),
        part: u32::try_from(part).unwrap_or(0),
        event,
    }
}
