//! Tunnel logs (a tunnel sink with `transport.type = "log"`): the sink's
//! events appended to a log in a store, which each tunnel source reads from
//! a position of its own, kept in the store too. So a source that's
//! stopped, moving or on an instance that died loses nothing the log still
//! keeps (by age and size: `retention`, `max_bytes`).
//!
//! Backend-neutral, as node queues are (`queue/store.rs`): a
//! [`TunnelLogBackend`] is one configured store as tunnel logs use it (a
//! table per tunnel, and one for its readers, in `[director]
//! tunnel_schema`; SQLite: a file per tunnel under `<spool_dir>/tunnels/`);
//! a [`TunnelLog`] is one tunnel's log. Another kind of log (a broker) would
//! implement the same two traits.
//!
//! Seqs are dense (1, 2, …): one sink appends to a tunnel, its batches one
//! at a time, numbered from the log's own counter in the append's
//! transaction. A gap a reader sees is what retention dropped before it
//! read it ([`Read::skipped`]).
//!
//! Fencing (cluster mode) as for queues: the sink's appends go under its
//! scene lease's epoch ([`TunnelLog::claim_writer`]), a reader's position
//! under its own scene's ([`TunnelLog::open_reader`]); a higher epoch
//! claimed since refuses them ([`StoreError::Fenced`]). A sink in a
//! partitioned scene runs on every host, each appending its slots' events
//! ([`TunnelLog::append_slots`]): the log keeps an epoch per slot, slot 0's
//! being the single writer's (a scene that isn't partitioned has one slot,
//! 0), so a scene that turns partitioned fences its former only host.

#[cfg(test)]
pub(crate) mod conformance;
#[cfg(feature = "mysql")]
pub(crate) mod mysql;
#[cfg(feature = "postgres")]
pub(crate) mod postgres;
pub(crate) mod sqlite;

use super::queue::store::Row;

/// The epoch of the scene lease a tunnel log's writer or reader works
/// under (cluster mode), or `None` (a single server: nothing fenced).
pub(crate) type Fence = Option<i64>;
use crate::modules::hub::wire::DataEvent;
use crate::modules::tunnel::StartFrom;
use async_trait::async_trait;
use flwrs_core::store::{StoreConfig, StoreError, Stores};
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;

/// The folder under a file store's `spool_dir` holding tunnel logs (node
/// queues' garbage collection leaves it alone).
pub(crate) const TUNNELS_DIR: &str = "tunnels";

/// A tunnel's tables' (or file's) name part: from the store and the
/// broadcast id (any characters there), 16 hex digits of their SHA-256.
pub(crate) fn tag(store: &str, broadcast_id: &str) -> String {
    let digest = aws_lc_rs::digest::digest(
        &aws_lc_rs::digest::SHA256,
        format!("{store}\0{broadcast_id}").as_bytes(),
    );
    digest.as_ref()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// What a read found.
#[derive(Default)]
pub(crate) struct Read {
    /// The events after the position asked for, in order.
    pub rows: Vec<Row>,
    /// Events after that position the log no longer keeps (retention):
    /// the reader goes on past them.
    pub skipped: u64,
    /// The newest event's seq (0: none yet).
    pub last_seq: i64,
}

/// A reader's position, as [`TunnelLog::readers`] lists them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReaderRow {
    pub reader: String,
    /// The last event it confirmed.
    pub position: i64,
}

/// A log's figures, for reports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LogFigures {
    pub last_seq: i64,
    /// Events kept (an estimate: appended minus trimmed).
    pub bytes: i64,
}

/// A configured store as tunnel logs use it.
#[async_trait]
pub(crate) trait TunnelLogBackend: Send + Sync {
    /// The store's name (`[stores.<name>]`).
    fn name(&self) -> &str;

    /// Once, before anything else: the backend's base structures (its
    /// registry; SQLite: the folder).
    async fn init(&self) -> Result<(), StoreError>;

    /// A tunnel's log, made if missing.
    async fn open(&self, broadcast_id: &str) -> Result<Arc<dyn TunnelLog>, StoreError>;

    /// The tunnels it keeps logs of (broadcast ids).
    async fn tunnels(&self) -> Result<Vec<String>, StoreError>;

