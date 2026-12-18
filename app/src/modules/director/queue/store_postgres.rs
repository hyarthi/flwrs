//! Node queues in Postgres (feature `postgres`), in `[director]
//! queue_schema` (default `flwrs_queues`) of the store's database.
//!
//! A registry, `queues`, has a row per opened queue (store, scene, node,
//! durability, layout); the queue's identity lives there, never in a table
//! name. Its events are kept by `[director] queue_tables`:
//!
//! - `per_queue` (the default): a table of its own, `queue_<registry id>`
//!   (logged for durable queues, `UNLOGGED` for spill ones), created with
//!   its registry row and dropped with it. Postgres keeps a file per table,
//!   so a busy queue's churn stays in its own heap and index, autovacuum
//!   follows it alone, and dropping or truncating it gives the space back.
//! - `shared`: two tables, `durable_events` (logged) and `spill_events`
//!   (`UNLOGGED`), keyed by `(queue_id, seq)`, for a role that may not
//!   create tables ([`SHARED_TABLES`], which an administrator can run).
//!
//! The registry records each queue's layout, so a durable queue kept under
//! one layout is adopted under the other (its events copied over). Seqs
//! come from one sequence, so they increase within a queue, and an adopted
//! queue's merged rows are renumbered after its own. Every operation is
//! scoped by store name: stores sharing a schema never touch each other's
//! queues. Spill queues are written with `synchronous_commit = off`.
//!
//! In cluster mode queues are fenced ([`Fence`]): `scene_fences` keeps the
//! highest scene-lease epoch seen per scene; opening a queue or preparing
//! its scene raises it (or is refused under a lower one), and each write of
//! a fenced queue first reads it `FOR SHARE` in its transaction, so a raise
//! waits for writes under way and every later write of the old owner is
//! refused.

use super::codec::{decode, encode_header};
use super::index::{LIST_CHUNK, Listing};
use super::store::{
    Durability, Fence, LiveQueues, Opened, QueueBackend, QueueId, QueueStore, Row, Stored,
    StoredQueue,
};
use crate::modules::director::config::QueueTables;
use crate::modules::hub::wire::DataEvent;
use async_trait::async_trait;
use flwrs_core::postgres::deadpool_postgres::{GenericClient, Pool};
use flwrs_core::postgres::tokio_postgres::types::ToSql;
use flwrs_core::store::{PostgresStore, StoreError};
use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::OnceCell;

/// The registry (and the sequence), whatever the layout.
const REGISTRY: &str = "
CREATE SEQUENCE IF NOT EXISTS queue_seq;
CREATE TABLE IF NOT EXISTS queues (
    id         BIGINT  GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    store      TEXT    NOT NULL,
    scene_id   TEXT    NOT NULL,
    node_id    TEXT    NOT NULL,
    durable    BOOLEAN NOT NULL,
    layout     TEXT    NOT NULL DEFAULT 'shared' CHECK (layout IN ('shared', 'per_queue'))
);
ALTER TABLE queues ADD COLUMN IF NOT EXISTS layout TEXT NOT NULL DEFAULT 'shared'
    CHECK (layout IN ('shared', 'per_queue'));
CREATE INDEX IF NOT EXISTS queues__node_idx ON queues (store, scene_id, node_id);
CREATE TABLE IF NOT EXISTS scene_fences (
    store    TEXT   NOT NULL,
    scene_id TEXT   NOT NULL,
    epoch    BIGINT NOT NULL,
    PRIMARY KEY (store, scene_id)
);
";

/// The shared layout's tables: what a role without the right to create
/// tables needs made for it beforehand (with [`REGISTRY`]).
pub(crate) const SHARED_TABLES: &str = "
CREATE TABLE IF NOT EXISTS durable_events (
    queue_id     BIGINT NOT NULL REFERENCES queues (id) ON DELETE CASCADE,
    seq          BIGINT NOT NULL DEFAULT nextval('queue_seq'),
    enqueue_time BIGINT NOT NULL,
    size         BIGINT NOT NULL,
    header       BYTEA  NOT NULL,
    event        BYTEA  NOT NULL,
    PRIMARY KEY (queue_id, seq)
);
CREATE UNLOGGED TABLE IF NOT EXISTS spill_events (
    queue_id     BIGINT NOT NULL,
    seq          BIGINT NOT NULL DEFAULT nextval('queue_seq'),
    enqueue_time BIGINT NOT NULL,
    size         BIGINT NOT NULL,
    header       BYTEA  NOT NULL,
    event        BYTEA  NOT NULL,
    PRIMARY KEY (queue_id, seq)
);
";

/// A per-queue table emptied is truncated from this size on (with its
/// TOAST data and index).
const COMPACT_BYTES: i64 = 1024 * 1024;

/// Serializes `init` across servers sharing the schema.
const INIT_LOCK: &str =
    "SELECT pg_advisory_xact_lock(hashtextextended('flwrs-queues:' || current_schema(), 0))";

fn pg(e: impl Into<StoreError>) -> StoreError {
    e.into()
}

