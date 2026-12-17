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
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct QueueId {
    pub scene: String,
    pub node: String,
    /// Cluster mode: the epoch of this instance's lease on the scene
    /// ([`Fence`]); `None` on a single server (nothing fenced).
    pub fence: Fence,
}

/// The scene lease's epoch a queue's writes go under (cluster mode), or
/// `None` (a single server: nothing is fenced).
///
/// A database store keeps the highest epoch it has seen per scene. Opening
/// a queue or preparing a scene with a higher one raises it (the new owner
/// takes over); with a lower one it's refused ([`StoreError::Fenced`]), and
/// so is every write of a queue opened under an epoch that's since been
/// raised: a paused previous owner can't append to, delete from or drop a
/// queue the new owner has adopted. Epochs come from the cluster's leases,
/// which only ever go up; 0 means "not this instance's scene" and is always
/// refused. File stores (SQLite) are per instance and fence nothing (cluster
/// mode refuses them for queues).
pub(crate) type Fence = Option<i64>;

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

/// A queue a store keeps, as [`QueueBackend::stored`] lists it (`id`: the
/// store's own, so [`QueueBackend::collect`] drops exactly what was listed,
/// never a queue opened since).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StoredQueue {
    pub id: i64,
    pub scene: String,
    pub node: String,
    pub durable: bool,
}

/// What a store keeps: its queues and its scenes' fences (scene, epoch).
#[derive(Clone, Debug, Default)]
pub(crate) struct Stored {
    pub queues: Vec<StoredQueue>,
    pub fences: Vec<(String, i64)>,
}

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
        fences: &[(String, i64)],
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
    /// in order; otherwise it starts empty (a replaced node's previous queue
    /// may still be closing, with its own store). The queue's [`Fence`] is
    /// raised, or the open refused, as for `prepare_scene`; the store's
    /// writes then check it.
    async fn open(
        &self,
        queue: &QueueId,
        durability: Durability,
        adopt: bool,
    ) -> Result<Opened, StoreError>;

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
        _fence: Fence,
    ) -> Result<(), StoreError> {
        Ok(())
    }

    async fn open(&self, _: &QueueId, _: Durability, _: bool) -> Result<Opened, StoreError> {
        Err(StoreError::Unavailable(format!(
            "store \"{}\": this build has no Postgres support (feature `postgres`)",
            self.name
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

/// What fencing promises, on two instances' backends of one shared store
/// (the database backends' tests run it).
#[cfg(all(test, any(feature = "postgres", feature = "mysql")))]
pub(crate) async fn check_fencing(old: &dyn QueueBackend, new: &dyn QueueBackend) {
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

    // The old owner, under epoch 1: two events kept, one delivered.
    old.prepare_scene("scene", &durable, Some(1)).await.unwrap();
    let a = old
        .open(&queue(Some(1)), Durability::Durable, true)
        .await
        .unwrap();
    let (e0, e1, e2) = (event(0), event(1), event(2));
    let seqs = a.store.append(&[(&e0, 10), (&e1, 10)]).await.unwrap();
    // A spill queue of the same scene, for the new owner's preparation.
    let spill = old
        .open(
            &QueueId {
                node: "s".into(),
                ..queue(Some(1))
            },
            Durability::Spill,
            false,
        )
        .await
        .unwrap();

    // The new owner takes over under epoch 2 and adopts what's there.
    new.prepare_scene("scene", &durable, Some(2)).await.unwrap();
    let b = new
        .open(&queue(Some(2)), Durability::Durable, true)
        .await
        .unwrap();
    assert_eq!(b.rows, 2);

    // Whatever the old owner still tries is refused, and changes nothing.
    fenced(a.store.append(&[(&e2, 10)]).await.map(drop), "append");
    fenced(a.store.delete(&seqs[..1]).await, "delete");
    fenced(a.store.delete_through(seqs[1]).await, "delete_through");
    fenced(
        spill.store.append(&[(&e2, 10)]).await.map(drop),
        "spill append",
    );
    a.store.close(true).await; // refused: logged, nothing dropped
    spill.store.close(true).await;
    fenced(
        old.prepare_scene("scene", &durable, Some(1)).await,
        "prepare under the old epoch",
    );
    for epoch in [1, 0] {
        fenced(
            old.open(&queue(Some(epoch)), Durability::Durable, true)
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
#[cfg(all(test, any(feature = "postgres", feature = "mysql")))]
pub(crate) async fn check_collecting(a: &dyn QueueBackend, b: &dyn QueueBackend) {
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
    };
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
    a.prepare_scene("scene", &durable, Some(1)).await.unwrap();
    let d = a
        .open(&id("d", Some(1)), Durability::Durable, true)
        .await
        .unwrap();
    d.store.append(&[(&event, 10), (&event, 10)]).await.unwrap();
    let s = a
        .open(&id("s", Some(1)), Durability::Spill, false)
        .await
        .unwrap();
    s.store.append(&[(&event, 10)]).await.unwrap();
    let listed = b.stored().await.unwrap();
    assert_eq!(
        nodes(&listed),
        [("d".to_string(), true), ("s".to_string(), false)]
    );
    assert_eq!(listed.fences, [("scene".to_string(), 1)]);

    // Meanwhile b takes the scene over (epoch 2) and opens a new queue.
    d.store.close(false).await;
    s.store.close(false).await;
    b.prepare_scene("scene", &durable, Some(2)).await.unwrap();
    let fresh = b
        .open(&id("new", Some(2)), Durability::Durable, true)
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
        [("scene".to_string(), 2)],
        "a raised fence stays"
    );
    // Again: nothing listed is left.
    assert_eq!(a.collect(&all, &listed.fences).await.unwrap(), 0);

    // A purge under the old epoch is refused; under b's it goes.
    assert!(matches!(
        a.drop_stored("scene", None, Some(1)).await,
        Err(StoreError::Fenced(_))
    ));
    assert_eq!(b.stored().await.unwrap().queues.len(), 1);
    // One under a newer epoch (nobody held the lease) keeps b out after.
    fresh.store.close(false).await;
    assert_eq!(a.drop_stored("scene", None, Some(3)).await.unwrap(), 1);
    assert!(a.stored().await.unwrap().queues.is_empty());
    assert!(matches!(
        b.open(&id("new", Some(2)), Durability::Durable, true)
            .await
            .map(drop),
        Err(StoreError::Fenced(_))
    ));
}
