//! Where a scene can run: what it needs of the machine that runs it, and
//! whether a machine has it. A scene runs whole on one machine (every local
//! node on it), so its needs are its local nodes' plugins' targets, the
//! devices they claim, and its `placement` groups' label selectors.
//!
//! On a single server the machine is this one; in a cluster the assigner
//! picks a live instance that meets them (`cluster/assign.rs`), and `check`
//! reports a scene no live instance can run.

use crate::modules::capabilities::fit_on;
use crate::modules::plugin::manifest::Manifest;
use crate::modules::reservations::Resource;
use flwrs_plugin::package::{Capabilities, Needed};
use flwrs_types::groups::{Group, Policy, Taint, TaintEffect, Toleration};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

/// A `placement` group's selector.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Selector {
    pub group: String,
    pub labels: BTreeMap<String, String>,
    /// Must hold; otherwise preferred.
    pub required: bool,
    /// How much a preferred one counts.
    pub weight: u32,
}

/// Keep away from instances running scenes with these tags (a `placement`
/// group's `apart_from`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Apart {
    pub group: String,
    pub tags: BTreeSet<String>,
    /// Never; otherwise preferably not (by `weight`).
    pub required: bool,
    pub weight: u32,
}

/// Prefer instances running scenes with these tags (`with`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct With {
    pub group: String,
    pub tags: BTreeSet<String>,
    pub weight: u32,
}

/// Spread with the scenes tagged `among` over the values of an instance
/// label (`spread`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SpreadRule {
    pub group: String,
    pub label: String,
    pub among: String,
    pub max_skew: u32,
    pub required: bool,
    pub weight: u32,
}

/// The label selectors of the scene's `placement` groups.
pub(crate) fn selectors(groups: &[Group]) -> Vec<Selector> {
    groups
        .iter()
        .filter_map(|g| match &g.policy {
            Policy::Placement(p) if !p.labels.is_empty() => Some(Selector {
                group: g.id.clone(),
                labels: p.labels.clone(),
                required: p.required,
                weight: p.weight.unwrap_or(1),
            }),
            _ => None,
        })
        .collect()
}

impl Selector {
    pub(crate) fn matches(&self, caps: &Capabilities) -> bool {
        self.labels
            .iter()
            .all(|(k, v)| caps.labels.get(k) == Some(v))
    }

    fn describe(&self) -> String {
        let labels: Vec<String> = self
            .labels
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        format!("labels {} (group {})", labels.join(", "), self.group)
    }
}

/// Cores and memory requested (`runtime.requests`, summed).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Requested {
    pub cpu: f64,
    pub memory_bytes: u64,
}

impl Requested {
    pub(crate) fn add(&mut self, other: &Requested) {
        self.cpu += other.cpu;
        self.memory_bytes = self.memory_bytes.saturating_add(other.memory_bytes);
    }

    #[cfg_attr(
        not(feature = "cluster"),
        allow(dead_code, reason = "the assigner's (cluster mode)")
    )]
    pub(crate) fn is_empty(&self) -> bool {
        self.cpu == 0.0 && self.memory_bytes == 0
    }
}

