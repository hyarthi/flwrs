//! One running scene: its nodes (supervised), their inbound queues, and the
//! routing between them.
//!
//! **Reload is a diff:** nodes whose plugin, type, config and
//! queue settings are unchanged keep running (process, queue and counters);
//! added nodes start, removed nodes stop, changed nodes restart. Edges,
//! mappings and the hop limit are swapped in each producer's routing table,
//! with no restart: every event is routed with one table, the old or the new.

use super::catch::Catchers;
use super::inject::{
    INJECT_CAPACITY, InjectError, InjectReport, InjectTarget, InjectWhat, Injected, RouteCounts,
    start_repeats,
};
use super::partition::{Part, Partition};
use super::queue::store::Fencing;
use super::queue::{
    Budget, DropReason, DurableSettings, NodeQueue, Pushed, QueueId, QueueKind, QueueSettings,
    QueueStats, QueueStores, Queued, SpillSettings, SpillShared, Stored,
};
use super::tunnel::{
    LogPublisher, LogRelay, Pause, Publisher, Relay, Relayed, TunnelNode, TunnelPlan, TunnelReport,
    Tunnels, log_publish, log_relay, publish, relay,
};
use crate::modules::catch::{Failure, Kind as FailureKind};
use crate::modules::hub::slots::SceneSlots;
use crate::modules::hub::wire::{DataEvent, Negotiated};
use crate::modules::hub::{Hub, HubError, LinkReport, LinkSender, Routed};
use crate::modules::inject::{Make, Preset};
use crate::modules::mapping::{self, Mapping, MappingSpec, Schemas};
use crate::modules::node_config::NodeConfig;
use crate::modules::node_config::WhenFull;
use crate::modules::plugin::manifest::PluginType;
use crate::modules::plugin::node_rules::NodeRules;
use crate::modules::rate_limit::RateLimit;
use crate::modules::reservations::{self, Declared, NodeDeclared, NodeReservations, Reservations};
use crate::modules::scene::graph::nodes_in_cycles;
use crate::modules::scene::groups::{Member, Split};
use crate::modules::scene::service::{Edge, SceneSnapshot};
use crate::modules::supervisor::{
    DeliverySpec, Launch, NodeHandle, NodeOutput, NodeSpec, NodeState, NodeStatus, Output,
    Surroundings, supervise, workdir,
};
use crate::modules::telemetry::traces::{self, Attr, NodeTracer, SpanKind};
use flwrs_core::store::StoreError;
use flwrs_plugin::package::configure::ReleasingNode;
use flwrs_plugin::schema::payload::PluginPayload;
use flwrs_plugin::schema::protocol::EventMetadata;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::{CancellationToken, DropGuard};
use ulid::Ulid;
use utoipa::ToSchema;

/// Events from one node's plugin waiting to be routed. When full, the
/// node's supervisor stops reading from the hub: backpressure.
const OUTPUT_CAPACITY: usize = 64;
const DROP_LOG_INTERVAL: Duration = Duration::from_secs(10);
/// How long a stopped node's router may take to pass on its last events.
const ROUTER_DRAIN: Duration = Duration::from_secs(1);

/// What the director needs from its surroundings to run scenes.
#[derive(Clone)]
pub(crate) struct Context {
    pub hub: Hub,
    pub budget: Budget,
    /// Spool directory and hub-wide limits for spill-to-disk queues.
    pub spill: SpillShared,
    pub max_hops: u32,
    pub log_level: String,
    /// `[director] nodes_dir`: local nodes' folders.
    pub nodes_dir: PathBuf,
    /// `[director] files_dir`: files uploaded to nodes.
    pub files_dir: PathBuf,
    /// `[director] plugin_threads`.
    pub plugin_threads: Option<u32>,
    /// `[director] preflight_retry`.
    pub preflight_retry: crate::modules::node_config::PreflightRetryConfig,
    /// The running tunnel sources' subscriptions, server-wide.
    pub tunnels: Tunnels,
    /// The stores tunnel logs are kept in.
    pub tunnel_logs: super::tunnel_log::TunnelLogs,
}

/// A node's run-time report, for status.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub(crate) struct NodeReport {
    pub node_id: String,
    /// The plugin the node runs, and its version.
    pub plugin_id: String,
    pub plugin_version: String,
    pub status: NodeStatus,
    /// The headline numbers; details are in `queue` and the fields below.
    pub counters: NodeCounters,
    /// Inbound queue (sinks and transforms).
    pub queue: Option<QueueStats>,
    /// Events from this node dropped for exceeding the hop limit.
    pub dropped_hops: u64,
    /// Events from this node that an out-edge's mapping couldn't map (they
    /// weren't sent along that edge).
    pub mapping_errors: u64,
    /// The plugin's link: heartbeat round trips and how its connections went.
    pub link: LinkReport,
    /// A tunnel node's broadcast id and counters.
    pub tunnel: Option<TunnelReport>,
    /// The node's event log, while its plugin is connected with one.
    pub event_log: Option<crate::modules::hub::event_log::EventLogInfo>,
    /// What the node holds: from its settings, and asked for while running.
    pub reservations: NodeReservations,
    /// A local node's plugin process tree: CPU and memory, as last sampled.
    pub usage: Option<crate::modules::process_usage::ProcessUsage>,
    /// A cool scene's remote node with replicas on other instances too.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replicated: bool,
    /// A cool scene's node, in cluster mode: each instance's replica (the
    /// node's `status` is the first running one's, its `counters` all of
    /// theirs added up).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replicas: Vec<ReplicaReport>,
    /// A cool scene's node in a cluster: the replicas placed for it (what
    /// autoscaling chose; more than run while it scales up).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replicas_wanted: Option<u32>,
}

/// One replica of a cool scene's node, as its instance reports it.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub(crate) struct ReplicaReport {
    pub instance_id: String,
    pub status: NodeStatus,
    pub counters: NodeCounters,
}

/// The inbound queue a node gets, as the director sets it up: durable if
/// the node (else the scene) says so, else spilling if the node (else
/// `[director] spill_default`) says so, else memory; full = the node's
/// policy, else `block` (`drop_newest` on a cycle, where blocking could
/// deadlock). Also what the scene view shows for a stopped scene.
pub(crate) fn effective_queue(
    spec: &crate::modules::supervisor::QueueSpec,
    scene_durable: Option<bool>,
    spill_default: bool,
    on_cycle: bool,
) -> (QueueKind, WhenFull) {
    let durable = spec.durable.or(scene_durable).unwrap_or(false);
    let spill = spec.spill_enabled.unwrap_or(spill_default);
    let kind = match (durable, spill) {
        (true, _) => QueueKind::Durable,
        (false, true) => QueueKind::Spill,
        (false, false) => QueueKind::Memory,
    };
    let default_policy = if on_cycle {
        WhenFull::DropNewest
    } else {
        WhenFull::Block
    };
    (kind, spec.when_full.unwrap_or(default_policy))
}

/// The store a node's queue of `kind` keeps its events in (`None` for a
/// memory queue): the setting for its kind at the node, the scene, the
/// server, else the umbrella `queue_store` there (`queue::picks`).
pub(crate) fn effective_store(
    kind: QueueKind,
    spec: &crate::modules::supervisor::QueueSpec,
    scene: &crate::modules::node_config::SceneDefaults,
    stores: &super::queue::QueueStores,
) -> Option<String> {
    let role = super::queue::picks::StoreRole::of(kind)?;
    Some(stores.pick(role, &spec.stores, &scene.store_picks()))
}

/// The store keeping a node's seen idempotency keys (`runtime.dedup.store`):
/// its queue's, or for a memory queue and one on a message broker the store
/// its spill queue would use.
pub(crate) fn dedup_store(
    queue_store: Option<&str>,
    spec: &crate::modules::supervisor::QueueSpec,
    scene: &crate::modules::node_config::SceneDefaults,
    stores: &super::queue::QueueStores,
) -> Result<Arc<dyn super::queue::QueueBackend>, String> {
    if let Some(Ok(store)) = queue_store.map(|name| stores.get(name))
        && store.dedup().is_some()
    {
        return Ok(store);
    }
    let name = stores.pick(
        super::queue::picks::StoreRole::Spill,
        &spec.stores,
        &scene.store_picks(),
    );
    let store = stores.get(&name).map_err(|e| e.to_string())?;
    if store.dedup().is_none() {
        return Err(format!(
            "store \"{name}\" can't keep a node's idempotency keys (runtime.dedup.store): they \
             need a database or file store (runtime.queue.spill_store, the scene's \
             defaults.spill_queue_store or [director] spill_queue_store)"
        ));
    }
    Ok(store)
}

/// Per-node totals since the scene started.
#[derive(Debug, Clone, Default, PartialEq, Serialize, ToSchema)]
pub(crate) struct NodeCounters {
    /// Events the node's plugin produced (sources and transforms).
    pub emitted: u64,
    /// Events handed to the node's plugin (sinks and transforms).
    pub received: u64,
    /// Bytes of the events it produced (encoded `Event` bodies, as sent).
    #[serde(default)]
    pub emitted_bytes: u64,
    /// Bytes of the events handed to it.
    #[serde(default)]
    pub received_bytes: u64,
    /// Events for this node that were dropped: queue full, block timeout,
    /// budget, too large, evicted, disk errors, dead-lettered (out of
    /// delivery attempts); plus this node's events dropped for the hop limit.
    pub dropped: u64,
    /// This node's events that an out-edge's mapping couldn't map.
    pub mapping_errors: u64,
    /// Relaunches of the plugin (local nodes).
    pub restarts: u64,
    /// Events injected as this node's (not counted in `emitted`).
    pub injected: u64,
    /// Events for this node that weren't queued: their idempotency key was
    /// seen before (not counted in `dropped`).
    #[serde(default)]
    pub deduplicated: u64,
}

/// Restarts of a critical node or one a reload started, while it has never
/// run and its settings give no `max_restarts`: a node that can't start ends
/// in `Failed` instead of relaunching forever (`max_restarts: -1` asks for that).
const FIRST_RUN_MAX_RESTARTS: u64 = 5;

/// A node's config as far as a reload cares: whether it's critical is read
/// by the director alone, whether a lossy move is allowed by the assigner, groups only matter through the threads they
/// give the node (`NodeKey::threads`), and inject presets are the director's
/// (a kept node takes the new ones), and a cool node's replica count is the
/// assigner's, so changing them doesn't restart the plugin. Its flow limits are the hub's: a kept node's plugin reconnects
/// with the new ones.
fn restart_config(config: &NodeConfig) -> NodeConfig {
    let mut config = config.clone();
    config.runtime.credit_window = None;
    config.runtime.credit_bytes = None;
    config.runtime.max_unacked_bytes = None;
    config.runtime.is_critical_path = None;
    config.runtime.allow_lossy_moves = None;
    config.runtime.threads = None;
    // A kept queue takes the new dedup.
    config.runtime.dedup = None;
    config.groups = vec![];
    config.inject = vec![];
    config.partition = None;
    config.replicas = None;
    config
}

/// What a node needs to keep running across a reload. If any of it
/// changes, the node restarts.
#[derive(Debug, Clone, PartialEq)]
struct NodeKey {
    plugin_id: String,
    plugin_version: String,
    /// A re-uploaded package counts as a change even with the same version.
    /// (Where it's installed isn't part of the key: a target merge into a
    /// shared package makes a new entry of the same archive, which a
    /// running node needn't restart for.)
    archive_sha256: String,
    node_type: String,
    config: NodeConfig,
    /// The core count as the plugin is given it, wherever it comes from.
    threads: Option<crate::modules::supervisor::ThreadsDelivery>,
    /// The queue policy in effect: its default depends on whether the node
    /// is on a cycle, which edge changes can alter.
    when_full: Option<WhenFull>,
    /// Memory, spill or durable (the scene's default can change it).
    kind: Option<QueueKind>,
    /// The store a spill or durable queue keeps its events in.
    store: Option<String>,
    /// The node's uploaded files (name, content hash): a new one means new
    /// files in its `config/`.
    uploads: Vec<(String, String)>,
    /// It runs on several instances at once: its plugin is told
    /// ([`SPREAD_ENV`]), a remote one's hub expects it so.
    spread: bool,
    /// A cool scene's node that runs alone: the epoch of the lease it runs under
    /// (another epoch is another run of it: what it writes is fenced by it).
    lease: Option<i64>,
    /// A tunnel sink on several hosts: the layout its slots come from.
    layout: Option<crate::modules::slots::Layout>,
}

/// A node of a checked graph.
#[derive(Clone)]
struct PlannedNode {
    spec: NodeSpec,
    key: NodeKey,
    /// Inbound queue (sinks and transforms).
    queue: Option<QueueSettings>,
    kind: QueueKind,
    /// Spill and durable queues: the store they keep events in.
    store: Option<String>,
    /// A cool scene's push tunnel sink: the store of its queues for sources
    /// on other instances (durable there, as its own queue outlives the
    /// instance too).
    outbound_store: Option<String>,
    /// The node's inject presets (not part of its key).
    inject: Vec<Preset>,
    /// A tunnel node: what it is.
    tunnel: Option<TunnelPlan>,
    /// An error catch node: its settings.
    catch: Option<crate::modules::catch::Settings>,
    /// What its settings reserve.
    declared: Vec<Declared>,
    /// A partitioned scene: the key its new traces' slots come from.
    partition_key: Arc<crate::modules::slots::KeySource>,
    /// Several hosts: only on the host of slot 0.
    one_host: bool,
    /// A cool scene's node that runs on one instance at a time, under a
    /// lease of its own ([`crate::modules::cool::runs_alone`]).
    alone: bool,
    /// Several hosts, each emitting its slots' share: the key's paths, for
    /// the plugin's slot claims (empty: it emits everything).
    filter_key: crate::modules::slots::Filter,
    /// Runs on several hosts at once here (the plugin is told: `SPREAD_ENV`).
    spread: bool,
    /// A cool scene's node with a shared queue: how its replicas share it.
    delivery: Option<crate::modules::cool::Delivery>,
    /// A keyed node's own key (`config.delivery`), read by its producers.
    delivery_key: Option<Arc<crate::modules::slots::KeySource>>,
    /// The node's name (its plugin's id without one), for its spans.
    name: String,
    /// Events whose key was seen aren't queued.
    dedup: Option<super::queue::dedup::DedupSettings>,
}

/// A scene's graph, checked and ready to run.
struct Plan {
    /// Every node of the scene, those not run here too.
    all: HashSet<String>,
    nodes: Vec<PlannedNode>,
    edges: Vec<Edge>,
    /// Compiled once per load, never per event. Edges without one pass
    /// events through.
    mappings: HashMap<String, Arc<dyn Mapping>>,
    max_hops: u32,
    /// The share of traces starting here that's recorded.
    trace_rate: f64,
    /// Each catch node's watched nodes (`None`: every node).
    catch_watched: HashMap<String, Option<HashSet<String>>>,
    /// A partitioned scene's slots and hosts.
    layout: Option<crate::modules::slots::Layout>,
    /// A cool scene in a cluster: its nodes' queues are shared by their
    /// replicas, wherever they run.
    cool: bool,
    /// A cool scene's nodes with no replica here that its nodes here send
    /// to: only their shared queues are used (written to).
    elsewhere: Vec<PlannedNode>,
}

