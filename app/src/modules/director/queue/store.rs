//! Where spill and durable queues keep events beyond memory, behind
//! backend-neutral traits. A [`QueueBackend`] is one configured store
//! (`[stores.<name>]`) as node queues use it: it owns the layout (files,
//! tables, namespaces) and sets up and drops its own structures; nothing
//! here is a migration. A [`QueueStore`] is one queue's storage, owned by
//! that queue's task. Queues are named only by [`QueueId`]; where and how
//! they're kept is the backend's business: SQLite (one file per queue,
//! `store_sqlite`) or Postgres (tables in a schema, `store_postgres`).
//!
//! The director calls a backend's lifecycle at fixed points: [`init`] and
//! (on a single server) [`collect_garbage`] at start, [`prepare_scene`]
//! before a scene starts, [`drop_stored`] for a purge of a queue that isn't
//! running, [`scene_stopped`] and [`remove_scene`] when a scene stops or is
//! deleted. In cluster mode the assigner collects instead, now and then:
//! [`stored`] lists what's kept, then [`collect`] drops what it picked.
//!
//! [`init`]: QueueBackend::init
//! [`collect_garbage`]: QueueBackend::collect_garbage
//! [`prepare_scene`]: QueueBackend::prepare_scene
//! [`drop_stored`]: QueueBackend::drop_stored
//! [`scene_stopped`]: QueueBackend::scene_stopped
//! [`remove_scene`]: QueueBackend::remove_scene
//! [`stored`]: QueueBackend::stored
//! [`collect`]: QueueBackend::collect

use super::index::Listing;
use crate::modules::hub::wire::DataEvent;
use async_trait::async_trait;
use flwrs_core::store::{StoreConfig, StoreError, Stores};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

/// A node's inbound queue.
#[cfg_attr(
    not(any(
        feature = "postgres",
        feature = "mysql",
        feature = "nats",
        feature = "kafka"
    )),
    allow(
        dead_code,
        reason = "fences are kept by the database and broker stores"
    )
)]
#[derive(Clone, Debug)]
pub(crate) struct QueueId {
    pub scene: String,
    pub node: String,
    /// Cluster mode: what its writes are fenced by ([`Fencing`]); `None` on
    /// a single server (nothing fenced).
    pub fence: Fence,
    /// Cluster mode: the instance that opened it (the registry keeps it, so
    /// collection knows a gone instance's queues).
    pub owner: Option<String>,
    /// Its scene may run on several instances at once: a fresh start adopts
    /// only this instance's own earlier queues of the node, and the slots it
    /// takes over bring theirs ([`QueueStore::adopt_slots`]).
    pub spread: bool,
}

/// What a queue's writes are fenced by (cluster mode), or `None` (a single
/// server: nothing is fenced).
///
/// A database store keeps the highest lease epoch it has seen per scene and
/// slot (`slot_fences`; a scene that isn't partitioned has one slot, 0).
/// Opening a queue or preparing a scene raises the fences of the slots held
/// (the new owner takes over); a lower epoch is refused
/// ([`StoreError::Fenced`]), and so is a write of a queue whose slot's fence
/// has been raised since: a paused previous owner can't append to, delete
/// from or drop a queue the new owner has adopted. Epochs come from the
/// cluster's leases, which only ever go up; 0 means "not this instance's"
/// and is always refused. File stores (SQLite) are per instance and fence
/// nothing (cluster mode refuses them for queues).
pub(crate) type Fence = Option<Fencing>;

#[cfg_attr(
    not(any(
        feature = "postgres",
        feature = "mysql",
        feature = "nats",
        feature = "kafka"
    )),
    allow(
        dead_code,
        reason = "fences are kept by the database and broker stores"
    )
)]
#[derive(Clone, Debug)]
pub(crate) enum Fencing {
    /// Every slot of the scene at one epoch (a purge of a scene that doesn't
    /// run here).
    Epoch(i64),
    /// The slots this instance holds now, each at its lease's epoch (the
    /// running scene's).
    Held(crate::modules::hub::slots::SceneSlots),
}

#[cfg_attr(
    not(any(
        feature = "postgres",
        feature = "mysql",
        feature = "nats",
        feature = "kafka"
    )),
    allow(
        dead_code,
        reason = "fences are kept by the database and broker stores"
    )
)]
impl Fencing {
    /// The slots held, with their epochs (none for [`Fencing::Epoch`]).
    pub(crate) fn held(&self) -> Vec<(i32, i64)> {
        match self {
            Fencing::Epoch(_) => vec![],
            Fencing::Held(slots) => slots
                .held()
                .epochs
                .iter()
                .map(|(slot, epoch)| {
                    (
                        i32::try_from(*slot).unwrap_or(i32::MAX),
                        i64::try_from(*epoch).unwrap_or(i64::MAX),
                    )
                })
                .collect(),
        }
    }

    /// The slot an event is stored under, and the epoch this instance holds
    /// it at (`None`: not held here).
    pub(crate) fn slot_of(&self, event: &DataEvent) -> (i32, Option<i64>) {
        slot_and_epoch(Some(self), event)
    }
}

