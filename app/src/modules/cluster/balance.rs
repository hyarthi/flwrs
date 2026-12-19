//! The cluster's load model: what each scene costs, and how loaded each
//! instance is (pure functions; the assigner feeds them the status reports
//! and keeps the scenes' figures in the cluster database).
//!
//! A scene's [`Load`] is a vector: the scene itself, its nodes, the events
//! and event bytes its nodes emit per second (what the hub routes), the CPU
//! cores and the memory its local plugins use. Rates and usage are smoothed
//! ([`Tracker`]: an exponentially weighted mean over [`TAU`]). An instance's
//! share in each dimension is the sum of its scenes' loads over its
//! [`Capacity`]; its load is the largest share (dominant resource fairness),
//! so an instance full in any one respect counts as full.

use super::capacity::Capacity;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Duration;

/// How quickly the smoothed figures follow a change: after this long a step
/// is about 63 % taken in.
pub(crate) const TAU: Duration = Duration::from_secs(60);

/// What a scene costs (or, summed, what an instance carries). The scene
/// count is implicit: one per scene.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(default)]
pub(crate) struct Load {
    pub nodes: f64,
    /// Events its nodes emit per second.
    pub events_per_second: f64,
    /// Bytes of those events per second.
    pub bytes_per_second: f64,
    /// CPU cores its local plugins use.
    pub cpu_cores: f64,
    /// Resident memory of its local plugins.
    pub memory_bytes: f64,
}

impl Load {
    pub(crate) fn add(&mut self, other: &Load) {
        self.nodes += other.nodes;
        self.events_per_second += other.events_per_second;
        self.bytes_per_second += other.bytes_per_second;
        self.cpu_cores += other.cpu_cores;
        self.memory_bytes += other.memory_bytes;
    }

    /// Takes `other` off (never below zero).
    pub(crate) fn sub(&mut self, other: &Load) {
        self.nodes = (self.nodes - other.nodes).max(0.0);
        self.events_per_second = (self.events_per_second - other.events_per_second).max(0.0);
        self.bytes_per_second = (self.bytes_per_second - other.bytes_per_second).max(0.0);
        self.cpu_cores = (self.cpu_cores - other.cpu_cores).max(0.0);
        self.memory_bytes = (self.memory_bytes - other.memory_bytes).max(0.0);
    }

    fn scaled(&self, by: f64) -> Load {
        Load {
            nodes: self.nodes * by,
            events_per_second: self.events_per_second * by,
            bytes_per_second: self.bytes_per_second * by,
            cpu_cores: self.cpu_cores * by,
            memory_bytes: self.memory_bytes * by,
        }
    }

    /// Finite and not negative in every figure (what's read from the
    /// database or another version's report may not be).
    pub(crate) fn sane(&self) -> bool {
        [
            self.nodes,
            self.events_per_second,
            self.bytes_per_second,
            self.cpu_cores,
            self.memory_bytes,
        ]
        .iter()
        .all(|v| v.is_finite() && *v >= 0.0)
    }
}

/// Scenes never measured: as many nodes as they have, each costing what
/// the measured scenes' nodes cost on average (nothing but the node itself
/// while none is measured).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Estimate {
    per_node: Load,
}

impl Estimate {
    pub(crate) fn new(known: &BTreeMap<String, Load>) -> Self {
        let mut sum = Load::default();
        for load in known.values() {
            sum.add(load);
        }
        let per_node = if sum.nodes > 0.0 {
            sum.scaled(1.0 / sum.nodes)
        } else {
            Load::default()
        };
        Estimate { per_node }
    }

    pub(crate) fn of(&self, nodes: usize) -> Load {
        Load {
            nodes: nodes as f64,
            ..self.per_node.scaled(nodes as f64)
        }
    }
}

/// A scene's load: what was measured, else the estimate by its nodes.
pub(crate) fn scene_load(
    scene_id: &str,
    nodes: usize,
    known: &BTreeMap<String, Load>,
    estimate: &Estimate,
) -> Load {
    known
        .get(scene_id)
        .copied()
        .unwrap_or_else(|| estimate.of(nodes))
}