/// What a scene needs of the machine that runs it.
#[derive(Debug, Clone, Default)]
#[cfg_attr(
    not(feature = "cluster"),
    allow(dead_code, reason = "the scene id and spread are the assigner's")
)]
pub(crate) struct Needs {
    pub scene_id: String,
    /// Its nodes (the assigner's spread counts them).
    pub nodes: usize,
    /// Its local nodes' plugins, by id (those with targets matter).
    pub plugins: BTreeMap<String, Arc<Manifest>>,
    /// The devices its local nodes claim: (class, name).
    pub devices: BTreeSet<(String, String)>,
    /// What its local nodes hold exclusively on their machine (devices and
    /// local paths), by scene id: two scenes holding overlapping ones can't
    /// share an instance.
    pub exclusive: Vec<(String, Resource)>,
    /// What its local nodes' settings need (`x-flwrs-requires`), by node
    /// (`node <id>`): a need without fallback must hold, one with is a
    /// preference.
    pub settings: Vec<(String, Needed)>,
    pub selectors: Vec<Selector>,
    /// The taints it may be placed despite (its `placement` groups').
    pub tolerations: Vec<Toleration>,
    /// Its tags (`defaults.tags`), which other scenes' rules name.
    pub tags: BTreeSet<String>,
    pub apart: Vec<Apart>,
    pub with: Vec<With>,
    pub spread: Vec<SpreadRule>,
    /// What its nodes request of the instance, summed: cores, memory.
    pub requests: Requested,
    /// The broadcast ids of its tunnel nodes: the assigner prefers to put
    /// scenes sharing one on one instance.
    pub tunnels: BTreeSet<String>,
    /// The server's build features it uses (`mapping-lua` for Lua in its
    /// mappings or inject presets, `mapping-template`, `mapping-formats`,
    /// `remote` for remote nodes): in a cluster of mixed builds (an
    /// upgrade, flavours), only instances advertising them run it.
    pub features: BTreeSet<String>,
    /// What moving it would lose, and whether automatic rebalancing may
    /// (filled for the assigner's input only).
    pub mobility: super::mobility::SceneMobility,
    /// Its slots and how many hosts run them (`defaults.partitioning`).
    pub layout: crate::modules::slots::Layout,
    /// A partitioned scene's hosts as last measured: each one's part of
    /// its load and the rates of its slots (the assigner's input only).
    #[cfg(feature = "cluster")]
    pub hosts: BTreeMap<String, crate::modules::cluster::balance::HostFigures>,
    /// A cool scene: its nodes, each placed on its own (the assigner's
    /// input only; `None` for a hot scene).
    pub cool: Option<Vec<NodeNeeds>>,
}

/// A cool scene's node as the assigner places it: its own needs (the
/// scene's placement rules with its own plugin, devices, settings and
/// mappings), and how many replicas run, each on another instance.
#[cfg_attr(
    not(feature = "cluster"),
    allow(dead_code, reason = "the assigner's (cluster mode)")
)]
#[derive(Debug, Clone, Default)]
pub(crate) struct NodeNeeds {
    pub node_id: String,
    /// How many replicas run: `replicas.min`, or what autoscaling chose
    /// (the assigner sets it before placing).
    pub replicas: u32,
    /// The most autoscaling may run (`replicas.max`, else `min`).
    pub max_replicas: u32,
    /// The node's or the scene's `replicas.target_backlog` (none: the
    /// server's).
    pub target_backlog: Option<u64>,
    /// A keyed node's partition count (`config.delivery`).
    pub partitions: Option<u32>,
    /// A tunnel node: one replica, under a lease of its own (its one
    /// partition's).
    pub single: bool,
    pub needs: Needs,
}

/// The build features each live instance advertises, by instance id.
pub(crate) type Features = BTreeMap<String, BTreeSet<String>>;

impl Needs {
    /// The names of the labels that decide where it can run.
    pub(crate) fn label_names(&self) -> BTreeSet<String> {
        let groups = self.selectors.iter().map(|s| &s.labels);
        let settings = self.settings.iter().flat_map(|(_, n)| &n.any_of);
        let targets = self
            .plugins
            .values()
            .flat_map(|m| m.targets.iter().flatten())
            .map(|t| &t.requires);
        groups
            .chain(settings.chain(targets).map(|r| &r.labels))
            .flat_map(BTreeMap::keys)
            .cloned()
            .collect()
    }

    /// What `caps` lacks to run it; empty = it can. `devices`: whether
    /// claimed devices must be declared (in a cluster: that's how a scene
    /// finds its device's machine).
    pub(crate) fn unmet(&self, caps: &Capabilities, devices: bool) -> Vec<String> {
        let mut unmet = vec![];
        for (id, manifest) in &self.plugins {
            if let Err(no) = fit_on(manifest, caps) {
                unmet.push(format!("plugin {id}: {no}"));
            }
        }
        if devices {
            for (class, name) in &self.devices {
                if !caps
                    .devices
                    .iter()
                    .any(|d| &d.class == class && &d.name == name)
                {
                    unmet.push(format!("{class} device {name} not declared"));
                }
            }
        }
        for s in self.selectors.iter().filter(|s| s.required) {
            if !s.matches(caps) {
                unmet.push(s.describe());
            }
        }
        for (node, need) in self.settings.iter().filter(|(_, n)| !n.falls_back) {
            if let Some(why) = need.unmet(caps) {
                unmet.push(format!("{node}: {} needs {why}", need.describe()));
            }
        }
        unmet
    }