    /// Drops a tunnel's log and its readers (gone for good: no sink names
    /// it). Nothing to drop is fine.
    async fn drop_tunnel(&self, broadcast_id: &str) -> Result<(), StoreError>;
}

/// One tunnel's log.
#[async_trait]
pub(crate) trait TunnelLog: Send + Sync {
    /// For logs: where it is.
    fn describe(&self) -> String;

    /// The sink's instance takes the log over: its epoch is raised to
    /// `fence` (refused if a higher one was claimed). `None`: nothing to
    /// claim (a single server).
    async fn claim_writer(&self, fence: Fence) -> Result<(), StoreError>;

    /// Appends `events` (with their sizes) at `time` (Unix ms), in one
    /// transaction; returns the last one's seq. Fenced by the writer epoch.
    async fn append(
        &self,
        events: &[(DataEvent, usize)],
        time: i64,
        fence: Fence,
    ) -> Result<i64, StoreError>;

    /// [`append`](Self::append) by one of several writers: under `slots`,
    /// those of the events with the epoch each is held at here. Each slot's
    /// epoch is raised to it; refused, with nothing appended, if one has a
    /// higher one.
    async fn append_slots(
        &self,
        events: &[(DataEvent, usize)],
        time: i64,
        slots: &[(i32, i64)],
    ) -> Result<i64, StoreError>;

    /// Up to `limit` events after `after`, stopping once they pass
    /// `max_bytes` (at least one).
    async fn read(&self, after: i64, limit: usize, max_bytes: u64) -> Result<Read, StoreError>;

    /// A reader's position, set first by `start` (the newest event, or
    /// before the oldest kept) and kept from then on; its epoch is raised
    /// to `fence` (refused if a higher one was claimed).
    async fn open_reader(
        &self,
        reader: &str,
        start: StartFrom,
        fence: Fence,
    ) -> Result<i64, StoreError>;

    /// A reader got as far as `seq` (never back). Fenced by its epoch.
    async fn confirm(&self, reader: &str, seq: i64, fence: Fence) -> Result<(), StoreError>;

    /// Every reader's position.
    async fn readers(&self) -> Result<Vec<ReaderRow>, StoreError>;

    /// Forgets readers (sources that are gone).
    async fn drop_readers(&self, readers: &[String]) -> Result<(), StoreError>;

    /// Drops events appended before `before` (Unix ms), and the oldest
    /// beyond `max_bytes`; returns how many went.
    async fn trim(&self, before: i64, max_bytes: u64) -> Result<u64, StoreError>;

    async fn figures(&self) -> Result<LogFigures, StoreError>;
}

/// The stores tunnel logs may use, opened logs shared (a sink and the
/// sources reading it on this instance use one handle).
#[derive(Clone)]
pub(crate) struct TunnelLogs {
    by_name: Arc<BTreeMap<String, Arc<dyn TunnelLogBackend>>>,
    refused: Arc<BTreeMap<String, String>>,
    default_store: String,
    open: Arc<Mutex<HashMap<LogKey, Arc<dyn TunnelLog>>>>,
    /// Tunnels by (store, broadcast id): a counter bumped by appends seen
    /// here (this instance's sinks, other instances' notices), for readers
    /// to wait on.
    appended: Arc<Mutex<HashMap<LogKey, tokio::sync::watch::Sender<u64>>>>,
}

/// What the tunnel log stores are set up from.
#[derive(Clone, Debug)]
#[cfg_attr(
    not(any(feature = "postgres", feature = "mysql")),
    allow(dead_code, reason = "schema: database stores only")
)]
pub(crate) struct TunnelLogSettings {
    /// `[director] tunnel_store`, else `queue_store`.
    pub default_store: String,
    /// File stores: `<spool_dir>` (logs in its `tunnels/` folder).
    pub spool_dir: PathBuf,
    /// `[director] tunnel_schema`.
    pub schema: String,
}

/// A log's store and broadcast id.
type LogKey = (String, String);

/// A store this build can't use for logs (its feature is missing).
#[cfg_attr(all(feature = "postgres", feature = "mysql"), allow(dead_code))]
struct Unsupported {
    name: String,
}