impl Plan {
    /// Checks the graph (the director doesn't trust that the DB is valid).
    /// Returns every problem.
    fn new(snapshot: &SceneSnapshot, ctx: &Context) -> Result<Self, Vec<String>> {
        let scene_id = &snapshot.scene.id;
        let mut errors = vec![];

        // --- groups ---
        let members: Vec<Member> = snapshot
            .nodes
            .iter()
            .map(|n| Member::of(n, snapshot.plugins.get(&n.plugin_id)))
            .collect();
        let split = Split::of(&snapshot.scene.groups, &members);
        errors.extend(split.problems());

        // --- nodes ---
        let mut specs: Vec<NodeSpec> = vec![];
        let mut declared: HashMap<String, Vec<Declared>> = HashMap::new();
        for node in &snapshot.nodes {
            let Some(plugin) = snapshot.plugins.get(&node.plugin_id) else {
                errors.push(format!(
                    "node {}: plugin {} isn't registered",
                    node.id, node.plugin_id
                ));
                continue;
            };
            let at = Surroundings {
                hub_addr: ctx.hub.local_addr(),
                tls_available: ctx.hub.tls_addr().is_some(),
                log_level: &ctx.log_level,
                scene_defaults: &snapshot.scene.defaults,
                nodes_dir: &ctx.nodes_dir,
                files_dir: &ctx.files_dir,
                uploads: &node.uploads,
                plugin_threads: ctx.plugin_threads,
                group_threads: split.shares.get(&node.id).map(|s| s.0),
            };
            match NodeSpec::resolve(scene_id, &node.id, &node.config, plugin, &at) {
                Ok(spec) if spec.plugin_type.as_str() != node.node_type => errors.push(format!(
                    "node {}: type {} doesn't match plugin {} ({})",
                    node.id,
                    node.node_type,
                    plugin.id,
                    spec.plugin_type.as_str()
                )),
                Ok(spec) => {
                    // What its settings reserve, resolved where it runs.
                    if let Ok(rules) = NodeRules::of(plugin) {
                        let (found, problems) = reservations::declared(
                            &rules.spec,
                            &node.config.launch_args,
                            &spec.scope(),
                        );
                        errors.extend(
                            problems
                                .into_iter()
                                .map(|p| format!("node {}: {p}", node.id)),
                        );
                        declared.insert(node.id.clone(), found);
                    }
                    specs.push(spec)
                }
                Err(problems) => errors.extend(
                    problems
                        .into_iter()
                        .map(|p| format!("node {}: {p}", node.id)),
                ),
            }
        }
        let types: HashMap<&str, PluginType> = specs
            .iter()
            .map(|s| (s.node_id.as_str(), s.plugin_type))
            .collect();

        // --- edges ---
        let mut mappings: HashMap<String, Arc<dyn Mapping>> = HashMap::new();
        for edge in &snapshot.edges {
            let (from, to) = (
                types.get(edge.source_node_id.as_str()),
                types.get(edge.target_node_id.as_str()),
            );
            if from == Some(&PluginType::Sink) {
                errors.push(format!("edge {}: a sink can't send events", edge.id));
            }
            if to == Some(&PluginType::Source) {
                errors.push(format!("edge {}: a source can't receive events", edge.id));
            }
            if let Some(json) = &edge.mapping {
                let schemas = |id: &str, out: bool| {
                    specs.iter().find(|s| s.node_id == id).and_then(|s| {
                        if out {
                            s.out_schema.as_ref()
                        } else {
                            s.in_schema.as_ref()
                        }
                    })
                };
                let compiled = MappingSpec::parse(json).and_then(|spec| {
                    let spec = spec.ok_or_else(Vec::new)?;
                    mapping::compile(
                        &spec,
                        Schemas {
                            source: schemas(&edge.source_node_id, true),
                            target: schemas(&edge.target_node_id, false),
                        },
                    )
                });
                match compiled {
                    Ok(compiled) => {
                        mappings.insert(edge.id.clone(), compiled);
                    }
                    Err(problems) if problems.is_empty() => {} // null: pass-through
                    Err(problems) => errors.extend(
                        problems
                            .into_iter()
                            .map(|p| format!("edge {}: {p}", edge.id)),
                    ),
                }
            }
            if !mappings.contains_key(&edge.id) {
                // Unmapped: references the target doesn't declare converted.
                let schema = |id: &str, out: bool| {
                    specs.iter().find(|s| s.node_id == id).and_then(|s| {
                        if out {
                            s.out_schema.as_ref()
                        } else {
                            s.in_schema.as_ref()
                        }
                    })
                };
                if let Some(pass) = mapping::blob_pass(Schemas {
                    source: schema(&edge.source_node_id, true),
                    target: schema(&edge.target_node_id, false),
                }) {
                    mappings.insert(edge.id.clone(), pass);
                }
            }
        }
        let node_ids: Vec<&str> = snapshot.nodes.iter().map(|n| n.id.as_str()).collect();
        let pairs: Vec<(&str, &str)> = snapshot
            .edges
            .iter()
            .map(|e| (e.source_node_id.as_str(), e.target_node_id.as_str()))
            .collect();
        let cyclic = nodes_in_cycles(&node_ids, &pairs);
        // Cool in a cluster; a single server runs a cool scene as a hot one.
        let cool = snapshot.scene.defaults.is_cool()
            && crate::modules::cluster::replicas_watch().is_some();
        for spec in &specs {
            if cyclic.contains(spec.node_id.as_str())
                && spec.queue.when_full == Some(WhenFull::Block)
            {
                errors.push(format!(
                    "node {}: queue.when_full \"block\" isn't allowed on a cycle (it could deadlock)",
                    spec.node_id
                ));
            }
        }
        if !errors.is_empty() {
            return Err(errors);
        }

        let mut no_dedup_store: Vec<String> = vec![];
        // Other instances may push for its nodes too.
        let spread_scene = crate::modules::cluster::enabled()
            && crate::modules::slots::Layout::of(snapshot.scene.defaults.partitioning.as_ref())
                .max_hosts
                > 1;
        let nodes = specs
            .into_iter()
            .map(|mut spec| {
                let node = snapshot
                    .nodes
                    .iter()
                    .find(|n| n.id == spec.node_id)
                    .expect("specs come from nodes");
                let plugin = &snapshot.plugins[&node.plugin_id];
                let tunnel = crate::modules::tunnel::is_tunnel(&plugin.id)
                    .then(|| tunnel_plan(&plugin.id, &node.config.launch_args))
                    .flatten();
                let catch = (plugin.id == crate::modules::catch::CATCH)
                    .then(|| crate::modules::catch::Settings::of(&node.config.launch_args));
                // A tunnel source's subscription queue never blocks its sink;
                // a catch node's never blocks the nodes it watches.
                // A log source reads its log: no queue of its own.
                let subscription =
                    tunnel.as_ref().is_some_and(|t| !t.sink && t.log.is_none()) || catch.is_some();
                let (kind, when_full) = effective_queue(
                    &spec.queue,
                    snapshot.scene.defaults.durable,
                    ctx.spill.default_enabled,
                    cyclic.contains(spec.node_id.as_str()),
                );
                // A cool scene's node: one queue its replicas share.
                let kind = if cool && spec.plugin_type != PluginType::Source && !subscription {
                    QueueKind::Shared
                } else if cool && tunnel.is_some() {
                    // A cool scene's events outlive the instances they're on.
                    QueueKind::Durable
                } else {
                    kind
                };
                let when_full = if subscription && when_full == WhenFull::Block {
                    WhenFull::DropNewest
                } else {
                    when_full
                };
                let has_queue = spec.plugin_type != PluginType::Source || subscription;
                let store = if has_queue {
                    effective_store(
                        kind,
                        &spec.queue,
                        &snapshot.scene.defaults,
                        &ctx.spill.stores,
                    )
                } else {
                    None
                };
                let queue = has_queue.then_some(QueueSettings {
                    capacity: spec.queue.capacity,
                    max_bytes: spec.queue.max_bytes,
                    when_full,
                    block_timeout: spec.queue.block_timeout,
                    max_evictions: spec.queue.max_evictions,
                    blob_over: (spec.blob_fallback && crate::modules::blobs::get().is_some()).then(
                        || {
                            let hub = crate::modules::hub::max_event_bytes().unwrap_or(usize::MAX);
                            spec.max_event_bytes.map_or(hub, |n| n.min(hub))
                        },
                    ),
                });
                let key = NodeKey {
                    plugin_id: plugin.id.clone(),
                    plugin_version: plugin.version.clone(),
                    archive_sha256: plugin.archive_sha256.clone(),
                    node_type: node.node_type.clone(),
                    config: restart_config(&node.config),
                    threads: match &spec.launch {
                        Launch::Local(local) => local.threads.clone(),
                        Launch::Remote { .. } | Launch::Builtin => None,
                    },
                    when_full: queue.as_ref().map(|q| q.when_full),
                    kind: queue.is_some().then_some(kind),
                    store: store.clone(),
                    spread: false, // set below
                    lease: None,   // `cool_here`
                    layout: None,  // set below
                    uploads: node
                        .uploads
                        .iter()
                        .map(|u| (u.name.clone(), u.sha256.clone()))
                        .collect(),
                };
                let partition = node.config.partition.clone().unwrap_or_default();
                let run = crate::modules::slots::run_of(
                    &partition,
                    &node.node_type,
                    &plugin.id,
                    plugin.parsed_manifest().and_then(|m| m.partitioning),
                    &plugin
                        .parsed_manifest()
                        .map(|m| m.filter_keys())
                        .unwrap_or_default(),
                );
                // On other instances too: a cool scene's replicas, a
                // partitioned scene's hosts. A remote node's second plugin
                // is sent to one of those.
                let alone = cool
                    && crate::modules::cool::runs_alone(
                        &node.node_type,
                        &node.plugin_id,
                        plugin.parsed_manifest().as_ref(),
                        &node.config.launch_args,
                    );
                let spread = if alone {
                    false // one replica, under its own lease
                } else if cool {
                    crate::modules::cool::Replicas::of(
                        node.config.replicas,
                        snapshot.scene.defaults.replicas,
                    )
                    .most()
                        > 1
                } else {
                    spread_scene && !run.one_host
                };
                spec.replicated = spread && matches!(spec.launch, Launch::Remote { .. });
                let key = NodeKey {
                    spread: spread && !matches!(spec.launch, Launch::Builtin),
                    layout: (spread && tunnel.as_ref().is_some_and(|t| t.sink)).then(|| {
                        crate::modules::slots::Layout::of(
                            snapshot.scene.defaults.partitioning.as_ref(),
                        )
                    }),
                    ..key
                };
                let delivery = (kind == QueueKind::Shared)
                    .then(|| node.config.delivery.clone().unwrap_or_default());
                // A tunnel sink's one replica reads its queue under its lease.
                let delivery = match &tunnel {
                    Some(_) => delivery.map(|_| crate::modules::cool::Delivery::single()),
                    None => delivery,
                };
                let outbound_store = (cool && tunnel.as_ref().is_some_and(|t| t.sink))
                    .then(|| {
                        effective_store(
                            QueueKind::Durable,
                            &spec.queue,
                            &snapshot.scene.defaults,
                            &ctx.spill.stores,
                        )
                    })
                    .flatten();
                let delivery_key = match &delivery {
                    Some(crate::modules::cool::Delivery::Keyed(k)) => {
                        let key = k.as_partition().key_source();
                        (!matches!(key, crate::modules::slots::KeySource::None))
                            .then(|| Arc::new(key))
                    }
                    _ => None,
                };
                let dedup = node.config.runtime.dedup.as_ref().filter(|_| has_queue);
                let dedup = dedup.map(|config| super::queue::dedup::DedupSettings {
                    config: config.clone(),
                    key: Arc::new(config.as_partition().key_source()),
                    window: config.window(),
                    max_keys: config.max_keys(),
                    store: config
                        .store
                        .then(|| {
                            dedup_store(
                                store.as_deref(),
                                &spec.queue,
                                &snapshot.scene.defaults,
                                &ctx.spill.stores,
                            )
                        })
                        .and_then(|store| {
                            store
                                .map_err(|e| {
                                    no_dedup_store.push(format!("node {}: {e}", spec.node_id))
                                })
                                .ok()
                        }),
                    scene: spec.scene_id.clone(),
                    node: spec.node_id.clone(),
                    shared: kind == QueueKind::Shared || spread_scene,
                });
                PlannedNode {
                    dedup,
                    delivery,
                    delivery_key,
                    outbound_store,
                    partition_key: Arc::new(partition.key_source()),
                    one_host: run.one_host,
                    alone,
                    filter_key: if run.filter {
                        partition.filter()
                    } else {
                        Default::default()
                    },
                    spread,
                    declared: declared.remove(&spec.node_id).unwrap_or_default(),
                    spec,
                    key,
                    queue,
                    kind,
                    store,
                    inject: node.config.inject.clone(),
                    tunnel,
                    catch,
                    name: node
                        .name
                        .clone()
                        .filter(|n| !n.is_empty())
                        .unwrap_or_else(|| node.plugin_id.clone()),
                }
            })
            .collect::<Vec<_>>();
        if !no_dedup_store.is_empty() {
            return Err(no_dedup_store);
        }
        // A queue's store must exist here (an imported scene may name one
        // this server doesn't have).
        let unknown: Vec<String> = nodes
            .iter()
            .flat_map(|n| {
                let stores = n.store.iter().chain(&n.outbound_store);
                stores.map(move |store| (n, store.as_str()))
            })
            .filter_map(|(n, store)| {
                ctx.spill
                    .stores
                    .get(store)
                    .err()
                    .map(|e| format!("node {}: queue store: {e}", n.spec.node_id))
            })
            .collect();
        if !unknown.is_empty() {
            return Err(unknown);
        }
        // Whom each catch node watches: the nodes it names, and its groups'
        // members (re-read on every load, so it follows group changes).
        let catch_watched = nodes
            .iter()
            .filter_map(|n| {
                let settings = n.catch.as_ref()?;
                let watched =
                    (!settings.nodes.is_empty() || !settings.groups.is_empty()).then(|| {
                        snapshot
                            .nodes
                            .iter()
                            .filter(|m| {
                                settings.nodes.contains(&m.id)
                                    || m.config.groups.iter().any(|g| settings.groups.contains(g))
                            })
                            .map(|m| m.id.clone())
                            .collect::<HashSet<String>>()
                    });
                Some((n.spec.node_id.clone(), watched))
            })
            .collect();
        Ok(Self {
            all: snapshot.nodes.iter().map(|n| n.id.clone()).collect(),
            nodes,
            edges: snapshot.edges.clone(),
            mappings,
            max_hops: snapshot.scene.max_hops.unwrap_or(ctx.max_hops),
            trace_rate: traces::rate_of(snapshot.scene.defaults.trace_sample_rate),
            catch_watched,
            layout: snapshot
                .scene
                .defaults
                .partitioning
                .as_ref()
                .map(|p| crate::modules::slots::Layout::of(Some(p))),
            cool,
            elsewhere: vec![],
        })
    }

    /// A cool scene in a cluster: only the nodes with a replica here run
    /// (and its error catches, which run wherever any replica does); the
    /// others that get events keep their shared queues, to be written to.
    fn cool_here(mut self, scene_id: &str) -> Self {
        if !self.cool {
            return self;
        }
        let here = crate::modules::cluster::cool_nodes_here(scene_id);
        let (keep, gone): (Vec<PlannedNode>, Vec<PlannedNode>) =
            self.nodes
                .into_iter()
                .partition(|n| match here.get(&n.spec.node_id) {
                    // (0: placed before it was one that runs alone, so without
                    // its lease yet.)
                    Some(epoch) => !n.alone || n.tunnel.is_some() || *epoch > 0,
                    None => n.catch.is_some(),
                });
        self.nodes = keep;
        for node in self.nodes.iter_mut().filter(|n| n.alone) {
            node.key.lease = here.get(&node.spec.node_id).copied();
        }
        // (A tunnel source's queue is its own, wherever it runs.)
        self.elsewhere = gone
            .into_iter()
            .filter(|n| n.queue.is_some() && n.kind == QueueKind::Shared)
            .collect();
        self
    }