#[cfg_attr(
    not(any(
        feature = "postgres",
        feature = "mysql",
        feature = "nats",
        feature = "kafka"
    )),
    allow(
        dead_code,
        reason = "fences are kept by the database and broker stores"
    )
)]
/// The slot an event is stored under (0 without a fence or a key), and the
/// epoch its fence holds it at.
pub(crate) fn slot_and_epoch(fence: Option<&Fencing>, event: &DataEvent) -> (i32, Option<i64>) {
    match fence {
        Some(Fencing::Held(slots)) => {
            let hash = event.metadata.as_ref().and_then(|m| m.partition_hash);
            let (slot, epoch) = slots.stamp(hash);
            (
                i32::try_from(slot).unwrap_or(i32::MAX),
                (epoch > 0).then(|| i64::try_from(epoch).unwrap_or(i64::MAX)),
            )
        }
        Some(Fencing::Epoch(epoch)) => (0, Some(*epoch)),
        None => (0, None),
    }
}

#[cfg_attr(
    not(any(
        feature = "postgres",
        feature = "mysql",
        feature = "nats",
        feature = "kafka"
    )),
    allow(
        dead_code,
        reason = "fences are kept by the database and broker stores"
    )
)]
/// A refused write or claim.
pub(crate) fn fenced(scene: &str, slot: i32, ours: i64, theirs: Option<i64>) -> StoreError {
    StoreError::Fenced(match theirs {
        Some(theirs) => format!(
            "slot {slot} of scene {scene}'s queues is written under lease epoch {theirs} now, \
             this instance's is {ours}: it runs on another instance"
        ),
        None if ours < 1 => format!("this instance holds no lease on slot {slot} of scene {scene}"),
        None => format!("slot {slot} of scene {scene}'s queues is gone"),
    })
}

#[cfg_attr(
    not(any(
        feature = "postgres",
        feature = "mysql",
        feature = "nats",
        feature = "kafka"
    )),
    allow(
        dead_code,
        reason = "fences are kept by the database and broker stores"
    )
)]
/// After a claim (`now`: each claimed slot's fence after raising it to the
/// wanted epoch): refused if any is above it.
pub(crate) fn claimed(
    scene: &str,
    wanted: &[(i32, i64)],
    now: &[(i32, i64)],
) -> Result<(), StoreError> {
    for (slot, epoch) in wanted {
        if *epoch < 1 {
            return Err(fenced(scene, *slot, *epoch, None));
        }
        let theirs = now.iter().find(|(s, _)| s == slot).map(|(_, e)| *e);
        if theirs != Some(*epoch) {
            return Err(fenced(scene, *slot, *epoch, theirs));
        }
    }
    Ok(())
}

#[cfg_attr(
    not(any(
        feature = "postgres",
        feature = "mysql",
        feature = "nats",
        feature = "kafka"
    )),
    allow(
        dead_code,
        reason = "fences are kept by the database and broker stores"
    )
)]
/// Before a write: every slot in `wanted` is still fenced at its epoch
/// (`now`: their fences, read so they can't be raised before the write's
/// transaction ends).
pub(crate) fn standing(
    scene: &str,
    wanted: &[(i32, i64)],
    now: &[(i32, i64)],
) -> Result<(), StoreError> {
    claimed(scene, wanted, now)
}

#[cfg_attr(
    not(any(
        feature = "postgres",
        feature = "mysql",
        feature = "nats",
        feature = "kafka"
    )),
    allow(
        dead_code,
        reason = "fences are kept by the database and broker stores"
    )
)]
/// The slots (with their epochs) a write of `events` goes under: each
/// event's slot must be held here.
pub(crate) fn write_slots(
    scene: &str,
    fence: &Fencing,
    events: &[(&DataEvent, usize)],
) -> Result<Vec<(i32, i64)>, StoreError> {
    let mut out: Vec<(i32, i64)> = vec![];
    for (event, _) in events {
        match fence.slot_of(event) {
            (slot, Some(epoch)) => {
                if !out.iter().any(|(s, _)| *s == slot) {
                    out.push((slot, epoch));
                }
            }
            (slot, None) => return Err(fenced(scene, slot, 0, None)),
        }
    }
    Ok(out)
}

impl std::fmt::Display for QueueId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.scene, self.node)
    }
}

/// What a queue promises about its stored events.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Durability {
    /// Overflow only: lost on a crash is acceptable (the queue starts fresh).
    Spill,
    /// Committed before it's acknowledged, kept across restarts.
    Durable,
}

/// A stored event: its seq (increasing within the queue), its size, and the
/// event (`None` if it can't be read back: skipped, never waited for).
pub(crate) struct Row {
    pub seq: i64,
    pub size: usize,
    pub event: Option<DataEvent>,
}

/// Rows another queue's slots brought ([`QueueStore::adopt_slots`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Adopted {
    pub rows: u64,
    pub bytes: u64,
    pub max_seq: i64,
    /// The rows by slot.
    pub by_slot: std::collections::BTreeMap<u32, u64>,
}

/// An opened queue store and what it already holds.
pub(crate) struct Opened {
    pub store: Box<dyn QueueStore>,
    pub rows: u64,
    pub bytes: u64,
    /// The highest seq held (0 = none).
    pub max_seq: i64,
}

/// Every scene that exists, with all its nodes: what garbage collection
/// keeps (a node not in it is gone, and so is its stored queue).
pub(crate) type LiveQueues = HashMap<String, HashSet<String>>;

