//! The assigner's decision: which live instance runs each enabled scene.
//!
//! - **Filter:** an instance can run a scene when it meets every one of the
//!   scene's needs (`scene/placement.rs`): its local nodes' plugins' targets,
//!   the devices they claim (declared by the instance), its required label
//!   selectors, the server build features it uses (advertised by the
//!   instance: a cluster may mix builds during an upgrade).
//! - **Apart:** devices and local paths are held per instance, so a scene
//!   doesn't go where a scene placed already holds an overlapping one.
//! - **Partners:** scenes joined by tunnels (a broadcast id in common) may
//!   run on different instances (tunnels cross them), but a scene to place
//!   prefers an instance running its partners, after its preferred
//!   selectors and before load.
//! - **Sticky:** a scene stays where it is while that instance is live and
//!   still fits; it moves only when it doesn't.
//! - **By load:** a scene to place goes to the fitting instance that matches
//!   most of its preferred selectors, then whose load (its largest share of
//!   its capacity, `balance.rs`) is lowest once the scene is added; the
//!   scene's last measured load, else an estimate by its nodes. Larger
//!   scenes are placed first. When that doesn't tell instances apart (no
//!   scene measured yet, no limits), the one running the fewest scenes, then
//!   the fewest nodes, then the lowest id.
//! - **Ordered:** a scene an operator moves goes to the order's target (an
//!   instance, or the best of those meeting it) if one fits, else the order
//!   is refused and the scene stays. A pinned scene is placed on its pin's
//!   target while one of its instances fits, goes back to it from elsewhere,
//!   and is rebalanced only within it (`orders.rs`).
//! - **Unschedulable** scenes get a row without an instance, and the reason.

use super::Moves;
use super::backbone::{AbandonRow, Assignment};
use super::balance::{Estimate, Load, dominant, scene_load};
use super::capacity::Capacity;
pub(crate) use super::config::RebalanceMode;
use super::orchestration::Orchestration;
use super::orders::Orders;
use crate::modules::cool::NodeReplicas;
use crate::modules::reservations::Resource;
use crate::modules::scene::mobility::Mobility;
use crate::modules::scene::placement::{Needs, Requested, by_reason, exclusive_clash, nowhere};
use crate::modules::slots::{self, HostSlots, Layout, SlotRange};
use flwrs_plugin::package::Capabilities;
use flwrs_types::groups::{Taint, TaintEffect};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// A live, active instance as the assigner sees it.
#[derive(Debug, Clone)]
pub(crate) struct Candidate {
    pub id: String,
    pub caps: Capabilities,
    /// The build features it advertises.
    pub features: BTreeSet<String>,
    /// What it may use (an instance advertising none: the default).
    pub capacity: Capacity,
    /// What it takes only from scenes that tolerate it.
    pub taints: Vec<Taint>,
    /// What it carries beside its scenes (the assigner's own work).
    pub base: Load,
}

/// What to write.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct Decision {
    /// New or changed rows.
    pub set: Vec<Assignment>,
    /// Rows of scenes no longer enabled.
    pub remove: Vec<String>,
    /// The instances furthest apart, after placing (before any move).
    pub imbalance: Option<Imbalance>,
    /// The rebalancing moves worked out (made when `set` has them: in
    /// `auto`, once the imbalance lasted).
    pub moves: Vec<Move>,
    /// The moves made because of an order or a pin.
    pub ordered: Vec<Move>,
    /// Orders that can't be carried out: scene, why.
    pub refused: Vec<(String, String)>,
}

impl Decision {
    /// Nothing to write.
    pub(crate) fn is_empty(&self) -> bool {
        self.set.is_empty() && self.remove.is_empty()
    }
}

/// What a member carries as the plan goes: its scenes and their loads.
#[derive(Debug, Clone, Copy, Default)]
struct Carried {
    scenes: u64,
    load: Load,
}

/// What the plan wants for a scene.
#[derive(Debug, Clone, PartialEq)]
struct Want {
    instance_id: Option<String>,
    problem: Option<String>,
    cause: Option<String>,
    abandonable: bool,
}

/// How the plan rebalances (`[cluster.rebalance]`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Rebalance {
    pub mode: RebalanceMode,
    /// The spread of loads (highest share minus lowest) above which scenes
    /// move.
    pub threshold: f64,
    /// Moves per round.
    pub max_moves: usize,
    /// The spread has been over the threshold for `sustain`: moves are made
    /// (in `auto`), else only planned.
    pub sustained: bool,
    /// A scene assigned more recently than this stays put.
    pub cooldown_ms: i64,
}

impl Rebalance {
    /// The pass an operator asks for ("rebalance now"): made at once, as
    /// many moves as it takes to bring the spread within the threshold,
    /// recently placed scenes too, whatever the mode.
    pub(crate) fn out_of_band(threshold: f64) -> Self {
        Self {
            mode: RebalanceMode::Auto,
            threshold,
            max_moves: usize::MAX,
            sustained: true,
            cooldown_ms: 0,
        }
    }

    /// No rebalancing (working out an ordered move; tests).
    pub(crate) const OFF: Rebalance = Rebalance {
        mode: RebalanceMode::Off,
        threshold: 0.0,
        max_moves: 0,
        sustained: false,
        cooldown_ms: 0,
    };
}

/// The cause written with a rebalancing move.
pub(crate) const REBALANCE: &str = "rebalance";
/// The cause written with a move an operator ordered.
pub(crate) const MANUAL: &str = "manual";
/// The cause written when a pinned scene goes back to its pin's target.
pub(crate) const PIN: &str = "pin";

fn rebalance_cause() -> String {
    REBALANCE.into()
}

/// A scene's move from one instance to another: to even the load out (from
/// the most loaded instance), ordered, or back to where it's pinned.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
pub(crate) struct Move {
    pub scenes: Vec<String>,
    /// `rebalance`, `manual` (an operator's order) or `pin` (back to where
    /// it's pinned).
    #[serde(default = "rebalance_cause")]
    pub cause: String,
    pub from: String,
    pub to: String,
    /// Both instances' loads (dominant shares) before and after.
    pub from_before: f64,
    pub from_after: f64,
    pub to_before: f64,
    pub to_after: f64,
    /// It drains first (memory or spill queues).
    #[serde(default)]
    pub drains: bool,
    /// Its owner gives it up if the drain runs out of time.
    #[serde(default)]
    pub abandonable: bool,
    /// When it was made (Unix ms), for recent moves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<i64>,
    /// A partitioned scene's slots moving between two of its hosts (the
    /// scene stays where it runs); empty: the whole scene moves.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub slots: Vec<SlotRange>,
}

/// The instances furthest apart.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
pub(crate) struct Imbalance {
    pub highest: String,
    pub highest_share: f64,
    pub lowest: String,
    pub lowest_share: f64,
    /// `highest_share - lowest_share`.
    pub spread: f64,
}

/// The rebalancer's state as the assigner writes it (the cluster DB's
/// `rebalance_state`), for the API.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(default)]
pub(crate) struct RebalanceState {
    pub mode: RebalanceMode,
    pub threshold: f64,
    pub sustain_ms: u64,
    pub cooldown_ms: u64,
    pub max_moves: u32,
    /// The instances furthest apart.
    pub imbalance: Option<Imbalance>,
    /// Since when (Unix ms) the spread has been over the threshold.
    pub over_since: Option<i64>,
    /// Long enough for moves to be made (in `auto`).
    pub sustained: bool,
    /// The moves worked out and not made (`suggest`, or not sustained yet).
    pub planned: Vec<Move>,
    /// The latest moves made, newest last.
    pub recent: Vec<Move>,
    /// What the assigner's own work costs its instance.
    pub orchestration: Option<Orchestration>,
}

/// Moves that gain less than this (in share) aren't worth making.
const MIN_GAIN: f64 = 0.01;

/// A slot range the rebalancer considers moving: (the worst share after
/// it, slots moved, the scene's index, to, the range, the cost moved, the
/// shares from-after / to-before / to-after).
type SlotMove<'a> = (f64, u32, usize, &'a Candidate, SlotRange, Load, [f64; 3]);

/// What the plan looks up again and again, worked out once: members by id
/// and by label, scenes by id, tag and tunnel. Members and scenes go by
/// their index.
struct Index<'a> {
    all: Vec<usize>,
    members: HashMap<&'a str, usize>,
    /// Members with a label value, in order.
    labels: HashMap<(&'a str, &'a str), Vec<usize>>,
    /// Each member's labels (for the values spread over).
    caps: Vec<&'a Capabilities>,
    needs: &'a [Needs],
    scenes: HashMap<&'a str, usize>,
    tags: HashMap<&'a str, Vec<usize>>,
    tunnels: HashMap<&'a str, Vec<usize>>,
}

impl<'a> Index<'a> {
    fn new(members: &'a [Candidate], scenes: &'a [Needs]) -> Self {
        let mut index = Index {
            all: (0..members.len()).collect(),
            members: HashMap::new(),
            labels: HashMap::new(),
            caps: members.iter().map(|m| &m.caps).collect(),
            needs: scenes,
            scenes: HashMap::new(),
            tags: HashMap::new(),
            tunnels: HashMap::new(),
        };
        for (i, m) in members.iter().enumerate() {
            index.members.insert(&m.id, i);
            for (k, v) in &m.caps.labels {
                index.labels.entry((k, v)).or_default().push(i);
            }
        }
        for (ix, s) in scenes.iter().enumerate() {
            index.scenes.insert(&s.scene_id, ix);
            for t in &s.tags {
                index.tags.entry(t).or_default().push(ix);
            }
            for t in &s.tunnels {
                index.tunnels.entry(t).or_default().push(ix);
            }
        }
        index
    }

    fn member(&self, id: &str) -> Option<usize> {
        self.members.get(id).copied()
    }

    /// The members worth looking at for a scene, in order: those with the
    /// rarest label value it requires (the others can't run it), or all.
    fn candidates<'s>(&'s self, needs: &'s Needs) -> impl Iterator<Item = usize> + 's {
        const NONE: &[usize] = &[];
        needs
            .selectors
            .iter()
            .filter(|s| s.required)
            .flat_map(|s| &s.labels)
            .map(|(k, v)| {
                self.labels
                    .get(&(k.as_str(), v.as_str()))
                    .map_or(NONE, Vec::as_slice)
            })
            .min_by_key(|with| with.len())
            .unwrap_or(&self.all)
            .iter()
            .copied()
    }

    /// How many of a scene's tunnel partners run on each member so far.
    fn partners_on(&self, ix: usize, placed: &Placed) -> HashMap<usize, usize> {
        let mut partners: Vec<usize> = self.needs[ix]
            .tunnels
            .iter()
            .flat_map(|t| &self.tunnels[t.as_str()])
            .copied()
            .filter(|&o| o != ix)
            .collect();
        partners.sort_unstable();
        partners.dedup();
        let mut on = HashMap::new();
        for at in partners.into_iter().filter_map(|o| placed.at[o]) {
            *on.entry(at).or_default() += 1;
        }
        on
    }

    /// For each of a scene's spread rules: how many scenes tagged `among`
    /// (itself aside) each value of its label runs so far.
    fn domains(&self, ix: usize, placed: &Placed) -> Vec<Domains<'a>> {
        self.needs[ix]
            .spread
            .iter()
            .map(|sp| {
                let mut on = vec![0u64; self.caps.len()];
                for &o in self.tags.get(sp.among.as_str()).into_iter().flatten() {
                    if o != ix
                        && let Some(at) = placed.at[o]
                    {
                        on[at] += 1;
                    }
                }
                let mut scenes: BTreeMap<&str, u64> = BTreeMap::new();
                for (caps, n) in self.caps.iter().zip(on) {
                    if let Some(d) = caps.labels.get(&sp.label) {
                        *scenes.entry(d).or_default() += n;
                    }
                }
                Domains {
                    fewest: scenes.values().copied().min().unwrap_or(0),
                    scenes,
                }
            })
            .collect()
    }
}

/// A spread rule's domains (the values of its label among the members) and
/// the scenes each runs.
struct Domains<'a> {
    scenes: BTreeMap<&'a str, u64>,
    fewest: u64,
}

impl Domains<'_> {
    fn scenes(&self, domain: &str) -> u64 {
        self.scenes.get(domain).copied().unwrap_or(0)
    }
}

/// Where scenes are placed so far, both ways.
#[derive(Clone)]
struct Placed {
    /// Scene → member.
    at: Vec<Option<usize>>,
    /// Member → scenes.
    on: Vec<BTreeSet<usize>>,
}

impl Placed {
    fn new(members: usize, scenes: usize) -> Self {
        Self {
            at: vec![None; scenes],
            on: vec![BTreeSet::new(); members],
        }
    }

    /// Places a scene, from wherever it was.
    fn put(&mut self, ix: usize, member: usize) {
        self.take(ix);
        self.at[ix] = Some(member);
        self.on[member].insert(ix);
    }

    fn take(&mut self, ix: usize) {
        if let Some(was) = self.at[ix].take() {
            self.on[was].remove(&ix);
        }
    }
}