    /// The build features it uses that `have` lacks (`None`: not known, as
    /// on a single server, whose build refuses what it lacks when saving).
    pub(crate) fn missing_features(&self, have: Option<&BTreeSet<String>>) -> Vec<String> {
        let Some(have) = have else {
            return vec![];
        };
        self.features
            .iter()
            .filter(|f| !have.contains(*f))
            .map(|f| format!("a build with feature {f}"))
            .collect()
    }

    /// The weights of its preferred (not required) selectors `caps`
    /// matches, plus 1 for each settings' need with fallback it meets.
    #[cfg_attr(not(feature = "cluster"), allow(dead_code, reason = "the assigner's"))]
    pub(crate) fn preference(&self, caps: &Capabilities) -> u64 {
        self.selectors
            .iter()
            .filter(|s| !s.required && s.matches(caps))
            .map(|s| u64::from(s.weight))
            .sum::<u64>()
            + self
                .settings
                .iter()
                .filter(|(_, n)| n.falls_back && n.unmet(caps).is_none())
                .count() as u64
    }

    #[cfg_attr(
        not(feature = "cluster"),
        allow(dead_code, reason = "the assigner's (cluster mode)")
    )]
    /// Whether one of its tolerations tolerates `taint`.
    pub(crate) fn tolerates(&self, taint: &Taint) -> bool {
        self.tolerations.iter().any(|t| t.tolerates(taint))
    }

    #[cfg_attr(
        not(feature = "cluster"),
        allow(dead_code, reason = "the assigner's (cluster mode)")
    )]
    /// The taints of `taints` with one of `effects` it doesn't tolerate.
    pub(crate) fn untolerated<'a>(
        &self,
        taints: &'a [Taint],
        effects: &[TaintEffect],
    ) -> Vec<&'a Taint> {
        taints
            .iter()
            .filter(|t| effects.contains(&t.effect) && !self.tolerates(t))
            .collect()
    }
}

/// The first overlap between what `a` and `b` hold exclusively (other
/// scenes'), as `scene s holds …`.
#[cfg_attr(not(feature = "cluster"), allow(dead_code, reason = "the assigner's"))]
pub(crate) fn exclusive_clash(
    a: &[(String, Resource)],
    b: &[(String, Resource)],
) -> Option<String> {
    for (sa, ra) in a {
        for (sb, rb) in b {
            if sa != sb && ra.overlaps(rb) {
                let what = if ra == rb {
                    ra.describe()
                } else {
                    format!("{} (overlapping {})", rb.describe(), ra.describe())
                };
                return Some(format!("scene {sb} holds {what}"));
            }
        }
    }
    None
}

/// Why none of `members` (id, capabilities, the build features it
/// advertises; `None`: not checked) can run it, in one line; `None` when
/// one can.
pub(crate) fn nowhere<'a>(
    needs: &Needs,
    members: impl IntoIterator<Item = (&'a str, &'a Capabilities, Option<&'a BTreeSet<String>>)>,
) -> Option<String> {
    let mut why = vec![];
    for (id, caps, features) in members {
        let mut unmet = needs.unmet(caps, true);
        unmet.extend(needs.missing_features(features));
        if unmet.is_empty() {
            return None;
        }
        why.push((id, unmet.join(", ")));
    }
    Some(if why.is_empty() {
        "no live instance of the cluster to run it".into()
    } else {
        format!(
            "no live instance of the cluster can run it ({})",
            by_reason(why)
        )
    })
}

/// How many instances a reason names before it counts the rest.
const NAMED: usize = 3;
/// How many reasons a message gives.
const REASONS: usize = 10;

