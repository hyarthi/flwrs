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

    /// This load times `factor` (a host's share of a scene's slots).
    pub(crate) fn scaled(&self, factor: f64) -> Load {
        Load {
            nodes: self.nodes * factor,
            events_per_second: self.events_per_second * factor,
            bytes_per_second: self.bytes_per_second * factor,
            cpu_cores: self.cpu_cores * factor,
            memory_bytes: self.memory_bytes * factor,
        }
    }

    /// Takes `other` off (never below zero).
    pub(crate) fn sub(&mut self, other: &Load) {
        self.nodes = (self.nodes - other.nodes).max(0.0);
        self.events_per_second = (self.events_per_second - other.events_per_second).max(0.0);
        self.bytes_per_second = (self.bytes_per_second - other.bytes_per_second).max(0.0);
        self.cpu_cores = (self.cpu_cores - other.cpu_cores).max(0.0);
        self.memory_bytes = (self.memory_bytes - other.memory_bytes).max(0.0);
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

/// A slot's smoothed rates on its host.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(default)]
pub(crate) struct SlotRate {
    pub events_per_second: f64,
    pub bytes_per_second: f64,
}

/// One host's part of a partitioned scene, as measured there: what the
/// scene's nodes cost on it, and the rates of the slots it holds.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(default)]
pub(crate) struct HostFigures {
    pub load: Load,
    pub slots: BTreeMap<u32, SlotRate>,
}

impl HostFigures {
    /// Each held slot's share of the host's load: the larger of its share
    /// of the host's events and of its bytes, scaled so the shares add up
    /// to 1. Slots alike (by count) while nothing went through.
    pub(crate) fn weights(&self) -> BTreeMap<u32, f64> {
        let events: f64 = self.slots.values().map(|r| r.events_per_second).sum();
        let bytes: f64 = self.slots.values().map(|r| r.bytes_per_second).sum();
        let share = |v: f64, of: f64| if of > 0.0 { v / of } else { 0.0 };
        let dominant: BTreeMap<u32, f64> = self
            .slots
            .iter()
            .map(|(slot, r)| {
                let d = share(r.events_per_second, events).max(share(r.bytes_per_second, bytes));
                (*slot, if d.is_finite() { d } else { 0.0 })
            })
            .collect();
        let sum: f64 = dominant.values().sum();
        if sum <= 0.0 {
            let n = self.slots.len().max(1) as f64;
            return self.slots.keys().map(|s| (*s, 1.0 / n)).collect();
        }
        dominant.into_iter().map(|(s, d)| (s, d / sum)).collect()
    }

    /// Each held slot's load: the host's load of the scene by its weight.
    pub(crate) fn slot_loads(&self) -> BTreeMap<u32, Load> {
        self.weights()
            .into_iter()
            .map(|(s, w)| (s, self.load.scaled(w)))
            .collect()
    }
}

/// What the cluster database keeps of a scene: its load and, for a
/// partitioned one, each host's part.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Figures {
    #[serde(flatten)]
    pub load: Load,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub hosts: BTreeMap<String, HostFigures>,
}

