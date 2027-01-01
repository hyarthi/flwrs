//! Cool scenes' settings: a scene whose nodes are placed on their own in a
//! cluster (`defaults.mode: cool`), each running as several replicas
//! (`replicas`) on different instances, fed by the node's one shared queue
//! (`delivery`).
//!
//! On a single server a cool scene runs whole, as a hot one does (its check
//! says so).

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// The most replicas a node may run.
pub(crate) const MAX_REPLICAS: u32 = 64;

/// How many replicas of a node run (a node's `replicas`, else the scene's
/// `defaults.replicas`, else one): at least `min`; with a `max` above it,
/// the assigner scales between them by the node's backlog (the events
/// waiting in its shared queue) against `target_backlog` per replica (the
/// node's, else the scene's, else `[cluster.autoscale] target_backlog`).
#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq, Eq, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Replicas {
    #[serde(default = "one")]
    pub min: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_backlog: Option<u64>,
}

fn one() -> u32 {
    1
}

impl Default for Replicas {
    fn default() -> Self {
        Self {
            min: 1,
            max: None,
            target_backlog: None,
        }
    }
}

impl Replicas {
    /// Every problem, under `at` (e.g. `config.replicas`).
    pub(crate) fn validate(&self, at: &str) -> Vec<String> {
        let mut problems = vec![];
        if !(1..=MAX_REPLICAS).contains(&self.min) {
            problems.push(format!("{at}.min: 1 to {MAX_REPLICAS}"));
        }
        if let Some(max) = self.max {
            if max > MAX_REPLICAS {
                problems.push(format!("{at}.max: at most {MAX_REPLICAS}"));
            }
            if max < self.min {
                problems.push(format!("{at}.max: at least min ({})", self.min));
            }
        }
        if self.target_backlog == Some(0) {
            problems.push(format!("{at}.target_backlog: at least 1"));
        }
        problems
    }

    /// How many run at least.
    pub(crate) fn count(&self) -> u32 {
        self.min
    }

    /// The most that may run: `max`, else `min`.
    pub(crate) fn most(&self) -> u32 {
        self.max.unwrap_or(self.min).max(self.min)
    }

    /// A node's: its own, else the scene's, else one; its target backlog
    /// its own, else the scene's.
    pub(crate) fn of(node: Option<Replicas>, scene: Option<Replicas>) -> Self {
        let mut r = node.or(scene).unwrap_or_default();
        r.target_backlog = r
            .target_backlog
            .or(node.and_then(|n| n.target_backlog))
            .or(scene.and_then(|s| s.target_backlog));
        r
    }
}

/// Where a cool scene's node runs: the instances of its replicas (one
/// each), as the assigner placed them.
#[cfg_attr(
    not(feature = "cluster"),
    allow(dead_code, reason = "the assigner's (cluster mode)")
)]
#[derive(Deserialize, Serialize, Clone, Debug, Default, PartialEq, Eq, ToSchema)]
pub(crate) struct NodeReplicas {
    pub node_id: String,
    pub instances: Vec<String>,
    /// A keyed node's partitions: each replica's instance with the ranges
    /// it holds (none for other nodes).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub partitions: Vec<crate::modules::slots::HostSlots>,
    /// A node that runs alone ([`runs_alone`]): one replica, which runs only
    /// while it holds the node's lease (its one partition's).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub single: bool,
}

/// Whether a cool scene's node runs on one instance at a time, whatever its
/// `replicas` say, under a lease of its own: a tunnel node, and a source that
/// remembers on the server how far it has read and can't share its input (two
/// of them would read everything twice and write over each other's place).
pub(crate) fn runs_alone(
    node_type: &str,
    plugin_id: &str,
    manifest: Option<&flwrs_plugin::package::Manifest>,
    launch_args: &serde_json::Value,
) -> bool {
    crate::modules::tunnel::is_tunnel(plugin_id)
        || (node_type == "SOURCE"
            && manifest.is_some_and(|m| {
                m.slots
                    && !m.shares_input(launch_args)
                    && m.state.as_ref().and_then(|s| s.kind_for(launch_args))
                        == Some(flwrs_plugin::package::StateKind::Server)
            }))
}

/// The most partitions a keyed node may have.
pub(crate) const MAX_PARTITIONS: u32 = 4096;
/// A keyed node's partitions unless it says.
pub(crate) const DEFAULT_PARTITIONS: u32 = 64;

/// How a cool node's replicas share its input (`config.delivery`, by
/// `type`; default `shared`).
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Delivery {
    /// Each replica takes the next event of the node's queue: no split by
    /// key, no order, a held-up replica's share taken by the others.
    Shared {},
    /// Split by key: each event belongs to one of the node's partitions,
    /// each partition to one replica at a time, so a key's events go to
    /// one replica, in order, and its state (kept per partition) with them.
    Keyed(Keyed),
    /// Every replica gets every event (one copy in the queue, a read
    /// position per replica).
    Broadcast {},
}

impl Delivery {
    /// A tunnel sink's: its one replica reads its queue under the node's
    /// lease (one partition, no key).
    pub(crate) fn single() -> Self {
        Self::Keyed(Keyed {
            partitions: 1,
            key: vec![],
            constant: None,
            template: None,
            lua: None,
        })
    }
}