#[async_trait]
impl TunnelLogBackend for Unsupported {
    fn name(&self) -> &str {
        &self.name
    }
    async fn init(&self) -> Result<(), StoreError> {
        Ok(())
    }
    async fn open(&self, _: &str) -> Result<Arc<dyn TunnelLog>, StoreError> {
        Err(StoreError::Unavailable(format!(
            "store \"{}\": this server was built without its backend",
            self.name
        )))
    }
    async fn tunnels(&self) -> Result<Vec<String>, StoreError> {
        Ok(vec![])
    }
    async fn drop_tunnel(&self, _: &str) -> Result<(), StoreError> {
        Ok(())
    }
}

impl TunnelLogs {
    /// Every configured store; with `shared_only` (cluster mode) file
    /// stores are refused (named, with the reason).
    pub(crate) fn new(
        stores: &Stores,
        settings: &TunnelLogSettings,
        shared_only: bool,
    ) -> Result<Self, String> {
        let mut by_name: BTreeMap<String, Arc<dyn TunnelLogBackend>> = BTreeMap::new();
        let mut refused = BTreeMap::new();
        for (name, config) in stores.iter() {
            let backend: Arc<dyn TunnelLogBackend> = match config {
                StoreConfig::Nats(_) | StoreConfig::Kafka(_) => {
                    refused.insert(
                        name.to_string(),
                        format!(
                            "store \"{name}\" is a message broker: tunnel logs need a database or file store"
                        ),
                    );
                    continue;
                }
                StoreConfig::Sqlite(_) if shared_only => {
                    refused.insert(
                        name.to_string(),
                        format!(
                            "store \"{name}\" is a SQLite store: cluster mode needs stores every instance shares (Postgres, MySQL / MariaDB)"
                        ),
                    );
                    continue;
                }
                StoreConfig::Sqlite(sqlite) => Arc::new(sqlite::SqliteLogs::new(
                    name,
                    sqlite.resolve(&settings.spool_dir).join(TUNNELS_DIR),
                )),
                #[cfg(feature = "postgres")]
                StoreConfig::Postgres(pg) => Arc::new(postgres::PostgresLogs::new(
                    name,
                    pg.clone(),
                    &settings.schema,
                )),
                #[cfg(not(feature = "postgres"))]
                StoreConfig::Postgres(_) => Arc::new(Unsupported {
                    name: name.to_string(),
                }),
                #[cfg(feature = "mysql")]
                StoreConfig::Mysql(my) => {
                    Arc::new(mysql::MysqlLogs::new(name, my.clone(), &settings.schema))
                }
                #[cfg(not(feature = "mysql"))]
                StoreConfig::Mysql(_) => Arc::new(Unsupported {
                    name: name.to_string(),
                }),
            };
            by_name.insert(name.to_string(), backend);
        }
        stores
            .get(&settings.default_store)
            .map_err(|e| format!("[director] tunnel_store: {e}"))?;
        if let Some(why) = refused.get(&settings.default_store) {
            return Err(format!("[director] tunnel_store: {why}"));
        }
        Ok(Self::from_parts(
            by_name,
            refused,
            settings.default_store.clone(),
        ))
    }

    fn from_parts(
        by_name: BTreeMap<String, Arc<dyn TunnelLogBackend>>,
        refused: BTreeMap<String, String>,
        default_store: String,
    ) -> Self {
        Self {
            by_name: Arc::new(by_name),
            refused: Arc::new(refused),
            default_store,
            open: Arc::default(),
            appended: Arc::default(),
        }
    }

    /// Tests: these backends, the first one the default.
    #[cfg(test)]
    pub(crate) fn from_backends(backends: Vec<Arc<dyn TunnelLogBackend>>) -> Self {
        let default_store = backends[0].name().to_string();
        Self::from_parts(
            backends
                .into_iter()
                .map(|b| (b.name().to_string(), b))
                .collect(),
            BTreeMap::new(),
            default_store,
        )
    }

    /// The store a log uses: its own, else the default.
    pub(crate) fn store_of<'a>(&'a self, store: Option<&'a str>) -> &'a str {
        store.unwrap_or(&self.default_store)
    }