/// The scenes' loads from their kept figures, each partitioned scene's
/// hosts' parts given to its [`Needs`](crate::modules::scene::placement::Needs).
pub(crate) fn with_hosts(
    figures: BTreeMap<String, Figures>,
    needs: &mut [crate::modules::scene::placement::Needs],
) -> BTreeMap<String, Load> {
    let mut loads = BTreeMap::new();
    let mut hosts: BTreeMap<String, BTreeMap<String, HostFigures>> = BTreeMap::new();
    for (id, f) in figures {
        loads.insert(id.clone(), f.load);
        if !f.hosts.is_empty() {
            hosts.insert(id, f.hosts);
        }
    }
    for n in needs {
        if let Some(h) = hosts.remove(&n.scene_id) {
            n.hosts = h;
        }
    }
    loads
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

/// [`shares`]' largest share alone (the assigner asks for millions).
pub(crate) fn dominant(scenes: u64, total: &Load, capacity: &Capacity) -> f64 {
    [
        (scenes as f64, capacity.max_scenes.map(|v| v as f64)),
        (total.nodes, capacity.max_nodes.map(|v| v as f64)),
        (total.events_per_second, Some(capacity.events_per_second)),
        (total.bytes_per_second, Some(capacity.bytes_per_second)),
        (total.cpu_cores, Some(capacity.cores)),
        (total.memory_bytes, Some(capacity.memory_bytes as f64)),
    ]
    .into_iter()
    .filter_map(|(used, of)| of.filter(|v| v.is_finite() && *v > 0.0).map(|of| used / of))
    .max_by(f64::total_cmp)
    .unwrap_or(0.0)
}

/// Sums the loads of `scenes` (those without a figure count as their scene
/// alone), and `base` beside them, against `capacity`.
pub(crate) fn instance_load<'a>(
    base: Load,
    scenes: impl IntoIterator<Item = Option<&'a Load>>,
    capacity: &Capacity,
) -> InstanceLoad {
    let mut total = base;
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
    /// A partitioned scene: each host's own figures (one for a scene on
    /// one host), and the slots it holds.
    pub hosts: Vec<HostSample>,
}

/// One host's part of a [`Sample`].
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct HostSample {
    pub instance_id: String,
    pub time_ms: i64,
    pub emitted: u64,
    pub emitted_bytes: u64,
    pub cpu_cores: f64,
    pub memory_bytes: u64,
    /// Each held slot's counters: (slot, events, bytes).
    pub slots: Vec<(u32, u64, u64)>,
}

#[derive(Debug, Clone)]
struct Track {
    load: Load,
    /// Smoothed figures yet (else the first sample sets them).
    measured: bool,
    /// The last sample's instance, time and counters: rates come from the
    /// next one's differences.
    last: Option<(String, i64, u64, u64)>,
    /// A partitioned scene's hosts.
    hosts: BTreeMap<String, HostTrack>,
}

#[derive(Debug, Clone, Default)]
struct HostTrack {
    figures: HostFigures,
    measured: bool,
    /// The last sample's time and counters, and each slot's.
    last: Option<(i64, u64, u64)>,
    slots_last: BTreeMap<u32, (u64, u64)>,
    /// Slots with a rate measured yet (else the first one is taken whole).
    rated: std::collections::BTreeSet<u32>,
}

fn alpha(dt: f64) -> f64 {
    1.0 - (-dt / TAU.as_secs_f64()).exp()
}

fn mix(old: f64, new: f64, a: f64) -> f64 {
    old + a * (new - old)
}