/// Instances and why each can't, as `a, b: why; c: another why`: a reason
/// several share is told once, naming the first few of them, so a large
/// cluster's message stays short.
pub(crate) fn by_reason<'a>(whys: impl IntoIterator<Item = (&'a str, String)>) -> String {
    let mut order: Vec<(String, Vec<&str>)> = vec![];
    let mut at: HashMap<String, usize> = HashMap::new();
    for (id, why) in whys {
        let i = *at.entry(why.clone()).or_insert_with(|| {
            order.push((why, vec![]));
            order.len() - 1
        });
        order[i].1.push(id);
    }
    let more = order.len().saturating_sub(REASONS);
    let mut parts: Vec<String> = order
        .iter()
        .take(REASONS)
        .map(|(why, ids)| {
            let named = ids[..ids.len().min(NAMED)].join(", ");
            match ids.len().saturating_sub(NAMED) {
                0 => format!("{named}: {why}"),
                rest => format!("{named} and {rest} more: {why}"),
            }
        })
        .collect();
    if more > 0 {
        parts.push(format!("{more} more reasons"));
    }
    parts.join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use flwrs_plugin::package::Device;
    use serde_json::json;

    fn caps(labels: &[(&str, &str)], devices: &[(&str, &str)]) -> Capabilities {
        let mut c = Capabilities::of_platform("linux", "x86_64");
        c.labels = labels
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        c.devices = devices
            .iter()
            .map(|(class, name)| Device {
                class: class.to_string(),
                name: name.to_string(),
                label: None,
            })
            .collect();
        c
    }

    #[test]
    fn needs_are_matched_against_a_machine() {
        let gpu: Manifest = serde_json::from_value(json!({
            "manifest_version": 3, "id": "gpu", "name": "G", "version": "1.0.0", "type": "SOURCE",
            "executable": "run", "payload_schemas": {"out": "o.json"},
            "targets": [{"key": "cuda", "dir": "t", "requires": {"accelerators": {"cuda": "12"}}}]
        }))
        .unwrap();
        let needs = Needs {
            scene_id: "s".into(),
            nodes: 2,
            plugins: BTreeMap::from([("gpu".to_string(), Arc::new(gpu))]),
            devices: BTreeSet::from([("camera".to_string(), "/dev/video0".to_string())]),
            exclusive: vec![],
            settings: vec![],
            features: BTreeSet::new(),
            mobility: Default::default(),
            selectors: vec![
                Selector {
                    group: "site".into(),
                    labels: BTreeMap::from([("site".into(), "plant-2".into())]),
                    required: true,
                    weight: 1,
                },
                Selector {
                    group: "fast".into(),
                    labels: BTreeMap::from([("disk".into(), "ssd".into())]),
                    required: false,
                    weight: 1,
                },
            ],
            tunnels: BTreeSet::new(),
            ..Needs::default()
        };
        let mut good = caps(
            &[("site", "plant-2"), ("disk", "ssd")],
            &[("camera", "/dev/video0")],
        );
        good.accelerators.insert("cuda".into(), "12.4".into());
        assert!(needs.unmet(&good, true).is_empty());
        assert_eq!(needs.preference(&good), 1);
        let bare = caps(&[("site", "plant-1")], &[]);
        let unmet = needs.unmet(&bare, true);
        assert_eq!(unmet.len(), 3, "{unmet:?}");
        assert!(unmet[1].contains("camera device /dev/video0"), "{unmet:?}");
        assert!(unmet[2].contains("site=plant-2 (group site)"), "{unmet:?}");
        // Devices needn't be declared where they aren't asked for.
        assert_eq!(needs.unmet(&bare, false).len(), 2);
        let members = vec![("a".to_string(), bare.clone()), ("b".to_string(), good)];
        let of = |members: &'_ [(String, Capabilities)]| {
            nowhere(
                &needs,
                members.iter().map(|(id, caps)| (id.as_str(), caps, None)),
            )
        };
        assert_eq!(of(&members), None);
        let why = of(&members[..1]).unwrap();
        assert!(
            why.starts_with("no live instance") && why.contains("a: plugin gpu"),
            "{why}"
        );
    }

    #[test]
    fn reasons_are_told_once() {
        let whys = |n: usize| (0..n).map(|i| (["a", "b", "c", "d", "e"][i], "no gpu".to_string()));
        assert_eq!(by_reason(whys(2)), "a, b: no gpu");
        assert_eq!(by_reason(whys(5)), "a, b, c and 2 more: no gpu");
        let mixed = [("a", "x"), ("b", "y"), ("c", "x")].map(|(i, w)| (i, w.to_string()));
        assert_eq!(by_reason(mixed), "a, c: x; b: y");
        let ids: Vec<String> = (0..12).map(|i| format!("i{i}")).collect();
        let many = by_reason(ids.iter().map(|i| (i.as_str(), format!("why {i}"))));
        assert!(many.ends_with("i9: why i9; 2 more reasons"), "{many}");
    }
}
