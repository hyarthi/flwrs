//! A director snapshot as a flat list of samples: what every telemetry sink
//! writes, whatever its format.

// Used by the sinks; a build with neither has nothing to write.
#![cfg_attr(
    not(any(feature = "otel", feature = "telemetry-file")),
    allow(dead_code)
)]

use crate::modules::director::handle::{SceneState, StatsSnapshot};
use crate::modules::supervisor::NodeState;
use std::time::SystemTime;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Only goes up (it restarts at zero when a scene restarts).
    Counter,
    /// Any value at the time of the sample.
    Gauge,
}

/// What a sample measures. Names follow OpenTelemetry's conventions
/// (dot-separated, unit in `unit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Metric {
    pub name: &'static str,
    pub kind: Kind,
    /// UCUM-style unit: `{event}`, `By`, `ms`, `1`.
    pub unit: &'static str,
    pub description: &'static str,
    /// Its values have fractions: sinks with typed numbers write them all as
    /// floats (a series must keep one type), the others' as integers.
    pub float: bool,
}

macro_rules! metrics {
    ($($id:ident = $name:literal, $kind:ident $($float:ident)?, $unit:literal, $desc:literal;)*) => {
        $(pub(crate) const $id: Metric = Metric {
            name: $name,
            kind: Kind::$kind,
            unit: $unit,
            description: $desc,
            float: false $(|| matches!(stringify!($float).as_bytes(), b"float"))?,
        };)*
        /// Every metric, for sinks that declare them up front (and tests).
        #[cfg_attr(not(test), allow(dead_code))]
        pub(crate) const ALL: &[Metric] = &[$($id),*];
    };
}

