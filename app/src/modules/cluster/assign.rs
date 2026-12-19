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
use super::balance::{Estimate, Load, scene_load, shares};
use super::capacity::Capacity;
pub(crate) use super::config::RebalanceMode;
use super::orders::Orders;
use crate::modules::reservations::Resource;
use crate::modules::scene::mobility::Mobility;
use crate::modules::scene::placement::{Needs, exclusive_clash, nowhere};
use flwrs_plugin::package::Capabilities;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// A live, active instance as the assigner sees it.
#[derive(Debug, Clone)]
pub(crate) struct Candidate {
    pub id: String,
    pub caps: Capabilities,
    /// The build features it advertises.
    pub features: BTreeSet<String>,
    /// What it may use (an instance advertising none: the default).
    pub capacity: Capacity,
}

/// What to write.
#[derive(Debug, Default, PartialEq)]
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
}

/// Moves that gain less than this (in share) aren't worth making.
const MIN_GAIN: f64 = 0.01;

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
        .map(|m| (m.id.as_str(), Carried::default()))
        .collect();
    let mut want: BTreeMap<&str, Want> = BTreeMap::new();

    struct Unit<'a> {
        scenes: Vec<&'a Needs>,
        needs: Needs,
        load: Load,
    }
    let units: Vec<Unit> = scenes
        .iter()
        .map(|s| Unit {
            scenes: vec![s],
            needs: s.clone(),
            load: cost[s.scene_id.as_str()],
        })
        .collect();
    // How many of a unit's tunnel partners are placed on a member so far.
    let partners_on = |unit: &Unit, m: &Candidate, want: &BTreeMap<&str, Want>| -> usize {
        scenes
            .iter()
            .filter(|o| {
                unit.scenes.iter().all(|s| s.scene_id != o.scene_id)
                    && !o.tunnels.is_disjoint(&unit.needs.tunnels)
                    && want
                        .get(o.scene_id.as_str())
                        .and_then(|w| w.instance_id.as_deref())
                        == Some(m.id.as_str())
            })
            .count()
    };
    // What the scenes placed so far hold exclusively, per member: a unit
    // holding an overlapping device or local path goes elsewhere.
    type Held<'a> = BTreeMap<&'a str, Vec<(String, Resource)>>;
    let mut held: Held = BTreeMap::new();
    let clash = |unit: &Unit, m: &Candidate, held: &Held| {
        held.get(m.id.as_str())
            .and_then(|h| exclusive_clash(&unit.needs.exclusive, h))
    };
    let fits = |unit: &Unit, m: &Candidate, held: &Held| {
        unit.needs.unmet(&m.caps, true).is_empty()
            && unit.needs.missing_features(Some(&m.features)).is_empty()
            && clash(unit, m, held).is_none()
    };
    // Where each unit was placed (by index).
    let mut placed: BTreeMap<usize, &str> = BTreeMap::new();

    // The best member for a unit among those `among` allows (by index):
    // where it's pinned, then preferred, then with its partners, then where
    // its load leaves the lowest share.
    let best_of = |ix: usize,
                   among: &dyn Fn(&Candidate) -> bool,
                   load: &BTreeMap<&str, Carried>,
                   want: &BTreeMap<&str, Want>,
                   held: &Held|
     -> Option<usize> {
        let unit: &Unit = &units[ix];
        let pin = orders.pins.get(&unit.scenes[0].scene_id);
        let after = |m: &Candidate| {
            let c = load[m.id.as_str()];
            let mut total = c.load;
            total.add(&unit.load);
            let share = shares(c.scenes + unit.scenes.len() as u64, total, &m.capacity).dominant;
            (
                (
                    pin.is_some_and(|p| p.matches(m)),
                    unit.needs.preference(&m.caps),
                    partners_on(unit, m, want),
                ),
                share,
                c,
            )
        };
        members
            .iter()
            .enumerate()
            .filter(|(_, m)| among(m) && fits(unit, m, held))
            .map(|(i, m)| (i, m, after(m)))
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
        let on = members
            .iter()
            .find(|m| a.instance_id.as_deref() == Some(m.id.as_str()))?;
        let settled = a.age_ms.is_none_or(|age| age >= orders.settle_ms);
        (!pin.matches(on) && settled).then_some((pin, PIN))
    };
    let mut order: Vec<usize> = (0..units.len()).collect();
    order.sort_by_key(|&ix| target_of(ix).map(|(_, cause)| cause == PIN));
    let mut ordered: Vec<(usize, &str, &str, &'static str)> = vec![];
    let mut refused = vec![];
    for scene in orders.moves.keys() {
        if !scenes.iter().any(|s| s.scene_id == *scene) {
            refused.push((scene.clone(), "the scene isn't enabled".to_string()));
        }
    }

    // Sticky: kept where it runs now, if that still fits.
    let mut pending = vec![];
    for ix in order {
        let unit = &units[ix];
        let current = current_of(ix).and_then(|id| members.iter().find(|m| m.id == id));
        let mut cause = None;
        let mut keep = None;
        if let Some((target, why)) = target_of(ix) {
            // Already on one of the target's: it stays there.
            let to = current
                .filter(|m| target.matches(m) && fits(unit, m, &held))
                .or_else(|| {
                    best_of(ix, &|m| target.matches(m), &load, &want, &held).map(|i| &members[i])
                });
            match to {
                Some(m) => {
                    if let Some(from) = current.filter(|c| c.id != m.id) {
                        ordered.push((ix, from.id.as_str(), m.id.as_str(), why));
                    }
                    cause = Some(why);
                    keep = Some(m);
                }
                None if why == MANUAL => {
                    let mut whys = vec![];
                    for m in members.iter().filter(|m| target.matches(m)) {
                        let mut unmet = unit.needs.unmet(&m.caps, true);
                        unmet.extend(unit.needs.missing_features(Some(&m.features)));
                        unmet.extend(clash(unit, m, &held));
                        whys.push(format!("{}: {}", m.id, unmet.join(", ")));
                    }
                    refused.push((
                        unit.scenes[0].scene_id.clone(),
                        if whys.is_empty() {
                            format!("there's no live, active {}", target.group())
                        } else {
                            format!("it can't run there: {}", whys.join("; "))
                        },
                    ));
                }
                None => {}
            }
        }
        let keep = keep.or_else(|| current.filter(|m| fits(unit, m, &held)));
        match keep {
            Some(m) => {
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
                placed.insert(ix, m.id.as_str());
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
        let best = best_of(ix, &|_| true, &load, &want, &held).map(|i| &members[i]);
        match best {
            Some(m) => {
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
                placed.insert(ix, m.id.as_str());
            }
            None => {
                let caps: Vec<(String, Capabilities)> = members
                    .iter()
                    .map(|m| (m.id.clone(), m.caps.clone()))
                    .collect();
                let features: crate::modules::scene::placement::Features = members
                    .iter()
                    .map(|m| (m.id.clone(), m.features.clone()))
                    .collect();
                let problem = if nowhere(&unit.needs, &caps, Some(&features)).is_none() {
                    // Every fitting member runs a scene holding what it holds.
                    let why: Vec<String> = members
                        .iter()
                        .filter_map(|m| clash(unit, m, &held).map(|c| format!("{}: {c}", m.id)))
                        .collect();
                    format!(
                        "every live instance that could run it runs a scene holding what it holds exclusively: {}",
                        why.join("; ")
                    )
                } else {
                    nowhere(&unit.needs, &caps, Some(&features))
                        .unwrap_or_else(|| "no live instance of the cluster can run it".into())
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

    // Rebalancing: from the most loaded instance, the unit whose move to
    // another lowers the higher of the two shares most, while the spread
    // stays over the threshold. Worked out on copies; kept in `auto` once
    // the imbalance lasted.
    let share_of = |m: &Candidate, c: &Carried| shares(c.scenes, c.load, &m.capacity).dominant;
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
            let member = |id: &str| members.iter().find(|m| m.id == id).expect("a member");
            let (from, to) = (member(from), member(to));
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
            }
        })
        .collect();
    let mut moves = vec![];
    if rebalance.mode != RebalanceMode::Off {
        let mut load = load.clone();
        let mut held = held.clone();
        let mut placed = placed.clone();
        let mut moved: BTreeSet<usize> = BTreeSet::new();
        while moves.len() < rebalance.max_moves {
            let Some(gap) = imbalance(&load) else { break };
            if gap.spread <= rebalance.threshold {
                break;
            }
            let from = members
                .iter()
                .find(|m| m.id == gap.highest)
                .expect("a member");
            let before = gap.highest_share;
            // Partners of a unit placed on a member (units are scenes, by
            // index): a move parting them counts against it.
            let partners_at = |ix: usize, on: &str, placed: &BTreeMap<usize, &str>| -> i64 {
                placed
                    .iter()
                    .filter(|&(&o, &at)| {
                        o != ix && at == on && !scenes[o].tunnels.is_disjoint(&scenes[ix].tunnels)
                    })
                    .count() as i64
            };
            let mut best: Option<(f64, i64, usize, &Candidate, f64, f64, f64)> = None;
            for (&ix, &on) in &placed {
                let unit = &units[ix];
                let id = &unit.scenes[0].scene_id;
                if on != from.id || moved.contains(&ix) || orders.moves.contains_key(id) {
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
                let from_after = shares(c.scenes.saturating_sub(n), rest, &from.capacity).dominant;
                // Its own holdings don't count against it where it is.
                let mut held_wo = held.clone();
                if let Some(h) = held_wo.get_mut(from.id.as_str()) {
                    h.retain(|(sid, _)| unit.scenes.iter().all(|s| s.scene_id != *sid));
                }
                for to in members {
                    if to.id == from.id
                        || pin.is_some_and(|p| !p.matches(to))
                        || !fits(unit, to, &held_wo)
                        || unit.needs.preference(&to.caps) < unit.needs.preference(&from.caps)
                    {
                        continue;
                    }
                    let t = load[to.id.as_str()];
                    let mut total = t.load;
                    total.add(&unit.load);
                    let to_before = share_of(to, &t);
                    let to_after = shares(t.scenes + n, total, &to.capacity).dominant;
                    let worst = from_after.max(to_after);
                    if worst >= before - MIN_GAIN {
                        continue;
                    }
                    // Partners left behind, less those joined.
                    let parts =
                        partners_at(ix, &from.id, &placed) - partners_at(ix, &to.id, &placed);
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
                            .then(to.id.cmp(&bto.id))
                            .is_lt(),
                    };
                    if better {
                        best = Some((worst, parts, ix, to, from_after, to_before, to_after));
                    }
                }
            }
            let Some((_, _, ix, to, from_after, to_before, to_after)) = best else {
                break;
            };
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
            placed.insert(ix, to.id.as_str());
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
            });
        }
        if rebalance.mode == RebalanceMode::Auto && rebalance.sustained {
            for m in &moves {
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
    for (scene_id, w) in want {
        let unchanged = now.get(scene_id).is_some_and(|a| {
            a.instance_id == w.instance_id
                && a.problem == w.problem
                && a.cause == w.cause
                && a.abandonable == w.abandonable
        });
        if !unchanged {
            decision.set.push(Assignment {
                scene_id: scene_id.to_string(),
                instance_id: w.instance_id,
                problem: w.problem,
                cause: w.cause,
                abandonable: w.abandonable,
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

/// Whether the scene drains before it moves.
fn drains(s: &Needs) -> bool {
    s.mobility.mobility != Mobility::Lossless
}

/// Adds `scenes`' loads to `instance`'s.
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
    use crate::modules::scene::placement::Selector;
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
        }];
        let members = [
            Candidate {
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
            id: id.into(),
            caps,
            features: ["mapping-lua".to_string()].into(),
            capacity: Capacity::default(),
        }
    }

    fn scene(id: &str, nodes: usize) -> Needs {
        Needs {
            scene_id: id.into(),
            nodes,
            ..Needs::default()
        }
    }

    fn row(scene: &str, instance: Option<&str>) -> Assignment {
        Assignment {
            scene_id: scene.into(),
            instance_id: instance.map(str::to_string),
            problem: None,
            assign_time: None,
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
        });
        let mut prefer = scene("prefer", 1);
        prefer.selectors.push(Selector {
            group: "g".into(),
            labels: BTreeMap::from([("site".into(), "plant-1".into())]),
            required: false,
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
            problem.contains("runs a scene holding what it holds exclusively")
                && problem.contains("camera device \"/dev/video0\""),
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
}