/// A queue a store keeps, as [`QueueBackend::stored`] lists it (`id`: the
/// store's own, so [`QueueBackend::collect`] drops exactly what was listed,
/// never a queue opened since).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StoredQueue {
    pub id: i64,
    pub scene: String,
    pub node: String,
    pub durable: bool,
    /// The instance that opened it (`None`: a single server's).
    pub owner: Option<String>,
    /// It holds no rows.
    pub empty: bool,
}

/// What a store keeps: its queues and its scenes' fences (scene, slot,
/// epoch).
#[derive(Clone, Debug, Default)]
pub(crate) struct Stored {
    pub queues: Vec<StoredQueue>,
    pub fences: Vec<(String, i32, i64)>,
}

/// A configured store as node queues use it.
#[async_trait]
pub(crate) trait QueueBackend: Send + Sync {
    /// The store's name (`[stores.<name>]`), for logs.
    fn name(&self) -> &str;

    /// A message broker (NATS, Kafka): durable and shared queues only,
    /// never spill.
    fn is_broker(&self) -> bool {
        false
    }

    /// Its shared pull queues (cool scenes' nodes), if it keeps them: the
    /// database stores.
    fn pull(&self) -> Option<&dyn super::pull::PullBackend> {
        None
    }

    /// Nodes' seen idempotency keys, if it keeps them: the database and file
    /// stores.
    fn dedup(&self) -> Option<&dyn super::dedup::DedupStore> {
        None
    }

    /// The largest event it takes, stored as a broker stores it
    /// ([`super::broker::stored_len`]): a broker's message limit, once it's
    /// known (connected). `None`: no limit but the hub's.
    #[cfg_attr(
        not(any(feature = "nats", feature = "kafka")),
        allow(dead_code, reason = "only brokers have one")
    )]
    fn max_event_bytes(&self) -> Option<usize> {
        None
    }

    /// Once, at director start, before anything else: the backend's base
    /// structures (SQLite: the spool folder) and a check that they're usable.
    async fn init(&self) -> Result<(), StoreError>;

    /// At director start, after [`init`](Self::init): drops whatever no
    /// live queue owns (scenes and nodes that are gone). Queues of existing
    /// nodes stay: durable ones replay them when their scene runs.
    async fn collect_garbage(&self, live: &LiveQueues);

    /// Cluster mode's collection, first step: what the store keeps now
    /// (nothing for stores that cluster mode refuses to queues).
    async fn stored(&self) -> Result<Stored, StoreError> {
        Ok(Stored::default())
    }

    /// Cluster mode's collection, second step: drops `queues` (by id; one
    /// gone meanwhile is skipped) and `fences` (only while a fence still
    /// has the epoch listed); returns how many events went.
    async fn collect(
        &self,
        queues: &[StoredQueue],
        fences: &[(String, i32, i64)],
    ) -> Result<u64, StoreError> {
        let _ = (queues, fences);
        Ok(0)
    }

    /// Before a scene starts (fresh, not a reload): the scene's own
    /// structures, and leftovers of its nodes other than `durable` (those
    /// adopt theirs) go. With a [`Fence`], it's raised first (refused if
    /// another owner's is higher).
    async fn prepare_scene(
        &self,
        scene: &str,
        durable: &HashSet<String>,
        fence: Fence,
    ) -> Result<(), StoreError>;

    /// Opens a queue's store, creating it if missing. With `adopt` (a fresh
    /// start of a durable queue), it takes over what's stored for the node,
    /// in order (a spread scene's: only this instance's earlier queues);
    /// otherwise it starts empty (a replaced node's previous queue
    /// may still be closing, with its own store). The queue's [`Fence`] is
    /// raised, or the open refused, as for `prepare_scene`; the store's
    /// writes then check it.
    async fn open(
        &self,
        queue: &QueueId,
        durability: Durability,
        adopt: bool,
    ) -> Result<Opened, StoreError>;

    /// Raises the fences of the scene's slots this instance takes over (the
    /// [`Fencing::Held`] pairs given), before it adopts their rows:
    /// refused if any is higher already. Nothing for stores without fences.
    async fn claim_slots(&self, scene: &str, slots: &[(i32, i64)]) -> Result<(), StoreError> {
        let _ = (scene, slots);
        Ok(())
    }

    /// Drops everything stored for a node's queue (or every queue of the
    /// scene with `None`), whatever its state. Returns how many events went.
    /// With a [`Fence`], it's raised first and the drop happens only while
    /// it stands (refused once another owner's is higher).
    async fn drop_stored(
        &self,
        scene: &str,
        node: Option<&str>,
        fence: Fence,
    ) -> Result<u64, StoreError>;

    /// A scene stopped: its structures go if nothing is left in them
    /// (durable queues keep theirs).
    async fn scene_stopped(&self, scene: &str);

    /// A scene is gone: everything of it goes.
    async fn remove_scene(&self, scene: &str);

    /// Whether `bytes` more may be written for the scene's queues. `Err`
    /// says why not, for the log (SQLite: the free-space guard).
    async fn has_room(&self, scene: &str, bytes: u64) -> Result<(), String>;
}

/// How loudly to log a store's failure: an error, but a fenced write only a
/// warning (cluster mode: the scene runs on another instance now, and stops
/// here as soon as this instance sees its lease is gone).
pub(crate) fn failure_level(err: &StoreError) -> log::Level {
    match err {
        StoreError::Fenced(_) => log::Level::Warn,
        _ => log::Level::Error,
    }
}

