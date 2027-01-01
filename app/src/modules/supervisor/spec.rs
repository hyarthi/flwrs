//! Everything needed to run one node, resolved from the node's config and its
//! plugin's registry entry.

use super::workdir::{self, Workdir};
use crate::modules::hub::{ExpectedNode, NodeAuth};
use crate::modules::node_config::{
    EffectiveAuth, LaunchMode, NodeConfig, QueueConfig, RuntimeConfig, SceneDefaults, SpillConfig,
    WhenFull,
};
use crate::modules::plugin::manifest::PluginType;
use crate::modules::plugin::node_rules::{NodeRules, Side};
use crate::modules::plugin::service::Plugin;
use crate::modules::scene::service::NodeUpload;
use flwrs_plugin::package::{CONFIG_DIR, ConfigContent};
use flwrs_plugin::schema::payload::SchemaDefinition;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Built-in defaults. Precedence: the node's
/// `runtime` → the manifest's `runtime_defaults` → these.
pub(crate) const DEFAULT_INIT_TIMEOUT_MS: u64 = 10_000;
pub(crate) const DEFAULT_RECONNECT_TIMEOUT_MS: u64 = 60_000;
pub(crate) const DEFAULT_RESTART_DELAY_MS: u64 = 5_000;
pub(crate) const DEFAULT_KILL_GRACE_MS: u64 = 2_000;
pub(crate) const DEFAULT_SHUTDOWN_GRACE_MS: u64 = 10_000;
pub(crate) const DEFAULT_BACKOFF_MULTIPLIER: f64 = 2.0;
pub(crate) const DEFAULT_BACKOFF_MAX_DELAY_MS: u64 = 300_000;
pub(crate) const DEFAULT_BACKOFF_RESET_AFTER_MS: u64 = 300_000;

/// One node, ready to run.
#[derive(Debug, Clone)]
pub(crate) struct NodeSpec {
    pub scene_id: String,
    pub node_id: String,
    /// What the plugin sends in `Initialize` (and gets in events): the node
    /// id, or a remote node's `remote_id`.
    pub instance_id: String,
    pub plugin_id: String,
    pub plugin_type: PluginType,
    pub plugin_version: String,
    pub in_schema: Option<SchemaDefinition>,
    pub out_schema: Option<SchemaDefinition>,
    pub launch: Launch,
    pub timings: Timings,
    /// The scene fails if this node does.
    pub critical: bool,
    /// The node's inbound queue (sinks and transforms).
    pub queue: QueueSpec,
    pub delivery: DeliverySpec,
    pub max_event_bytes: Option<usize>,
    /// The node's flow limits: node `runtime` → manifest `runtime_defaults`.
    pub flow: crate::modules::hub::Flow,
    /// Where the node keeps its state (manifest `state` and its setting);
    /// `None`: the plugin keeps none worth moving.
    pub state: Option<flwrs_plugin::package::StateKind>,
    /// The slots of its scene held here (set by the director; capability
    /// `SLOTS`).
    pub slots: Option<crate::modules::hub::slots::SceneSlots>,
    /// The key's paths when the plugin is to emit only what belongs to its
    /// slots here (set by the director; sent in its slot claims).
    pub filter_key: crate::modules::slots::Filter,
    /// A cool scene's remote node with replicas on other instances (set by
    /// the director): a second plugin for it is sent to another replica.
    pub replicated: bool,
    /// Its plugin must offer `SLOTS` (set by the director).
    pub needs_slots: bool,
    /// The scene's `defaults.blob_fallback`, else `[blobs] fallback`.
    pub blob_fallback: bool,
    /// Records its spans (set by the director).
    pub tracer: Option<Arc<crate::modules::telemetry::traces::NodeTracer>>,
}

#[derive(Debug, Clone)]
pub(crate) enum Launch {
    /// The supervisor starts the plugin as a child process.
    Local(Box<LocalLaunch>),
    /// The plugin runs elsewhere and connects with these credentials.
    Remote { auth: NodeAuth },
    /// A node type built into the server (`modules/tunnel.rs`): the
    /// director runs it; there's no process and no connection.
    Builtin,
}

