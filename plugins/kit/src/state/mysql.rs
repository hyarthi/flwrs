//! A node's state tables in MySQL / MariaDB (feature `state-mysql`), on a
//! mysql_async connection the caller holds. The schema is a database;
//! names are quoted with backticks (whatever the session's `sql_mode`);
//! keys and outbox ids are `VARBINARY`, so they sort and compare by their
//! bytes.

use super::{Commit, Committed, Fence, Page, Rules, Tables, Usage, entry_size, plan, trim_below};
use mysql_async::prelude::Queryable;
use mysql_async::{Conn, Error, TxOpts, Value};
use std::collections::HashMap;

struct Names {
    database: String,
    state: String,
    outbox: String,
    meta: String,
    fences: String,
}

fn names(t: &Tables) -> Names {
    let p = &t.prefix;
    let database = format!("`{}`", t.schema.as_deref().unwrap_or("flwrs_state"));
    Names {
        state: format!("{database}.`{p}_state`"),
        outbox: format!("{database}.`{p}_outbox`"),
        meta: format!("{database}.`{p}_meta`"),
        fences: format!("{database}.`{p}_fences`"),
        database,
    }
}

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// `?, ?, …` for `n` values.
fn marks(n: usize) -> String {
    vec!["?"; n].join(", ")
}

/// Whether the database `schema` exists.
pub async fn schema_exists(c: &mut Conn, schema: &str) -> Result<bool, Error> {
    Ok(c.exec_first::<u8, _, _>(
        "SELECT 1 FROM information_schema.schemata WHERE schema_name = ?",
        (schema,),
    )
    .await?
    .is_some())
}

/// Makes the node's tables when missing, and the database with
/// `create_schema` (else a missing one fails).
pub async fn ensure(
    c: &mut Conn,
    t: &Tables,
    create_schema: bool,
    scene: &str,
    node: &str,
) -> Result<(), Error> {
    let Names {
        database,
        state,
        outbox,
        meta,
        fences,
    } = names(t);
    if create_schema {
        c.query_drop(format!(
            "CREATE DATABASE IF NOT EXISTS {database} CHARACTER SET utf8mb4 COLLATE utf8mb4_bin"
        ))
        .await?;
    }
    c.query_drop(format!(
        "CREATE TABLE IF NOT EXISTS {state} (
            `key`       VARBINARY(1024) NOT NULL PRIMARY KEY,
            `value`     LONGBLOB        NOT NULL,
            expire_time BIGINT,
            INDEX expire_idx (expire_time)
        ) ENGINE = InnoDB"
    ))
    .await?;
    c.query_drop(format!(
        "CREATE TABLE IF NOT EXISTS {outbox} (
            id          VARBINARY(512) NOT NULL PRIMARY KEY,
            `data`      LONGBLOB       NOT NULL,
            seq         BIGINT         NOT NULL,
            create_time BIGINT         NOT NULL,
            INDEX seq_idx (seq)
        ) ENGINE = InnoDB"
    ))
    .await?;
    c.query_drop(format!(
        "CREATE TABLE IF NOT EXISTS {meta} (
            one        SMALLINT     NOT NULL PRIMARY KEY,
            scene_id   VARCHAR(255) NOT NULL,
            node_id    VARCHAR(255) NOT NULL,
            `keys`     BIGINT       NOT NULL DEFAULT 0,
            bytes      BIGINT       NOT NULL DEFAULT 0,
            outbox_seq BIGINT       NOT NULL DEFAULT 0,
            epoch      BIGINT       NOT NULL DEFAULT 0
        ) ENGINE = InnoDB"
    ))
    .await?;
    c.query_drop(format!(
        "CREATE TABLE IF NOT EXISTS {fences} (
            slot  INT    NOT NULL PRIMARY KEY,
            epoch BIGINT NOT NULL
        ) ENGINE = InnoDB"
    ))
    .await?;
    c.exec_drop(
        format!("INSERT IGNORE INTO {meta} (one, scene_id, node_id) VALUES (1, ?, ?)"),
        (scene, node),
    )
    .await
}

/// Raises the fences of `slots` to their epochs; the epochs they stand at
/// afterwards.
pub async fn claim_slots(
    c: &mut Conn,
    t: &Tables,
    slots: &[(u32, i64)],
) -> Result<Vec<(u32, i64)>, Error> {
    if slots.is_empty() {
        return Ok(vec![]);
    }
    let fences = names(t).fences;
    let mut tx = c.start_transaction(TxOpts::default()).await?;
    let mut params: Vec<Value> = vec![];
    for (slot, epoch) in slots {
        params.extend([Value::from(*slot), Value::from(*epoch)]);
    }
    tx.exec_drop(
        format!(
            "INSERT INTO {fences} (slot, epoch) VALUES {} \
             ON DUPLICATE KEY UPDATE epoch = GREATEST(epoch, VALUES(epoch))",
            vec!["(?, ?)"; slots.len()].join(", ")
        ),
        params,
    )
    .await?;
    let numbers: Vec<Value> = slots.iter().map(|(s, _)| Value::from(*s)).collect();
    let now: Vec<(u32, i64)> = tx
        .exec(
            format!(
                "SELECT slot, epoch FROM {fences} WHERE slot IN ({})",
                marks(slots.len())
            ),
            numbers,
        )
        .await?;
    tx.commit().await?;
    Ok(now)
}