/// One queue's storage. Seqs increase (not necessarily densely).
#[async_trait]
pub(crate) trait QueueStore: Send + Sync {
    /// Where it is, for logs.
    fn describe(&self) -> String;

    /// Stores a batch at once (all or nothing); returns the rows' seqs.
    async fn append(&self, batch: &[(&DataEvent, usize)]) -> Result<Vec<i64>, StoreError>;

    /// The rows from `first` to `last`, oldest first. They stay stored.
    async fn read_range(&self, first: i64, last: i64) -> Result<Vec<Row>, StoreError>;

    /// Seq and size of the rows `listing` asks for (no events).
    async fn list(&self, listing: &Listing) -> Result<Vec<(i64, usize)>, StoreError>;

    /// Drops every row up to `last` (spill: refilled or evicted).
    async fn delete_through(&self, last: i64) -> Result<(), StoreError>;

    /// Drops these rows (durable: acknowledged, dead-lettered or evicted).
    async fn delete(&self, seqs: &[i64]) -> Result<(), StoreError>;

    /// Gives space back once the queue's stored part is empty.
    async fn compact(&self);

    /// Closes it; `destroy`: and drops everything stored.
    async fn close(self: Box<Self>, destroy: bool);

    /// Moves the rows of `slots` (taken over by this instance, their fences
    /// raised) from the node's other durable queues into this one, after its
    /// own, in order; returns how many rows and bytes came, and the highest
    /// seq. Nothing for stores without fences.
    async fn adopt_slots(&self, slots: &[(i32, i64)]) -> Result<Adopted, StoreError> {
        let _ = slots;
        Ok(Adopted::default())
    }
}

/// `[director] queue_store` and the spool settings file backends use.
#[derive(Clone, Debug)]
pub(crate) struct QueueStoreSettings {
    /// The stores the server names for node queues (`[director]
    /// queue_store` and the stores per kind).
    pub picks: super::picks::StorePicks,
    /// File backends: where queue files go (relative to the store's `dir`).
    pub spool_dir: std::path::PathBuf,
    /// File backends: free space a write must leave on the device.
    pub min_free_bytes: u64,
    /// Postgres backends: the schema holding the queues' tables; MySQL /
    /// MariaDB backends: the database.
    #[cfg_attr(
        not(any(feature = "postgres", feature = "mysql")),
        allow(dead_code, reason = "read by the database backends only")
    )]
    pub postgres_schema: String,
    /// Database backends: a table per queue, or shared tables.
    #[cfg_attr(
        not(any(feature = "postgres", feature = "mysql")),
        allow(dead_code, reason = "read by the database backends only")
    )]
    pub postgres_tables: crate::modules::director::config::QueueTables,
    /// Broker stores: where what goes with their queues is kept.
    #[cfg_attr(
        not(any(feature = "nats", feature = "kafka")),
        allow(dead_code, reason = "read by the broker backends only")
    )]
    pub ledger: super::ledger::Ledger,
}

/// A store this build can't use for queues (its backend's feature is off):
/// refuses to open queues, so only scenes that use it fail.
#[cfg(not(all(
    feature = "postgres",
    feature = "mysql",
    feature = "nats",
    feature = "kafka"
)))]
struct Unsupported {
    name: String,
    backend: &'static str,
}

#[cfg(not(all(
    feature = "postgres",
    feature = "mysql",
    feature = "nats",
    feature = "kafka"
)))]
#[async_trait]
impl QueueBackend for Unsupported {
    fn name(&self) -> &str {
        &self.name
    }

    async fn init(&self) -> Result<(), StoreError> {
        Ok(())
    }

    async fn collect_garbage(&self, _live: &LiveQueues) {}

    async fn prepare_scene(
        &self,
        _scene: &str,
        _durable: &HashSet<String>,
        _fence: Fence,
    ) -> Result<(), StoreError> {
        Ok(())
    }

    async fn open(&self, _: &QueueId, _: Durability, _: bool) -> Result<Opened, StoreError> {
        Err(StoreError::Unavailable(format!(
            "store \"{}\": this build has no {} support (feature `{}`)",
            self.name, self.backend, self.backend
        )))
    }

    async fn drop_stored(&self, _: &str, _: Option<&str>, _: Fence) -> Result<u64, StoreError> {
        Ok(0)
    }

    async fn scene_stopped(&self, _scene: &str) {}

    async fn remove_scene(&self, _scene: &str) {}

    async fn has_room(&self, _scene: &str, _bytes: u64) -> Result<(), String> {
        Ok(())
    }
}

/// The queue backends of every configured store, by name.
#[derive(Clone)]
pub(crate) struct QueueStores {
    by_name: Arc<BTreeMap<String, Arc<dyn QueueBackend>>>,
    /// Stores that exist but queues may not use, with why (SQLite stores in
    /// cluster mode).
    refused: Arc<BTreeMap<String, String>>,
    /// The stores the server names (`[director] queue_store`, …).
    picks: super::picks::StorePicks,
}

impl QueueStores {
    /// A backend per configured store. Two file stores that would share a
    /// spool folder are refused (each collects the other's files otherwise).
    pub(crate) fn new(stores: &Stores, settings: &QueueStoreSettings) -> Result<Self, String> {
        Self::build(stores, settings, false)
    }