#[derive(Debug, Clone)]
pub(crate) struct LocalLaunch {
    /// Absolute path of the executable (in the install folder).
    pub program: PathBuf,
    /// The node's folder: the working directory, prepared before each launch.
    pub workdir: Workdir,
    /// The hub address the plugin connects to.
    pub hub_addr: SocketAddr,
    /// `--log-level` value.
    pub log_level: String,
    /// The cores the plugin may use, as its manifest's `threads` takes them.
    pub threads: Option<ThreadsDelivery>,
    /// The node's `launch_args` delivered as arguments (file settings as
    /// paths into `config/`); appended after the bootstrap args.
    pub args: Vec<String>,
    /// The node's `launch_args` delivered as environment variables.
    pub env: Vec<(String, String)>,
}

impl LocalLaunch {
    /// The full argument list: bootstrap args, then the node's own.
    pub(crate) fn argv(&self, node_id: &str) -> Vec<String> {
        let mut argv = vec![
            "--id".to_string(),
            node_id.to_string(),
            "--host".to_string(),
            self.hub_addr.ip().to_string(),
            "--port".to_string(),
            self.hub_addr.port().to_string(),
            "--log-level".to_string(),
            self.log_level.clone(),
        ];
        if let Some(ThreadsDelivery::Arg(flag, value)) = &self.threads {
            argv.extend([format!("--{flag}"), value.clone()]);
        }
        argv.extend(self.args.iter().cloned());
        argv
    }
}

/// How the supervisor gives a local plugin its core count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ThreadsDelivery {
    /// `--<flag> <value>`, after the bootstrap arguments.
    Arg(String, String),
    /// An environment variable.
    Env(String, String),
}

impl LocalLaunch {
    /// The environment the plugin gets: its launch args' variables, and the
    /// core count if it takes it as one.
    pub(crate) fn environment(&self) -> Vec<(String, String)> {
        let mut env = self.env.clone();
        if let Some(ThreadsDelivery::Env(name, value)) = &self.threads {
            env.push((name.clone(), value.clone()));
        }
        env
    }
}

/// The core count `n` (0: the plugin decides) as the manifest's `threads`
/// takes it; nothing for a plugin that doesn't declare it.
pub(crate) fn threads_delivery(
    manifest: &flwrs_plugin::package::Manifest,
    n: Option<u32>,
) -> Option<ThreadsDelivery> {
    let n = n.filter(|n| *n > 0)?;
    let threads = manifest.threads.as_ref()?;
    let value = threads.value_for(n);
    Some(match threads.via {
        flwrs_plugin::package::ThreadsVia::Arg => ThreadsDelivery::Arg(threads.name.clone(), value),
        flwrs_plugin::package::ThreadsVia::Env => ThreadsDelivery::Env(threads.name.clone(), value),
    })
}

pub(crate) const DEFAULT_QUEUE_CAPACITY: usize = 1024;
pub(crate) const DEFAULT_QUEUE_MAX_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const DEFAULT_BLOCK_TIMEOUT_MS: u64 = 30_000;

/// A node's inbound queue settings, with defaults applied (same precedence
/// as the timings).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct QueueSpec {
    pub capacity: usize,
    pub max_bytes: usize,
    /// `None`: the director decides (`block`, or `drop_newest` on a cycle).
    pub when_full: Option<WhenFull>,
    pub block_timeout: Duration,
    /// `drop_oldest`: the most events one push may evict; `None` = no limit.
    pub max_evictions: Option<usize>,
    /// `runtime.queue.spill.enabled`; `None` = the director's `spill_default`.
    pub spill_enabled: Option<bool>,
    /// Limits that apply when spill is on.
    pub spill: SpillSpec,
    /// `runtime.queue.durable`; `None` = the scene's default.
    pub durable: Option<bool>,
    /// The node's own `runtime.queue.store`, `spill_store`,
    /// `durable_store`, `cool_store` (`queue::picks`).
    pub stores: crate::modules::director::queue::picks::StorePicks,
}

pub(crate) const DEFAULT_MAX_ATTEMPTS: u32 = 5;
pub(crate) const DEFAULT_RETRY_DELAY_MS: u64 = 1_000;

/// Redelivery to a plugin with ACKS (`runtime.delivery`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DeliverySpec {
    /// Deliveries of one event (the first included) before it's dead-lettered.
    pub max_attempts: u32,
    /// Wait before redelivering an event the plugin rejected with retry.
    pub retry_delay: Duration,
}