    /// A scene spread over several hosts: the nodes that run only on the
    /// host of slot 0 are left out on the others.
    fn here(mut self, partition: Option<&Arc<Partition>>) -> Self {
        let spread = partition.is_some_and(|p| p.spread());
        if let Some(p) = partition.filter(|p| p.spread())
            && !p.leases(0)
        {
            self.nodes.retain(|n| !n.one_host);
        }
        for node in &mut self.nodes {
            if !spread {
                // One host reads everything: nothing to filter.
                node.filter_key = Default::default();
            }
        }
        self
    }

    /// The routing table of `node_id`: its out-edges, to the given queues.
    fn routes(
        &self,
        node_id: &str,
        queues: &HashMap<String, Arc<NodeQueue>>,
        partition: Option<&Arc<Partition>>,
    ) -> Arc<Routes> {
        let targets = self
            .edges
            .iter()
            .filter(|e| e.source_node_id == node_id)
            .filter(|e| {
                self.nodes
                    .iter()
                    .chain(&self.elsewhere)
                    .any(|n| n.spec.node_id == e.target_node_id)
            })
            .filter_map(|e| {
                let target = self
                    .nodes
                    .iter()
                    .chain(&self.elsewhere)
                    .find(|n| n.spec.node_id == e.target_node_id)?;
                Some(Target {
                    edge_id: e.id.clone(),
                    node_id: e.target_node_id.clone(),
                    queue: queues.get(&e.target_node_id)?.clone(),
                    mapping: self.mappings.get(&e.id).cloned(),
                    key: target.delivery_key.clone(),
                })
            })
            .collect();
        // A new trace gets the producer's key where something reads it: a
        // partitioned scene's slots, a cool scene's keyed nodes.
        let key = self
            .nodes
            .iter()
            .find(|n| n.spec.node_id == node_id)
            .filter(|_| partition.is_some() || self.cool)
            .map(|n| n.partition_key.clone())
            .unwrap_or_default();
        Arc::new(Routes {
            targets,
            max_hops: self.max_hops,
            trace_rate: self.trace_rate,
            key,
            partition: partition.map(|scene| RoutePartition {
                scene: scene.clone(),
            }),
        })
    }
}

struct RunningNode {
    id: String,
    plugin_id: String,
    plugin_version: String,
    plugin_type: PluginType,
    key: NodeKey,
    remote: bool,
    /// A cool scene's remote node with replicas on other instances.
    replicated: bool,
    /// The scene fails if this node does.
    critical: bool,
    /// Failed and taken out of the routing; the next reload relaunches it.
    offline: bool,
    /// A local node's folder (deleted with the node).
    node_dir: Option<PathBuf>,
    handle: NodeHandle,
    queue: Option<Arc<NodeQueue>>,
    /// The node's routing table, swapped on reload.
    routes: watch::Sender<Arc<Routes>>,
    router: JoinHandle<()>,
    deliverer: Option<DelivererHandle>,
    dropped_hops: Arc<AtomicU64>,
    mapping_errors: Arc<AtomicU64>,
    emitted: Arc<AtomicU64>,
    emitted_bytes: Arc<AtomicU64>,
    injected: Arc<AtomicU64>,
    /// Where injects as this node's go.
    inject: InjectTarget,
    /// Its inject presets as the scene has them now.
    presets: Vec<Preset>,
    /// The repeating presets' timers: they stop when this is dropped.
    repeats: Option<DropGuard>,
    /// A tunnel node's role and counters.
    tunnel: Option<TunnelNode>,
    /// A tunnel source's: pauses its subscription (`true`: a drain-move).
    pause: Option<watch::Sender<bool>>,
    tracer: Arc<NodeTracer>,
}

/// A running deliverer; stopping it puts its in-flight events back into the
/// queue (which may outlive the node, e.g. for a changed node on reload).
struct DelivererHandle {
    task: JoinHandle<()>,
    stop: CancellationToken,
}

impl DelivererHandle {
    async fn stop(self) {
        self.stop.cancel();
        let mut task = self.task;
        if tokio::time::timeout(ROUTER_DRAIN, &mut task).await.is_err() {
            task.abort();
        }
    }
}

impl RunningNode {
    /// Whether a load of `planned` leaves this node running. An offline node
    /// relaunches; so does one still trying to start whose criticality
    /// changed, since that decides its restart limit.
    fn stays_for(&self, planned: &PlannedNode) -> bool {
        self.key == planned.key
            && !self.offline
            && (self.critical == planned.spec.critical
                || self.handle.status().state == NodeState::Running)
    }

    /// Takes the scene's current presets; repeats start over.
    fn set_presets(&mut self, presets: &[Preset]) {
        if self.presets == presets {
            return;
        }
        self.repeats = None; // stops the old timers
        self.presets = presets.to_vec();
        if self.plugin_type != PluginType::Sink {
            self.repeats = start_repeats(&self.inject, &self.presets);
        }
    }

    async fn stop_deliverer(&mut self) {
        if let Some(deliverer) = self.deliverer.take() {
            deliverer.stop().await;
        }
    }
}

pub(crate) struct RunningScene {
    scene_id: String,
    /// The scene's error catch nodes, and the failures reported to them.
    catchers: Catchers,
    /// For tunnel nodes' reports.
    tunnels: Tunnels,
    /// The hop limit in effect: the scene's own, or the server default.
    max_hops: u32,
    /// The node queues' stores (each is told when the scene stops).
    stores: QueueStores,
    nodes: Vec<RunningNode>,
    /// Nodes just started, until they're watched; `true`: a reload replaced
    /// or added this local node.
    unwatched: Vec<(String, bool)>,
    /// What nodes hold, server-wide (the hub's).
    reservations: Reservations,
    /// Its local nodes' packages, kept in this instance's cache of a
    /// cluster's shared store while the scene runs.
    packages: Vec<crate::modules::shared_packages::Pin>,
    /// Its nodes' uploads, kept in this instance's cache likewise.
    uploads: Vec<crate::modules::shared_files::Pin>,
    /// The scene's own drain-move timeout (`defaults.drain_timeout`).
    drain_timeout: Option<Duration>,
    /// Ingest stopped by a drain-move: its sources' reports, as they were.
    drained_sources: Vec<NodeReport>,
    /// Cluster mode: a move away it gave up (`cluster::optional_move`'s
    /// identity): it keeps running while that's still its assignment.
    pub(crate) abandoned: Option<String>,
    /// A partitioned scene: its slots here, and forwarding to other hosts.
    partition: Option<Arc<Partition>>,
    /// The slots held here, as the hub tells its plugins (slot 0 of a scene
    /// that isn't partitioned).
    slots: SceneSlots,
    /// A cool scene: the shared queues of its nodes running elsewhere that
    /// nodes here send to (writers only).
    writers: HashMap<String, Arc<NodeQueue>>,
    /// A cool scene's keyed nodes here: the partitions each one's replica
    /// holds, followed.
    keyed: HashMap<String, Arc<super::keyed::Keyed>>,
}

/// Why a running scene didn't take a new graph.
#[derive(Debug)]
pub(crate) enum ReloadError {
    /// The graph fails its checks: it can't run at all.
    Invalid(Vec<String>),
    /// Nodes of other scenes (or other nodes) hold what it would reserve: the
    /// scene keeps its previous graph.
    Reserved(Vec<String>),
}

/// A scene that isn't partitioned holds its one slot, 0, at its lease's
/// epoch (0 off cluster mode); a partitioned one's slots are its
/// partition's to claim.
fn hold_whole(slots: &SceneSlots, scene_id: &str, partition: Option<&Arc<Partition>>) {
    if partition.is_none() {
        let epoch = crate::modules::cluster::fence(scene_id)
            .and_then(|e| u64::try_from(e).ok())
            .unwrap_or(0);
        slots.claim(1, 0, 1, epoch);
    }
}

/// One producer's out-edges and the hop limit, as one swappable table.
struct Routes {
    targets: Vec<Target>,
    max_hops: u32,
    /// The share of new traces recorded (distributed tracing).
    trace_rate: f64,
    /// The key its new traces get (`config.partition`; none: no key).
    key: Arc<crate::modules::slots::KeySource>,
    /// A partitioned scene: the slots.
    partition: Option<RoutePartition>,
}

/// A producer of a partitioned scene: its scene's slots (an event whose
/// key has none here goes to their host).
struct RoutePartition {
    scene: Arc<Partition>,
}

/// One out-edge, resolved for routing.
#[derive(Clone)]
struct Target {
    edge_id: String,
    node_id: String,
    queue: Arc<NodeQueue>,
    /// `None`: events pass through unchanged.
    mapping: Option<Arc<dyn Mapping>>,
    /// A cool scene's keyed node with a key of its own: its events' key,
    /// read from what it gets.
    key: Option<Arc<crate::modules::slots::KeySource>>,
}

/// What a reload did, for the log.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct ReloadSummary {
    pub kept: usize,
    pub restarted: usize,
    pub added: usize,
    pub removed: usize,
}

impl std::fmt::Display for ReloadSummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} nodes kept, {} restarted, {} added, {} removed",
            self.kept, self.restarted, self.added, self.removed
        )
    }
}

/// A node's own unit, as its lease and its queue are named.
fn node_unit(scene_id: &str, node_id: &str) -> String {
    format!("{scene_id}/{node_id}")
}

/// The epoch a tunnel node writes under: its own lease's in a cool scene,
/// else its scene's.
fn tunnel_fence(planned: &PlannedNode) -> Option<i64> {
    planned
        .key
        .lease
        .or_else(|| crate::modules::cluster::fence(&planned.spec.scene_id))
}

/// A new inbound queue. Each queue has its own spool file, since a
/// replaced node's old queue may still be closing. With `adopt` (a fresh
/// start), a durable queue takes over the node's existing files.
///
/// In cluster mode its writes are fenced by the scene's slots held here
/// ([`SceneSlots`]: each at its lease's epoch).
fn new_queue(
    planned: &PlannedNode,
    scene_id: &str,
    slots: &SceneSlots,
    spread: bool,
    ctx: &Context,
    adopt: bool,
) -> Option<Arc<NodeQueue>> {
    let cluster = crate::modules::cluster::enabled();
    if let Some(epoch) = planned.key.lease
        && planned.kind == QueueKind::Durable
    {
        // A cool scene's tunnel source: its queue is fenced by its own
        // lease, so it's kept under a unit of its own (a scene's fence is
        // one for all its queues), and it takes over what the source left
        // where it ran before.
        let id = QueueId {
            scene: node_unit(scene_id, &planned.spec.node_id),
            node: planned.spec.node_id.clone(),
            fence: Some(Fencing::Epoch(epoch)),
            owner: crate::modules::cluster::instance_id().map(str::to_string),
            spread: false,
        };
        let queue = new_queue_as(planned, id, ctx, true)?;
        queue.set_dedup(planned.dedup.clone());
        return Some(queue);
    }
    let id = QueueId {
        scene: scene_id.to_string(),
        node: planned.spec.node_id.clone(),
        fence: cluster.then(|| Fencing::Held(slots.clone())),
        owner: crate::modules::cluster::instance_id().map(str::to_string),
        spread,
    };
    let queue = new_queue_as(planned, id, ctx, adopt)?;
    queue.set_dedup(planned.dedup.clone());
    Some(queue)
}

/// [`new_queue`] under another id (a push sink's queue for a subscriber
/// elsewhere, cluster mode).
fn new_queue_as(
    planned: &PlannedNode,
    id: QueueId,
    ctx: &Context,
    adopt: bool,
) -> Option<Arc<NodeQueue>> {
    let settings = planned.queue.clone()?;
    // Checked by `Plan::new`.
    let store = || {
        let name = planned
            .store
            .as_deref()
            .expect("spill and durable queues name a store");
        ctx.spill.stores.get(name).expect("checked by the plan")
    };
    Some(match planned.kind {
        QueueKind::Durable => NodeQueue::new_durable(
            settings,
            ctx.budget.clone(),
            DurableSettings {
                spec: planned.spec.queue.spill.clone(),
                store: store(),
                queue: id,
                shared: ctx.spill.clone(),
                adopt,
            },
        ),
        QueueKind::Spill => NodeQueue::new(
            settings,
            ctx.budget.clone(),
            Some(SpillSettings {
                spec: planned.spec.queue.spill.clone(),
                store: store(),
                queue: id,
                shared: ctx.spill.clone(),
            }),
        ),
        QueueKind::Memory => NodeQueue::new(settings, ctx.budget.clone(), None),
        QueueKind::Shared => NodeQueue::new_shared(
            settings,
            ctx.budget.clone(),
            super::queue::PullSettings {
                store: store(),
                scene: id.scene,
                node: id.node,
                mode: match &planned.delivery {
                    Some(crate::modules::cool::Delivery::Keyed(k)) => {
                        super::queue::PullMode::Keyed {
                            partitions: k.partitions,
                        }
                    }
                    Some(crate::modules::cool::Delivery::Broadcast {}) => {
                        super::queue::PullMode::Broadcast {
                            reader: crate::modules::cluster::instance_id()
                                .unwrap_or("here")
                                .to_string(),
                        }
                    }
                    _ => super::queue::PullMode::Shared,
                },
            },
        ),
    })
}

/// The variable a local plugin finds set (to this instance's id) when its
/// node runs on several instances at once, each a share of the work (e.g. a
/// shared subscription).
pub(crate) const SPREAD_ENV: &str = "FLWRS_SPREAD";