    /// Like [`new`](Self::new), but only stores every instance of a cluster
    /// shares: a SQLite store is refused to any queue that names it (a
    /// `check` problem; the scene doesn't load), and can't be the default.
    pub(crate) fn shared_only(
        stores: &Stores,
        settings: &QueueStoreSettings,
    ) -> Result<Self, String> {
        Self::build(stores, settings, true)
    }

    fn build(
        stores: &Stores,
        settings: &QueueStoreSettings,
        shared_only: bool,
    ) -> Result<Self, String> {
        let mut by_name: BTreeMap<String, Arc<dyn QueueBackend>> = BTreeMap::new();
        let mut refused = BTreeMap::new();
        let mut roots: HashMap<std::path::PathBuf, String> = HashMap::new();
        for (name, config) in stores.iter() {
            let backend: Arc<dyn QueueBackend> = match config {
                StoreConfig::Sqlite(_) if shared_only => {
                    refused.insert(
                        name.to_string(),
                        format!(
                            "store \"{name}\" is a SQLite store: cluster mode needs stores every instance shares (Postgres, MySQL / MariaDB)"
                        ),
                    );
                    continue;
                }
                StoreConfig::Sqlite(sqlite) => {
                    let root = sqlite.resolve(&settings.spool_dir);
                    if let Some(other) = roots.insert(root.clone(), name.to_string()) {
                        return Err(format!(
                            "stores \"{other}\" and \"{name}\" would both keep node queues in {}; \
                             give one a different `dir`",
                            root.display()
                        ));
                    }
                    Arc::new(super::store_sqlite::SqliteQueues::new(
                        name,
                        root,
                        settings.min_free_bytes,
                    ))
                }
                #[cfg(feature = "postgres")]
                StoreConfig::Postgres(pg) => Arc::new(super::store_postgres::PostgresQueues::new(
                    name,
                    pg.clone(),
                    &settings.postgres_schema,
                    settings.postgres_tables,
                )),
                #[cfg(not(feature = "postgres"))]
                StoreConfig::Postgres(_) => Arc::new(Unsupported {
                    name: name.to_string(),
                    backend: config.backend(),
                }),
                #[cfg(feature = "mysql")]
                StoreConfig::Mysql(my) => Arc::new(super::store_mysql::MysqlQueues::new(
                    name,
                    my.clone(),
                    &settings.postgres_schema,
                    settings.postgres_tables,
                )),
                #[cfg(not(feature = "mysql"))]
                StoreConfig::Mysql(_) => Arc::new(Unsupported {
                    name: name.to_string(),
                    backend: config.backend(),
                }),
                #[cfg(feature = "nats")]
                StoreConfig::Nats(nats) => Arc::new(super::store_nats::NatsQueues::new(
                    name,
                    nats.clone(),
                    settings.ledger.clone(),
                )),
                #[cfg(not(feature = "nats"))]
                StoreConfig::Nats(_) => Arc::new(Unsupported {
                    name: name.to_string(),
                    backend: config.backend(),
                }),
                #[cfg(feature = "kafka")]
                StoreConfig::Kafka(kafka) => Arc::new(super::store_kafka::KafkaQueues::new(
                    name,
                    kafka.clone(),
                    settings.ledger.clone(),
                )),
                #[cfg(not(feature = "kafka"))]
                StoreConfig::Kafka(_) => Arc::new(Unsupported {
                    name: name.to_string(),
                    backend: config.backend(),
                }),
            };
            by_name.insert(name.to_string(), backend);
        }
        let picks = &settings.picks;
        for (setting, name) in [
            ("[director] queue_store", &picks.any),
            ("[director] spill_queue_store", &picks.spill),
            ("[director] durable_queue_store", &picks.durable),
            ("[director] cool_queue_store", &picks.cool),
        ] {
            let Some(name) = name else { continue };
            stores.get(name).map_err(|e| format!("{setting}: {e}"))?;
            if let Some(why) = refused.get(name) {
                return Err(format!("{setting}: {why}"));
            }
        }
        let spill = super::picks::pick(
            super::picks::StoreRole::Spill,
            &Default::default(),
            &Default::default(),
            picks,
        );
        if stores.get(&spill).is_ok_and(|s| s.is_broker()) {
            let setting = if picks.spill.is_some() {
                "[director] spill_queue_store"
            } else {
                "[director] queue_store"
            };
            return Err(format!(
                "{setting}: store \"{spill}\" is a message broker, and spill queues need a \
                 database or file store (set [director] spill_queue_store to one)"
            ));
        }
        Ok(Self {
            by_name: Arc::new(by_name),
            refused: Arc::new(refused),
            picks: picks.clone(),
        })
    }

    /// One SQLite store (the built-in one) keeping queues in `spool_dir`.
    #[cfg(test)]
    pub(crate) fn sqlite_at(spool_dir: &std::path::Path, min_free_bytes: u64) -> Self {
        Self::new(
            &Stores::default(),
            &QueueStoreSettings {
                picks: super::picks::StorePicks {
                    any: Some(flwrs_core::store::BUILT_IN.to_string()),
                    ..Default::default()
                },
                spool_dir: spool_dir.to_path_buf(),
                min_free_bytes,
                postgres_schema: "flwrs_queues".into(),
                postgres_tables: Default::default(),
                ledger: super::ledger::Ledger::of_server(),
            },
        )
        .expect("one store")
    }