impl DeliverySpec {
    pub(crate) fn resolve(node: &RuntimeConfig, defaults: &RuntimeConfig) -> Self {
        let (n, d) = (node.delivery.as_ref(), defaults.delivery.as_ref());
        Self {
            max_attempts: n
                .and_then(|x| x.max_attempts)
                .or(d.and_then(|x| x.max_attempts))
                .map_or(DEFAULT_MAX_ATTEMPTS, |v| {
                    u32::try_from(v).unwrap_or(u32::MAX)
                }),
            retry_delay: Duration::from_millis(
                n.and_then(|x| x.retry_delay_ms)
                    .or(d.and_then(|x| x.retry_delay_ms))
                    .unwrap_or(DEFAULT_RETRY_DELAY_MS),
            ),
        }
    }
}

pub(crate) const DEFAULT_SPILL_MEMORY_MAX_EVENTS: usize = 256;
pub(crate) const DEFAULT_SPILL_MEMORY_MAX_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const DEFAULT_SPILL_DISK_MAX_EVENTS: u64 = 1_000_000;
pub(crate) const DEFAULT_SPILL_DISK_MAX_BYTES: u64 = 1024 * 1024 * 1024;
pub(crate) const DEFAULT_SPILL_REFILL_WATERMARK: f64 = 0.25;
pub(crate) const DEFAULT_SPILL_WRITE_BATCH: usize = 256;
pub(crate) const DEFAULT_SPILL_INDEX_MAX_EVENTS: usize = 65_536;

/// A spilling queue's limits (`runtime.queue.spill`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SpillSpec {
    /// Memory soft limit: beyond it, new events go to disk.
    pub memory_max_events: usize,
    pub memory_max_bytes: usize,
    /// Disk limit: beyond it, the queue is full (`when_full` applies).
    pub disk_max_events: u64,
    pub disk_max_bytes: u64,
    /// Refill from disk once memory is below this share of its soft limit.
    pub refill_watermark: f64,
    /// Events per disk write transaction.
    pub write_batch: usize,
    /// Rows on disk only listed in memory (seq and size: 16 bytes each);
    /// more are read from the file once the list is below the watermark.
    pub index_max_events: usize,
}

/// The manifest's `runtime_defaults` (none = the built-in defaults).
pub(crate) fn runtime_defaults(
    manifest: &flwrs_plugin::package::Manifest,
) -> Result<RuntimeConfig, String> {
    match &manifest.runtime_defaults {
        Some(value) => RuntimeConfig::parse(value),
        None => Ok(RuntimeConfig::default()),
    }
}

impl QueueSpec {
    pub(crate) fn resolve(node: &RuntimeConfig, defaults: &RuntimeConfig) -> Self {
        let (n, d) = (node.queue.as_ref(), defaults.queue.as_ref());
        let size = |f: fn(&QueueConfig) -> Option<u64>, builtin: usize| {
            n.and_then(f)
                .or(d.and_then(f))
                .map_or(builtin, |v| usize::try_from(v).unwrap_or(usize::MAX))
        };
        Self {
            capacity: size(|q| q.capacity, DEFAULT_QUEUE_CAPACITY),
            max_bytes: size(|q| q.max_bytes, DEFAULT_QUEUE_MAX_BYTES),
            when_full: n.and_then(|q| q.when_full).or(d.and_then(|q| q.when_full)),
            block_timeout: Duration::from_millis(
                n.and_then(|q| q.block_timeout_ms)
                    .or(d.and_then(|q| q.block_timeout_ms))
                    .unwrap_or(DEFAULT_BLOCK_TIMEOUT_MS),
            ),
            max_evictions: n
                .and_then(|q| q.max_evictions)
                .or(d.and_then(|q| q.max_evictions))
                .map(to_usize),
            spill_enabled: spill_field(n, d, |s| s.enabled),
            durable: n.and_then(|q| q.durable).or(d.and_then(|q| q.durable)),
            stores: n.map(|q| q.store_picks()).unwrap_or_default(),
            spill: SpillSpec {
                memory_max_events: spill_field(n, d, |s| s.memory_max_events)
                    .map_or(DEFAULT_SPILL_MEMORY_MAX_EVENTS, to_usize),
                memory_max_bytes: spill_field(n, d, |s| s.memory_max_bytes)
                    .map_or(DEFAULT_SPILL_MEMORY_MAX_BYTES, to_usize),
                disk_max_events: spill_field(n, d, |s| s.disk_max_events)
                    .unwrap_or(DEFAULT_SPILL_DISK_MAX_EVENTS),
                disk_max_bytes: spill_field(n, d, |s| s.disk_max_bytes)
                    .unwrap_or(DEFAULT_SPILL_DISK_MAX_BYTES),
                refill_watermark: spill_field(n, d, |s| s.refill_watermark)
                    .unwrap_or(DEFAULT_SPILL_REFILL_WATERMARK),
                write_batch: spill_field(n, d, |s| s.write_batch)
                    .map_or(DEFAULT_SPILL_WRITE_BATCH, to_usize),
                index_max_events: spill_field(n, d, |s| s.index_max_events)
                    .map_or(DEFAULT_SPILL_INDEX_MAX_EVENTS, to_usize),
            },
        }
    }
}

