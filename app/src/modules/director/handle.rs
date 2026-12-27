//! In-process interface to the director: how the scene and plugin services
//! ask it to (re)load or stop a scene's workflow.

use super::inject::{InjectError, InjectReport, InjectWhat};
use super::running::NodeReport;
use crate::modules::hub::HubConnections;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};

/// Commands are processed in the order they're sent.
const CHANNEL_CAPACITY: usize = 1024;

#[derive(Error, Debug, Clone, PartialEq)]
pub(crate) enum DirectorError {
    #[error("the director isn't running")]
    Unavailable,
    #[error("{0}")]
    Failed(String),
    /// Refused as things stand (cluster mode: another instance runs the
    /// scene).
    #[error("{0}")]
    Conflict(String),
}

/// Run-time state of a scene, as reported by the director.
#[derive(Debug, Clone, PartialEq, Serialize, utoipa::ToSchema)]
pub(crate) struct SceneStatus {
    pub state: SceneState,
    /// Why the scene couldn't start (state `FAILED`), or what it's waiting
    /// out (state `WAITING`).
    pub errors: Vec<String>,
    /// The hop limit in effect while running (the scene's or the default).
    pub max_hops: Option<u32>,
    pub nodes: Vec<NodeReport>,
    /// The last pre-flight check's problems, by node (states `WAITING` and
    /// `FAILED`).
    pub preflight: Vec<PreflightIssue>,
    /// Where the retries stand (state `WAITING`).
    pub preflight_retry: Option<PreflightRetryStatus>,
    /// The stored graph failed its pre-flight check while the scene ran, so
    /// the scene keeps running its previous graph. A later good reload clears it.
    pub failed_update: Option<FailedUpdate>,
    /// Cluster mode: the scene is leaving this instance by a drain-move
    /// (its ingest stopped; transforms and sinks still emptying its queues).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drain: Option<DrainStatus>,
    /// A partitioned scene: its slots here and events between its hosts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partition: Option<PartitionStatus>,
}

/// A partitioned scene's slots on this instance.
#[derive(Debug, Clone, PartialEq, Serialize, utoipa::ToSchema)]
pub(crate) struct PartitionStatus {
    /// Its slot count.
    pub slots: u32,
    /// The slots this instance runs.
    pub here: Vec<crate::modules::slots::SlotRange>,
    /// Slots it's handing over to their next hosts now.
    pub handing_over: Vec<crate::modules::slots::SlotRange>,
    /// Slot ranges it handed over, and how many of those were let go at
    /// their timeout with events or plugins not finished with them.
    pub handovers: u64,
    pub handover_timeouts: u64,
    /// Events sent to the hosts of their slots, and taken there.
    pub forwarded: u64,
    /// Events other hosts sent here, queued.
    pub arrived: u64,
    /// Per slot held here: events, bytes, queued.
    pub figures: SlotFigures,
}

/// One host's slots of a partitioned scene, as it last reported them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
pub(crate) struct SlotHost {
    /// Cluster mode: the instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    /// When the figures were taken (Unix ms): rates go by it.
    pub sample_time: i64,
    /// Its report is old (stuck, or cut off).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stale: bool,
    pub figures: SlotFigures,
}

/// A range of slots held here, at its lease's epoch (0 on a single server).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
pub(crate) struct HeldSlots {
    pub range: crate::modules::slots::SlotRange,
    pub epoch: i64,
}

/// A partitioned scene's slots on one host, slot by slot: `events`,
/// `bytes` and `queued` list the held slots in order (`held`'s ranges,
/// lowest first). Events and bytes count what was routed here since the
/// scene started on this host (rates come from successive samples);
/// `queued`: what its node queues hold of each slot now (spread scenes).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(default)]
pub(crate) struct SlotFigures {
    pub slots: u32,
    pub held: Vec<HeldSlots>,
    pub events: Vec<u64>,
    pub bytes: Vec<u64>,
    pub queued: Vec<u64>,
}

