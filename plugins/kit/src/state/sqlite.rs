//! A node's state tables in SQLite (feature `state-sqlite`), on a rusqlite
//! connection the caller holds (one writer at a time: commits are
//! `BEGIN IMMEDIATE` transactions).

use super::{Commit, Committed, Fence, Page, Rules, Tables, Usage, entry_size, plan, trim_below};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::collections::HashMap;

struct Names {
    state: String,
    outbox: String,
    meta: String,
    fences: String,
    prefix: String,
}

fn names(t: &Tables) -> Names {
    let p = &t.prefix;
    Names {
        state: format!("\"{p}_state\""),
        outbox: format!("\"{p}_outbox\""),
        meta: format!("\"{p}_meta\""),
        fences: format!("\"{p}_fences\""),
        prefix: p.clone(),
    }
}

/// Makes the node's tables when missing (`scene` / `node` recorded in its
/// meta row, for people).
pub fn ensure(c: &mut Connection, t: &Tables, scene: &str, node: &str) -> rusqlite::Result<()> {
    let Names {
        state,
        outbox,
        meta,
        fences,
        prefix,
    } = names(t);
    let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {state} (
            key         TEXT    NOT NULL PRIMARY KEY,
            value       BLOB    NOT NULL,
            expire_time INTEGER
        ) WITHOUT ROWID;
        CREATE INDEX IF NOT EXISTS \"{prefix}_state__expire_idx\" ON {state} (expire_time)
            WHERE expire_time IS NOT NULL;
        CREATE TABLE IF NOT EXISTS {outbox} (
            id          TEXT    NOT NULL PRIMARY KEY,
            data        BLOB    NOT NULL,
            seq         INTEGER NOT NULL,
            create_time INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS \"{prefix}_outbox__seq_idx\" ON {outbox} (seq);
        CREATE TABLE IF NOT EXISTS {meta} (
            one        INTEGER NOT NULL PRIMARY KEY CHECK (one = 1),
            scene_id   TEXT    NOT NULL,
            node_id    TEXT    NOT NULL,
            keys       INTEGER NOT NULL DEFAULT 0,
            bytes      INTEGER NOT NULL DEFAULT 0,
            outbox_seq INTEGER NOT NULL DEFAULT 0,
            epoch      INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS {fences} (
            slot  INTEGER NOT NULL PRIMARY KEY,
            epoch INTEGER NOT NULL
        );"
    ))?;
    tx.execute(
        &format!("INSERT OR IGNORE INTO {meta} (one, scene_id, node_id) VALUES (1, ?1, ?2)"),
        params![scene, node],
    )?;
    tx.commit()
}

/// Raises the fences of `slots` to their epochs; the epochs they stand at
/// afterwards.
pub fn claim_slots(
    c: &mut Connection,
    t: &Tables,
    slots: &[(u32, i64)],
) -> rusqlite::Result<Vec<(u32, i64)>> {
    let fences = names(t).fences;
    let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut now = Vec::with_capacity(slots.len());
    for (slot, epoch) in slots {
        let standing: i64 = tx.query_row(
            &format!(
                "INSERT INTO {fences} (slot, epoch) VALUES (?1, ?2) \
                 ON CONFLICT (slot) DO UPDATE SET epoch = max(epoch, excluded.epoch) RETURNING epoch"
            ),
            params![slot, epoch],
            |r| r.get(0),
        )?;
        now.push((*slot, standing));
    }
    tx.commit()?;
    Ok(now)
}

/// Raises the fence to `epoch`; the epoch it stands at afterwards.
pub fn claim(c: &mut Connection, t: &Tables, epoch: i64) -> rusqlite::Result<i64> {
    let meta = names(t).meta;
    c.query_row(
        &format!("UPDATE {meta} SET epoch = max(epoch, ?1) RETURNING epoch"),
        [epoch],
        |r| r.get(0),
    )
}

/// The unexpired values of `keys` (absent ones left out), in their order.
pub fn get(
    c: &Connection,
    t: &Tables,
    keys: &[String],
    now: i64,
) -> rusqlite::Result<Vec<(String, Vec<u8>)>> {
    let state = names(t).state;
    let mut statement = c.prepare_cached(&format!(
        "SELECT value FROM {state} WHERE key = ?1 AND (expire_time IS NULL OR expire_time > ?2)"
    ))?;
    let mut found = Vec::new();
    for key in keys {
        if let Some(value) = statement
            .query_row(params![key, now], |r| r.get::<_, Vec<u8>>(0))
            .optional()?
        {
            found.push((key.clone(), value));
        }
    }
    Ok(found)
}