impl HostTrack {
    /// Takes one host's sample in, as [`Tracker::observe`] does a scene's;
    /// a slot's rate needs two samples in which this host held it.
    fn observe(&mut self, s: &HostSample, nodes: f64) {
        let dt = match self.last {
            Some((time, ..)) if s.time_ms <= time => return,
            Some((time, ..)) => Some((s.time_ms - time) as f64 / 1000.0),
            None => None,
        };
        let a = |dt: Option<f64>, measured: bool| {
            if measured { dt.map_or(0.0, alpha) } else { 1.0 }
        };
        let load = &mut self.figures.load;
        load.nodes = nodes;
        let ua = a(dt, self.measured);
        load.cpu_cores = mix(load.cpu_cores, s.cpu_cores.max(0.0), ua);
        load.memory_bytes = mix(load.memory_bytes, s.memory_bytes as f64, ua);
        if let (Some(dt), Some((_, emitted, bytes))) = (dt, self.last)
            && s.emitted >= emitted
            && s.emitted_bytes >= bytes
        {
            let ra = a(Some(dt), self.measured);
            load.events_per_second = mix(
                load.events_per_second,
                (s.emitted - emitted) as f64 / dt,
                ra,
            );
            load.bytes_per_second = mix(
                load.bytes_per_second,
                (s.emitted_bytes - bytes) as f64 / dt,
                ra,
            );
            self.measured = true;
        }
        let mut slots = BTreeMap::new();
        for &(slot, events, bytes) in &s.slots {
            let old = self
                .rated
                .contains(&slot)
                .then(|| self.figures.slots.get(&slot).copied())
                .flatten();
            let rate = match (dt, self.slots_last.get(&slot), old) {
                (Some(dt), Some(&(e0, b0)), old) if events >= e0 && bytes >= b0 => {
                    let er = (events - e0) as f64 / dt;
                    let br = (bytes - b0) as f64 / dt;
                    Some(match old {
                        Some(o) => SlotRate {
                            events_per_second: mix(o.events_per_second, er, alpha(dt)),
                            bytes_per_second: mix(o.bytes_per_second, br, alpha(dt)),
                        },
                        None => SlotRate {
                            events_per_second: er,
                            bytes_per_second: br,
                        },
                    })
                }
                // A slot newly here, or counted over: its rate starts over.
                _ => None,
            };
            match rate {
                Some(rate) => {
                    self.rated.insert(slot);
                    slots.insert(slot, rate);
                }
                // The first sample after a seed keeps the seeded rate.
                None if dt.is_none() && self.rated.contains(&slot) => {
                    let kept = self.figures.slots.get(&slot).copied().unwrap_or_default();
                    slots.insert(slot, kept);
                }
                None => {
                    self.rated.remove(&slot);
                    slots.insert(slot, SlotRate::default());
                }
            }
        }
        self.rated.retain(|s| slots.contains_key(s));
        self.figures.slots = slots;
        self.slots_last = s.slots.iter().map(|&(s, e, b)| (s, (e, b))).collect();
        self.last = Some((s.time_ms, s.emitted, s.emitted_bytes));
    }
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
            hosts: BTreeMap::new(),
        });
    }

    /// [`Self::seed`] with each host's figures too.
    pub(crate) fn seed_figures(&mut self, scene_id: &str, figures: Figures) {
        if !figures.load.sane() {
            return;
        }
        self.seed(scene_id, figures.load);
        if let Some(track) = self.scenes.get_mut(scene_id)
            && track.hosts.is_empty()
        {
            track.hosts = figures
                .hosts
                .into_iter()
                .filter(|(_, h)| h.load.sane())
                .map(|(id, figures)| {
                    let track = HostTrack {
                        rated: figures.slots.keys().copied().collect(),
                        figures,
                        measured: true,
                        ..HostTrack::default()
                    };
                    (id, track)
                })
                .collect();
        }
    }

    /// Takes a sample in. A rate needs two samples from the same instance
    /// with counters that didn't go down (a node restarted, the scene moved:
    /// the next one starts over); the same sample again changes nothing.
    pub(crate) fn observe(&mut self, s: &Sample) {
        let track = self.scenes.entry(s.scene_id.clone()).or_insert(Track {
            load: Load::default(),
            measured: false,
            last: None,
            hosts: BTreeMap::new(),
        });
        // Each host on its own (a partitioned scene's slots). Hosts gone
        // from the sample are forgotten.
        if s.hosts.iter().any(|h| !h.slots.is_empty()) {
            track
                .hosts
                .retain(|id, _| s.hosts.iter().any(|h| &h.instance_id == id));
            for h in &s.hosts {
                track
                    .hosts
                    .entry(h.instance_id.clone())
                    .or_default()
                    .observe(h, s.nodes as f64);
            }
        } else {
            track.hosts.clear();
        }
        let dt = match &track.last {
            Some((instance, time, ..)) if *instance == s.instance_id => {
                if s.time_ms <= *time {
                    return; // seen
                }
                Some((s.time_ms - time) as f64 / 1000.0)
            }
            _ => None,
        };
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
    #[cfg(test)]
    pub(crate) fn loads(&self) -> BTreeMap<String, Load> {
        self.scenes
            .iter()
            .map(|(id, t)| (id.clone(), t.load))
            .collect()
    }

    /// Each tracked scene's figures: its load and its hosts' parts.
    pub(crate) fn figures(&self) -> BTreeMap<String, Figures> {
        self.scenes
            .iter()
            .map(|(id, t)| {
                let figures = Figures {
                    load: t.load,
                    hosts: t
                        .hosts
                        .iter()
                        .map(|(h, track)| (h.clone(), track.figures.clone()))
                        .collect(),
                };
                (id.clone(), figures)
            })
            .collect()
    }

    /// Forgets scenes not in `keep` (gone, or no longer enabled).
    pub(crate) fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.scenes.retain(|id, _| keep(id));
    }
}