/// The dimensions of a load.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Dimension {
    Scenes,
    Nodes,
    Events,
    Bytes,
    Cpu,
    Memory,
}

/// How loaded an instance is.
#[derive(Debug, Clone, PartialEq, Serialize, utoipa::ToSchema)]
pub(crate) struct InstanceLoad {
    /// The scenes it runs.
    pub scenes: u64,
    /// What they cost, summed.
    pub total: Load,
    /// Its share of its capacity, per dimension it has a capacity for (1 =
    /// full; above 1 = over).
    pub shares: BTreeMap<Dimension, f64>,
    /// The largest share: its load.
    pub dominant: f64,
    /// Where that is (`None` without any capacity known).
    pub dimension: Option<Dimension>,
}

/// `scenes` scenes costing `total` against `capacity`. A dimension without
/// a capacity (no scene or node limit, memory or rates unknown) has no share.
pub(crate) fn shares(scenes: u64, total: Load, capacity: &Capacity) -> InstanceLoad {
    let mut shares = BTreeMap::new();
    let mut share = |dimension, used: f64, of: Option<f64>| {
        if let Some(of) = of.filter(|v| v.is_finite() && *v > 0.0) {
            shares.insert(dimension, used / of);
        }
    };
    share(
        Dimension::Scenes,
        scenes as f64,
        capacity.max_scenes.map(|v| v as f64),
    );
    share(
        Dimension::Nodes,
        total.nodes,
        capacity.max_nodes.map(|v| v as f64),
    );
    share(
        Dimension::Events,
        total.events_per_second,
        Some(capacity.events_per_second),
    );
    share(
        Dimension::Bytes,
        total.bytes_per_second,
        Some(capacity.bytes_per_second),
    );
    share(Dimension::Cpu, total.cpu_cores, Some(capacity.cores));
    share(
        Dimension::Memory,
        total.memory_bytes,
        Some(capacity.memory_bytes as f64),
    );
    let top = shares
        .iter()
        .max_by(|a, b| a.1.total_cmp(b.1).then(b.0.cmp(a.0)))
        .map(|(d, s)| (*d, *s));
    InstanceLoad {
        scenes,
        total,
        dominant: top.map_or(0.0, |t| t.1),
        dimension: top.map(|t| t.0),
        shares,
    }
}

/// Sums the loads of `scenes` (those without a figure count as their scene
/// alone) against `capacity`.
pub(crate) fn instance_load<'a>(
    scenes: impl IntoIterator<Item = Option<&'a Load>>,
    capacity: &Capacity,
) -> InstanceLoad {
    let mut total = Load::default();
    let mut count = 0;
    for load in scenes {
        count += 1;
        if let Some(load) = load {
            total.add(load);
        }
    }
    shares(count, total, capacity)
}

/// One scene in one instance's status report.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Sample {
    pub scene_id: String,
    pub instance_id: String,
    /// When it was taken (ms, any clock all samples share).
    pub time_ms: i64,
    pub nodes: u64,
    /// The nodes' counters, summed (they restart with each node).
    pub emitted: u64,
    pub emitted_bytes: u64,
    pub cpu_cores: f64,
    pub memory_bytes: u64,
}

#[derive(Debug, Clone)]
struct Track {
    load: Load,
    /// Smoothed figures yet (else the first sample sets them).
    measured: bool,
    /// The last sample's instance, time and counters: rates come from the
    /// next one's differences.
    last: Option<(String, i64, u64, u64)>,
}

/// The scenes' smoothed loads, from successive samples.
#[derive(Debug, Clone, Default)]
pub(crate) struct Tracker {
    scenes: BTreeMap<String, Track>,
}

impl Tracker {
    /// A figure kept from before (the cluster database): where the
    /// smoothing starts, unless the scene is tracked already.
    pub(crate) fn seed(&mut self, scene_id: &str, load: Load) {
        if !load.sane() {
            return;
        }
        self.scenes.entry(scene_id.to_string()).or_insert(Track {
            load,
            measured: true,
            last: None,
        });
    }