fn layout_name(tables: QueueTables) -> &'static str {
    match tables {
        QueueTables::PerQueue => "per_queue",
        QueueTables::Shared => "shared",
    }
}

/// A fenced queue's scene and the epoch its writes go under.
#[derive(Clone, Debug)]
struct FenceKey {
    store: String,
    scene: String,
    epoch: i64,
}

fn fenced(scene: &str, ours: i64, theirs: Option<i64>) -> StoreError {
    StoreError::Fenced(match theirs {
        Some(theirs) => format!(
            "scene {scene}'s queues are written under lease epoch {theirs} now, this instance's is {ours}: \
             the scene runs on another instance"
        ),
        None if ours < 1 => format!("this instance holds no lease on scene {scene}"),
        None => format!("scene {scene}'s queues are gone"),
    })
}

/// Raises the scene's fence to `epoch` (in the caller's transaction, which
/// then holds it until it ends), or refuses a lower one.
async fn claim(
    c: &impl GenericClient,
    store: &str,
    scene: &str,
    epoch: i64,
) -> Result<(), StoreError> {
    if epoch < 1 {
        return Err(fenced(scene, epoch, None));
    }
    let now: i64 = c
        .query_one(
            "INSERT INTO scene_fences (store, scene_id, epoch) VALUES ($1, $2, $3) \
             ON CONFLICT (store, scene_id) DO UPDATE SET epoch = GREATEST(scene_fences.epoch, EXCLUDED.epoch) \
             RETURNING epoch",
            &[&store, &scene, &epoch],
        )
        .await
        .map_err(pg)?
        .get(0);
    if now == epoch {
        Ok(())
    } else {
        Err(fenced(scene, epoch, Some(now)))
    }
}

/// Whether the fence still stands at the key's epoch; read `FOR SHARE`, so
/// it can't be raised before the caller's transaction ends.
async fn check(c: &impl GenericClient, key: &FenceKey) -> Result<(), StoreError> {
    let now: Option<i64> = c
        .query_opt(
            "SELECT epoch FROM scene_fences WHERE store = $1 AND scene_id = $2 FOR SHARE",
            &[&key.store, &key.scene],
        )
        .await
        .map_err(pg)?
        .map(|r| r.get(0));
    if now == Some(key.epoch) {
        Ok(())
    } else {
        Err(fenced(&key.scene, key.epoch, now))
    }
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
    fn from_row(id: i64, durable: bool, layout: &str) -> Self {
        Self {
            id,
            durable,
            per_queue: layout == "per_queue",
        }
    }

    fn table(&self) -> String {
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

    /// The column list and value prefix of an insert.
    fn insert(&self) -> (&'static str, String) {
        if self.per_queue {
            ("(enqueue_time, size, header, event)", String::new())
        } else {
            (
                "(queue_id, enqueue_time, size, header, event)",
                format!("{}, ", self.id),
            )
        }
    }

    /// Creates its table (per-queue layout).
    async fn create(&self, c: &impl GenericClient, describe: &str) -> Result<(), StoreError> {
        if !self.per_queue {
            return Ok(());
        }
        let table = self.table();
        let unlogged = if self.durable { "" } else { "UNLOGGED " };
        c.batch_execute(&format!(
            "CREATE {unlogged}TABLE {table} (
                seq          BIGINT PRIMARY KEY DEFAULT nextval('queue_seq'),
                enqueue_time BIGINT NOT NULL,
                size         BIGINT NOT NULL,
                header       BYTEA  NOT NULL,
                event        BYTEA  NOT NULL
            );
            COMMENT ON TABLE {table} IS '{}';",
            describe.replace('\'', "''")
        ))
        .await
        .map_err(pg)
    }

    /// How many events it holds.
    async fn count(&self, c: &impl GenericClient) -> Result<u64, StoreError> {
        let n: i64 = c
            .query_one(
                &format!(
                    "SELECT COUNT(*) FROM {} WHERE {}",
                    self.table(),
                    self.scope()
                ),
                &[],
            )
            .await
            .map_err(pg)?
            .get(0);
        Ok(u64::try_from(n).unwrap_or(0))
    }

    /// Drops its events (its table, per queue) and its registry row;
    /// returns how many events went.
    async fn drop(&self, c: &impl GenericClient) -> Result<u64, StoreError> {
        let n = if self.per_queue {
            let n = self.count(c).await?;
            c.batch_execute(&format!("DROP TABLE IF EXISTS {}", self.table()))
                .await
                .map_err(pg)?;
            n
        } else {
            c.execute(
                &format!("DELETE FROM {} WHERE {}", self.table(), self.scope()),
                &[],
            )
            .await
            .map_err(pg)?
        };
        c.execute("DELETE FROM queues WHERE id = $1", &[&self.id])
            .await
            .map_err(pg)?;
        Ok(n)
    }
}

/// A Postgres store's node queues.
pub(crate) struct PostgresQueues {
    name: String,
    store: PostgresStore,
    schema: String,
    tables: QueueTables,
    pool: OnceCell<Pool>,
}