/// `known`: the scenes' last measured loads (`balance::Tracker`, kept in
/// the cluster database).
pub(crate) fn plan(
    current: &[Assignment],
    members: &[Candidate],
    scenes: &[Needs],
    known: &BTreeMap<String, Load>,
    rebalance: &Rebalance,
    orders: &Orders,
) -> Decision {
    let now: BTreeMap<&str, &Assignment> =
        current.iter().map(|a| (a.scene_id.as_str(), a)).collect();
    let estimate = Estimate::new(known);
    let cost: BTreeMap<&str, Load> = scenes
        .iter()
        .map(|s| {
            let load = scene_load(&s.scene_id, s.nodes, known, &estimate);
            (s.scene_id.as_str(), load)
        })
        .collect();
    let mut load: BTreeMap<&str, Carried> = members
        .iter()
        .map(|m| {
            let carried = Carried {
                scenes: 0,
                load: m.base,
            };
            (m.id.as_str(), carried)
        })
        .collect();
    let mut want: BTreeMap<&str, Want> = BTreeMap::new();

    let index = Index::new(members, scenes);
    struct Unit<'a> {
        scenes: Vec<&'a Needs>,
        needs: &'a Needs,
        load: Load,
    }
    let units: Vec<Unit> = scenes
        .iter()
        .map(|s| Unit {
            scenes: vec![s],
            needs: s,
            load: cost[s.scene_id.as_str()],
        })
        .collect();
    // What the scenes placed so far hold exclusively, per member: a unit
    // holding an overlapping device or local path goes elsewhere.
    type Held<'a> = BTreeMap<&'a str, Vec<(String, Resource)>>;
    let mut held: Held = BTreeMap::new();
    let clash = |unit: &Unit, m: &Candidate, held: &Held| {
        held.get(m.id.as_str())
            .and_then(|h| exclusive_clash(&unit.needs.exclusive, h))
    };
    let mut placed = Placed::new(members.len(), scenes.len());
    // What cool scenes' replicas request, per member.
    let mut cool_requested: BTreeMap<String, Requested> = BTreeMap::new();
    // Why a unit can't go to a member (empty: it can). `staying`: it runs
    // there already, so only what moves scenes off counts (its needs,
    // `no_execute` taints); what's only weighed when placing (other taints,
    // requests, anti-affinity, spread) doesn't evict it.
    let why_not =
        |ix: usize, mi: usize, held: &Held, placed: &Placed, spreads: &[Domains], staying: bool| {
            let m = &members[mi];
            let unit: &Unit = &units[ix];
            let n = unit.needs;
            let mut why = n.unmet(&m.caps, true);
            why.extend(n.missing_features(Some(&m.features)));
            why.extend(clash(unit, m, held));
            let effects: &[TaintEffect] = if staying {
                &[TaintEffect::NoExecute]
            } else {
                &[TaintEffect::NoSchedule, TaintEffect::NoExecute]
            };
            for t in n.untolerated(&m.taints, effects) {
                why.push(format!("taint {} not tolerated", t.describe()));
            }
            if staying {
                return why;
            }
            let others = || {
                placed.on[mi]
                    .iter()
                    .filter(|&&o| o != ix)
                    .map(|&o| &scenes[o])
            };
            if !n.requests.is_empty() {
                let mut used = Requested::default();
                for o in others() {
                    used.add(&o.requests);
                }
                let cpu_left = (m.capacity.cores - used.cpu).max(0.0);
                if n.requests.cpu > cpu_left + 1e-9 {
                    why.push(format!(
                        "it requests {} cores, {} left",
                        round2(n.requests.cpu),
                        round2(cpu_left)
                    ));
                }
                let memory = m.capacity.memory_bytes;
                if memory > 0 && n.requests.memory_bytes > memory.saturating_sub(used.memory_bytes)
                {
                    why.push(format!(
                        "it requests {} MiB of memory, {} MiB left",
                        n.requests.memory_bytes >> 20,
                        memory.saturating_sub(used.memory_bytes) >> 20
                    ));
                }
            }
            for o in others() {
                for a in n.apart.iter().filter(|a| a.required) {
                    if let Some(t) = a.tags.intersection(&o.tags).next() {
                        why.push(format!(
                            "scene {} tagged {t} runs there (group {})",
                            o.scene_id, a.group
                        ));
                    }
                }
                for a in o.apart.iter().filter(|a| a.required) {
                    if let Some(t) = a.tags.intersection(&n.tags).next() {
                        why.push(format!(
                            "scene {} runs there and keeps away from tag {t}",
                            o.scene_id
                        ));
                    }
                }
            }
            for (sp, counts) in n.spread.iter().zip(spreads).filter(|(s, _)| s.required) {
                let Some(d) = m.caps.labels.get(&sp.label) else {
                    why.push(format!(
                        "no label {} to spread by (group {})",
                        sp.label, sp.group
                    ));
                    continue;
                };
                let fewest = counts.fewest;
                let here = counts.scenes(d);
                if here + 1 > fewest + u64::from(sp.max_skew) {
                    why.push(format!(
                    "spread over {} (group {}): {}={d} would run {} tagged {}, the fewest {fewest}",
                    sp.label,
                    sp.group,
                    sp.label,
                    here + 1,
                    sp.among
                ));
                }
            }
            why
        };
    let fits = |ix: usize, mi: usize, held: &Held, placed: &Placed, spreads: &[Domains]| {
        why_not(ix, mi, held, placed, spreads, false).is_empty()
    };
    let stays = |ix: usize, mi: usize, held: &Held, placed: &Placed| {
        why_not(ix, mi, held, placed, &[], true).is_empty()
    };
    // How much a member suits a unit, beyond fitting: fewer
    // `prefer_no_schedule` taints it doesn't tolerate, then its weighted
    // preferences met (label selectors, settings' needs with fallback,
    // `with`, preferred `apart_from` and spread).
    let score = |ix: usize, mi: usize, placed: &Placed, spreads: &[Domains]| -> (i64, u64) {
        let (n, m) = (units[ix].needs, &members[mi]);
        let tainted = n
            .untolerated(&m.taints, &[TaintEffect::PreferNoSchedule])
            .len() as i64;
        let tagged = |tags: &BTreeSet<String>| {
            placed.on[mi]
                .iter()
                .any(|&o| o != ix && !scenes[o].tags.is_disjoint(tags))
        };
        let mut points = n.preference(&m.caps);
        for w in &n.with {
            if tagged(&w.tags) {
                points += u64::from(w.weight);
            }
        }
        for a in n.apart.iter().filter(|a| !a.required) {
            if !tagged(&a.tags) {
                points += u64::from(a.weight);
            }
        }
        for (sp, counts) in n.spread.iter().zip(spreads).filter(|(s, _)| !s.required) {
            if let Some(d) = m.caps.labels.get(&sp.label)
                && counts.scenes(d) == counts.fewest
            {
                points += u64::from(sp.weight);
            }
        }
        (-tainted, points)
    };

    // The best member for a unit among those `among` allows (by index):
    // where it's pinned, then preferred, then with its partners, then where
    // its load leaves the lowest share.
    let best_of = |ix: usize,
                   among: &dyn Fn(&Candidate) -> bool,
                   load: &BTreeMap<&str, Carried>,
                   held: &Held,
                   placed: &Placed|
     -> Option<usize> {
        let unit: &Unit = &units[ix];
        let pin = orders.pins.get(&unit.scenes[0].scene_id);
        let spreads = index.domains(ix, placed);
        let partners = index.partners_on(ix, placed);
        let after = |mi: usize| {
            let m = &members[mi];
            let c = load[m.id.as_str()];
            let mut total = c.load;
            total.add(&unit.load);
            let share = dominant(c.scenes + unit.scenes.len() as u64, &total, &m.capacity);
            (
                (
                    pin.is_some_and(|p| p.matches(m)),
                    score(ix, mi, placed, &spreads),
                    partners.get(&mi).copied().unwrap_or(0),
                ),
                share,
                c,
            )
        };
        index
            .candidates(unit.needs)
            .filter(|&i| among(&members[i]) && fits(ix, i, held, placed, &spreads))
            .map(|i| (i, &members[i], after(i)))
            .min_by(|(_, a, (ap, ash, ac)), (_, b, (bp, bsh, bc))| {
                bp.cmp(ap)
                    .then(ash.total_cmp(bsh))
                    .then(ac.scenes.cmp(&bc.scenes))
                    .then(ac.load.nodes.total_cmp(&bc.load.nodes))
                    .then(a.id.cmp(&b.id))
            })
            .map(|(i, ..)| i)
    };
    let current_of = |ix: usize| {
        now.get(units[ix].scenes[0].scene_id.as_str())
            .and_then(|a| a.instance_id.as_deref())
    };

    // Who is to go somewhere: scenes ordered to move, and pinned ones
    // running off their pin's target for long enough. They're placed after
    // those that stay, so they never push a scene that's in place away.
    let target_of = |ix: usize| -> Option<(&super::orders::Target, &'static str)> {
        let id = &units[ix].scenes[0].scene_id;
        if let Some(t) = orders.moves.get(id) {
            return Some((t, MANUAL));
        }
        let pin = orders.pins.get(id)?;
        let a = now.get(id.as_str())?;
        let on = &members[index.member(a.instance_id.as_deref()?)?];
        let settled = a.age_ms.is_none_or(|age| age >= orders.settle_ms);
        (!pin.matches(on) && settled).then_some((pin, PIN))
    };
    // Cool scenes are placed node by node, after the others (`place_cool`).
    let mut order: Vec<usize> = (0..units.len())
        .filter(|&ix| scenes[ix].cool.is_none())
        .collect();
    order.sort_by_key(|&ix| target_of(ix).map(|(_, cause)| cause == PIN));
    let mut ordered: Vec<(usize, usize, usize, &'static str)> = vec![];
    let mut refused = vec![];
    for scene in orders.moves.keys() {
        match index.scenes.get(scene.as_str()).map(|&ix| &scenes[ix]) {
            None => refused.push((scene.clone(), "the scene isn't enabled".to_string())),
            Some(s) if s.cool.is_some() => refused.push((
                scene.clone(),
                "a cool scene's nodes are placed on their own, not moved as a whole".to_string(),
            )),
            Some(_) => {}
        }
    }

    // Sticky: kept where it runs now, if that still fits.
    let mut pending = vec![];
    for ix in order {
        let unit = &units[ix];
        let current = current_of(ix).and_then(|id| index.member(id));
        let mut cause = None;
        let mut keep = None;
        if let Some((target, why)) = target_of(ix) {
            // Already on one of the target's: it stays there.
            let to = current
                .filter(|&m| target.matches(&members[m]) && stays(ix, m, &held, &placed))
                .or_else(|| best_of(ix, &|m| target.matches(m), &load, &held, &placed));
            match to {
                Some(m) => {
                    if let Some(from) = current.filter(|&c| c != m) {
                        ordered.push((ix, from, m, why));
                    }
                    cause = Some(why);
                    keep = Some(m);
                }
                None if why == MANUAL => {
                    let spreads = index.domains(ix, &placed);
                    let mut whys = vec![];
                    for (i, m) in members.iter().enumerate() {
                        if target.matches(m) {
                            let unmet = why_not(ix, i, &held, &placed, &spreads, false);
                            whys.push((m.id.as_str(), unmet.join(", ")));
                        }
                    }
                    refused.push((
                        unit.scenes[0].scene_id.clone(),
                        if whys.is_empty() {
                            format!("there's no live, active {}", target.group())
                        } else {
                            format!("it can't run there: {}", by_reason(whys))
                        },
                    ));
                }
                None => {}
            }
        }
        // A held scene stays only on its pin's target.
        let held_to = orders
            .held
            .contains(&unit.scenes[0].scene_id)
            .then(|| orders.pins.get(&unit.scenes[0].scene_id))
            .flatten();
        let keep = keep.or_else(|| {
            current.filter(|&m| {
                held_to.is_none_or(|t| t.matches(&members[m])) && stays(ix, m, &held, &placed)
            })
        });
        match keep {
            Some(mi) => {
                let m = &members[mi];
                held.entry(m.id.as_str())
                    .or_default()
                    .extend(unit.needs.exclusive.iter().cloned());
                // Kept as it was, cause and all, where it already ran there.
                for s in &unit.scenes {
                    let kept = now
                        .get(s.scene_id.as_str())
                        .filter(|a| cause.is_none() && a.instance_id.as_deref() == Some(&m.id));
                    want.insert(
                        &s.scene_id,
                        Want {
                            instance_id: Some(m.id.clone()),
                            problem: None,
                            cause: cause
                                .map(String::from)
                                .or_else(|| kept.and_then(|a| a.cause.clone())),
                            abandonable: kept.is_some_and(|a| a.abandonable),
                        },
                    );
                }
                carry(unit.scenes.iter().copied(), &m.id, &cost, &mut load);
                placed.put(ix, mi);
            }
            None => pending.push(ix),
        }
    }

    // The rest: larger first, each where it's preferred, then where its
    // load leaves the lowest share.
    let size = |l: &Load| (l.cpu_cores, l.events_per_second, l.memory_bytes);
    pending.sort_by(|&a, &b| {
        let (a, b) = (&units[a], &units[b]);
        let (sa, sb) = (size(&a.load), size(&b.load));
        sb.0.total_cmp(&sa.0)
            .then(sb.1.total_cmp(&sa.1))
            .then(sb.2.total_cmp(&sa.2))
            .then(b.needs.nodes.cmp(&a.needs.nodes))
            .then(a.scenes[0].scene_id.cmp(&b.scenes[0].scene_id))
    });
    for ix in pending {
        let unit = &units[ix];
        let id = &unit.scenes[0].scene_id;
        let held_to = orders
            .held
            .contains(id)
            .then(|| orders.pins.get(id))
            .flatten();
        let among = |m: &Candidate| held_to.is_none_or(|t| t.matches(m));
        match best_of(ix, &among, &load, &held, &placed) {
            Some(mi) => {
                let m = &members[mi];
                held.entry(m.id.as_str())
                    .or_default()
                    .extend(unit.needs.exclusive.iter().cloned());
                for s in &unit.scenes {
                    want.insert(
                        &s.scene_id,
                        Want {
                            instance_id: Some(m.id.clone()),
                            problem: None,
                            cause: None,
                            abandonable: false,
                        },
                    );
                }
                carry(unit.scenes.iter().copied(), &m.id, &cost, &mut load);
                placed.put(ix, mi);
            }
            None => {
                let spreads = index.domains(ix, &placed);
                let whys =
                    |pick: &dyn Fn(&Candidate) -> bool| -> String {
                        by_reason(members.iter().enumerate().filter(|(_, m)| pick(m)).map(
                            |(i, m)| {
                                let why = why_not(ix, i, &held, &placed, &spreads, false);
                                (m.id.as_str(), why.join(", "))
                            },
                        ))
                    };
                let problem = if let Some(t) = held_to {
                    let why = whys(&|m| t.matches(m));
                    if why.is_empty() {
                        format!(
                            "it's held on {}, and there's no live, active one",
                            t.group()
                        )
                    } else {
                        format!("it's held on {}, where it can't run: {why}", t.group())
                    }
                } else if let Some(static_why) = nowhere(
                    unit.needs,
                    members
                        .iter()
                        .map(|m| (m.id.as_str(), &m.caps, Some(&m.features))),
                ) {
                    static_why
                } else {
                    format!(
                        "no live instance of the cluster can run it now ({})",
                        whys(&|_| true)
                    )
                };
                for s in &unit.scenes {
                    want.insert(
                        &s.scene_id,
                        Want {
                            instance_id: None,
                            problem: Some(problem.clone()),
                            cause: None,
                            abandonable: false,
                        },
                    );
                }
            }
        }
    }

    let share_of = |m: &Candidate, c: &Carried| dominant(c.scenes, &c.load, &m.capacity);

    // Each placed scene's slot map: the instance placed above and, for a
    // scene running on several, the best fitting others (those it runs on
    // already first). The map it has stays while its hosts do (rebalancing
    // moves its slots by load); otherwise its slots are spread over them,
    // moving as few as it can. A scene on several hosts carries its cost on
    // each by its slots' (`slot_costs`).
    let mut maps: BTreeMap<usize, (String, Vec<HostSlots>)> = BTreeMap::new();
    let mut slot_costs: BTreeMap<usize, Vec<Load>> = BTreeMap::new();
    for (ix, needs) in scenes.iter().enumerate() {
        let id = needs.scene_id.as_str();
        let Some(first) = want.get(id).and_then(|w| w.instance_id.clone()) else {
            continue;
        };
        let layout = needs.layout;
        let had = now.get(id).map(|a| a.slot_map()).unwrap_or_default();
        let mut chosen = vec![first.clone()];
        if layout.max_hosts > 1 {
            let spreads = index.domains(ix, &placed);
            let mut others: Vec<(&Candidate, (i64, u64))> = index
                .candidates(needs)
                .filter(|&i| members[i].id != first && fits(ix, i, &held, &placed, &spreads))
                .map(|i| (&members[i], score(ix, i, &placed, &spreads)))
                .collect();
            others.sort_by(|(a, sa), (b, sb)| {
                let ran = |m: &Candidate| had.iter().any(|h| h.instance_id == m.id);
                ran(b)
                    .cmp(&ran(a))
                    .then(sb.cmp(sa))
                    .then(
                        share_of(a, &load[a.id.as_str()])
                            .total_cmp(&share_of(b, &load[b.id.as_str()])),
                    )
                    .then(a.id.cmp(&b.id))
            });
            chosen.extend(
                others
                    .into_iter()
                    .take(layout.max_hosts as usize - 1)
                    .map(|(m, _)| m.id.clone()),
            );
        }
        if (chosen.len() as u32) < layout.min_hosts {
            want.insert(
                id,
                Want {
                    instance_id: None,
                    problem: Some(format!(
                        "it runs on at least {} instances, and {} can run it now",
                        layout.min_hosts,
                        chosen.len()
                    )),
                    cause: None,
                    abandonable: false,
                },
            );
            if let Some(c) = load.get_mut(first.as_str()) {
                c.scenes = c.scenes.saturating_sub(1);
                c.load.sub(&cost[id]);
            }
            placed.take(ix);
            continue;
        }
        let hosts = if same_hosts(&had, &chosen, layout) {
            had.iter()
                .map(|h| HostSlots {
                    instance_id: h.instance_id.clone(),
                    slots: slots::normalize(h.slots.clone()),
                })
                .collect()
        } else {
            slots::spread(layout, &chosen, &had)
        };
        if hosts.len() > 1 {
            let costs = slot_costs_of(needs, &cost[id]);
            if let Some(c) = load.get_mut(first.as_str()) {
                c.scenes = c.scenes.saturating_sub(1);
                c.load.sub(&cost[id]);
            }
            for h in &hosts {
                if let Some(c) = load.get_mut(h.instance_id.as_str()) {
                    c.scenes += 1;
                    c.load.add(&cost_of(&costs, &h.slots));
                }
            }
            slot_costs.insert(ix, costs);
        }
        maps.insert(ix, (first, hosts));
    }

    // Cool scenes: each node's replicas on as many fitting instances.
    let mut replicas: BTreeMap<usize, Vec<NodeReplicas>> = BTreeMap::new();
    // What the hot scenes placed request, per member.
    let hot: BTreeMap<String, Requested> = members
        .iter()
        .zip(&placed.on)
        .map(|(m, on)| {
            let mut sum = Requested::default();
            on.iter().for_each(|&ix| sum.add(&scenes[ix].requests));
            (m.id.clone(), sum)
        })
        .collect();
    for (ix, s) in scenes.iter().enumerate() {
        let Some(nodes) = &s.cool else { continue };
        let (placed_nodes, problem) = place_cool(
            nodes,
            now.get(s.scene_id.as_str()).copied(),
            members,
            &cost[s.scene_id.as_str()],
            &mut load,
            &mut held,
            &mut cool_requested,
            &hot,
        );
        let first = placed_nodes
            .iter()
            .find_map(|n| n.instances.first().cloned());
        let kept = now
            .get(s.scene_id.as_str())
            .filter(|a| a.instance_id == first);
        want.insert(
            &s.scene_id,
            Want {
                instance_id: first,
                problem,
                cause: kept.and_then(|a| a.cause.clone()),
                abandonable: false,
            },
        );
        replicas.insert(ix, placed_nodes);
    }

    // Rebalancing: from the most loaded instance, the unit whose move to
    // another lowers the higher of the two shares most (or, for a scene on
    // several hosts, the slot range moving to another of its hosts), while
    // the spread stays over the threshold. Worked out on copies; kept in
    // `auto` once the imbalance lasted.
    let imbalance = |load: &BTreeMap<&str, Carried>| -> Option<Imbalance> {
        if members.len() < 2 {
            return None;
        }
        let all: Vec<(&Candidate, f64)> = members
            .iter()
            .map(|m| (m, share_of(m, &load[m.id.as_str()])))
            .collect();
        let hi = all
            .iter()
            .max_by(|a, b| a.1.total_cmp(&b.1).then(b.0.id.cmp(&a.0.id)))?;
        let lo = all
            .iter()
            .min_by(|a, b| a.1.total_cmp(&b.1).then(a.0.id.cmp(&b.0.id)))?;
        Some(Imbalance {
            highest: hi.0.id.clone(),
            highest_share: hi.1,
            lowest: lo.0.id.clone(),
            lowest_share: lo.1,
            spread: hi.1 - lo.1,
        })
    };
    let first = imbalance(&load);
    // The ordered moves, with both instances' loads as if each was the last.
    let ordered = ordered
        .into_iter()
        .map(|(ix, from, to, cause)| {
            let (from, to) = (&members[from], &members[to]);
            let with = |m: &Candidate| {
                let mut c = load[m.id.as_str()];
                c.scenes += 1;
                c.load.add(&units[ix].load);
                share_of(m, &c)
            };
            let without = |m: &Candidate| {
                let mut c = load[m.id.as_str()];
                c.scenes = c.scenes.saturating_sub(1);
                c.load.sub(&units[ix].load);
                share_of(m, &c)
            };
            Move {
                scenes: vec![units[ix].scenes[0].scene_id.clone()],
                cause: cause.into(),
                from: from.id.clone(),
                to: to.id.clone(),
                from_before: with(from),
                from_after: share_of(from, &load[from.id.as_str()]),
                to_before: without(to),
                to_after: share_of(to, &load[to.id.as_str()]),
                drains: drains(units[ix].scenes[0]),
                abandonable: false,
                time: None,
                slots: vec![],
            }
        })
        .collect();
    let mut moves = vec![];
    // Slot maps as rebalancing leaves them.
    let mut moved_maps: BTreeMap<usize, Vec<HostSlots>> = BTreeMap::new();
    if rebalance.mode != RebalanceMode::Off {
        let mut load = load.clone();
        let mut held = held.clone();
        let mut placed = placed.clone();
        let mut moved: BTreeSet<usize> = BTreeSet::new();
        let mut work: BTreeMap<usize, Vec<HostSlots>> =
            maps.iter().map(|(ix, (_, m))| (*ix, m.clone())).collect();
        while moves.len() < rebalance.max_moves {
            let Some(gap) = imbalance(&load) else { break };
            if gap.spread <= rebalance.threshold {
                break;
            }
            let fi = index.member(&gap.highest).expect("a member");
            let from = &members[fi];
            let before = gap.highest_share;
            let mut best: Option<(f64, i64, usize, usize, f64, f64, f64)> = None;
            for &ix in &placed.on[fi] {
                let unit = &units[ix];
                let id = &unit.scenes[0].scene_id;
                if moved.contains(&ix)
                    || orders.moves.contains_key(id)
                    || slot_costs.contains_key(&ix)
                {
                    continue;
                }
                // Movable: every scene may be moved automatically, and
                // none got its instance within the cooldown.
                let movable = unit.scenes.iter().all(|s| {
                    s.mobility.may_rebalance
                        && now
                            .get(s.scene_id.as_str())
                            .and_then(|a| a.age_ms)
                            .is_none_or(|age| age >= rebalance.cooldown_ms)
                });
                if !movable {
                    continue;
                }
                let pin = orders.pins.get(id);
                let n = unit.scenes.len() as u64;
                let c = load[from.id.as_str()];
                let mut rest = c.load;
                rest.sub(&unit.load);
                let from_after = dominant(c.scenes.saturating_sub(n), &rest, &from.capacity);
                let spreads = index.domains(ix, &placed);
                let partners = index.partners_on(ix, &placed);
                let partners_at = |mi: usize| partners.get(&mi).copied().unwrap_or(0) as i64;
                let from_score = score(ix, fi, &placed, &spreads);
                for ti in index.candidates(unit.needs) {
                    let to = &members[ti];
                    if ti == fi
                        || pin.is_some_and(|p| !p.matches(to))
                        || !fits(ix, ti, &held, &placed, &spreads)
                        || score(ix, ti, &placed, &spreads) < from_score
                    {
                        continue;
                    }
                    let t = load[to.id.as_str()];
                    let mut total = t.load;
                    total.add(&unit.load);
                    let to_before = share_of(to, &t);
                    let to_after = dominant(t.scenes + n, &total, &to.capacity);
                    let worst = from_after.max(to_after);
                    if worst >= before - MIN_GAIN {
                        continue;
                    }
                    // Partners left behind, less those joined.
                    let parts = partners_at(fi) - partners_at(ti);
                    let better = match &best {
                        None => true,
                        // Clearly better for the load: that decides.
                        Some((w, ..)) if (worst - w).abs() > MIN_GAIN => worst < *w,
                        // Alike for the higher share: the target left less
                        // loaded, so several moves spread over the targets.
                        Some((w, bparts, bix, bto, _, _, bto_after)) => parts
                            .cmp(bparts)
                            .then(worst.total_cmp(w))
                            .then(to_after.total_cmp(bto_after))
                            .then(unit.needs.nodes.cmp(&units[*bix].needs.nodes))
                            .then(unit.scenes[0].scene_id.cmp(&units[*bix].scenes[0].scene_id))
                            .then(to.id.cmp(&members[*bto].id))
                            .is_lt(),
                    };
                    if better {
                        best = Some((worst, parts, ix, ti, from_after, to_before, to_after));
                    }
                }
            }
            // A partitioned scene's slots, to another of its hosts.
            let mut best_slots: Option<SlotMove> = None;
            for (&ix, costs) in &slot_costs {
                let id = scenes[ix].scene_id.as_str();
                let Some(map) = work.get(&ix) else { continue };
                let Some(mine) = map.iter().find(|h| h.instance_id == from.id) else {
                    continue;
                };
                let young = now
                    .get(id)
                    .and_then(|a| a.age_ms)
                    .is_some_and(|age| age < rebalance.cooldown_ms);
                if moved.contains(&ix)
                    || young
                    || orders.moves.contains_key(id)
                    || orders.pins.contains_key(id)
                {
                    continue;
                }
                let total = slots::count(&mine.slots);
                if total < 2 {
                    continue;
                }
                let c = load[from.id.as_str()];
                for host in map.iter().filter(|h| h.instance_id != from.id) {
                    let Some(to) = index.member(&host.instance_id).map(|i| &members[i]) else {
                        continue;
                    };
                    let t = load[to.id.as_str()];
                    let to_before = share_of(to, &t);
                    for range in &mine.slots {
                        for part in ends_of(*range, total - 1) {
                            let moving = cost_of(costs, &[part]);
                            let mut rest = c.load;
                            rest.sub(&moving);
                            let from_after = dominant(c.scenes, &rest, &from.capacity);
                            let mut more = t.load;
                            more.add(&moving);
                            let to_after = dominant(t.scenes, &more, &to.capacity);
                            let worst = from_after.max(to_after);
                            if worst >= before - MIN_GAIN {
                                continue;
                            }
                            let better = match &best_slots {
                                None => true,
                                Some((w, n, ..)) if (worst - w).abs() > MIN_GAIN => worst < *w,
                                Some((w, n, bix, bto, brange, ..)) => part
                                    .len()
                                    .cmp(n)
                                    .then(worst.total_cmp(w))
                                    .then(ix.cmp(bix))
                                    .then(to.id.cmp(&bto.id))
                                    .then(part.cmp(brange))
                                    .is_lt(),
                            };
                            if better {
                                best_slots = Some((
                                    worst,
                                    part.len(),
                                    ix,
                                    to,
                                    part,
                                    moving,
                                    [from_after, to_before, to_after],
                                ));
                            }
                        }
                    }
                }
            }
            let slots_win = match (&best, &best_slots) {
                (_, None) => false,
                (None, Some(_)) => true,
                (Some((w, ..)), Some((sw, ..))) => *sw < *w - MIN_GAIN,
            };
            if slots_win {
                let (_, _, ix, to, range, moving, [from_after, to_before, to_after]) =
                    best_slots.expect("a slot move");
                let map = work.get_mut(&ix).expect("a slot map");
                for h in map.iter_mut() {
                    if h.instance_id == from.id {
                        h.slots = slots::subtract(&h.slots, &[range]);
                    } else if h.instance_id == to.id {
                        h.slots.push(range);
                        h.slots = slots::normalize(std::mem::take(&mut h.slots));
                    }
                }
                if let Some(c) = load.get_mut(from.id.as_str()) {
                    c.load.sub(&moving);
                }
                if let Some(c) = load.get_mut(to.id.as_str()) {
                    c.load.add(&moving);
                }
                moved.insert(ix);
                moved_maps.insert(ix, map.clone());
                moves.push(Move {
                    cause: REBALANCE.into(),
                    scenes: vec![scenes[ix].scene_id.clone()],
                    from: from.id.clone(),
                    to: to.id.clone(),
                    from_before: before,
                    from_after,
                    to_before,
                    to_after,
                    drains: true,
                    abandonable: false,
                    time: None,
                    slots: vec![range],
                });
                continue;
            }
            let Some((_, _, ix, ti, from_after, to_before, to_after)) = best else {
                break;
            };
            let to = &members[ti];
            let unit = &units[ix];
            let drains = drains(unit.scenes[0]);
            let abandonable = unit.scenes.iter().any(|s| {
                s.mobility
                    .nodes
                    .iter()
                    .any(|n| n.mobility == Mobility::Drainable && !n.allowed)
            });
            if let Some(c) = load.get_mut(from.id.as_str()) {
                c.scenes = c.scenes.saturating_sub(unit.scenes.len() as u64);
                c.load.sub(&unit.load);
            }
            carry(unit.scenes.iter().copied(), &to.id, &cost, &mut load);
            if let Some(h) = held.get_mut(from.id.as_str()) {
                h.retain(|(sid, _)| unit.scenes.iter().all(|s| s.scene_id != *sid));
            }
            held.entry(to.id.as_str())
                .or_default()
                .extend(unit.needs.exclusive.iter().cloned());
            placed.put(ix, ti);
            moved.insert(ix);
            moves.push(Move {
                cause: REBALANCE.into(),
                scenes: unit.scenes.iter().map(|s| s.scene_id.clone()).collect(),
                from: from.id.clone(),
                to: to.id.clone(),
                from_before: before,
                from_after,
                to_before,
                to_after,
                drains,
                abandonable,
                time: None,
                slots: vec![],
            });
        }
        if rebalance.mode == RebalanceMode::Auto && rebalance.sustained {
            for (ix, map) in &moved_maps {
                if let Some((_, m)) = maps.get_mut(ix) {
                    *m = map.clone();
                }
                if let Some(w) = want.get_mut(scenes[*ix].scene_id.as_str()) {
                    w.cause = Some(REBALANCE.to_string());
                    w.abandonable = false;
                }
            }
            for m in moves.iter().filter(|m| m.slots.is_empty()) {
                for scene in &m.scenes {
                    if let Some(w) = want.get_mut(scene.as_str()) {
                        *w = Want {
                            instance_id: Some(m.to.clone()),
                            problem: None,
                            cause: Some(REBALANCE.to_string()),
                            abandonable: m.abandonable,
                        };
                    }
                }
            }
        }
    }

    let mut decision = Decision {
        imbalance: first,
        moves,
        ordered,
        refused,
        ..Decision::default()
    };
    for (scene_id, mut w) in want {
        // The slot map worked out above, unless the scene moved since (a
        // scene on one host: all its slots go with it).
        let ix = index.scenes[scene_id];
        let layout = scenes[ix].layout;
        let cool = replicas.remove(&ix);
        let hosts = match (&w.instance_id, maps.remove(&ix)) {
            _ if cool.is_some() => vec![],
            (Some(first), Some((on, hosts))) if *first == on => hosts,
            (Some(first), _) => {
                let had = now.get(scene_id).map(|a| a.slot_map()).unwrap_or_default();
                slots::spread(layout, std::slice::from_ref(first), &had)
            }
            (None, _) => vec![],
        };
        if !hosts.is_empty() {
            w.instance_id = slots::host_of(&hosts, 0).map(str::to_string);
        }
        let cool = cool.unwrap_or_default();
        let unchanged = now.get(scene_id).is_some_and(|a| {
            a.instance_id == w.instance_id
                && a.problem == w.problem
                && a.cause == w.cause
                && a.abandonable == w.abandonable
                && if cool.is_empty() {
                    !a.is_cool() && a.slot_map() == hosts
                } else {
                    a.hosts.is_empty() && a.replicas == cool
                }
        });
        if !unchanged {
            decision.set.push(Assignment {
                scene_id: scene_id.to_string(),
                instance_id: w.instance_id,
                problem: w.problem,
                cause: w.cause,
                abandonable: w.abandonable,
                hosts,
                replicas: cool,
                ..Assignment::default()
            });
        }
    }
    let enabled: BTreeSet<&str> = scenes.iter().map(|s| s.scene_id.as_str()).collect();
    decision.remove = current
        .iter()
        .filter(|a| !enabled.contains(a.scene_id.as_str()))
        .map(|a| a.scene_id.clone())
        .collect();
    decision
}