/// What a node of a plugin gets for each run-time setting it leaves out
/// (its `runtime` left empty), in the shape of `runtime`: the manifest's
/// `runtime_defaults`, else the built-in defaults; spilling falls back to
/// `[director] spill_default`, the core count to `[director] plugin_threads`.
/// Left out where there's no single value: `queue.when_full` (block, or drop
/// newest on a cycle), `queue.durable` (the scene's default, else off),
/// `max_restarts` (5 until a critical or just-updated node first runs,
/// otherwise no limit; -1 = try forever) and `threads` (the plugin decides).
pub(crate) fn node_defaults(
    manifest_defaults: &RuntimeConfig,
    spill_default: bool,
    plugin_threads: Option<u32>,
    queue_stores: &crate::modules::director::queue::picks::StorePicks,
    (credit_window, credit_bytes): (u32, u64),
) -> serde_json::Value {
    let none = RuntimeConfig::default();
    let queue = QueueSpec::resolve(&none, manifest_defaults);
    let delivery = DeliverySpec::resolve(&none, manifest_defaults);
    let timings = Timings::resolve(&none, manifest_defaults);
    let ms = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
    let mut queue_json = serde_json::json!({
        "capacity": queue.capacity,
        "max_bytes": queue.max_bytes,
        "block_timeout_ms": ms(queue.block_timeout),
        "spill": { "enabled": queue.spill_enabled.unwrap_or(spill_default) },
    });
    {
        use crate::modules::director::queue::picks::{StoreRole, pick};
        let none = Default::default();
        let at = |role| pick(role, &none, &none, queue_stores);
        queue_json["store"] = serde_json::json!(
            queue_stores
                .any
                .as_deref()
                .unwrap_or(flwrs_core::store::BUILT_IN)
        );
        queue_json["spill_store"] = serde_json::json!(at(StoreRole::Spill));
        queue_json["durable_store"] = serde_json::json!(at(StoreRole::Durable));
        queue_json["cool_store"] = serde_json::json!(at(StoreRole::Cool));
    }
    if let Some(when_full) = queue.when_full {
        queue_json["when_full"] = serde_json::json!(when_full);
    }
    if let Some(durable) = queue.durable {
        queue_json["durable"] = serde_json::json!(durable);
    }
    let mut out = serde_json::json!({
        "queue": queue_json,
        "delivery": {
            "max_attempts": delivery.max_attempts,
            "retry_delay_ms": ms(delivery.retry_delay),
        },
        "init_timeout_ms": ms(timings.init_timeout),
        "reconnect_timeout_ms": ms(timings.reconnect_timeout),
        "restart_delay_ms": ms(timings.restart_delay),
        "kill_grace_ms": ms(timings.kill_grace),
        "shutdown_grace_ms": ms(timings.shutdown_grace),
    });
    if let Some(requests) = manifest_defaults.requests {
        out["requests"] = serde_json::to_value(requests).unwrap_or_default();
    }
    if let Some(max) = timings.max_restarts {
        out["max_restarts"] = serde_json::json!(max);
    }
    // Producers' credit windows (the hub's unless the plugin says); a
    // consumer's byte window is the plugin's own unless it has a default.
    out["credit_window"] =
        serde_json::json!(manifest_defaults.credit_window.unwrap_or(credit_window));
    out["credit_bytes"] = serde_json::json!(manifest_defaults.credit_bytes.unwrap_or(credit_bytes));
    if let Some(bytes) = manifest_defaults.max_unacked_bytes {
        out["max_unacked_bytes"] = serde_json::json!(bytes);
    }
    out["is_critical_path"] =
        serde_json::json!(manifest_defaults.is_critical_path.unwrap_or(false));
    if let Some(threads) = manifest_defaults
        .threads
        .or(plugin_threads)
        .filter(|&n| n > 0)
    {
        out["threads"] = serde_json::json!(threads);
    }
    out
}