    /// The backend of the store called `name` (`None`: the default).
    pub(crate) fn get(&self, name: Option<&str>) -> Result<Arc<dyn TunnelLogBackend>, StoreError> {
        let name = self.store_of(name);
        if let Some(why) = self.refused.get(name) {
            return Err(StoreError::Refused(why.clone()));
        }
        self.by_name
            .get(name)
            .cloned()
            .ok_or_else(|| StoreError::UnknownStore(name.to_string()))
    }

    /// Every backend.
    pub(crate) fn all(&self) -> impl Iterator<Item = &Arc<dyn TunnelLogBackend>> {
        self.by_name.values()
    }

    /// A tunnel's log in `store` (`None`: the default), shared.
    pub(crate) async fn open(
        &self,
        store: Option<&str>,
        broadcast_id: &str,
    ) -> Result<Arc<dyn TunnelLog>, StoreError> {
        let key = (self.store_of(store).to_string(), broadcast_id.to_string());
        if let Some(log) = self.open.lock().get(&key) {
            return Ok(log.clone());
        }
        let log = self.get(store)?.open(broadcast_id).await?;
        Ok(self.open.lock().entry(key).or_insert(log).clone())
    }

    /// Drops a tunnel's log in `store`, and the handle kept of it.
    pub(crate) async fn drop_tunnel(
        &self,
        store: &str,
        broadcast_id: &str,
    ) -> Result<(), StoreError> {
        self.open
            .lock()
            .remove(&(store.to_string(), broadcast_id.to_string()));
        self.get(Some(store))?.drop_tunnel(broadcast_id).await
    }

    /// Appends to a tunnel were made (here, or on another instance): its
    /// readers here look again.
    pub(crate) fn appended(&self, store: &str, broadcast_id: &str) {
        let key = (store.to_string(), broadcast_id.to_string());
        let mut map = self.appended.lock();
        let tx = map
            .entry(key)
            .or_insert_with(|| tokio::sync::watch::channel(0).0);
        tx.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// What a reader waits on for a tunnel's appends.
    pub(crate) fn watch(
        &self,
        store: &str,
        broadcast_id: &str,
    ) -> tokio::sync::watch::Receiver<u64> {
        let key = (store.to_string(), broadcast_id.to_string());
        self.appended
            .lock()
            .entry(key)
            .or_insert_with(|| tokio::sync::watch::channel(0).0)
            .subscribe()
    }
}

/// Unix ms now.
pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// A refusal: `fence` is below the epoch claimed since (`now`).
pub(crate) fn fenced(what: &str, fence: i64, now: Option<i64>) -> StoreError {
    StoreError::Fenced(match now {
        Some(now) => format!("{what}: claimed under epoch {now}, this write's is {fence}"),
        None => format!("{what}: epoch {fence} can't claim it"),
    })
}

/// The slots whose epoch `append_slots` raises: those of `mine` above what
/// the log has (`now`); refused if the log has a higher one.
#[cfg_attr(
    not(any(feature = "postgres", feature = "mysql")),
    allow(dead_code, reason = "several writers: cluster mode's stores only")
)]
pub(crate) fn raised(
    mine: &[(i32, i64)],
    now: &HashMap<i32, i64>,
) -> Result<Vec<(i32, i64)>, StoreError> {
    let mut out = vec![];
    for (slot, epoch) in mine {
        let had = now.get(slot).copied().unwrap_or(0);
        if *epoch < 1 || had > *epoch {
            return Err(fenced(
                &format!("tunnel log, slot {slot}"),
                *epoch,
                Some(had),
            ));
        }
        if had < *epoch {
            out.push((*slot, *epoch));
        }
    }
    Ok(out)
}

/// How many of `rows` (by size) fit `max_bytes`; at least one.
pub(crate) fn fitting(sizes: impl Iterator<Item = usize>, max_bytes: u64) -> usize {
    let mut total = 0u64;
    let mut n = 0;
    for size in sizes {
        total = total.saturating_add(size as u64);
        if n > 0 && total > max_bytes {
            break;
        }
        n += 1;
    }
    n
}