    /// Tests: these backends, the first one the default.
    #[cfg(test)]
    pub(crate) fn from_backends(backends: Vec<Arc<dyn QueueBackend>>) -> Self {
        let picks = super::picks::StorePicks {
            any: Some(backends[0].name().to_string()),
            ..Default::default()
        };
        Self {
            by_name: Arc::new(
                backends
                    .into_iter()
                    .map(|b| (b.name().to_string(), b))
                    .collect(),
            ),
            refused: Arc::default(),
            picks,
        }
    }

    /// The stores the server names for node queues.
    #[cfg(test)]
    pub(crate) fn picks(&self) -> &super::picks::StorePicks {
        &self.picks
    }

    /// The store a queue in `role` uses, given the node's and the scene's
    /// settings.
    pub(crate) fn pick(
        &self,
        role: super::picks::StoreRole,
        node: &super::picks::StorePicks,
        scene: &super::picks::StorePicks,
    ) -> String {
        super::picks::pick(role, node, scene, &self.picks)
    }

    /// The backend of the store called `name`.
    pub(crate) fn get(&self, name: &str) -> Result<Arc<dyn QueueBackend>, StoreError> {
        if let Some(why) = self.refused.get(name) {
            return Err(StoreError::Refused(why.clone()));
        }
        self.by_name
            .get(name)
            .cloned()
            .ok_or_else(|| StoreError::UnknownStore(name.to_string()))
    }

    /// Every backend (scene-wide operations ask each: a scene may use several).
    pub(crate) fn all(&self) -> impl Iterator<Item = &Arc<dyn QueueBackend>> {
        self.by_name.values()
    }
}

/// What fencing promises, on two instances' backends of one shared store
/// (the database backends' tests run it).
#[cfg(all(
    test,
    any(
        feature = "postgres",
        feature = "mysql",
        feature = "nats",
        feature = "kafka"
    )
))]
/// `spill`: the store takes spill queues (brokers don't).
pub(crate) async fn check_fencing(old: &dyn QueueBackend, new: &dyn QueueBackend, spill: bool) {
    use crate::modules::hub::wire::DataEvent;
    let event = |n: usize| DataEvent {
        body: n.to_string().into(),
        attempt: 1,
        ..Default::default()
    };
    let queue = |fence: Fence| QueueId {
        scene: "scene".into(),
        node: "n".into(),
        fence,
        owner: None,
        spread: false,
    };
    let bodies = |rows: &[Row]| -> Vec<String> {
        rows.iter()
            .map(|r| String::from_utf8(r.event.as_ref().unwrap().body.to_vec()).unwrap())
            .collect()
    };
    let fenced = |r: Result<(), StoreError>, what: &str| {
        assert!(
            matches!(r, Err(StoreError::Fenced(_))),
            "{what}: {:?}",
            r.err()
        );
    };
    let durable = HashSet::from(["n".to_string()]);
    let held = held_at;

    // The old owner, under epoch 1: two events kept, one delivered.
    old.prepare_scene("scene", &durable, held(1)).await.unwrap();
    let a = old
        .open(&queue(held(1)), Durability::Durable, true)
        .await
        .unwrap();
    let (e0, e1, e2) = (event(0), event(1), event(2));
    let seqs = a.store.append(&[(&e0, 10), (&e1, 10)]).await.unwrap();
    // A spill queue of the same scene, for the new owner's preparation.
    let spill_queue = if spill {
        Some(
            old.open(
                &QueueId {
                    node: "s".into(),
                    ..queue(held(1))
                },
                Durability::Spill,
                false,
            )
            .await
            .unwrap(),
        )
    } else {
        None
    };

    // The new owner takes over under epoch 2 and adopts what's there.
    new.prepare_scene("scene", &durable, held(2)).await.unwrap();
    let b = new
        .open(&queue(held(2)), Durability::Durable, true)
        .await
        .unwrap();
    assert_eq!(b.rows, 2);

    // Whatever the old owner still tries is refused, and changes nothing.
    fenced(a.store.append(&[(&e2, 10)]).await.map(drop), "append");
    fenced(a.store.delete(&seqs[..1]).await, "delete");
    fenced(a.store.delete_through(seqs[1]).await, "delete_through");
    if let Some(spill) = spill_queue {
        fenced(
            spill.store.append(&[(&e2, 10)]).await.map(drop),
            "spill append",
        );
        spill.store.close(true).await;
    }
    a.store.close(true).await; // refused: logged, nothing dropped
    fenced(
        old.prepare_scene("scene", &durable, held(1)).await,
        "prepare under the old epoch",
    );
    for epoch in [1, 0] {
        fenced(
            old.open(&queue(held(epoch)), Durability::Durable, true)
                .await
                .map(drop),
            "open under an old epoch",
        );
    }
    let rows = b.store.read_range(0, i64::MAX).await.unwrap();
    assert_eq!(bodies(&rows), ["0", "1"]);

    // The new owner works on.
    b.store.append(&[(&e2, 10)]).await.unwrap();
    b.store.delete(&seqs[..1]).await.unwrap();
    let rows = b.store.read_range(0, i64::MAX).await.unwrap();
    assert_eq!(bodies(&rows), ["1", "2"]);

    // Unfenced (a single server) nothing is checked.
    let free = new
        .open(
            &QueueId {
                scene: "other".into(),
                ..queue(None)
            },
            Durability::Durable,
            true,
        )
        .await
        .unwrap();
    free.store.append(&[(&e0, 10)]).await.unwrap();
    free.store.close(true).await;

    // A removed scene's fence goes; a straggler's writes are refused.
    new.remove_scene("scene").await;
    fenced(
        b.store.append(&[(&e2, 10)]).await.map(drop),
        "after removal",
    );
    b.store.close(false).await;
}