/// Supervises a node and starts its router (and delivery, if it receives).
fn launch(
    planned: &PlannedNode,
    slots: &SceneSlots,
    queue: Option<Arc<NodeQueue>>,
    routes: Arc<Routes>,
    ctx: &Context,
    swap: bool,
    catchers: &Catchers,
) -> RunningNode {
    let mut spec = planned.spec.clone();
    spec.slots = Some(slots.clone());
    spec.filter_key = planned.filter_key.clone();
    let shares_state = planned.spread
        || planned.alone
        || matches!(
            planned.delivery,
            Some(crate::modules::cool::Delivery::Keyed(_))
        );
    spec.needs_slots = planned.filter_key != Default::default()
        || (shares_state && spec.state == Some(flwrs_plugin::package::StateKind::Server));
    if planned.spread
        && let Launch::Local(local) = &mut spec.launch
    {
        let instance = crate::modules::cluster::instance_id().unwrap_or("1");
        local
            .env
            .push((SPREAD_ENV.to_string(), instance.to_string()));
    }
    if swap || spec.critical {
        spec.timings.first_run_max_restarts = Some(FIRST_RUN_MAX_RESTARTS);
    }
    // A broadcast node's replicas each handle every event: told apart.
    let broadcast = matches!(
        planned.delivery,
        Some(crate::modules::cool::Delivery::Broadcast { .. })
    );
    let tracer = NodeTracer::new(
        &spec.scene_id,
        &spec.node_id,
        &spec.plugin_id,
        &planned.name,
        crate::modules::cluster::instance_id().filter(|_| broadcast),
    );
    tracer.set_rate(routes.trace_rate);
    spec.tracer = Some(tracer.clone());
    let spec = &spec;
    let (tx, rx) = mpsc::channel(OUTPUT_CAPACITY);
    let handle = supervise(spec.clone(), &ctx.hub, tx);
    // A tunnel sink on several hosts: their slots.
    #[cfg(feature = "cluster")]
    let sharing = routes
        .partition
        .as_ref()
        .filter(|_| planned.key.layout.is_some())
        .map(|p| p.scene.clone());
    let (routes_tx, routes_rx) = watch::channel(routes);
    let dropped_hops = Arc::new(AtomicU64::new(0));
    let mapping_errors = Arc::new(AtomicU64::new(0));
    let emitted = Arc::new(AtomicU64::new(0));
    let emitted_bytes = Arc::new(AtomicU64::new(0));
    let injected = Arc::new(AtomicU64::new(0));
    let (inject_tx, inject_rx) = mpsc::channel(INJECT_CAPACITY);
    let inject = InjectTarget {
        scene_id: spec.scene_id.clone(),
        node_id: spec.node_id.clone(),
        tag: spec.tag(),
        tx: inject_tx,
        schema: spec.out_schema.clone().map(Arc::new),
        sends: Default::default(),
    };
    let repeats = if spec.plugin_type == PluginType::Sink {
        None
    } else {
        start_repeats(&inject, &planned.inject)
    };
    let (acks_tx, acks_rx) = mpsc::unbounded_channel();
    if let Some(queue) = &queue {
        queue.trace_as(tracer.clone());
    }
    let tunnel = planned.tunnel.as_ref().map(TunnelNode::new);
    let (relay_tx, relay_rx) = mpsc::channel(1);
    let relaying = tunnel.as_ref().is_some_and(|t| !t.sink()) || planned.catch.is_some();
    if !matches!(spec.launch, Launch::Builtin) {
        watch_failures(
            handle.watch(),
            catchers.clone(),
            &spec.node_id,
            &spec.plugin_id,
        );
    }
    let router = tokio::spawn(route(Router {
        tag: spec.tag(),
        node_id: spec.node_id.clone(),
        plugin_id: spec.plugin_id.clone(),
        catchers: catchers.clone(),
        // A tunnel source's or catch node's events carry on their trace.
        is_source: spec.plugin_type == PluginType::Source && !relaying,
        relays: relaying.then_some(relay_rx),
        routes: routes_rx,
        dropped_hops: dropped_hops.clone(),
        mapping_errors: mapping_errors.clone(),
        emitted: emitted.clone(),
        emitted_bytes: emitted_bytes.clone(),
        outputs: rx,
        injects: inject_rx,
        injected: injected.clone(),
        producer: handle.sender(),
        acks: queue.is_some().then_some(acks_tx),
        tracer: tracer.clone(),
    }));
    // A tunnel source's subscription ends with it (or pauses for a
    // drain-move).
    let (pause, paused) = watch::channel(false);
    let fence = tunnel_fence(planned);
    let log_reader = tunnel
        .as_ref()
        .filter(|t| !t.sink())
        .and_then(|t| t.plan.log.clone().map(|log| (t, log)))
        .map(|(t, settings)| {
            let stop = CancellationToken::new();
            let task = tokio::spawn(log_relay(LogRelay {
                tag: spec.tag(),
                reader: format!("{}/{}", spec.scene_id, spec.node_id),
                broadcast_id: t.broadcast_id().to_string(),
                settings,
                start_from: t.plan.start_from,
                logs: ctx.tunnel_logs.clone(),
                fence,
                paused: paused.clone(),
                router: relay_tx.clone(),
                position: t.position.clone(),
                last_seq: t.last_seq.clone(),
                skipped: t.skipped.clone(),
                tracer: tracer.clone(),
                stop: stop.clone(),
            }));
            DelivererHandle { task, stop }
        });
    let deliverer = log_reader.or_else(|| {
        queue.as_ref().map(|queue| {
            let stop = CancellationToken::new();
            let task = match &tunnel {
                _ if planned.catch.is_some() => {
                    let settings = planned.catch.clone().unwrap_or_else(|| {
                        crate::modules::catch::Settings::of(&serde_json::Value::Null)
                    });
                    let guard = catchers.subscribe(&spec.node_id, settings, None, queue.clone());
                    tokio::spawn(relay(Relay {
                        guard: Box::new(guard),
                        pause: None,
                        queue: queue.clone(),
                        router: relay_tx.clone(),
                        stop: stop.clone(),
                    }))
                }
                Some(t) if t.sink() && t.plan.log.is_some() => {
                    tokio::spawn(log_publish(LogPublisher {
                        tag: spec.tag(),
                        broadcast_id: t.broadcast_id().to_string(),
                        settings: t.plan.log.clone().expect("a log"),
                        queue: queue.clone(),
                        logs: ctx.tunnel_logs.clone(),
                        fence,
                        slots: planned.key.layout.map(|_| slots.clone()),
                        published: t.published.clone(),
                        last_seq: t.last_seq.clone(),
                        stop: stop.clone(),
                    }))
                }
                Some(t) if t.sink() => {
                    let publisher = Publisher {
                        tag: spec.tag(),
                        broadcast_id: t.broadcast_id().to_string(),
                        queue: queue.clone(),
                        tunnels: ctx.tunnels.clone(),
                        published: t.published.clone(),
                        unsubscribed: t.unsubscribed.clone(),
                        #[cfg(feature = "cluster")]
                        outbound: t.outbound.clone(),
                        stop: stop.clone(),
                    };
                    #[cfg(feature = "cluster")]
                    if let Some(outbound) = t.outbound.clone() {
                        let manager = outbound_manager(
                            planned,
                            ctx,
                            t,
                            outbound,
                            &tracer,
                            sharing.clone(),
                            stop.clone(),
                        );
                        tokio::spawn(async move {
                            tokio::join!(publish(publisher), super::tunnel_remote::manage(manager));
                        })
                    } else {
                        tokio::spawn(publish(publisher))
                    }
                    #[cfg(not(feature = "cluster"))]
                    tokio::spawn(publish(publisher))
                }
                Some(t) => tokio::spawn(relay(Relay {
                    guard: Box::new(ctx.tunnels.subscribe(
                        t.broadcast_id(),
                        (spec.scene_id.clone(), spec.node_id.clone()),
                        queue.clone(),
                    )),
                    pause: Some(Pause {
                        paused: paused.clone(),
                        subscribe: {
                            let (tunnels, id, queue) = (
                                ctx.tunnels.clone(),
                                t.broadcast_id().to_string(),
                                queue.clone(),
                            );
                            let key = (spec.scene_id.clone(), spec.node_id.clone());
                            Box::new(move || {
                                Box::new(tunnels.subscribe(&id, key.clone(), queue.clone()))
                            })
                        },
                    }),
                    queue: queue.clone(),
                    router: relay_tx.clone(),
                    stop: stop.clone(),
                })),
                None => tokio::spawn(deliver(Deliverer {
                    tag: spec.tag(),
                    node_id: spec.node_id.clone(),
                    plugin_id: spec.plugin_id.clone(),
                    catchers: catchers.clone(),
                    queue: queue.clone(),
                    sender: handle.sender(),
                    status: handle.watch(),
                    acks: acks_rx,
                    delivery: spec.delivery.clone(),
                    stop: stop.clone(),
                })),
            };
            DelivererHandle { task, stop }
        })
    });
    RunningNode {
        id: spec.node_id.clone(),
        plugin_id: spec.plugin_id.clone(),
        plugin_version: spec.plugin_version.clone(),
        plugin_type: spec.plugin_type,
        key: planned.key.clone(),
        remote: matches!(spec.launch, Launch::Remote { .. }),
        replicated: spec.replicated,
        critical: spec.critical,
        offline: false,
        node_dir: match &spec.launch {
            Launch::Local(local) => Some(local.workdir.dir.clone()),
            Launch::Remote { .. } | Launch::Builtin => None,
        },
        handle,
        queue,
        routes: routes_tx,
        router,
        deliverer,
        dropped_hops,
        mapping_errors,
        emitted,
        emitted_bytes,
        injected,
        inject,
        presets: planned.inject.clone(),
        repeats,
        pause: tunnel.as_ref().filter(|t| !t.sink()).map(|_| pause),
        tracer,
        tunnel,
    }
}

/// A push sink's outbound side (cluster mode): its subscribers' queues are
/// made like its own, under ids of their own.
#[cfg(feature = "cluster")]
fn outbound_manager(
    planned: &PlannedNode,
    ctx: &Context,
    t: &TunnelNode,
    outbound: super::tunnel_remote::Outbound,
    tracer: &Arc<NodeTracer>,
    partition: Option<Arc<Partition>>,
    stop: CancellationToken,
) -> super::tunnel_remote::Manager {
    use super::tunnel_remote::{queue_node, queue_scene};
    let (scene, node) = (planned.spec.scene_id.clone(), planned.spec.node_id.clone());
    // On several hosts each event's row is under its slot's epoch.
    let fence = match &partition {
        Some(p) => Some(Fencing::Held(p.slots.clone())),
        None => tunnel_fence(planned).map(Fencing::Epoch),
    };
    let spread = partition.is_some();
    let mut planned = planned.clone();
    if let Some(store) = planned.outbound_store.take() {
        planned.kind = QueueKind::Durable;
        planned.store = Some(store);
        planned.delivery = None;
    }
    let planned = &planned;
    let make_queue: super::tunnel_remote::MakeQueue = {
        let tracer = tracer.clone();
        let (planned, ctx, scene, node, fence) = (
            planned.clone(),
            ctx.clone(),
            scene.clone(),
            node.clone(),
            fence.clone(),
        );
        Box::new(move |key, adopt| {
            let id = QueueId {
                scene: queue_scene(&scene, &node),
                node: queue_node(key),
                fence: fence.clone(),
                owner: crate::modules::cluster::instance_id().map(str::to_string),
                spread,
            };
            let queue = new_queue_as(&planned, id, &ctx, adopt).expect("a sink has a queue");
            queue.trace_as(tracer.forwarding(&queue_node(key)));
            queue
        })
    };
    let store = match planned.kind {
        QueueKind::Memory => None,
        kind => planned
            .store
            .as_deref()
            .and_then(|name| ctx.spill.stores.get(name).ok())
            .map(|store| (store, kind == QueueKind::Durable)),
    };
    super::tunnel_remote::Manager {
        tag: planned.spec.tag(),
        broadcast_id: t.broadcast_id().to_string(),
        sink_scene: scene,
        sink_node: node,
        outbound,
        tunnels: ctx.tunnels.clone(),
        make_queue,
        store,
        fence,
        partition,
        stop,
    }
}

/// A tunnel node's plan from its settings (`None` without a broadcast id;
/// a transport that doesn't read counts as push: the check lists it).
fn tunnel_plan(plugin_id: &str, launch_args: &serde_json::Value) -> Option<TunnelPlan> {
    let broadcast_id = crate::modules::tunnel::broadcast_id(launch_args)?;
    let log = crate::modules::tunnel::Transport::of(launch_args)
        .and_then(|t| t.log())
        .unwrap_or(None);
    Some(TunnelPlan {
        broadcast_id: broadcast_id.to_string(),
        sink: plugin_id == crate::modules::tunnel::SINK,
        log,
        start_from: crate::modules::tunnel::StartFrom::of(launch_args),
    })
}

/// Reports a node that reaches `Failed`, or is restarted, to the scene's
/// catch nodes. Ends with the node's supervisor.
fn watch_failures(
    mut status: watch::Receiver<NodeStatus>,
    catchers: Catchers,
    node_id: &str,
    plugin_id: &str,
) {
    let (node_id, plugin_id) = (node_id.to_string(), plugin_id.to_string());
    tokio::spawn(async move {
        let (mut state, mut launches) = {
            let s = status.borrow_and_update();
            (s.state, s.launches)
        };
        while status.changed().await.is_ok() {
            let now = status.borrow_and_update().clone();
            let why = now.last_error.clone().unwrap_or_default();
            let message = if now.state == NodeState::Failed && state != NodeState::Failed {
                Some(format!("failed: {why}"))
            } else if now.launches > launches && launches > 0 {
                Some(format!("restarted (launch {}): {why}", now.launches))
            } else {
                None
            };
            (state, launches) = (now.state, now.launches);
            if let Some(message) = message {
                catchers.report(Failure::new(
                    FailureKind::NodeFailed,
                    &node_id,
                    &plugin_id,
                    message,
                ));
            }
        }
    });
}

/// Deletes a removed node's folder (its plugin has stopped).
async fn remove_node_dir(dir: PathBuf) {
    let shown = dir.display().to_string();
    match tokio::task::spawn_blocking(move || workdir::remove(&dir)).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => log::warn!("Director: couldn't remove node folder {shown}: {err}"),
        Err(err) => log::warn!("Director: couldn't remove node folder {shown}: {err}"),
    }
}

/// Stops sources first, then transforms, then sinks, so events already on
/// their way can still drain; then their routing and queues. With `remove`
/// (the nodes are gone), durable queues delete their files too; otherwise
/// they keep them for the next start. With `moving` (the scene goes to
/// another instance), remote plugins aren't told to stop, so they follow it.
async fn stop_nodes(nodes: Vec<RunningNode>, remove: bool, moving: bool) {
    let mut groups: [Vec<NodeHandle>; 3] = Default::default();
    let mut rest = vec![];
    for node in nodes {
        let group = match node.plugin_type {
            PluginType::Source => 0,
            PluginType::Transform => 1,
            PluginType::Sink => 2,
        };
        groups[group].push(node.handle);
        rest.push((node.router, node.deliverer, node.queue));
    }
    for group in groups {
        let mut stopping = JoinSet::new();
        for handle in group {
            if moving {
                stopping.spawn(handle.stop_for_move());
            } else {
                stopping.spawn(handle.stop());
            }
        }
        stopping.join_all().await;
    }
    for (mut router, deliverer, queue) in rest {
        // A stopped node's router ends once it has passed on what's left.
        if tokio::time::timeout(ROUTER_DRAIN, &mut router)
            .await
            .is_err()
        {
            router.abort();
        }
        if let Some(deliverer) = deliverer {
            deliverer.stop().await;
        }
        if let Some(queue) = queue {
            queue.finish(remove).await;
        }
    }
}

/// A node that reached `Failed`, for the scene's worker.
pub(crate) struct NodeFailure {
    pub node_id: String,
    /// A reload's new version, which never reached `Running`.
    pub after_swap: bool,
}

/// A running node as seen from outside the scene's worker: what a pre-flight
/// check needs to know about what a change would stop.
#[derive(Clone, Debug)]
pub(crate) struct RunningNodeView {
    id: String,
    plugin_id: String,
    remote: bool,
    offline: bool,
    key: NodeKey,
}

impl RunningNodeView {
    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    /// This node as a holder of its resources, for a check of itself.
    pub(crate) fn as_releasing(&self) -> Option<ReleasingNode> {
        (!self.remote).then(|| ReleasingNode {
            node_id: self.id.clone(),
            launch_args: self.key.config.launch_args.clone(),
        })
    }
}