/// Places a cool scene's nodes, each's replicas on distinct instances that
/// fit its own needs: those it runs on now first (while they still fit, up
/// to its count), then by preference, then where the replica's share of the
/// scene's load leaves the lowest share. A node short of replicas still runs
/// those that fit; the problem says what's missing. Placement rules between
/// scenes (`apart_from`, `with`, `spread`) and pins don't apply to cool
/// scenes.
#[allow(clippy::too_many_arguments)]
fn place_cool<'a>(
    nodes: &[crate::modules::scene::placement::NodeNeeds],
    current: Option<&Assignment>,
    members: &'a [Candidate],
    cost: &Load,
    load: &mut BTreeMap<&'a str, Carried>,
    held: &mut BTreeMap<&'a str, Vec<(String, Resource)>>,
    requested: &mut BTreeMap<String, Requested>,
    hot: &BTreeMap<String, Requested>,
) -> (Vec<NodeReplicas>, Option<String>) {
    let mut out = vec![];
    let mut problems = vec![];
    let mut touched: BTreeSet<&str> = BTreeSet::new();
    let per_node = cost.scaled(1.0 / nodes.len().max(1) as f64);
    for node in nodes {
        let n = &node.needs;
        let count = node.replicas.max(1) as usize;
        let replica_cost = per_node.scaled(1.0 / count as f64);
        let why_not = |m: &Candidate,
                       held: &BTreeMap<&str, Vec<(String, Resource)>>,
                       requested: &BTreeMap<String, Requested>,
                       staying: bool| {
            let mut why = n.unmet(&m.caps, true);
            why.extend(n.missing_features(Some(&m.features)));
            if let Some(h) = held.get(m.id.as_str()) {
                why.extend(exclusive_clash(&n.exclusive, h));
            }
            let effects: &[TaintEffect] = if staying {
                &[TaintEffect::NoExecute]
            } else {
                &[TaintEffect::NoSchedule, TaintEffect::NoExecute]
            };
            for t in n.untolerated(&m.taints, effects) {
                why.push(format!("taint {} not tolerated", t.describe()));
            }
            if !staying && !n.requests.is_empty() {
                let mut used = Requested::default();
                for r in [hot.get(&m.id), requested.get(&m.id)].into_iter().flatten() {
                    used.add(r);
                }
                let cpu_left = (m.capacity.cores - used.cpu).max(0.0);
                if n.requests.cpu > cpu_left + 1e-9 {
                    why.push(format!(
                        "it requests {} cores, {} left",
                        round2(n.requests.cpu),
                        round2(cpu_left)
                    ));
                }
                let memory = m.capacity.memory_bytes;
                if memory > 0 && n.requests.memory_bytes > memory.saturating_sub(used.memory_bytes)
                {
                    why.push(format!(
                        "it requests {} MiB of memory, {} MiB left",
                        n.requests.memory_bytes >> 20,
                        memory.saturating_sub(used.memory_bytes) >> 20
                    ));
                }
            }
            why
        };
        let had: Vec<&str> = current
            .and_then(|a| a.replicas.iter().find(|r| r.node_id == node.node_id))
            .map(|r| r.instances.iter().map(String::as_str).collect())
            .unwrap_or_default();
        let mut chosen: Vec<&'a Candidate> = vec![];
        for id in had {
            if chosen.len() == count {
                break;
            }
            if let Some(m) = members.iter().find(|m| m.id == id)
                && why_not(m, held, requested, true).is_empty()
            {
                chosen.push(m);
            }
        }
        while chosen.len() < count {
            let best = members
                .iter()
                .filter(|m| chosen.iter().all(|c| c.id != m.id))
                .filter(|m| why_not(m, held, requested, false).is_empty())
                .map(|m| {
                    let c = load[m.id.as_str()];
                    let mut total = c.load;
                    total.add(&replica_cost);
                    let tainted = n
                        .untolerated(&m.taints, &[TaintEffect::PreferNoSchedule])
                        .len();
                    let share = dominant(c.scenes + 1, &total, &m.capacity);
                    (
                        m,
                        (std::cmp::Reverse(tainted), n.preference(&m.caps)),
                        share,
                        c,
                    )
                })
                .min_by(|(a, ap, ash, ac), (b, bp, bsh, bc)| {
                    bp.cmp(ap)
                        .then(ash.total_cmp(bsh))
                        .then(ac.load.nodes.total_cmp(&bc.load.nodes))
                        .then(a.id.cmp(&b.id))
                });
            let Some((m, ..)) = best else { break };
            chosen.push(m);
        }
        for m in &chosen {
            if let Some(c) = load.get_mut(m.id.as_str()) {
                if touched.insert(m.id.as_str()) {
                    c.scenes += 1;
                }
                c.load.add(&replica_cost);
            }
            held.entry(m.id.as_str())
                .or_default()
                .extend(n.exclusive.iter().cloned());
            requested.entry(m.id.clone()).or_default().add(&n.requests);
        }
        if chosen.len() < count {
            let whys = by_reason(
                members
                    .iter()
                    .filter(|m| chosen.iter().all(|c| c.id != m.id))
                    .map(|m| (m.id.as_str(), why_not(m, held, requested, false).join(", "))),
            );
            problems.push(format!(
                "node {}: {} of its {count} replicas can run ({})",
                node.node_id,
                chosen.len(),
                if whys.is_empty() {
                    "no other live instance".to_string()
                } else {
                    whys
                }
            ));
        }
        let instances: Vec<String> = chosen.iter().map(|m| m.id.clone()).collect();
        // A keyed node's partitions over its replicas, moving as few as it
        // can from where they were.
        let partitions = match node.partitions {
            Some(n) if !instances.is_empty() => {
                let was = current
                    .and_then(|a| a.replicas.iter().find(|r| r.node_id == node.node_id))
                    .map(|r| r.partitions.clone())
                    .unwrap_or_default();
                let layout = crate::modules::slots::Layout {
                    slots: n,
                    min_hosts: 1,
                    max_hosts: instances.len() as u32,
                };
                crate::modules::slots::spread(layout, &instances, &was)
            }
            _ => vec![],
        };
        out.push(NodeReplicas {
            node_id: node.node_id.clone(),
            instances,
            partitions,
            single: node.single,
        });
    }
    (out, (!problems.is_empty()).then(|| problems.join("; ")))
}

