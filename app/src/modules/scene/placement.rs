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
use flwrs_plugin::package::Capabilities;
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
    pub selectors: Vec<Selector>,
    /// The broadcast ids of its tunnel nodes: scenes sharing one run
    /// together, for now.
    pub tunnels: BTreeSet<String>,
}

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
        unmet
    }

    /// How many of its preferred (not required) selectors `caps` matches.
    #[cfg_attr(not(feature = "cluster"), allow(dead_code, reason = "the assigner's"))]
    pub(crate) fn preference(&self, caps: &Capabilities) -> usize {
        self.selectors
            .iter()
            .filter(|s| !s.required && s.matches(caps))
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
        for s in &other.selectors {
            if !self.selectors.contains(s) {
                self.selectors.push(s.clone());
            }
        }
        self.tunnels.extend(other.tunnels.iter().cloned());
    }
}

/// Why none of `members` can run it, in one line; `None` when one can.
pub(crate) fn nowhere(needs: &Needs, members: &[(String, Capabilities)]) -> Option<String> {
    let mut why = vec![];
    for (id, caps) in members {
        let unmet = needs.unmet(caps, true);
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
        assert_eq!(nowhere(&needs, &members), None);
        let why = nowhere(&needs, &members[..1]).unwrap();
        assert!(
            why.starts_with("no live instance") && why.contains("a: plugin gpu"),
            "{why}"
        );
    }
}
