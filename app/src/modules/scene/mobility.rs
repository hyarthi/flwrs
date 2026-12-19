//! Whether a scene can move to another instance of a cluster without losing
//! anything, and whether automatic rebalancing may move it.
//!
//! A scene moves whole. What a move can lose, per node:
//! - the events in a memory or spill queue (durable queues are taken over
//!   from the shared store): **drainable**, since a drain-move lets them be
//!   delivered first;
//! - state the node keeps in its folder (manifest `state` resolving to
//!   `local`): **lossy**, unless the plugin declares `lossless_drain` (once
//!   drained it holds nothing a move would lose): then drainable.
//!
//! State kept on the server or in a database moves with the node; a remote
//! node's state is wherever its plugin runs, which a move doesn't change.
//!
//! Automatic rebalancing moves a scene only when every lossy part allows it
//! (`allow_lossy_moves`: the node's `runtime`, else the scene's `defaults`,
//! else off). Failover and drains move every scene whatever this says.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// How a scene (or one of its nodes) fares in a move.
#[derive(
    Serialize, Deserialize, ToSchema, Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord,
)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mobility {
    /// Nothing is lost.
    #[default]
    Lossless,
    /// What would be lost can be drained first (a drain-move).
    Drainable,
    /// Something is lost: state kept in a node folder.
    Lossy,
}

/// A node whose move would lose something.
#[derive(Serialize, Deserialize, ToSchema, Clone, Debug, PartialEq, Eq)]
pub(crate) struct NodeMobility {
    pub node_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// `drainable` or `lossy`.
    pub mobility: Mobility,
    /// What a move would lose.
    pub reasons: Vec<String>,
    /// Whether the node allows moves that lose it (`allow_lossy_moves`).
    pub allowed: bool,
}

/// What moving a scene would lose.
#[derive(Serialize, Deserialize, ToSchema, Clone, Debug, PartialEq, Eq)]
pub(crate) struct SceneMobility {
    /// The worst of its nodes'.
    pub mobility: Mobility,
    /// Whether automatic rebalancing may move it: nothing lossy, or every
    /// lossy node allows it.
    pub may_rebalance: bool,
    /// The nodes a move would lose something of.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nodes: Vec<NodeMobility>,
}

/// A node's queue, as a move sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Queue {
    Memory,
    Spill,
    Durable,
}

/// Where a node keeps its state, as a move sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    /// Stateless, or the state moves with it (server, a database, a remote
    /// plugin's own).
    Moves,
    /// In its folder.
    Local { lossless_drain: bool },
}

/// What a node is made of, for [`node`].
pub(crate) struct NodeParts<'a> {
    pub node_id: &'a str,
    pub name: Option<&'a str>,
    /// None: no queue (a source).
    pub queue: Option<Queue>,
    pub state: State,
    /// `allow_lossy_moves` in effect (node → scene → off).
    pub allowed: bool,
}

/// What a move would lose of one node; `None` for nothing.
pub(crate) fn node(parts: &NodeParts) -> Option<NodeMobility> {
    let mut reasons = vec![];
    let mut mobility = Mobility::Lossless;
    match parts.queue {
        Some(Queue::Memory) => {
            reasons.push("the events in its memory queue (delivered first by a drain-move)".into());
            mobility = Mobility::Drainable;
        }
        Some(Queue::Spill) => {
            reasons.push("the events in its spill queue (delivered first by a drain-move)".into());
            mobility = Mobility::Drainable;
        }
        Some(Queue::Durable) | None => {}
    }
    match parts.state {
        State::Moves => {}
        State::Local {
            lossless_drain: true,
        } => {
            reasons.push(
                "its state in its node folder (nothing left once drained: the plugin's lossless_drain)"
                    .into(),
            );
            mobility = mobility.max(Mobility::Drainable);
        }
        State::Local {
            lossless_drain: false,
        } => {
            reasons.push(
                "its state in its node folder (keep it on the server or in a database to move it)"
                    .into(),
            );
            mobility = Mobility::Lossy;
        }
    }
    (mobility != Mobility::Lossless).then(|| NodeMobility {
        node_id: parts.node_id.to_string(),
        name: parts.name.map(str::to_string),
        mobility,
        reasons,
        allowed: parts.allowed,
    })
}