impl PostgresQueues {
    pub(crate) fn new(name: &str, store: PostgresStore, schema: &str, tables: QueueTables) -> Self {
        Self {
            name: name.to_string(),
            store,
            schema: schema.to_string(),
            tables,
            pool: OnceCell::new(),
        }
    }

    /// The pool (opened by `init`, or on first use).
    async fn pool(&self) -> Result<&Pool, StoreError> {
        self.pool
            .get_or_try_init(|| flwrs_core::postgres::open(&self.store, &self.schema))
            .await
    }

    /// Drops this store's queues matching `filter` (`$1` = the store);
    /// returns the events they held.
    async fn drop_where(
        &self,
        filter: &str,
        params: &[&(dyn ToSql + Sync)],
        claim_first: Option<(&str, i64)>,
    ) -> Result<u64, StoreError> {
        let mut client = self.pool().await?.get().await.map_err(pg)?;
        let tx = client.transaction().await.map_err(pg)?;
        if let Some((scene, epoch)) = claim_first {
            claim(&tx, &self.name, scene, epoch).await?;
        }
        let places: Vec<Place> = tx
            .query(
                &format!(
                    "SELECT id, durable, layout FROM queues WHERE store = $1 AND {filter} \
                     ORDER BY id FOR UPDATE"
                ),
                params,
            )
            .await
            .map_err(pg)?
            .iter()
            .map(|r| Place::from_row(r.get(0), r.get(1), r.get(2)))
            .collect();
        let mut dropped = 0;
        for place in &places {
            dropped += place.drop(&tx).await?;
        }
        tx.commit().await.map_err(pg)?;
        Ok(dropped)
    }

    /// Whether the registry and the shared layout's tables are there, as
    /// this version has them (made by an administrator, or an earlier run).
    async fn shared_tables_exist(&self, c: &impl GenericClient) -> Result<bool, StoreError> {
        let row = c
            .query_one(
                "SELECT to_regclass('queue_seq') IS NOT NULL \
                     AND to_regclass('durable_events') IS NOT NULL AND to_regclass('spill_events') IS NOT NULL \
                     AND to_regclass('scene_fences') IS NOT NULL \
                     AND EXISTS (SELECT 1 FROM information_schema.columns \
                         WHERE table_schema = current_schema() AND table_name = 'queues' AND column_name = 'layout')",
                &[],
            )
            .await
            .map_err(pg)?;
        Ok(row.get(0))
    }
}

#[async_trait]
impl QueueBackend for PostgresQueues {
    fn name(&self) -> &str {
        &self.name
    }

    async fn init(&self) -> Result<(), StoreError> {
        let mut client = self.pool().await?.get().await.map_err(pg)?;
        // Nothing created when it's all there: a role that may not create
        // tables works with tables made for it (shared layout).
        let ready = self.shared_tables_exist(&client).await?;
        let tx = client.transaction().await.map_err(pg)?;
        tx.batch_execute(INIT_LOCK).await.map_err(pg)?;
        if !ready {
            let created = async {
                tx.batch_execute(REGISTRY).await?;
                tx.batch_execute(SHARED_TABLES).await
            }
            .await;
            if let Err(err) = created {
                return Err(StoreError::Unavailable(format!(
                    "store \"{}\": can't create the node queues' tables in schema {} ({err}); \
                     with [director] queue_tables = \"shared\", an administrator can create them \
                     beforehand (see the README)",
                    self.name, self.schema
                )));
            }
        }
        // Spill events whose queue is gone (a server killed mid-close).
        tx.batch_execute(
            "DELETE FROM spill_events s WHERE NOT EXISTS (SELECT 1 FROM queues q WHERE q.id = s.queue_id)",
        )
        .await
        .map_err(pg)?;
        tx.commit().await.map_err(pg)
    }

    async fn collect_garbage(&self, live: &LiveQueues) {
        let (scenes, nodes): (Vec<String>, Vec<String>) = live
            .iter()
            .flat_map(|(scene, nodes)| nodes.iter().map(move |n| (scene.clone(), n.clone())))
            .unzip();
        let dropped = self
            .drop_where(
                "(scene_id, node_id) NOT IN (SELECT * FROM unnest($2::text[], $3::text[]))",
                &[&self.name, &scenes, &nodes],
                None,
            )
            .await;
        // Fences of scenes that are gone.
        let live: Vec<&String> = live.keys().collect();
        let fences = async {
            let client = self.pool().await?.get().await.map_err(pg)?;
            client
                .execute(
                    "DELETE FROM scene_fences WHERE store = $1 AND NOT (scene_id = ANY($2))",
                    &[&self.name, &live],
                )
                .await
                .map_err(pg)
        }
        .await;
        if let Err(err) = fences {
            log::debug!(
                "Queues in store \"{}\": couldn't drop old fences: {err}",
                self.name
            );
        }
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
    }

    async fn prepare_scene(
        &self,
        scene: &str,
        durable: &HashSet<String>,
        fence: Fence,
    ) -> Result<(), StoreError> {
        let keep: Vec<&String> = durable.iter().collect();
        self.drop_where(
            "scene_id = $2 AND NOT (node_id = ANY($3) AND durable)",
            &[&self.name, &scene, &keep],
            fence.map(|epoch| (scene, epoch)),
        )
        .await?;
        Ok(())
    }

