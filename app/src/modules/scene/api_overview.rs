//! The overview page's `overview` event (`GET /api/status/stream`): the
//! scenes counted by state, the event rates over every scene, a page of
//! what needs attention, and in cluster mode a page of the instances. The
//! counts and the attention page are queries on what the checker and the
//! directors stored (`scene_checks`, `scene_states`), so nothing here walks
//! every scene; the rates and instances come from the directors' overview.

#[cfg(test)]
use crate::modules::director::handle::SceneState;
use crate::modules::director::handle::{InstanceOverview, Overview, SceneSummary, Usage};
use crate::modules::hub::HubConnections;
use crate::modules::paging::{PageOf, cut, matches};
use crate::storage::{AttentionRow, PageQuery, StateCounts};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use utoipa::ToSchema;

/// The `overview` event.
#[derive(Serialize, ToSchema, Debug)]
pub(crate) struct OverviewEvent {
    /// When it was taken (Unix milliseconds).
    pub time: i64,
    pub hub_address: String,
    pub hub_connections: HubConnections,
    pub queued_memory: Usage,
    pub spill_memory: Usage,
    pub spill_disk: Usage,
    pub counts: SceneCounts,
    /// Events per second over every scene since the stream's previous
    /// event (absent from its first).
    pub rates: Option<Rates>,
    /// A page of what needs attention: errors first, then by scene name.
    pub attention: AttentionPage,
    /// Cluster mode: a page of the live instances, each as it last reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instances: Option<InstancesPage>,
}

/// Scenes by state.
#[derive(Serialize, ToSchema, Debug, Default, PartialEq, Eq)]
pub(crate) struct SceneCounts {
    pub total: u64,
    pub running: u64,
    pub waiting: u64,
    pub failed: u64,
    /// Enabled, but not running.
    pub not_running: u64,
    /// Disabled and not running.
    pub disabled: u64,
}

impl From<StateCounts> for SceneCounts {
    fn from(c: StateCounts) -> Self {
        let n = |v: i64| u64::try_from(v).unwrap_or_default();
        Self {
            total: n(c.total),
            running: n(c.running),
            waiting: n(c.waiting),
            failed: n(c.failed),
            not_running: n(c.not_running),
            disabled: n(c.disabled),
        }
    }
}

/// Events per second.
#[derive(Serialize, ToSchema, Debug, Default, Clone, Copy, PartialEq)]
pub(crate) struct Rates {
    pub produced: f64,
    pub delivered: f64,
    pub dropped: f64,
    /// Bytes of the events produced and delivered, per second.
    pub produced_bytes: f64,
    pub delivered_bytes: f64,
}

impl Rates {
    fn add(&mut self, other: &Rates) {
        self.produced += other.produced;
        self.delivered += other.delivered;
        self.dropped += other.dropped;
        self.produced_bytes += other.produced_bytes;
        self.delivered_bytes += other.delivered_bytes;
    }
}

/// Something about a scene that needs a look.
#[derive(Serialize, ToSchema, Debug, Clone, PartialEq, Eq)]
pub(crate) struct Attention {
    pub scene_id: String,
    pub scene_name: String,
    pub level: Level,
    pub reason: String,
    /// Cluster mode: the instance that reported it, if one did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
}

impl From<AttentionRow> for Attention {
    fn from(r: AttentionRow) -> Self {
        Self {
            scene_id: r.scene_id,
            scene_name: r.scene_name,
            level: if r.level == "danger" {
                Level::Danger
            } else {
                Level::Warn
            },
            reason: r.reason,
            instance_id: r.instance_id,
        }
    }
}

#[derive(Serialize, Deserialize, ToSchema, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Level {
    Danger,
    Warn,
}

#[derive(Serialize, ToSchema, Debug)]
pub(crate) struct AttentionPage {
    pub rows: Vec<Attention>,
    #[serde(flatten)]
    pub page: PageOf,
}

#[derive(Serialize, ToSchema, Debug)]
pub(crate) struct InstancesPage {
    pub rows: Vec<InstanceOverview>,
    #[serde(flatten)]
    pub page: PageOf,
}

/// The two pages an overview stream sends.
#[derive(Debug, Clone)]
pub(crate) struct Pages {
    pub attention: PageQuery,
    pub instances: PageQuery,
}

/// The scenes' counters as last seen, for rates (per stream).
#[derive(Default)]
pub(crate) struct RateTracker {
    last: HashMap<String, Counted>,
    last_time: i64,
}