/// A scene's, from its nodes' ([`node`]).
pub(crate) fn scene(nodes: Vec<NodeMobility>) -> SceneMobility {
    SceneMobility {
        mobility: nodes.iter().map(|n| n.mobility).max().unwrap_or_default(),
        may_rebalance: nodes
            .iter()
            .all(|n| n.mobility != Mobility::Lossy || n.allowed),
        nodes,
    }
}

/// Nothing lost: a scene without nodes keeping anything.
impl Default for SceneMobility {
    fn default() -> Self {
        scene(vec![])
    }
}

impl SceneMobility {
    /// Why automatic rebalancing won't move the scene, if it won't.
    pub(crate) fn pinned_by(&self) -> Option<String> {
        if self.may_rebalance {
            return None;
        }
        let nodes: Vec<String> = self
            .nodes
            .iter()
            .filter(|n| n.mobility == Mobility::Lossy && !n.allowed)
            .map(|n| match &n.name {
                Some(name) => format!("node {} ({name})", n.node_id),
                None => format!("node {}", n.node_id),
            })
            .collect();
        Some(format!(
            "automatic rebalancing won't move this scene: a move would lose the state {} keep{} in {} node folder (keep it on the server or in a database, or allow such moves: defaults.allow_lossy_moves, or the node's runtime.allow_lossy_moves); failover and drains still move it",
            nodes.join(", "),
            if nodes.len() == 1 { "s" } else { "" },
            if nodes.len() == 1 { "its" } else { "their" },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(queue: Option<Queue>, state: State, allowed: bool) -> NodeParts<'static> {
        NodeParts {
            node_id: "n",
            name: None,
            queue,
            state,
            allowed,
        }
    }

    #[test]
    fn nodes_are_classified() {
        assert_eq!(
            node(&parts(Some(Queue::Durable), State::Moves, false)),
            None
        );
        assert_eq!(node(&parts(None, State::Moves, false)), None);
        let memory = node(&parts(Some(Queue::Memory), State::Moves, false)).unwrap();
        assert_eq!(memory.mobility, Mobility::Drainable);
        let spill = node(&parts(Some(Queue::Spill), State::Moves, false)).unwrap();
        assert_eq!(spill.mobility, Mobility::Drainable);
        let drained = node(&parts(
            Some(Queue::Durable),
            State::Local {
                lossless_drain: true,
            },
            false,
        ))
        .unwrap();
        assert_eq!(drained.mobility, Mobility::Drainable);
        let local = node(&parts(
            Some(Queue::Memory),
            State::Local {
                lossless_drain: false,
            },
            false,
        ))
        .unwrap();
        assert_eq!(local.mobility, Mobility::Lossy);
        assert_eq!(local.reasons.len(), 2);
    }

    #[test]
    fn a_scene_is_as_bad_as_its_worst_node_and_pinned_unless_allowed() {
        let lossless = scene(vec![]);
        assert_eq!(lossless.mobility, Mobility::Lossless);
        assert!(lossless.may_rebalance);
        assert_eq!(lossless.pinned_by(), None);

        let memory = node(&parts(Some(Queue::Memory), State::Moves, false)).unwrap();
        let drainable = scene(vec![memory.clone()]);
        assert_eq!(drainable.mobility, Mobility::Drainable);
        assert!(drainable.may_rebalance, "a drain-move loses nothing");

        let local = |allowed| {
            node(&parts(
                None,
                State::Local {
                    lossless_drain: false,
                },
                allowed,
            ))
            .unwrap()
        };
        let pinned = scene(vec![memory.clone(), local(false)]);
        assert_eq!(pinned.mobility, Mobility::Lossy);
        assert!(!pinned.may_rebalance);
        assert!(pinned.pinned_by().unwrap().contains("node n keeps"));
        let allowed = scene(vec![memory, local(true)]);
        assert!(allowed.may_rebalance);
        assert_eq!(allowed.mobility, Mobility::Lossy);
    }
}
