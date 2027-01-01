//! Node queues in MySQL / MariaDB (feature `mysql`), in the database
//! `[director] queue_schema` names (default `flwrs_queues`) on the store's
//! server.
//!
//! As in Postgres (`store_postgres.rs`): a registry, `queues`, has a row per
//! opened queue (store, scene, node, durability, layout), and its events are
//! kept by `[director] queue_tables`: `per_queue` (a table of its own,
//! `queue_<registry id>`, with a `COMMENT` naming it) or `shared` (two
//! tables, `durable_events` and `spill_events`, keyed by `(queue_id, seq)`;
//! [`SHARED_TABLES`] for a user that may not create tables). Seqs come from
//! one counter (`queue_seq`, a range taken per batch outside the batch's
//! transaction), so they increase within a queue across truncates and
//! merges. Every operation is scoped by store name.
//!
//! MySQL's DDL commits on its own, so a queue's table and its registry row
//! aren't made or dropped atomically: the row is written first and the table
//! made with `IF NOT EXISTS` (again when adopted), and on removal the row
//! goes first; tables no row names are dropped by `init`. MySQL has no
//! unlogged tables: spill queues are written like durable ones.
//!
//! Fencing ([`Fence`], cluster mode) as in Postgres, with `slot_fences` (a
//! row per scene and slot; rows carry their slot) and the registry's
//! `owner`: a raise is its own transaction, committed before the open, the
//! scene's preparation or a takeover goes on; writes read their slots'
//! fences `LOCK IN SHARE MODE` in their transaction. Fenced per-queue tables aren't truncated when
//! emptied (a truncate commits on its own, so the fence couldn't hold it).

use super::codec::{decode, encode_header};
use super::dedup::KeyId;
use super::index::{LIST_CHUNK, Listing};
use super::store::{
    Adopted, Durability, Fence, Fencing, LiveQueues, Opened, QueueBackend, QueueId, QueueStore,
    Row, Stored, StoredQueue, claimed, fenced, standing, write_slots,
};
use crate::modules::director::config::QueueTables;
use crate::modules::hub::wire::DataEvent;
use async_trait::async_trait;
use flwrs_core::mysql::Conn;
use flwrs_core::mysql::Pool;
use flwrs_core::mysql::Queryable;
use flwrs_core::mysql::mysql_async::Value;
use flwrs_core::store::{MysqlStore, StoreError};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::OnceCell;

/// The registry and the seq counter, whatever the layout.
const REGISTRY: [&str; 9] = [
    "CREATE TABLE IF NOT EXISTS ~.dedup_keys (
        store     VARCHAR(255)  NOT NULL,
        scene_id  VARCHAR(128)  NOT NULL,
        node_id   VARCHAR(128)  NOT NULL,
        dedup_key VARBINARY(16) NOT NULL,
        seen_time BIGINT        NOT NULL,
        PRIMARY KEY (store, scene_id, node_id, dedup_key),
        KEY dedup_keys__seen_time_idx (store, scene_id, node_id, seen_time)
    ) ENGINE = InnoDB",
    "CREATE TABLE IF NOT EXISTS ~.queues (
        id       BIGINT       NOT NULL AUTO_INCREMENT PRIMARY KEY,
        store    VARCHAR(255) NOT NULL,
        scene_id VARCHAR(255) NOT NULL,
        node_id  VARCHAR(255) NOT NULL,
        durable  BOOLEAN      NOT NULL,
        layout   VARCHAR(16)  NOT NULL CHECK (layout IN ('shared', 'per_queue')),
        owner    VARCHAR(255) NULL,
        KEY queues__node_idx (store, scene_id, node_id)
    ) ENGINE = InnoDB",
    "CREATE TABLE IF NOT EXISTS ~.queue_seq (
        id     TINYINT NOT NULL PRIMARY KEY,
        next   BIGINT  NOT NULL
    ) ENGINE = InnoDB",
    "INSERT IGNORE INTO ~.queue_seq (id, next) VALUES (1, 0)",
    "CREATE TABLE IF NOT EXISTS ~.pull_queues (
        id       BIGINT       NOT NULL AUTO_INCREMENT PRIMARY KEY,
        store    VARCHAR(255) NOT NULL,
        scene_id VARCHAR(255) NOT NULL,
        node_id  VARCHAR(255) NOT NULL,
        layout   VARCHAR(16)  NOT NULL CHECK (layout IN ('shared', 'per_queue')),
        UNIQUE KEY pull_queues__node_idx (store, scene_id, node_id)
    ) ENGINE = InnoDB",
    "CREATE TABLE IF NOT EXISTS ~.pull_fences (
        queue_id BIGINT NOT NULL,
        part     INT    NOT NULL,
        epoch    BIGINT NOT NULL,
        PRIMARY KEY (queue_id, part)
    ) ENGINE = InnoDB",
    "CREATE TABLE IF NOT EXISTS ~.pull_readers (
        queue_id BIGINT       NOT NULL,
        reader      VARCHAR(255) NOT NULL,
        seq         BIGINT       NOT NULL,
        update_time DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
        PRIMARY KEY (queue_id, reader)
    ) ENGINE = InnoDB",
    "CREATE TABLE IF NOT EXISTS ~.pull_depths (
        queue_id   BIGINT      NOT NULL PRIMARY KEY,
        events     BIGINT      NOT NULL DEFAULT 0,
        bytes      BIGINT      NOT NULL DEFAULT 0,
        count_time DATETIME(6) NOT NULL DEFAULT '1970-01-01 00:00:01'
    ) ENGINE = InnoDB",
    "CREATE TABLE IF NOT EXISTS ~.slot_fences (
        store    VARCHAR(255) NOT NULL,
        scene_id VARCHAR(255) NOT NULL,
        slot     INT          NOT NULL,
        epoch    BIGINT       NOT NULL,
        PRIMARY KEY (store, scene_id, slot)
    ) ENGINE = InnoDB",
];

/// Columns added since the tables were first made: (table, column, its
/// definition), added by `init` where missing.
const ADDED_COLUMNS: [(&str, &str, &str); 3] = [
    ("queues", "owner", "VARCHAR(255) NULL"),
    ("durable_events", "slot", "INT NOT NULL DEFAULT 0"),
    ("spill_events", "slot", "INT NOT NULL DEFAULT 0"),
];

/// The shared layout's tables: what a user without the right to create
/// tables needs made for it beforehand (with [`REGISTRY`]).
pub(crate) const SHARED_TABLES: [&str; 3] = [
    "CREATE TABLE IF NOT EXISTS ~.durable_events (
        queue_id     BIGINT   NOT NULL,
        seq          BIGINT   NOT NULL,
        enqueue_time BIGINT   NOT NULL,
        size         BIGINT   NOT NULL,
        header       LONGBLOB NOT NULL,
        event        LONGBLOB NOT NULL,
        slot         INT      NOT NULL DEFAULT 0,
        PRIMARY KEY (queue_id, seq),
        CONSTRAINT durable_events__queue_fk FOREIGN KEY (queue_id) REFERENCES ~.queues (id) ON DELETE CASCADE
    ) ENGINE = InnoDB",
    "CREATE TABLE IF NOT EXISTS ~.spill_events (
        queue_id     BIGINT   NOT NULL,
        seq          BIGINT   NOT NULL,
        enqueue_time BIGINT   NOT NULL,
        size         BIGINT   NOT NULL,
        header       LONGBLOB NOT NULL,
        event        LONGBLOB NOT NULL,
        slot         INT      NOT NULL DEFAULT 0,
        PRIMARY KEY (queue_id, seq)
    ) ENGINE = InnoDB",
    "CREATE TABLE IF NOT EXISTS ~.pull_events (
        queue_id     BIGINT       NOT NULL,
        seq          BIGINT       NOT NULL,
        enqueue_time BIGINT       NOT NULL,
        size         BIGINT       NOT NULL,
        header       LONGBLOB     NOT NULL,
        event        LONGBLOB     NOT NULL,
        attempt      INT          NOT NULL,
        visible_time DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
        lease_token  VARCHAR(64)  NULL,
        part         INT          NOT NULL DEFAULT 0,
        PRIMARY KEY (queue_id, seq),
        CONSTRAINT pull_events__queue_fk FOREIGN KEY (queue_id) REFERENCES ~.pull_queues (id) ON DELETE CASCADE
    ) ENGINE = InnoDB",
];