    async fn open(
        &self,
        queue: &QueueId,
        durability: Durability,
        adopt: bool,
    ) -> Result<Opened, StoreError> {
        let durable = durability == Durability::Durable;
        let layout = layout_name(self.tables);
        let describe = format!("{}/{} in store \"{}\"", queue.scene, queue.node, self.name);
        let pool = self.pool().await?.clone();
        let mut client = pool.get().await.map_err(pg)?;
        let tx = client.transaction().await.map_err(pg)?;
        if let Some(epoch) = queue.fence {
            claim(&tx, &self.name, &queue.scene, epoch).await?;
        }
        let existing: Vec<Place> = if adopt {
            tx.query(
                "SELECT id, durable, layout FROM queues \
                 WHERE store = $1 AND scene_id = $2 AND node_id = $3 AND durable = $4 \
                 ORDER BY id FOR UPDATE",
                &[&self.name, &queue.scene, &queue.node, &durable],
            )
            .await
            .map_err(pg)?
            .iter()
            .map(|r| Place::from_row(r.get(0), r.get(1), r.get(2)))
            .collect()
        } else {
            vec![]
        };
        // The oldest queue, if it's in today's layout; else a new one, and
        // everything kept is copied into it.
        let (place, merge) = match existing.split_first() {
            Some((first, rest)) if first.per_queue == (self.tables == QueueTables::PerQueue) => {
                (first.clone(), rest.to_vec())
            }
            _ => {
                let id: i64 = tx
                    .query_one(
                        "INSERT INTO queues (store, scene_id, node_id, durable, layout) \
                         VALUES ($1, $2, $3, $4, $5) RETURNING id",
                        &[&self.name, &queue.scene, &queue.node, &durable, &layout],
                    )
                    .await
                    .map_err(pg)?
                    .get(0);
                let place = Place::from_row(id, durable, layout);
                place.create(&tx, &describe).await.map_err(|err| {
                    StoreError::Unavailable(format!(
                        "store \"{}\": can't create queue table {} in schema {} ({err}); \
                         [director] queue_tables = \"shared\" needs no new tables",
                        self.name,
                        place.table(),
                        self.schema
                    ))
                })?;
                (place, existing)
            }
        };
        // Merged in order, renumbered after the target's own rows.
        let (columns, prefix) = place.insert();
        for other in &merge {
            tx.execute(
                &format!(
                    "INSERT INTO {} {columns} SELECT {prefix}enqueue_time, size, header, event \
                     FROM {} WHERE {} ORDER BY seq",
                    place.table(),
                    other.table(),
                    other.scope()
                ),
                &[],
            )
            .await
            .map_err(pg)?;
            other.drop(&tx).await?;
        }
        let totals = tx
            .query_one(
                &format!(
                    "SELECT COUNT(*), COALESCE(SUM(size), 0)::bigint, COALESCE(MAX(seq), 0) \
                     FROM {} WHERE {}",
                    place.table(),
                    place.scope()
                ),
                &[],
            )
            .await
            .map_err(pg)?;
        tx.commit().await.map_err(pg)?;
        let (rows, bytes, max_seq): (i64, i64, i64) = (totals.get(0), totals.get(1), totals.get(2));
        Ok(Opened {
            rows: u64::try_from(rows).unwrap_or(0),
            bytes: u64::try_from(bytes).unwrap_or(0),
            max_seq,
            store: Box::new(PostgresQueue::new(
                pool,
                place,
                describe,
                queue.fence.map(|epoch| FenceKey {
                    store: self.name.clone(),
                    scene: queue.scene.clone(),
                    epoch,
                }),
            )),
        })
    }

    async fn drop_stored(
        &self,
        scene: &str,
        node: Option<&str>,
        fence: Fence,
    ) -> Result<u64, StoreError> {
        self.drop_where(
            "scene_id = $2 AND ($3::text IS NULL OR node_id = $3)",
            &[&self.name, &scene, &node],
            fence.map(|epoch| (scene, epoch)),
        )
        .await
    }

    async fn stored(&self) -> Result<Stored, StoreError> {
        let client = self.pool().await?.get().await.map_err(pg)?;
        let queues = client
            .query(
                "SELECT id, scene_id, node_id, durable FROM queues WHERE store = $1 ORDER BY id",
                &[&self.name],
            )
            .await
            .map_err(pg)?
            .iter()
            .map(|r| StoredQueue {
                id: r.get(0),
                scene: r.get(1),
                node: r.get(2),
                durable: r.get(3),
            })
            .collect();
        let fences = client
            .query(
                "SELECT scene_id, epoch FROM scene_fences WHERE store = $1",
                &[&self.name],
            )
            .await
            .map_err(pg)?
            .iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        Ok(Stored { queues, fences })
    }

