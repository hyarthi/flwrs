//! Which store a node's queue goes to. Three settings, one per kind of
//! queue (spill; durable in a hot scene; a cool scene's shared queue), each
//! at the node (`runtime.queue.spill_store`, `durable_store`, `cool_store`),
//! the scene (`defaults.spill_queue_store`, …) and the server (`[director]
//! spill_queue_store`, …); where none of them is set, the umbrella
//! `queue_store` (node → scene → server) stands in.

use super::QueueKind;

/// What a queue of each kind needs of its store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StoreRole {
    /// A spill queue: memory first, then a database or file store (never a
    /// message broker).
    Spill,
    /// A hot scene's durable queue.
    Durable,
    /// A cool scene's shared queue.
    Cool,
}

impl StoreRole {
    /// The role of a queue of `kind`; `None` for memory queues (no store).
    pub(crate) fn of(kind: QueueKind) -> Option<Self> {
        match kind {
            QueueKind::Memory => None,
            QueueKind::Spill => Some(Self::Spill),
            QueueKind::Durable => Some(Self::Durable),
            QueueKind::Shared => Some(Self::Cool),
        }
    }
}

/// The stores named at one level (a node, a scene, the server).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct StorePicks {
    /// `queue_store`: the umbrella.
    pub any: Option<String>,
    pub spill: Option<String>,
    pub durable: Option<String>,
    pub cool: Option<String>,
}

impl StorePicks {
    fn specific(&self, role: StoreRole) -> Option<&str> {
        match role {
            StoreRole::Spill => self.spill.as_deref(),
            StoreRole::Durable => self.durable.as_deref(),
            StoreRole::Cool => self.cool.as_deref(),
        }
    }
}

/// The store a queue in `role` uses: the role's own setting at the node,
/// the scene, the server; else the umbrella at the node, the scene, the
/// server (always set there).
pub(crate) fn pick(
    role: StoreRole,
    node: &StorePicks,
    scene: &StorePicks,
    server: &StorePicks,
) -> String {
    node.specific(role)
        .or_else(|| scene.specific(role))
        .or_else(|| server.specific(role))
        .or(node.any.as_deref())
        .or(scene.any.as_deref())
        .or(server.any.as_deref())
        .unwrap_or(flwrs_core::store::BUILT_IN)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picks(any: Option<&str>, spill: Option<&str>, durable: Option<&str>) -> StorePicks {
        StorePicks {
            any: any.map(str::to_string),
            spill: spill.map(str::to_string),
            durable: durable.map(str::to_string),
            cool: None,
        }
    }

    #[test]
    fn specific_settings_come_before_the_umbrella() {
        let server = picks(Some("db"), Some("files"), None);
        let scene = picks(Some("pg"), None, None);
        let node = StorePicks::default();
        // The server's spill store beats the scene's umbrella.
        assert_eq!(pick(StoreRole::Spill, &node, &scene, &server), "files");
        // No durable store anywhere: the nearest umbrella.
        assert_eq!(pick(StoreRole::Durable, &node, &scene, &server), "pg");
        let node = picks(None, None, Some("nats"));
        assert_eq!(pick(StoreRole::Durable, &node, &scene, &server), "nats");
        assert_eq!(pick(StoreRole::Cool, &node, &scene, &server), "pg");
        let empty = StorePicks::default();
        assert_eq!(pick(StoreRole::Cool, &empty, &empty, &empty), "sqlite");
    }
}