/// Unexpired entries with `from <= key < to` (`to` empty: no bound), in key
/// order, at most `limit`.
pub fn scan(
    c: &Connection,
    t: &Tables,
    from: &str,
    to: &str,
    limit: u32,
    now: i64,
) -> rusqlite::Result<Page> {
    let state = names(t).state;
    let mut statement = c.prepare_cached(&format!(
        "SELECT key, value FROM {state} WHERE key >= ?1 AND (?2 = '' OR key < ?2) \
         AND (expire_time IS NULL OR expire_time > ?3) ORDER BY key LIMIT ?4"
    ))?;
    let mut rows: Vec<(String, Vec<u8>)> = statement
        .query_map(params![from, to, now, limit as i64 + 1], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let more = rows.len() > limit as usize;
    rows.truncate(limit as usize);
    Ok((rows, more))
}

/// The data recorded under outbox id `id` at or after `oldest`.
pub fn outbox(
    c: &Connection,
    t: &Tables,
    id: &str,
    oldest: i64,
) -> rusqlite::Result<Option<Vec<u8>>> {
    let outbox = names(t).outbox;
    c.query_row(
        &format!("SELECT data FROM {outbox} WHERE id = ?1 AND create_time >= ?2"),
        params![id, oldest],
        |r| r.get(0),
    )
    .optional()
}

/// Applies `commit` at once, or nothing; with `fence`, only while the fence
/// stands at it.
pub fn commit(
    c: &mut Connection,
    t: &Tables,
    fence: Option<Fence>,
    commit: &Commit,
    rules: &Rules,
    now: i64,
) -> rusqlite::Result<Committed> {
    let Names {
        state,
        outbox,
        meta,
        fences,
        ..
    } = names(t);
    let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (keys, bytes, seq, epoch): (i64, i64, i64, i64) = tx.query_row(
        &format!("SELECT keys, bytes, outbox_seq, epoch FROM {meta}"),
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    match fence {
        Some(Fence::Node(ours)) if ours != epoch => {
            return Ok(Committed::Fenced { theirs: epoch });
        }
        Some(Fence::Slot { slot, epoch: ours }) => {
            let theirs: i64 = tx
                .query_row(
                    &format!("SELECT epoch FROM {fences} WHERE slot = ?1"),
                    [slot],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(0);
            if ours != theirs {
                return Ok(Committed::Fenced { theirs });
            }
        }
        _ => {}
    }
    if let Some((id, _)) = &commit.outbox
        && let Some(data) = tx
            .query_row(
                &format!("SELECT data FROM {outbox} WHERE id = ?1"),
                [id],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .optional()?
    {
        return Ok(Committed::AlreadyApplied(data));
    }
    let mut old = HashMap::new();
    {
        let mut size = tx.prepare_cached(&format!(
            "SELECT length(CAST(value AS BLOB)) FROM {state} WHERE key = ?1"
        ))?;
        for k in commit.changes.keys() {
            if let Some(len) = size.query_row([k], |r| r.get::<_, i64>(0)).optional()? {
                old.insert(k.clone(), entry_size(k, len as usize));
            }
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
    {
        let mut put = tx.prepare_cached(&format!(
            "INSERT INTO {state} (key, value, expire_time) VALUES (?1, ?2, ?3) \
             ON CONFLICT (key) DO UPDATE SET value = excluded.value, expire_time = excluded.expire_time"
        ))?;
        let mut delete = tx.prepare_cached(&format!("DELETE FROM {state} WHERE key = ?1"))?;
        for (k, change) in &commit.changes {
            match change {
                Some((value, expiry)) => {
                    put.execute(params![k, value, expiry])?;
                }
                None => {
                    delete.execute([k])?;
                }
            }
        }
    }
    let mut seq = seq;
    if let Some((id, data)) = &commit.outbox {
        seq += 1;
        tx.execute(
            &format!("INSERT INTO {outbox} (id, data, seq, create_time) VALUES (?1, ?2, ?3, ?4)"),
            params![id, data, seq, now],
        )?;
        tx.execute(
            &format!("DELETE FROM {outbox} WHERE seq <= ?1 OR create_time < ?2"),
            params![trim_below(seq, rules.outbox_window), rules.outbox_oldest],
        )?;
    }
    tx.execute(
        &format!("UPDATE {meta} SET keys = ?1, bytes = ?2, outbox_seq = ?3"),
        params![after.keys as i64, after.bytes as i64, seq],
    )?;
    tx.commit()?;
    Ok(Committed::Applied(after))
}

/// Drops the keys expired by `now`; how many.
pub fn sweep(c: &mut Connection, t: &Tables, now: i64) -> rusqlite::Result<u64> {
    let Names { state, meta, .. } = names(t);
    let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (n, b): (i64, i64) = tx.query_row(
        &format!(
            "SELECT count(*), coalesce(sum(length(CAST(key AS BLOB)) + length(CAST(value AS BLOB))), 0) \
             FROM {state} WHERE expire_time <= ?1"
        ),
        [now],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if n > 0 {
        tx.execute(
            &format!("DELETE FROM {state} WHERE expire_time <= ?1"),
            [now],
        )?;
        tx.execute(
            &format!("UPDATE {meta} SET keys = max(keys - ?1, 0), bytes = max(bytes - ?2, 0)"),
            params![n, b],
        )?;
    }
    tx.commit()?;
    Ok(n as u64)
}

/// Drops the node's tables.
pub fn drop(c: &mut Connection, t: &Tables) -> rusqlite::Result<()> {
    let Names {
        state,
        outbox,
        meta,
        fences,
        ..
    } = names(t);
    c.execute_batch(&format!(
        "DROP TABLE IF EXISTS {state}; DROP TABLE IF EXISTS {outbox}; DROP TABLE IF EXISTS {meta}; \
         DROP TABLE IF EXISTS {fences};"
    ))
}
