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
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// A `placement` group's selector.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Selector {
    pub group: String,
    pub labels: BTreeMap<String, String>,
    /// Must hold; otherwise preferred.
    pub required: bool,
}

impl Selector {
    fn matches(&self, caps: &Capabilities) -> bool {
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
    /// The broadcast ids of its tunnel nodes: scenes sharing one run
    /// together, for now.
    pub tunnels: BTreeSet<String>,
    /// The server's build features it uses (`mapping-lua` for Lua in its
    /// mappings or inject presets, `mapping-template`, `mapping-formats`,
    /// `remote` for remote nodes): in a cluster of mixed builds (an
    /// upgrade, flavours), only instances advertising them run it.
    pub features: BTreeSet<String>,
}

/// The build features each live instance advertises, by instance id.
pub(crate) type Features = BTreeMap<String, BTreeSet<String>>;

impl Needs {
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

    /// How many of its preferred (not required) selectors `caps` matches.
    #[cfg_attr(not(feature = "cluster"), allow(dead_code, reason = "the assigner's"))]
    pub(crate) fn preference(&self, caps: &Capabilities) -> usize {
        self.selectors
            .iter()
            .filter(|s| !s.required && s.matches(caps))
            .count()
            + self
                .settings
                .iter()
                .filter(|(_, n)| n.falls_back && n.unmet(caps).is_none())
                .count()
    }

    /// `other`'s needs added (scenes that run together).
    #[cfg_attr(not(feature = "cluster"), allow(dead_code, reason = "the assigner's"))]
    pub(crate) fn merge(&mut self, other: &Needs) {
        self.nodes += other.nodes;
        for (id, m) in &other.plugins {
            self.plugins.entry(id.clone()).or_insert_with(|| m.clone());
        }
        self.devices.extend(other.devices.iter().cloned());
        self.exclusive.extend(other.exclusive.iter().cloned());
        self.settings.extend(other.settings.iter().cloned());
        for s in &other.selectors {
            if !self.selectors.contains(s) {
                self.selectors.push(s.clone());
            }
        }
        self.tunnels.extend(other.tunnels.iter().cloned());
        self.features.extend(other.features.iter().cloned());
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

/// Why none of `members` can run it, in one line; `None` when one can.
/// `features`: what each advertises (none: not checked).
pub(crate) fn nowhere(
    needs: &Needs,
    members: &[(String, Capabilities)],
    features: Option<&Features>,
) -> Option<String> {
    let mut why = vec![];
    for (id, caps) in members {
        let mut unmet = needs.unmet(caps, true);
        unmet.extend(needs.missing_features(features.map(|f| f.get(id).unwrap_or(&EMPTY))));
        if unmet.is_empty() {
            return None;
        }
        why.push(format!("{id}: {}", unmet.join(", ")));
    }
    Some(if why.is_empty() {
        "no live instance of the cluster to run it".into()
    } else {
        format!(
            "no live instance of the cluster can run it ({})",
            why.join("; ")
        )
    })
}

static EMPTY: BTreeSet<String> = BTreeSet::new();

/// The scenes `needs`' scene runs together with among `others` (enabled
/// scenes): those sharing a tunnel's broadcast id with it, or with one of
/// those, its own entry left out; and what they need all together. No
/// partners: `None`.
pub(crate) fn together(needs: &Needs, others: &[Needs]) -> Option<(Needs, Vec<String>)> {
    let mut all = needs.clone();
    let mut partners = vec![];
    let mut taken = vec![false; others.len()];
    loop {
        let mut grew = false;
        for (i, other) in others.iter().enumerate() {
            if !taken[i]
                && other.scene_id != needs.scene_id
                && !other.tunnels.is_disjoint(&all.tunnels)
            {
                taken[i] = true;
                all.merge(other);
                partners.push(other.scene_id.clone());
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    partners.sort();
    (!partners.is_empty()).then_some((all, partners))
}

/// Why the scene can't run with the scenes it shares tunnels with (they
/// run on one instance) when it could alone; `None` when some instance can
/// run them all, or it has no partners.
pub(crate) fn nowhere_together(
    needs: &Needs,
    others: &[Needs],
    members: &[(String, Capabilities)],
    features: Option<&Features>,
) -> Option<String> {
    let (all, partners) = together(needs, others)?;
    let why = nowhere(&all, members, features)?;
    Some(format!(
        "it shares tunnels with scene(s) {}, and they run on one instance: {}",
        partners.join(", "),
        why.replacen(" run it", " run them all", 1)
    ))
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
            selectors: vec![
                Selector {
                    group: "site".into(),
                    labels: BTreeMap::from([("site".into(), "plant-2".into())]),
                    required: true,
                },
                Selector {
                    group: "fast".into(),
                    labels: BTreeMap::from([("disk".into(), "ssd".into())]),
                    required: false,
                },
            ],
            tunnels: BTreeSet::new(),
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
        assert_eq!(nowhere(&needs, &members, None), None);
        let why = nowhere(&needs, &members[..1], None).unwrap();
        assert!(
            why.starts_with("no live instance") && why.contains("a: plugin gpu"),
            "{why}"
        );
    }

    #[test]
    fn scenes_sharing_tunnels_are_placed_together() {
        let scene = |id: &str, labels: &[(&str, &str)], tunnels: &[&str]| Needs {
            scene_id: id.into(),
            nodes: 1,
            selectors: vec![Selector {
                group: format!("{id}-site"),
                labels: labels
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                required: true,
            }],
            tunnels: tunnels.iter().map(|t| t.to_string()).collect(),
            ..Needs::default()
        };
        let mine = scene("s1", &[("site", "a")], &["t1"]);
        let others = vec![
            scene("s1", &[], &["t1"]), // its own live entry
            scene("s2", &[("zone", "x")], &["t1", "t2"]),
            scene("s3", &[("zone", "y")], &["t2"]), // through s2
            scene("s4", &[("site", "b")], &["t9"]),
        ];
        let (all, partners) = together(&mine, &others).unwrap();
        assert_eq!(partners, ["s2", "s3"]);
        assert_eq!(all.nodes, 3);
        assert!(together(&scene("s4", &[], &["t9"]), &others[..3]).is_none());
        let members = vec![
            ("a".to_string(), caps(&[("site", "a"), ("zone", "x")], &[])),
            ("b".to_string(), caps(&[("site", "a"), ("zone", "y")], &[])),
        ];
        // Each fits somewhere alone, not together.
        assert_eq!(nowhere(&mine, &members, None), None);
        let why = nowhere_together(&mine, &others, &members, None).unwrap();
        assert!(
            why.starts_with("it shares tunnels with scene(s) s2, s3")
                && why.contains("can run them all")
                && why.contains("a: ")
                && why.contains("zone=y"),
            "{why}"
        );
        let all_three = vec![("c".to_string(), caps(&[("site", "a"), ("zone", "x")], &[]))];
        assert_eq!(
            nowhere_together(&mine, &others[..2], &all_three, None),
            None
        );
    }
}
