//! A node's state tables in Postgres (feature `state-postgres`), on a
//! tokio-postgres client the caller holds. Tables are named with their
//! schema, so the connection's `search_path` doesn't matter; keys are
//! `COLLATE "C"`, so they sort by their bytes.

use super::{Commit, Committed, Fence, Page, Rules, Tables, Usage, entry_size, plan, trim_below};
use std::collections::HashMap;
use tokio_postgres::{Client, Error};

struct Names {
    schema: String,
    state: String,
    outbox: String,
    meta: String,
    fences: String,
    prefix: String,
}

fn names(t: &Tables) -> Names {
    let p = &t.prefix;
    let schema = format!("\"{}\"", t.schema.as_deref().unwrap_or("public"));
    Names {
        state: format!("{schema}.\"{p}_state\""),
        outbox: format!("{schema}.\"{p}_outbox\""),
        meta: format!("{schema}.\"{p}_meta\""),
        fences: format!("{schema}.\"{p}_fences\""),
        schema,
        prefix: p.clone(),
    }
}

/// Whether `schema` exists.
pub async fn schema_exists(c: &Client, schema: &str) -> Result<bool, Error> {
    Ok(
        c.query_opt("SELECT 1 FROM pg_namespace WHERE nspname = $1", &[&schema])
            .await?
            .is_some(),
    )
}