    async fn collect(
        &self,
        queues: &[StoredQueue],
        fences: &[(String, i64)],
    ) -> Result<u64, StoreError> {
        let ids: Vec<i64> = queues.iter().map(|q| q.id).collect();
        let dropped = if ids.is_empty() {
            0
        } else {
            self.drop_where("id = ANY($2)", &[&self.name, &ids], None)
                .await?
        };
        if !fences.is_empty() {
            let (scenes, epochs): (Vec<&str>, Vec<i64>) =
                fences.iter().map(|(s, e)| (s.as_str(), *e)).unzip();
            let client = self.pool().await?.get().await.map_err(pg)?;
            client
                .execute(
                    "DELETE FROM scene_fences f USING unnest($2::text[], $3::bigint[]) AS g(scene_id, epoch) \
                     WHERE f.store = $1 AND f.scene_id = g.scene_id AND f.epoch = g.epoch",
                    &[&self.name, &scenes, &epochs],
                )
                .await
                .map_err(pg)?;
        }
        Ok(dropped)
    }

    async fn scene_stopped(&self, _scene: &str) {
        // No per-scene structures: tables and rows are the queues'.
    }

    async fn remove_scene(&self, scene: &str) {
        let removed = async {
            self.drop_where("scene_id = $2", &[&self.name, &scene], None)
                .await?;
            let client = self.pool().await?.get().await.map_err(pg)?;
            client
                .execute(
                    "DELETE FROM scene_fences WHERE store = $1 AND scene_id = $2",
                    &[&self.name, &scene],
                )
                .await
                .map_err(pg)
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

/// One queue's events, with its statements made once.
struct PostgresQueue {
    pool: Pool,
    place: Place,
    /// Cluster mode: checked by every write.
    fence: Option<FenceKey>,
    /// Refused once: every later write is too, without asking.
    fenced_off: std::sync::atomic::AtomicBool,
    describe: String,
    insert: String,
    read_range: String,
    list: String,
    delete_through: String,
    delete: String,
}

impl PostgresQueue {
    fn new(pool: Pool, place: Place, describe: String, fence: Option<FenceKey>) -> Self {
        let (table, scope) = (place.table(), place.scope());
        let (columns, prefix) = place.insert();
        Self {
            insert: format!(
                "INSERT INTO {table} {columns} \
                 SELECT {prefix}$1, s, h, e FROM unnest($2::bigint[], $3::bytea[], $4::bytea[]) \
                     WITH ORDINALITY AS t(s, h, e, i) ORDER BY i \
                 RETURNING seq"
            ),
            read_range: format!(
                "SELECT seq, size, header, event FROM {table} \
                 WHERE {scope} AND seq >= $1 AND seq <= $2 ORDER BY seq"
            ),
            list: format!(
                "SELECT seq, size FROM {table} WHERE {scope} AND seq > $1 ORDER BY seq LIMIT $2"
            ),
            delete_through: format!("DELETE FROM {table} WHERE {scope} AND seq <= $1"),
            delete: format!("DELETE FROM {table} WHERE {scope} AND seq = ANY($1)"),
            describe: format!("{describe} ({table})"),
            pool,
            place,
            fence,
            fenced_off: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Before a write, in its transaction: the fence still stands (nothing
    /// to check without one).
    async fn check_fence(&self, c: &impl GenericClient) -> Result<(), StoreError> {
        let Some(key) = &self.fence else {
            return Ok(());
        };
        use std::sync::atomic::Ordering::Relaxed;
        if self.fenced_off.load(Relaxed) {
            return Err(fenced(&key.scene, key.epoch, None));
        }
        let checked = check(c, key).await;
        if let Err(StoreError::Fenced(_)) = &checked {
            self.fenced_off.store(true, Relaxed);
        }
        checked
    }

    /// Runs one statement as a write: alone without a fence, else in a
    /// transaction after the fence's check.
    async fn write(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<(), StoreError> {
        let mut client = self.pool.get().await.map_err(pg)?;
        if self.fence.is_none() {
            let statement = client.prepare_cached(sql).await.map_err(pg)?;
            client.execute(&statement, params).await.map_err(pg)?;
            return Ok(());
        }
        let tx = client.transaction().await.map_err(pg)?;
        self.check_fence(&tx).await?;
        let statement = tx.prepare_cached(sql).await.map_err(pg)?;
        tx.execute(&statement, params).await.map_err(pg)?;
        tx.commit().await.map_err(pg)
    }
}

#[async_trait]
impl QueueStore for PostgresQueue {
    fn describe(&self) -> String {
        self.describe.clone()
    }

    async fn append(&self, batch: &[(&DataEvent, usize)]) -> Result<Vec<i64>, StoreError> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
        let sizes: Vec<i64> = batch
            .iter()
            .map(|(_, size)| i64::try_from(*size).unwrap_or(i64::MAX))
            .collect();
        let headers: Vec<Vec<u8>> = batch.iter().map(|(e, _)| encode_header(e)).collect();
        let bodies: Vec<&[u8]> = batch.iter().map(|(e, _)| &e.body[..]).collect();
        let mut client = self.pool.get().await.map_err(pg)?;
        let tx = client.transaction().await.map_err(pg)?;
        self.check_fence(&tx).await?;
        if !self.place.durable {
            // Overflow only: no need to wait for the flush.
            tx.batch_execute("SET LOCAL synchronous_commit = off")
                .await
                .map_err(pg)?;
        }
        let statement = tx.prepare_cached(&self.insert).await.map_err(pg)?;
        let mut seqs: Vec<i64> = tx
            .query(&statement, &[&now, &sizes, &headers, &bodies])
            .await
            .map_err(pg)?
            .iter()
            .map(|r| r.get(0))
            .collect();
        tx.commit().await.map_err(pg)?;
        // Numbered in insert order; RETURNING's own order isn't promised.
        seqs.sort_unstable();
        Ok(seqs)
    }

    async fn read_range(&self, first: i64, last: i64) -> Result<Vec<Row>, StoreError> {
        let client = self.pool.get().await.map_err(pg)?;
        let statement = client.prepare_cached(&self.read_range).await.map_err(pg)?;
        let rows = client
            .query(&statement, &[&first, &last])
            .await
            .map_err(pg)?;
        Ok(rows
            .iter()
            .map(|r| {
                let (seq, size): (i64, i64) = (r.get(0), r.get(1));
                let header: &[u8] = r.get(2);
                let event = decode(header, r.get::<_, Vec<u8>>(3));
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
        let client = self.pool.get().await.map_err(pg)?;
        let statement = client.prepare_cached(&self.list).await.map_err(pg)?;
        let mut out = Vec::new();
        let (mut after, mut bytes) = (listing.after, 0u64);
        loop {
            let chunk = listing.max_rows.saturating_sub(out.len()).min(LIST_CHUNK);
            if chunk == 0 {
                break;
            }
            let limit = i64::try_from(chunk).unwrap_or(i64::MAX);
            let rows = client
                .query(&statement, &[&after, &limit])
                .await
                .map_err(pg)?;
            let done = rows.len() < chunk;
            for r in rows {
                let (seq, size): (i64, i64) = (r.get(0), r.get(1));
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
        self.write(&self.delete_through, &[&last]).await
    }

    async fn delete(&self, seqs: &[i64]) -> Result<(), StoreError> {
        if seqs.is_empty() {
            return Ok(());
        }
        self.write(&self.delete, &[&seqs]).await
    }

    async fn compact(&self) {
        // Its own table: emptied, it gives its file's space back at once.
        // Only once it has grown (a queue that keeps up empties after every
        // batch; truncating that each time would churn the catalog), and
        // only if it's still empty (the queue's task is the only writer).
        if !self.place.per_queue {
            return; // autovacuum, shared with the other queues
        }
        let table = self.place.table();
        let truncated = async {
            let mut client = self.pool.get().await.map_err(pg)?;
            let tx = client.transaction().await.map_err(pg)?;
            self.check_fence(&tx).await?;
            let size: i64 = tx
                .query_one(&format!("SELECT pg_total_relation_size('{table}')"), &[])
                .await
                .map_err(pg)?
                .get(0);
            if size >= COMPACT_BYTES && self.place.count(&tx).await? == 0 {
                tx.batch_execute(&format!("TRUNCATE {table}"))
                    .await
                    .map_err(pg)?;
            }
            tx.commit().await.map_err(pg)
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
            let mut client = self.pool.get().await.map_err(pg)?;
            let tx = client.transaction().await.map_err(pg)?;
            self.check_fence(&tx).await?;
            self.place.drop(&tx).await?;
            tx.commit().await.map_err(pg)
        }
        .await;
        if let Err(err) = dropped {
            log::warn!("Queue {}: couldn't drop it: {err}", self.describe);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const LAYOUTS: [QueueTables; 2] = [QueueTables::PerQueue, QueueTables::Shared];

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
        }
    }

    /// A fresh schema's name, dropped with it.
    fn fresh_schema() -> flwrs_core::testing::Named {
        match flwrs_core::postgres::test_store() {
            Some(store) => {
                flwrs_core::testing::Named::new(flwrs_core::postgres::test_schema(&store))
            }
            None => flwrs_core::testing::Named::plain(flwrs_core::testing::test_name()),
        }
    }

    /// A backend of `tables` layout on `schema`, initialised.
    async fn backend(name: &str, schema: &str, tables: QueueTables) -> Option<PostgresQueues> {
        let store = flwrs_core::postgres::test_store()?;
        let q = PostgresQueues::new(name, store, schema, tables);
        q.init().await.unwrap();
        Some(q)
    }

    /// Two stores' backends on one fresh schema (dropped with the third), if
    /// `FLWRS_TEST_POSTGRES` names a server.
    async fn backends(
        tables: QueueTables,
    ) -> Option<(PostgresQueues, PostgresQueues, flwrs_core::testing::Named)> {
        let schema = fresh_schema();
        Some((
            backend("a", &schema, tables).await?,
            backend("b", &schema, tables).await?,
            schema,
        ))
    }

    /// The per-queue tables in the backend's schema.
    async fn queue_tables(q: &PostgresQueues) -> Vec<String> {
        let client = q.pool().await.unwrap().get().await.unwrap();
        client
            .query(
                "SELECT c.relname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = current_schema() AND c.relkind = 'r' AND c.relname LIKE 'queue\\_%' \
                 ORDER BY c.relname",
                &[],
            )
            .await
            .unwrap()
            .iter()
            .map(|r| r.get(0))
            .collect()
    }

    async fn keep(q: &PostgresQueues, scene: &str, node: &str, n: usize) {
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
        for tables in LAYOUTS {
            let Some((q, _, _schema)) = backends(tables).await else {
                return;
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
                assert_eq!(bodies(&rows), ["2", "4"], "{tables:?}");
                // Emptied: compacting keeps the queue usable.
                opened.store.delete_through(i64::MAX).await.unwrap();
                opened.store.compact().await;
                let again = opened.store.append(&batch[..1]).await.unwrap();
                assert!(again[0] > seqs[4], "seqs go on after a truncate");
                opened.store.close(true).await;
            }
            assert_eq!(
                q.drop_stored("s", None, None).await.unwrap(),
                0,
                "closed with destroy: gone"
            );
            assert!(
                queue_tables(&q).await.is_empty(),
                "{tables:?}: tables dropped"
            );
        }
    }

    #[tokio::test]
    async fn each_queue_has_a_table_of_its_own() {
        let Some((q, _, _schema)) = backends(QueueTables::PerQueue).await else {
            return;
        };
        let one = q
            .open(&id("s", "n"), Durability::Durable, false)
            .await
            .unwrap();
        let two = q
            .open(&id("s", "n"), Durability::Spill, false)
            .await
            .unwrap();
        let tables = queue_tables(&q).await;
        assert_eq!(tables.len(), 2, "{tables:?}");
        assert!(
            one.store.describe().contains("s/n"),
            "{}",
            one.store.describe()
        );
        let client = q.pool().await.unwrap().get().await.unwrap();
        let kinds: Vec<(String, String, Option<String>)> = client
            .query(
                "SELECT c.relname, c.relpersistence::text, obj_description(c.oid, 'pg_class') \
                 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = current_schema() AND c.relname = ANY($1) ORDER BY c.relname",
                &[&tables],
            )
            .await
            .unwrap()
            .iter()
            .map(|r| (r.get(0), r.get(1), r.get(2)))
            .collect();
        // The durable queue was opened first: logged; the spill one unlogged.
        assert_eq!(kinds[0].1, "p");
        assert_eq!(kinds[1].1, "u");
        assert!(
            kinds
                .iter()
                .all(|k| k.2.as_deref() == Some("s/n in store \"a\"")),
            "{kinds:?}"
        );
        two.store.close(true).await;
        assert_eq!(queue_tables(&q).await.len(), 1);
        drop(client);
        one.store.close(false).await;
        assert_eq!(q.drop_stored("s", None, None).await.unwrap(), 0);
        assert!(queue_tables(&q).await.is_empty());
    }

    #[tokio::test]
    async fn an_emptied_table_that_grew_is_truncated() {
        let Some((q, _, _schema)) = backends(QueueTables::PerQueue).await else {
            return;
        };
        let opened = q
            .open(&id("s", "n"), Durability::Spill, false)
            .await
            .unwrap();
        let size = |table: String| {
            let q = &q;
            async move {
                let client = q.pool().await.unwrap().get().await.unwrap();
                let size: i64 = client
                    .query_one(&format!("SELECT pg_total_relation_size('{table}')"), &[])
                    .await
                    .unwrap()
                    .get(0);
                size
            }
        };
        let table = queue_tables(&q).await.remove(0);
        // Small: left as it is.
        let small = event(1);
        opened.store.append(&[(&small, 1)]).await.unwrap();
        opened.store.delete_through(i64::MAX).await.unwrap();
        opened.store.compact().await;
        let empty = size(table.clone()).await;
        assert!(empty > 0);
        // Grown past the threshold: truncated.
        let big = DataEvent {
            // Incompressible, so it takes its room in TOAST.
            body: {
                let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
                (0..64 * 1024)
                    .map(|_| {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        (x >> 32) as u8
                    })
                    .collect::<Vec<u8>>()
                    .into()
            },
            ..Default::default()
        };
        let batch: Vec<(&DataEvent, usize)> = (0..40).map(|_| (&big, 64 * 1024)).collect();
        opened.store.append(&batch).await.unwrap();
        opened.store.delete_through(i64::MAX).await.unwrap();
        opened.store.compact().await;
        assert!(
            size(table).await <= empty,
            "truncated back to an empty table's size"
        );
        opened.store.close(true).await;
    }

    #[tokio::test]
    async fn adopting_merges_a_nodes_queues_in_order() {
        for tables in LAYOUTS {
            let Some((q, _, _schema)) = backends(tables).await else {
                return;
            };
            keep(&q, "scene", "n", 2).await;
            // A second queue, as one a reload replaced leaves.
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
            assert_eq!(bodies(&rows), ["0", "1", "10", "11"], "{tables:?}");
            assert_eq!(rows.last().unwrap().seq, adopted.max_seq);
            adopted.store.close(false).await;
            if tables == QueueTables::PerQueue {
                assert_eq!(queue_tables(&q).await.len(), 1, "merged tables dropped");
            }
        }
    }

    #[tokio::test]
    async fn writes_of_a_previous_owner_are_fenced() {
        for tables in LAYOUTS {
            let schema = fresh_schema();
            let Some(old) = backend("s", &schema, tables).await else {
                return;
            };
            let new = backend("s", &schema, tables).await.unwrap();
            super::super::store::check_fencing(&old, &new).await;
        }
    }

    #[tokio::test]
    async fn collection_drops_only_what_was_listed() {
        for tables in LAYOUTS {
            let schema = fresh_schema();
            let Some(old) = backend("s", &schema, tables).await else {
                return;
            };
            let new = backend("s", &schema, tables).await.unwrap();
            super::super::store::check_collecting(&old, &new).await;
        }
    }

    #[tokio::test]
    async fn a_durable_queue_survives_a_change_of_layout() {
        let schema = fresh_schema();
        for (from, to) in [
            (QueueTables::Shared, QueueTables::PerQueue),
            (QueueTables::PerQueue, QueueTables::Shared),
        ] {
            let Some(before) = backend("a", &schema, from).await else {
                return;
            };
            keep(&before, "scene", "n", 2).await;
            let after = backend("a", &schema, to).await.unwrap();
            let adopted = after
                .open(&id("scene", "n"), Durability::Durable, true)
                .await
                .unwrap();
            let rows = adopted.store.read_range(0, i64::MAX).await.unwrap();
            assert_eq!(bodies(&rows), ["0", "1"], "{from:?} → {to:?}");
            assert!(
                adopted.store.describe().contains("queue_") == (to == QueueTables::PerQueue),
                "{}",
                adopted.store.describe()
            );
            adopted.store.close(true).await;
        }
    }

    #[tokio::test]
    async fn shared_tables_made_beforehand_need_no_ddl() {
        let Some(store) = flwrs_core::postgres::test_store() else {
            return;
        };
        let schema = fresh_schema();
        let role = format!("r_{}", &schema[5..]);
        // An administrator makes the schema and the tables, and a role that
        // may only use them.
        // The README's script, as it's written there.
        let readme = include_str!("../../../../../README.md");
        let start = readme
            .find("CREATE SCHEMA flwrs_queues;")
            .expect("the README's script");
        let script = &readme[start..start + readme[start..].find("```").unwrap()];
        let admin = flwrs_core::postgres::open(&store, "public").await.unwrap();
        let client = admin.get().await.unwrap();
        client
            .batch_execute(&format!("CREATE ROLE {role} LOGIN PASSWORD 'pw';"))
            .await
            .unwrap();
        client
            .batch_execute(
                &script
                    .replace("flwrs_queues", &schema)
                    .replace(" TO flwrs;", &format!(" TO {role};")),
            )
            .await
            .unwrap();
        let mut limited = store.clone();
        limited.url = {
            let mut url = url::Url::parse(&store.url).unwrap();
            url.set_username(&role).unwrap();
            url.set_password(Some("pw")).unwrap();
            url.to_string()
        };
        limited.password = None;
        limited.password_file = None;

        let shared = PostgresQueues::new("a", limited.clone(), &schema, QueueTables::Shared);
        shared.init().await.unwrap();
        keep(&shared, "scene", "n", 3).await;
        let adopted = shared
            .open(&id("scene", "n"), Durability::Durable, true)
            .await
            .unwrap();
        assert_eq!(adopted.rows, 3);
        adopted.store.close(true).await;

        // Per queue needs CREATE: refused when the queue opens.
        let per_queue = PostgresQueues::new("a", limited, &schema, QueueTables::PerQueue);
        per_queue.init().await.unwrap();
        assert!(
            per_queue
                .open(&id("scene", "m"), Durability::Durable, false)
                .await
                .is_err()
        );

        client
            .batch_execute(&format!("DROP SCHEMA {schema} CASCADE; DROP ROLE {role};"))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stores_sharing_a_schema_keep_to_their_own_queues() {
        for tables in LAYOUTS {
            let Some((a, b, _schema)) = backends(tables).await else {
                return;
            };
            keep(&a, "scene", "n", 2).await;
            keep(&b, "scene", "n", 3).await;
            keep(&a, "scene", "gone", 1).await;
            keep(&a, "old-scene", "n", 1).await;

            // b's garbage collection and prepare don't touch a's queues.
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
                "b's own prepare dropped it"
            );
            // A durable node's queue survives its scene's prepare.
            a.prepare_scene("scene", &HashSet::from(["n".to_string()]), None)
                .await
                .unwrap();
            assert_eq!(
                a.drop_stored("scene", Some("n"), None).await.unwrap(),
                2,
                "{tables:?}"
            );
            assert!(queue_tables(&a).await.is_empty(), "{tables:?}");
        }
    }
}
