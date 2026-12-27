//! What operators order: a scene moved to an instance, or to a group of
//! instances (those meeting some requirements: labels, accelerators,
//! libraries, …), and kept there if it's pinned. Written to the cluster
//! database by whichever instance was asked, carried out by the assigner
//! (`assign::plan`). An order isn't rebalancing: the load has no say in
//! whether the scene moves, only in which of a group's instances takes it.

use super::assign::Candidate;
use super::backbone::{MoveOrder, PinRow};
use flwrs_plugin::package::targets::Requires;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Where a scene is to go: exactly one of the two.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Target {
    /// This instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    /// Any instance meeting all of it: `labels`, `accelerators`,
    /// `libraries`, `os`, `arch`, `libc`, `cpu_features` (as a plugin
    /// target's `requires`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Object>)]
    pub requires: Option<Requires>,
}

impl Target {
    #[cfg(test)]
    pub(crate) fn instance(id: &str) -> Self {
        Self {
            instance: Some(id.into()),
            requires: None,
        }
    }

    /// Why it isn't a target, if it isn't one.
    pub(crate) fn problem(&self) -> Option<&'static str> {
        match (&self.instance, &self.requires) {
            (Some(id), None) if id.trim().is_empty() => Some("instance is empty"),
            (None, Some(r)) if *r == Requires::default() => Some("requires names nothing to meet"),
            (Some(_), None) | (None, Some(_)) => None,
            _ => Some("give either instance or requires"),
        }
    }

    pub(crate) fn matches(&self, m: &Candidate) -> bool {
        match (&self.instance, &self.requires) {
            (Some(id), None) => *id == m.id,
            (None, Some(r)) => r.unmet(&m.caps).is_empty(),
            _ => false,
        }
    }

    /// For messages: `node-2`, or `an instance with zone=a, cuda 12`.
    pub(crate) fn describe(&self) -> String {
        if let Some(id) = &self.instance {
            return id.clone();
        }
        let r = self.requires.clone().unwrap_or_default();
        let mut parts: Vec<String> = r.labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
        for (name, min) in r.accelerators.iter().chain(&r.libraries) {
            parts.push(match min.as_str() {
                "*" => name.clone(),
                min => format!("{name} {min}"),
            });
        }
        parts.extend(r.os);
        parts.extend(r.arch);
        parts.extend(r.libc.map(|l| match l.min {
            Some(min) => format!("{} {min}", l.name),
            None => l.name,
        }));
        parts.extend(r.cpu_features);
        format!("an instance with {}", parts.join(", "))
    }

    /// The target after "no live, active": `instance z`, `instance with
    /// zone=a`.
    pub(crate) fn group(&self) -> String {
        match &self.instance {
            Some(id) => format!("instance {id}"),
            None => self.describe().trim_start_matches("an ").to_string(),
        }
    }
}

/// What the planner takes into account beside needs and load.
#[derive(Debug, Clone, Default)]
pub(crate) struct Orders {
    /// Moves ordered and not carried out: scene → target.
    pub moves: BTreeMap<String, Target>,
    /// Scenes kept somewhere.
    pub pins: BTreeMap<String, Target>,
    /// Pinned scenes that run nowhere while no instance of their target
    /// can run them.
    pub held: std::collections::BTreeSet<String>,
    /// A pinned scene running elsewhere goes back once it has been there
    /// this long, so an instance that comes and goes doesn't pull it along.
    pub settle_ms: i64,
}

impl Orders {
    /// From the cluster database's rows; a target that doesn't read (a newer
    /// instance's) is left out.
    pub(crate) fn read(moves: &[MoveOrder], pins: &[PinRow], settle: std::time::Duration) -> Self {
        let target = |scene: &str, json: &serde_json::Value| {
            serde_json::from_value::<Target>(json.clone())
                .inspect_err(|e| {
                    log::debug!("Cluster: the target ordered for scene [{scene}] didn't read: {e}")
                })
                .ok()
                .map(|t| (scene.to_string(), t))
        };
        Self {
            moves: moves
                .iter()
                .filter_map(|o| target(&o.scene_id, &o.target))
                .collect(),
            pins: pins
                .iter()
                .filter_map(|p| target(&p.scene_id, &p.target))
                .collect(),
            held: pins
                .iter()
                .filter(|p| p.hold)
                .map(|p| p.scene_id.clone())
                .collect(),
            settle_ms: settle.as_millis() as i64,
        }
    }
}