/// One spill setting, node first, then the manifest's defaults.
fn spill_field<T>(
    node: Option<&QueueConfig>,
    defaults: Option<&QueueConfig>,
    f: impl Fn(&SpillConfig) -> Option<T>,
) -> Option<T> {
    node.and_then(|q| q.spill.as_ref())
        .and_then(&f)
        .or_else(|| defaults.and_then(|q| q.spill.as_ref()).and_then(&f))
}

fn to_usize(v: u64) -> usize {
    usize::try_from(v).unwrap_or(usize::MAX)
}

/// Supervision timings, with every default applied.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Timings {
    pub init_timeout: Duration,
    pub reconnect_timeout: Duration,
    pub restart_delay: Duration,
    /// `None`: every relaunch waits `restart_delay`.
    pub backoff: Option<Backoff>,
    pub kill_grace: Duration,
    /// Consecutive failed launches before the node goes `Failed`.
    /// `Some(0)`: no retry. `Some(-1)`: try forever. `None`: see
    /// `first_run_max_restarts`.
    pub max_restarts: Option<i64>,
    /// The limit while the node has never reached `Running`, when
    /// `max_restarts` sets none (a critical node, or one a reload started).
    pub first_run_max_restarts: Option<u64>,
    pub shutdown_grace: Duration,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Backoff {
    pub multiplier: f64,
    pub max_delay: Duration,
    pub reset_after: Duration,
}

impl Timings {
    /// Applies the precedence node → manifest defaults → built-in.
    pub(crate) fn resolve(node: &RuntimeConfig, defaults: &RuntimeConfig) -> Self {
        let ms = |node: Option<u64>, manifest: Option<u64>, builtin: u64| {
            Duration::from_millis(node.or(manifest).unwrap_or(builtin))
        };
        let backoff = node
            .restart_backoff
            .as_ref()
            .or(defaults.restart_backoff.as_ref())
            .map(|b| Backoff {
                multiplier: b.multiplier.unwrap_or(DEFAULT_BACKOFF_MULTIPLIER),
                max_delay: Duration::from_millis(
                    b.max_delay_ms.unwrap_or(DEFAULT_BACKOFF_MAX_DELAY_MS),
                ),
                reset_after: Duration::from_millis(
                    b.reset_after_ms.unwrap_or(DEFAULT_BACKOFF_RESET_AFTER_MS),
                ),
            });
        Self {
            init_timeout: ms(
                node.init_timeout_ms,
                defaults.init_timeout_ms,
                DEFAULT_INIT_TIMEOUT_MS,
            ),
            reconnect_timeout: ms(
                node.reconnect_timeout_ms,
                defaults.reconnect_timeout_ms,
                DEFAULT_RECONNECT_TIMEOUT_MS,
            ),
            restart_delay: ms(
                node.restart_delay_ms,
                defaults.restart_delay_ms,
                DEFAULT_RESTART_DELAY_MS,
            ),
            backoff,
            kill_grace: ms(
                node.kill_grace_ms,
                defaults.kill_grace_ms,
                DEFAULT_KILL_GRACE_MS,
            ),
            max_restarts: node.max_restarts.or(defaults.max_restarts),
            first_run_max_restarts: None,
            shutdown_grace: ms(
                node.shutdown_grace_ms,
                defaults.shutdown_grace_ms,
                DEFAULT_SHUTDOWN_GRACE_MS,
            ),
        }
    }
}

/// Where a local plugin should connect: the hub's address, with an
/// unspecified IP (`0.0.0.0` / `::`) replaced by loopback.
pub(crate) fn local_hub_addr(hub: SocketAddr) -> SocketAddr {
    let ip = match hub.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    SocketAddr::new(ip, hub.port())
}