/// Makes the node's tables when missing, and the schema with
/// `create_schema` (else a missing one fails). Several processes may do it
/// at once: an advisory lock takes them in turn.
pub async fn ensure(
    c: &mut Client,
    t: &Tables,
    create_schema: bool,
    scene: &str,
    node: &str,
) -> Result<(), Error> {
    let Names {
        schema,
        state,
        outbox,
        meta,
        fences,
        prefix,
    } = names(t);
    let tx = c.transaction().await?;
    let lock = format!("flwrs-state:{schema}.{prefix}");
    tx.execute(
        "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
        &[&lock],
    )
    .await?;
    let make_schema = if create_schema {
        format!("CREATE SCHEMA IF NOT EXISTS {schema};")
    } else {
        String::new()
    };
    tx.batch_execute(&format!(
        "{make_schema}
        CREATE TABLE IF NOT EXISTS {state} (
            key         TEXT COLLATE \"C\" NOT NULL PRIMARY KEY,
            value       BYTEA  NOT NULL,
            expire_time BIGINT
        );
        CREATE INDEX IF NOT EXISTS \"{prefix}_state__expire_idx\" ON {state} (expire_time)
            WHERE expire_time IS NOT NULL;
        CREATE TABLE IF NOT EXISTS {outbox} (
            id          TEXT   NOT NULL PRIMARY KEY,
            data        BYTEA  NOT NULL,
            seq         BIGINT NOT NULL,
            create_time BIGINT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS \"{prefix}_outbox__seq_idx\" ON {outbox} (seq);
        CREATE TABLE IF NOT EXISTS {meta} (
            one        SMALLINT NOT NULL PRIMARY KEY CHECK (one = 1),
            scene_id   TEXT     NOT NULL,
            node_id    TEXT     NOT NULL,
            keys       BIGINT   NOT NULL DEFAULT 0,
            bytes      BIGINT   NOT NULL DEFAULT 0,
            outbox_seq BIGINT   NOT NULL DEFAULT 0,
            epoch      BIGINT   NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS {fences} (
            slot  INTEGER NOT NULL PRIMARY KEY,
            epoch BIGINT  NOT NULL
        );"
    ))
    .await?;
    tx.execute(
        &format!(
            "INSERT INTO {meta} (one, scene_id, node_id) VALUES (1, $1, $2) ON CONFLICT DO NOTHING"
        ),
        &[&scene, &node],
    )
    .await?;
    tx.commit().await
}

/// Raises the fence to `epoch`; the epoch it stands at afterwards.
pub async fn claim(c: &Client, t: &Tables, epoch: i64) -> Result<i64, Error> {
    let meta = names(t).meta;
    Ok(c.query_one(
        &format!("UPDATE {meta} SET epoch = GREATEST(epoch, $1) RETURNING epoch"),
        &[&epoch],
    )
    .await?
    .get(0))
}

/// Raises the fences of `slots` to their epochs; the epochs they stand at
/// afterwards (each slot's own, or a higher one).
pub async fn claim_slots(
    c: &Client,
    t: &Tables,
    slots: &[(u32, i64)],
) -> Result<Vec<(u32, i64)>, Error> {
    let fences = names(t).fences;
    let numbers: Vec<i32> = slots.iter().map(|(s, _)| *s as i32).collect();
    let epochs: Vec<i64> = slots.iter().map(|(_, e)| *e).collect();
    Ok(c.query(
        &format!(
            "INSERT INTO {fences} (slot, epoch) SELECT * FROM unnest($1::int[], $2::bigint[]) \
                 ON CONFLICT (slot) DO UPDATE SET epoch = GREATEST({fences}.epoch, EXCLUDED.epoch) \
                 RETURNING slot, epoch"
        ),
        &[&numbers, &epochs],
    )
    .await?
    .iter()
    .map(|r| (r.get::<_, i32>(0) as u32, r.get(1)))
    .collect())
}

/// The unexpired values of `keys` (absent ones left out), in their order.
pub async fn get(
    c: &Client,
    t: &Tables,
    keys: &[String],
    now: i64,
) -> Result<Vec<(String, Vec<u8>)>, Error> {
    let state = names(t).state;
    let rows = c
        .query(
            &format!(
                "SELECT key, value FROM {state} WHERE key = ANY($1) \
                 AND (expire_time IS NULL OR expire_time > $2)"
            ),
            &[&keys, &now],
        )
        .await?;
    let mut found: HashMap<String, Vec<u8>> =
        rows.into_iter().map(|r| (r.get(0), r.get(1))).collect();
    Ok(keys
        .iter()
        .filter_map(|k| found.remove(k).map(|v| (k.clone(), v)))
        .collect())
}

/// Unexpired entries with `from <= key < to` (`to` empty: no bound), in key
/// order, at most `limit`.
pub async fn scan(
    c: &Client,
    t: &Tables,
    from: &str,
    to: &str,
    limit: u32,
    now: i64,
) -> Result<Page, Error> {
    let state = names(t).state;
    let rows = c
        .query(
            &format!(
                "SELECT key, value FROM {state} WHERE key >= $1 AND ($2 = '' OR key < $2) \
                 AND (expire_time IS NULL OR expire_time > $3) ORDER BY key LIMIT $4"
            ),
            &[&from, &to, &now, &(limit as i64 + 1)],
        )
        .await?;
    let mut entries: Vec<(String, Vec<u8>)> =
        rows.into_iter().map(|r| (r.get(0), r.get(1))).collect();
    let more = entries.len() > limit as usize;
    entries.truncate(limit as usize);
    Ok((entries, more))
}

/// The data recorded under outbox id `id` at or after `oldest`.
pub async fn outbox(
    c: &Client,
    t: &Tables,
    id: &str,
    oldest: i64,
) -> Result<Option<Vec<u8>>, Error> {
    let outbox = names(t).outbox;
    Ok(c.query_opt(
        &format!("SELECT data FROM {outbox} WHERE id = $1 AND create_time >= $2"),
        &[&id, &oldest],
    )
    .await?
    .map(|r| r.get(0)))
}

/// Applies `commit` at once, or nothing; with `fence`, only while the fence
/// stands at it.
pub async fn commit(
    c: &mut Client,
    t: &Tables,
    fence: Option<Fence>,
    commit: &Commit,
    rules: &Rules,
    now: i64,
) -> Result<Committed, Error> {
    let Names {
        state,
        outbox,
        meta,
        fences,
        ..
    } = names(t);
    let tx = c.transaction().await?;
    // Locks the node's row: its commits (and sweeps) go one at a time.
    let row = tx
        .query_one(
            &format!("SELECT keys, bytes, outbox_seq, epoch FROM {meta} FOR UPDATE"),
            &[],
        )
        .await?;
    let (keys, bytes, seq, epoch): (i64, i64, i64, i64) =
        (row.get(0), row.get(1), row.get(2), row.get(3));
    match fence {
        Some(Fence::Node(ours)) if ours != epoch => {
            return Ok(Committed::Fenced { theirs: epoch });
        }
        Some(Fence::Slot { slot, epoch: ours }) => {
            // In share mode: a claim of the slot waits for this commit.
            let theirs: i64 = tx
                .query_opt(
                    &format!("SELECT epoch FROM {fences} WHERE slot = $1 FOR SHARE"),
                    &[&(slot as i32)],
                )
                .await?
                .map_or(0, |r| r.get(0));
            if ours != theirs {
                return Ok(Committed::Fenced { theirs });
            }
        }
        _ => {}
    }
    if let Some((id, _)) = &commit.outbox
        && let Some(row) = tx
            .query_opt(&format!("SELECT data FROM {outbox} WHERE id = $1"), &[id])
            .await?
    {
        return Ok(Committed::AlreadyApplied(row.get(0)));
    }
    let changed: Vec<&String> = commit.changes.keys().collect();
    let old: HashMap<String, u64> = tx
        .query(
            &format!("SELECT key, octet_length(value) FROM {state} WHERE key = ANY($1)"),
            &[&changed],
        )
        .await?
        .into_iter()
        .map(|r| {
            let key: String = r.get(0);
            let len: i32 = r.get(1);
            let size = entry_size(&key, len as usize);
            (key, size)
        })
        .collect();
    let usage = Usage {
        keys: keys as u64,
        bytes: bytes as u64,
    };
    let after = match plan(usage, &old, commit, rules.limits) {
        Ok(after) => after,
        Err(broken) => return Ok(Committed::Refused(broken)),
    };
    let (mut put_keys, mut put_values, mut put_expiry, mut deleted) =
        (vec![], vec![], vec![], vec![]);
    for (k, change) in &commit.changes {
        match change {
            Some((value, expiry)) => {
                put_keys.push(k.as_str());
                put_values.push(value.as_slice());
                put_expiry.push(*expiry);
            }
            None => deleted.push(k.as_str()),
        }
    }
    if !deleted.is_empty() {
        tx.execute(
            &format!("DELETE FROM {state} WHERE key = ANY($1)"),
            &[&deleted],
        )
        .await?;
    }
    if !put_keys.is_empty() {
        tx.execute(
            &format!(
                "INSERT INTO {state} (key, value, expire_time) \
                 SELECT k, v, e FROM unnest($1::text[], $2::bytea[], $3::bigint[]) AS t(k, v, e) \
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, expire_time = EXCLUDED.expire_time"
            ),
            &[&put_keys, &put_values, &put_expiry],
        )
        .await?;
    }
    let mut seq = seq;
    if let Some((id, data)) = &commit.outbox {
        seq += 1;
        tx.execute(
            &format!("INSERT INTO {outbox} (id, data, seq, create_time) VALUES ($1, $2, $3, $4)"),
            &[id, data, &seq, &now],
        )
        .await?;
        tx.execute(
            &format!("DELETE FROM {outbox} WHERE seq <= $1 OR create_time < $2"),
            &[&trim_below(seq, rules.outbox_window), &rules.outbox_oldest],
        )
        .await?;
    }
    tx.execute(
        &format!("UPDATE {meta} SET keys = $1, bytes = $2, outbox_seq = $3"),
        &[&(after.keys as i64), &(after.bytes as i64), &seq],
    )
    .await?;
    tx.commit().await?;
    Ok(Committed::Applied(after))
}

/// Drops the keys expired by `now`; how many.
pub async fn sweep(c: &mut Client, t: &Tables, now: i64) -> Result<u64, Error> {
    let Names { state, meta, .. } = names(t);
    let tx = c.transaction().await?;
    tx.execute(&format!("SELECT 1 FROM {meta} FOR UPDATE"), &[])
        .await?;
    let row = tx
        .query_one(
            &format!(
                "WITH gone AS (DELETE FROM {state} WHERE expire_time <= $1 \
                   RETURNING octet_length(key) + octet_length(value) AS size) \
                 SELECT count(*), coalesce(sum(size), 0)::bigint FROM gone"
            ),
            &[&now],
        )
        .await?;
    let (n, b): (i64, i64) = (row.get(0), row.get(1));
    if n > 0 {
        tx.execute(
            &format!(
                "UPDATE {meta} SET keys = GREATEST(keys - $1, 0), bytes = GREATEST(bytes - $2, 0)"
            ),
            &[&n, &b],
        )
        .await?;
    }
    tx.commit().await?;
    Ok(n as u64)
}

/// Drops the node's tables.
pub async fn drop(c: &Client, t: &Tables) -> Result<(), Error> {
    let Names {
        state,
        outbox,
        meta,
        fences,
        ..
    } = names(t);
    c.batch_execute(&format!(
        "DROP TABLE IF EXISTS {state}; DROP TABLE IF EXISTS {outbox}; DROP TABLE IF EXISTS {meta}; \
         DROP TABLE IF EXISTS {fences};"
    ))
    .await
}
