use crate::modules::node_config::PreflightRetryConfig;
use flwrs_core::config::{self, main_config};
use serde::Deserialize;
use std::path::PathBuf;

/// How a Postgres store lays out node queues' tables.
#[derive(
    Deserialize, serde::Serialize, Clone, Copy, Debug, Default, PartialEq, Eq, utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub(crate) enum QueueTables {
    /// A table per queue, `queue_<registry id>`.
    #[default]
    PerQueue,
    /// Two shared tables (`durable_events`, `spill_events`).
    Shared,
}

/// `[director]` config section. Every field is optional.
#[derive(Deserialize, Clone, Debug, serde::Serialize, utoipa::ToSchema)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct DirectorConfig {
    /// An event is dropped once it has been handed over this many times
    /// (stops runaway loops in cyclic scenes).
    pub max_hops: u32,
    /// The store (`[stores.<name>]`) node queues keep their events in, for
    /// nodes and scenes that don't say (`runtime.queue.store`, a scene's
    /// `defaults.queue_store`), unless a store for their kind is set (below).
    pub queue_store: String,
    /// The store of spill queues (a database or file store, never a message
    /// broker), for nodes and scenes that don't say; none: `queue_store`.
    /// Also where tunnel logs and plugins' state go unless they say.
    pub spill_queue_store: Option<String>,
    /// The store of hot scenes' durable queues; none: `queue_store`.
    pub durable_queue_store: Option<String>,
    /// The store of cool scenes' shared queues; none: `queue_store`.
    pub cool_queue_store: Option<String>,
    /// File stores: where queue files go,
    /// `<spool_dir>/<scene-id>/<node-id>.<ulid>.db` (relative to the store's
    /// `dir`). Orphans (of deleted scenes and nodes) go when the director
    /// starts; durable queues' files stay until their node replays them.
    #[schema(value_type = String)]
    pub spool_dir: PathBuf,
    /// Postgres stores: the schema holding node queues' tables; MySQL /
    /// MariaDB stores: the database (created if missing; lowercase letters,
    /// digits and `_`).
    pub queue_schema: String,
    /// Postgres and MySQL / MariaDB stores: `per_queue` (the default) gives
    /// each queue a table of its own (`queue_<id>`, created and dropped with
    /// the queue: needs the right to create tables); `shared` keeps every
    /// queue's events in two shared tables, for a role without that right
    /// (the tables can be made beforehand by an administrator).
    pub queue_tables: QueueTables,
    /// The store tunnel logs are kept in (tunnel sinks with
    /// `transport.type = "log"` that don't name one); none:
    /// `spill_queue_store`, else `queue_store`.
    pub tunnel_store: Option<String>,
    /// Postgres stores: the schema holding tunnel logs' tables; MySQL /
    /// MariaDB stores: the database. File stores: a file per tunnel under
    /// `<spool_dir>/tunnels/`.
    pub tunnel_schema: String,
    /// Spill to disk for nodes that don't say (`runtime.queue.spill.enabled`).
    pub spill_default: bool,
    /// Memory soft limit across all spill-enabled queues: once reached, their
    /// new events go to disk.
    pub memory_soft_inflight_bytes: u64,
    /// Limit on the bytes all spill and durable queues keep in their stores.
    pub spill_max_bytes: u64,
    /// File stores: never write if the spool filesystem would have less free
    /// space than this.
    pub spill_min_free_bytes: u64,
    /// Local nodes' folders (their working directories): `<nodes_dir>/<scene-id>/<node-id>/`.
    /// Kept until the node or its scene is deleted.
    #[schema(value_type = String)]
    pub nodes_dir: PathBuf,
    /// Files uploaded to nodes: `<files_dir>/<stem>_<sha256><.ext>`, stored
    /// once per name and content; removed once no node has them.
    #[schema(value_type = String)]
    pub files_dir: PathBuf,
    /// Cores each plugin may use, for nodes that don't say (`runtime.threads`)
    /// and plugins whose manifest has no `runtime_defaults.threads`; `None` or
    /// 0: the plugins decide. Keeps cores free for other work on the machine.
    pub plugin_threads: Option<u32>,
    /// How a scene waits out retryable pre-flight problems (state `WAITING`)
    /// before it starts or fails; scenes can override it in their `defaults`.
    pub preflight_retry: PreflightRetryConfig,
}

impl Default for DirectorConfig {
    fn default() -> Self {
        Self {
            max_hops: 32,
            queue_store: flwrs_core::store::BUILT_IN.to_string(),
            spill_queue_store: None,
            durable_queue_store: None,
            cool_queue_store: None,
            spool_dir: PathBuf::from("./scenes"),
            queue_schema: "flwrs_queues".to_string(),
            queue_tables: QueueTables::default(),
            tunnel_store: None,
            tunnel_schema: "flwrs_tunnels".to_string(),
            spill_default: false,
            memory_soft_inflight_bytes: 128 * 1024 * 1024,
            spill_max_bytes: 10 * 1024 * 1024 * 1024,
            spill_min_free_bytes: 1024 * 1024 * 1024,
            nodes_dir: PathBuf::from("./nodes"),
            files_dir: PathBuf::from("./files"),
            plugin_threads: None,
            preflight_retry: PreflightRetryConfig::default(),
        }
    }
}

impl DirectorConfig {
    /// The stores the server names for node queues.
    pub(crate) fn store_picks(&self) -> super::queue::picks::StorePicks {
        super::queue::picks::StorePicks {
            any: Some(self.queue_store.clone()),
            spill: self.spill_queue_store.clone(),
            durable: self.durable_queue_store.clone(),
            cool: self.cool_queue_store.clone(),
        }
    }

    /// Where data that needs a database (tunnel logs, plugins' state) goes
    /// unless it names a store: the spill queues' store (never a broker).
    pub(crate) fn database_store(&self) -> &str {
        self.spill_queue_store
            .as_deref()
            .unwrap_or(&self.queue_store)
    }

    pub(crate) fn read() -> Self {
        // A missing or invalid section falls back to the defaults (errors are
        // printed by the config reader).
        config::read_struct(main_config(), &["director".to_string()]).unwrap_or_default()
    }
}