/// Raises the fence to `epoch`; the epoch it stands at afterwards.
pub async fn claim(c: &mut Conn, t: &Tables, epoch: i64) -> Result<i64, Error> {
    let meta = names(t).meta;
    let mut tx = c.start_transaction(TxOpts::default()).await?;
    tx.exec_drop(
        format!("UPDATE {meta} SET epoch = GREATEST(epoch, ?)"),
        (epoch,),
    )
    .await?;
    let now: i64 = tx
        .query_first(format!("SELECT epoch FROM {meta}"))
        .await?
        .unwrap_or(0);
    tx.commit().await?;
    Ok(now)
}

/// The unexpired values of `keys` (absent ones left out), in their order.
pub async fn get(
    c: &mut Conn,
    t: &Tables,
    keys: &[String],
    now: i64,
) -> Result<Vec<(String, Vec<u8>)>, Error> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let state = names(t).state;
    let mut params: Vec<Value> = keys.iter().map(|k| Value::from(k.as_bytes())).collect();
    params.push(now.into());
    let rows: Vec<(Vec<u8>, Vec<u8>)> = c
        .exec(
            format!(
                "SELECT `key`, `value` FROM {state} WHERE `key` IN ({}) \
                 AND (expire_time IS NULL OR expire_time > ?)",
                marks(keys.len())
            ),
            params,
        )
        .await?;
    let mut found: HashMap<String, Vec<u8>> = rows.into_iter().map(|(k, v)| (text(k), v)).collect();
    Ok(keys
        .iter()
        .filter_map(|k| found.remove(k).map(|v| (k.clone(), v)))
        .collect())
}

/// Unexpired entries with `from <= key < to` (`to` empty: no bound), in key
/// order, at most `limit`.
pub async fn scan(
    c: &mut Conn,
    t: &Tables,
    from: &str,
    to: &str,
    limit: u32,
    now: i64,
) -> Result<Page, Error> {
    let state = names(t).state;
    let rows: Vec<(Vec<u8>, Vec<u8>)> = c
        .exec(
            format!(
                "SELECT `key`, `value` FROM {state} WHERE `key` >= ? AND (? = '' OR `key` < ?) \
                 AND (expire_time IS NULL OR expire_time > ?) ORDER BY `key` LIMIT ?"
            ),
            (
                from.as_bytes(),
                to.as_bytes(),
                to.as_bytes(),
                now,
                limit as i64 + 1,
            ),
        )
        .await?;
    let mut entries: Vec<(String, Vec<u8>)> = rows.into_iter().map(|(k, v)| (text(k), v)).collect();
    let more = entries.len() > limit as usize;
    entries.truncate(limit as usize);
    Ok((entries, more))
}

/// The data recorded under outbox id `id` at or after `oldest`.
pub async fn outbox(
    c: &mut Conn,
    t: &Tables,
    id: &str,
    oldest: i64,
) -> Result<Option<Vec<u8>>, Error> {
    let outbox = names(t).outbox;
    c.exec_first(
        format!("SELECT `data` FROM {outbox} WHERE id = ? AND create_time >= ?"),
        (id.as_bytes(), oldest),
    )
    .await
}