/// A drain-move under way.
#[derive(Debug, Clone, PartialEq, Serialize, utoipa::ToSchema)]
pub(crate) struct DrainStatus {
    /// When ingest stopped (Unix ms).
    pub start_time: i64,
    /// When it moves on whatever is left (Unix ms).
    pub deadline_time: i64,
    /// Events still queued or in flight in its memory and spill queues.
    pub pending: u64,
}

/// An update a running scene couldn't take.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, utoipa::ToSchema)]
pub(crate) struct FailedUpdate {
    /// What went wrong, as lines.
    pub errors: Vec<String>,
    pub problems: Vec<PreflightIssue>,
    /// When it failed (Unix milliseconds).
    pub fail_time: i64,
}

/// A problem a node's pre-flight check found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize, utoipa::ToSchema)]
pub(crate) struct PreflightIssue {
    pub node_id: String,
    pub message: String,
    /// It may go away by itself; otherwise it's permanent.
    pub retryable: bool,
}

impl PreflightIssue {
    /// As a load error.
    pub(crate) fn line(&self) -> String {
        format!("node {}: {}", self.node_id, self.message)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, utoipa::ToSchema)]
pub(crate) struct PreflightRetryStatus {
    /// The check under way, or the last one (from 1).
    pub attempt: u32,
    pub max_attempts: u32,
    /// When the next check runs (Unix milliseconds); `null` while one runs.
    pub next_attempt_time: Option<i64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub(crate) enum SceneState {
    Running,
    #[default]
    Stopped,
    /// A pre-flight check is running or waiting out retryable problems. On a
    /// reload of a running scene, its nodes keep running the old graph
    /// meanwhile.
    Waiting,
    /// The scene failed its load-time checks; nothing of it runs.
    Failed,
}

/// The whole server's run-time picture (in cluster mode, the cluster's:
/// every live instance's scenes, its uses added up, and `instances`).
///
/// In cluster mode, instances read each other's (status reports), and
/// during an upgrade they're of different versions: so it reads leniently
/// (unknown fields ignored, missing ones defaulted, a scene that doesn't
/// read left out). A field added later must have a default.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(default)]
pub(crate) struct Overview {
    /// Where plugins connect.
    pub hub_address: String,
    /// The hub's connections now, and its refusals so far.
    pub hub_connections: HubConnections,
    /// The hub-wide budget for queued events (`[hub] max_inflight_bytes`).
    pub queued_memory: Usage,
    /// Spilling queues' memory (`[director] memory_soft_inflight_bytes`, a soft limit).
    pub spill_memory: Usage,
    /// All spool files (`[director] spill_max_bytes`).
    pub spill_disk: Usage,
    /// Scenes the director has handled since it started (cluster mode:
    /// every live instance's, each scene once).
    #[serde(deserialize_with = "readable")]
    pub scenes: Vec<SceneSummary>,
    /// The server process itself (its plugins not included), as last sampled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<crate::modules::process_usage::ProcessUsage>,
    /// Cluster mode: each live instance's own picture, as it last reported
    /// it (the scenes in `scenes`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instances: Option<Vec<InstanceOverview>>,
}

/// The entries of a list that read (the others, a newer version's, left out).
fn readable<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let values = Vec::<serde_json::Value>::deserialize(deserializer)?;
    Ok(values
        .into_iter()
        .filter_map(|v| serde_json::from_value(v).ok())
        .collect())
}

/// One instance's part of a cluster's overview.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(default)]
pub(crate) struct InstanceOverview {
    pub instance_id: String,
    /// Milliseconds since it reported it (0: the answering instance, now).
    pub age_ms: i64,
    /// Older than a few reports: the instance may be stuck or cut off.
    pub stale: bool,
    pub hub_address: String,
    pub hub_connections: HubConnections,
    pub queued_memory: Usage,
    pub spill_memory: Usage,
    pub spill_disk: Usage,
    /// The scenes it runs (any state but stopped: waiting and failed ones too).
    pub scenes: usize,
    /// Its server process, as last sampled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<crate::modules::process_usage::ProcessUsage>,
}

/// Everything the director knows right now, for telemetry sinks.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StatsSnapshot {
    pub overview: Overview,
    /// `(scene id, status)`, sorted by id.
    pub scenes: Vec<(String, SceneStatus)>,
    /// This instance in its cluster, in cluster mode.
    pub cluster: Option<crate::modules::cluster::ClusterStats>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(default)]