/// A keyed node's partitions and key.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Keyed {
    /// How many partitions its events are hashed into (1–4096, default 64):
    /// the most replicas that get a share. Changing it starts its state
    /// per partition over.
    #[serde(default = "default_partitions")]
    pub partitions: u32,
    /// Dot paths into the events it receives (as mapped for it); one of
    /// `key`, `constant`, `template`, `lua`. None: the key its events'
    /// trace carries (a source's `config.partition`, or an earlier keyed
    /// node's), else each event's own id (spread, no order).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub key: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub constant: Option<String>,
    /// A template (Jinja syntax; the server's `mapping-template` feature).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    /// A Lua script, the body of `function(payload, meta)` (the server's
    /// `mapping-lua` feature).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lua: Option<String>,
}

fn default_partitions() -> u32 {
    DEFAULT_PARTITIONS
}

impl Default for Keyed {
    fn default() -> Self {
        Self {
            partitions: DEFAULT_PARTITIONS,
            key: vec![],
            constant: None,
            template: None,
            lua: None,
        }
    }
}

impl Keyed {
    /// Its key as a partition key (the same forms and rules).
    pub(crate) fn as_partition(&self) -> crate::modules::slots::NodePartition {
        crate::modules::slots::NodePartition {
            key: self.key.clone(),
            constant: self.constant.clone(),
            template: self.template.clone(),
            lua: self.lua.clone(),
            run: None,
        }
    }
}

impl Default for Delivery {
    fn default() -> Self {
        Self::Shared {}
    }
}

impl Delivery {
    /// Every problem (`config.delivery…`).
    pub(crate) fn validate(&self) -> Vec<String> {
        let Delivery::Keyed(k) = self else {
            return vec![];
        };
        let mut problems = vec![];
        if !(1..=MAX_PARTITIONS).contains(&k.partitions) {
            problems.push(format!("config.delivery.partitions: 1 to {MAX_PARTITIONS}"));
        }
        problems.extend(
            k.as_partition()
                .validate()
                .into_iter()
                .map(|p| p.replacen("config.partition", "config.delivery", 1)),
        );
        problems
    }

    /// The server build features its key needs.
    pub(crate) fn features(&self) -> Vec<&'static str> {
        match self {
            Delivery::Keyed(k) => k.as_partition().features(),
            _ => vec![],
        }
    }

    /// A keyed node's partition count.
    pub(crate) fn partitions(&self) -> Option<u32> {
        match self {
            Delivery::Keyed(k) => Some(k.partitions),
            _ => None,
        }
    }

    pub(crate) fn name(&self) -> &'static str {
        match self {
            Delivery::Shared {} => "shared",
            Delivery::Keyed(_) => "keyed",
            Delivery::Broadcast {} => "broadcast",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replica_counts_are_checked() {
        let r = |min, max| Replicas {
            min,
            max,
            target_backlog: None,
        };
        assert!(r(1, None).validate("r").is_empty());
        assert!(r(3, Some(5)).validate("r").is_empty());
        assert_eq!(r(0, None).validate("r"), ["r.min: 1 to 64"]);
        assert_eq!(r(4, Some(2)).validate("r"), ["r.max: at least min (4)"]);
        assert_eq!(r(1, Some(65)).validate("r"), ["r.max: at most 64"]);
        let parsed: Replicas = serde_json::from_str("{}").unwrap();
        assert_eq!(parsed, Replicas::default());
        assert!(serde_json::from_str::<Replicas>(r#"{"count": 2}"#).is_err());
        assert_eq!(Replicas::of(None, Some(r(2, None))).count(), 2);
        assert_eq!(Replicas::of(Some(r(3, None)), Some(r(2, None))).count(), 3);
        assert_eq!(Replicas::of(None, None).count(), 1);
        assert_eq!(r(2, Some(6)).most(), 6);
        assert_eq!(r(2, None).most(), 2);
        let scene = Replicas {
            target_backlog: Some(50),
            ..r(1, Some(4))
        };
        // The node's count, the scene's target.
        let of = Replicas::of(Some(r(2, Some(8))), Some(scene));
        assert_eq!((of.min, of.most(), of.target_backlog), (2, 8, Some(50)));
        assert_eq!(
            r(1, None).validate("r").len()
                + Replicas {
                    target_backlog: Some(0),
                    ..r(1, None)
                }
                .validate("r")
                .len(),
            1
        );
    }

    #[test]
    fn deliveries_are_read_and_checked() {
        let d = |j: &str| serde_json::from_str::<Delivery>(j);
        assert_eq!(d(r#"{"type": "shared"}"#).unwrap(), Delivery::Shared {});
        assert_eq!(
            d(r#"{"type": "broadcast"}"#).unwrap(),
            Delivery::Broadcast {}
        );
        let keyed = d(r#"{"type": "keyed", "key": ["device"]}"#).unwrap();
        assert_eq!(keyed.partitions(), Some(64));
        assert!(keyed.validate().is_empty());
        assert!(d(r#"{"type": "keyed", "slots": 3}"#).is_err());
        assert!(d(r#"{"type": "broadcast", "key": ["a"]}"#).is_err());
        let bad =
            d(r#"{"type": "keyed", "partitions": 0, "key": ["a"], "constant": "x"}"#).unwrap();
        assert_eq!(
            bad.validate(),
            [
                "config.delivery.partitions: 1 to 4096",
                "config.delivery: one of key, constant, template and lua, not several"
            ]
        );
    }
}
