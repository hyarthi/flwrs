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
//! In cluster mode queues are fenced ([`Fence`]): `slot_fences` keeps the
//! highest lease epoch seen per scene and slot (rows carry their slot);
//! opening a queue, preparing its scene or taking slots over raises them (or
//! is refused under a lower one), and each write of a fenced queue first
//! reads its slots' fences `FOR SHARE` in its transaction, so a raise waits
//! for writes under way and every later write of the old owner is refused.
//! The registry names the instance that opened each queue (`owner`), so a
//! spread scene's fresh start adopts only its own instance's queues, and
//! collection knows a gone instance's.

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
use flwrs_core::postgres::tokio_postgres::types::ToSql;
use flwrs_core::postgres::{GenericClient, Pool};
use flwrs_core::store::{PostgresStore, StoreError};
use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::OnceCell;

/// The registry (and the sequence), whatever the layout.
const REGISTRY: &str = "
CREATE SEQUENCE IF NOT EXISTS ~.queue_seq;
CREATE TABLE IF NOT EXISTS ~.queues (
    id         BIGINT  GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    store      TEXT    NOT NULL,
    scene_id   TEXT    NOT NULL,
    node_id    TEXT    NOT NULL,
    durable    BOOLEAN NOT NULL,
    layout     TEXT    NOT NULL DEFAULT 'shared' CHECK (layout IN ('shared', 'per_queue'))
);
ALTER TABLE ~.queues ADD COLUMN IF NOT EXISTS layout TEXT NOT NULL DEFAULT 'shared'
    CHECK (layout IN ('shared', 'per_queue'));
ALTER TABLE ~.queues ADD COLUMN IF NOT EXISTS owner TEXT;
CREATE TABLE IF NOT EXISTS ~.dedup_keys (
    store     TEXT   NOT NULL,
    scene_id  TEXT   NOT NULL,
    node_id   TEXT   NOT NULL,
    dedup_key BYTEA  NOT NULL,
    seen_time BIGINT NOT NULL,
    PRIMARY KEY (store, scene_id, node_id, dedup_key)
);
CREATE INDEX IF NOT EXISTS dedup_keys__seen_time_idx ON ~.dedup_keys (store, scene_id, node_id, seen_time);
CREATE INDEX IF NOT EXISTS queues__node_idx ON ~.queues (store, scene_id, node_id);
CREATE TABLE IF NOT EXISTS ~.pull_queues (
    id       BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    store    TEXT   NOT NULL,
    scene_id TEXT   NOT NULL,
    node_id  TEXT   NOT NULL,
    layout   TEXT   NOT NULL CHECK (layout IN ('shared', 'per_queue')),
    UNIQUE (store, scene_id, node_id)
);
CREATE TABLE IF NOT EXISTS ~.pull_fences (
    queue_id BIGINT  NOT NULL REFERENCES ~.pull_queues (id) ON DELETE CASCADE,
    part     INTEGER NOT NULL,
    epoch    BIGINT  NOT NULL,
    PRIMARY KEY (queue_id, part)
);
CREATE TABLE IF NOT EXISTS ~.pull_readers (
    queue_id BIGINT NOT NULL REFERENCES ~.pull_queues (id) ON DELETE CASCADE,
    reader      TEXT        NOT NULL,
    seq         BIGINT      NOT NULL,
    update_time TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (queue_id, reader)
);
CREATE TABLE IF NOT EXISTS ~.pull_depths (
    queue_id   BIGINT      NOT NULL PRIMARY KEY REFERENCES ~.pull_queues (id) ON DELETE CASCADE,
    events     BIGINT      NOT NULL DEFAULT 0,
    bytes      BIGINT      NOT NULL DEFAULT 0,
    count_time TIMESTAMPTZ NOT NULL DEFAULT '1970-01-01T00:00:00Z'
);
CREATE TABLE IF NOT EXISTS ~.slot_fences (
    store    TEXT    NOT NULL,
    scene_id TEXT    NOT NULL,
    slot     INTEGER NOT NULL,
    epoch    BIGINT  NOT NULL,
    PRIMARY KEY (store, scene_id, slot)
);
";