metrics! {
    NODE_EMITTED = "flwrs.node.events.emitted", Counter, "{event}", "Events the node's plugin produced";
    NODE_RECEIVED = "flwrs.node.events.received", Counter, "{event}", "Events delivered to the node's plugin";
    NODE_EMITTED_BYTES = "flwrs.node.bytes.emitted", Counter, "By", "Bytes of the events the node's plugin produced (encoded event bodies)";
    NODE_RECEIVED_BYTES = "flwrs.node.bytes.received", Counter, "By", "Bytes of the events delivered to the node's plugin";
    NODE_DROPPED = "flwrs.node.events.dropped", Counter, "{event}", "Events for the node that were dropped (all reasons)";
    NODE_MAPPING_ERRORS = "flwrs.node.mapping.errors", Counter, "{event}", "The node's events that an out-edge's mapping couldn't map";
    NODE_RESTARTS = "flwrs.node.restarts", Counter, "{restart}", "Relaunches of the node's plugin";
    NODE_DEDUPLICATED = "flwrs.node.events.deduplicated", Counter, "{event}", "Events not queued for the node because it had their idempotency key before (runtime.dedup)";
    NODE_INJECTED = "flwrs.node.events.injected", Counter, "{event}", "Events injected as the node's (from the API or its repeating presets)";
    NODE_CPU = "flwrs.node.process.cpu", Gauge float, "1", "CPU of the node's plugin process tree, in cores' worth (local nodes)";
    NODE_MEMORY = "flwrs.node.process.memory", Gauge, "By", "Resident memory of the node's plugin process tree (local nodes)";
    SERVER_CPU = "flwrs.server.process.cpu", Gauge float, "1", "CPU of the server process itself, in cores' worth";
    SERVER_MEMORY = "flwrs.server.process.memory", Gauge, "By", "Resident memory of the server process itself";
    NODE_UP = "flwrs.node.up", Gauge, "1", "1 if the node's plugin is connected and accepted, else 0";
    QUEUE_DEPTH = "flwrs.node.queue.depth", Gauge, "{event}", "Events in the node's inbound queue (memory and disk)";
    QUEUE_BYTES = "flwrs.node.queue.size", Gauge, "By", "Bytes in the node's inbound queue (memory and disk)";
    QUEUE_BLOCKED = "flwrs.node.queue.blocked_time", Counter, "ms", "Time producers waited for room in the node's queue";
    QUEUE_SPILLED = "flwrs.node.queue.spilled", Counter, "{event}", "Events the node's queue wrote to disk";
    HEARTBEAT_RTT = "flwrs.node.heartbeat.rtt", Gauge float, "ms", "The latest round trip of the hub's PING to the node's plugin";
    HEARTBEAT_ANSWERED = "flwrs.node.heartbeat.answered", Counter, "{ping}", "The hub's pings the plugin answered with their nonce";
    HEARTBEAT_MISSED = "flwrs.node.heartbeat.missed", Counter, "{ping}", "The hub's pings not answered within three heartbeat intervals";
    HEARTBEAT_UNEXPECTED = "flwrs.node.heartbeat.unexpected", Counter, "{pong}", "PONGs with a nonce the hub wasn't waiting for";
    CONNECTIONS_ACCEPTED = "flwrs.node.connections.accepted", Counter, "{connection}", "The plugin's connections that passed the handshake";
    CONNECTIONS_REJECTED = "flwrs.node.connections.rejected", Counter, "{connection}", "Handshakes refused: declarations that don't match the node";
    CONNECTIONS_REPLACED = "flwrs.node.connections.replaced", Counter, "{connection}", "Connections closed for a newer one from the plugin";
    CONNECTIONS_CLOSED_BY_PLUGIN = "flwrs.node.connections.lost.closed_by_plugin", Counter, "{connection}", "Connections the plugin closed without sending Exit";
    CONNECTIONS_TIMED_OUT = "flwrs.node.connections.lost.timed_out", Counter, "{connection}", "Connections closed after three heartbeat intervals of silence";
    CONNECTIONS_IO_ERRORS = "flwrs.node.connections.lost.io_errors", Counter, "{connection}", "Connections lost to a read or write error (e.g. a reset)";
    CONNECTIONS_VIOLATIONS = "flwrs.node.connections.lost.protocol_violations", Counter, "{connection}", "Connections closed for a protocol violation";
    SCENE_UP = "flwrs.scene.up", Gauge, "1", "1 if the scene is running, else 0";
    SCENE_SLOTS_HELD = "flwrs.scene.slots.held", Gauge, "{slot}", "A partitioned scene's slots this instance holds";
    SCENE_SLOTS_EVENTS = "flwrs.scene.slots.events", Counter, "{event}", "Events of the slots it holds routed here (by its producers, or forwarded here), since the scene started here";
    SCENE_SLOTS_BYTES = "flwrs.scene.slots.bytes", Counter, "By", "Bytes of those events";
    SCENE_SLOTS_QUEUED = "flwrs.scene.slots.queued", Gauge, "{event}", "Events of the slots it holds in the scene's queues here (scenes on several instances)";
    SCENE_SLOTS_FORWARDED = "flwrs.scene.slots.forwarded", Counter, "{event}", "Events sent to the instances holding their slots";
    SCENE_SLOTS_ARRIVED = "flwrs.scene.slots.arrived", Counter, "{event}", "Events other instances sent here, queued";
    SCENE_SLOTS_HANDOVERS = "flwrs.scene.slots.handovers", Counter, "{range}", "Slot ranges handed over to other instances";
    HUB_CONNECTIONS_OPEN = "flwrs.hub.connections.open", Gauge, "{connection}", "Plugin connections past the handshake";
    HUB_CONNECTIONS_PENDING = "flwrs.hub.connections.pending", Gauge, "{connection}", "Connections still in their handshake";
    HUB_CONNECTIONS_REFUSED_BUSY = "flwrs.hub.connections.refused_busy", Counter, "{connection}", "Connections closed at once: too many in their handshake";
    HUB_HANDSHAKES_FAILED = "flwrs.hub.handshakes.failed", Counter, "{handshake}", "Handshakes that failed before reaching a node (bad or late Initialize, TLS, unknown id, credentials)";
    HUB_QUEUED_MEMORY = "flwrs.hub.queued_memory.usage", Gauge, "By", "Bytes of the hub-wide queue budget in use";
    HUB_QUEUED_MEMORY_LIMIT = "flwrs.hub.queued_memory.limit", Gauge, "By", "The hub-wide queue budget";
    SPILL_MEMORY = "flwrs.spill.memory.usage", Gauge, "By", "Memory used by spilling queues";
    SPILL_DISK = "flwrs.spill.disk.usage", Gauge, "By", "Bytes in spool files";
    CLUSTER_UP = "flwrs.cluster.member.up", Gauge, "1", "1 if this instance is a cluster member in good standing (joined, the cluster database answers), else 0";
    CLUSTER_MEMBERS = "flwrs.cluster.members", Gauge, "{instance}", "Live cluster members this instance sees (itself included)";
    CLUSTER_ASSIGNER = "flwrs.cluster.assigner", Gauge, "1", "1 if this instance holds the assigner lease, else 0";
    CLUSTER_MEMBERSHIP_CHANGES = "flwrs.cluster.membership.changes", Counter, "{change}", "Changes to the set of live members this instance saw";
    CLUSTER_ASSIGNER_CHANGES = "flwrs.cluster.assigner.changes", Counter, "{change}", "Changes of the assigner lease's holder this instance saw";
    CLUSTER_RENEWAL_FAILURES = "flwrs.cluster.lease.renewal_failures", Counter, "{renewal}", "Lease renewals that failed or didn't answer in time";
    CLUSTER_LEASES_LOST = "flwrs.cluster.leases.lost", Counter, "{lease}", "Leases this instance lost (not renewed in time, refused, replaced)";
    CLUSTER_BACKBONE_ERRORS = "flwrs.cluster.backbone.errors", Counter, "{error}", "Calls to the cluster database that failed or didn't answer in time";
    CLUSTER_GOSSIP_REFUSED = "flwrs.cluster.gossip.refused", Counter, "{datagram}", "Datagrams on the internal channel not signed with the cluster's secret";
    CLUSTER_SCENES_OWNED = "flwrs.cluster.scenes.owned", Gauge, "{scene}", "Scenes this instance runs (holds the lease of, and is assigned)";
    CLUSTER_SCENES_TAKEN = "flwrs.cluster.scenes.taken", Counter, "{scene}", "Scenes that came to run on this instance (their lease taken)";
    CLUSTER_SCENES_RELEASED = "flwrs.cluster.scenes.released", Counter, "{scene}", "Scenes this instance let go of after stopping them";
    CLUSTER_HANDOVER = "flwrs.cluster.scenes.handover", Counter, "ms", "Time from a scene's assignment here to its lease taken (the previous owner stopping it), summed; divided by flwrs.cluster.scenes.taken, the average handover";
    CLUSTER_DRAIN_MOVES = "flwrs.cluster.scenes.drain_moves", Counter, "{scene}", "Scenes that left this instance by a drain-move (ingest stopped, queues emptied first)";
    CLUSTER_DRAIN_TIMEOUTS = "flwrs.cluster.scenes.drain_timeouts", Counter, "{scene}", "Drain-moves that ran out of time and moved on, losing the events still queued";
    CLUSTER_DRAIN_GAP = "flwrs.cluster.scenes.drain_gap", Counter, "ms", "Time drain-moves kept a scene's ingest stopped, summed; divided by flwrs.cluster.scenes.drain_moves, the average gap";
    CLUSTER_SCENES_UNPLACED = "flwrs.cluster.scenes.unplaced", Gauge, "{scene}", "Enabled scenes no live instance can run (reported by the assigner only)";
    CLUSTER_MOVES_FAILOVER = "flwrs.cluster.moves.failover", Counter, "{scene}", "Scenes this instance, as the assigner, moved because their instance died";
    CLUSTER_MOVES_DRAIN = "flwrs.cluster.moves.drain", Counter, "{scene}", "Scenes it moved because their instance was drained or stopped";
    CLUSTER_MOVES_REBALANCE = "flwrs.cluster.moves.rebalance", Counter, "{scene}", "Scenes it moved to even the load out (given-up moves included)";
    CLUSTER_MOVES_MANUAL = "flwrs.cluster.moves.manual", Counter, "{scene}", "Scenes it moved as an operator ordered";
    CLUSTER_MOVES_PIN = "flwrs.cluster.moves.pin", Counter, "{scene}", "Scenes it moved back to where they're pinned";
    CLUSTER_MOVES_UNFIT = "flwrs.cluster.moves.unfit", Counter, "{scene}", "Scenes it moved because their instance no longer met their needs";
    CLUSTER_MOVES_GIVEN_UP = "flwrs.cluster.moves.given_up", Counter, "{scene}", "Rebalancing moves it took back: the scene stayed where it was, its queues not emptied in time";
    CLUSTER_REPLICAS_ADDED = "flwrs.cluster.replicas.added", Counter, "{replica}", "Replicas autoscaling added to cool scenes' nodes, as their backlogs grew (counted by the assigner)";
    CLUSTER_REPLICAS_REMOVED = "flwrs.cluster.replicas.removed", Counter, "{replica}", "Replicas autoscaling took away from cool scenes' nodes, as their backlogs stayed low (counted by the assigner)";
    CLUSTER_IMBALANCE = "flwrs.cluster.imbalance", Gauge float, "1", "The load of the most loaded instance less that of the least loaded (reported by the assigner only)";
    CLUSTER_LOAD = "flwrs.cluster.load", Gauge float, "1", "This instance's load: the largest of its shares of capacity (1 = full)";
    CLUSTER_LOAD_CPU = "flwrs.cluster.load.cpu", Gauge float, "1", "CPU its scenes use, as a share of its capacity";
    CLUSTER_LOAD_MEMORY = "flwrs.cluster.load.memory", Gauge float, "1", "Memory its scenes use, as a share of its capacity";
    CLUSTER_LOAD_EVENTS = "flwrs.cluster.load.events", Gauge float, "1", "Events per second of its scenes, as a share of its capacity";
    CLUSTER_LOAD_BYTES = "flwrs.cluster.load.bytes", Gauge float, "1", "Event bytes per second of its scenes, as a share of its capacity";
    CLUSTER_LOAD_SCENES = "flwrs.cluster.load.scenes", Gauge float, "1", "Its scenes, as a share of max_scenes (when set)";
    CLUSTER_LOAD_NODES = "flwrs.cluster.load.nodes", Gauge float, "1", "Its scenes' nodes, as a share of max_nodes (when set)";
    CLUSTER_FENCED_STATE_COMMITS = "flwrs.cluster.state.fenced_commits", Counter, "{commit}", "Commits to nodes' state on the server refused here because another instance had taken the scene over";
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Sample {
    pub metric: Metric,
    /// `scene.id`, `node.id`, `plugin.id`, `plugin.version`, as they apply.
    pub labels: Vec<(&'static str, String)>,
    pub value: f64,
}

/// One collection: when, and every sample.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Samples {
    pub time: SystemTime,
    pub samples: Vec<Sample>,
}

pub(crate) fn from_snapshot(snapshot: &StatsSnapshot, time: SystemTime) -> Samples {
    let mut samples = vec![];
    let mut push_f64 = |metric: Metric, labels: Vec<(&'static str, String)>, value: f64| {
        samples.push(Sample {
            metric,
            labels,
            value,
        });
    };
    let mut rtts = vec![];
    let mut cpus = vec![];
    let mut shares = vec![];
    let mut push = |metric: Metric, labels: Vec<(&'static str, String)>, value: u64| {
        push_f64(metric, labels, value as f64);
    };
    let o = &snapshot.overview;
    push(HUB_QUEUED_MEMORY, vec![], o.queued_memory.used_bytes);
    push(HUB_QUEUED_MEMORY_LIMIT, vec![], o.queued_memory.limit_bytes);
    push(SPILL_MEMORY, vec![], o.spill_memory.used_bytes);
    push(SPILL_DISK, vec![], o.spill_disk.used_bytes);
    let hc = &o.hub_connections;
    push(HUB_CONNECTIONS_OPEN, vec![], hc.connected);
    push(HUB_CONNECTIONS_PENDING, vec![], hc.pending);
    push(HUB_CONNECTIONS_REFUSED_BUSY, vec![], hc.refused_busy);
    push(HUB_HANDSHAKES_FAILED, vec![], hc.failed_handshakes);
    if let Some(u) = o.process {
        cpus.push((SERVER_CPU, vec![], u.cpu_cores));
        push(SERVER_MEMORY, vec![], u.memory_bytes);
    }
    for (scene_id, status) in &snapshot.scenes {
        let scene = vec![("scene.id", scene_id.clone())];
        push(
            SCENE_UP,
            scene.clone(),
            // Waiting on a reload: the running nodes keep working.
            u64::from(
                status.state == SceneState::Running
                    || (status.state == SceneState::Waiting && !status.nodes.is_empty()),
            ),
        );
        if let Some(p) = &status.partition {
            let f = &p.figures;
            let held: u32 = f.held.iter().map(|h| h.range.len()).sum();
            push(SCENE_SLOTS_HELD, scene.clone(), u64::from(held));
            push(SCENE_SLOTS_EVENTS, scene.clone(), f.events.iter().sum());
            push(SCENE_SLOTS_BYTES, scene.clone(), f.bytes.iter().sum());
            push(SCENE_SLOTS_QUEUED, scene.clone(), f.queued.iter().sum());
            push(SCENE_SLOTS_FORWARDED, scene.clone(), p.forwarded);
            push(SCENE_SLOTS_ARRIVED, scene.clone(), p.arrived);
            push(SCENE_SLOTS_HANDOVERS, scene.clone(), p.handovers);
        }
        for node in &status.nodes {
            let labels = vec![
                ("scene.id", scene_id.clone()),
                ("node.id", node.node_id.clone()),
                ("plugin.id", node.plugin_id.clone()),
                ("plugin.version", node.plugin_version.clone()),
            ];
            let c = &node.counters;
            push(NODE_EMITTED, labels.clone(), c.emitted);
            push(NODE_RECEIVED, labels.clone(), c.received);
            push(NODE_EMITTED_BYTES, labels.clone(), c.emitted_bytes);
            push(NODE_RECEIVED_BYTES, labels.clone(), c.received_bytes);
            push(NODE_DROPPED, labels.clone(), c.dropped);
            push(NODE_MAPPING_ERRORS, labels.clone(), c.mapping_errors);
            push(NODE_RESTARTS, labels.clone(), c.restarts);
            push(NODE_DEDUPLICATED, labels.clone(), c.deduplicated);
            push(NODE_INJECTED, labels.clone(), c.injected);
            push(
                NODE_UP,
                labels.clone(),
                u64::from(node.status.state == NodeState::Running),
            );
            let h = &node.link.heartbeats;
            if let Some(rtt) = h.last_rtt_ms {
                rtts.push((labels.clone(), rtt));
            }
            if let Some(u) = node.usage {
                cpus.push((NODE_CPU, labels.clone(), u.cpu_cores));
                push(NODE_MEMORY, labels.clone(), u.memory_bytes);
            }
            push(HEARTBEAT_ANSWERED, labels.clone(), h.answered);
            push(HEARTBEAT_MISSED, labels.clone(), h.missed);
            push(HEARTBEAT_UNEXPECTED, labels.clone(), h.unexpected);
            let c = &node.link.connections;
            push(CONNECTIONS_ACCEPTED, labels.clone(), c.accepted);
            push(CONNECTIONS_REJECTED, labels.clone(), c.rejected);
            push(CONNECTIONS_REPLACED, labels.clone(), c.replaced);
            push(
                CONNECTIONS_CLOSED_BY_PLUGIN,
                labels.clone(),
                c.closed_by_plugin,
            );
            push(CONNECTIONS_TIMED_OUT, labels.clone(), c.timed_out);
            push(CONNECTIONS_IO_ERRORS, labels.clone(), c.io_errors);
            push(
                CONNECTIONS_VIOLATIONS,
                labels.clone(),
                c.protocol_violations,
            );
            if let Some(q) = &node.queue {
                push(QUEUE_DEPTH, labels.clone(), q.len as u64 + q.disk_len);
                push(QUEUE_BYTES, labels.clone(), q.bytes as u64 + q.disk_bytes);
                push(QUEUE_BLOCKED, labels.clone(), q.blocked_ms);
                if q.spill {
                    push(QUEUE_SPILLED, labels.clone(), q.spilled);
                }
            }
        }
    }
    if let Some(c) = &snapshot.cluster {
        push(CLUSTER_UP, vec![], u64::from(c.ready));
        push(CLUSTER_MEMBERS, vec![], c.members_alive);
        push(CLUSTER_ASSIGNER, vec![], u64::from(c.assigner));
        push(CLUSTER_MEMBERSHIP_CHANGES, vec![], c.membership_changes);
        push(CLUSTER_ASSIGNER_CHANGES, vec![], c.assigner_changes);
        push(CLUSTER_RENEWAL_FAILURES, vec![], c.renewal_failures);
        push(CLUSTER_LEASES_LOST, vec![], c.leases_lost);
        push(CLUSTER_BACKBONE_ERRORS, vec![], c.backbone_errors);
        push(CLUSTER_GOSSIP_REFUSED, vec![], c.gossip_refused);
        push(CLUSTER_SCENES_OWNED, vec![], c.scenes_owned);
        push(CLUSTER_SCENES_TAKEN, vec![], c.scenes_taken);
        push(CLUSTER_SCENES_RELEASED, vec![], c.scenes_released);
        push(CLUSTER_HANDOVER, vec![], c.handover_ms);
        push(CLUSTER_DRAIN_MOVES, vec![], c.drain_moves);
        push(CLUSTER_DRAIN_TIMEOUTS, vec![], c.drain_timeouts);
        push(CLUSTER_DRAIN_GAP, vec![], c.drain_ms);
        if let Some(unplaced) = c.scenes_unplaced {
            push(CLUSTER_SCENES_UNPLACED, vec![], unplaced);
        }
        push(CLUSTER_MOVES_FAILOVER, vec![], c.moves.failover);
        push(CLUSTER_MOVES_DRAIN, vec![], c.moves.drain);
        push(CLUSTER_MOVES_REBALANCE, vec![], c.moves.rebalance);
        push(CLUSTER_MOVES_MANUAL, vec![], c.moves.manual);
        push(CLUSTER_MOVES_PIN, vec![], c.moves.pin);
        push(CLUSTER_MOVES_UNFIT, vec![], c.moves.unfit);
        push(CLUSTER_MOVES_GIVEN_UP, vec![], c.moves_given_up);
        push(CLUSTER_REPLICAS_ADDED, vec![], c.replicas_added);
        push(CLUSTER_REPLICAS_REMOVED, vec![], c.replicas_removed);
        push(CLUSTER_FENCED_STATE_COMMITS, vec![], c.fenced_state_commits);
        let load = c.load.unwrap_or_default();
        shares.extend([
            (CLUSTER_IMBALANCE, c.imbalance),
            (CLUSTER_LOAD, c.load.map(|l| l.dominant)),
            (CLUSTER_LOAD_CPU, load.cpu),
            (CLUSTER_LOAD_MEMORY, load.memory),
            (CLUSTER_LOAD_EVENTS, load.events),
            (CLUSTER_LOAD_BYTES, load.bytes),
            (CLUSTER_LOAD_SCENES, load.scenes),
            (CLUSTER_LOAD_NODES, load.nodes),
        ]);
    }
    // Only nodes whose plugin answered a ping have a round trip.
    for (labels, rtt) in rtts {
        push_f64(HEARTBEAT_RTT, labels, rtt);
    }
    for (metric, labels, cores) in cpus {
        push_f64(metric, labels, cores);
    }
    // Only what's known.
    for (metric, share) in shares {
        if let Some(share) = share {
            push_f64(metric, vec![], share);
        }
    }
    Samples { time, samples }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::director::handle::{Overview, SceneStatus, Usage};
    use crate::modules::director::queue::QueueStats;
    use crate::modules::director::running::{NodeCounters, NodeReport};
    use crate::modules::hub::{ConnectionStats, HeartbeatStats, HubConnections, LinkReport};
    use crate::modules::supervisor::NodeStatus;

    #[test]
    fn metric_names_are_unique_and_documented() {
        let mut names: Vec<&str> = ALL.iter().map(|m| m.name).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), ALL.len());
        assert!(ALL.iter().all(|m| m.name.starts_with("flwrs.")
            && !m.unit.is_empty()
            && !m.description.is_empty()));
    }

    #[test]
    fn a_snapshot_becomes_labelled_samples() {
        let usage = |used| Usage {
            used_bytes: used,
            limit_bytes: 100,
        };
        let node = NodeReport {
            node_id: "n1".into(),
            plugin_id: "http-sink".into(),
            plugin_version: "0.0.1".into(),
            status: NodeStatus {
                state: NodeState::Running,
                launches: 3,
                failed_launches: 0,
                pid: Some(1),
                last_error: None,
            },
            counters: NodeCounters {
                emitted: 0,
                received: 7,
                dropped: 1,
                mapping_errors: 0,
                restarts: 2,
                injected: 0,
                deduplicated: 0,
                emitted_bytes: 0,
                received_bytes: 70,
            },
            queue: Some(QueueStats {
                len: 2,
                bytes: 20,
                disk_len: 3,
                disk_bytes: 30,
                blocked_ms: 5,
                ..Default::default()
            }),
            dropped_hops: 0,
            mapping_errors: 0,
            link: LinkReport {
                heartbeats: HeartbeatStats {
                    last_rtt_ms: Some(1.5),
                    answered: 9,
                    missed: 1,
                    unexpected: 0,
                },
                connections: ConnectionStats {
                    accepted: 3,
                    timed_out: 2,
                    ..Default::default()
                },
            },
            event_log: None,
            reservations: Default::default(),
            tunnel: None,
            usage: Some(crate::modules::process_usage::ProcessUsage {
                cpu_cores: 0.5,
                memory_bytes: 1024,
            }),
            replicated: false,
            replicas: vec![],
            replicas_wanted: None,
        };
        let snapshot = StatsSnapshot {
            overview: Overview {
                process: None,
                hub_address: "127.0.0.1:7400".into(),
                hub_connections: HubConnections {
                    connected: 1,
                    pending: 2,
                    refused_busy: 3,
                    failed_handshakes: 4,
                },
                queued_memory: usage(10),
                spill_memory: usage(0),
                spill_disk: usage(0),
                scenes: vec![],
                instances: None,
            },
            scenes: vec![(
                "s1".into(),
                SceneStatus {
                    state: SceneState::Running,
                    errors: vec![],
                    max_hops: Some(32),
                    nodes: vec![node],
                    preflight: vec![],
                    preflight_retry: None,
                    failed_update: None,
                    drain: None,
                    partition: None,
                },
            )],
            cluster: None,
        };
        let samples = from_snapshot(&snapshot, SystemTime::UNIX_EPOCH).samples;
        assert!(
            samples
                .iter()
                .all(|s| s.metric.float || s.value.fract() == 0.0),
            "a fraction in a metric written as an integer"
        );
        let value = |name: &str| {
            samples
                .iter()
                .find(|s| s.metric.name == name)
                .map(|s| (s.labels.clone(), s.value))
        };
        assert_eq!(value("flwrs.hub.queued_memory.usage"), Some((vec![], 10.0)));
        assert_eq!(value("flwrs.scene.up").unwrap().1, 1.0);
        let (labels, received) = value("flwrs.node.events.received").unwrap();
        assert_eq!(received, 7.0);
        assert_eq!(
            labels,
            [
                ("scene.id", "s1".to_string()),
                ("node.id", "n1".to_string()),
                ("plugin.id", "http-sink".to_string()),
                ("plugin.version", "0.0.1".to_string()),
            ]
        );
        assert_eq!(value("flwrs.node.restarts").unwrap().1, 2.0);
        assert_eq!(
            value("flwrs.node.queue.depth").unwrap().1,
            5.0,
            "memory + disk"
        );
        assert_eq!(value("flwrs.node.queue.size").unwrap().1, 50.0);
        assert_eq!(value("flwrs.node.up").unwrap().1, 1.0);
        assert!(value("flwrs.node.queue.spilled").is_none(), "spill is off");
        assert_eq!(value("flwrs.node.heartbeat.rtt").unwrap().1, 1.5);
        assert_eq!(value("flwrs.node.heartbeat.missed").unwrap().1, 1.0);
        assert_eq!(value("flwrs.node.connections.accepted").unwrap().1, 3.0);
        assert_eq!(
            value("flwrs.node.connections.lost.timed_out").unwrap().1,
            2.0
        );
        assert_eq!(value("flwrs.hub.connections.open"), Some((vec![], 1.0)));
        assert_eq!(value("flwrs.hub.connections.pending").unwrap().1, 2.0);
        assert_eq!(value("flwrs.hub.connections.refused_busy").unwrap().1, 3.0);
        assert_eq!(value("flwrs.hub.handshakes.failed").unwrap().1, 4.0);
        assert!(value("flwrs.cluster.members").is_none(), "not clustered");

        let mut snapshot = snapshot;
        snapshot.cluster = Some(crate::modules::cluster::ClusterStats {
            ready: true,
            assigner: true,
            members_alive: 3,
            leases_lost: 1,
            scenes_taken: 2,
            handover_ms: 900,
            scenes_unplaced: Some(1),
            moves: crate::modules::cluster::Moves {
                failover: 4,
                ..Default::default()
            },
            imbalance: Some(0.25),
            load: Some(crate::modules::cluster::LoadShares {
                dominant: 0.5,
                cpu: Some(0.5),
                ..Default::default()
            }),
            ..Default::default()
        });
        let samples = from_snapshot(&snapshot, SystemTime::UNIX_EPOCH).samples;
        assert!(
            samples
                .iter()
                .all(|s| s.metric.float || s.value.fract() == 0.0),
            "a fraction in a metric written as an integer"
        );
        let value = |name: &str| {
            samples
                .iter()
                .find(|s| s.metric.name == name)
                .map(|s| (s.labels.clone(), s.value))
        };
        assert_eq!(value("flwrs.cluster.members"), Some((vec![], 3.0)));
        assert_eq!(value("flwrs.cluster.member.up").unwrap().1, 1.0);
        assert_eq!(value("flwrs.cluster.assigner").unwrap().1, 1.0);
        assert_eq!(value("flwrs.cluster.leases.lost").unwrap().1, 1.0);
        assert_eq!(value("flwrs.cluster.gossip.refused").unwrap().1, 0.0);
        assert_eq!(value("flwrs.cluster.scenes.taken").unwrap().1, 2.0);
        assert_eq!(value("flwrs.cluster.scenes.handover").unwrap().1, 900.0);
        assert_eq!(value("flwrs.cluster.scenes.unplaced").unwrap().1, 1.0);
        assert_eq!(value("flwrs.cluster.moves.failover").unwrap().1, 4.0);
        assert_eq!(value("flwrs.cluster.moves.manual").unwrap().1, 0.0);
        assert_eq!(value("flwrs.cluster.imbalance").unwrap().1, 0.25);
        assert_eq!(value("flwrs.cluster.load").unwrap().1, 0.5);
        assert_eq!(value("flwrs.cluster.load.cpu").unwrap().1, 0.5);
        assert!(value("flwrs.cluster.load.scenes").is_none(), "no limit");
        snapshot.cluster.as_mut().unwrap().scenes_unplaced = None;
        let samples = from_snapshot(&snapshot, SystemTime::UNIX_EPOCH).samples;
        assert!(
            !samples
                .iter()
                .any(|s| s.metric.name == "flwrs.cluster.scenes.unplaced"),
            "only the assigner reports it"
        );
    }
}