/// The running local nodes that loading `snapshot` would stop (changed or
/// removed), by plugin. Nodes that keep running aren't listed. A graph that
/// doesn't plan (an unfinished draft) is compared by node settings.
pub(crate) fn releasing_nodes(
    running: &[RunningNodeView],
    snapshot: &SceneSnapshot,
    ctx: &Context,
) -> HashMap<String, Vec<ReleasingNode>> {
    let planned: Option<HashMap<String, NodeKey>> = Plan::new(snapshot, ctx).ok().map(|plan| {
        plan.nodes
            .into_iter()
            .map(|p| (p.spec.node_id, p.key))
            .collect()
    });
    let mut out: HashMap<String, Vec<ReleasingNode>> = HashMap::new();
    for node in running.iter().filter(|n| !n.remote) {
        let stays = match &planned {
            Some(keys) => keys.get(&node.id) == Some(&node.key),
            None => snapshot
                .nodes
                .iter()
                .any(|n| n.id == node.id && restart_config(&n.config) == node.key.config),
        };
        if !stays {
            out.entry(node.plugin_id.clone())
                .or_default()
                .push(ReleasingNode {
                    node_id: node.id.clone(),
                    launch_args: node.key.config.launch_args.clone(),
                });
        }
    }
    out
}

/// The running nodes that loading `snapshot` leaves running, whatever else
/// about them changed (being critical, group membership). Empty for a graph
/// that doesn't plan.
pub(crate) fn nodes_kept(
    running: &[RunningNodeView],
    snapshot: &SceneSnapshot,
    ctx: &Context,
) -> HashSet<String> {
    let Ok(plan) = Plan::new(snapshot, ctx) else {
        return HashSet::new();
    };
    plan.nodes
        .iter()
        .filter(|p| {
            running
                .iter()
                .any(|n| n.id == p.spec.node_id && !n.offline && n.key == p.key)
        })
        .map(|p| p.spec.node_id.clone())
        .collect()
}

/// The nodes a load of `snapshot` would start: every node, or with a running
/// scene those added or changed. `None`: the graph fails its checks (the load
/// itself reports that).
pub(crate) fn nodes_to_start(
    running: Option<&RunningScene>,
    snapshot: &SceneSnapshot,
    ctx: &Context,
) -> Option<HashSet<String>> {
    let plan = Plan::new(snapshot, ctx).ok()?;
    Some(
        plan.nodes
            .iter()
            .filter(|p| {
                !running.is_some_and(|scene| {
                    scene
                        .nodes
                        .iter()
                        .any(|n| n.id == p.spec.node_id && n.stays_for(p))
                })
            })
            .map(|p| p.spec.node_id.clone())
            .collect(),
    )
}

/// Takes what the plan's nodes declare, for the scene, all at once; refused
/// with a line per clash, changing nothing.
async fn declare(
    reservations: &Reservations,
    scene_id: &str,
    plan: &Plan,
    fresh: impl Fn(&PlannedNode) -> bool,
) -> Result<(), Vec<String>> {
    let nodes: BTreeMap<String, NodeDeclared> = plan
        .nodes
        .iter()
        .map(|n| {
            (
                n.spec.node_id.clone(),
                NodeDeclared {
                    declared: n.declared.clone(),
                    fresh: fresh(n),
                },
            )
        })
        .collect();
    reservations
        .declare_scene(scene_id, &nodes)
        .await
        .map_err(|refusal| refusal.lines())
}

impl RunningScene {
    /// Keeps the packages its nodes run from and their uploads (after a
    /// start or a reload: a node a reload kept runs the same archive and
    /// files, which these cover).
    pub(crate) fn hold_files(
        &mut self,
        packages: Vec<crate::modules::shared_packages::Pin>,
        uploads: Vec<crate::modules::shared_files::Pin>,
    ) {
        self.packages = packages;
        self.uploads = uploads;
    }

    /// Checks the graph, then starts every node and the routing. Nothing is
    /// started if any check fails; every problem is returned.
    pub(crate) async fn start(
        snapshot: &SceneSnapshot,
        ctx: &Context,
    ) -> Result<Self, Vec<String>> {
        let plan = Plan::new(snapshot, ctx)?;
        let scene_id = snapshot.scene.id.clone();
        let slots = SceneSlots::new();
        let partition = Partition::of(&scene_id, plan.layout, &slots);
        hold_whole(&slots, &scene_id, partition.as_ref());
        let plan = plan.here(partition.as_ref()).cool_here(&scene_id);
        let reservations = ctx.hub.reservations();
        declare(&reservations, &scene_id, &plan, |_| true).await?;
        let mut scene = Self {
            reservations,
            catchers: Catchers::new(&snapshot.scene.id),
            tunnels: ctx.tunnels.clone(),
            stores: ctx.spill.stores.clone(),
            max_hops: plan.max_hops,
            scene_id,
            nodes: vec![],
            unwatched: vec![],
            packages: vec![],
            uploads: vec![],
            drain_timeout: snapshot.scene.defaults.drain_timeout(),
            drained_sources: vec![],
            abandoned: None,
            partition,
            slots,
            writers: HashMap::new(),
            keyed: HashMap::new(),
        };
        if let Err(problem) = scene.clean_spool(&plan).await {
            scene.reservations.release_scene(&scene.scene_id);
            return Err(vec![problem]);
        }
        scene.apply(plan, ctx, true).await;
        log::info!(
            "[{}] scene started with {} nodes (max_hops {})",
            scene.scene_id,
            scene.nodes.len(),
            scene.max_hops
        );
        Ok(scene)
    }

    /// Moves the running scene to the new graph (see the module docs). If
    /// the new graph fails its checks, nothing is changed and every problem
    /// is returned (the engine then stops the scene).
    pub(crate) async fn reload(
        &mut self,
        snapshot: &SceneSnapshot,
        ctx: &Context,
    ) -> Result<ReloadSummary, ReloadError> {
        let plan = Plan::new(snapshot, ctx).map_err(ReloadError::Invalid)?;
        let partition = match &self.partition {
            Some(p) => p.same_for(plan.layout),
            None => Partition::of(&self.scene_id, plan.layout, &self.slots),
        };
        hold_whole(&self.slots, &self.scene_id, partition.as_ref());
        let plan = plan.here(partition.as_ref()).cool_here(&self.scene_id);
        // Nodes that keep running keep what they asked for; the rest start
        // afresh.
        let fresh = |planned: &PlannedNode| {
            !self
                .nodes
                .iter()
                .any(|n| n.id == planned.spec.node_id && n.stays_for(planned))
        };
        declare(&self.reservations, &self.scene_id, &plan, fresh)
            .await
            .map_err(ReloadError::Reserved)?;
        self.partition = partition;
        self.drain_timeout = snapshot.scene.defaults.drain_timeout();
        let summary = self.apply(plan, ctx, false).await;
        log::info!(
            "[{}] scene reloaded: {summary} (max_hops {})",
            self.scene_id,
            self.max_hops
        );
        Ok(summary)
    }

    async fn apply(&mut self, plan: Plan, ctx: &Context, fresh: bool) -> ReloadSummary {
        let mut old: HashMap<String, RunningNode> =
            self.nodes.drain(..).map(|n| (n.id.clone(), n)).collect();
        // A cool scene's tunnel source whose lease went (or came back at
        // another epoch) stops first: its queue belongs to that lease, and
        // the next run, here or elsewhere, takes over what's in it.
        let leases_gone: Vec<String> = old
            .values()
            .filter(|n| n.key.lease.is_some())
            .filter(|n| {
                let next = plan.nodes.iter().find(|p| p.spec.node_id == n.id);
                next.is_none_or(|p| p.key.lease.is_none())
            })
            .map(|n| n.id.clone())
            .collect();
        let ended: Vec<String> = old
            .values()
            .filter(|n| n.key.lease.is_some() && n.plugin_type == PluginType::Source)
            .filter(|n| {
                let next = plan.nodes.iter().find(|p| p.spec.node_id == n.id);
                next.is_none_or(|p| p.key.lease != n.key.lease)
            })
            .map(|n| n.id.clone())
            .collect();
        for id in ended {
            if let Some(node) = old.remove(&id) {
                let deleted = !plan.all.contains(&id);
                stop_nodes(vec![node], deleted, true).await;
            }
        }
        let mut summary = ReloadSummary::default();
        let mut kept: HashMap<String, RunningNode> = HashMap::new();
        for planned in &plan.nodes {
            let id = &planned.spec.node_id;
            match old.get(id) {
                // An offline node relaunches: a reload is a way back for it.
                Some(node) if node.stays_for(planned) => {
                    let entry = old.remove_entry(id);
                    kept.extend(entry.map(|(id, mut node)| {
                        node.critical = planned.spec.critical;
                        node.set_presets(&planned.inject);
                        node.tracer.rename(&planned.name);
                        node.tracer.set_rate(plan.trace_rate);
                        if let Some(queue) = &node.queue {
                            queue.set_dedup(planned.dedup.clone());
                        }
                        node.handle.sender().set_flow(planned.spec.flow);
                        (id, node)
                    }));
                }
                Some(_) => summary.restarted += 1,
                None => summary.added += 1,
            }
        }
        summary.kept = kept.len();
        let kept_ids: HashSet<String> = kept.keys().cloned().collect();
        summary.removed = old.len() - summary.restarted;

        // A changed node keeps its queue (with the new limits), so what's
        // queued for it survives the restart; unless the queue's kind
        // changed (spill on or off), which needs a new one. Added nodes get
        // new queues. Either way producers can route to them right away, and
        // events wait there until the new plugin runs.
        let mut queues: HashMap<String, Arc<NodeQueue>> = kept
            .values()
            .filter_map(|n| Some((n.id.clone(), n.queue.clone()?)))
            .collect();
        // A cool scene's writers, for the nodes that run elsewhere (or now
        // here: a writer's queue becomes theirs).
        let mut writers = std::mem::take(&mut self.writers);
        let mut writer_for = |planned: &PlannedNode| {
            writers
                .remove(&planned.spec.node_id)
                .filter(|q| q.kind() == planned.kind && q.store_name() == planned.store.as_deref())
        };
        for planned in plan
            .nodes
            .iter()
            .filter(|p| !kept.contains_key(&p.spec.node_id))
        {
            let id = &planned.spec.node_id;
            let reusable = old.get_mut(id).filter(|n| {
                planned.queue.is_some()
                    && n.queue.as_ref().is_some_and(|q| {
                        q.kind() == planned.kind && q.store_name() == planned.store.as_deref()
                    })
            });
            if let Some(old_node) = reusable {
                let queue = old_node.queue.take().expect("checked above");
                queue.reconfigure(planned.queue.clone().expect("checked above"));
                queue.set_dedup(planned.dedup.clone());
                queues.insert(id.clone(), queue);
            } else if let Some(queue) = writer_for(planned) {
                queue.reconfigure(planned.queue.clone().expect("a writer has a queue"));
                queue.set_dedup(planned.dedup.clone());
                queues.insert(id.clone(), queue);
            } else if let Some(queue) = new_queue(
                planned,
                &self.scene_id,
                &self.slots,
                self.partition.as_ref().is_some_and(|p| p.spread()),
                ctx,
                fresh,
            ) {
                queues.insert(id.clone(), queue);
            }
        }
        for planned in &plan.elsewhere {
            let id = &planned.spec.node_id;
            let queue = match writer_for(planned) {
                Some(queue) => {
                    queue.reconfigure(planned.queue.clone().expect("a writer has a queue"));
                    queue.set_dedup(planned.dedup.clone());
                    Some(queue)
                }
                None => new_queue(planned, &self.scene_id, &self.slots, false, ctx, false),
            };
            if let Some(queue) = queue {
                self.writers.insert(id.clone(), queue.clone());
                queues.insert(id.clone(), queue);
            }
        }
        for (_, gone) in writers {
            gone.finish(false).await;
        }
        // Keyed nodes here: each follows the partitions its replica holds
        // (kept while it serves the same queue; the others finish once
        // their nodes have stopped).
        let mut was_keyed = std::mem::take(&mut self.keyed);
        let mut finishing: Vec<Arc<super::keyed::Keyed>> = vec![];
        for planned in &plan.nodes {
            let id = &planned.spec.node_id;
            let (Some(crate::modules::cool::Delivery::Keyed(k)), Some(queue)) =
                (&planned.delivery, queues.get(id))
            else {
                continue;
            };
            let follows = match was_keyed.remove(id) {
                Some(old) if old.serves(queue, k.partitions) => old,
                other => {
                    finishing.extend(other);
                    super::keyed::Keyed::start(
                        &self.scene_id,
                        id,
                        k.partitions,
                        queue.clone(),
                        self.drain_timeout,
                        planned.key.lease.is_some(),
                    )
                }
            };
            self.keyed.insert(id.clone(), follows);
        }
        finishing.extend(was_keyed.into_values());
        // Other hosts' events for this one's slots go into these queues.
        match &self.partition {
            Some(p) => {
                // Before anything can reach them.
                p.join(queues.values().cloned()).await;
                super::partition::register(p, &queues, &self.catchers);
            }
            None => super::partition::unregister(&self.scene_id),
        }
        let partition = self.partition.clone();
        // Swap the kept producers' routing tables.
        for node in kept.values() {
            node.routes
                .send_replace(plan.routes(&node.id, &queues, self.partition.as_ref()));
        }

        // A changed remote node: the new expectation takes over the hub's
        // connection without a Shutdown, so the remote plugin reconnects to
        // it (Shutdown would make it exit for good). Then stop what's gone
        // or changed; then start the rest (a changed local node only after
        // its old process stopped).
        let mut started: HashMap<String, RunningNode> = HashMap::new();
        let catchers = self.catchers.clone();
        let scene_slots = self.slots.clone();
        let keyed_slots: HashMap<String, SceneSlots> = self
            .keyed
            .iter()
            .map(|(id, k)| (id.clone(), k.slots.clone()))
            .collect();
        let start = |planned: &PlannedNode, started: &mut HashMap<String, RunningNode>| {
            let id = planned.spec.node_id.clone();
            // A source that runs alone: its one slot, held at its lease's
            // epoch for as long as it runs (another epoch is a restart).
            let own = planned.key.lease.filter(|_| planned.tunnel.is_none());
            let own = own.map(|epoch| {
                let slots = SceneSlots::new();
                slots.claim(1, 0, 1, u64::try_from(epoch).unwrap_or(0));
                slots
            });
            let node = launch(
                planned,
                own.as_ref()
                    .or_else(|| keyed_slots.get(&id))
                    .unwrap_or(&scene_slots),
                queues.get(&id).cloned(),
                plan.routes(&id, &queues, partition.as_ref()),
                ctx,
                !fresh && matches!(planned.spec.launch, Launch::Local(_)),
                &catchers,
            );
            started.insert(id, node);
        };
        for planned in &plan.nodes {
            let id = &planned.spec.node_id;
            let replaces_remote = old.get(id).is_some_and(|n| n.remote);
            if replaces_remote && matches!(planned.spec.launch, Launch::Remote { .. }) {
                // Only one deliverer per queue: the old one goes first.
                if let Some(old_node) = old.get_mut(id) {
                    old_node.stop_deliverer().await;
                }
                start(planned, &mut started);
            }
        }
        // Removed nodes, and changed ones whose queue couldn't be kept.
        // Removed nodes' folders go too; changed nodes keep theirs.
        let removed_dirs: Vec<PathBuf> = old
            .values()
            .filter(|n| !plan.nodes.iter().any(|p| p.spec.node_id == n.id))
            .filter_map(|n| n.node_dir.clone())
            .collect();
        // A remote node that goes on elsewhere (a cool scene's replica that
        // moved, a one-host node whose slot did): its plugin isn't told to
        // stop, so it reconnects and follows the node.
        let (moved, gone): (Vec<_>, Vec<_>) = old.into_values().partition(|n| {
            n.remote
                && plan.all.contains(&n.id)
                && !plan.nodes.iter().any(|p| p.spec.node_id == n.id)
        });
        stop_nodes(moved, true, true).await;
        stop_nodes(gone, true, false).await;
        for gone in finishing {
            gone.finish();
        }
        // Stopped: their next holders may have their leases.
        for id in leases_gone {
            crate::modules::cluster::slots_released(
                &node_unit(&self.scene_id, &id),
                crate::modules::slots::SlotRange { from: 0, to: 1 },
            );
        }
        for dir in removed_dirs {
            remove_node_dir(dir).await;
        }
        for planned in &plan.nodes {
            let id = &planned.spec.node_id;
            if !kept.contains_key(id) && !started.contains_key(id) {
                start(planned, &mut started);
            }
        }

        self.nodes = plan
            .nodes
            .iter()
            .filter_map(|p| {
                let id = &p.spec.node_id;
                kept.remove(id).or_else(|| started.remove(id))
            })
            .collect();
        for node in &self.nodes {
            if let Some(k) = self.keyed.get(&node.id) {
                k.set_link(node.handle.sender());
            }
        }
        if let Some(p) = &self.partition {
            p.set_members(
                queues.values().cloned().collect(),
                self.nodes.iter().map(|n| n.handle.sender()).collect(),
                self.drain_timeout,
            );
        }
        self.max_hops = plan.max_hops;
        self.unwatched = plan
            .nodes
            .iter()
            .filter(|p| !kept_ids.contains(&p.spec.node_id))
            .map(|p| {
                let swap = !fresh && matches!(p.spec.launch, Launch::Local(_));
                (p.spec.node_id.clone(), swap)
            })
            .collect();
        // Whom the catch nodes watch, as this load has it.
        self.catchers.configure(plan.catch_watched);
        summary
    }

