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
}

macro_rules! metrics {
    ($($id:ident = $name:literal, $kind:ident, $unit:literal, $desc:literal;)*) => {
        $(pub(crate) const $id: Metric = Metric {
            name: $name,
            kind: Kind::$kind,
            unit: $unit,
            description: $desc,
        };)*
        /// Every metric, for sinks that declare them up front (and tests).
        #[cfg_attr(not(test), allow(dead_code))]
        pub(crate) const ALL: &[Metric] = &[$($id),*];
    };
}

metrics! {
    NODE_EMITTED = "flwrs.node.events.emitted", Counter, "{event}", "Events the node's plugin produced";
    NODE_RECEIVED = "flwrs.node.events.received", Counter, "{event}", "Events delivered to the node's plugin";
    NODE_DROPPED = "flwrs.node.events.dropped", Counter, "{event}", "Events for the node that were dropped (all reasons)";
    NODE_MAPPING_ERRORS = "flwrs.node.mapping.errors", Counter, "{event}", "The node's events that an out-edge's mapping couldn't map";
    NODE_RESTARTS = "flwrs.node.restarts", Counter, "{restart}", "Relaunches of the node's plugin";
    NODE_INJECTED = "flwrs.node.events.injected", Counter, "{event}", "Events injected as the node's (from the API or its repeating presets)";
    NODE_UP = "flwrs.node.up", Gauge, "1", "1 if the node's plugin is connected and accepted, else 0";
    QUEUE_DEPTH = "flwrs.node.queue.depth", Gauge, "{event}", "Events in the node's inbound queue (memory and disk)";
    QUEUE_BYTES = "flwrs.node.queue.size", Gauge, "By", "Bytes in the node's inbound queue (memory and disk)";
    QUEUE_BLOCKED = "flwrs.node.queue.blocked_time", Counter, "ms", "Time producers waited for room in the node's queue";
    QUEUE_SPILLED = "flwrs.node.queue.spilled", Counter, "{event}", "Events the node's queue wrote to disk";
    HEARTBEAT_RTT = "flwrs.node.heartbeat.rtt", Gauge, "ms", "The latest round trip of the hub's PING to the node's plugin";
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
    CLUSTER_SCENES_UNPLACED = "flwrs.cluster.scenes.unplaced", Gauge, "{scene}", "Enabled scenes no live instance can run (reported by the assigner only)";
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
            push(NODE_DROPPED, labels.clone(), c.dropped);
            push(NODE_MAPPING_ERRORS, labels.clone(), c.mapping_errors);
            push(NODE_RESTARTS, labels.clone(), c.restarts);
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
        if let Some(unplaced) = c.scenes_unplaced {
            push(CLUSTER_SCENES_UNPLACED, vec![], unplaced);
        }
    }
    // Only nodes whose plugin answered a ping have a round trip.
    for (labels, rtt) in rtts {
        push_f64(HEARTBEAT_RTT, labels, rtt);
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
        };
        let snapshot = StatsSnapshot {
            overview: Overview {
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
                },
            )],
            cluster: None,
        };
        let samples = from_snapshot(&snapshot, SystemTime::UNIX_EPOCH).samples;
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
            ..Default::default()
        });
        let samples = from_snapshot(&snapshot, SystemTime::UNIX_EPOCH).samples;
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