/// The running scenes in the instances' status reports, as samples: each
/// from the instances its slot map names (`assigned`: scene → its hosts,
/// the host of slot 0 first). A scene on several hosts is one sample, its
/// figures summed over them, only when every host reported it (else a
/// missing one would look like a restart).
pub(crate) fn samples(
    reports: &[(String, i64, serde_json::Value)],
    assigned: &BTreeMap<String, Vec<String>>,
    now_ms: i64,
) -> Vec<Sample> {
    let mut by_scene: BTreeMap<String, Vec<Sample>> = BTreeMap::new();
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
            if assigned
                .get(id)
                .is_some_and(|hosts| !hosts.iter().any(|h| h == instance))
            {
                continue;
            }
            let cpu_cores = scene
                .get("cpu_cores")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let time_ms = now_ms - age_ms;
            let host = HostSample {
                instance_id: instance.clone(),
                time_ms,
                emitted: num("emitted"),
                emitted_bytes: num("emitted_bytes"),
                cpu_cores,
                memory_bytes: num("memory_bytes"),
                slots: scene.get("slots").map(slot_counters).unwrap_or_default(),
            };
            by_scene.entry(id.to_string()).or_default().push(Sample {
                scene_id: id.to_string(),
                instance_id: instance.clone(),
                time_ms,
                nodes: num("nodes"),
                emitted: num("emitted"),
                emitted_bytes: num("emitted_bytes"),
                cpu_cores,
                memory_bytes: num("memory_bytes"),
                hosts: vec![host],
            });
        }
    }
    let mut out = vec![];
    for (id, mut got) in by_scene {
        let hosts = assigned.get(&id);
        if got.len() == 1 && hosts.is_none_or(|h| h.len() <= 1) {
            out.extend(got);
            continue;
        }
        let Some(hosts) = hosts else { continue };
        if !hosts
            .iter()
            .all(|h| got.iter().any(|s| &s.instance_id == h))
        {
            continue;
        }
        let mut sum = got.remove(0);
        for s in got {
            sum.hosts.extend(s.hosts);
            sum.time_ms = sum.time_ms.max(s.time_ms);
            sum.nodes = sum.nodes.max(s.nodes);
            sum.emitted += s.emitted;
            sum.emitted_bytes += s.emitted_bytes;
            sum.cpu_cores += s.cpu_cores;
            sum.memory_bytes += s.memory_bytes;
        }
        sum.instance_id = hosts[0].clone();
        out.push(sum);
    }
    out
}