/// What cluster mode's collection and fenced purges promise, on two
/// instances' backends of one shared store (the database backends' tests
/// run it): `collect` drops exactly what `stored` listed, never a queue
/// opened since nor a fence raised since; a purge under an old epoch is
/// refused, and one under a new epoch keeps a lower owner out.
#[cfg(all(
    test,
    any(
        feature = "postgres",
        feature = "mysql",
        feature = "nats",
        feature = "kafka"
    )
))]
/// `spill`: the store takes spill queues (brokers don't).
pub(crate) async fn check_collecting(a: &dyn QueueBackend, b: &dyn QueueBackend, spill: bool) {
    use crate::modules::hub::wire::DataEvent;
    let event = DataEvent {
        body: "x".into(),
        attempt: 1,
        ..Default::default()
    };
    let id = |node: &str, fence: Fence| QueueId {
        scene: "scene".into(),
        node: node.into(),
        fence,
        owner: None,
        spread: false,
    };
    let held = held_at;
    let nodes = |stored: &Stored| -> Vec<(String, bool)> {
        let mut nodes: Vec<_> = stored
            .queues
            .iter()
            .map(|q| (q.node.clone(), q.durable))
            .collect();
        nodes.sort();
        nodes
    };

    // a runs the scene under epoch 1: a durable queue and a spill one.
    let durable = HashSet::from(["d".to_string()]);
    a.prepare_scene("scene", &durable, held(1)).await.unwrap();
    let d = a
        .open(&id("d", held(1)), Durability::Durable, true)
        .await
        .unwrap();
    d.store.append(&[(&event, 10), (&event, 10)]).await.unwrap();
    let s = if spill {
        let s = a
            .open(&id("s", held(1)), Durability::Spill, false)
            .await
            .unwrap();
        s.store.append(&[(&event, 10)]).await.unwrap();
        Some(s)
    } else {
        None
    };
    let listed = b.stored().await.unwrap();
    let mut expected = vec![("d".to_string(), true)];
    if spill {
        expected.push(("s".to_string(), false));
    }
    assert_eq!(nodes(&listed), expected);
    assert_eq!(listed.fences, [("scene".to_string(), 0, 1)]);

    // Meanwhile b takes the scene over (epoch 2) and opens a new queue.
    d.store.close(false).await;
    if let Some(s) = s {
        s.store.close(false).await;
    }
    b.prepare_scene("scene", &durable, held(2)).await.unwrap();
    let fresh = b
        .open(&id("new", held(2)), Durability::Durable, true)
        .await
        .unwrap();
    fresh.store.append(&[(&event, 10)]).await.unwrap();

    // Collecting all that was listed leaves what came after.
    let all: Vec<StoredQueue> = listed.queues.clone();
    let dropped = a.collect(&all, &listed.fences).await.unwrap();
    assert_eq!(
        dropped, 2,
        "the durable queue's events (spill went with b's start)"
    );
    let now = a.stored().await.unwrap();
    assert_eq!(nodes(&now), [("new".to_string(), true)]);
    assert_eq!(
        now.fences,
        [("scene".to_string(), 0, 2)],
        "a raised fence stays"
    );
    // Again: nothing listed is left.
    assert_eq!(a.collect(&all, &listed.fences).await.unwrap(), 0);

    // A purge under the old epoch is refused; under b's it goes.
    assert!(matches!(
        a.drop_stored("scene", None, Some(Fencing::Epoch(1))).await,
        Err(StoreError::Fenced(_))
    ));
    assert_eq!(b.stored().await.unwrap().queues.len(), 1);
    // One under a newer epoch (nobody held the lease) keeps b out after.
    fresh.store.close(false).await;
    assert_eq!(
        a.drop_stored("scene", None, Some(Fencing::Epoch(3)))
            .await
            .unwrap(),
        1
    );
    assert!(a.stored().await.unwrap().queues.is_empty());
    assert!(matches!(
        b.open(&id("new", held(2)), Durability::Durable, true)
            .await
            .map(drop),
        Err(StoreError::Fenced(_))
    ));
}

/// A scene that isn't partitioned, held here at `epoch` (tests).
#[cfg(all(
    test,
    any(
        feature = "postgres",
        feature = "mysql",
        feature = "nats",
        feature = "kafka"
    )
))]
fn held_at(epoch: u64) -> Fence {
    let slots = crate::modules::hub::slots::SceneSlots::new();
    slots.claim(1, 0, 1, epoch);
    Some(Fencing::Held(slots))
}