/// A per-queue table emptied after this many bytes went through it since it
/// was last truncated is truncated (its space given back).
const COMPACT_BYTES: u64 = 1024 * 1024;

/// Payload bytes per INSERT statement (several statements per batch, one
/// transaction): well under the servers' default `max_allowed_packet`.
pub(super) const INSERT_BYTES: usize = 4 * 1024 * 1024;

pub(super) fn layout_name(tables: QueueTables) -> &'static str {
    match tables {
        QueueTables::PerQueue => "per_queue",
        QueueTables::Shared => "shared",
    }
}

/// Takes `n` seqs from the counter (in a statement of its own, so the
/// counter's row isn't held while a batch is written); returns the first.
/// The last one is in the statement's answer.
pub(super) async fn take_seqs(c: &mut Conn, n: u64) -> Result<i64, StoreError> {
    c.exec_drop(
        "UPDATE ~.queue_seq SET next = LAST_INSERT_ID(next + ?) WHERE id = 1",
        (n,),
    )
    .await?;
    let last = c
        .last_insert_id()
        .and_then(|id| i64::try_from(id).ok())
        .ok_or_else(|| StoreError::other("queue_seq: no value"))?;
    Ok(last - i64::try_from(n).unwrap_or(i64::MAX) + 1)
}

/// A fenced queue's store and scene, and what fences it.
#[derive(Clone, Debug)]
struct FenceKey {
    store: String,
    scene: String,
    fencing: Fencing,
}

impl FenceKey {
    /// The slots every write but an append checks: those held (or the
    /// scene's one epoch).
    fn held_slots(&self) -> Vec<(i32, i64)> {
        match &self.fencing {
            Fencing::Epoch(epoch) => vec![(0, *epoch)],
            fencing => fencing.held(),
        }
    }
}

/// Whether `column` of `table` is there.
async fn has_column(c: &mut Conn, table: &str, column: &str) -> Result<bool, StoreError> {
    let n: Option<u64> = c
        .exec_first(
            "SELECT COUNT(*) FROM information_schema.columns \
             WHERE table_schema = '~schema~' AND table_name = ? AND column_name = ?",
            (table, column),
        )
        .await?;
    Ok(n.unwrap_or(0) > 0)
}

/// Raises the fences of the slots `fencing` names (committed at once), or
/// refuses if any is higher already. [`Fencing::Epoch`] raises every slot
/// the scene has a fence for (slot 0 at least).
async fn claim(
    c: &mut Conn,
    store: &str,
    scene: &str,
    fencing: &Fencing,
) -> Result<(), StoreError> {
    let wanted: Vec<(i32, i64)> = match fencing {
        Fencing::Held(_) => fencing.held(),
        Fencing::Epoch(epoch) => {
            let mut slots: Vec<i32> = c
                .exec(
                    "SELECT slot FROM ~.slot_fences WHERE store = ? AND scene_id = ?",
                    (store, scene),
                )
                .await?;
            if !slots.contains(&0) {
                slots.push(0);
            }
            slots.into_iter().map(|slot| (slot, *epoch)).collect()
        }
    };
    claim_slots(c, store, scene, &wanted).await
}

/// Raises the fences of `slots` to their epochs (see [`claim`]).
async fn claim_slots(
    c: &mut Conn,
    store: &str,
    scene: &str,
    slots: &[(i32, i64)],
) -> Result<(), StoreError> {
    if slots.is_empty() {
        return Ok(());
    }
    if let Some((slot, epoch)) = slots.iter().find(|(_, e)| *e < 1) {
        return Err(fenced(scene, *slot, *epoch, None));
    }
    let mut tx = flwrs_core::mysql::begin(c).await?;
    for chunk in slots.chunks(500) {
        let mut params: Vec<Value> = vec![];
        for (slot, epoch) in chunk {
            params.extend([
                Value::from(store),
                Value::from(scene),
                Value::from(*slot),
                Value::from(*epoch),
            ]);
        }
        tx.exec_drop(
            format!(
                "INSERT INTO ~.slot_fences (store, scene_id, slot, epoch) VALUES {} \
                 ON DUPLICATE KEY UPDATE epoch = GREATEST(epoch, VALUES(epoch))",
                vec!["(?, ?, ?, ?)"; chunk.len()].join(", ")
            ),
            params,
        )
        .await?;
    }
    let now = read_fences(&mut tx, store, scene, slots, false).await?;
    tx.commit().await?;
    claimed(scene, slots, &now)
}

/// The fences of `slots` now (`share`: read in share mode, held until the
/// caller's transaction ends).
async fn read_fences(
    c: &mut impl Queryable,
    store: &str,
    scene: &str,
    slots: &[(i32, i64)],
    share: bool,
) -> Result<Vec<(i32, i64)>, StoreError> {
    let mut now = vec![];
    for chunk in slots.chunks(1000) {
        let mut params: Vec<Value> = vec![Value::from(store), Value::from(scene)];
        params.extend(chunk.iter().map(|(s, _)| Value::from(*s)));
        let rows: Vec<(i32, i64)> = c
            .exec(
                format!(
                    "SELECT slot, epoch FROM ~.slot_fences WHERE store = ? AND scene_id = ? \
                     AND slot IN ({}){}",
                    vec!["?"; chunk.len()].join(", "),
                    if share { " LOCK IN SHARE MODE" } else { "" }
                ),
                params,
            )
            .await?;
        now.extend(rows);
    }
    Ok(now)
}

/// Whether the fences of `slots` still stand at their epochs; read in share
/// mode, so they can't be raised before the caller's transaction ends.
async fn check(
    c: &mut impl Queryable,
    key: &FenceKey,
    slots: &[(i32, i64)],
) -> Result<(), StoreError> {
    if slots.is_empty() {
        return Ok(());
    }
    let now = read_fences(c, &key.store, &key.scene, slots, true).await?;
    standing(&key.scene, slots, &now)
}

/// A queue's registry entry.
#[derive(Clone, Debug)]
struct Entry {
    scene: String,
    node: String,
    owner: Option<String>,
    place: Place,
}

/// Where a queue's events are, as SQL fragments (the id is ours, from the
/// registry: a number spliced in, never a caller's text).
#[derive(Clone, Debug)]
struct Place {
    id: i64,
    durable: bool,
    per_queue: bool,
}

impl Place {
    /// Its table, as SQL names it (in the queues' schema).
    fn table(&self) -> String {
        format!("~.{}", self.table_name())
    }

    fn table_name(&self) -> String {
        match (self.per_queue, self.durable) {
            (true, _) => format!("queue_{}", self.id),
            (false, true) => "durable_events".to_string(),
            (false, false) => "spill_events".to_string(),
        }
    }

    /// ` WHERE` conditions start with this (the shared tables' filter).
    fn scope(&self) -> String {
        if self.per_queue {
            "TRUE".to_string()
        } else {
            format!("queue_id = {}", self.id)
        }
    }

    /// The column list of an insert, and the value prefix of each row.
    fn insert(&self) -> (&'static str, String) {
        if self.per_queue {
            (
                "(seq, enqueue_time, size, header, event, slot)",
                String::new(),
            )
        } else {
            (
                "(queue_id, seq, enqueue_time, size, header, event, slot)",
                format!("{}, ", self.id),
            )
        }
    }

    /// A per-queue table made before rows carried their slot gets the
    /// column (every row then in slot 0, as such a queue's were).
    ///
    /// `false`: its table isn't there. A queue is registered before its
    /// table is made and until after it's dropped, so another instance may
    /// be halfway: nothing is in it.
    async fn ensure_slot(&self, c: &mut Conn) -> Result<bool, StoreError> {
        if !self.per_queue || has_column(c, &self.table_name(), "slot").await? {
            return Ok(true);
        }
        if !has_column(c, &self.table_name(), "seq").await? {
            return Ok(false);
        }
        let added = c
            .query_drop(format!(
                "ALTER TABLE {} ADD COLUMN slot INT NOT NULL DEFAULT 0",
                self.table()
            ))
            .await;
        match added {
            Ok(()) => Ok(true),
            // Made, or altered, by another instance meanwhile.
            Err(err) => match has_column(c, &self.table_name(), "slot").await? {
                true => Ok(true),
                false => Err(err.into()),
            },
        }
    }

