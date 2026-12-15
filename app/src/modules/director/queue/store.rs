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
//! [`collect_garbage`] at start, [`prepare_scene`] before a scene starts,
//! [`drop_stored`] for a purge of a queue that isn't running,
//! [`scene_stopped`] and [`remove_scene`] when a scene stops or is deleted.
//!
//! [`init`]: QueueBackend::init
//! [`collect_garbage`]: QueueBackend::collect_garbage
//! [`prepare_scene`]: QueueBackend::prepare_scene
//! [`drop_stored`]: QueueBackend::drop_stored
//! [`scene_stopped`]: QueueBackend::scene_stopped
//! [`remove_scene`]: QueueBackend::remove_scene

use super::index::Listing;
use crate::modules::hub::wire::DataEvent;
use async_trait::async_trait;
use flwrs_core::store::{StoreConfig, StoreError, Stores};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

/// A node's inbound queue.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct QueueId {
    pub scene: String,
    pub node: String,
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

/// A configured store as node queues use it.
#[async_trait]
pub(crate) trait QueueBackend: Send + Sync {
    /// The store's name (`[stores.<name>]`), for logs.
    fn name(&self) -> &str;

    /// Once, at director start, before anything else: the backend's base
    /// structures (SQLite: the spool folder) and a check that they're usable.
    async fn init(&self) -> Result<(), StoreError>;

    /// At director start, after [`init`](Self::init): drops whatever no
    /// live queue owns (scenes and nodes that are gone). Queues of existing
    /// nodes stay: durable ones replay them when their scene runs.
    async fn collect_garbage(&self, live: &LiveQueues);

    /// Before a scene starts (fresh, not a reload): the scene's own
    /// structures, and leftovers of its nodes other than `durable` (those
    /// adopt theirs) go.
    async fn prepare_scene(&self, scene: &str, durable: &HashSet<String>)
    -> Result<(), StoreError>;

    /// Opens a queue's store, creating it if missing. With `adopt` (a fresh
    /// start of a durable queue), it takes over what's stored for the node,
    /// in order; otherwise it starts empty (a replaced node's previous queue
    /// may still be closing, with its own store).
    async fn open(
        &self,
        queue: &QueueId,
        durability: Durability,
        adopt: bool,
    ) -> Result<Opened, StoreError>;

    /// Drops everything stored for a node's queue (or every queue of the
    /// scene with `None`), whatever its state. Returns how many events went.
    async fn drop_stored(&self, scene: &str, node: Option<&str>) -> u64;

    /// A scene stopped: its structures go if nothing is left in them
    /// (durable queues keep theirs).
    async fn scene_stopped(&self, scene: &str);

    /// A scene is gone: everything of it goes.
    async fn remove_scene(&self, scene: &str);

    /// Whether `bytes` more may be written for the scene's queues. `Err`
    /// says why not, for the log (SQLite: the free-space guard).
    async fn has_room(&self, scene: &str, bytes: u64) -> Result<(), String>;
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
}

/// `[director] queue_store` and the spool settings file backends use.
#[derive(Clone, Debug)]
pub(crate) struct QueueStoreSettings {
    /// The store node queues use unless a node or scene names another.
    pub default_store: String,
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
}

/// A store this build can't use for queues (its backend's feature is off):
/// refuses to open queues, so only scenes that use it fail.
#[cfg(not(all(feature = "postgres", feature = "mysql")))]
struct Unsupported {
    name: String,
}

#[cfg(not(all(feature = "postgres", feature = "mysql")))]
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
    ) -> Result<(), StoreError> {
        Ok(())
    }

    async fn open(&self, _: &QueueId, _: Durability, _: bool) -> Result<Opened, StoreError> {
        Err(StoreError::Unavailable(format!(
            "store \"{}\": this build has no Postgres support (feature `postgres`)",
            self.name
        )))
    }

    async fn drop_stored(&self, _scene: &str, _node: Option<&str>) -> u64 {
        0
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
    default_store: String,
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
                }),
            };
            by_name.insert(name.to_string(), backend);
        }
        stores
            .get(&settings.default_store)
            .map_err(|e| format!("[director] queue_store: {e}"))?;
        if let Some(why) = refused.get(&settings.default_store) {
            return Err(format!("[director] queue_store: {why}"));
        }
        Ok(Self {
            by_name: Arc::new(by_name),
            refused: Arc::new(refused),
            default_store: settings.default_store.clone(),
        })
    }

    /// One SQLite store (the built-in one) keeping queues in `spool_dir`.
    #[cfg(test)]
    pub(crate) fn sqlite_at(spool_dir: &std::path::Path, min_free_bytes: u64) -> Self {
        Self::new(
            &Stores::default(),
            &QueueStoreSettings {
                default_store: flwrs_core::store::BUILT_IN.to_string(),
                spool_dir: spool_dir.to_path_buf(),
                min_free_bytes,
                postgres_schema: "flwrs_queues".into(),
                postgres_tables: Default::default(),
            },
        )
        .expect("one store")
    }

    /// Tests: these backends, the first one the default.
    #[cfg(test)]
    pub(crate) fn from_backends(backends: Vec<Arc<dyn QueueBackend>>) -> Self {
        let default_store = backends[0].name().to_string();
        Self {
            by_name: Arc::new(
                backends
                    .into_iter()
                    .map(|b| (b.name().to_string(), b))
                    .collect(),
            ),
            refused: Arc::default(),
            default_store,
        }
    }

    /// The store node queues use by default.
    pub(crate) fn default_store(&self) -> &str {
        &self.default_store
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