/// The `--log-level` for plugins: the server's own level.
pub(crate) fn server_log_level() -> String {
    match log::max_level().to_level() {
        Some(level) => level.as_str().to_ascii_lowercase(),
        None => "error".into(),
    }
}

/// What resolving a node needs from the server and its scene.
pub(crate) struct Surroundings<'a> {
    /// The hub's plain listener (local plugins connect to it).
    pub hub_addr: SocketAddr,
    /// The hub has a TLS listener.
    pub tls_available: bool,
    pub log_level: &'a str,
    pub scene_defaults: &'a SceneDefaults,
    /// `[director] nodes_dir`: where local nodes' folders go.
    pub nodes_dir: &'a Path,
    /// `[director] files_dir`: uploaded files.
    pub files_dir: &'a Path,
    /// The files uploaded to this node.
    pub uploads: &'a [NodeUpload],
    /// `[director] plugin_threads`: cores for plugins whose nodes don't say.
    pub plugin_threads: Option<u32>,
    /// This node's share of its `resources` group's core budget.
    pub group_threads: Option<u32>,
}

impl NodeSpec {
    /// Resolves a node (its parsed `config`) running `plugin`. Validation is
    /// repeated here: the supervisor doesn't trust that the database is valid.
    pub(crate) fn resolve(
        scene_id: &str,
        node_id: &str,
        config: &NodeConfig,
        plugin: &Plugin,
        at: &Surroundings,
    ) -> Result<Self, Vec<String>> {
        let Surroundings {
            hub_addr,
            tls_available,
            log_level,
            scene_defaults,
            nodes_dir,
            files_dir,
            uploads,
            plugin_threads,
            group_threads,
        } = *at;
        let mut errors = vec![];
        let manifest = plugin
            .parsed_manifest()
            .ok_or_else(|| vec![format!("plugin [{}] has an invalid manifest", plugin.id)])?;
        let defaults = runtime_defaults(&manifest).unwrap_or_else(|e| {
            errors.push(format!("manifest runtime_defaults: {e}"));
            RuntimeConfig::default()
        });
        errors.extend(config.runtime.validate("config.runtime"));

        let rules = NodeRules::of(plugin).map_err(|e| vec![e])?;
        // The plugin's, or the node's own (from its launch_args).
        let mut schema = |side: Side| {
            rules
                .node_schema(side, &config.launch_args)
                .map_err(|e| errors.push(format!("config.{e}")))
                .ok()
                .flatten()
        };
        let in_schema = schema(Side::In);
        let out_schema = schema(Side::Out);

        let builtin = crate::modules::builtin::is_builtin(&plugin.id);
        if builtin && config.launch == LaunchMode::Remote {
            errors.push(format!(
                "config.launch: {} is built into the server; its nodes can't be remote",
                plugin.id
            ));
        }
        let launch = match config.launch {
            _ if builtin => Launch::Builtin,
            LaunchMode::Remote => {
                if let Some(unsupported) = config.unsupported() {
                    errors.push(unsupported);
                }
                match config.effective_auth(scene_defaults, tls_available) {
                    EffectiveAuth::Token { require_tls } => match &config.token {
                        Some(token) if !token.is_empty() => Launch::Remote {
                            auth: NodeAuth::Token {
                                token: token.clone(),
                                require_tls,
                            },
                        },
                        _ => {
                            errors.push(
                                "config.token is required for remote nodes with token auth".into(),
                            );
                            Launch::Remote {
                                auth: NodeAuth::local(String::new()),
                            }
                        }
                    },
                    EffectiveAuth::Mtls { pin } => {
                        if !tls_available {
                            errors
                                .push("auth mtls needs the hub's TLS listener ([hub.tls])".into());
                        }
                        Launch::Remote {
                            auth: NodeAuth::Mtls { pin },
                        }
                    }
                }
            }
            LaunchMode::Local => {
                let dir = workdir::node_dir(nodes_dir, scene_id, node_id);
                let plan = rules
                    .spec
                    .plan(&config.launch_args, &dir.join(CONFIG_DIR))
                    .unwrap_or_else(|e| {
                        errors.extend(e.into_iter().map(|e| format!("config.{e}")));
                        Default::default()
                    });
                // The uploads its launch args name, from the store.
                let mut linked = vec![];
                for file in &plan.files {
                    let ConfigContent::Upload(name) = &file.content else {
                        continue;
                    };
                    match uploads.iter().find(|u| u.name == *name) {
                        Some(upload) => {
                            let stored = files_dir.join(upload.stored_name());
                            let stored = std::path::absolute(&stored).unwrap_or(stored);
                            linked.push((name.clone(), stored));
                        }
                        None => errors.push(format!(
                            "config.launch_args: the node has no uploaded file named {name:?}"
                        )),
                    }
                }
                let install_dir = plugin.dir();
                let install_dir = std::path::absolute(&install_dir).unwrap_or(install_dir);
                let fit = match crate::modules::capabilities::fit(&manifest) {
                    Ok(fit) => fit,
                    Err(no) => {
                        errors.push(format!("this server can't run the plugin: {no}"));
                        flwrs_plugin::package::Fit::Anywhere
                    }
                };
                Launch::Local(Box::new(LocalLaunch {
                    program: install_dir.join(manifest.executable_path(&fit)),
                    workdir: Workdir {
                        dir,
                        install_dir,
                        files: plan.files,
                        uploads: linked,
                    },
                    hub_addr: local_hub_addr(hub_addr),
                    log_level: log_level.to_string(),
                    threads: threads_delivery(
                        &manifest,
                        config
                            .runtime
                            .threads
                            .or(group_threads)
                            .or(defaults.threads)
                            .or(plugin_threads),
                    ),
                    args: plan.argv,
                    env: plan.env,
                }))
            }
        };
        if !errors.is_empty() {
            return Err(errors);
        }

        let max_event_bytes = config
            .runtime
            .queue
            .as_ref()
            .and_then(|q| q.max_event_bytes)
            .or(defaults.queue.as_ref().and_then(|q| q.max_event_bytes))
            .map(|n| usize::try_from(n).unwrap_or(usize::MAX));
        Ok(Self {
            scene_id: scene_id.to_string(),
            node_id: node_id.to_string(),
            instance_id: config.instance_id(node_id).to_string(),
            plugin_id: plugin.id.clone(),
            plugin_type: manifest.plugin_type,
            plugin_version: plugin.version.clone(),
            in_schema,
            out_schema,
            timings: Timings::resolve(&config.runtime, &defaults),
            critical: config
                .runtime
                .is_critical_path
                .or(defaults.is_critical_path)
                .unwrap_or(false),
            queue: QueueSpec::resolve(&config.runtime, &defaults),
            delivery: DeliverySpec::resolve(&config.runtime, &defaults),
            launch,
            max_event_bytes,
            flow: crate::modules::hub::Flow {
                credit_window: config.runtime.credit_window.or(defaults.credit_window),
                credit_bytes: config.runtime.credit_bytes.or(defaults.credit_bytes),
                max_unacked_bytes: config
                    .runtime
                    .max_unacked_bytes
                    .or(defaults.max_unacked_bytes),
            },
            state: manifest
                .state
                .as_ref()
                .and_then(|s| s.kind_for(&config.launch_args)),
            slots: None,
            tracer: None,
            filter_key: Default::default(),
            replicated: false,
            needs_slots: false,
            blob_fallback: scene_defaults
                .blob_fallback
                .unwrap_or_else(|| crate::modules::blobs::get().is_some_and(|b| b.fallback())),
        })
    }