/// For messages: at most two decimals.
fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

/// Whether the scene drains before it moves.
fn drains(s: &Needs) -> bool {
    s.mobility.mobility != Mobility::Lossless
}

/// Adds `scenes`' loads to `instance`'s.
/// Whether a scene's map `had` covers its slots once each over exactly
/// the instances `chosen`: then it stays as it is.
fn same_hosts(had: &[HostSlots], chosen: &[String], layout: Layout) -> bool {
    let a: BTreeSet<&str> = had.iter().map(|h| h.instance_id.as_str()).collect();
    let b: BTreeSet<&str> = chosen.iter().map(String::as_str).collect();
    if a != b || a.len() != had.len() {
        return false;
    }
    let all: Vec<SlotRange> = had.iter().flat_map(|h| h.slots.iter().copied()).collect();
    let each: u32 = had.iter().map(|h| slots::count(&h.slots)).sum();
    each == layout.slots
        && slots::normalize(all)
            == SlotRange::new(0, layout.slots)
                .into_iter()
                .collect::<Vec<_>>()
}

/// Each slot's share of a scene's cost: as measured on its hosts (their
/// part of the scene's load by each slot's weight there, `HostFigures`),
/// else alike.
fn slot_costs_of(needs: &Needs, cost: &Load) -> Vec<Load> {
    let n = needs.layout.slots as usize;
    let mut out = vec![Load::default(); n];
    let mut any = false;
    #[cfg(feature = "cluster")]
    for host in needs.hosts.values() {
        for (slot, load) in host.slot_loads() {
            if let Some(c) = out.get_mut(slot as usize) {
                *c = load;
                any = true;
            }
        }
    }
    if !any {
        let each = cost.scaled(1.0 / n.max(1) as f64);
        out.fill(each);
    }
    out
}

/// What `ranges`' slots cost, summed.
fn cost_of(costs: &[Load], ranges: &[SlotRange]) -> Load {
    let mut sum = Load::default();
    for r in ranges {
        for slot in r.from..r.to {
            if let Some(c) = costs.get(slot as usize) {
                sum.add(c);
            }
        }
    }
    sum
}

/// The parts of `range` a move may take: its first or last `k` slots, `k`
/// up to `most` (so the host keeps a slot).
fn ends_of(range: SlotRange, most: u32) -> impl Iterator<Item = SlotRange> {
    let len = range.len().min(most);
    (1..=len).flat_map(move |k| {
        let head = SlotRange {
            from: range.from,
            to: range.from + k,
        };
        let tail = SlotRange {
            from: range.to - k,
            to: range.to,
        };
        std::iter::once(head).chain((k < range.len()).then_some(tail))
    })
}

fn carry<'a>(
    scenes: impl Iterator<Item = &'a Needs>,
    instance: &str,
    cost: &BTreeMap<&str, Load>,
    load: &mut BTreeMap<&str, Carried>,
) {
    for s in scenes {
        if let Some(c) = load.get_mut(instance) {
            c.scenes += 1;
            c.load.add(&cost[s.scene_id.as_str()]);
        }
    }
}

/// Adds to `decision` the rows `planned` (what the plan started from, e.g.
/// after [`take_abandons`]) has differently from `written` (the database's)
/// that the plan kept as they were, so they're written too.
pub(crate) fn include_changes(
    decision: &mut Decision,
    planned: &[Assignment],
    written: &[Assignment],
) {
    let set: BTreeSet<String> = decision.set.iter().map(|a| a.scene_id.clone()).collect();
    for p in planned {
        if set.contains(&p.scene_id) || decision.remove.contains(&p.scene_id) {
            continue;
        }
        let differs = written
            .iter()
            .find(|w| w.scene_id == p.scene_id)
            .is_none_or(|w| {
                (&w.instance_id, &w.problem, &w.cause, w.abandonable)
                    != (&p.instance_id, &p.problem, &p.cause, p.abandonable)
            });
        if differs {
            decision.set.push(Assignment {
                age_ms: None,
                assign_time: None,
                ..p.clone()
            });
        }
    }
}

/// Moves given up (`abandons`: scene → the instance that kept it, at its
/// lease's epoch): while the scene's assignment is still that rebalance
/// and the instance still holds its lease at that epoch (`holders`: scene →
/// owner, epoch), the assignment is taken as back on that instance (the
/// plan then writes it so, and its cooldown starts over). Returns the
/// assignments to plan with, and the abandons dealt with (all of them: one
/// that no longer applies is dropped too).
pub(crate) fn take_abandons(
    current: &[Assignment],
    abandons: &[AbandonRow],
    holders: &BTreeMap<String, (String, i64)>,
) -> (Vec<Assignment>, Vec<String>) {
    let mut out = current.to_vec();
    for a in abandons {
        let Some(row) = out.iter_mut().find(|r| r.scene_id == a.scene_id) else {
            continue;
        };
        let still = row.cause.as_deref() == Some(REBALANCE)
            && row.instance_id.as_deref() != Some(a.instance_id.as_str())
            && holders.get(&a.scene_id) == Some(&(a.instance_id.clone(), a.epoch));
        if still {
            row.instance_id = Some(a.instance_id.clone());
            row.cause = None;
            row.abandonable = false;
            row.age_ms = Some(0);
        }
    }
    (out, abandons.iter().map(|a| a.scene_id.clone()).collect())
}

/// What became of an instance that takes no scenes any more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Leaving {
    /// It's draining, or was stopped.
    Drained,
    Died,
}