/// What fencing per slot promises a spread scene's instances, on two
/// instances' backends of one shared store (the database backends' tests run
/// it): each writes the slots it holds; a slot taken over is fenced for its
/// previous host, and its rows move to the new host's queue, in order.
#[cfg(all(
    test,
    any(
        feature = "postgres",
        feature = "mysql",
        feature = "nats",
        feature = "kafka"
    )
))]
pub(crate) async fn check_slots(a: &dyn QueueBackend, b: &dyn QueueBackend) {
    use crate::modules::hub::slots::SceneSlots;
    use flwrs_plugin::schema::protocol::EventMetadata;
    let event = |slot: u64, n: usize| DataEvent {
        body: format!("{slot}:{n}").into(),
        attempt: 1,
        metadata: Some(EventMetadata {
            partition_hash: Some(slot),
            ..Default::default()
        }),
        blob: false,
    };
    let bodies = |rows: &[Row]| -> Vec<String> {
        rows.iter()
            .map(|r| String::from_utf8(r.event.as_ref().unwrap().body.to_vec()).unwrap())
            .collect()
    };
    let queue = |owner: &str, slots: &SceneSlots| QueueId {
        scene: "spread".into(),
        node: "n".into(),
        fence: Some(Fencing::Held(slots.clone())),
        owner: Some(owner.into()),
        spread: true,
    };
    let fenced = |r: Result<(), StoreError>, what: &str| {
        assert!(
            matches!(r, Err(StoreError::Fenced(_))),
            "{what}: {:?}",
            r.err()
        );
    };
    // a holds slots 0 and 1, b slots 2 and 3, each at epoch 1.
    let (on_a, on_b) = (SceneSlots::new(), SceneSlots::new());
    on_a.claim(4, 0, 2, 1);
    on_b.claim(4, 2, 4, 1);
    let qa = a
        .open(&queue("a", &on_a), Durability::Durable, true)
        .await
        .unwrap();
    let qb = b
        .open(&queue("b", &on_b), Durability::Durable, true)
        .await
        .unwrap();
    assert_eq!(qb.rows, 0, "a's queue isn't b's to adopt whole");
    let (a0, a1, a1b) = (event(0, 1), event(1, 1), event(1, 2));
    qa.store
        .append(&[(&a0, 10), (&a1, 10), (&a1b, 10)])
        .await
        .unwrap();
    fenced(
        qa.store.append(&[(&event(2, 1), 10)]).await.map(drop),
        "a slot a doesn't hold",
    );
    let b2 = event(2, 1);
    qb.store.append(&[(&b2, 10)]).await.unwrap();

    // Slot 1 moves to b (epoch 2): its fence raised, its rows taken over.
    b.claim_slots("spread", &[(1, 2)]).await.unwrap();
    on_b.claim(4, 1, 2, 2);
    let adopted = qb.store.adopt_slots(&[(1, 2)]).await.unwrap();
    assert_eq!((adopted.rows, adopted.bytes), (2, 20));
    assert_eq!(adopted.by_slot, std::collections::BTreeMap::from([(1, 2)]));
    let rows = qb.store.read_range(0, i64::MAX).await.unwrap();
    assert_eq!(
        bodies(&rows),
        ["2:1", "1:1", "1:2"],
        "after b's own, in order"
    );
    assert_eq!(adopted.max_seq, rows.last().unwrap().seq);
    // a can't write slot 1 any more, nor anything while it still thinks it
    // holds it; once it lets it go, the rest of its slots work on.
    fenced(
        qa.store.append(&[(&event(1, 3), 10)]).await.map(drop),
        "a slot taken over",
    );
    let seqs: Vec<i64> = qa
        .store
        .read_range(0, i64::MAX)
        .await
        .unwrap()
        .iter()
        .map(|r| r.seq)
        .collect();
    fenced(qa.store.delete(&seqs).await, "while a still holds slot 1");
    on_a.release(1, 2);
    qa.store.append(&[(&event(0, 2), 10)]).await.unwrap();
    let rows = qa.store.read_range(0, i64::MAX).await.unwrap();
    assert_eq!(bodies(&rows), ["0:1", "0:2"]);
    qa.store.delete(&[rows[0].seq]).await.unwrap();
    // A claim under an older epoch is refused.
    assert!(matches!(
        a.claim_slots("spread", &[(1, 1)]).await,
        Err(StoreError::Fenced(_))
    ));
    // The registry knows whose queue is whose, and which are empty.
    let stored = a.stored().await.unwrap();
    let mut owners: Vec<(Option<String>, bool)> = stored
        .queues
        .iter()
        .filter(|q| q.scene == "spread")
        .map(|q| (q.owner.clone(), q.empty))
        .collect();
    owners.sort();
    assert_eq!(
        owners,
        [(Some("a".into()), false), (Some("b".into()), false)]
    );
    qa.store.close(false).await;
    qb.store.close(false).await;
    a.remove_scene("spread").await;

    // A queue opened before its slots are held: refused until its fences
    // are raised, taken from then on.
    let late = SceneSlots::new();
    let id = QueueId {
        scene: "late".into(),
        ..queue("a", &late)
    };
    let q = a.open(&id, Durability::Durable, true).await.unwrap();
    late.claim(4, 0, 2, 1);
    let first = event(1, 1);
    fenced(
        q.store.append(&[(&first, 10)]).await.map(drop),
        "a fence not raised yet",
    );
    a.claim_slots("late", &[(0, 1), (1, 1)]).await.unwrap();
    q.store.append(&[(&first, 10)]).await.unwrap();
    q.store.close(true).await;
}