/// The shared layout's tables: what a role without the right to create
/// tables needs made for it beforehand (with [`REGISTRY`]).
pub(crate) const SHARED_TABLES: &str = "
CREATE TABLE IF NOT EXISTS ~.durable_events (
    queue_id     BIGINT  NOT NULL REFERENCES ~.queues (id) ON DELETE CASCADE,
    seq          BIGINT  NOT NULL DEFAULT nextval('~.queue_seq'),
    enqueue_time BIGINT  NOT NULL,
    size         BIGINT  NOT NULL,
    header       BYTEA   NOT NULL,
    event        BYTEA   NOT NULL,
    slot         INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (queue_id, seq)
);
CREATE UNLOGGED TABLE IF NOT EXISTS ~.spill_events (
    queue_id     BIGINT  NOT NULL,
    seq          BIGINT  NOT NULL DEFAULT nextval('~.queue_seq'),
    enqueue_time BIGINT  NOT NULL,
    size         BIGINT  NOT NULL,
    header       BYTEA   NOT NULL,
    event        BYTEA   NOT NULL,
    slot         INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (queue_id, seq)
);
ALTER TABLE ~.durable_events ADD COLUMN IF NOT EXISTS slot INTEGER NOT NULL DEFAULT 0;
ALTER TABLE ~.spill_events ADD COLUMN IF NOT EXISTS slot INTEGER NOT NULL DEFAULT 0;
CREATE TABLE IF NOT EXISTS ~.pull_events (
    queue_id     BIGINT      NOT NULL REFERENCES ~.pull_queues (id) ON DELETE CASCADE,
    seq          BIGINT      NOT NULL DEFAULT nextval('~.queue_seq'),
    enqueue_time BIGINT      NOT NULL,
    size         BIGINT      NOT NULL,
    header       BYTEA       NOT NULL,
    event        BYTEA       NOT NULL,
    attempt      INTEGER     NOT NULL,
    visible_time TIMESTAMPTZ NOT NULL DEFAULT now(),
    lease_token  TEXT,
    part         INTEGER     NOT NULL DEFAULT 0,
    PRIMARY KEY (queue_id, seq)
);
";

/// A per-queue table emptied is truncated from this size on (with its
/// TOAST data and index).
const COMPACT_BYTES: i64 = 1024 * 1024;

/// Serializes `init` across servers sharing the schema.
const INIT_LOCK: &str =
    "SELECT pg_advisory_xact_lock(hashtextextended('flwrs-queues:~schema~', 0))";

fn pg(e: impl Into<StoreError>) -> StoreError {
    e.into()
}

pub(super) fn layout_name(tables: QueueTables) -> &'static str {
    match tables {
        QueueTables::PerQueue => "per_queue",
        QueueTables::Shared => "shared",
    }
}

/// A fenced queue's store and scene, and what fences it.
#[derive(Clone, Debug)]
struct FenceKey {
    store: String,
    scene: String,
    fencing: Fencing,
}