pub(crate) struct Usage {
    pub used_bytes: u64,
    pub limit_bytes: u64,
}

/// Read leniently, as [`Overview`]; `scene_id` is required.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
pub(crate) struct SceneSummary {
    pub scene_id: String,
    #[serde(default)]
    pub state: SceneState,
    #[serde(default)]
    pub nodes: usize,
    /// Nodes whose plugin is connected and accepted.
    #[serde(default)]
    pub running_nodes: usize,
    /// Why it couldn't start, if it failed.
    #[serde(default)]
    pub errors: usize,
    /// Its nodes' counters added up (`NodeCounters`): events produced,
    /// handed to plugins and dropped since each node started. Counters restart
    /// with their node, so rates are computed from increases only.
    #[serde(default)]
    pub emitted: u64,
    #[serde(default)]
    pub received: u64,
    #[serde(default)]
    pub dropped: u64,
    /// Bytes its nodes produced and were handed (`NodeCounters`' bytes).
    #[serde(default)]
    pub emitted_bytes: u64,
    #[serde(default)]
    pub received_bytes: u64,
    /// Its local nodes' plugin processes: CPU (cores' worth) and memory.
    #[serde(default)]
    pub cpu_cores: f64,
    #[serde(default)]
    pub memory_bytes: u64,
    /// Cluster mode: the instance whose summary it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    /// Cluster mode: when it was taken (Unix milliseconds; reports come
    /// every few seconds, so rates go by this).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_time: Option<i64>,
    /// Cluster mode: its instance's report is old (stuck, or cut off).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stale: bool,
    /// A partitioned scene: its slots here, slot by slot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slots: Option<SlotFigures>,
    /// A cool scene: its replicated remote nodes with a plugin connected
    /// here (other instances send further plugins elsewhere).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connected_replicas: Vec<String>,
    /// A cool scene: the events waiting in each shared queue of its nodes
    /// running here, by node id (the assigner scales them by it).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub backlogs: std::collections::BTreeMap<String, u64>,
}