    /// The nodes running now, for pre-flight checks.
    pub(crate) fn view(&self) -> Vec<RunningNodeView> {
        self.nodes
            .iter()
            .map(|n| RunningNodeView {
                id: n.id.clone(),
                plugin_id: n.plugin_id.clone(),
                remote: n.remote,
                offline: n.offline,
                key: n.key.clone(),
            })
            .collect()
    }

    /// Watches the nodes just started: one that reaches `Failed` is sent on
    /// `failed`, saying whether a reload's new version never got to run.
    pub(crate) fn watch_started(&mut self, failed: &mpsc::UnboundedSender<NodeFailure>) {
        for (id, swap) in std::mem::take(&mut self.unwatched) {
            let Some(node) = self.nodes.iter().find(|n| n.id == id) else {
                continue;
            };
            let (mut status, failed) = (node.handle.watch(), failed.clone());
            tokio::spawn(async move {
                let mut has_run = false;
                loop {
                    let state = status.borrow_and_update().state;
                    match state {
                        NodeState::Running => has_run = true,
                        NodeState::Stopped => return,
                        NodeState::Failed => {
                            let _ = failed.send(NodeFailure {
                                node_id: id,
                                after_swap: swap && !has_run,
                            });
                            return;
                        }
                        _ => {}
                    }
                    if status.changed().await.is_err() {
                        return;
                    }
                }
            });
        }
    }

    /// A partitioned scene's slots here and forwarding, for its status.
    pub(crate) fn partition_status(&self) -> Option<super::handle::PartitionStatus> {
        self.partition.as_ref().map(|p| p.status())
    }

    /// Whether a node that's failed and still in the scene is critical.
    /// `None`: it isn't failed (replaced since), or is already offline.
    pub(crate) fn failed_critical(&self, node_id: &str) -> Option<bool> {
        self.nodes
            .iter()
            .find(|n| n.id == node_id && !n.offline && n.handle.status().state == NodeState::Failed)
            .map(|n| n.critical)
    }

    /// Takes a failed node out of the scene's flow: no producer routes to it
    /// (a full `block` queue would hold them up) and its delivery stops. What
    /// was queued for it stays, for when a reload relaunches it.
    pub(crate) async fn take_offline(&mut self, node_id: &str) {
        for node in &self.nodes {
            node.routes.send_modify(|routes| {
                *routes = Arc::new(Routes {
                    targets: routes
                        .targets
                        .iter()
                        .filter(|t| t.node_id != node_id)
                        .cloned()
                        .collect(),
                    max_hops: routes.max_hops,
                    trace_rate: routes.trace_rate,
                    key: routes.key.clone(),
                    partition: routes.partition.as_ref().map(|p| RoutePartition {
                        scene: p.scene.clone(),
                    }),
                });
            });
        }
        if let Some(node) = self.nodes.iter_mut().find(|n| n.id == node_id) {
            node.offline = true;
            node.stop_deliverer().await;
        }
    }

    pub(crate) fn max_hops(&self) -> u32 {
        self.max_hops
    }

    /// Where an inject as `node_id`'s goes, and what it sends (a preset as
    /// the running scene has it). Sending is the caller's: it may wait for a
    /// script and for room in the router.
    pub(super) fn inject_target(
        &self,
        node_id: &str,
        what: InjectWhat,
    ) -> Result<(InjectTarget, Make, Option<String>), InjectError> {
        let node = self
            .nodes
            .iter()
            .find(|n| n.id == node_id)
            .ok_or_else(|| InjectError::UnknownNode(node_id.to_string()))?;
        if node.plugin_type == PluginType::Sink {
            return Err(InjectError::NoOutput(node_id.to_string()));
        }
        let (make, preset) = match what {
            InjectWhat::Make(make) => (make, None),
            InjectWhat::Preset(name) => {
                let make = node
                    .presets
                    .iter()
                    .find(|p| p.name == name)
                    .and_then(Preset::make)
                    .ok_or_else(|| InjectError::UnknownPreset(node_id.to_string(), name.clone()))?;
                (make, Some(name))
            }
        };
        Ok((node.inject.clone(), make, preset))
    }

    pub(crate) fn reports(&self) -> Vec<NodeReport> {
        let mut reports = self.reports_of(&self.nodes);
        // Sources a drain-move stopped, as they were when it did.
        reports.extend(self.drained_sources.iter().cloned());
        reports
    }

    fn reports_of(&self, nodes: &[RunningNode]) -> Vec<NodeReport> {
        nodes
            .iter()
            .map(|n| {
                let status = n.handle.status();
                let usage = status.pid.and_then(crate::modules::process_usage::of);
                let queue = n.queue.as_ref().map(|q| q.stats());
                let dropped_hops = n.dropped_hops.load(Ordering::Relaxed);
                let mapping_errors = n.mapping_errors.load(Ordering::Relaxed);
                let counters = NodeCounters {
                    emitted: n.emitted.load(Ordering::Relaxed),
                    received: queue.as_ref().map_or(0, |q| q.delivered),
                    emitted_bytes: n.emitted_bytes.load(Ordering::Relaxed),
                    received_bytes: queue.as_ref().map_or(0, |q| q.delivered_bytes),
                    dropped: dropped_hops
                        + queue.as_ref().map_or(0, |q| {
                            q.dropped_full
                                + q.dropped_timeout
                                + q.dropped_budget
                                + q.dropped_oversized
                                + q.evicted
                                + q.dropped_disk_error
                                + q.dead_lettered
                        }),
                    mapping_errors,
                    restarts: status.launches.saturating_sub(1),
                    injected: n.injected.load(Ordering::Relaxed),
                    deduplicated: queue.as_ref().map_or(0, |q| q.deduplicated),
                };
                NodeReport {
                    node_id: n.id.clone(),
                    plugin_id: n.plugin_id.clone(),
                    plugin_version: n.plugin_version.clone(),
                    status,
                    counters,
                    queue,
                    dropped_hops,
                    mapping_errors,
                    link: n.handle.sender().link_report(),
                    tunnel: n.tunnel.as_ref().map(|t| t.report(&self.tunnels)),
                    event_log: n.handle.sender().event_log(),
                    reservations: self.reservations.of(&self.scene_id, &n.id),
                    usage,
                    replicated: n.replicated,
                    replicas: vec![],
                    replicas_wanted: None,
                }
            })
            .collect()
    }

    /// The scene's own drain-move timeout, if it sets one.
    pub(crate) fn drain_timeout(&self) -> Option<Duration> {
        self.drain_timeout
    }

    /// A drain-move's first step: no more events come in. Plugin sources
    /// stop (what they sent on the way still goes on), tunnel sources end
    /// their subscriptions (what they queued still goes on), repeating
    /// inject presets stop. Transforms and sinks run on; catch nodes still
    /// take the scene's failures.
    pub(crate) async fn stop_ingest(&mut self) {
        let (sources, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.nodes)
            .into_iter()
            .partition(|n| n.plugin_type == PluginType::Source && n.queue.is_none());
        self.nodes = rest;
        for node in &mut self.nodes {
            node.repeats = None;
            if let Some(pause) = &node.pause {
                pause.send_replace(true);
            }
        }
        // They go on being shown, as stopped.
        let mut reports = self.reports_of(&sources);
        for report in &mut reports {
            report.status.state = NodeState::Stopped;
            report.usage = None;
        }
        let totals: Vec<_> = sources
            .iter()
            .map(|n| {
                [
                    &n.emitted,
                    &n.emitted_bytes,
                    &n.injected,
                    &n.dropped_hops,
                    &n.mapping_errors,
                ]
                .map(Arc::clone)
            })
            .collect();
        // Remote sources reconnect and follow the scene.
        stop_nodes(sources, false, true).await;
        // What they sent while stopping went on, so it counts.
        for (report, totals) in reports.iter_mut().zip(totals) {
            let [
                emitted,
                emitted_bytes,
                injected,
                dropped_hops,
                mapping_errors,
            ] = totals.map(|total| total.load(Ordering::Relaxed));
            report.dropped_hops = dropped_hops;
            report.mapping_errors = mapping_errors;
            report.counters = NodeCounters {
                emitted,
                emitted_bytes,
                injected,
                dropped: dropped_hops, // (they have no queue)
                mapping_errors,
                ..report.counters.clone()
            };
        }
        self.drained_sources = reports;
    }

    /// Undoes [`stop_ingest`](Self::stop_ingest) for a move given up: tunnel
    /// sources subscribe again and repeats start over; the stopped plugin
    /// sources start again with the next load (a reload adds them).
    pub(crate) fn resume_ingest(&mut self) {
        for node in &mut self.nodes {
            if let Some(pause) = &node.pause {
                pause.send_replace(false);
            }
            if node.plugin_type != PluginType::Sink && node.repeats.is_none() {
                node.repeats = start_repeats(&node.inject, &node.presets);
            }
        }
        self.drained_sources.clear();
    }

    /// Whether a drain-move has anything to save: a node with a memory or
    /// spill queue (durable ones move with the scene).
    pub(crate) fn drains(&self) -> bool {
        self.nodes
            .iter()
            .filter_map(|n| n.queue.as_ref())
            .any(|q| !q.stats().durable)
    }

    /// Events a drain-move still waits for: queued or in flight in the
    /// scene's memory and spill queues (durable ones move with the scene).
    pub(crate) fn undrained(&self) -> u64 {
        self.nodes
            .iter()
            .filter_map(|n| n.queue.as_ref())
            .map(|q| q.stats())
            .filter(|s| !s.durable)
            .map(|s| s.len as u64 + s.disk_len + s.in_flight)
            .sum::<u64>()
            // A push sink's events held for subscribers elsewhere.
            + self
                .nodes
                .iter()
                .filter_map(|n| n.tunnel.as_ref())
                .map(|t| t.held())
                .sum::<u64>()
    }

    /// Stops every node (sources, then transforms, then sinks). Durable
    /// queues keep their files (delivered when the scene runs again); the
    /// scene's spool folder goes if that leaves it empty.
    pub(crate) async fn stop(self) {
        self.stop_as(false).await;
    }

    /// Stops it because it moves to another instance (cluster mode): as
    /// [`stop`](Self::stop), but remote plugins aren't told to stop, so
    /// they reconnect and follow the scene.
    pub(crate) async fn stop_for_move(self) {
        self.stop_as(true).await;
    }

    async fn stop_as(self, moving: bool) {
        super::partition::unregister(&self.scene_id);
        stop_nodes(self.nodes, false, moving).await;
        for (_, keyed) in self.keyed {
            keyed.finish();
        }
        for (_, writer) in self.writers {
            writer.finish(false).await;
        }
        self.reservations.release_scene(&self.scene_id);
        for store in self.stores.all() {
            store.scene_stopped(&self.scene_id).await;
        }
        log::info!("[{}] scene stopped", self.scene_id);
    }

    /// Starts the queues of every node (or of `node_id`) over: queued events
    /// and those in flight with the plugin are dropped, and spool files are
    /// replaced by fresh ones (see `NodeQueue::purge`).
    pub(crate) async fn purge(&self, node_id: Option<&str>) -> u64 {
        let mut purged = 0;
        for node in &self.nodes {
            if node_id.is_none_or(|id| id == node.id)
                && let Some(queue) = &node.queue
            {
                purged += queue.purge().await;
            }
        }
        purged
    }

    /// Before a fresh start: every store sets the scene up; what's left of
    /// nodes that don't keep a durable queue in it (now) is from an earlier
    /// run and goes, durable nodes adopt theirs. Fails only when a store
    /// fences the scene off (cluster mode: another instance has taken it
    /// over); other failures are warnings.
    async fn clean_spool(&self, plan: &Plan) -> Result<(), String> {
        // Several hosts each hold their own epoch: their queues are all in
        // memory (the scene check refuses others), so there's nothing to
        // set up, and raising a store's fence would fence the other hosts.
        if self.partition.as_ref().is_some_and(|p| p.spread()) {
            return Ok(());
        }
        // A cool scene in a cluster: its queues are shared by its replicas
        // (no lease: each row's lease token fences what a replica holds),
        // or in memory. Nothing to set up or clear.
        if plan.cool {
            return Ok(());
        }
        let fence = crate::modules::cluster::enabled().then(|| Fencing::Held(self.slots.clone()));
        for store in self.stores.all() {
            let durable: std::collections::HashSet<String> = plan
                .nodes
                .iter()
                .filter(|n| {
                    n.kind == QueueKind::Durable && n.store.as_deref() == Some(store.name())
                })
                .map(|n| n.spec.node_id.clone())
                .collect();
            match store
                .prepare_scene(&self.scene_id, &durable, fence.clone())
                .await
            {
                Ok(()) => {}
                Err(err @ StoreError::Fenced(_)) => {
                    return Err(format!("queue store {}: {err}", store.name()));
                }
                Err(err) => log::warn!(
                    "[{}] couldn't prepare queue store {}: {err}",
                    self.scene_id,
                    store.name()
                ),
            }
        }
        Ok(())
    }
}

/// The key `key` reads from `payload` (`None` for no key); a template or
/// script that fails gives the empty key (warned about).
fn key_of(
    key: &crate::modules::slots::KeySource,
    payload: &PluginPayload,
    meta: &EventMetadata,
    tag: &str,
    warn: &RateLimit,
) -> Option<crate::modules::slots::Key> {
    use crate::modules::slots::KeySource;
    let _ = (meta, tag, warn);
    match key {
        KeySource::None => None,
        KeySource::Constant(key) => Some(key.clone()),
        KeySource::Fields(paths) => Some(crate::modules::slots::key_of(
            &flwrs_types::value::Value::from_payload(payload),
            paths,
        )),
        #[cfg(feature = "mapping-template")]
        KeySource::Template(t) => Some(match t.render(payload) {
            Ok(text) => crate::modules::slots::text_key(text),
            Err(e) => {
                if warn.allow() {
                    log::warn!(
                        "{tag} couldn't work out an event's partition key (the empty key is used): {e}"
                    );
                }
                crate::modules::slots::text_key(String::new())
            }
        }),
        #[cfg(feature = "mapping-lua")]
        KeySource::Lua(script) => {
            let value = flwrs_types::value::Value::from_payload(payload);
            Some(match script.key(&value, Some(meta)) {
                Ok(key) => key,
                Err(e) => {
                    if warn.allow() {
                        log::warn!(
                            "{tag} couldn't work out an event's partition key (the empty key is used): {e}"
                        );
                    }
                    crate::modules::slots::text_key(String::new())
                }
            })
        }
    }
}