    /// Makes its table (per-queue layout), if it isn't there.
    async fn create(&self, c: &mut Conn, describe: &str) -> Result<(), StoreError> {
        if !self.per_queue {
            return Ok(());
        }
        c.query_drop(format!(
            "CREATE TABLE IF NOT EXISTS {} (
                seq          BIGINT   NOT NULL PRIMARY KEY,
                enqueue_time BIGINT   NOT NULL,
                size         BIGINT   NOT NULL,
                header       LONGBLOB NOT NULL,
                event        LONGBLOB NOT NULL,
                slot         INT      NOT NULL DEFAULT 0
            ) ENGINE = InnoDB COMMENT = '{}'",
            self.table(),
            describe.replace('\\', "\\\\").replace('\'', "''")
        ))
        .await?;
        Ok(())
    }

    /// How many events it holds.
    async fn count(&self, c: &mut Conn) -> Result<u64, StoreError> {
        let n: Option<u64> = c
            .query_first(format!(
                "SELECT COUNT(*) FROM {} WHERE {}",
                self.table(),
                self.scope()
            ))
            .await?;
        Ok(n.unwrap_or(0))
    }

    /// Drops its registry row, then its events (its table, per queue);
    /// returns how many events went.
    async fn drop(&self, c: &mut Conn) -> Result<u64, StoreError> {
        self.drop_checked(c, None).await
    }

    /// [`drop`](Self::drop), the registry row removed only while `fence`
    /// stands (a table no row names is never used again).
    async fn drop_checked(
        &self,
        c: &mut Conn,
        fence: Option<&FenceKey>,
    ) -> Result<u64, StoreError> {
        if self.per_queue {
            let n = self.count(c).await.unwrap_or(0);
            let mut tx = flwrs_core::mysql::begin(c).await?;
            if let Some(key) = fence {
                check(&mut tx, key, &key.held_slots()).await?;
            }
            tx.exec_drop("DELETE FROM ~.queues WHERE id = ?", (self.id,))
                .await?;
            tx.commit().await?;
            c.query_drop(format!("DROP TABLE IF EXISTS {}", self.table()))
                .await?;
            Ok(n)
        } else {
            let mut tx = flwrs_core::mysql::begin(c).await?;
            if let Some(key) = fence {
                check(&mut tx, key, &key.held_slots()).await?;
            }
            tx.query_drop(format!(
                "DELETE FROM {} WHERE {}",
                self.table(),
                self.scope()
            ))
            .await?;
            let n = tx.affected_rows();
            tx.exec_drop("DELETE FROM ~.queues WHERE id = ?", (self.id,))
                .await?;
            tx.commit().await?;
            Ok(n)
        }
    }
}

/// A MySQL / MariaDB store's node queues.
pub(crate) struct MysqlQueues {
    pub(super) name: String,
    store: MysqlStore,
    database: String,
    pub(super) tables: QueueTables,
    pool: OnceCell<Pool>,
}

impl MysqlQueues {
    pub(crate) fn new(name: &str, store: MysqlStore, database: &str, tables: QueueTables) -> Self {
        Self {
            name: name.to_string(),
            store,
            database: database.to_string(),
            tables,
            pool: OnceCell::new(),
        }
    }

    /// The pool (opened by `init`, or on first use).
    pub(super) async fn pool(&self) -> Result<&Pool, StoreError> {
        self.pool
            .get_or_try_init(|| flwrs_core::mysql::open(&self.store, &self.database))
            .await
    }

    /// This store's queues, oldest first.
    async fn entries(&self, c: &mut Conn) -> Result<Vec<Entry>, StoreError> {
        let rows: Vec<(i64, String, String, bool, String, Option<String>)> = c
            .exec(
                "SELECT id, scene_id, node_id, durable, layout, owner FROM ~.queues \
                 WHERE store = ? ORDER BY id",
                (&self.name,),
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|(id, scene, node, durable, layout, owner)| Entry {
                scene,
                node,
                owner,
                place: Place {
                    id,
                    durable,
                    per_queue: layout == "per_queue",
                },
            })
            .collect())
    }

    /// Drops this store's queues `which` picks; returns the events they held.
    async fn drop_where(&self, which: impl Fn(&Entry) -> bool) -> Result<u64, StoreError> {
        let mut c = self.pool().await?.get().await?;
        let mut dropped = 0;
        for entry in self.entries(&mut c).await? {
            if which(&entry) {
                dropped += entry.place.drop(&mut c).await?;
            }
        }
        Ok(dropped)
    }

    /// Which of `tables` are in the database.
    async fn existing(&self, c: &mut Conn, tables: &[&str]) -> Result<usize, StoreError> {
        let n: Option<u64> = c
            .exec_first(
                format!(
                    "SELECT COUNT(*) FROM information_schema.tables \
                     WHERE table_schema = '~schema~' AND table_name IN ({})",
                    vec!["?"; tables.len()].join(", ")
                ),
                tables.to_vec(),
            )
            .await?;
        Ok(usize::try_from(n.unwrap_or(0)).unwrap_or(0))
    }
}

#[async_trait]
impl QueueBackend for MysqlQueues {
    fn name(&self) -> &str {
        &self.name
    }

    fn pull(&self) -> Option<&dyn super::pull::PullBackend> {
        Some(self)
    }

    fn dedup(&self) -> Option<&dyn super::dedup::DedupStore> {
        Some(self)
    }

    async fn init(&self) -> Result<(), StoreError> {
        self.pool().await?;
        // A named lock is its session's: a connection of our own.
        let mut c = flwrs_core::mysql::open_direct(&self.store, &self.database).await?;
        let lock = format!("flwrs-queues:{}", self.database);
        c.exec_drop("SELECT GET_LOCK(?, 60)", (&lock,)).await?;
        let result = async {
            // Nothing made when it's all there: a user that may not create
            // tables works with tables made for it (shared layout).
            let all = [
                "queues",
                "queue_seq",
                "slot_fences",
                "durable_events",
                "spill_events",
                "pull_queues",
                "pull_events",
                "pull_fences",
                "pull_readers",
                "pull_depths",
                "dedup_keys",
            ];
            if self.existing(&mut c, &all).await? < all.len() {
                let made = async {
                    for statement in REGISTRY.iter().chain(SHARED_TABLES.iter()) {
                        c.query_drop(*statement).await?;
                    }
                    Ok::<_, StoreError>(())
                }
                .await;
                if let Err(err) = made {
                    return Err(StoreError::Unavailable(format!(
                        "store \"{}\": can't create the node queues' tables in database {} ({err}); \
                         with [director] queue_tables = \"shared\", an administrator can create them \
                         beforehand (see docs/storage.md)",
                        self.name, self.database
                    )));
                }
            }
            for (table, column, definition) in ADDED_COLUMNS {
                if !has_column(&mut c, table, column).await? {
                    c.query_drop(format!("ALTER TABLE ~.{table} ADD COLUMN {column} {definition}"))
                        .await?;
                }
            }
            // Spill events whose queue is gone, and per-queue tables no
            // registry row names (a server stopped halfway through a drop).
            c.query_drop(
                "DELETE FROM ~.spill_events WHERE queue_id NOT IN (SELECT id FROM ~.queues)",
            )
            .await?;
            let orphans: Vec<String> = c
                .query(
                    "SELECT table_name FROM information_schema.tables \
                     WHERE table_schema = '~schema~' AND table_name LIKE 'queue\\_%' \
                     AND table_name <> 'queue_seq'",
                )
                .await?;
            let known: HashSet<i64> = c
                .query::<i64>("SELECT id FROM ~.queues")
                .await?
                .into_iter()
                .collect();
            for table in orphans {
                let id = table["queue_".len()..].parse::<i64>();
                if id.is_ok_and(|id| !known.contains(&id)) {
                    c.query_drop(format!("DROP TABLE IF EXISTS ~.{table}"))
                        .await?;
                }
            }
            // The same for pull queues' tables.
            let orphans: Vec<String> = c
                .query(
                    "SELECT table_name FROM information_schema.tables \
                     WHERE table_schema = '~schema~' AND table_name LIKE 'pull\\_%' \
                     AND table_name NOT IN ('pull_queues', 'pull_events')",
                )
                .await?;
            let known: HashSet<i64> = c
                .query::<i64>("SELECT id FROM ~.pull_queues")
                .await?
                .into_iter()
                .collect();
            for table in orphans {
                let id = table["pull_".len()..].parse::<i64>();
                if id.is_ok_and(|id| !known.contains(&id)) {
                    c.query_drop(format!("DROP TABLE IF EXISTS ~.{table}"))
                        .await?;
                }
            }
            Ok(())
        }
        .await;
        c.exec_drop("SELECT RELEASE_LOCK(?)", (&lock,)).await?;
        result
    }