/// Applies `commit` at once, or nothing; with `fence`, only while the fence
/// stands at it.
pub async fn commit(
    c: &mut Conn,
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
    let mut tx = c.start_transaction(TxOpts::default()).await?;
    // Locks the node's row: its commits (and sweeps) go one at a time.
    let (keys, bytes, seq, epoch): (i64, i64, i64, i64) = tx
        .query_first(format!(
            "SELECT `keys`, bytes, outbox_seq, epoch FROM {meta} FOR UPDATE"
        ))
        .await?
        .unwrap_or_default();
    match fence {
        Some(Fence::Node(ours)) if ours != epoch => {
            return Ok(Committed::Fenced { theirs: epoch });
        }
        Some(Fence::Slot { slot, epoch: ours }) => {
            // In share mode: a claim of the slot waits for this commit.
            let theirs: i64 = tx
                .exec_first(
                    format!("SELECT epoch FROM {fences} WHERE slot = ? LOCK IN SHARE MODE"),
                    (slot,),
                )
                .await?
                .unwrap_or(0);
            if ours != theirs {
                return Ok(Committed::Fenced { theirs });
            }
        }
        _ => {}
    }
    if let Some((id, _)) = &commit.outbox
        && let Some(data) = tx
            .exec_first::<Vec<u8>, _, _>(
                format!("SELECT `data` FROM {outbox} WHERE id = ?"),
                (id.as_bytes(),),
            )
            .await?
    {
        return Ok(Committed::AlreadyApplied(data));
    }
    let mut old = HashMap::new();
    if !commit.changes.is_empty() {
        let params: Vec<Value> = commit
            .changes
            .keys()
            .map(|k| Value::from(k.as_bytes()))
            .collect();
        let rows: Vec<(Vec<u8>, i64)> = tx
            .exec(
                format!(
                    "SELECT `key`, length(`value`) FROM {state} WHERE `key` IN ({})",
                    marks(params.len())
                ),
                params,
            )
            .await?;
        for (key, len) in rows {
            let key = text(key);
            let size = entry_size(&key, len as usize);
            old.insert(key, size);
        }
    }
    let usage = Usage {
        keys: keys as u64,
        bytes: bytes as u64,
    };
    let after = match plan(usage, &old, commit, rules.limits) {
        Ok(after) => after,
        Err(broken) => return Ok(Committed::Refused(broken)),
    };
    let deleted: Vec<Value> = commit
        .changes
        .iter()
        .filter(|(_, c)| c.is_none())
        .map(|(k, _)| Value::from(k.as_bytes()))
        .collect();
    if !deleted.is_empty() {
        tx.exec_drop(
            format!(
                "DELETE FROM {state} WHERE `key` IN ({})",
                marks(deleted.len())
            ),
            deleted,
        )
        .await?;
    }
    // Upserts in statements of at most 4 MiB of values.
    let mut batch: Vec<Value> = Vec::new();
    let (mut rows, mut size) = (0usize, 0usize);
    let puts: Vec<(&String, &Vec<u8>, &Option<i64>)> = commit
        .changes
        .iter()
        .filter_map(|(k, c)| c.as_ref().map(|(v, e)| (k, v, e)))
        .collect();
    for (i, (k, v, e)) in puts.iter().enumerate() {
        batch.push(Value::from(k.as_bytes()));
        batch.push(Value::from(v.as_slice()));
        batch.push(Value::from(**e));
        rows += 1;
        size += k.len() + v.len();
        if size >= 4 * 1024 * 1024 || i + 1 == puts.len() {
            tx.exec_drop(
                format!(
                    "INSERT INTO {state} (`key`, `value`, expire_time) VALUES {} \
                     ON DUPLICATE KEY UPDATE `value` = VALUES(`value`), expire_time = VALUES(expire_time)",
                    vec!["(?, ?, ?)"; rows].join(", ")
                ),
                std::mem::take(&mut batch),
            )
            .await?;
            (rows, size) = (0, 0);
        }
    }
    let mut seq = seq;
    if let Some((id, data)) = &commit.outbox {
        seq += 1;
        tx.exec_drop(
            format!("INSERT INTO {outbox} (id, `data`, seq, create_time) VALUES (?, ?, ?, ?)"),
            (id.as_bytes(), data.as_slice(), seq, now),
        )
        .await?;
        tx.exec_drop(
            format!("DELETE FROM {outbox} WHERE seq <= ? OR create_time < ?"),
            (trim_below(seq, rules.outbox_window), rules.outbox_oldest),
        )
        .await?;
    }
    tx.exec_drop(
        format!("UPDATE {meta} SET `keys` = ?, bytes = ?, outbox_seq = ?"),
        (after.keys as i64, after.bytes as i64, seq),
    )
    .await?;
    tx.commit().await?;
    Ok(Committed::Applied(after))
}

/// Drops the keys expired by `now`; how many.
pub async fn sweep(c: &mut Conn, t: &Tables, now: i64) -> Result<u64, Error> {
    let Names { state, meta, .. } = names(t);
    let mut tx = c.start_transaction(TxOpts::default()).await?;
    tx.query_drop(format!("SELECT 1 FROM {meta} FOR UPDATE"))
        .await?;
    let (n, b): (i64, i64) = tx
        .exec_first(
            format!(
                "SELECT count(*), CAST(coalesce(sum(length(`key`) + length(`value`)), 0) AS SIGNED) \
                 FROM {state} WHERE expire_time <= ?"
            ),
            (now,),
        )
        .await?
        .unwrap_or_default();
    if n > 0 {
        tx.exec_drop(
            format!("DELETE FROM {state} WHERE expire_time <= ?"),
            (now,),
        )
        .await?;
        tx.exec_drop(
            format!(
                "UPDATE {meta} SET `keys` = GREATEST(`keys` - ?, 0), bytes = GREATEST(bytes - ?, 0)"
            ),
            (n, b),
        )
        .await?;
    }
    tx.commit().await?;
    Ok(n as u64)
}

/// Drops the node's tables.
pub async fn drop(c: &mut Conn, t: &Tables) -> Result<(), Error> {
    let Names {
        state,
        outbox,
        meta,
        fences,
        ..
    } = names(t);
    c.query_drop(format!(
        "DROP TABLE IF EXISTS {state}, {outbox}, {meta}, {fences}"
    ))
    .await
}