    /// What the hub should accept for this node, with `token`.
    pub(crate) fn expected(&self, auth: NodeAuth) -> ExpectedNode {
        ExpectedNode {
            scene_id: self.scene_id.clone(),
            node_id: self.node_id.clone(),
            instance_id: self.instance_id.clone(),
            plugin_id: self.plugin_id.clone(),
            plugin_type: self.plugin_type,
            plugin_version: self.plugin_version.clone(),
            in_schema: self.in_schema.clone(),
            out_schema: self.out_schema.clone(),
            auth,
            max_event_bytes: self.max_event_bytes,
            flow: self.flow,
            scope: self.scope(),
            state: (self.state == Some(flwrs_plugin::package::StateKind::Server))
                .then(|| {
                    crate::modules::plugin_state::NodeState::of(
                        &self.plugin_id,
                        &self.scene_id,
                        &self.node_id,
                    )
                })
                .flatten()
                .map(Arc::new),
            slots: self.slots.clone(),
            tracer: self.tracer.clone(),
            filter_key: self.filter_key.clone(),
            replicated: self.replicated,
            needs_slots: self.needs_slots,
            blob_fallback: self.blob_fallback,
            local: matches!(self.launch, Launch::Local(_)),
        }
    }

    /// Where the node runs, for what it reserves: a local node's folder, or
    /// elsewhere (remote; built-in nodes reserve nothing).
    pub(crate) fn scope(&self) -> crate::modules::reservations::Scope {
        match &self.launch {
            Launch::Local(local) => crate::modules::reservations::Scope::Local {
                node_dir: local.workdir.dir.clone(),
            },
            Launch::Remote { .. } | Launch::Builtin => crate::modules::reservations::Scope::Remote,
        }
    }