struct Router {
    tag: String,
    node_id: String,
    plugin_id: String,
    /// The scene's catch nodes: mapping errors, drops, plugin errors.
    catchers: Catchers,
    is_source: bool,
    routes: watch::Receiver<Arc<Routes>>,
    dropped_hops: Arc<AtomicU64>,
    mapping_errors: Arc<AtomicU64>,
    emitted: Arc<AtomicU64>,
    emitted_bytes: Arc<AtomicU64>,
    outputs: mpsc::Receiver<NodeOutput>,
    /// Events injected as this node's.
    injects: mpsc::Receiver<Injected>,
    /// A tunnel source's events, from its relay.
    relays: Option<mpsc::Receiver<Relayed>>,
    injected: Arc<AtomicU64>,
    /// The node's own connection: ACK / NACK and credit for its events.
    producer: LinkSender,
    /// The node's own deliverer (sinks, transforms): its acks go there, after
    /// the events the plugin sent before them have been routed.
    acks: Option<mpsc::UnboundedSender<AckMsg>>,
    tracer: Arc<NodeTracer>,
}

/// Events routed to durable queues whose commit (and the producer's ack)
/// is still outstanding.
type Commits = Vec<JoinHandle<()>>;

/// Transform inputs one of whose outputs wasn't stored (a failed commit,
/// another host refusing it): their acks become retryable NACKs, so the
/// input is delivered again and its outputs made again (at least once).
type Unstored = Arc<parking_lot::Mutex<Vec<(u64, u64, String)>>>;

/// A consumer's answer to events the hub delivered.
#[derive(Debug)]
pub(super) enum AckMsg {
    Acked {
        conn_id: u64,
        up_to: u64,
        seqs: Vec<u64>,
    },
    Nacked {
        conn_id: u64,
        seq: u64,
        reason: String,
        retry: bool,
    },
}

struct RouteLogs {
    hops: RateLimit,
    drops: RateLimit,
    oversized: RateLimit,
    mapping: RateLimit,
    /// Partition keys that couldn't be worked out (templates, Lua).
    #[cfg_attr(
        not(any(feature = "mapping-template", feature = "mapping-lua")),
        allow(dead_code, reason = "only template and Lua keys fail")
    )]
    key: RateLimit,
}

/// Handles one node's plugin output in order: routes its events along the
/// out-edges (filling in the event metadata: the hub is its authority) and
/// answers the producer; passes its acks on to its deliverer.
async fn route(mut r: Router) {
    let logs = RouteLogs {
        hops: RateLimit::new(DROP_LOG_INTERVAL),
        drops: RateLimit::new(DROP_LOG_INTERVAL),
        oversized: RateLimit::new(DROP_LOG_INTERVAL),
        mapping: RateLimit::new(DROP_LOG_INTERVAL),
        key: RateLimit::new(DROP_LOG_INTERVAL),
    };
    let mut commits: Commits = vec![];
    let unstored: Unstored = Arc::default();
    loop {
        // Ends with the plugin's output (the node stopped); injects come in
        // between its events.
        let output = tokio::select! {
            output = r.outputs.recv() => match output {
                Some(output) => output,
                None => break,
            },
            Some(relayed) = recv_relayed(&mut r.relays) => {
                commits.retain(|c| !c.is_finished());
                r.emitted.fetch_add(1, Ordering::Relaxed);
                r.emitted_bytes.fetch_add(relayed.size as u64, Ordering::Relaxed);
                let routing = route_event(&r, &logs, relayed.event, relayed.size, false).await;
                commits.push(tokio::spawn(async move {
                    // Dropped by a target's policy or over the hop limit is
                    // still done with; only a failed store (here or on
                    // another host) is tried again.
                    let (_, stored) = routing.settle().await;
                    let _ = relayed.done.send(stored);
                }));
                continue;
            }
            Some(injected) = r.injects.recv() => {
                commits.retain(|c| !c.is_finished());
                r.injected.fetch_add(1, Ordering::Relaxed);
                let routing = route_event(&r, &logs, injected.event, injected.size, true).await;
                commits.push(tokio::spawn(report_injected(routing, injected.report)));
                continue;
            }
        };
        commits.retain(|c| !c.is_finished());
        let ack = match output.item {
            Output::Event {
                conn_id,
                seq,
                event,
                size,
                input_seq,
            } => {
                r.emitted.fetch_add(1, Ordering::Relaxed);
                r.emitted_bytes.fetch_add(size as u64, Ordering::Relaxed);
                let routing = route_event(&r, &logs, event, size, true).await;
                if routing.settled() {
                    r.producer.routed(conn_id, seq, routing.outcome).await;
                } else {
                    // Stored only once committed (or another host has it);
                    // the next event needn't wait.
                    let producer = r.producer.clone();
                    let unstored = unstored.clone();
                    commits.push(tokio::spawn(async move {
                        let (outcome, stored) = routing.settle().await;
                        if !stored && input_seq > 0 {
                            let reason = match &outcome {
                                Routed::Rejected { reason, .. } => reason.clone(),
                                Routed::Accepted => "an output wasn't stored".into(),
                            };
                            unstored.lock().push((conn_id, input_seq, reason));
                        }
                        producer.routed(conn_id, seq, outcome).await;
                    }));
                }
                continue;
            }
            Output::PluginError { message, details } => {
                if r.catchers.wants(FailureKind::PluginError, &r.node_id) {
                    let mut failure =
                        Failure::new(FailureKind::PluginError, &r.node_id, &r.plugin_id, message);
                    failure.details = crate::modules::catch::details_json(&details);
                    r.catchers.report(failure);
                }
                continue;
            }
            Output::Acked {
                conn_id,
                up_to,
                seqs,
            } => AckMsg::Acked {
                conn_id,
                up_to,
                seqs,
            },
            Output::Nacked {
                conn_id,
                seq,
                reason,
                retry,
            } => AckMsg::Nacked {
                conn_id,
                seq,
                reason,
                retry,
            },
        };
        // A transform's ack of an input takes effect only once the outputs
        // it sent before it are stored (a crash in between can't lose them).
        for commit in commits.drain(..) {
            let _ = commit.await;
        }
        if let Some(acks) = &r.acks {
            // Inputs whose outputs didn't all get stored go back first; the
            // ack then finds them no longer in flight.
            for (conn_id, seq, reason) in unstored.lock().drain(..) {
                let _ = acks.send(AckMsg::Nacked {
                    conn_id,
                    seq,
                    reason: format!("an output wasn't stored: {reason}"),
                    retry: true,
                });
            }
            let _ = acks.send(ack);
        }
    }
}

/// The next event from a tunnel source's relay; never, for other nodes.
async fn recv_relayed(relays: &mut Option<mpsc::Receiver<Relayed>>) -> Option<Relayed> {
    match relays {
        Some(relays) => relays.recv().await,
        None => std::future::pending().await,
    }
}

/// Routes one event; returns what to tell the producer, and the commits of
/// durable targets to wait for first. `owned`: a blob event's blob is the
/// router's to hand on or delete (a producer's; not a relayed event's, which
/// its own queue entry or log keeps).
async fn route_event(
    r: &Router,
    logs: &RouteLogs,
    event: DataEvent,
    size: usize,
    owned: bool,
) -> Routing {
    // One table per event: the one in effect now (a reload swaps it).
    let routes = r.routes.borrow().clone();
    // A transform's output carries its input's metadata (attached by the hub).
    // A source's (and a new trace's) slot may be named by its plugin
    // (SLOTS): the hub turns it into the key's hash; and its trace by the
    // plugin's caller (`traceparent`): it has no hops yet.
    let mut meta = event.metadata.clone().unwrap_or_default();
    let mut root = None;
    if r.is_source || meta.trace_id.is_empty() || meta.hops == 0 {
        // A new trace: from a source, or a transform output without an input.
        if meta.trace_id.is_empty() {
            let id = Ulid::generate();
            meta.trace_id = id.to_string();
            meta.sampled = traces::sample(routes.trace_rate, id);
        } else {
            meta.sampled &= routes.trace_rate > 0.0;
        }
        meta.origin_node_id = r.node_id.clone();
        meta.create_time = Some(now());
        meta.hops = 0;
        root = r.tracer.start(&mut meta, size);
    } else {
        r.tracer.hand_on(&mut meta);
    }
    meta.hops = meta.hops.saturating_add(1);
    if meta.hops > routes.max_hops {
        r.dropped_hops.fetch_add(1, Ordering::Relaxed);
        if logs.hops.allow() {
            log::error!(
                "{} dropped an event of trace {} after {} hops (max_hops = {})",
                r.tag,
                meta.trace_id,
                meta.hops - 1,
                routes.max_hops
            );
        }
        if r.catchers.wants(FailureKind::Dropped, &r.node_id) {
            let mut failure = Failure::new(
                FailureKind::Dropped,
                &r.node_id,
                &r.plugin_id,
                format!("over the hop limit ({})", routes.max_hops),
            );
            failure.event = Some(DataEvent {
                metadata: Some(meta.clone()),
                ..event.clone()
            });
            failure.continue_trace = false; // it would be over the limit too
            r.catchers.report(failure);
        }
        let reason = format!("over the hop limit ({})", routes.max_hops);
        r.tracer.failed(&meta, "drop", "", &reason);
        let outcome = Routed::Rejected {
            reason,
            retry: false,
        };
        return Routing {
            root,
            outcome,
            tickets: vec![],
            remote: None,
            counts: RouteCounts::default(),
        };
    }
    // Decoded only if an edge maps it, or its key is read. A blob event's
    // payload is fetched first, if anything needs it.
    let mut decoded: Option<Result<PluginPayload, String>> = None;
    if event.blob
        && ((meta.partition_hash.is_none()
            && !matches!(*routes.key, crate::modules::slots::KeySource::None))
            || routes
                .targets
                .iter()
                .any(|t| t.mapping.is_some() || t.key.is_some()))
    {
        let mut step = r.tracer.step(&meta, SpanKind::Client, "read blob");
        let payload = event.payload_of().await;
        if let (Some(step), Err(e)) = (&mut step, &payload) {
            step.error = Some(e.clone());
        }
        decoded = Some(payload);
    }
    // Whether the input's blob went to a target (else it's deleted after).
    let mut blob_taken = !(event.blob && owned);
    // A partitioned scene: the event's slot, from its trace's key or its
    // producer's; one another host runs is forwarded there.
    let mut forward_to: Option<u32> = None;
    // A new trace's key, from its producer's (a partitioned scene's
    // slots, a cool scene's keyed nodes).
    if meta.partition_hash.is_none()
        && !matches!(*routes.key, crate::modules::slots::KeySource::None)
    {
        let input = decoded.get_or_insert_with(|| event.payload().map_err(|e| e.to_string()));
        if let Ok(payload) = input
            && let Some(key) = key_of(&routes.key, payload, &meta, &r.tag, &logs.key)
        {
            meta.partition_key = key.bytes;
            meta.partition_hash = Some(key.hash);
        }
    }
    if let Some(p) = &routes.partition
        && let Some(hash) = meta.partition_hash
    {
        let slot = p.scene.slot(hash);
        if p.scene.holds(slot) {
            p.scene.count(slot, size);
        } else {
            forward_to = Some(slot);
        }
    }
    let mut parts: Vec<Part> = vec![];
    let (mut accepted, mut dropped, mut failed, mut filtered) = (0usize, 0usize, 0usize, 0usize);
    // Targets that had an event with its key before (they count as accepted).
    let mut duplicates = 0usize;
    // Drops for size: the event would never fit there, so it's not sent again.
    let mut dropped_for_size = 0usize;
    let mut tickets = vec![];
    for target in &routes.targets {
        // A keyed node's own key, read from what it gets (as mapped).
        let mut rekeyed: Option<crate::modules::slots::Key> = None;
        let (body, size) = match &target.mapping {
            None => {
                if let Some(k) = &target.key {
                    let input =
                        decoded.get_or_insert_with(|| event.payload().map_err(|e| e.to_string()));
                    if let Ok(payload) = input {
                        rekeyed = key_of(k, payload, &meta, &r.tag, &logs.key);
                    }
                }
                if event.blob && blob_taken {
                    // The blob went to another target already (or isn't
                    // ours): this one gets a copy of its own.
                    let _step = r.tracer.step(&meta, SpanKind::Client, "copy blob");
                    match crate::modules::blobs::own_copy(&event).await {
                        Ok(copy) => {
                            let n = copy.size();
                            (copy.body, n)
                        }
                        Err(err) => {
                            failed += 1;
                            r.tracer.failed(
                                &meta,
                                "drop",
                                &target.node_id,
                                &format!("its blob couldn't be copied: {err}"),
                            );
                            if logs.mapping.allow() {
                                log::warn!(
                                    "{} couldn't copy a blob event for node {}, skipped: {err}",
                                    r.tag,
                                    target.node_id
                                );
                            }
                            continue;
                        }
                    }
                } else {
                    blob_taken = true;
                    (event.body.clone(), size)
                }
            }
            Some(mapping) => {
                let mut step = r.tracer.step(&meta, SpanKind::Internal, "map");
                if let Some(step) = &mut step {
                    step.set("target.node.id", Attr::Text(target.node_id.clone()));
                }
                let input =
                    decoded.get_or_insert_with(|| event.payload().map_err(|e| e.to_string()));
                let mapped = match input {
                    // References to turn into bytes (or back) need a
                    // blocking thread, where the store can be waited on. Few
                    // events have any (a schema only says they may), and the
                    // detour costs more than most mappings: tried here first.
                    Ok(input) if mapping.uses_blobs() => {
                        let probe = crate::modules::blobs::NoIo::default();
                        let tried = mapping.apply_with_blobs(input, Some(&meta), &probe);
                        match crate::modules::blobs::BlockingIo::new() {
                            _ if !probe.asked() => tried,
                            Some(io) => {
                                let (mapping, input, meta) =
                                    (mapping.clone(), input.clone(), meta.clone());
                                tokio::task::spawn_blocking(move || {
                                    mapping.apply_with_blobs(&input, Some(&meta), &io)
                                })
                                .await
                                .unwrap_or_else(|e| Err(format!("the mapping failed: {e}")))
                            }
                            None => mapping.apply(input, Some(&meta)),
                        }
                    }
                    Ok(input) => mapping.apply(input, Some(&meta)).map_err(|e| e.to_string()),
                    Err(err) => Err(format!("undecodable event: {err}")),
                };
                match mapped {
                    // Mapped payloads are re-measured for the queue's limits.
                    Ok(Some(mapped)) => {
                        if let Some(k) = &target.key {
                            rekeyed = key_of(k, &mapped, &meta, &r.tag, &logs.key);
                        }
                        let mapped = DataEvent::from_payload(mapped);
                        let size = mapped.size();
                        (mapped.body, size)
                    }
                    Ok(None) => {
                        if let Some(step) = &mut step {
                            step.set("filtered", Attr::Bool(true));
                        }
                        accepted += 1; // filtered out on this edge
                        filtered += 1;
                        continue;
                    }
                    Err(err) => {
                        failed += 1;
                        r.mapping_errors.fetch_add(1, Ordering::Relaxed);
                        if let Some(step) = &mut step {
                            step.error = Some(err.clone());
                        }
                        if r.catchers.wants(FailureKind::MappingError, &r.node_id) {
                            let mut failure = Failure::new(
                                FailureKind::MappingError,
                                &r.node_id,
                                &r.plugin_id,
                                err.clone(),
                            );
                            failure.edge_id = Some(target.edge_id.clone());
                            failure.target_node_id = Some(target.node_id.clone());
                            failure.event = Some(DataEvent {
                                metadata: Some(meta.clone()),
                                ..event.clone()
                            });
                            r.catchers.report(failure);
                        }
                        if logs.mapping.allow() {
                            log::warn!(
                                "{} edge {}: couldn't map an event for node {}, skipped: {err}",
                                r.tag,
                                target.edge_id,
                                target.node_id
                            );
                        }
                        continue;
                    }
                }
            }
        };
        let mut metadata = EventMetadata {
            event_id: Ulid::generate().to_string(),
            ..meta.clone()
        };
        if let Some(key) = rekeyed {
            metadata.partition_key = key.bytes;
            metadata.partition_hash = Some(key.hash);
        }
        let event = DataEvent {
            body,
            metadata: Some(metadata),
            attempt: 1,
            blob: event.blob && target.mapping.is_none(),
        };
        if forward_to.is_some() {
            accepted += 1;
            parts.push(Part {
                node_id: target.node_id.clone(),
                event,
                size,
                edge_id: target.edge_id.clone(),
                from_node: r.node_id.clone(),
                from_plugin: r.plugin_id.clone(),
            });
            continue;
        }
        // Kept for a catch node, if one would take the drop.
        let kept = r
            .catchers
            .wants(FailureKind::Dropped, &r.node_id)
            .then(|| event.clone());
        let twin = r
            .catchers
            .wants(FailureKind::Duplicate, &r.node_id)
            .then(|| event.clone());
        let (pushed, stored) = target.queue.push_stored(event, size).await;
        tickets.extend(stored);
        match pushed {
            Pushed::Queued => accepted += 1,
            Pushed::Duplicate => {
                accepted += 1;
                duplicates += 1;
                r.tracer.failed(
                    &meta,
                    "drop",
                    &target.node_id,
                    "a duplicate (runtime.dedup)",
                );
                if let Some(event) = twin {
                    r.catchers.report(Failure::duplicate(
                        &r.node_id,
                        &r.plugin_id,
                        &target.edge_id,
                        &target.node_id,
                        event,
                    ));
                }
            }
            Pushed::Dropped(reason) => {
                dropped += 1;
                dropped_for_size += usize::from(reason.is_size());
                r.tracer
                    .failed(&meta, "drop", &target.node_id, &format!("{reason:?}"));
                if reason != DropReason::Closed
                    && let Some(event) = kept
                {
                    let mut failure = Failure::new(
                        FailureKind::Dropped,
                        &r.node_id,
                        &r.plugin_id,
                        format!("dropped for node {}: {reason:?}", target.node_id),
                    );
                    failure.edge_id = Some(target.edge_id.clone());
                    failure.target_node_id = Some(target.node_id.clone());
                    failure.event = Some(event);
                    r.catchers.report(failure);
                }
                if reason == DropReason::TooLargeForStore {
                    if logs.oversized.allow() {
                        log::warn!(
                            "{} dropped an event of {} bytes for node {}: larger than its queue's store takes (a broker's message limit)",
                            r.tag,
                            size,
                            target.node_id
                        );
                    }
                } else if reason == DropReason::Oversized {
                    if logs.oversized.allow() {
                        log::warn!(
                            "{} dropped an event of {} bytes for node {}: larger than the hub's memory limit ([hub] max_inflight_bytes)",
                            r.tag,
                            size,
                            target.node_id
                        );
                    }
                } else if reason != DropReason::Closed && logs.drops.allow() {
                    log::warn!(
                        "{} dropped an event for node {}: {reason:?}",
                        r.tag,
                        target.node_id
                    );
                }
            }
        }
    }
    if !blob_taken {
        // No target took the producer's blob as it is (mapped, filtered).
        crate::modules::blobs::release(&event);
    }
    let outcome = if dropped > 0 {
        Routed::Rejected {
            reason: format!("dropped by {dropped} of {} targets", routes.targets.len()),
            retry: dropped_for_size < dropped,
        }
    } else if failed > 0 && accepted == 0 {
        Routed::Rejected {
            reason: "no out-edge's mapping could map it".into(),
            retry: false,
        }
    } else {
        Routed::Accepted
    };
    if let (Some(root), Routed::Rejected { reason, .. }) = (&mut root, &outcome) {
        root.error = Some(reason.clone());
    }
    let counts = RouteCounts {
        targets: routes.targets.len(),
        queued: accepted - filtered - duplicates,
        filtered,
        duplicates,
        dropped,
        mapping_errors: failed,
    };
    let remote = match (forward_to, &routes.partition) {
        (Some(slot), Some(p)) if !parts.is_empty() => {
            let mut step = r.tracer.step(&meta, SpanKind::Client, "forward");
            if let Some(step) = &mut step {
                step.set("slot", Attr::Int(slot.into()));
            }
            Some((p.scene.forward(slot, parts), step))
        }
        _ => None,
    };
    Routing {
        root,
        outcome,
        tickets,
        remote,
        counts,
    }
}