    async fn collect_garbage(&self, live: &LiveQueues) {
        let dropped = self
            .drop_where(|e| {
                !live
                    .get(&e.scene)
                    .is_some_and(|nodes| nodes.contains(&e.node))
            })
            .await;
        match dropped {
            Ok(n) if n > 0 => log::info!(
                "Queues in store \"{}\": removed {n} orphaned events",
                self.name
            ),
            Ok(_) => {}
            Err(err) => log::warn!(
                "Queues in store \"{}\": garbage collection failed: {err}",
                self.name
            ),
        }
        // Fences of scenes that are gone.
        let fences = async {
            let mut c = self.pool().await?.get().await?;
            let scenes: Vec<String> = c
                .exec(
                    "SELECT DISTINCT scene_id FROM ~.slot_fences WHERE store = ?",
                    (&self.name,),
                )
                .await?;
            for scene in scenes.iter().filter(|s| !live.contains_key(*s)) {
                c.exec_drop(
                    "DELETE FROM ~.slot_fences WHERE store = ? AND scene_id = ?",
                    (&self.name, scene),
                )
                .await?;
            }
            Ok::<_, StoreError>(())
        }
        .await;
        if let Err(err) = fences {
            log::debug!(
                "Queues in store \"{}\": couldn't drop old fences: {err}",
                self.name
            );
        }
    }

    async fn prepare_scene(
        &self,
        scene: &str,
        durable: &HashSet<String>,
        fence: Fence,
    ) -> Result<(), StoreError> {
        if let Some(fencing) = &fence {
            let mut c = self.pool().await?.get().await?;
            claim(&mut c, &self.name, scene, fencing).await?;
        }
        self.drop_where(|e| e.scene == scene && !(e.place.durable && durable.contains(&e.node)))
            .await?;
        Ok(())
    }

    async fn claim_slots(&self, scene: &str, slots: &[(i32, i64)]) -> Result<(), StoreError> {
        let mut c = self.pool().await?.get().await?;
        claim_slots(&mut c, &self.name, scene, slots).await
    }

    async fn open(
        &self,
        queue: &QueueId,
        durability: Durability,
        adopt: bool,
    ) -> Result<Opened, StoreError> {
        let durable = durability == Durability::Durable;
        let layout = layout_name(self.tables);
        let per_queue = self.tables == QueueTables::PerQueue;
        let describe = format!("{}/{} in store \"{}\"", queue.scene, queue.node, self.name);
        let pool = self.pool().await?.clone();
        let mut c = pool.get().await?;
        if let Some(fencing) = &queue.fence {
            claim(&mut c, &self.name, &queue.scene, fencing).await?;
        }
        // A spread scene's other instances run their own queues of the
        // node: only this one's earlier ones are adopted whole.
        let owner: Option<&str> = queue.spread.then_some(()).and(queue.owner.as_deref());
        let existing: Vec<Place> = if adopt {
            self.entries(&mut c)
                .await?
                .into_iter()
                .filter(|e| {
                    e.scene == queue.scene
                        && e.node == queue.node
                        && e.place.durable == durable
                        && owner.is_none_or(|o| e.owner.as_deref() == Some(o))
                })
                .map(|e| e.place)
                .collect()
        } else {
            vec![]
        };
        // The oldest queue, if it's in today's layout; else a new one, and
        // everything kept is copied into it.
        let (place, merge) = match existing.split_first() {
            Some((first, rest)) if first.per_queue == per_queue => (first.clone(), rest.to_vec()),
            _ => {
                c.exec_drop(
                    "INSERT INTO ~.queues (store, scene_id, node_id, durable, layout, owner) \
                     VALUES (?, ?, ?, ?, ?, ?)",
                    (
                        &self.name,
                        &queue.scene,
                        &queue.node,
                        durable,
                        layout,
                        &queue.owner,
                    ),
                )
                .await?;
                let id = c
                    .last_insert_id()
                    .and_then(|id| i64::try_from(id).ok())
                    .ok_or_else(|| StoreError::other("queues: no id"))?;
                (
                    Place {
                        id,
                        durable,
                        per_queue,
                    },
                    existing,
                )
            }
        };
        if let Err(err) = place.create(&mut c, &describe).await {
            let _ = c
                .exec_drop("DELETE FROM ~.queues WHERE id = ?", (place.id,))
                .await;
            return Err(StoreError::Unavailable(format!(
                "store \"{}\": can't create queue table {} in database {} ({err}); \
                 [director] queue_tables = \"shared\" needs no new tables",
                self.name,
                place.table(),
                self.database
            )));
        }
        // Merged in order, renumbered after the target's own rows.
        place.ensure_slot(&mut c).await?;
        let (columns, prefix) = place.insert();
        for other in &merge {
            let n = match other.ensure_slot(&mut c).await? {
                true => other.count(&mut c).await?,
                false => 0,
            };
            if n > 0 {
                let first = take_seqs(&mut c, n).await?;
                c.exec_drop(
                    format!(
                        "INSERT INTO {} {columns} SELECT {prefix}? - 1 + ROW_NUMBER() OVER (ORDER BY seq), \
                         enqueue_time, size, header, event, slot FROM {} WHERE {}",
                        place.table(),
                        other.table(),
                        other.scope()
                    ),
                    (first,),
                )
                .await?;
            }
            other.drop(&mut c).await?;
        }
        let (rows, bytes, max_seq): (i64, i64, i64) = c
            .query_first(format!(
                "SELECT COUNT(*), CAST(COALESCE(SUM(size), 0) AS SIGNED), COALESCE(MAX(seq), 0) \
                 FROM {} WHERE {}",
                place.table(),
                place.scope()
            ))
            .await?
            .unwrap_or((0, 0, 0));
        drop(c);
        Ok(Opened {
            rows: u64::try_from(rows).unwrap_or(0),
            bytes: u64::try_from(bytes).unwrap_or(0),
            max_seq,
            store: Box::new(MysqlQueue::new(
                pool,
                place,
                describe,
                queue,
                self.name.clone(),
            )),
        })
    }

    async fn drop_stored(
        &self,
        scene: &str,
        node: Option<&str>,
        fence: Fence,
    ) -> Result<u64, StoreError> {
        let Some(fencing) = fence else {
            return self
                .drop_where(|e| e.scene == scene && node.is_none_or(|n| e.node == n))
                .await;
        };
        // Raised (committed on its own), then each queue dropped only while
        // it stands: an owner taking over meanwhile keeps what it adopted.
        let mut c = self.pool().await?.get().await?;
        claim(&mut c, &self.name, scene, &fencing).await?;
        let key = FenceKey {
            store: self.name.clone(),
            scene: scene.to_string(),
            fencing,
        };
        let mut dropped = 0;
        for entry in self.entries(&mut c).await? {
            if entry.scene == scene && node.is_none_or(|n| entry.node == n) {
                dropped += entry.place.drop_checked(&mut c, Some(&key)).await?;
            }
        }
        Ok(dropped)
    }

    async fn stored(&self) -> Result<Stored, StoreError> {
        let mut c = self.pool().await?.get().await?;
        let entries = self.entries(&mut c).await?;
        let mut queues = Vec::with_capacity(entries.len());
        for e in entries {
            // A table gone meanwhile (dropped by its owner) counts as empty.
            let any: Option<i64> = c
                .query_first(format!(
                    "SELECT 1 FROM {} WHERE {} LIMIT 1",
                    e.place.table(),
                    e.place.scope()
                ))
                .await
                .unwrap_or(None);
            queues.push(StoredQueue {
                id: e.place.id,
                scene: e.scene,
                node: e.node,
                durable: e.place.durable,
                owner: e.owner,
                empty: any.is_none(),
            });
        }
        let fences: Vec<(String, i32, i64)> = c
            .exec(
                "SELECT scene_id, slot, epoch FROM ~.slot_fences WHERE store = ? ORDER BY scene_id, slot",
                (&self.name,),
            )
            .await?;
        Ok(Stored { queues, fences })
    }