    /// `[scene/node]`, for log lines.
    pub(crate) fn tag(&self) -> String {
        format!("[{}/{}]", self.scene_id, self.node_id)
    }
}

#[cfg(test)]
mod defaults_tests {
    use super::*;
    use serde_json::json;

    fn sqlite_picks() -> crate::modules::director::queue::picks::StorePicks {
        crate::modules::director::queue::picks::StorePicks {
            any: Some("sqlite".into()),
            ..Default::default()
        }
    }

    #[test]
    fn node_defaults_follow_the_manifest_then_the_builtins() {
        // Nothing from the manifest: the built-in values and the server's.
        let builtin = node_defaults(
            &RuntimeConfig::default(),
            true,
            Some(2),
            &crate::modules::director::queue::picks::StorePicks {
                any: Some("sqlite".into()),
                ..Default::default()
            },
            (64, 1 << 26),
        );
        assert_eq!(builtin["queue"]["capacity"], json!(DEFAULT_QUEUE_CAPACITY));
        assert_eq!(
            builtin["queue"]["block_timeout_ms"],
            json!(DEFAULT_BLOCK_TIMEOUT_MS)
        );
        assert_eq!(builtin["queue"]["spill"]["enabled"], json!(true));
        assert_eq!(
            builtin["delivery"]["max_attempts"],
            json!(DEFAULT_MAX_ATTEMPTS)
        );
        assert_eq!(builtin["init_timeout_ms"], json!(DEFAULT_INIT_TIMEOUT_MS));
        assert_eq!(builtin["threads"], json!(2));
        // No single value: left out.
        for absent in ["when_full", "durable"] {
            assert!(builtin["queue"].get(absent).is_none(), "{absent}");
        }
        assert!(builtin.get("max_restarts").is_none());
        assert_eq!(builtin["is_critical_path"], json!(false));
        assert_eq!(builtin["credit_window"], json!(64));
        assert_eq!(builtin["credit_bytes"], json!(1 << 26));
        assert!(builtin.get("max_unacked_bytes").is_none());

        // The manifest's runtime_defaults win.
        let manifest = RuntimeConfig::parse(&json!({
            "queue": {"capacity": 7, "when_full": "drop_oldest", "durable": true, "spill": {"enabled": false}},
            "delivery": {"retry_delay_ms": 250},
            "max_restarts": 3,
            "is_critical_path": true,
            "threads": 1,
            "credit_window": 4,
            "max_unacked_bytes": 2048
        }))
        .unwrap();
        let ours = node_defaults(&manifest, true, Some(2), &sqlite_picks(), (64, 1 << 26));
        assert_eq!(ours["queue"]["capacity"], json!(7));
        assert_eq!(ours["queue"]["when_full"], json!("drop_oldest"));
        assert_eq!(ours["queue"]["durable"], json!(true));
        assert_eq!(ours["queue"]["spill"]["enabled"], json!(false));
        assert_eq!(ours["delivery"]["retry_delay_ms"], json!(250));
        assert_eq!(ours["max_restarts"], json!(3));
        assert_eq!(ours["is_critical_path"], json!(true));
        assert_eq!(ours["threads"], json!(1));
        assert_eq!(ours["credit_window"], json!(4));
        assert_eq!(ours["credit_bytes"], json!(1 << 26));
        assert_eq!(ours["max_unacked_bytes"], json!(2048));
        // `threads: 0` and no server value: the plugin decides.
        assert!(
            node_defaults(
                &RuntimeConfig::default(),
                false,
                Some(0),
                &sqlite_picks(),
                (64, 1 << 26)
            )
            .get("threads")
            .is_none()
        );
    }
}