/// How routing one event went: what to tell its producer, unless durable
/// targets' commits or another host's answer say otherwise.
struct Routing {
    /// A new trace's first span: it ends with the routing.
    root: Option<traces::Step>,
    outcome: Routed,
    tickets: Vec<Stored>,
    /// Forwarded to the host of its slot: that host's answer.
    remote: Option<(
        oneshot::Receiver<super::partition::Answer>,
        Option<traces::Step>,
    )>,
    counts: RouteCounts,
}

impl Routing {
    /// Nothing to wait for.
    fn settled(&self) -> bool {
        self.tickets.is_empty() && self.remote.is_none()
    }

    /// The answer once every durable target has committed and another
    /// host (if any) has answered; and whether it's stored.
    async fn settle(mut self) -> (Routed, bool) {
        let mut root = self.root.take();
        let (outcome, stored) = self.settle_outcome().await;
        if let (Some(root), Routed::Rejected { reason, .. }) = (&mut root, &outcome) {
            root.error = Some(reason.clone());
        }
        (outcome, stored)
    }

    async fn settle_outcome(self) -> (Routed, bool) {
        let mut stored = true;
        for ticket in self.tickets {
            stored &= ticket.wait().await;
        }
        if !stored {
            let retry = Routed::Rejected {
                reason: "couldn't store it".into(),
                retry: true,
            };
            return (retry, false);
        }
        match self.remote {
            None => (self.outcome, true),
            Some((remote, mut step)) => match remote.await {
                Ok(answer) => match answer.outcome() {
                    (Routed::Accepted, stored) => (self.outcome, stored),
                    (Routed::Rejected { reason, retry }, stored) => {
                        if let Some(step) = &mut step {
                            step.error = Some(reason.clone());
                        }
                        (Routed::Rejected { reason, retry }, stored)
                    }
                },
                Err(_) => (
                    Routed::Rejected {
                        reason: "the scene stopped before another host took it".into(),
                        retry: true,
                    },
                    false,
                ),
            },
        }
    }
}

/// Tells an inject's sender how routing went, once durable targets have
/// stored it.
async fn report_injected(routing: Routing, report: Option<oneshot::Sender<InjectReport>>) {
    let counts = routing.counts;
    let (_, stored) = routing.settle().await;
    if let Some(report) = report {
        let _ = report.send(InjectReport {
            payload: serde_json::Value::Null,
            targets: counts.targets,
            queued: counts.queued,
            filtered: counts.filtered,
            duplicates: counts.duplicates,
            dropped: counts.dropped,
            mapping_errors: counts.mapping_errors,
            stored,
        });
    }
}

struct Deliverer {
    tag: String,
    node_id: String,
    plugin_id: String,
    /// The scene's catch nodes: dead letters.
    catchers: Catchers,
    queue: Arc<NodeQueue>,
    sender: LinkSender,
    status: watch::Receiver<NodeStatus>,
    acks: mpsc::UnboundedReceiver<AckMsg>,
    delivery: DeliverySpec,
    stop: CancellationToken,
}

/// Events handed to the plugin and not acked yet, on one connection.
struct InFlight {
    conn: Option<(u64, Negotiated)>,
    /// By seq on that connection.
    items: BTreeMap<u64, Queued>,
}

/// Hands a node's queued events to its plugin, waiting while it isn't
/// running. With ACKS, keeps each event until the plugin acks it (at most
/// `max_unacked` at a time, and while under `max_unacked_bytes` if it has
/// one: the event that goes past it is the last until acks come), and
/// redelivers it after a disconnect or a NACK with retry; without, an event
/// counts as delivered once sent.
async fn deliver(mut d: Deliverer) {
    let dead_log = RateLimit::new(DROP_LOG_INTERVAL);
    let mut flight = InFlight {
        conn: None,
        items: BTreeMap::new(),
    };
    let mut paused_until: Option<Instant> = None;
    loop {
        // A new connection (or none): what was in flight comes back first.
        let current = d.sender.connection();
        if current.map(|c| c.0) != flight.conn.map(|c| c.0) {
            requeue_all(&d, &mut flight, &dead_log);
            flight.conn = current;
        }
        let running = d.status.borrow().state == NodeState::Running && flight.conn.is_some();
        let window = match flight.conn {
            Some((_, n)) if n.acks => {
                flight.items.len() < n.max_unacked.max(1) as usize
                    && (n.max_unacked_bytes == 0
                        || (flight.items.values().map(|i| i.size as u64).sum::<u64>())
                            < n.max_unacked_bytes)
            }
            _ => true,
        };
        let paused = paused_until.is_some_and(|t| Instant::now() < t);
        let can_send = running && window && !paused;
        let resume = async {
            match paused_until {
                Some(t) => tokio::time::sleep_until(t.into()).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = d.stop.cancelled() => {
                requeue_all(&d, &mut flight, &dead_log);
                return;
            }
            Some(ack) = d.acks.recv() => {
                handle_ack(&d, &mut flight, ack, &mut paused_until, &dead_log);
            }
            changed = d.status.changed() => if changed.is_err() {
                return; // the node is gone
            },
            _ = resume, if paused => paused_until = None,
            item = d.queue.pop(), if can_send => {
                let Some(item) = item else {
                    return; // closed
                };
                send(&mut d, &mut flight, item, &dead_log).await;
            }
        }
        d.queue.set_in_flight(flight.items.len());
    }
}

async fn send(d: &mut Deliverer, flight: &mut InFlight, mut item: Queued, dead_log: &RateLimit) {
    match d.sender.send_event(&item.event).await {
        Ok((conn_id, seq)) => {
            d.queue.trace_sent(&mut item);
            if flight.conn.map(|c| c.0) != Some(conn_id) {
                // It reconnected meanwhile: what was in flight on the old
                // connection goes back first (behind this one, sadly).
                requeue_all(d, flight, dead_log);
                flight.conn = d.sender.connection().filter(|c| c.0 == conn_id);
            }
            match flight.conn {
                Some((_, n)) if n.acks => {
                    flight.items.insert(seq, item);
                }
                _ => d.queue.delivered(item),
            }
        }
        Err(HubError::NotConnected) => {
            // It went away meanwhile: keep the event, wait for a change.
            d.queue.requeue(item);
            let _ = tokio::time::timeout(Duration::from_millis(100), d.status.changed()).await;
        }
        // It can never go to this plugin (a blob event, a plugin without
        // BLOB_REF): a dead letter at once.
        Err(err) => {
            if dead_log.allow() {
                log::warn!("{} couldn't deliver an event: {err}", d.tag);
            }
            item.undeliverable(&err.to_string());
            report_dead_letter(d, &item, err.to_string());
            d.queue.dead_letter(item);
        }
    }
}

fn handle_ack(
    d: &Deliverer,
    flight: &mut InFlight,
    ack: AckMsg,
    paused_until: &mut Option<Instant>,
    dead_log: &RateLimit,
) {
    let current = flight.conn.map(|c| c.0);
    match ack {
        AckMsg::Acked {
            conn_id,
            up_to,
            seqs,
        } if Some(conn_id) == current => {
            let rest = flight.items.split_off(&(up_to + 1));
            let done = std::mem::replace(&mut flight.items, rest);
            for (_, item) in done {
                d.queue.delivered(item);
            }
            for seq in seqs {
                if let Some(item) = flight.items.remove(&seq) {
                    d.queue.delivered(item);
                }
            }
        }
        AckMsg::Nacked {
            conn_id,
            seq,
            reason,
            retry,
        } if Some(conn_id) == current => {
            let Some(mut item) = flight.items.remove(&seq) else {
                return;
            };
            d.queue.count_nacked();
            d.queue.trace_answered(&mut item, Some(&reason));
            if retry && item.event.attempt < d.delivery.max_attempts {
                item.event.attempt += 1;
                d.queue.count_redelivered();
                d.queue.requeue(item);
                *paused_until = Some(Instant::now() + d.delivery.retry_delay);
            } else {
                if dead_log.allow() {
                    log::warn!(
                        "{} gave up on an event after {} attempts: {reason}",
                        d.tag,
                        item.event.attempt
                    );
                }
                report_dead_letter(d, &item, format!("refused: {reason}"));
                d.queue.dead_letter(item);
            }
        }
        // About an earlier connection: its events were requeued already.
        _ => {}
    }
}

/// Puts every in-flight event back at the front of the queue, in order, for
/// redelivery (or dead-letters it if it's out of attempts).
fn requeue_all(d: &Deliverer, flight: &mut InFlight, dead_log: &RateLimit) {
    for (_, mut item) in std::mem::take(&mut flight.items).into_iter().rev() {
        d.queue
            .trace_answered(&mut item, Some("the connection ended"));
        if item.event.attempt >= d.delivery.max_attempts {
            if dead_log.allow() {
                log::warn!(
                    "{} gave up on an event after {} attempts (connection lost each time)",
                    d.tag,
                    item.event.attempt
                );
            }
            report_dead_letter(
                d,
                &item,
                format!("connection lost on each of {} attempts", item.event.attempt),
            );
            d.queue.dead_letter(item);
            continue;
        }
        item.event.attempt += 1;
        d.queue.count_redelivered();
        d.queue.requeue(item);
    }
    d.queue.set_in_flight(0);
}

/// A dead letter, to the scene's catch nodes.
fn report_dead_letter(d: &Deliverer, item: &Queued, message: String) {
    if d.catchers.wants(FailureKind::DeadLetter, &d.node_id) {
        let mut failure = Failure::new(FailureKind::DeadLetter, &d.node_id, &d.plugin_id, message);
        failure.event = Some(item.event.clone());
        d.catchers.report(failure);
    }
}

pub(crate) fn now() -> pbjson_types::Timestamp {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    pbjson_types::Timestamp {
        seconds: i64::try_from(since.as_secs()).unwrap_or(i64::MAX),
        nanos: i32::try_from(since.subsec_nanos()).unwrap_or(0),
    }
}