    async fn collect(
        &self,
        queues: &[StoredQueue],
        fences: &[(String, i32, i64)],
    ) -> Result<u64, StoreError> {
        let ids: HashSet<i64> = queues.iter().map(|q| q.id).collect();
        let dropped = if ids.is_empty() {
            0
        } else {
            self.drop_where(|e| ids.contains(&e.place.id)).await?
        };
        if !fences.is_empty() {
            let mut c = self.pool().await?.get().await?;
            for (scene, slot, epoch) in fences {
                c.exec_drop(
                    "DELETE FROM ~.slot_fences WHERE store = ? AND scene_id = ? AND slot = ? AND epoch = ?",
                    (&self.name, scene, slot, epoch),
                )
                .await?;
            }
        }
        Ok(dropped)
    }

    async fn scene_stopped(&self, _scene: &str) {
        // No per-scene structures: tables and rows are the queues'.
    }

    async fn remove_scene(&self, scene: &str) {
        let removed = async {
            self.drop_where(|e| e.scene == scene).await?;
            super::dedup::DedupStore::clear(self, scene, None).await?;
            let mut c = self.pool().await?.get().await?;
            c.exec_drop(
                "DELETE FROM ~.slot_fences WHERE store = ? AND scene_id = ?",
                (&self.name, scene),
            )
            .await?;
            Ok::<_, StoreError>(())
        }
        .await;
        if let Err(err) = removed {
            log::warn!(
                "Queues in store \"{}\": couldn't remove {scene}'s: {err}",
                self.name
            );
        }
    }

    async fn has_room(&self, _scene: &str, _bytes: u64) -> Result<(), String> {
        // The server's own limits apply (`[director] spill_max_bytes`); the
        // database's disk is its administrator's.
        Ok(())
    }
}

#[async_trait]
impl super::dedup::DedupStore for MysqlQueues {
    async fn load(
        &self,
        scene: &str,
        node: &str,
        since: i64,
        limit: usize,
    ) -> Result<Vec<(KeyId, i64)>, StoreError> {
        let mut c = self.pool().await?.get().await?;
        let rows: Vec<(Vec<u8>, i64)> = c
            .exec(
                "SELECT dedup_key, seen_time FROM ~.dedup_keys \
                 WHERE store = ? AND scene_id = ? AND node_id = ? AND seen_time >= ? \
                 ORDER BY seen_time DESC LIMIT ?",
                (
                    &self.name,
                    scene,
                    node,
                    since,
                    i64::try_from(limit).unwrap_or(i64::MAX),
                ),
            )
            .await?;
        Ok(rows
            .into_iter()
            .rev()
            .filter_map(|(k, t)| Some((k.try_into().ok()?, t)))
            .collect())
    }

    async fn seen(
        &self,
        scene: &str,
        node: &str,
        key: &KeyId,
        since: i64,
    ) -> Result<Option<i64>, StoreError> {
        let mut c = self.pool().await?.get().await?;
        Ok(c.exec_first(
            "SELECT seen_time FROM ~.dedup_keys WHERE store = ? AND scene_id = ? \
             AND node_id = ? AND dedup_key = ? AND seen_time >= ?",
            (&self.name, scene, node, key.as_slice(), since),
        )
        .await?)
    }

    async fn mark(&self, scene: &str, node: &str, keys: &[(KeyId, i64)]) -> Result<(), StoreError> {
        if keys.is_empty() {
            return Ok(());
        }
        let mut keys = keys.to_vec();
        keys.sort_unstable(); // instances lock rows in the same order
        let mut params: Vec<Value> = Vec::with_capacity(keys.len() * 5);
        for (key, time) in &keys {
            params.push(self.name.as_str().into());
            params.push(scene.into());
            params.push(node.into());
            params.push(key.as_slice().into());
            params.push((*time).into());
        }
        let rows = vec!["(?, ?, ?, ?, ?)"; keys.len()].join(", ");
        let mut c = self.pool().await?.get().await?;
        c.exec_drop(
            format!(
                "INSERT INTO ~.dedup_keys (store, scene_id, node_id, dedup_key, seen_time) VALUES {rows} \
                 ON DUPLICATE KEY UPDATE seen_time = GREATEST(seen_time, VALUES(seen_time))"
            ),
            params,
        )
        .await?;
        Ok(())
    }

    async fn trim(
        &self,
        scene: &str,
        node: &str,
        before: i64,
        max: usize,
    ) -> Result<(), StoreError> {
        let mut c = self.pool().await?.get().await?;
        let beyond: Option<i64> = c
            .exec_first(
                "SELECT seen_time + 1 FROM ~.dedup_keys \
                 WHERE store = ? AND scene_id = ? AND node_id = ? \
                 ORDER BY seen_time DESC LIMIT 1 OFFSET ?",
                (
                    &self.name,
                    scene,
                    node,
                    i64::try_from(max).unwrap_or(i64::MAX),
                ),
            )
            .await?;
        c.exec_drop(
            "DELETE FROM ~.dedup_keys WHERE store = ? AND scene_id = ? AND node_id = ? AND seen_time < ?",
            (&self.name, scene, node, before.max(beyond.unwrap_or(before))),
        )
        .await?;
        Ok(())
    }

    async fn clear(&self, scene: &str, node: Option<&str>) -> Result<(), StoreError> {
        let mut c = self.pool().await?.get().await?;
        match node {
            Some(node) => {
                c.exec_drop(
                    "DELETE FROM ~.dedup_keys WHERE store = ? AND scene_id = ? AND node_id = ?",
                    (&self.name, scene, node),
                )
                .await?
            }
            None => {
                c.exec_drop(
                    "DELETE FROM ~.dedup_keys WHERE store = ? AND scene_id = ?",
                    (&self.name, scene),
                )
                .await?
            }
        }
        Ok(())
    }

    async fn nodes(&self) -> Result<Vec<(String, String)>, StoreError> {
        let mut c = self.pool().await?.get().await?;
        Ok(c.exec(
            "SELECT DISTINCT scene_id, node_id FROM ~.dedup_keys WHERE store = ?",
            (&self.name,),
        )
        .await?)
    }
}

/// One queue's events.
struct MysqlQueue {
    pool: Pool,
    place: Place,
    /// The store, scene and node, for slots taken over.
    store_name: String,
    scene: String,
    node: String,
    /// Cluster mode: checked by every write.
    fence: Option<FenceKey>,
    /// Slots (at their epochs) refused once: every later write of theirs
    /// is too, without asking.
    fenced_off: parking_lot::Mutex<HashSet<(i32, i64)>>,
    describe: String,
    /// Bytes written since the table was last truncated.
    written: AtomicU64,
}

impl MysqlQueue {
    fn new(pool: Pool, place: Place, describe: String, queue: &QueueId, store: String) -> Self {
        let table = place.table();
        Self {
            describe: format!("{describe} ({table})"),
            pool,
            place,
            fence: queue.fence.clone().map(|fencing| FenceKey {
                store: store.clone(),
                scene: queue.scene.clone(),
                fencing,
            }),
            store_name: store,
            scene: queue.scene.clone(),
            node: queue.node.clone(),
            fenced_off: parking_lot::Mutex::new(HashSet::new()),
            written: AtomicU64::new(0),
        }
    }

    fn held_slots(&self) -> Vec<(i32, i64)> {
        self.fence
            .as_ref()
            .map(FenceKey::held_slots)
            .unwrap_or_default()
    }

    /// Before a write, in its transaction: the fences of `slots` still
    /// stand (nothing to check without a fence).
    async fn check_fence(
        &self,
        c: &mut impl Queryable,
        slots: &[(i32, i64)],
    ) -> Result<(), StoreError> {
        let Some(key) = &self.fence else {
            return Ok(());
        };
        if let Some((slot, epoch)) = {
            let off = self.fenced_off.lock();
            slots.iter().find(|s| off.contains(s)).copied()
        } {
            return Err(fenced(&key.scene, slot, epoch, None));
        }
        let now = read_fences(c, &key.store, &key.scene, slots, true).await?;
        let checked = standing(&key.scene, slots, &now);
        if checked.is_err() {
            let mut off = self.fenced_off.lock();
            for pair in slots {
                // (Not one that's just not raised yet.)
                if now.iter().any(|(s, e)| *s == pair.0 && *e > pair.1) {
                    off.insert(*pair);
                }
            }
        }
        checked
    }
}