/// The moves in a written `decision`, by cause: scenes that had an instance
/// (`current`) and got another; and how many given-up moves it took back
/// (`planned`: `current` with those, [`take_abandons`]). Placing a scene
/// that had none isn't a move, nor is losing the last one that fits.
/// `rebalanced`: its rebalancing moves were made, not only listed.
/// `leaving`: the previous instances that are no longer active.
pub(crate) fn moves_by_cause(
    decision: &Decision,
    rebalanced: bool,
    current: &[Assignment],
    planned: &[Assignment],
    leaving: &BTreeMap<String, Leaving>,
) -> (Moves, u64) {
    let on = |rows: &[Assignment], scene: &str| {
        rows.iter()
            .find(|a| a.scene_id == scene)
            .and_then(|a| a.instance_id.clone())
    };
    let ordered = |scene: &String| {
        decision
            .ordered
            .iter()
            .find(|m| m.scenes.contains(scene))
            .map(|m| m.cause.as_str())
    };
    let mut moves = Moves::default();
    let mut given_up = 0;
    for a in &decision.set {
        let (Some(from), Some(to)) = (on(current, &a.scene_id), a.instance_id.as_ref()) else {
            continue;
        };
        if from == *to {
            continue;
        }
        let count = match (ordered(&a.scene_id), leaving.get(&from)) {
            (Some(MANUAL), _) => &mut moves.manual,
            (Some(_), _) => &mut moves.pin,
            // It never left: not a move.
            _ if on(planned, &a.scene_id).as_ref() == Some(to) => &mut given_up,
            (None, Some(Leaving::Died)) => &mut moves.failover,
            (None, Some(Leaving::Drained)) => &mut moves.drain,
            _ if rebalanced
                && decision
                    .moves
                    .iter()
                    .any(|m| m.scenes.contains(&a.scene_id)) =>
            {
                &mut moves.rebalance
            }
            _ => &mut moves.unfit,
        };
        *count += 1;
    }
    (moves, given_up)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::cluster::orders::Target;
    use crate::modules::scene::placement::{Apart, Selector, SpreadRule, With};
    use flwrs_plugin::package::Device;

    /// Nothing measured.
    fn plan(current: &[Assignment], members: &[Candidate], scenes: &[Needs]) -> Decision {
        rebalanced(current, members, scenes, &BTreeMap::new(), &Rebalance::OFF)
    }

    /// No orders.
    fn rebalanced(
        current: &[Assignment],
        members: &[Candidate],
        scenes: &[Needs],
        known: &BTreeMap<String, Load>,
        rebalance: &Rebalance,
    ) -> Decision {
        super::plan(
            current,
            members,
            scenes,
            known,
            rebalance,
            &Orders::default(),
        )
    }

    fn sized(id: &str, cores: f64, events: f64) -> Candidate {
        Candidate {
            base: Load::default(),
            capacity: Capacity {
                cores,
                memory_bytes: 1 << 30,
                events_per_second: events,
                bytes_per_second: events * 1_000.0,
                ..Capacity::default()
            },
            ..member(id, &[], &[])
        }
    }

    fn cpu(cores: f64, events: f64) -> Load {
        Load {
            nodes: 2.0,
            cpu_cores: cores,
            events_per_second: events,
            ..Load::default()
        }
    }

    fn auto(sustained: bool) -> Rebalance {
        Rebalance {
            mode: RebalanceMode::Auto,
            threshold: 0.2,
            max_moves: 1,
            sustained,
            cooldown_ms: 60_000,
        }
    }

    /// Rows as the database gives them: `age` ms since each got its
    /// instance.
    fn aged(rows: &BTreeMap<String, Option<String>>, age: i64) -> Vec<Assignment> {
        rows.iter()
            .map(|(s, on)| Assignment {
                age_ms: Some(age),
                ..row(s, on.as_deref())
            })
            .collect()
    }

    fn count_on(rows: &BTreeMap<String, Option<String>>, on: &str) -> usize {
        rows.values().filter(|v| v.as_deref() == Some(on)).count()
    }

    /// Every move is counted once, by why it was made.
    #[test]
    fn moves_are_counted_by_cause() {
        let current = [
            row("died", Some("x")),
            row("drained", Some("d")),
            row("evened", Some("a")),
            row("ordered", Some("x")),
            row("pinned", Some("a")),
            row("unfit", Some("a")),
            row("kept", Some("b")),
            row("new", None),
            row("stranded", Some("a")),
            row("same", Some("a")),
        ];
        let mut planned = current.to_vec();
        planned[6].instance_id = Some("a".into());
        let moved = |scene: &str, cause: &str| Move {
            scenes: vec![scene.into()],
            cause: cause.into(),
            from: "a".into(),
            to: "b".into(),
            from_before: 0.0,
            from_after: 0.0,
            to_before: 0.0,
            to_after: 0.0,
            drains: false,
            abandonable: false,
            time: None,
            slots: vec![],
        };
        let mut set: Vec<Assignment> = current
            .iter()
            .map(|a| row(&a.scene_id, Some("b")))
            .collect();
        set[6] = row("kept", Some("a"));
        set[8] = row("stranded", None);
        set[9] = row("same", Some("a"));
        let decision = Decision {
            set,
            moves: vec![moved("evened", REBALANCE)],
            ordered: vec![moved("ordered", MANUAL), moved("pinned", PIN)],
            ..Decision::default()
        };
        let leaving = BTreeMap::from([
            ("x".to_string(), Leaving::Died),
            ("d".to_string(), Leaving::Drained),
        ]);
        let (moves, given_up) = moves_by_cause(&decision, true, &current, &planned, &leaving);
        let expected = Moves {
            failover: 1,
            drain: 1,
            rebalance: 1,
            manual: 1,
            pin: 1,
            unfit: 1,
        };
        assert_eq!((moves, given_up), (expected, 1));
        // Only listed: whatever moved it, it wasn't rebalancing.
        let (moves, _) = moves_by_cause(&decision, false, &current, &planned, &leaving);
        assert_eq!((moves.rebalance, moves.unfit), (0, 2));
    }

    /// Rebalancing converges: one move a round from the most loaded
    /// instance, until the spread is within the threshold, then nothing
    /// (no ping-pong); a new member takes scenes over.
    #[test]
    fn rebalancing_converges_and_stops() {
        let members = [sized("a", 4.0, 10_000.0), sized("b", 4.0, 10_000.0)];
        let scenes: Vec<Needs> = (0..6).map(|i| scene(&format!("s{i}"), 2)).collect();
        let known: BTreeMap<String, Load> =
            (0..6).map(|i| (format!("s{i}"), cpu(0.5, 10.0))).collect();
        // All on a: 3 of 4 cores, b idle.
        let mut rows: BTreeMap<String, Option<String>> = (0..6)
            .map(|i| (format!("s{i}"), Some("a".to_string())))
            .collect();
        let d = rebalanced(
            &aged(&rows, 3_600_000),
            &members,
            &scenes,
            &known,
            &auto(false),
        );
        let gap = d.imbalance.clone().unwrap();
        assert_eq!((gap.highest.as_str(), gap.lowest.as_str()), ("a", "b"));
        assert!((gap.spread - 0.75).abs() < 1e-9, "{gap:?}");
        assert_eq!(d.moves.len(), 1, "planned");
        assert!(d.set.is_empty(), "not sustained: nothing moves yet");
        let mut rounds = 0;
        loop {
            let d = rebalanced(
                &aged(&rows, 3_600_000),
                &members,
                &scenes,
                &known,
                &auto(true),
            );
            if d.set.is_empty() {
                break;
            }
            assert_eq!(d.moves.len(), 1, "one move a round");
            assert!(d.set.iter().all(|a| a.cause.as_deref() == Some(REBALANCE)));
            rows = after(&aged(&rows, 3_600_000), &d);
            rounds += 1;
            assert!(rounds <= 6, "converges");
        }
        assert_eq!(
            (count_on(&rows, "a"), count_on(&rows, "b")),
            (3, 3),
            "{rows:?}"
        );
        // Settled: more rounds change nothing.
        for _ in 0..3 {
            let d = rebalanced(
                &aged(&rows, 3_600_000),
                &members,
                &scenes,
                &known,
                &auto(true),
            );
            assert!(d.set.is_empty() && d.moves.is_empty(), "{d:?}");
        }
        // A third member joins: it takes scenes over, down to the threshold.
        let three = [
            members[0].clone(),
            members[1].clone(),
            sized("c", 4.0, 10_000.0),
        ];
        for _ in 0..6 {
            let d = rebalanced(
                &aged(&rows, 3_600_000),
                &three,
                &scenes,
                &known,
                &auto(true),
            );
            rows = after(&aged(&rows, 3_600_000), &d);
        }
        assert_eq!(count_on(&rows, "c"), 2, "{rows:?}");
    }

    /// Hours of rounds with every scene's load wobbling by a quarter, on
    /// instances of three sizes: scenes spread by size, nothing goes back
    /// where it came from, and then nothing moves at all.
    #[test]
    fn noise_moves_nothing_back_and_forth() {
        const ROUND_MS: i64 = 5_000;
        const SUSTAIN_MS: i64 = 120_000;
        let members = [
            sized("big", 8.0, 80_000.0),
            sized("mid", 4.0, 40_000.0),
            sized("small", 2.0, 20_000.0),
        ];
        let ids: Vec<String> = (0..14).map(|i| format!("s{i:02}")).collect();
        let scenes: Vec<Needs> = ids.iter().map(|id| scene(id, 2)).collect();
        for seed in 1..=5u64 {
            // A small generator of our own: the same run every time.
            let mut x = seed;
            let mut wobble = || {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                0.75 + (x % 1_000) as f64 / 2_000.0
            };
            let mut on: BTreeMap<String, (String, i64)> = ids
                .iter()
                .map(|id| (id.clone(), ("small".to_string(), 0)))
                .collect();
            let mut over_since = None;
            let mut made: Vec<(i64, Move)> = vec![];
            for round in 0..4_000 {
                let now = round * ROUND_MS;
                let known: BTreeMap<String, Load> = ids
                    .iter()
                    .map(|id| (id.clone(), cpu(0.5 * wobble(), 100.0)))
                    .collect();
                let current: Vec<Assignment> = on
                    .iter()
                    .map(|(s, (at, since))| Assignment {
                        age_ms: Some(now - since),
                        ..row(s, Some(at))
                    })
                    .collect();
                let rebalance = Rebalance {
                    cooldown_ms: 1_800_000,
                    ..auto(over_since.is_some_and(|t| now - t >= SUSTAIN_MS))
                };
                let d = rebalanced(&current, &members, &scenes, &known, &rebalance);
                if d.imbalance.as_ref().unwrap().spread > rebalance.threshold {
                    over_since.get_or_insert(now);
                } else {
                    over_since = None;
                }
                for a in &d.set {
                    on.insert(a.scene_id.clone(), (a.instance_id.clone().unwrap(), now));
                }
                if !d.set.is_empty() {
                    made.extend(d.moves.into_iter().map(|m| (now, m)));
                }
            }
            let count = |at: &str| on.values().filter(|(i, _)| i == at).count();
            // 7 cores' worth over 14: 8 / 4 / 2 scenes is even.
            let counts = [count("big"), count("mid"), count("small")];
            assert!(
                (7..=9).contains(&counts[0])
                    && (3..=5).contains(&counts[1])
                    && (1..=3).contains(&counts[2]),
                "by size: {counts:?}"
            );
            let mut left: std::collections::HashSet<(String, String)> = Default::default();
            for (_, m) in &made {
                for s in &m.scenes {
                    assert!(!left.contains(&(s.clone(), m.to.clone())), "back: {m:?}");
                    left.insert((s.clone(), m.from.clone()));
                }
            }
            let last = made.last().unwrap().0;
            assert!(
                made.len() <= ids.len() && last < 3_600_000,
                "{} moves, the last after {} s",
                made.len(),
                last / 1_000
            );
        }
    }

    /// What stays put: scenes within their cooldown, scenes a move would
    /// lose something of (unless allowed), and nothing below the threshold;
    /// `max_moves` bounds a round; `suggest` and `off` move nothing.
    #[test]
    fn what_rebalancing_leaves_alone() {
        use crate::modules::scene::mobility::{Mobility, NodeMobility};
        let members = [sized("a", 4.0, 10_000.0), sized("b", 4.0, 10_000.0)];
        let mut scenes: Vec<Needs> = (0..4).map(|i| scene(&format!("s{i}"), 2)).collect();
        let known: BTreeMap<String, Load> =
            (0..4).map(|i| (format!("s{i}"), cpu(0.5, 10.0))).collect();
        let rows: BTreeMap<String, Option<String>> = (0..4)
            .map(|i| (format!("s{i}"), Some("a".to_string())))
            .collect();
        let old = aged(&rows, 3_600_000);
        // Recently placed: within the cooldown.
        let d = rebalanced(&aged(&rows, 1_000), &members, &scenes, &known, &auto(true));
        assert!(d.moves.is_empty() && d.set.is_empty(), "{d:?}");
        // Below the threshold.
        let wide = Rebalance {
            threshold: 0.6,
            ..auto(true)
        };
        assert!(
            rebalanced(&old, &members, &scenes, &known, &wide)
                .moves
                .is_empty()
        );
        // Several a round.
        let more = Rebalance {
            max_moves: 5,
            ..auto(true)
        };
        let d = rebalanced(&old, &members, &scenes, &known, &more);
        assert_eq!(d.moves.len(), 2, "until within the threshold: {d:?}");
        // suggest / off.
        let suggest = Rebalance {
            mode: RebalanceMode::Suggest,
            ..auto(true)
        };
        let d = rebalanced(&old, &members, &scenes, &known, &suggest);
        assert_eq!(d.moves.len(), 1);
        assert!(d.set.is_empty(), "suggested only");
        let off = Rebalance {
            mode: RebalanceMode::Off,
            ..auto(true)
        };
        assert!(
            rebalanced(&old, &members, &scenes, &known, &off)
                .moves
                .is_empty()
        );
        // Lossy and not allowed: pinned. Every scene so: nothing moves.
        let lossy = |allowed: bool, mobility: Mobility| {
            crate::modules::scene::mobility::scene(vec![NodeMobility {
                node_id: "n".into(),
                name: None,
                mobility,
                reasons: vec![],
                allowed,
            }])
        };
        for s in &mut scenes {
            s.mobility = lossy(false, Mobility::Lossy);
        }
        assert!(
            rebalanced(&old, &members, &scenes, &known, &auto(true))
                .moves
                .is_empty()
        );
        // Allowed: moves, nothing to give up.
        scenes[0].mobility = lossy(true, Mobility::Lossy);
        let d = rebalanced(&old, &members, &scenes, &known, &auto(true));
        assert_eq!(d.moves[0].scenes, ["s0"]);
        assert!(d.moves[0].drains && !d.moves[0].abandonable);
        // Drainable, losses not allowed: moves, abandonable.
        scenes[0].mobility = lossy(false, Mobility::Drainable);
        let d = rebalanced(&old, &members, &scenes, &known, &auto(true));
        assert_eq!(d.moves[0].scenes, ["s0"]);
        assert!(d.moves[0].drains && d.moves[0].abandonable);
        assert!(d.set[0].abandonable, "{:?}", d.set);
    }

    /// Tunnel partners move one by one, the move parting fewer of them
    /// first when loads gain alike; a move never goes against a preferred
    /// label.
    #[test]
    fn partners_and_preferences_when_rebalancing() {
        let members = [sized("a", 4.0, 10_000.0), sized("b", 4.0, 10_000.0)];
        let mut scenes: Vec<Needs> = (0..4).map(|i| scene(&format!("s{i}"), 2)).collect();
        scenes[0].tunnels = ["t".to_string()].into();
        scenes[1].tunnels = ["t".to_string()].into();
        let known: BTreeMap<String, Load> =
            (0..4).map(|i| (format!("s{i}"), cpu(0.75, 10.0))).collect();
        let rows: BTreeMap<String, Option<String>> = (0..4)
            .map(|i| (format!("s{i}"), Some("a".to_string())))
            .collect();
        let old = aged(&rows, 3_600_000);
        let d = rebalanced(&old, &members, &scenes, &known, &auto(true));
        assert_eq!(d.moves.len(), 1);
        // Any one evens it out as well (2.25 / 0.75): one without a partner.
        assert_eq!(d.moves[0].scenes, ["s2"], "{:?}", d.moves);
        // Two moves: the partners stay together.
        let two = Rebalance {
            max_moves: 2,
            ..auto(true)
        };
        let d = rebalanced(&old, &members, &scenes, &known, &two);
        let moved: Vec<&str> = d.moves.iter().map(|m| m.scenes[0].as_str()).collect();
        assert_eq!(moved, ["s2", "s3"], "{:?}", d.moves);
        // Preferring a's label: they stay.
        let with_label = [
            Candidate {
                base: Load::default(),
                caps: member("a", &[("zone", "x")], &[]).caps,
                ..sized("a", 4.0, 10_000.0)
            },
            sized("b", 4.0, 10_000.0),
        ];
        for s in &mut scenes {
            s.selectors = vec![Selector {
                group: "g".into(),
                labels: [("zone".to_string(), "x".to_string())].into(),
                required: false,
                weight: 1,
            }];
        }
        assert!(
            rebalanced(&old, &with_label, &scenes, &known, &auto(true))
                .moves
                .is_empty()
        );
    }

    /// A move given up goes back to the instance still holding the scene's
    /// lease at that epoch; one that no longer applies is just dropped.
    #[test]
    fn abandoned_moves_go_back() {
        let moved = Assignment {
            cause: Some(REBALANCE.into()),
            abandonable: true,
            age_ms: Some(5_000),
            ..row("s1", Some("b"))
        };
        let current = [moved.clone(), row("s2", Some("b"))];
        let abandon = |scene: &str, epoch: i64| AbandonRow {
            scene_id: scene.into(),
            instance_id: "a".into(),
            epoch,
            age_ms: 10,
        };
        let holders = BTreeMap::from([
            ("s1".to_string(), ("a".to_string(), 7)),
            ("s2".to_string(), ("a".to_string(), 3)),
        ]);
        let (out, handled) =
            take_abandons(&current, &[abandon("s1", 7), abandon("s2", 3)], &holders);
        assert_eq!(handled, ["s1", "s2"]);
        assert_eq!(out[0].instance_id.as_deref(), Some("a"));
        assert_eq!((out[0].cause.clone(), out[0].age_ms), (None, Some(0)));
        assert_eq!(out[1], current[1], "not a rebalance: left");
        // Another epoch: someone took it over meanwhile.
        let (out, _) = take_abandons(&current, &[abandon("s1", 6)], &holders);
        assert_eq!(out[0], moved);
        // The plan keeps it on a, and writes that (the cooldown restarts).
        let members = [sized("a", 4.0, 10_000.0), sized("b", 4.0, 10_000.0)];
        let (out, _) = take_abandons(&current, &[abandon("s1", 7)], &holders);
        let mut d = rebalanced(
            &out,
            &members,
            &[scene("s1", 1), scene("s2", 1)],
            &BTreeMap::new(),
            &auto(true),
        );
        include_changes(&mut d, &out, &current);
        assert_eq!(after(&current, &d)["s1"].as_deref(), Some("a"));
        assert!(
            d.set
                .iter()
                .any(|a| a.scene_id == "s1" && a.cause.is_none())
        );
    }

    /// A new scene goes where it leaves the lowest share: the instance with
    /// room in the dimension it uses, not the one with fewer scenes.
    #[test]
    fn scenes_go_where_their_load_fits_best() {
        let members = [sized("a", 4.0, 10_000.0), sized("b", 4.0, 10_000.0)];
        let known = BTreeMap::from([
            ("busy".to_string(), cpu(3.0, 100.0)),
            ("idle1".to_string(), cpu(0.1, 10.0)),
            ("idle2".to_string(), cpu(0.1, 10.0)),
            ("new".to_string(), cpu(1.0, 100.0)),
        ]);
        let current = [
            row("busy", Some("a")),
            row("idle1", Some("b")),
            row("idle2", Some("b")),
        ];
        let scenes = [
            scene("busy", 2),
            scene("idle1", 2),
            scene("idle2", 2),
            scene("new", 2),
        ];
        let d = rebalanced(&current, &members, &scenes, &known, &Rebalance::OFF);
        let rows = after(&current, &d);
        assert_eq!(
            rows["new"].as_deref(),
            Some("b"),
            "b has fewer cores in use"
        );
        assert_eq!(rows["busy"].as_deref(), Some("a"), "placed ones stay");

        // A bigger instance takes more: shares, not sums.
        let members = [sized("small", 2.0, 10_000.0), sized("big", 4.0, 10_000.0)];
        let known: BTreeMap<String, Load> =
            (0..6).map(|i| (format!("s{i}"), cpu(1.0, 100.0))).collect();
        let scenes: Vec<Needs> = (0..6).map(|i| scene(&format!("s{i}"), 2)).collect();
        let rows = after(
            &[],
            &rebalanced(&[], &members, &scenes, &known, &Rebalance::OFF),
        );
        let on_big = rows
            .values()
            .filter(|v| v.as_deref() == Some("big"))
            .count();
        assert_eq!(on_big, 4, "twice the cores, twice the scenes: {rows:?}");

        // The dominant dimension counts: b's cores are free, its events
        // aren't.
        let members = [sized("a", 8.0, 10_000.0), sized("b", 8.0, 1_000.0)];
        let known = BTreeMap::from([
            ("chatty".to_string(), cpu(0.1, 900.0)),
            ("new".to_string(), cpu(0.1, 500.0)),
            ("heavy".to_string(), cpu(6.0, 10.0)),
        ]);
        let current = [row("chatty", Some("b")), row("heavy", Some("a"))];
        let scenes = [scene("chatty", 2), scene("heavy", 2), scene("new", 2)];
        let rows = after(
            &current,
            &rebalanced(&current, &members, &scenes, &known, &Rebalance::OFF),
        );
        assert_eq!(
            rows["new"].as_deref(),
            Some("a"),
            "b would be at 140 % of its events, a at 76 % of its cores"
        );
    }

    /// Unmeasured scenes are estimated by their nodes from the measured
    /// ones; preferred selectors still come first; larger units first.
    #[test]
    fn estimates_and_preferences_with_load() {
        let members = [sized("a", 4.0, 10_000.0), sized("b", 4.0, 10_000.0)];
        // Measured: 1 core per node.
        let known = BTreeMap::from([(
            "m".to_string(),
            Load {
                nodes: 1.0,
                cpu_cores: 1.0,
                ..Load::default()
            },
        )]);
        let current = [row("m", Some("a"))];
        // Two unmeasured: the 3-node one (3 cores) is placed first, on b;
        // the 1-node one then fits better on a (2 of 4) than b (4 of 4).
        let scenes = [scene("m", 1), scene("big", 3), scene("small", 1)];
        let rows = after(
            &current,
            &rebalanced(&current, &members, &scenes, &known, &Rebalance::OFF),
        );
        assert_eq!(rows["big"].as_deref(), Some("b"), "{rows:?}");
        assert_eq!(rows["small"].as_deref(), Some("a"), "{rows:?}");

        // A preferred label beats a lower load.
        let mut fav = scene("fav", 1);
        fav.selectors = vec![Selector {
            group: "g".into(),
            labels: [("zone".to_string(), "x".to_string())].into(),
            required: false,
            weight: 1,
        }];
        let members = [
            Candidate {
                base: Load::default(),
                caps: member("a", &[("zone", "x")], &[]).caps,
                ..sized("a", 4.0, 10_000.0)
            },
            sized("b", 4.0, 10_000.0),
        ];
        let rows = after(
            &current,
            &rebalanced(
                &current,
                &members,
                &[scene("m", 1), fav],
                &known,
                &Rebalance::OFF,
            ),
        );
        assert_eq!(rows["fav"].as_deref(), Some("a"), "{rows:?}");
    }

    fn member(id: &str, labels: &[(&str, &str)], devices: &[&str]) -> Candidate {
        let mut caps = Capabilities::of_platform("linux", "x86_64");
        caps.labels = labels
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        caps.devices = devices
            .iter()
            .map(|d| Device {
                class: "camera".into(),
                name: d.to_string(),
                label: None,
            })
            .collect();
        Candidate {
            base: Load::default(),
            id: id.into(),
            caps,
            features: ["mapping-lua".to_string()].into(),
            capacity: Capacity::default(),
            taints: vec![],
        }
    }

    fn scene(id: &str, nodes: usize) -> Needs {
        Needs {
            scene_id: id.into(),
            nodes,
            ..Needs::default()
        }
    }

    /// A scene's row as the plan writes it: one slot on `instance`.
    fn row(scene: &str, instance: Option<&str>) -> Assignment {
        Assignment {
            scene_id: scene.into(),
            instance_id: instance.map(str::to_string),
            problem: None,
            assign_time: None,
            hosts: instance
                .map(|i| slots::HostSlots {
                    instance_id: i.into(),
                    slots: vec![slots::SlotRange::new(0, 1).unwrap()],
                })
                .into_iter()
                .collect(),
            ..Default::default()
        }
    }

    /// The rows after applying a decision to `current`.
    fn after(current: &[Assignment], d: &Decision) -> BTreeMap<String, Option<String>> {
        let mut rows: BTreeMap<String, Option<String>> = current
            .iter()
            .map(|a| (a.scene_id.clone(), a.instance_id.clone()))
            .collect();
        for a in &d.set {
            rows.insert(a.scene_id.clone(), a.instance_id.clone());
        }
        for r in &d.remove {
            rows.remove(r);
        }
        rows
    }

    /// How long the assigner's rounds take at 500 instances (on request:
    /// `cargo test --release -p flwrs-app assigner_rounds_at_500 -- --ignored --nocapture`).
    #[test]
    #[ignore = "a measurement, run on request"]
    fn assigner_rounds_at_500_instances() {
        let members: Vec<Candidate> = (0..500)
            .map(|i| {
                member(
                    &format!("i{i:03}"),
                    &[("zone", ["a", "b", "c"][i % 3])],
                    &[],
                )
            })
            .collect();
        for scenes_count in [2_000usize, 10_000] {
            let scenes: Vec<Needs> = (0..scenes_count)
                .map(|i| scene(&format!("s{i:05}"), 3 + i % 7))
                .collect();
            let known = BTreeMap::new();
            let started = std::time::Instant::now();
            let first = super::plan(
                &[],
                &members,
                &scenes,
                &known,
                &Rebalance::OFF,
                &Orders::default(),
            );
            let placing = started.elapsed();
            let current: Vec<Assignment> = first
                .set
                .iter()
                .map(|a| Assignment {
                    age_ms: Some(3_600_000),
                    ..a.clone()
                })
                .collect();
            let started = std::time::Instant::now();
            let steady = super::plan(
                &current,
                &members,
                &scenes,
                &known,
                &auto(true),
                &Orders::default(),
            );
            let steady_time = started.elapsed();
            // One instance gone: its scenes placed elsewhere.
            let left: Vec<Candidate> = members[1..].to_vec();
            let started = std::time::Instant::now();
            let failover = super::plan(
                &current,
                &left,
                &scenes,
                &known,
                &auto(true),
                &Orders::default(),
            );
            let failover_time = started.elapsed();
            println!(
                "500 instances, {scenes_count} scenes: first placement {placing:?} ({} rows), a steady round {steady_time:?} ({} changed), a failover round {failover_time:?} ({} changed)",
                first.set.len(),
                steady.set.len(),
                failover.set.len()
            );
        }
    }

    #[test]
    fn scenes_spread_and_stay() {
        let members = [
            member("a", &[], &[]),
            member("b", &[], &[]),
            member("c", &[], &[]),
        ];
        let scenes: Vec<Needs> = (0..6).map(|i| scene(&format!("s{i}"), 1 + i % 2)).collect();
        let d = plan(&[], &members, &scenes);
        let rows = after(&[], &d);
        let mut per: BTreeMap<String, usize> = BTreeMap::new();
        for i in rows.values() {
            *per.entry(i.clone().unwrap()).or_default() += 1;
        }
        assert_eq!(
            per.values().copied().collect::<Vec<_>>(),
            vec![2, 2, 2],
            "{rows:?}"
        );
        // Applied: nothing more to do.
        let current: Vec<Assignment> = rows.iter().map(|(s, i)| row(s, i.as_deref())).collect();
        assert!(plan(&current, &members, &scenes).is_empty());
        // A member leaves: only its scenes move, to the others.
        let gone = rows["s0"].clone().unwrap();
        let left: Vec<Candidate> = members.iter().filter(|m| m.id != gone).cloned().collect();
        let d = plan(&current, &left, &scenes);
        assert_eq!(d.set.len(), 2, "{d:?}");
        assert!(
            d.set
                .iter()
                .all(|a| a.instance_id.as_deref() != Some(gone.as_str()))
        );
        // A new member takes nothing over (sticky), but gets new scenes.
        let rows2 = after(&current, &d);
        let current2: Vec<Assignment> = rows2.iter().map(|(s, i)| row(s, i.as_deref())).collect();
        let mut more = scenes.clone();
        more.push(scene("s9", 1));
        let d = plan(&current2, &members, &more);
        assert_eq!(d.set, vec![row("s9", Some(&gone))]);
        // A disabled scene's row goes.
        let d = plan(&current2, &left, &scenes[1..]);
        assert_eq!(d.remove, vec!["s0".to_string()]);
    }

    /// A cool scene: nodes by id with their replica counts.
    fn cool(id: &str, nodes: &[(&str, u32)]) -> Needs {
        Needs {
            cool: Some(
                nodes
                    .iter()
                    .map(|(n, r)| crate::modules::scene::placement::NodeNeeds {
                        node_id: n.to_string(),
                        replicas: *r,
                        max_replicas: *r,
                        target_backlog: None,
                        partitions: None,
                        single: false,
                        needs: scene(id, 1),
                    })
                    .collect(),
            ),
            ..scene(id, nodes.len())
        }
    }

    fn replicas_of(d: &Decision, scene: &str) -> BTreeMap<String, Vec<String>> {
        d.set
            .iter()
            .find(|a| a.scene_id == scene)
            .expect("a row")
            .replicas
            .iter()
            .map(|n| (n.node_id.clone(), n.instances.clone()))
            .collect()
    }

    #[test]
    fn cool_nodes_place_their_replicas_apart() {
        let members = [
            member("a", &[], &[]),
            member("b", &[], &[]),
            member("c", &[], &[]),
        ];
        let mut needy = cool("cool", &[("src", 1), ("work", 3), ("sink", 2)]);
        // The sink needs a label only `c` has.
        needy.cool.as_mut().unwrap()[2].needs.selectors = vec![Selector {
            group: "g".into(),
            labels: [("zone".to_string(), "x".to_string())].into(),
            required: true,
            weight: 1,
        }];
        let mut members = members.to_vec();
        members[2] = member("c", &[("zone", "x")], &[]);
        let d = plan(&[], &members, &[needy.clone(), scene("hot", 1)]);
        let r = replicas_of(&d, "cool");
        assert_eq!(r["src"].len(), 1);
        let mut work = r["work"].clone();
        work.sort();
        assert_eq!(work, ["a", "b", "c"], "one replica per instance");
        assert_eq!(r["sink"], ["c"], "only c fits");
        let row = d.set.iter().find(|a| a.scene_id == "cool").unwrap();
        assert!(row.hosts.is_empty());
        assert!(
            row.problem
                .as_deref()
                .is_some_and(|p| p.contains("node sink: 1 of its 2 replicas can run")),
            "{row:?}"
        );
        assert_eq!(
            row.instance_id.as_deref(),
            r["src"].first().map(String::as_str)
        );
        // Applied: nothing more to do, and replicas stay where they run.
        let mut current: Vec<Assignment> = d.set.clone();
        assert!(plan(&current, &members, &[needy.clone(), scene("hot", 1)]).is_empty());
        // An instance leaves: only what ran there moves.
        let gone = &r["src"][0];
        let left: Vec<Candidate> = members.iter().filter(|m| m.id != *gone).cloned().collect();
        let d = plan(&current, &left, &[needy.clone(), scene("hot", 1)]);
        let r2 = replicas_of(&d, "cool");
        assert!(r2["src"].iter().all(|i| i != gone) && r2["src"].len() == 1);
        assert_eq!(r2["work"].len(), 2);
        assert!(r2["work"].iter().all(|i| r["work"].contains(i)));
        // A scene turned hot gets a slot map instead.
        current = d.set.clone();
        let d = plan(&current, &left, &[scene("cool", 3), scene("hot", 1)]);
        let row = d.set.iter().find(|a| a.scene_id == "cool").unwrap();
        assert!(row.replicas.is_empty() && !row.hosts.is_empty(), "{row:?}");
    }

    #[test]
    fn cool_scenes_refuse_moves() {
        let members = [member("a", &[], &[]), member("b", &[], &[])];
        let orders = Orders {
            moves: [("cool".to_string(), Target::instance("b"))].into(),
            ..Orders::default()
        };
        let d = super::plan(
            &[],
            &members,
            &[cool("cool", &[("n", 1)])],
            &BTreeMap::new(),
            &Rebalance::OFF,
            &orders,
        );
        assert!(
            d.refused
                .iter()
                .any(|(s, why)| s == "cool" && why.contains("cool")),
            "{d:?}"
        );
    }

    #[test]
    fn needs_filter_and_tunnels_pack() {
        let members = [
            member("a", &[("site", "plant-1")], &["/dev/video0"]),
            member("b", &[("site", "plant-2")], &[]),
        ];
        let mut cam = scene("cam", 3);
        cam.devices.insert(("camera".into(), "/dev/video0".into()));
        cam.tunnels.insert("t1".into());
        let mut far = scene("far", 1);
        far.tunnels.insert("t1".into());
        let mut site2 = scene("site2", 1);
        site2.selectors.push(Selector {
            group: "g".into(),
            labels: BTreeMap::from([("site".into(), "plant-2".into())]),
            required: true,
            weight: 1,
        });
        let mut prefer = scene("prefer", 1);
        prefer.selectors.push(Selector {
            group: "g".into(),
            labels: BTreeMap::from([("site".into(), "plant-1".into())]),
            required: false,
            weight: 1,
        });
        let mut nowhere = scene("nowhere", 1);
        nowhere
            .devices
            .insert(("camera".into(), "/dev/video7".into()));
        let rows = after(
            &[],
            &plan(&[], &members, &[cam, far, site2, prefer, nowhere.clone()]),
        );
        assert_eq!(rows["cam"].as_deref(), Some("a"));
        assert_eq!(
            rows["far"].as_deref(),
            Some("a"),
            "preferring its tunnel partner's instance"
        );
        assert_eq!(rows["site2"].as_deref(), Some("b"));
        assert_eq!(
            rows["prefer"].as_deref(),
            Some("a"),
            "preferred over less load"
        );
        assert_eq!(rows["nowhere"], None);
        let d = plan(&[], &members, &[nowhere]);
        let problem = d.set[0].problem.clone().unwrap();
        assert!(problem.contains("/dev/video7 not declared"), "{problem}");
        // Its owner no longer fits (the device went): it moves, or nowhere.
        let mut cam = scene("cam", 1);
        cam.devices.insert(("camera".into(), "/dev/video0".into()));
        let d = plan(
            &[row("cam", Some("a"))],
            &[member("a", &[], &[]), member("b", &[], &["/dev/video0"])],
            &[cam],
        );
        assert_eq!(d.set, vec![row("cam", Some("b"))]);
    }

    fn camera(scene: &str, name: &str) -> (String, Resource) {
        (
            scene.to_string(),
            Resource {
                resource_type: crate::modules::reservations::ResourceType::Device,
                class: Some("camera".into()),
                key: name.into(),
            },
        )
    }

    #[test]
    fn scenes_holding_the_same_device_go_apart() {
        let members = [
            member("a", &[], &["/dev/video0"]),
            member("b", &[], &["/dev/video0"]),
        ];
        let with_cam = |id: &str| {
            let mut s = scene(id, 1);
            s.devices.insert(("camera".into(), "/dev/video0".into()));
            s.exclusive.push(camera(id, "/dev/video0"));
            s
        };
        // Both on a now: the first stays, the second moves.
        let current = [row("c1", Some("a")), row("c2", Some("a"))];
        let d = plan(&current, &members, &[with_cam("c1"), with_cam("c2")]);
        let rows = after(&current, &d);
        assert_eq!(rows["c1"].as_deref(), Some("a"));
        assert_eq!(rows["c2"].as_deref(), Some("b"));
        // A third has nowhere to go, and says why.
        let d = plan(
            &[],
            &members,
            &[with_cam("c1"), with_cam("c2"), with_cam("c3")],
        );
        let third = d.set.iter().find(|a| a.instance_id.is_none()).unwrap();
        let problem = third.problem.clone().unwrap();
        assert!(
            problem.contains("a: scene c1 holds camera device \"/dev/video0\"")
                && problem.contains("b: scene c2 holds"),
            "{problem}"
        );
        // Tunnel partners holding the same device: apart, like any.
        let (mut t1, mut t2) = (with_cam("t1"), with_cam("t2"));
        t1.tunnels.insert("x".into());
        t2.tunnels.insert("x".into());
        let rows = after(&[], &plan(&[], &members, &[t1, t2]));
        assert_eq!(rows["t1"].as_deref(), Some("a"));
        assert_eq!(rows["t2"].as_deref(), Some("b"));
    }

    #[test]
    fn settings_needs_place_scenes_or_are_preferred() {
        let mut gpu = member("gpu", &[], &[]);
        gpu.caps.accelerators.insert("ort-gpu".into(), "1".into());
        let members = [member("a", &[], &[]), gpu];
        let with = |id: &str, falls_back: bool| {
            let mut s = scene(id, 1);
            s.settings.push((
                "node n".into(),
                flwrs_plugin::package::Needed {
                    pointer: "/device".into(),
                    value: "gpu".into(),
                    any_of: vec![
                        serde_json::from_value(serde_json::json!(
                            {"accelerators": {"ort-gpu": "*"}}
                        ))
                        .unwrap(),
                    ],
                    falls_back,
                },
            ));
            s
        };
        // Loaded so that spreading alone would pick a.
        let current = [row("x1", Some("gpu")), row("x2", Some("gpu"))];
        let scenes = [
            scene("x1", 1),
            scene("x2", 1),
            with("needs", false),
            with("prefers", true),
        ];
        let rows = after(&current, &plan(&current, &members, &scenes));
        assert_eq!(rows["needs"].as_deref(), Some("gpu"));
        assert_eq!(rows["prefers"].as_deref(), Some("gpu"));
        // Nowhere to meet it: a need is unschedulable, a preference isn't.
        let rows = after(
            &[],
            &plan(
                &[],
                &members[..1],
                &[with("needs", false), with("prefers", true)],
            ),
        );
        assert_eq!(rows["needs"], None);
        assert_eq!(rows["prefers"].as_deref(), Some("a"));
        let d = plan(&[], &members[..1], &[with("needs", false)]);
        let problem = d.set[0].problem.clone().unwrap();
        assert!(
            problem.contains("node n: device gpu needs accelerator ort-gpu"),
            "{problem}"
        );
    }

    /// A cluster of mixed builds (an upgrade, or flavours): a scene using a
    /// build feature goes only where it's advertised, and stays put there;
    /// with nowhere advertising it, it's unschedulable and says why.
    #[test]
    fn build_features_are_needs() {
        let mut old = member("old", &[], &[]);
        old.features.clear();
        let members = [old, member("new", &[], &[])];
        let mut lua = scene("lua", 1);
        lua.features.insert("mapping-lua".into());
        // Sticky on an instance that lacks it: moved.
        let current = [row("lua", Some("old"))];
        let rows = after(&current, &plan(&current, &members, &[lua.clone()]));
        assert_eq!(rows["lua"].as_deref(), Some("new"));
        let d = plan(&[], &members[..1], &[lua]);
        assert_eq!(d.set[0].instance_id, None);
        let problem = d.set[0].problem.clone().unwrap();
        assert!(
            problem.contains("old: a build with feature mapping-lua"),
            "{problem}"
        );
    }

    fn ordering(
        current: &[Assignment],
        members: &[Candidate],
        scenes: &[Needs],
        rebalance: &Rebalance,
        orders: &Orders,
    ) -> Decision {
        super::plan(
            current,
            members,
            scenes,
            &BTreeMap::new(),
            rebalance,
            orders,
        )
    }

    fn zone(name: &str) -> Target {
        Target {
            instance: None,
            requires: Some(flwrs_plugin::package::targets::Requires {
                labels: [("zone".to_string(), name.to_string())].into(),
                ..Default::default()
            }),
        }
    }

    /// An order moves its scene whatever the load, to the instance named or
    /// the best of a group; it's refused, and the scene stays, when nothing
    /// there can run it.
    #[test]
    fn orders_are_carried_out_or_refused() {
        let members = [
            member("a", &[("zone", "x")], &[]),
            member("b", &[("zone", "y")], &[]),
            member("c", &[("zone", "y")], &["/dev/video0"]),
        ];
        let mut scenes: Vec<Needs> = (1..=3).map(|i| scene(&format!("s{i}"), 1)).collect();
        // s3 can only run on c.
        scenes[2].devices = [("camera".to_string(), "/dev/video0".to_string())].into();
        let current = [
            row("s1", Some("a")),
            row("s2", Some("b")),
            row("s3", Some("c")),
        ];
        let order = |scene: &str, target: Target| Orders {
            moves: [(scene.to_string(), target)].into(),
            ..Orders::default()
        };
        let run = |orders: &Orders| ordering(&current, &members, &scenes, &Rebalance::OFF, orders);
        let d = run(&order("s1", Target::instance("b")));
        assert_eq!(d.set.len(), 1, "{:?}", d.set);
        assert_eq!(
            (d.set[0].instance_id.as_deref(), d.set[0].cause.as_deref()),
            (Some("b"), Some(MANUAL))
        );
        assert!(!d.set[0].abandonable);
        assert_eq!(
            (d.ordered[0].from.as_str(), d.ordered[0].to.as_str()),
            ("a", "b")
        );
        // A group: one of its instances; on one already, it stays.
        let d = run(&order("s1", zone("y")));
        assert!(matches!(d.ordered[0].to.as_str(), "b" | "c"));
        let d = run(&order("s2", zone("y")));
        assert!(d.ordered.is_empty(), "{:?}", d.ordered);
        // Can't: it doesn't fit, there's no such instance, it isn't enabled.
        for (orders, why) in [
            (order("s3", Target::instance("a")), "camera"),
            (
                order("s1", Target::instance("z")),
                "no live, active instance",
            ),
            (order("s9", Target::instance("a")), "isn't enabled"),
        ] {
            let d = run(&orders);
            assert!(d.is_empty(), "{:?}", d.set);
            assert!(d.refused[0].1.contains(why), "{:?}", d.refused);
        }
    }

    /// A pin: placed there, failing over when it can't be, back once settled,
    /// never rebalanced out of it, but within it.
    #[test]
    fn pins_hold_fail_over_and_return() {
        let a = member("a", &[("zone", "x")], &[]);
        let b = member("b", &[("zone", "y")], &[]);
        let scenes = [scene("s1", 1)];
        let orders = Orders {
            pins: [("s1".to_string(), Target::instance("b"))].into(),
            settle_ms: 1_000,
            ..Orders::default()
        };
        let both = [a.clone(), b.clone()];
        let on = |current: &[Assignment], members: &[Candidate]| {
            let d = ordering(current, members, &scenes, &Rebalance::OFF, &orders);
            (after(current, &d)["s1"].clone().unwrap(), d)
        };
        assert_eq!(on(&[], &both).0, "b");
        assert_eq!(on(&[row("s1", Some("b"))], std::slice::from_ref(&a)).0, "a");
        let there = |age| {
            [Assignment {
                age_ms: Some(age),
                ..row("s1", Some("a"))
            }]
        };
        assert_eq!(on(&there(500), &both).0, "a", "not settled yet");
        let (to, d) = on(&there(1_000), &both);
        assert_eq!(to, "b");
        assert_eq!(d.ordered[0].cause, PIN);

        // Four scenes on a, b and c empty: none leaves its pin.
        let members = [
            sized("a", 4.0, 10_000.0),
            sized("b", 4.0, 10_000.0),
            sized("c", 4.0, 10_000.0),
        ]
        .map(|mut m| {
            let zone = if m.id == "c" { "y" } else { "x" };
            m.caps.labels = [("zone".to_string(), zone.to_string())].into();
            m
        });
        let scenes: Vec<Needs> = (0..4).map(|i| scene(&format!("s{i}"), 1)).collect();
        let known: BTreeMap<String, Load> =
            (0..4).map(|i| (format!("s{i}"), cpu(0.9, 10.0))).collect();
        let rows = (0..4)
            .map(|i| (format!("s{i}"), Some("a".to_string())))
            .collect();
        let pass = |target: Target| {
            let orders = Orders {
                pins: (0..4).map(|i| (format!("s{i}"), target.clone())).collect(),
                ..Orders::default()
            };
            super::plan(
                &aged(&rows, 0),
                &members,
                &scenes,
                &known,
                &Rebalance::out_of_band(0.2),
                &orders,
            )
        };
        assert!(pass(Target::instance("a")).moves.is_empty());
        let moves = pass(zone("x")).moves;
        assert!(!moves.is_empty() && moves.iter().all(|m| m.to == "b"));
    }

    /// The pass an operator asks for: as many moves as it takes at once,
    /// recently placed scenes too, but not those that would lose something.
    #[test]
    fn an_out_of_band_pass_lifts_the_waits_only() {
        let members = [sized("a", 4.0, 10_000.0), sized("b", 4.0, 10_000.0)];
        let mut scenes: Vec<Needs> = (0..6).map(|i| scene(&format!("s{i}"), 1)).collect();
        let known: BTreeMap<String, Load> =
            (0..6).map(|i| (format!("s{i}"), cpu(0.6, 10.0))).collect();
        let rows = (0..6)
            .map(|i| (format!("s{i}"), Some("a".to_string())))
            .collect();
        let pass = |scenes: &[Needs]| {
            rebalanced(
                &aged(&rows, 0),
                &members,
                scenes,
                &known,
                &Rebalance::out_of_band(0.2),
            )
        };
        let d = pass(&scenes);
        assert_eq!(d.moves.len(), 3, "{:?}", d.moves);
        assert_eq!(d.set.len(), 3);
        assert!(d.set.iter().all(|a| a.cause.as_deref() == Some(REBALANCE)));
        // Spread over two empty instances, not piled on the first.
        let three = [
            sized("a", 4.0, 10_000.0),
            sized("b", 4.0, 10_000.0),
            sized("c", 4.0, 10_000.0),
        ];
        let d = rebalanced(
            &aged(&rows, 0),
            &three,
            &scenes,
            &known,
            &Rebalance::out_of_band(0.1),
        );
        let placed = after(&aged(&rows, 0), &d);
        assert_eq!(
            ["a", "b", "c"].map(|m| count_on(&placed, m)),
            [2, 2, 2],
            "{:?}",
            d.moves
        );
        for s in &mut scenes {
            s.mobility.may_rebalance = false;
        }
        assert!(pass(&scenes).moves.is_empty());
    }

    fn tainted(id: &str, taints: &[(&str, TaintEffect)]) -> Candidate {
        Candidate {
            base: Load::default(),
            taints: taints
                .iter()
                .map(|(k, e)| Taint {
                    key: k.to_string(),
                    value: None,
                    effect: *e,
                })
                .collect(),
            ..member(id, &[], &[])
        }
    }

    fn tolerating(id: &str, key: &str) -> Needs {
        Needs {
            tolerations: vec![flwrs_types::groups::Toleration {
                key: key.into(),
                value: None,
                effect: None,
            }],
            ..scene(id, 1)
        }
    }

    fn placed_on(d: &Decision, scene: &str) -> Option<String> {
        d.set
            .iter()
            .find(|a| a.scene_id == scene)
            .and_then(|a| a.instance_id.clone())
    }

    fn problem_of(d: &Decision, scene: &str) -> String {
        d.set
            .iter()
            .find(|a| a.scene_id == scene)
            .and_then(|a| a.problem.clone())
            .unwrap_or_default()
    }

    /// `no_schedule` keeps new scenes off unless they tolerate it, but
    /// leaves those already there; `no_execute` moves them off too;
    /// `prefer_no_schedule` only ranks.
    #[test]
    fn taints_and_tolerations() {
        use TaintEffect::*;
        let gpu = tainted("a", &[("gpu", NoSchedule)]);
        let b = member("b", &[], &[]);
        let scenes = [scene("s1", 1), tolerating("s2", "gpu")];
        let d = plan(&[], &[gpu.clone(), b.clone()], &scenes);
        assert_eq!(placed_on(&d, "s1").as_deref(), Some("b"));
        assert_eq!(
            placed_on(&d, "s2").as_deref(),
            Some("a"),
            "the tolerating one may go there"
        );
        // Already there: it stays under no_schedule, moves under no_execute.
        let current = [row("s1", Some("a"))];
        let d = plan(&current, &[gpu.clone(), b.clone()], &scenes[..1]);
        assert!(d.set.is_empty(), "{d:?}");
        let evicting = tainted("a", &[("gpu", NoExecute)]);
        let d = plan(&current, &[evicting.clone(), b.clone()], &scenes[..1]);
        assert_eq!(placed_on(&d, "s1").as_deref(), Some("b"));
        // Nowhere else: unplaced, with the reason.
        let d = plan(&[], std::slice::from_ref(&gpu), &scenes[..1]);
        assert_eq!(placed_on(&d, "s1"), None);
        assert!(
            problem_of(&d, "s1").contains("a: taint gpu:no_schedule not tolerated"),
            "{d:?}"
        );
        // prefer_no_schedule: elsewhere while it can, even if busier.
        let soft = tainted("a", &[("gpu", PreferNoSchedule)]);
        let busy = [row("x1", Some("b")), row("x2", Some("b"))];
        let many = [scene("x1", 1), scene("x2", 1), scene("s1", 1)];
        let d = plan(&busy, &[soft.clone(), b.clone()], &many);
        assert_eq!(placed_on(&d, "s1").as_deref(), Some("b"));
        let d = plan(&[], &[soft], &scenes[..1]);
        assert_eq!(placed_on(&d, "s1").as_deref(), Some("a"));
        // An order to a tainted instance is refused.
        let orders = Orders {
            moves: [("s1".to_string(), Target::instance("a"))].into(),
            ..Orders::default()
        };
        let d = ordering(
            &[row("s1", Some("b"))],
            &[gpu, b],
            &scenes[..1],
            &Rebalance::OFF,
            &orders,
        );
        let (_, why) = &d.refused[0];
        assert!(why.contains("taint gpu:no_schedule not tolerated"), "{why}");
    }

    /// Preferred selectors count by their weights.
    #[test]
    fn preferences_are_weighed() {
        let a = member("a", &[("zone", "x")], &[]);
        let b = member("b", &[("disk", "ssd")], &[]);
        let mut s = scene("s1", 1);
        let pref = |group: &str, k: &str, v: &str, weight| Selector {
            group: group.into(),
            labels: [(k.to_string(), v.to_string())].into(),
            required: false,
            weight,
        };
        s.selectors = vec![pref("z", "zone", "x", 1), pref("d", "disk", "ssd", 5)];
        let d = plan(&[], &[a.clone(), b.clone()], std::slice::from_ref(&s));
        assert_eq!(placed_on(&d, "s1").as_deref(), Some("b"));
        s.selectors = vec![pref("z", "zone", "x", 7), pref("d", "disk", "ssd", 5)];
        let d = plan(&[], &[a, b], &[s]);
        assert_eq!(placed_on(&d, "s1").as_deref(), Some("a"));
    }

    /// Requests fit what's left of an instance's capacity, or the scene
    /// waits.
    #[test]
    fn requests_fit_the_capacity_left() {
        let members = [sized("a", 2.0, 10_000.0), sized("b", 2.0, 10_000.0)];
        let wants = |id: &str, cpu: f64| Needs {
            requests: Requested {
                cpu,
                memory_bytes: 0,
            },
            ..scene(id, 1)
        };
        let scenes = [
            wants("s1", 1.5),
            wants("s2", 1.5),
            wants("s3", 1.5),
            wants("s4", 0.5),
        ];
        let d = plan(&[], &members, &scenes);
        let on: BTreeSet<_> = ["s1", "s2"].iter().map(|s| placed_on(&d, s)).collect();
        assert_eq!(on.len(), 2, "apart: {d:?}");
        assert_eq!(placed_on(&d, "s3"), None);
        assert!(
            problem_of(&d, "s3").contains("it requests 1.5 cores, 0.5 left"),
            "{d:?}"
        );
        assert!(placed_on(&d, "s4").is_some(), "the small one fits");
        // Memory, where the capacity knows it.
        let big = Needs {
            requests: Requested {
                cpu: 0.0,
                memory_bytes: 2 << 30,
            },
            ..scene("m", 1)
        };
        let d = plan(&[], &members, &[big]);
        assert!(
            problem_of(&d, "m").contains("it requests 2048 MiB of memory, 1024 MiB left"),
            "{d:?}"
        );
    }

    fn tagged(id: &str, tags: &[&str]) -> Needs {
        Needs {
            tags: tags.iter().map(|t| t.to_string()).collect(),
            ..scene(id, 1)
        }
    }

    fn apart(tags: &[&str], required: bool) -> Apart {
        Apart {
            group: "g".into(),
            tags: tags.iter().map(|t| t.to_string()).collect(),
            required,
            weight: 1,
        }
    }

    /// Required anti-affinity holds both ways; a preferred one gives way;
    /// `with` draws a scene to its tagged partners.
    #[test]
    fn affinity_and_anti_affinity() {
        let members = [member("a", &[], &[]), member("b", &[], &[])];
        let current = [row("db", Some("a"))];
        // Kept away from the database.
        let mut web = tagged("web", &[]);
        web.apart = vec![apart(&["db"], true)];
        let scenes = [tagged("db", &["db"]), web.clone()];
        let busy = [
            row("db", Some("a")),
            row("x", Some("b")),
            row("y", Some("b")),
        ];
        let more = [
            tagged("db", &["db"]),
            scene("x", 1),
            scene("y", 1),
            web.clone(),
        ];
        let d = plan(&busy, &members, &more);
        assert_eq!(
            placed_on(&d, "web").as_deref(),
            Some("b"),
            "even onto the busier one"
        );
        // Both ways: the database keeps away from web scenes.
        let mut db = tagged("db", &[]);
        db.apart = vec![apart(&["web"], true)];
        let d = plan(
            &[
                row("w", Some("a")),
                row("x", Some("b")),
                row("y", Some("b")),
            ],
            &members,
            &[
                tagged("w", &["web"]),
                scene("x", 1),
                scene("y", 1),
                tagged("new", &["web"]),
            ],
        );
        assert!(placed_on(&d, "new").is_some(), "no rule: anywhere");
        let d = plan(
            &[
                row("db", Some("a")),
                row("x", Some("b")),
                row("y", Some("b")),
            ],
            &members,
            &[
                db.clone(),
                scene("x", 1),
                scene("y", 1),
                tagged("new", &["web"]),
            ],
        );
        assert_eq!(placed_on(&d, "new").as_deref(), Some("b"), "{d:?}");
        // Required and nowhere else: unplaced; preferred: placed.
        let one = [member("a", &[], &[])];
        let d = plan(&current, &one, &scenes);
        assert!(
            problem_of(&d, "web").contains("scene db tagged db runs there"),
            "{d:?}"
        );
        let mut soft = web.clone();
        soft.apart = vec![apart(&["db"], false)];
        let d = plan(&current, &one, &[tagged("db", &["db"]), soft.clone()]);
        assert_eq!(placed_on(&d, "web").as_deref(), Some("a"));
        let d = plan(
            &busy,
            &members,
            &[tagged("db", &["db"]), scene("x", 1), scene("y", 1), soft],
        );
        assert_eq!(
            placed_on(&d, "web").as_deref(),
            Some("b"),
            "preferably apart"
        );
        // With: beside the cache, though the other is emptier.
        let mut app = scene("app", 1);
        app.with = vec![With {
            group: "g".into(),
            tags: ["cache".to_string()].into(),
            weight: 1,
        }];
        let d = plan(
            &[row("c", Some("b")), row("x", Some("b"))],
            &members,
            &[tagged("c", &["cache"]), scene("x", 1), app],
        );
        assert_eq!(placed_on(&d, "app").as_deref(), Some("b"));
    }

    /// Spread over a label's values: required keeps the skew within
    /// bounds, preferred leans towards the emptiest value.
    #[test]
    fn spread_over_a_label() {
        let members = [
            member("a", &[("zone", "x")], &[]),
            member("b", &[("zone", "x")], &[]),
            member("c", &[("zone", "y")], &[]),
        ];
        let ha = |id: &str, required: bool| Needs {
            spread: vec![SpreadRule {
                group: "g".into(),
                label: "zone".into(),
                among: "ha".into(),
                max_skew: 1,
                required,
                weight: 1,
            }],
            ..tagged(id, &["ha"])
        };
        let current = [row("h1", Some("a"))];
        // Without it, the emptiest instance by id: b (zone x).
        let d = plan(
            &current,
            &members,
            &[tagged("h1", &["ha"]), tagged("h2", &["ha"])],
        );
        assert_eq!(placed_on(&d, "h2").as_deref(), Some("b"));
        for required in [true, false] {
            let d = plan(
                &current,
                &members,
                &[ha("h1", required), ha("h2", required)],
            );
            assert_eq!(
                placed_on(&d, "h2").as_deref(),
                Some("c"),
                "required: {required}"
            );
        }
        // Required, and zone y gone: it can't go to x (2 against 0).
        let d = plan(&current, &members[..2], &[ha("h1", true), ha("h2", true)]);
        assert!(placed_on(&d, "h2").is_some(), "one value left: no skew");
        let unlabelled = [members[0].clone(), member("d", &[], &[])];
        let d = plan(&current, &unlabelled, &[ha("h1", true), ha("h2", true)]);
        assert_eq!(placed_on(&d, "h2").as_deref(), Some("a"), "not d: no zone");
        // x runs two, y none: a third may only go to y.
        let two = [row("h1", Some("a")), row("h2", Some("b"))];
        let three = [ha("h1", true), ha("h2", true), ha("h3", true)];
        let d = plan(&two, &members, &three);
        assert_eq!(placed_on(&d, "h3").as_deref(), Some("c"));
        let d = plan(&two, &members[..2], &three);
        assert!(
            placed_on(&d, "h3").is_some(),
            "zone y gone: one value, no skew"
        );
    }

    /// A held pin doesn't fail over: the scene waits for its target.
    /// A partitioned scene: its slots spread over up to `max` hosts (the
    /// placed instance holding slot 0), kept as they are while nothing
    /// changes, spread again over those left when one goes, and unplaced
    /// below `min`.
    #[test]
    fn partitioned_scenes_spread_their_slots() {
        use slots::{HostSlots, Layout, SlotRange};
        let r = |a, b| SlotRange::new(a, b).unwrap();
        let mut hot = scene("hot", 2);
        hot.layout = Layout {
            slots: 8,
            min_hosts: 2,
            max_hosts: 3,
        };
        let members: Vec<Candidate> = ["a", "b", "c", "d"]
            .iter()
            .map(|id| member(id, &[], &[]))
            .collect();
        let d = plan(&[], &members, std::slice::from_ref(&hot));
        let a = &d.set[0];
        assert_eq!(a.hosts.len(), 3, "{a:?}");
        assert_eq!(slots::host_of(&a.hosts, 0), a.instance_id.as_deref());
        let total: u32 = a.hosts.iter().map(|h| slots::count(&h.slots)).sum();
        assert_eq!(total, 8);
        // Nothing changes: nothing written.
        let d2 = plan(
            std::slice::from_ref(a),
            &members,
            std::slice::from_ref(&hot),
        );
        assert!(d2.set.is_empty(), "{d2:?}");
        // One host goes: those left keep what they had; its slots go to
        // them and to the fourth instance, taking its place.
        let gone = a.hosts[1].instance_id.clone();
        let left: Vec<Candidate> = members.iter().filter(|m| m.id != gone).cloned().collect();
        let d3 = plan(std::slice::from_ref(a), &left, std::slice::from_ref(&hot));
        let b = &d3.set[0];
        assert_eq!(b.hosts.len(), 3, "{b:?}");
        for h in &a.hosts {
            if h.instance_id != gone {
                let now = b.slots_of(&h.instance_id);
                assert!(slots::subtract(&h.slots, &now).is_empty(), "{b:?}");
            }
        }
        // Fewer instances than `min`: nowhere, saying why.
        let d4 = plan(&[], &members[..1], std::slice::from_ref(&hot));
        assert_eq!(d4.set[0].instance_id, None);
        assert!(
            d4.set[0]
                .problem
                .as_deref()
                .is_some_and(|p| p.contains("at least 2")),
            "{d4:?}"
        );
        // A scene without partitioning: one slot on its instance.
        let d5 = plan(&[], &members, &[scene("cold", 1)]);
        assert_eq!(
            d5.set[0].hosts,
            vec![HostSlots {
                instance_id: d5.set[0].instance_id.clone().unwrap(),
                slots: vec![r(0, 1)],
            }]
        );
    }

    #[test]
    fn busy_slots_move_to_another_host_by_load() {
        use crate::modules::cluster::balance::{HostFigures, SlotRate};
        use slots::{HostSlots, Layout, SlotRange};
        let r = |a, b| SlotRange::new(a, b).unwrap();
        let mut hot = scene("hot", 2);
        hot.layout = Layout {
            slots: 8,
            min_hosts: 2,
            max_hosts: 2,
        };
        let rate = |events| SlotRate {
            events_per_second: events,
            bytes_per_second: 0.0,
        };
        // a carries most of it: slot 0 is busy, its other three alike.
        hot.hosts = BTreeMap::from([
            (
                "a".to_string(),
                HostFigures {
                    load: cpu(1.6, 120.0),
                    slots: (0..4)
                        .map(|s| (s, rate(if s == 0 { 90.0 } else { 10.0 })))
                        .collect(),
                },
            ),
            (
                "b".to_string(),
                HostFigures {
                    load: cpu(0.4, 40.0),
                    slots: (4..8).map(|s| (s, rate(10.0))).collect(),
                },
            ),
        ]);
        let members = [sized("a", 4.0, 1e6), sized("b", 4.0, 1e6)];
        let map = |a: Vec<SlotRange>, b: Vec<SlotRange>| {
            vec![
                HostSlots {
                    instance_id: "a".into(),
                    slots: a,
                },
                HostSlots {
                    instance_id: "b".into(),
                    slots: b,
                },
            ]
        };
        let row = |age| Assignment {
            scene_id: "hot".into(),
            instance_id: Some("a".into()),
            age_ms: Some(age),
            hosts: map(vec![r(0, 4)], vec![r(4, 8)]),
            ..Assignment::default()
        };
        let known = BTreeMap::from([("hot".to_string(), cpu(2.0, 160.0))]);
        let scenes = [hot];
        // The map stays as it is (not spread again by count) while nothing
        // moves.
        let d = rebalanced(&[row(1 << 30)], &members, &scenes, &known, &Rebalance::OFF);
        assert!(d.set.is_empty(), "{d:?}");
        // a's three quiet slots go to b, its busy one stays: a 1.2 of 4
        // cores, b 0.8.
        let d = rebalanced(&[row(1 << 30)], &members, &scenes, &known, &auto(true));
        assert_eq!(d.moves.len(), 1, "{d:?}");
        let m = &d.moves[0];
        assert_eq!((m.from.as_str(), m.to.as_str()), ("a", "b"));
        assert_eq!(m.slots, vec![r(1, 4)]);
        assert!((m.from_after - 0.3).abs() < 1e-9, "{m:?}");
        assert_eq!(d.set.len(), 1, "{d:?}");
        assert_eq!(d.set[0].hosts, map(vec![r(0, 1)], vec![r(1, 8)]));
        assert_eq!(d.set[0].instance_id.as_deref(), Some("a"));
        assert_eq!(d.set[0].cause.as_deref(), Some(REBALANCE));
        // Only listed until it lasted; not within the cooldown.
        let d = rebalanced(&[row(1 << 30)], &members, &scenes, &known, &auto(false));
        assert_eq!(d.moves.len(), 1);
        assert!(d.set.is_empty(), "{d:?}");
        let d = rebalanced(&[row(1_000)], &members, &scenes, &known, &auto(true));
        assert!(d.moves.is_empty(), "{d:?}");
    }

    #[test]
    fn held_pins_wait_for_their_target() {
        let members = [member("b", &[], &[])];
        let pinned = |held: bool| Orders {
            pins: [("s1".to_string(), Target::instance("a"))].into(),
            held: if held {
                ["s1".to_string()].into()
            } else {
                BTreeSet::new()
            },
            ..Orders::default()
        };
        let current = [row("s1", Some("a"))];
        let d = ordering(
            &current,
            &members,
            &[scene("s1", 1)],
            &Rebalance::OFF,
            &pinned(false),
        );
        assert_eq!(placed_on(&d, "s1").as_deref(), Some("b"), "fails over");
        let d = ordering(
            &current,
            &members,
            &[scene("s1", 1)],
            &Rebalance::OFF,
            &pinned(true),
        );
        assert_eq!(placed_on(&d, "s1"), None);
        assert!(
            problem_of(&d, "s1").contains("held on instance a, and there's no live, active one"),
            "{d:?}"
        );
        // Running elsewhere, it goes back as soon as it can.
        let both = [member("a", &[], &[]), member("b", &[], &[])];
        let d = ordering(
            &[row("s1", Some("b"))],
            &both,
            &[scene("s1", 1)],
            &Rebalance::OFF,
            &pinned(true),
        );
        assert_eq!(placed_on(&d, "s1").as_deref(), Some("a"));
    }
}