    /// Takes a sample in. A rate needs two samples from the same instance
    /// with counters that didn't go down (a node restarted, the scene moved:
    /// the next one starts over); the same sample again changes nothing.
    pub(crate) fn observe(&mut self, s: &Sample) {
        let track = self.scenes.entry(s.scene_id.clone()).or_insert(Track {
            load: Load::default(),
            measured: false,
            last: None,
        });
        let dt = match &track.last {
            Some((instance, time, ..)) if *instance == s.instance_id => {
                if s.time_ms <= *time {
                    return; // seen
                }
                Some((s.time_ms - time) as f64 / 1000.0)
            }
            _ => None,
        };
        let alpha = |dt: f64| 1.0 - (-dt / TAU.as_secs_f64()).exp();
        let mix = |old: f64, new: f64, a: f64| old + a * (new - old);
        track.load.nodes = s.nodes as f64;
        let usage_alpha = if track.measured {
            dt.map_or(0.0, alpha)
        } else {
            1.0
        };
        track.load.cpu_cores = mix(track.load.cpu_cores, s.cpu_cores.max(0.0), usage_alpha);
        track.load.memory_bytes = mix(track.load.memory_bytes, s.memory_bytes as f64, usage_alpha);
        if let (Some(dt), Some((_, _, emitted, bytes))) = (dt, &track.last)
            && s.emitted >= *emitted
            && s.emitted_bytes >= *bytes
        {
            let events = (s.emitted - emitted) as f64 / dt;
            let byte_rate = (s.emitted_bytes - bytes) as f64 / dt;
            // The first rate is taken whole when nothing was known.
            let a = if track.measured { alpha(dt) } else { 1.0 };
            track.load.events_per_second = mix(track.load.events_per_second, events, a);
            track.load.bytes_per_second = mix(track.load.bytes_per_second, byte_rate, a);
            track.measured = true;
        }
        track.last = Some((s.instance_id.clone(), s.time_ms, s.emitted, s.emitted_bytes));
    }

    /// Each tracked scene's load.
    pub(crate) fn loads(&self) -> BTreeMap<String, Load> {
        self.scenes
            .iter()
            .map(|(id, t)| (id.clone(), t.load))
            .collect()
    }

    /// Forgets scenes not in `keep` (gone, or no longer enabled).
    pub(crate) fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.scenes.retain(|id, _| keep(id));
    }
}