#[async_trait]
impl QueueStore for MysqlQueue {
    fn describe(&self) -> String {
        self.describe.clone()
    }

    async fn append(&self, batch: &[(&DataEvent, usize)]) -> Result<Vec<i64>, StoreError> {
        if batch.is_empty() {
            return Ok(vec![]);
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
        let checked = match &self.fence {
            Some(key) => write_slots(&key.scene, &key.fencing, batch)?,
            None => vec![],
        };
        let fencing = self.fence.as_ref().map(|k| &k.fencing);
        let mut c = self.pool.get().await?;
        let first = take_seqs(&mut c, batch.len() as u64).await?;
        let seqs: Vec<i64> = (first..).take(batch.len()).collect();
        let (table, (columns, prefix)) = (self.place.table(), self.place.insert());
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        self.check_fence(&mut tx, &checked).await?;
        let mut rows = batch.iter().zip(&seqs).peekable();
        let mut total = 0u64;
        while rows.peek().is_some() {
            let (mut values, mut params, mut bytes) = (vec![], Vec::<Value>::new(), 0usize);
            while let Some(((event, size), seq)) = rows.peek() {
                let header = encode_header(event);
                let len = header.len() + event.body.len();
                if !values.is_empty() && bytes + len > INSERT_BYTES {
                    break;
                }
                bytes += len;
                values.push(format!("({prefix}?, ?, ?, ?, ?, ?)"));
                params.extend([
                    Value::from(**seq),
                    Value::from(now),
                    Value::from(i64::try_from(*size).unwrap_or(i64::MAX)),
                    Value::from(header),
                    Value::from(&event.body[..]),
                    Value::from(super::store::slot_and_epoch(fencing, event).0),
                ]);
                rows.next();
            }
            total += bytes as u64;
            tx.exec_drop(
                format!("INSERT INTO {table} {columns} VALUES {}", values.join(", ")),
                params,
            )
            .await?;
        }
        tx.commit().await?;
        self.written.fetch_add(total, Ordering::Relaxed);
        Ok(seqs)
    }

    async fn read_range(&self, first: i64, last: i64) -> Result<Vec<Row>, StoreError> {
        let mut c = self.pool.get().await?;
        let rows: Vec<(i64, i64, Vec<u8>, Vec<u8>)> = c
            .exec(
                format!(
                    "SELECT seq, size, header, event FROM {} \
                     WHERE {} AND seq >= ? AND seq <= ? ORDER BY seq",
                    self.place.table(),
                    self.place.scope()
                ),
                (first, last),
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|(seq, size, header, body)| {
                let event = decode(&header, body);
                if event.is_none() {
                    log::error!("Queue {}: skipped an unreadable event", self.describe);
                }
                Row {
                    seq,
                    size: usize::try_from(size).unwrap_or(usize::MAX),
                    event,
                }
            })
            .collect())
    }

    async fn list(&self, listing: &Listing) -> Result<Vec<(i64, usize)>, StoreError> {
        let mut c = self.pool.get().await?;
        let sql = format!(
            "SELECT seq, size FROM {} WHERE {} AND seq > ? ORDER BY seq LIMIT ?",
            self.place.table(),
            self.place.scope()
        );
        let mut out = Vec::new();
        let (mut after, mut bytes) = (listing.after, 0u64);
        loop {
            let chunk = listing.max_rows.saturating_sub(out.len()).min(LIST_CHUNK);
            if chunk == 0 {
                break;
            }
            let rows: Vec<(i64, i64)> = c.exec(&sql, (after, chunk as u64)).await?;
            let done = rows.len() < chunk;
            for (seq, size) in rows {
                let size = usize::try_from(size).unwrap_or(usize::MAX);
                out.push((seq, size));
                after = seq;
                bytes += size as u64;
                if listing.want_bytes.is_some_and(|want| bytes >= want) {
                    return Ok(out);
                }
            }
            if done {
                break;
            }
        }
        Ok(out)
    }

