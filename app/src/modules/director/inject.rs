//! Injects in a running scene: an event made from set values or a script
//! (`crate::modules::inject`) goes into a node's router as if the node's
//! plugin had sent it, so it's mapped and routed down the node's out-edges
//! like the plugin's own events (a new trace, starting at the node). One-off
//! injects come from the API; a node's repeating presets run here, one timer
//! each, while the node runs.

use crate::modules::hub::wire::DataEvent;
use crate::modules::inject::{self, Ctx, Make, Preset};
use crate::modules::rate_limit::RateLimit;
use flwrs_plugin::schema::payload::SchemaDefinition;
use parking_lot::Mutex;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::{CancellationToken, DropGuard};
use utoipa::ToSchema;

/// Injected events waiting for the router (beyond that, a send waits).
pub(super) const INJECT_CAPACITY: usize = 16;
/// How often a failing repeat is logged.
const REPEAT_LOG_INTERVAL: Duration = Duration::from_secs(60);

/// What to inject.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum InjectWhat {
    /// One of the node's saved presets, by name (as the running scene has it).
    Preset(String),
    /// Set values or a script, given with the request.
    Make(Make),
}

/// What happened to an injected event.
#[derive(Debug, Clone, Default, PartialEq, Serialize, ToSchema)]
pub(crate) struct InjectReport {
    /// The payload sent, as JSON.
    #[schema(value_type = Object)]
    pub payload: serde_json::Value,
    /// The node's out-edges when it was routed.
    pub targets: usize,
    /// Edges whose target queue took it.
    pub queued: usize,
    /// Edges whose mapping filtered it out.
    pub filtered: usize,
    /// Edges whose target had an event with its idempotency key before.
    pub duplicates: usize,
    /// Edges whose target queue dropped it (full, over a limit).
    pub dropped: usize,
    /// Edges whose mapping couldn't map it.
    pub mapping_errors: usize,
    /// Durable targets stored it (false: a store failed to; it's lost there).
    pub stored: bool,
}

/// How routing one event went, edge by edge.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct RouteCounts {
    pub targets: usize,
    pub queued: usize,
    pub filtered: usize,
    pub duplicates: usize,
    pub dropped: usize,
    pub mapping_errors: usize,
}

#[derive(Error, Debug, Clone, PartialEq)]
pub(crate) enum InjectError {
    #[error("the scene isn't running")]
    NotRunning,
    #[error("node {0} isn't running in the scene")]
    UnknownNode(String),
    #[error("node {0} is a sink: it has no output to inject into")]
    NoOutput(String),
    #[error("node {0} has no inject preset {1:?}")]
    UnknownPreset(String, String),
    #[error("{0}")]
    Invalid(String),
    #[error("the director isn't running")]
    Unavailable,
}

/// An injected event on its way to the router.
pub(super) struct Injected {
    pub event: DataEvent,
    pub size: usize,
    /// Told how routing went, with the payload's JSON filled in by the sender.
    pub report: Option<oneshot::Sender<InjectReport>>,
}

/// Where a node's injects go, and what making them needs.
#[derive(Clone)]
pub(super) struct InjectTarget {
    pub scene_id: String,
    pub node_id: String,
    pub tag: String,
    pub tx: mpsc::Sender<Injected>,
    pub schema: Option<Arc<SchemaDefinition>>,
    /// Sends so far, by preset name ("" for one-off injects): `ctx.count`.
    pub sends: Arc<Mutex<HashMap<String, u64>>>,
}

impl InjectTarget {
    /// Makes the payload (a script on a blocking thread) and hands the event
    /// to the router. With `wait`, returns once it's routed (and stored, for
    /// durable targets).
    pub(super) async fn send(
        &self,
        make: Make,
        preset: Option<String>,
        wait: bool,
    ) -> Result<Option<InjectReport>, InjectError> {
        let count = {
            let mut sends = self.sends.lock();
            let n = sends.entry(preset.clone().unwrap_or_default()).or_default();
            let count = *n;
            *n += 1;
            count
        };
        let (scene_id, node_id, schema) = (
            self.scene_id.clone(),
            self.node_id.clone(),
            self.schema.clone(),
        );
        let built = tokio::task::spawn_blocking(move || {
            let ctx = Ctx {
                scene_id: &scene_id,
                node_id: &node_id,
                preset: preset.as_deref(),
                count,
                time_ms: jiff::Timestamp::now().as_millisecond(),
            };
            inject::build(&make, &ctx, schema.as_deref())
        })
        .await
        .map_err(|e| InjectError::Invalid(format!("couldn't make the payload: {e}")))?;
        let (payload, json) = built.map_err(InjectError::Invalid)?;
        let event = DataEvent::from_payload(payload);
        let size = event.size();
        let (report, routed) = if wait {
            let (tx, rx) = oneshot::channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        self.tx
            .send(Injected {
                event,
                size,
                report,
            })
            .await
            .map_err(|_| InjectError::UnknownNode(self.node_id.clone()))?;
        match routed {
            None => Ok(None),
            Some(routed) => {
                let mut report = routed
                    .await
                    .map_err(|_| InjectError::UnknownNode(self.node_id.clone()))?;
                report.payload = json;
                Ok(Some(report))
            }
        }
    }
}

/// Starts a timer for each of the node's presets that repeats; they stop
/// when the guard is dropped (the node stops, or gets other presets).
pub(super) fn start_repeats(target: &InjectTarget, presets: &[Preset]) -> Option<DropGuard> {
    let stop = CancellationToken::new();
    let mut any = false;
    for preset in presets {
        let (Some(schedule), Some(make)) = (preset.schedule(), preset.make()) else {
            continue;
        };
        any = true;
        let (target, name, stop) = (target.clone(), preset.name.clone(), stop.clone());
        tokio::spawn(async move {
            let errors = RateLimit::new(REPEAT_LOG_INTERVAL);
            loop {
                let Some(wait) = schedule.wait(jiff::Timestamp::now()) else {
                    log::info!(
                        "{} inject preset {name:?}: its schedule has ended",
                        target.tag
                    );
                    return;
                };
                tokio::select! {
                    _ = stop.cancelled() => return,
                    _ = tokio::time::sleep(wait) => {}
                }
                let sent = tokio::select! {
                    _ = stop.cancelled() => return,
                    sent = target.send(make.clone(), Some(name.clone()), false) => sent,
                };
                match sent {
                    Ok(_) => {}
                    Err(InjectError::UnknownNode(_)) => return, // the router is gone
                    Err(e) => {
                        if errors.allow() {
                            log::warn!("{} inject preset {name:?} wasn't sent: {e}", target.tag);
                        }
                    }
                }
            }
        });
    }
    any.then(|| stop.drop_guard())
}