/// The running scenes in the instances' status reports (`reports`:
/// instance id, how long ago it reported, its overview as JSON), as
/// samples on the database's clock (`now_ms` minus the report's age). A
/// scene assigned to an instance counts only in that instance's report
/// (while it moves, the one it leaves may still report it).
pub(crate) fn samples(
    reports: &[(String, i64, serde_json::Value)],
    assigned: &BTreeMap<String, String>,
    now_ms: i64,
) -> Vec<Sample> {
    let mut out = vec![];
    for (instance, age_ms, report) in reports {
        let Some(scenes) = report.get("scenes").and_then(|s| s.as_array()) else {
            continue;
        };
        for scene in scenes {
            let text = |k: &str| scene.get(k).and_then(|v| v.as_str());
            let num = |k: &str| scene.get(k).and_then(|v| v.as_u64()).unwrap_or(0);
            let (Some(id), Some("RUNNING")) = (text("scene_id"), text("state")) else {
                continue;
            };
            if assigned.get(id).is_some_and(|on| on != instance) {
                continue;
            }
            out.push(Sample {
                scene_id: id.to_string(),
                instance_id: instance.clone(),
                time_ms: now_ms - age_ms,
                nodes: num("nodes"),
                emitted: num("emitted"),
                emitted_bytes: num("emitted_bytes"),
                cpu_cores: scene
                    .get("cpu_cores")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0),
                memory_bytes: num("memory_bytes"),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capacity() -> Capacity {
        Capacity {
            cores: 4.0,
            memory_bytes: 8_000,
            events_per_second: 1_000.0,
            bytes_per_second: 100_000.0,
            max_scenes: Some(10),
            max_nodes: None,
            ..Default::default()
        }
    }

    fn sample(scene: &str, on: &str, t: i64, emitted: u64) -> Sample {
        Sample {
            scene_id: scene.into(),
            instance_id: on.into(),
            time_ms: t,
            nodes: 3,
            emitted,
            emitted_bytes: emitted * 100,
            cpu_cores: 0.5,
            memory_bytes: 1_000,
        }
    }

    #[test]
    fn the_dominant_share_is_the_largest() {
        let load = Load {
            nodes: 30.0,
            events_per_second: 500.0,
            bytes_per_second: 10_000.0,
            cpu_cores: 1.0,
            memory_bytes: 6_000.0,
        };
        let l = shares(2, load, &capacity());
        assert_eq!(l.shares[&Dimension::Scenes], 0.2);
        assert_eq!(l.shares[&Dimension::Events], 0.5);
        assert_eq!(l.shares[&Dimension::Bytes], 0.1);
        assert_eq!(l.shares[&Dimension::Cpu], 0.25);
        assert_eq!(l.shares[&Dimension::Memory], 0.75);
        assert!(!l.shares.contains_key(&Dimension::Nodes), "no node limit");
        assert_eq!((l.dominant, l.dimension), (0.75, Some(Dimension::Memory)));
        // Nothing known: no share, no load.
        let none = Capacity {
            cores: 0.0,
            events_per_second: 0.0,
            bytes_per_second: 0.0,
            ..Default::default()
        };
        let l = shares(3, load, &none);
        assert!(l.shares.is_empty());
        assert_eq!((l.dominant, l.dimension), (0.0, None));
    }

    #[test]
    fn an_instance_sums_its_scenes() {
        let a = Load {
            nodes: 2.0,
            cpu_cores: 1.0,
            ..Default::default()
        };
        let l = instance_load([Some(&a), Some(&a), None], &capacity());
        assert_eq!(l.scenes, 3);
        assert_eq!(l.total.nodes, 4.0);
        assert_eq!(l.shares[&Dimension::Cpu], 0.5);
        assert_eq!(l.dimension, Some(Dimension::Cpu));
    }

    #[test]
    fn rates_come_from_successive_samples_and_are_smoothed() {
        let mut t = Tracker::default();
        t.observe(&sample("s", "a", 0, 0));
        let first = t.loads()["s"];
        assert_eq!(first.events_per_second, 0.0, "one sample: no rate yet");
        assert_eq!(
            (first.nodes, first.cpu_cores, first.memory_bytes),
            (3.0, 0.5, 1_000.0)
        );
        // 100 events in a second: taken whole, as nothing was known.
        t.observe(&sample("s", "a", 1_000, 100));
        let l = t.loads()["s"];
        assert_eq!(l.events_per_second, 100.0);
        assert_eq!(l.bytes_per_second, 10_000.0);
        // The same sample again: nothing changes.
        t.observe(&sample("s", "a", 1_000, 100));
        assert_eq!(t.loads()["s"], l);
        // A burst of 1 100/s for 2 s moves it only part of the way.
        t.observe(&sample("s", "a", 3_000, 2_300));
        let rate = t.loads()["s"].events_per_second;
        let a = 1.0 - (-2.0f64 / 60.0).exp();
        assert!((rate - (100.0 + a * 1_000.0)).abs() < 1e-9, "{rate}");
        // Held long enough, it gets there.
        let mut emitted = 2_300;
        for i in 1..=600 {
            emitted += 1_100;
            t.observe(&sample("s", "a", 3_000 + i * 1_000, emitted));
        }
        assert!((t.loads()["s"].events_per_second - 1_100.0).abs() < 1.0);
    }

    #[test]
    fn a_restart_or_a_move_starts_the_rate_over() {
        let mut t = Tracker::default();
        t.observe(&sample("s", "a", 0, 1_000));
        t.observe(&sample("s", "a", 1_000, 1_200));
        assert_eq!(t.loads()["s"].events_per_second, 200.0);
        // Counters went down (a node restarted): no rate from that step.
        t.observe(&sample("s", "a", 2_000, 50));
        assert_eq!(t.loads()["s"].events_per_second, 200.0);
        // Moved: the new instance's counters aren't compared to the old's.
        t.observe(&sample("s", "b", 3_000, 9_999_999));
        assert_eq!(t.loads()["s"].events_per_second, 200.0);
        t.observe(&sample("s", "b", 4_000, 9_999_999 + 200));
        assert!((t.loads()["s"].events_per_second - 200.0).abs() < 1e-9);
    }

    #[test]
    fn a_seed_is_where_smoothing_starts() {
        let mut t = Tracker::default();
        let kept = Load {
            nodes: 3.0,
            events_per_second: 400.0,
            ..Default::default()
        };
        t.seed("s", kept);
        t.seed("s", Load::default()); // tracked already: ignored
        assert_eq!(t.loads()["s"], kept);
        t.observe(&sample("s", "a", 0, 0));
        t.observe(&sample("s", "a", 1_000, 0));
        let rate = t.loads()["s"].events_per_second;
        assert!(
            rate < 400.0 && rate > 390.0,
            "eased down from the seed: {rate}"
        );
        t.seed(
            "bad",
            Load {
                cpu_cores: f64::NAN,
                ..Default::default()
            },
        );
        assert!(!t.loads().contains_key("bad"));
        t.retain(|id| id != "s");
        assert!(t.loads().is_empty());
    }

    #[test]
    fn an_unmeasured_scene_is_estimated_by_its_nodes() {
        assert_eq!(
            Estimate::new(&BTreeMap::new()).of(4),
            Load {
                nodes: 4.0,
                ..Default::default()
            }
        );
        let known = BTreeMap::from([
            (
                "a".to_string(),
                Load {
                    nodes: 2.0,
                    events_per_second: 100.0,
                    cpu_cores: 1.0,
                    ..Default::default()
                },
            ),
            (
                "b".to_string(),
                Load {
                    nodes: 6.0,
                    events_per_second: 300.0,
                    cpu_cores: 1.0,
                    ..Default::default()
                },
            ),
        ]);
        let e = Estimate::new(&known).of(4);
        assert_eq!(
            scene_load("a", 9, &known, &Estimate::new(&known)),
            known["a"]
        );
        assert_eq!(e.nodes, 4.0);
        assert_eq!(e.events_per_second, 200.0);
        assert_eq!(e.cpu_cores, 1.0);
    }

    #[test]
    fn samples_come_from_running_scenes_on_their_instance() {
        let report = |scenes: serde_json::Value| serde_json::json!({ "scenes": scenes });
        let reports = vec![
            (
                "a".to_string(),
                500,
                report(serde_json::json!([
                    {"scene_id": "s1", "state": "RUNNING", "nodes": 2, "emitted": 10,
                     "emitted_bytes": 99, "cpu_cores": 0.25, "memory_bytes": 7},
                    {"scene_id": "s2", "state": "STOPPED", "nodes": 1},
                    {"scene_id": "s3", "state": "RUNNING", "nodes": 1, "emitted": 5}
                ])),
            ),
            (
                "b".to_string(),
                0,
                report(serde_json::json!([
                    {"scene_id": "s3", "state": "RUNNING", "nodes": 1, "emitted": 1,
                     "future_field": true}
                ])),
            ),
            ("c".to_string(), 0, serde_json::json!({"no": "scenes"})),
        ];
        let assigned = BTreeMap::from([("s3".to_string(), "b".to_string())]);
        let got = samples(&reports, &assigned, 10_000);
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!(
            got[0],
            Sample {
                scene_id: "s1".into(),
                instance_id: "a".into(),
                time_ms: 9_500,
                nodes: 2,
                emitted: 10,
                emitted_bytes: 99,
                cpu_cores: 0.25,
                memory_bytes: 7,
            }
        );
        assert_eq!(
            (got[1].scene_id.as_str(), got[1].instance_id.as_str()),
            ("s3", "b")
        );
    }
}