    async fn delete_through(&self, last: i64) -> Result<(), StoreError> {
        let mut c = self.pool.get().await?;
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        self.check_fence(&mut tx, &self.held_slots()).await?;
        tx.exec_drop(
            format!(
                "DELETE FROM {} WHERE {} AND seq <= ?",
                self.place.table(),
                self.place.scope()
            ),
            (last,),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn delete(&self, seqs: &[i64]) -> Result<(), StoreError> {
        if seqs.is_empty() {
            return Ok(());
        }
        let mut c = self.pool.get().await?;
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        self.check_fence(&mut tx, &self.held_slots()).await?;
        for chunk in seqs.chunks(1000) {
            tx.exec_drop(
                format!(
                    "DELETE FROM {} WHERE {} AND seq IN ({})",
                    self.place.table(),
                    self.place.scope(),
                    vec!["?"; chunk.len()].join(", ")
                ),
                chunk.to_vec(),
            )
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn compact(&self) {
        // Its own table: emptied, a truncate gives its space back. Only once
        // enough went through it (a queue that keeps up empties after every
        // batch), and only if it's still empty (the queue's task is the only
        // writer).
        if !self.place.per_queue
            || self.fence.is_some()
            || self.written.load(Ordering::Relaxed) < COMPACT_BYTES
        {
            return;
        }
        let truncated = async {
            let mut c = self.pool.get().await?;
            if self.place.count(&mut c).await? == 0 {
                c.query_drop(format!("TRUNCATE TABLE {}", self.place.table()))
                    .await?;
                self.written.store(0, Ordering::Relaxed);
            }
            Ok::<_, StoreError>(())
        }
        .await;
        if let Err(err) = truncated {
            log::debug!("Queue {}: couldn't truncate: {err}", self.describe);
        }
    }

    async fn close(self: Box<Self>, destroy: bool) {
        if !destroy {
            return;
        }
        let dropped = async {
            let mut c = self.pool.get().await?;
            self.place.drop_checked(&mut c, self.fence.as_ref()).await
        }
        .await;
        if let Err(err) = dropped {
            log::warn!("Queue {}: couldn't drop it: {err}", self.describe);
        }
    }

    async fn adopt_slots(&self, slots: &[(i32, i64)]) -> Result<Adopted, StoreError> {
        if slots.is_empty() || !self.place.durable {
            return Ok(Adopted::default());
        }
        let mut c = self.pool.get().await?;
        let others: Vec<Place> = {
            let rows: Vec<(i64, String)> = c
                .exec(
                    "SELECT id, layout FROM ~.queues \
                     WHERE store = ? AND scene_id = ? AND node_id = ? AND durable AND id <> ? ORDER BY id",
                    (&self.store_name, &self.scene, &self.node, self.place.id),
                )
                .await?;
            rows.into_iter()
                .map(|(id, layout)| Place {
                    id,
                    durable: true,
                    per_queue: layout == "per_queue",
                })
                .collect()
        };
        let in_slots = vec!["?"; slots.len()].join(", ");
        let numbers: Vec<Value> = slots.iter().map(|(s, _)| Value::from(*s)).collect();
        let (columns, prefix) = self.place.insert();
        let mut adopted = Adopted::default();
        for other in &others {
            if !other.ensure_slot(&mut c).await? {
                continue;
            }
            let filter = format!("{} AND slot IN ({in_slots})", other.scope());
            let counts: Vec<(i32, i64, i64)> = c
                .exec(
                    format!(
                        "SELECT slot, COUNT(*), CAST(COALESCE(SUM(size), 0) AS SIGNED) FROM {} \
                         WHERE {filter} GROUP BY slot",
                        other.table()
                    ),
                    numbers.clone(),
                )
                .await?;
            let n: i64 = counts.iter().map(|(_, n, _)| n).sum();
            let bytes: i64 = counts.iter().map(|(_, _, b)| b).sum();
            if n == 0 {
                continue;
            }
            for (slot, k, _) in &counts {
                *adopted
                    .by_slot
                    .entry(u32::try_from(*slot).unwrap_or(0))
                    .or_default() += u64::try_from(*k).unwrap_or(0);
            }
            // Seqs taken first (outside the move's transaction), the rows
            // moved in their order, renumbered after this queue's.
            let first = take_seqs(&mut c, u64::try_from(n).unwrap_or(0)).await?;
            let mut tx = flwrs_core::mysql::begin(&mut c).await?;
            self.check_fence(&mut tx, slots).await?;
            let mut params = vec![Value::from(first)];
            params.extend(numbers.iter().cloned());
            tx.exec_drop(
                format!(
                    "INSERT INTO {} {columns} SELECT {prefix}? - 1 + ROW_NUMBER() OVER (ORDER BY seq), \
                     enqueue_time, size, header, event, slot FROM {} WHERE {filter}",
                    self.place.table(),
                    other.table()
                ),
                params,
            )
            .await?;
            let moved = tx.affected_rows();
            tx.exec_drop(
                format!("DELETE FROM {} WHERE {filter}", other.table()),
                numbers.clone(),
            )
            .await?;
            tx.commit().await?;
            adopted.rows += moved;
            adopted.bytes += u64::try_from(bytes).unwrap_or(0);
            adopted.max_seq = adopted
                .max_seq
                .max(first + i64::try_from(moved).unwrap_or(0) - 1);
        }
        Ok(adopted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const LAYOUTS: [QueueTables; 2] = [QueueTables::PerQueue, QueueTables::Shared];
    const SERVERS: [&str; 2] = ["FLWRS_TEST_MYSQL", "FLWRS_TEST_MARIADB"];

    fn event(n: usize) -> DataEvent {
        DataEvent {
            body: n.to_string().into(),
            attempt: 1,
            ..Default::default()
        }
    }

    fn id(scene: &str, node: &str) -> QueueId {
        QueueId {
            scene: scene.into(),
            node: node.into(),
            fence: None,
            owner: None,
            spread: false,
        }
    }

    /// A fresh database's name on the server `var` names, dropped with it.
    fn fresh_database(var: &str) -> flwrs_core::testing::Named {
        match flwrs_core::mysql::test_store_from(var) {
            Some(store) => {
                flwrs_core::testing::Named::new(flwrs_core::mysql::test_database(&store))
            }
            None => flwrs_core::testing::Named::plain(flwrs_core::testing::test_name()),
        }
    }

    async fn backend(
        var: &str,
        name: &str,
        database: &str,
        tables: QueueTables,
    ) -> Option<MysqlQueues> {
        let store = flwrs_core::mysql::test_store_from(var)?;
        let q = MysqlQueues::new(name, store, database, tables);
        q.init().await.unwrap();
        Some(q)
    }

    /// The per-queue pull tables in the backend's database.
    async fn pull_tables(q: &MysqlQueues) -> Vec<String> {
        let mut c = q.pool().await.unwrap().get().await.unwrap();
        c.query(
            "SELECT table_name FROM information_schema.tables WHERE table_schema = '~schema~' \
             AND table_name LIKE 'pull\\_%' \
             AND table_name NOT IN ('pull_queues', 'pull_events', 'pull_fences', 'pull_readers', 'pull_depths')",
        )
        .await
        .unwrap()
    }

    /// The per-queue tables in the backend's database.
    async fn queue_tables(q: &MysqlQueues) -> Vec<String> {
        let mut c = q.pool().await.unwrap().get().await.unwrap();
        c.query(
            "SELECT table_name FROM information_schema.tables WHERE table_schema = '~schema~' \
             AND table_name LIKE 'queue\\_%' AND table_name <> 'queue_seq' ORDER BY table_name",
        )
        .await
        .unwrap()
    }

    async fn keep(q: &MysqlQueues, scene: &str, node: &str, n: usize) {
        let opened = q
            .open(&id(scene, node), Durability::Durable, true)
            .await
            .unwrap();
        let events: Vec<DataEvent> = (0..n).map(event).collect();
        let batch: Vec<(&DataEvent, usize)> = events.iter().map(|e| (e, 10)).collect();
        opened.store.append(&batch).await.unwrap();
        opened.store.close(false).await;
    }

    fn bodies(rows: &[Row]) -> Vec<String> {
        rows.iter()
            .map(|r| String::from_utf8(r.event.as_ref().unwrap().body.to_vec()).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn rows_are_stored_listed_read_and_deleted() {
        for var in SERVERS {
            for tables in LAYOUTS {
                let database = fresh_database(var);
                let Some(q) = backend(var, "a", &database, tables).await else {
                    continue;
                };
                for durability in [Durability::Spill, Durability::Durable] {
                    let opened = q.open(&id("s", "n"), durability, false).await.unwrap();
                    assert_eq!((opened.rows, opened.bytes, opened.max_seq), (0, 0, 0));
                    let events: Vec<DataEvent> = (0..5).map(event).collect();
                    let batch: Vec<(&DataEvent, usize)> = events.iter().map(|e| (e, 7)).collect();
                    let seqs = opened.store.append(&batch).await.unwrap();
                    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");
                    let listed = opened
                        .store
                        .list(&Listing {
                            after: 0,
                            max_rows: 10,
                            want_bytes: None,
                        })
                        .await
                        .unwrap();
                    assert_eq!(listed, seqs.iter().map(|s| (*s, 7)).collect::<Vec<_>>());
                    let rows = opened.store.read_range(seqs[1], seqs[3]).await.unwrap();
                    assert_eq!(bodies(&rows), ["1", "2", "3"]);
                    opened.store.delete_through(seqs[1]).await.unwrap();
                    opened.store.delete(&[seqs[3]]).await.unwrap();
                    let rows = opened.store.read_range(0, i64::MAX).await.unwrap();
                    assert_eq!(bodies(&rows), ["2", "4"], "{var} {tables:?}");
                    opened.store.delete_through(i64::MAX).await.unwrap();
                    opened.store.compact().await;
                    let again = opened.store.append(&batch[..1]).await.unwrap();
                    assert!(again[0] > seqs[4], "seqs go on");
                    opened.store.close(true).await;
                }
                assert_eq!(
                    q.drop_stored("s", None, None).await.unwrap(),
                    0,
                    "closed with destroy"
                );
                assert!(queue_tables(&q).await.is_empty(), "{var} {tables:?}");
            }
        }
    }

    #[tokio::test]
    async fn an_emptied_table_is_truncated_and_seqs_go_on() {
        for var in SERVERS {
            let database = fresh_database(var);
            let Some(q) = backend(var, "a", &database, QueueTables::PerQueue).await else {
                continue;
            };
            let opened = q
                .open(&id("s", "n"), Durability::Spill, false)
                .await
                .unwrap();
            let big = DataEvent {
                body: vec![7u8; 64 * 1024].into(),
                ..Default::default()
            };
            // More than one INSERT's worth: several statements, one batch.
            let batch: Vec<(&DataEvent, usize)> = (0..80).map(|_| (&big, 64 * 1024)).collect();
            let seqs = opened.store.append(&batch).await.unwrap();
            assert_eq!(seqs.len(), 80);
            opened.store.delete_through(i64::MAX).await.unwrap();
            opened.store.compact().await;
            assert_eq!(opened.store.read_range(0, i64::MAX).await.unwrap().len(), 0);
            let again = opened.store.append(&batch[..1]).await.unwrap();
            assert!(again[0] > seqs[79], "seqs go on after a truncate");
            opened.store.close(true).await;
        }
    }

    #[tokio::test]
    async fn adopting_merges_a_nodes_queues_in_order() {
        for var in SERVERS {
            for tables in LAYOUTS {
                let database = fresh_database(var);
                let Some(q) = backend(var, "a", &database, tables).await else {
                    continue;
                };
                keep(&q, "scene", "n", 2).await;
                let second = q
                    .open(&id("scene", "n"), Durability::Durable, false)
                    .await
                    .unwrap();
                let events: Vec<DataEvent> = (10..12).map(event).collect();
                let batch: Vec<(&DataEvent, usize)> = events.iter().map(|e| (e, 10)).collect();
                second.store.append(&batch).await.unwrap();
                second.store.close(false).await;

                let adopted = q
                    .open(&id("scene", "n"), Durability::Durable, true)
                    .await
                    .unwrap();
                assert_eq!((adopted.rows, adopted.bytes), (4, 40));
                let rows = adopted.store.read_range(0, i64::MAX).await.unwrap();
                assert_eq!(bodies(&rows), ["0", "1", "10", "11"], "{var} {tables:?}");
                assert_eq!(rows.last().unwrap().seq, adopted.max_seq);
                adopted.store.close(false).await;
                if tables == QueueTables::PerQueue {
                    assert_eq!(queue_tables(&q).await.len(), 1, "merged tables dropped");
                }
            }
        }
    }

    #[tokio::test]
    async fn writes_of_a_previous_owner_are_fenced() {
        for var in SERVERS {
            for tables in LAYOUTS {
                let database = fresh_database(var);
                let Some(old) = backend(var, "s", &database, tables).await else {
                    continue;
                };
                let new = backend(var, "s", &database, tables).await.unwrap();
                super::super::store::check_fencing(&old, &new, true).await;
            }
        }
    }

    #[tokio::test]
    async fn pull_queues_lease_and_return_their_rows() {
        use super::super::pull::PullBackend;
        for var in SERVERS {
            for tables in LAYOUTS {
                let database = fresh_database(var);
                let Some(a) = backend(var, "s", &database, tables).await else {
                    continue;
                };
                let b = backend(var, "s", &database, tables).await.unwrap();
                super::super::pull::check_pull(&a, &b, true).await;
                // The layout: a table of its own only per queue (and gone with it).
                let q = a
                    .open_pull("scene", "node", &super::super::pull::PullMode::Shared)
                    .await
                    .unwrap();
                let made = !pull_tables(&a).await.is_empty();
                assert_eq!(
                    made,
                    tables == QueueTables::PerQueue,
                    "a table per queue only per queue"
                );
                a.drop_pull(&[q]).await.unwrap();
                assert!(pull_tables(&a).await.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn slots_are_fenced_and_taken_over() {
        for var in SERVERS {
            for tables in LAYOUTS {
                let database = fresh_database(var);
                let Some(a) = backend(var, "s", &database, tables).await else {
                    continue;
                };
                let b = backend(var, "s", &database, tables).await.unwrap();
                super::super::store::check_slots(&a, &b).await;
            }
        }
    }

    #[tokio::test]
    async fn seen_keys_are_kept() {
        for var in SERVERS {
            let database = fresh_database(var);
            if let Some(q) = backend(var, "s", &database, QueueTables::PerQueue).await {
                super::super::dedup::check_dedup_store(&q).await;
            }
        }
    }

    #[tokio::test]
    async fn collection_drops_only_what_was_listed() {
        for var in SERVERS {
            for tables in LAYOUTS {
                let database = fresh_database(var);
                let Some(old) = backend(var, "s", &database, tables).await else {
                    continue;
                };
                let new = backend(var, "s", &database, tables).await.unwrap();
                super::super::store::check_collecting(&old, &new, true).await;
            }
        }
    }

    #[tokio::test]
    async fn a_durable_queue_survives_a_change_of_layout() {
        for var in SERVERS {
            let database = fresh_database(var);
            for (from, to) in [
                (QueueTables::Shared, QueueTables::PerQueue),
                (QueueTables::PerQueue, QueueTables::Shared),
            ] {
                let Some(before) = backend(var, "a", &database, from).await else {
                    break;
                };
                keep(&before, "scene", "n", 2).await;
                let after = backend(var, "a", &database, to).await.unwrap();
                let adopted = after
                    .open(&id("scene", "n"), Durability::Durable, true)
                    .await
                    .unwrap();
                let rows = adopted.store.read_range(0, i64::MAX).await.unwrap();
                assert_eq!(bodies(&rows), ["0", "1"], "{var} {from:?} → {to:?}");
                adopted.store.close(true).await;
            }
        }
    }

    #[tokio::test]
    async fn shared_tables_made_beforehand_need_no_ddl() {
        use flwrs_core::mysql::mysql_async::prelude::Queryable as _;
        for var in SERVERS {
            let Some(store) = flwrs_core::mysql::test_store_from(var) else {
                continue;
            };
            if store.direct_url.is_some() {
                continue; // a pooler doesn't know the user this test makes
            }
            let database = fresh_database(var);
            let user = format!("u_{}", &database[5..]);
            // The script in docs/storage.md, as it's written there, run by an
            // administrator for a user that may only use the tables.
            let page = include_str!("../../../../../docs/storage.md");
            let start = page
                .find("CREATE DATABASE flwrs_queues")
                .expect("the script in docs/storage.md");
            let script = &page[start..start + page[start..].find("```").unwrap()];
            let mut admin = flwrs_core::mysql::mysql_async::Conn::new(
                flwrs_core::mysql::mysql_async::Opts::from_url(&store.url).unwrap(),
            )
            .await
            .unwrap();
            admin
                .query_drop(format!("CREATE USER '{user}'@'%' IDENTIFIED BY 'pw'"))
                .await
                .unwrap();
            let made = admin
                .query_drop(
                    script
                        .replace("flwrs_queues", &database)
                        .replace("'flwrs'@'%'", &format!("'{user}'@'%'")),
                )
                .await;
            if let Err(err) = made {
                // The test user may not grant (no GRANT OPTION): skipped.
                eprintln!("{var}: skipped, the script failed: {err}");
                admin
                    .query_drop(format!(
                        "DROP DATABASE IF EXISTS {database}; DROP USER '{user}'@'%'"
                    ))
                    .await
                    .unwrap();
                continue;
            }
            let mut limited = store.clone();
            limited.url = {
                let rest = &store.url[store.url.find('@').unwrap() + 1..];
                format!("mysql://{user}:pw@{rest}")
            };
            limited.password = None;
            limited.password_file = None;

            let shared = MysqlQueues::new("a", limited.clone(), &database, QueueTables::Shared);
            shared.init().await.unwrap();
            keep(&shared, "scene", "n", 3).await;
            let adopted = shared
                .open(&id("scene", "n"), Durability::Durable, true)
                .await
                .unwrap();
            assert_eq!(adopted.rows, 3, "{var}");
            adopted.store.close(true).await;

            // Per queue needs CREATE: refused when the queue opens.
            let per_queue = MysqlQueues::new("a", limited, &database, QueueTables::PerQueue);
            per_queue.init().await.unwrap();
            assert!(
                per_queue
                    .open(&id("scene", "m"), Durability::Durable, false)
                    .await
                    .is_err()
            );
            admin
                .query_drop(format!("DROP DATABASE {database}; DROP USER '{user}'@'%'"))
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn orphaned_tables_are_dropped_at_init() {
        for var in SERVERS {
            let database = fresh_database(var);
            let Some(q) = backend(var, "a", &database, QueueTables::PerQueue).await else {
                continue;
            };
            let opened = q
                .open(&id("s", "n"), Durability::Durable, false)
                .await
                .unwrap();
            opened.store.close(false).await;
            let mut c = q.pool().await.unwrap().get().await.unwrap();
            c.query_drop("DELETE FROM ~.queues").await.unwrap();
            drop(c);
            assert_eq!(queue_tables(&q).await.len(), 1);
            q.init().await.unwrap();
            assert!(queue_tables(&q).await.is_empty(), "{var}");
        }
    }

    #[tokio::test]
    async fn stores_sharing_a_database_keep_to_their_own_queues() {
        for var in SERVERS {
            for tables in LAYOUTS {
                let database = fresh_database(var);
                let Some(a) = backend(var, "a", &database, tables).await else {
                    continue;
                };
                let b = backend(var, "b", &database, tables).await.unwrap();
                keep(&a, "scene", "n", 2).await;
                keep(&b, "scene", "n", 3).await;
                keep(&a, "scene", "gone", 1).await;
                keep(&a, "old-scene", "n", 1).await;

                b.collect_garbage(&HashMap::new()).await;
                b.prepare_scene("scene", &HashSet::new(), None)
                    .await
                    .unwrap();
                let live: LiveQueues =
                    HashMap::from([("scene".to_string(), HashSet::from(["n".to_string()]))]);
                a.collect_garbage(&live).await;
                assert_eq!(
                    a.drop_stored("old-scene", None, None).await.unwrap(),
                    0,
                    "collected"
                );
                assert_eq!(
                    a.drop_stored("scene", Some("gone"), None).await.unwrap(),
                    0,
                    "collected"
                );
                assert_eq!(
                    b.drop_stored("scene", None, None).await.unwrap(),
                    0,
                    "b's prepare dropped it"
                );
                a.prepare_scene("scene", &HashSet::from(["n".to_string()]), None)
                    .await
                    .unwrap();
                assert_eq!(
                    a.drop_stored("scene", Some("n"), None).await.unwrap(),
                    2,
                    "{var} {tables:?}"
                );
                assert!(queue_tables(&a).await.is_empty(), "{var} {tables:?}");
            }
        }
    }
}