#[derive(Clone, Copy)]
struct Counted {
    time: i64,
    emitted: u64,
    received: u64,
    dropped: u64,
    emitted_bytes: u64,
    received_bytes: u64,
    rates: Rates,
}

impl RateTracker {
    /// The rates since the previous call (`None` the first time). Each
    /// scene goes by its own sample time (cluster mode: other instances'
    /// scenes as they last reported them; a sample seen before keeps its
    /// rates); a counter that went down restarted with its node and counts
    /// from zero.
    pub(crate) fn update(&mut self, time: i64, scenes: &[SceneSummary]) -> Option<Rates> {
        let primed = self.last_time > 0 && time > self.last_time;
        let mut sum = Rates::default();
        let mut seen = HashMap::with_capacity(scenes.len());
        for s in scenes {
            let at = s.sample_time.unwrap_or(time);
            let now = match self.last.get(&s.scene_id) {
                Some(before) if at <= before.time => *before,
                before => {
                    let mut rates = Rates::default();
                    if let Some(b) = before {
                        let dt = (at - b.time) as f64 / 1000.0;
                        let delta = |a: u64, b: u64| (if a >= b { a - b } else { a }) as f64;
                        rates.produced = delta(s.emitted, b.emitted) / dt;
                        rates.delivered = delta(s.received, b.received) / dt;
                        rates.dropped = delta(s.dropped, b.dropped) / dt;
                        rates.produced_bytes = delta(s.emitted_bytes, b.emitted_bytes) / dt;
                        rates.delivered_bytes = delta(s.received_bytes, b.received_bytes) / dt;
                    }
                    Counted {
                        time: at,
                        emitted: s.emitted,
                        received: s.received,
                        dropped: s.dropped,
                        emitted_bytes: s.emitted_bytes,
                        received_bytes: s.received_bytes,
                        rates,
                    }
                }
            };
            sum.add(&now.rates);
            seen.insert(s.scene_id.clone(), now);
        }
        self.last = seen;
        self.last_time = time;
        primed.then_some(sum)
    }
}

/// The `overview` event from the director's (or the cluster's) overview,
/// the stored counts and attention page, and the stream's pages.
pub(crate) fn build(
    time: i64,
    overview: Overview,
    counts: StateCounts,
    (attention, total): (Vec<AttentionRow>, i64),
    pages: &Pages,
    rates: &mut RateTracker,
) -> OverviewEvent {
    let rates = rates.update(time, &overview.scenes);
    let attention = AttentionPage {
        rows: attention.into_iter().map(Attention::from).collect(),
        page: PageOf::new(&pages.attention, u64::try_from(total).unwrap_or_default()),
    };
    let instances = overview.instances.map(|list| {
        let list = list
            .into_iter()
            .filter(|i| {
                matches(
                    &pages.instances,
                    [i.instance_id.as_str(), if i.stale { "stale" } else { "" }],
                )
            })
            .collect();
        let (rows, page) = cut(list, &pages.instances);
        InstancesPage { rows, page }
    });
    OverviewEvent {
        time,
        hub_address: overview.hub_address,
        hub_connections: overview.hub_connections,
        queued_memory: overview.queued_memory,
        spill_memory: overview.spill_memory,
        spill_disk: overview.spill_disk,
        counts: counts.into(),
        rates,
        attention,
        instances,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(id: &str, state: SceneState, counters: (u64, u64, u64)) -> SceneSummary {
        SceneSummary {
            scene_id: id.into(),
            state,
            nodes: 2,
            running_nodes: 2,
            errors: 0,
            emitted: counters.0,
            received: counters.1,
            dropped: counters.2,
            ..Default::default()
        }
    }

    #[test]
    fn rates_come_from_increases() {
        let mut t = RateTracker::default();
        assert_eq!(
            t.update(1000, &[summary("a", SceneState::Running, (0, 0, 0))]),
            None
        );
        let r = t
            .update(3000, &[summary("a", SceneState::Running, (20, 10, 2))])
            .unwrap();
        assert_eq!((r.produced, r.delivered, r.dropped), (10.0, 5.0, 1.0));
        // A node restarted: its counters count from zero.
        let r = t
            .update(4000, &[summary("a", SceneState::Running, (4, 0, 0))])
            .unwrap();
        assert_eq!(r.produced, 4.0);
        // A report seen before keeps its rates (cluster mode).
        let mut old = summary("a", SceneState::Running, (4, 0, 0));
        old.sample_time = Some(4000);
        let r = t.update(5000, &[old]).unwrap();
        assert_eq!(r.produced, 4.0);
    }
}