/// Raises the fences of the slots `fencing` names (in the caller's
/// transaction, which then holds them until it ends), or refuses if any is
/// higher already. [`Fencing::Epoch`] raises every slot the scene has a
/// fence for (slot 0 at least).
async fn claim(
    c: &impl GenericClient,
    store: &str,
    scene: &str,
    fencing: &Fencing,
) -> Result<(), StoreError> {
    let wanted: Vec<(i32, i64)> = match fencing {
        Fencing::Held(_) => fencing.held(),
        Fencing::Epoch(epoch) => {
            let mut slots: Vec<i32> = c
                .query(
                    "SELECT slot FROM ~.slot_fences WHERE store = $1 AND scene_id = $2",
                    &[&store, &scene],
                )
                .await
                .map_err(pg)?
                .iter()
                .map(|r| r.get(0))
                .collect();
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
    c: &impl GenericClient,
    store: &str,
    scene: &str,
    slots: &[(i32, i64)],
) -> Result<(), StoreError> {
    if slots.is_empty() {
        return Ok(());
    }
    // Nothing raised under no lease.
    if let Some((slot, epoch)) = slots.iter().find(|(_, e)| *e < 1) {
        return Err(fenced(scene, *slot, *epoch, None));
    }
    let (numbers, epochs): (Vec<i32>, Vec<i64>) = slots.iter().copied().unzip();
    let now: Vec<(i32, i64)> = c
        .query(
            "INSERT INTO ~.slot_fences (store, scene_id, slot, epoch) \
             SELECT $1, $2, s, e FROM unnest($3::int[], $4::bigint[]) AS t(s, e) ORDER BY s \
             ON CONFLICT (store, scene_id, slot) DO UPDATE SET epoch = GREATEST(slot_fences.epoch, EXCLUDED.epoch) \
             RETURNING slot, epoch",
            &[&store, &scene, &numbers, &epochs],
        )
        .await
        .map_err(pg)?
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();
    claimed(scene, slots, &now)
}

/// Whether the fences of `slots` still stand at their epochs; read `FOR
/// SHARE`, so they can't be raised before the caller's transaction ends.
async fn check(
    c: &impl GenericClient,
    key: &FenceKey,
    slots: &[(i32, i64)],
) -> Result<(), StoreError> {
    if slots.is_empty() {
        return Ok(());
    }
    let numbers: Vec<i32> = slots.iter().map(|(s, _)| *s).collect();
    let now: Vec<(i32, i64)> = c
        .query(
            "SELECT slot, epoch FROM ~.slot_fences WHERE store = $1 AND scene_id = $2 AND slot = ANY($3) \
             ORDER BY slot FOR SHARE",
            &[&key.store, &key.scene, &numbers],
        )
        .await
        .map_err(pg)?
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();
    standing(&key.scene, slots, &now)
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

    /// The column list and value prefix of an insert.
    fn insert(&self) -> (&'static str, String) {
        if self.per_queue {
            ("(enqueue_time, size, header, event, slot)", String::new())
        } else {
            (
                "(queue_id, enqueue_time, size, header, event, slot)",
                format!("{}, ", self.id),
            )
        }
    }

    /// A per-queue table made before rows carried their slot gets the
    /// column (every row then in slot 0, as such a queue's were).
    async fn ensure_slot(&self, c: &impl GenericClient) -> Result<(), StoreError> {
        if !self.per_queue {
            return Ok(());
        }
        c.batch_execute(&format!(
            "ALTER TABLE {} ADD COLUMN IF NOT EXISTS slot INTEGER NOT NULL DEFAULT 0",
            self.table()
        ))
        .await
        .map_err(pg)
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
                seq          BIGINT PRIMARY KEY DEFAULT nextval('~.queue_seq'),
                enqueue_time BIGINT NOT NULL,
                size         BIGINT NOT NULL,
                header       BYTEA  NOT NULL,
                event        BYTEA  NOT NULL,
                slot         INTEGER NOT NULL DEFAULT 0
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
        c.execute("DELETE FROM ~.queues WHERE id = $1", &[&self.id])
            .await
            .map_err(pg)?;
        Ok(n)
    }
}

/// A Postgres store's node queues.
pub(crate) struct PostgresQueues {
    pub(super) name: String,
    store: PostgresStore,
    schema: String,
    pub(super) tables: QueueTables,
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
    pub(super) async fn pool(&self) -> Result<&Pool, StoreError> {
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
        claim_first: Option<(&str, &Fencing)>,
    ) -> Result<u64, StoreError> {
        let mut client = self.pool().await?.get().await.map_err(pg)?;
        let tx = client.transaction().await.map_err(pg)?;
        if let Some((scene, fencing)) = claim_first {
            claim(&tx, &self.name, scene, fencing).await?;
        }
        let places: Vec<Place> = tx
            .query(
                &format!(
                    "SELECT id, durable, layout FROM ~.queues WHERE store = $1 AND {filter} \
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
                "SELECT to_regclass('~.queue_seq') IS NOT NULL \
                     AND to_regclass('~.durable_events') IS NOT NULL AND to_regclass('~.spill_events') IS NOT NULL \
                     AND to_regclass('~.slot_fences') IS NOT NULL \
                     AND to_regclass('~.pull_queues') IS NOT NULL AND to_regclass('~.pull_events') IS NOT NULL \
                     AND to_regclass('~.pull_fences') IS NOT NULL AND to_regclass('~.pull_readers') IS NOT NULL \
                     AND to_regclass('~.pull_depths') IS NOT NULL AND to_regclass('~.dedup_keys') IS NOT NULL \
                     AND (SELECT COUNT(*) = 4 FROM information_schema.columns \
                         WHERE table_schema = '~schema~' AND ( \
                             (table_name = 'queues' AND column_name IN ('layout', 'owner')) \
                             OR (table_name = 'durable_events' AND column_name = 'slot') \
                             OR (table_name = 'pull_events' AND column_name = 'part')))",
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

    fn pull(&self) -> Option<&dyn super::pull::PullBackend> {
        Some(self)
    }

    fn dedup(&self) -> Option<&dyn super::dedup::DedupStore> {
        Some(self)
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
                     beforehand (see docs/storage.md)",
                    self.name, self.schema
                )));
            }
        }
        // Spill events whose queue is gone (a server killed mid-close).
        tx.batch_execute(
            "DELETE FROM ~.spill_events s WHERE NOT EXISTS (SELECT 1 FROM ~.queues q WHERE q.id = s.queue_id)",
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
                    "DELETE FROM ~.slot_fences WHERE store = $1 AND NOT (scene_id = ANY($2))",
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
            fence.as_ref().map(|f| (scene, f)),
        )
        .await?;
        Ok(())
    }

    async fn claim_slots(&self, scene: &str, slots: &[(i32, i64)]) -> Result<(), StoreError> {
        let mut client = self.pool().await?.get().await.map_err(pg)?;
        let tx = client.transaction().await.map_err(pg)?;
        claim_slots(&tx, &self.name, scene, slots).await?;
        tx.commit().await.map_err(pg)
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
        if let Some(fencing) = &queue.fence {
            claim(&tx, &self.name, &queue.scene, fencing).await?;
        }
        // A spread scene's other instances run their own queues of the
        // node: only this one's earlier ones are adopted whole.
        let owner: Option<&str> = queue.spread.then_some(()).and(queue.owner.as_deref());
        let existing: Vec<Place> = if adopt {
            tx.query(
                "SELECT id, durable, layout FROM ~.queues \
                 WHERE store = $1 AND scene_id = $2 AND node_id = $3 AND durable = $4 \
                     AND ($5::text IS NULL OR owner = $5) \
                 ORDER BY id FOR UPDATE",
                &[&self.name, &queue.scene, &queue.node, &durable, &owner],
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
                        "INSERT INTO ~.queues (store, scene_id, node_id, durable, layout, owner) \
                         VALUES ($1, $2, $3, $4, $5, $6) RETURNING id",
                        &[
                            &self.name,
                            &queue.scene,
                            &queue.node,
                            &durable,
                            &layout,
                            &queue.owner,
                        ],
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
                        place.table_name(),
                        self.schema
                    ))
                })?;
                (place, existing)
            }
        };
        // Merged in order, renumbered after the target's own rows.
        place.ensure_slot(&tx).await?;
        let (columns, prefix) = place.insert();
        for other in &merge {
            other.ensure_slot(&tx).await?;
            tx.execute(
                &format!(
                    "INSERT INTO {} {columns} SELECT {prefix}enqueue_time, size, header, event, slot \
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
        self.drop_where(
            "scene_id = $2 AND ($3::text IS NULL OR node_id = $3)",
            &[&self.name, &scene, &node],
            fence.as_ref().map(|f| (scene, f)),
        )
        .await
    }

    async fn stored(&self) -> Result<Stored, StoreError> {
        let client = self.pool().await?.get().await.map_err(pg)?;
        let rows = client
            .query(
                "SELECT id, scene_id, node_id, durable, owner, layout FROM ~.queues \
                 WHERE store = $1 ORDER BY id",
                &[&self.name],
            )
            .await
            .map_err(pg)?;
        let mut queues = Vec::with_capacity(rows.len());
        for r in rows {
            let place = Place::from_row(r.get(0), r.get(3), r.get(5));
            // A table gone meanwhile (dropped by its owner) counts as empty.
            let empty = client
                .query_one(
                    &format!(
                        "SELECT NOT EXISTS (SELECT 1 FROM {} WHERE {})",
                        place.table(),
                        place.scope()
                    ),
                    &[],
                )
                .await
                .map_or(true, |row| row.get(0));
            queues.push(StoredQueue {
                id: r.get(0),
                scene: r.get(1),
                node: r.get(2),
                durable: r.get(3),
                owner: r.get(4),
                empty,
            });
        }
        let fences = client
            .query(
                "SELECT scene_id, slot, epoch FROM ~.slot_fences WHERE store = $1 ORDER BY scene_id, slot",
                &[&self.name],
            )
            .await
            .map_err(pg)?
            .iter()
            .map(|r| (r.get(0), r.get(1), r.get(2)))
            .collect();
        Ok(Stored { queues, fences })
    }

    async fn collect(
        &self,
        queues: &[StoredQueue],
        fences: &[(String, i32, i64)],
    ) -> Result<u64, StoreError> {
        let ids: Vec<i64> = queues.iter().map(|q| q.id).collect();
        let dropped = if ids.is_empty() {
            0
        } else {
            self.drop_where("id = ANY($2)", &[&self.name, &ids], None)
                .await?
        };
        if !fences.is_empty() {
            let scenes: Vec<&str> = fences.iter().map(|(s, _, _)| s.as_str()).collect();
            let slots: Vec<i32> = fences.iter().map(|(_, s, _)| *s).collect();
            let epochs: Vec<i64> = fences.iter().map(|(_, _, e)| *e).collect();
            let client = self.pool().await?.get().await.map_err(pg)?;
            client
                .execute(
                    "DELETE FROM ~.slot_fences f \
                     USING unnest($2::text[], $3::int[], $4::bigint[]) AS g(scene_id, slot, epoch) \
                     WHERE f.store = $1 AND f.scene_id = g.scene_id AND f.slot = g.slot AND f.epoch = g.epoch",
                    &[&self.name, &scenes, &slots, &epochs],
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
            super::dedup::DedupStore::clear(self, scene, None).await?;
            let client = self.pool().await?.get().await.map_err(pg)?;
            client
                .execute(
                    "DELETE FROM ~.slot_fences WHERE store = $1 AND scene_id = $2",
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

#[async_trait]
impl super::dedup::DedupStore for PostgresQueues {
    async fn load(
        &self,
        scene: &str,
        node: &str,
        since: i64,
        limit: usize,
    ) -> Result<Vec<(KeyId, i64)>, StoreError> {
        let client = self.pool().await?.get().await.map_err(pg)?;
        let rows = client
            .query(
                "SELECT dedup_key, seen_time FROM ~.dedup_keys \
                 WHERE store = $1 AND scene_id = $2 AND node_id = $3 AND seen_time >= $4 \
                 ORDER BY seen_time DESC LIMIT $5",
                &[
                    &self.name,
                    &scene,
                    &node,
                    &since,
                    &i64::try_from(limit).unwrap_or(i64::MAX),
                ],
            )
            .await
            .map_err(pg)?;
        Ok(rows
            .iter()
            .rev()
            .filter_map(|r| Some((r.get::<_, &[u8]>(0).try_into().ok()?, r.get(1))))
            .collect())
    }

    async fn seen(
        &self,
        scene: &str,
        node: &str,
        key: &KeyId,
        since: i64,
    ) -> Result<Option<i64>, StoreError> {
        let client = self.pool().await?.get().await.map_err(pg)?;
        let row = client
            .query_opt(
                "SELECT seen_time FROM ~.dedup_keys WHERE store = $1 AND scene_id = $2 \
                 AND node_id = $3 AND dedup_key = $4 AND seen_time >= $5",
                &[&self.name, &scene, &node, &key.as_slice(), &since],
            )
            .await
            .map_err(pg)?;
        Ok(row.map(|r| r.get(0)))
    }

    async fn mark(&self, scene: &str, node: &str, keys: &[(KeyId, i64)]) -> Result<(), StoreError> {
        let ids: Vec<&[u8]> = keys.iter().map(|(k, _)| k.as_slice()).collect();
        let times: Vec<i64> = keys.iter().map(|(_, t)| *t).collect();
        let client = self.pool().await?.get().await.map_err(pg)?;
        client
            .execute(
                "INSERT INTO ~.dedup_keys AS d (store, scene_id, node_id, dedup_key, seen_time) \
                 SELECT $1, $2, $3, k, t FROM unnest($4::bytea[], $5::bigint[]) AS u(k, t) ORDER BY k \
                 ON CONFLICT (store, scene_id, node_id, dedup_key) \
                 DO UPDATE SET seen_time = GREATEST(d.seen_time, EXCLUDED.seen_time)",
                &[&self.name, &scene, &node, &ids, &times],
            )
            .await
            .map_err(pg)?;
        Ok(())
    }

    async fn trim(
        &self,
        scene: &str,
        node: &str,
        before: i64,
        max: usize,
    ) -> Result<(), StoreError> {
        let client = self.pool().await?.get().await.map_err(pg)?;
        client
            .execute(
                "DELETE FROM ~.dedup_keys WHERE store = $1 AND scene_id = $2 AND node_id = $3 \
                 AND seen_time < GREATEST($4, COALESCE((SELECT seen_time + 1 FROM ~.dedup_keys \
                     WHERE store = $1 AND scene_id = $2 AND node_id = $3 \
                     ORDER BY seen_time DESC OFFSET $5 LIMIT 1), $4))",
                &[
                    &self.name,
                    &scene,
                    &node,
                    &before,
                    &i64::try_from(max).unwrap_or(i64::MAX),
                ],
            )
            .await
            .map_err(pg)?;
        Ok(())
    }

    async fn clear(&self, scene: &str, node: Option<&str>) -> Result<(), StoreError> {
        let client = self.pool().await?.get().await.map_err(pg)?;
        client
            .execute(
                "DELETE FROM ~.dedup_keys WHERE store = $1 AND scene_id = $2 \
                 AND ($3::text IS NULL OR node_id = $3)",
                &[&self.name, &scene, &node],
            )
            .await
            .map_err(pg)?;
        Ok(())
    }

    async fn nodes(&self) -> Result<Vec<(String, String)>, StoreError> {
        let client = self.pool().await?.get().await.map_err(pg)?;
        let rows = client
            .query(
                "SELECT DISTINCT scene_id, node_id FROM ~.dedup_keys WHERE store = $1",
                &[&self.name],
            )
            .await
            .map_err(pg)?;
        Ok(rows.iter().map(|r| (r.get(0), r.get(1))).collect())
    }
}

/// One queue's events, with its statements made once.
struct PostgresQueue {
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
    insert: String,
    read_range: String,
    list: String,
    delete_through: String,
    delete: String,
}

impl PostgresQueue {
    fn new(pool: Pool, place: Place, describe: String, queue: &QueueId, store: String) -> Self {
        let (table, scope) = (place.table(), place.scope());
        let (columns, prefix) = place.insert();
        Self {
            insert: format!(
                "INSERT INTO {table} {columns} \
                 SELECT {prefix}$1, s, h, e, l \
                 FROM unnest($2::bigint[], $3::bytea[], $4::bytea[], $5::int[]) \
                     WITH ORDINALITY AS t(s, h, e, l, i) ORDER BY i \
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
            fence: queue.fence.clone().map(|fencing| FenceKey {
                store: store.clone(),
                scene: queue.scene.clone(),
                fencing,
            }),
            store_name: store,
            scene: queue.scene.clone(),
            node: queue.node.clone(),
            fenced_off: parking_lot::Mutex::new(HashSet::new()),
        }
    }

    /// The slots every write but an append checks: those held (or the
    /// scene's one epoch).
    fn held_slots(&self) -> Vec<(i32, i64)> {
        match &self.fence {
            None => vec![],
            Some(FenceKey {
                fencing: Fencing::Epoch(epoch),
                ..
            }) => vec![(0, *epoch)],
            Some(key) => key.fencing.held(),
        }
    }

    /// Before a write, in its transaction: the fences of `slots` still
    /// stand (nothing to check without a fence).
    async fn check_fence(
        &self,
        c: &impl GenericClient,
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
        let checked = check(c, key, slots).await;
        if let Err(StoreError::Fenced(_)) = &checked {
            // Each refused one, read again: what's no longer ours.
            let numbers: Vec<i32> = slots.iter().map(|(s, _)| *s).collect();
            let now: Vec<(i32, i64)> = c
                .query(
                    "SELECT slot, epoch FROM ~.slot_fences WHERE store = $1 AND scene_id = $2 AND slot = ANY($3)",
                    &[&key.store, &key.scene, &numbers],
                )
                .await
                .map(|rows| rows.iter().map(|r| (r.get(0), r.get(1))).collect())
                .unwrap_or_default();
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

    /// Runs one statement as a write: alone without a fence, else in a
    /// transaction after the held slots' fences are checked.
    async fn write(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<(), StoreError> {
        let mut client = self.pool.get().await.map_err(pg)?;
        if self.fence.is_none() {
            let statement = client.prepare_cached(sql).await.map_err(pg)?;
            client.execute(&statement, params).await.map_err(pg)?;
            return Ok(());
        }
        let tx = client.transaction().await.map_err(pg)?;
        self.check_fence(&tx, &self.held_slots()).await?;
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
        let fencing = self.fence.as_ref().map(|k| &k.fencing);
        let slots: Vec<i32> = batch
            .iter()
            .map(|(e, _)| super::store::slot_and_epoch(fencing, e).0)
            .collect();
        let checked = match &self.fence {
            Some(key) => write_slots(&key.scene, &key.fencing, batch)?,
            None => vec![],
        };
        let mut client = self.pool.get().await.map_err(pg)?;
        let tx = client.transaction().await.map_err(pg)?;
        self.check_fence(&tx, &checked).await?;
        if !self.place.durable {
            // Overflow only: no need to wait for the flush.
            tx.batch_execute("SET LOCAL synchronous_commit = off")
                .await
                .map_err(pg)?;
        }
        let statement = tx.prepare_cached(&self.insert).await.map_err(pg)?;
        let mut seqs: Vec<i64> = tx
            .query(&statement, &[&now, &sizes, &headers, &bodies, &slots])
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
            self.check_fence(&tx, &self.held_slots()).await?;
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
            self.check_fence(&tx, &self.held_slots()).await?;
            self.place.drop(&tx).await?;
            tx.commit().await.map_err(pg)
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
        let mut client = self.pool.get().await.map_err(pg)?;
        let tx = client.transaction().await.map_err(pg)?;
        self.check_fence(&tx, slots).await?;
        let others: Vec<Place> = tx
            .query(
                "SELECT id, durable, layout FROM ~.queues \
                 WHERE store = $1 AND scene_id = $2 AND node_id = $3 AND durable AND id <> $4 \
                 ORDER BY id FOR UPDATE",
                &[&self.store_name, &self.scene, &self.node, &self.place.id],
            )
            .await
            .map_err(pg)?
            .iter()
            .map(|r| Place::from_row(r.get(0), r.get(1), r.get(2)))
            .collect();
        let numbers: Vec<i32> = slots.iter().map(|(s, _)| *s).collect();
        let (columns, prefix) = self.place.insert();
        let mut adopted = Adopted::default();
        for other in &others {
            other.ensure_slot(&tx).await?;
            // Moved in their order, renumbered after this queue's rows.
            let moved = tx
                .query(
                    &format!(
                        "WITH moved AS (DELETE FROM {} WHERE {} AND slot = ANY($1) \
                             RETURNING seq, enqueue_time, size, header, event, slot) \
                         INSERT INTO {} {columns} \
                         SELECT {prefix}enqueue_time, size, header, event, slot FROM moved ORDER BY seq \
                         RETURNING seq, size, slot",
                        other.table(),
                        other.scope(),
                        self.place.table()
                    ),
                    &[&numbers],
                )
                .await
                .map_err(pg)?;
            for r in moved {
                let (seq, size, slot): (i64, i64, i32) = (r.get(0), r.get(1), r.get(2));
                *adopted
                    .by_slot
                    .entry(u32::try_from(slot).unwrap_or(0))
                    .or_default() += 1;
                adopted.rows += 1;
                adopted.bytes += u64::try_from(size).unwrap_or(0);
                adopted.max_seq = adopted.max_seq.max(seq);
            }
        }
        tx.commit().await.map_err(pg)?;
        Ok(adopted)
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
            owner: None,
            spread: false,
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

    /// The per-queue pull tables in the backend's schema.
    async fn pull_tables(q: &PostgresQueues) -> Vec<String> {
        let client = q.pool().await.unwrap().get().await.unwrap();
        client
            .query(
                "SELECT c.relname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = '~schema~' AND c.relkind = 'r' AND c.relname LIKE 'pull\\_%' \
                 AND c.relname NOT IN ('pull_queues', 'pull_events', 'pull_fences', 'pull_readers', 'pull_depths') \
                 ORDER BY c.relname",
                &[],
            )
            .await
            .unwrap()
            .iter()
            .map(|r| r.get(0))
            .collect()
    }

    /// The per-queue tables in the backend's schema.
    async fn queue_tables(q: &PostgresQueues) -> Vec<String> {
        let client = q.pool().await.unwrap().get().await.unwrap();
        client
            .query(
                "SELECT c.relname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = '~schema~' AND c.relkind = 'r' AND c.relname LIKE 'queue\\_%' \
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
                 WHERE n.nspname = '~schema~' AND c.relname = ANY($1) ORDER BY c.relname",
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
                    .query_one(&format!("SELECT pg_total_relation_size('~.{table}')"), &[])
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
            super::super::store::check_fencing(&old, &new, true).await;
        }
    }

    #[tokio::test]
    async fn pull_queues_lease_and_return_their_rows() {
        use super::super::pull::PullBackend;
        for tables in LAYOUTS {
            let schema = fresh_schema();
            let Some(a) = backend("s", &schema, tables).await else {
                return;
            };
            let b = backend("s", &schema, tables).await.unwrap();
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

    #[tokio::test]
    async fn slots_are_fenced_and_taken_over() {
        for tables in LAYOUTS {
            let schema = fresh_schema();
            let Some(a) = backend("s", &schema, tables).await else {
                return;
            };
            let b = backend("s", &schema, tables).await.unwrap();
            super::super::store::check_slots(&a, &b).await;
        }
    }

    #[tokio::test]
    async fn seen_keys_are_kept() {
        let schema = fresh_schema();
        if let Some(q) = backend("s", &schema, QueueTables::PerQueue).await {
            super::super::dedup::check_dedup_store(&q).await;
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
            super::super::store::check_collecting(&old, &new, true).await;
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
        // The script in docs/storage.md, as it's written there.
        let page = include_str!("../../../../../docs/storage.md");
        let start = page
            .find("CREATE SCHEMA flwrs_queues;")
            .expect("the script in docs/storage.md");
        let script = &page[start..start + page[start..].find("```").unwrap()];
        // Its `SET search_path` is for the session: one of our own.
        let client = flwrs_core::postgres::open_direct(&store, "public")
            .await
            .unwrap();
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