#[derive(Debug)]
pub(crate) enum DirectorCommand {
    /// Load (or reload) the scene from the DB and run it.
    Reload {
        scene_id: String,
        done: Option<oneshot::Sender<Result<(), DirectorError>>>,
    },
    /// Stop the scene's workflow.
    Stop {
        scene_id: String,
        done: Option<oneshot::Sender<Result<(), DirectorError>>>,
    },
    Status {
        scene_id: String,
        reply: oneshot::Sender<Option<SceneStatus>>,
    },
    /// Start a scene's queues (or one node's) over: if it runs, its queued and
    /// in-flight events go and spool files are replaced; else its spool files
    /// are deleted. Replies with how many events went.
    Purge {
        scene_id: String,
        node_id: Option<String>,
        reply: oneshot::Sender<Result<u64, DirectorError>>,
    },
    /// Send an event into the running scene as if `node_id` emitted it;
    /// replies once it's routed.
    Inject {
        scene_id: String,
        node_id: String,
        what: InjectWhat,
        reply: oneshot::Sender<Result<InjectReport, InjectError>>,
    },
    Overview {
        reply: oneshot::Sender<Overview>,
    },
    /// The overview plus every scene's full status (for telemetry sinks).
    #[cfg_attr(not(feature = "otel"), allow(dead_code))]
    Snapshot {
        reply: oneshot::Sender<StatsSnapshot>,
    },
    /// Answered at once by the command loop: it runs (readiness).
    Ping {
        reply: oneshot::Sender<()>,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct DirectorHandle {
    tx: mpsc::Sender<DirectorCommand>,
}

impl DirectorHandle {
    /// A handle and the receiving end that the director consumes.
    pub(crate) fn channel() -> (Self, mpsc::Receiver<DirectorCommand>) {
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        (Self { tx }, rx)
    }

    /// Queues a reload without waiting for it. Used after a committed change.
    pub(crate) fn request_reload(&self, scene_id: &str) {
        self.queue(DirectorCommand::Reload {
            scene_id: scene_id.to_string(),
            done: None,
        });
    }

    /// Queues a stop without waiting for it.
    pub(crate) fn request_stop(&self, scene_id: &str) {
        self.queue(DirectorCommand::Stop {
            scene_id: scene_id.to_string(),
            done: None,
        });
    }

    /// Reloads the scene and waits until the director is done.
    #[allow(dead_code)] // used by tests; kept for a synchronous reload endpoint
    pub(crate) async fn reload(&self, scene_id: &str) -> Result<(), DirectorError> {
        let (done, wait) = oneshot::channel();
        self.tx
            .send(DirectorCommand::Reload {
                scene_id: scene_id.to_string(),
                done: Some(done),
            })
            .await
            .map_err(|_| DirectorError::Unavailable)?;
        wait.await.map_err(|_| DirectorError::Unavailable)?
    }

    pub(crate) async fn status(
        &self,
        scene_id: &str,
    ) -> Result<Option<SceneStatus>, DirectorError> {
        let (reply, wait) = oneshot::channel();
        self.tx
            .send(DirectorCommand::Status {
                scene_id: scene_id.to_string(),
                reply,
            })
            .await
            .map_err(|_| DirectorError::Unavailable)?;
        wait.await.map_err(|_| DirectorError::Unavailable)
    }

    /// Whether the director's command loop answers (readiness).
    pub(crate) async fn ping(&self) -> Result<(), DirectorError> {
        let (reply, wait) = oneshot::channel();
        self.tx
            .send(DirectorCommand::Ping { reply })
            .await
            .map_err(|_| DirectorError::Unavailable)?;
        wait.await.map_err(|_| DirectorError::Unavailable)
    }

    /// Drops the queued events of `scene_id`'s nodes, or of `node_id` only.
    pub(crate) async fn purge(
        &self,
        scene_id: &str,
        node_id: Option<&str>,
    ) -> Result<u64, DirectorError> {
        let (reply, wait) = oneshot::channel();
        self.tx
            .send(DirectorCommand::Purge {
                scene_id: scene_id.to_string(),
                node_id: node_id.map(str::to_string),
                reply,
            })
            .await
            .map_err(|_| DirectorError::Unavailable)?;
        wait.await.map_err(|_| DirectorError::Unavailable)?
    }

    /// Injects an event as `node_id`'s into the running scene; returns how
    /// it was routed.
    pub(crate) async fn inject(
        &self,
        scene_id: &str,
        node_id: &str,
        what: InjectWhat,
    ) -> Result<InjectReport, InjectError> {
        let (reply, wait) = oneshot::channel();
        self.tx
            .send(DirectorCommand::Inject {
                scene_id: scene_id.to_string(),
                node_id: node_id.to_string(),
                what,
                reply,
            })
            .await
            .map_err(|_| InjectError::Unavailable)?;
        wait.await.map_err(|_| InjectError::Unavailable)?
    }

    /// Every scene's state, plus hub-wide memory and disk use.
    pub(crate) async fn overview(&self) -> Result<Overview, DirectorError> {
        let (reply, wait) = oneshot::channel();
        self.tx
            .send(DirectorCommand::Overview { reply })
            .await
            .map_err(|_| DirectorError::Unavailable)?;
        wait.await.map_err(|_| DirectorError::Unavailable)
    }

    /// The overview and every scene's status, in one round.
    #[cfg_attr(not(feature = "otel"), allow(dead_code))]
    pub(crate) async fn snapshot(&self) -> Result<StatsSnapshot, DirectorError> {
        let (reply, wait) = oneshot::channel();
        self.tx
            .send(DirectorCommand::Snapshot { reply })
            .await
            .map_err(|_| DirectorError::Unavailable)?;
        wait.await.map_err(|_| DirectorError::Unavailable)
    }

    fn queue(&self, command: DirectorCommand) {
        // Never blocks the request path. The channel is large; if it's ever
        // full, the change is committed and the next reload picks it up.
        if let Err(e) = self.tx.try_send(command) {
            log::error!("Director: couldn't queue command: {e}");
        }
    }
}