/// A report's `slots` (`SlotFigures`) as (slot, events, bytes) per held
/// slot; nothing when it doesn't read.
fn slot_counters(figures: &serde_json::Value) -> Vec<(u32, u64, u64)> {
    let Ok(f) =
        serde_json::from_value::<crate::modules::director::handle::SlotFigures>(figures.clone())
    else {
        return vec![];
    };
    let slots = f
        .held
        .iter()
        .flat_map(|h| h.range.from..h.range.to.min(f.slots));
    slots
        .zip(f.events.iter().zip(&f.bytes))
        .map(|(slot, (e, b))| (slot, *e, *b))
        .collect()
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
            hosts: vec![],
        }
    }

    fn host(on: &str, t: i64, slots: &[(u32, u64, u64)]) -> HostSample {
        HostSample {
            instance_id: on.into(),
            time_ms: t,
            emitted: slots.iter().map(|s| s.1).sum(),
            emitted_bytes: slots.iter().map(|s| s.2).sum(),
            cpu_cores: 1.0,
            memory_bytes: 100,
            slots: slots.to_vec(),
        }
    }

    #[test]
    fn a_slots_weight_is_its_dominant_share() {
        let f = HostFigures {
            load: Load {
                cpu_cores: 2.0,
                ..Load::default()
            },
            slots: BTreeMap::from([
                // 3/4 of the events, 1/10 of the bytes: 0.75.
                (
                    0,
                    SlotRate {
                        events_per_second: 30.0,
                        bytes_per_second: 10.0,
                    },
                ),
                // 1/4 of the events, 9/10 of the bytes: 0.9.
                (
                    1,
                    SlotRate {
                        events_per_second: 10.0,
                        bytes_per_second: 90.0,
                    },
                ),
            ]),
        };
        let w = f.weights();
        assert!((w[&0] - 0.75 / 1.65).abs() < 1e-9, "{w:?}");
        assert!((w[&1] - 0.9 / 1.65).abs() < 1e-9, "{w:?}");
        let loads = f.slot_loads();
        assert!((loads[&0].cpu_cores + loads[&1].cpu_cores - 2.0).abs() < 1e-9);
        // Nothing went through: alike.
        let idle = HostFigures {
            slots: BTreeMap::from([(0, SlotRate::default()), (5, SlotRate::default())]),
            ..HostFigures::default()
        };
        assert_eq!(idle.weights(), BTreeMap::from([(0, 0.5), (5, 0.5)]));
    }

    #[test]
    fn hosts_and_their_slots_are_tracked_apart() {
        let mut t = Tracker::default();
        let both = |time: i64, a: &[(u32, u64, u64)], b: &[(u32, u64, u64)]| Sample {
            hosts: vec![host("a", time, a), host("b", time, b)],
            ..sample("s", "a", time, 0)
        };
        t.observe(&both(0, &[(0, 0, 0), (1, 0, 0)], &[(2, 0, 0)]));
        t.observe(&both(
            1_000,
            &[(0, 100, 1_000), (1, 10, 100)],
            &[(2, 50, 500)],
        ));
        let f = &t.figures()["s"];
        let a = &f.hosts["a"];
        assert_eq!(a.slots[&0].events_per_second, 100.0);
        assert_eq!(a.slots[&1].events_per_second, 10.0);
        assert_eq!(f.hosts["b"].slots[&2].bytes_per_second, 500.0);
        assert_eq!(a.load.events_per_second, 110.0);
        // Slot 1 moves to b: its rate there starts over; a forgets it.
        t.observe(&both(
            2_000,
            &[(0, 200, 2_000)],
            &[(1, 0, 0), (2, 100, 1_000)],
        ));
        let f = &t.figures()["s"];
        assert_eq!(f.hosts["a"].slots.keys().copied().collect::<Vec<_>>(), [0]);
        assert_eq!(f.hosts["b"].slots[&1], SlotRate::default());
        // Kept and seeded back.
        let json = serde_json::to_value(f).unwrap();
        let back: Figures = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(&back, f);
        let load: Load = serde_json::from_value(json).unwrap();
        assert_eq!(load, f.load);
        let mut seeded = Tracker::default();
        seeded.seed_figures("s", back);
        assert_eq!(seeded.figures()["s"].hosts["a"], f.hosts["a"]);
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
        let l = instance_load(Load::default(), [Some(&a), Some(&a), None], &capacity());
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
        let assigned = BTreeMap::from([("s3".to_string(), vec!["b".to_string()])]);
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
                hosts: got[0].hosts.clone(),
            }
        );
        assert_eq!(got[0].hosts.len(), 1);
        assert_eq!(
            (got[1].scene_id.as_str(), got[1].instance_id.as_str()),
            ("s3", "b")
        );

        // On several hosts: summed, once every host has reported it.
        let both = BTreeMap::from([("s3".to_string(), vec!["b".to_string(), "a".to_string()])]);
        let got = samples(&reports, &both, 10_000);
        let s3 = got.iter().find(|s| s.scene_id == "s3").unwrap();
        assert_eq!(
            (s3.instance_id.as_str(), s3.emitted, s3.time_ms),
            ("b", 6, 10_000)
        );
        let three = BTreeMap::from([(
            "s3".to_string(),
            vec!["b".to_string(), "a".to_string(), "c".to_string()],
        )]);
        let got = samples(&reports, &three, 10_000);
        assert!(
            !got.iter().any(|s| s.scene_id == "s3"),
            "c hasn't reported it"
        );
    }
}
