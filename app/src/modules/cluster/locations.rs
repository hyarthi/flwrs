//! Locations reserved cluster-wide: the reservations registry's shared
//! store in cluster mode (`reservations::SharedLocations`), on the cluster
//! database's `reservations` table. Each row is written under the scene's
//! lease (this instance's id, incarnation and the lease's epoch) and counts
//! only while that lease is held, so a dead instance's locations free
//! themselves with its leases.

use super::backbone::{Backbone, LocationClash, LocationHolder};
use super::runtime::Runtime;
use crate::modules::reservations::{Conflict, Refusal, Resource, ResourceType, SharedLocations};
use async_trait::async_trait;
use flwrs_core::store::StoreError;
use std::sync::Arc;
use std::time::Duration;

/// How long a call to the cluster database may take.
const CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// Where this instance's locations are kept: its identity, the scenes'
/// epochs and the backbone.
pub(crate) trait Instance: Send + Sync {
    fn id(&self) -> String;
    fn incarnation(&self) -> String;
    /// The epoch of the scene's lease this instance holds.
    fn epoch(&self, scene_id: &str) -> Option<i64>;
    fn backbone(&self) -> Arc<dyn Backbone>;
}

impl Instance for &'static Runtime {
    fn id(&self) -> String {
        self.settings().instance_id.clone()
    }
    fn incarnation(&self) -> String {
        self.status().incarnation
    }
    fn epoch(&self, scene_id: &str) -> Option<i64> {
        self.owned().borrow().get(scene_id).copied()
    }
    fn backbone(&self) -> Arc<dyn Backbone> {
        Runtime::backbone(self).clone()
    }
}

pub(crate) struct ClusterLocations<I: Instance> {
    instance: I,
}

impl<I: Instance> ClusterLocations<I> {
    pub(crate) fn new(instance: I) -> Self {
        Self { instance }
    }

    async fn reserve(
        &self,
        scene_id: &str,
        wanted: &[(String, Resource)],
        declare: Option<&[String]>,
    ) -> Result<(), Refusal<(String, Conflict)>> {
        let Some(epoch) = self.instance.epoch(scene_id) else {
            return Err(Refusal::Failed(format!(
                "this instance doesn't hold scene {scene_id}"
            )));
        };
        let (id, incarnation) = (self.instance.id(), self.instance.incarnation());
        let holder = LocationHolder {
            scene_id,
            instance_id: &id,
            incarnation: &incarnation,
            epoch,
        };
        let keys: Vec<(String, String)> = wanted
            .iter()
            .map(|(node, r)| (node.clone(), r.key.clone()))
            .collect();
        let backbone = self.instance.backbone();
        let call = backbone.reserve_locations(&holder, &keys, declare);
        match tokio::time::timeout(CALL_TIMEOUT, call).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(clashes))) => Err(Refusal::Conflicts(
                clashes.into_iter().map(conflict).collect(),
            )),
            Ok(Err(StoreError::Fenced(why))) => Err(Refusal::Failed(why)),
            Ok(Err(e)) => Err(Refusal::Failed(format!("the cluster database: {e}"))),
            Err(_) => Err(Refusal::Failed(
                "the cluster database didn't answer in time".into(),
            )),
        }
    }
}

fn location(key: String) -> Resource {
    Resource {
        resource_type: ResourceType::Location,
        class: None,
        key,
    }
}

/// A clash as the registry reports it: (node, what it wanted, who holds).
fn conflict(c: LocationClash) -> (String, Conflict) {
    (
        c.node_id,
        Conflict {
            wanted: location(c.location),
            held: location(c.held.location),
            scene_id: c.held.scene_id,
            node_id: c.held.node_id,
        },
    )
}

#[async_trait]
impl<I: Instance> SharedLocations for ClusterLocations<I> {
    async fn declare(
        &self,
        scene_id: &str,
        declared: &[(String, Resource)],
        kept: &[String],
    ) -> Result<(), Refusal<(String, Conflict)>> {
        self.reserve(scene_id, declared, Some(kept)).await
    }

    async fn request(
        &self,
        scene_id: &str,
        node_id: &str,
        wanted: &[Resource],
    ) -> Result<(), Refusal<Conflict>> {
        let wanted: Vec<(String, Resource)> = wanted
            .iter()
            .map(|r| (node_id.to_string(), r.clone()))
            .collect();
        self.reserve(scene_id, &wanted, None)
            .await
            .map_err(|refusal| match refusal {
                Refusal::Conflicts(c) => {
                    Refusal::Conflicts(c.into_iter().map(|(_, c)| c).collect())
                }
                Refusal::Failed(e) => Refusal::Failed(e),
            })
    }

    async fn release(&self, scene_id: &str, node_id: Option<&str>, resources: &[Resource]) {
        let keys: Vec<String> = resources.iter().map(|r| r.key.clone()).collect();
        let backbone = self.instance.backbone();
        let id = self.instance.id();
        let call = backbone.release_locations(scene_id, &id, node_id, &keys);
        match tokio::time::timeout(CALL_TIMEOUT, call).await {
            Ok(Ok(())) => {}
            // Not lost: once the scene isn't this instance's, nobody
            // honours what's left.
            Ok(Err(e)) => log::debug!("Cluster: scene [{scene_id}]'s locations not released: {e}"),
            Err(_) => log::debug!("Cluster: scene [{scene_id}]'s locations not released in time"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::cluster::backbone::tests::{TTL, backbones, member};
    use crate::modules::reservations::{Declared, NodeDeclared, Reservations, Scope, resolve};
    use std::collections::BTreeMap;

    struct Fixed {
        id: &'static str,
        incarnation: &'static str,
        epochs: BTreeMap<String, i64>,
        backbone: Arc<dyn Backbone>,
    }

    impl Instance for Fixed {
        fn id(&self) -> String {
            self.id.into()
        }
        fn incarnation(&self) -> String {
            self.incarnation.into()
        }
        fn epoch(&self, scene_id: &str) -> Option<i64> {
            self.epochs.get(scene_id).copied()
        }
        fn backbone(&self) -> Arc<dyn Backbone> {
            self.backbone.clone()
        }
    }

    fn node(location: &str) -> BTreeMap<String, NodeDeclared> {
        let resource = resolve(ResourceType::Location, None, location, &Scope::Remote)
            .unwrap()
            .unwrap();
        BTreeMap::from([(
            "n".to_string(),
            NodeDeclared {
                declared: vec![Declared {
                    resource,
                    field: "location".into(),
                }],
                fresh: true,
            },
        )])
    }

    /// Two instances' registries: a location one holds is refused to the
    /// other until the scene's lease goes.
    #[tokio::test]
    async fn instances_share_their_locations() {
        for (label, b) in backbones().await {
            let long = TTL * 20;
            let mut regs = vec![];
            for (id, inc, scene) in [("a", "a1", "s1"), ("b", "b1", "s2")] {
                b.join(&member(id, inc), long).await.unwrap();
                let g = b
                    .acquire(&format!("scene/{scene}/0-1"), id, inc, long)
                    .await
                    .unwrap()
                    .unwrap();
                let r = Reservations::default();
                r.set_shared(Arc::new(ClusterLocations::new(Fixed {
                    id,
                    incarnation: inc,
                    epochs: BTreeMap::from([(scene.to_string(), g.epoch)]),
                    backbone: b.clone(),
                })));
                regs.push((r, g.epoch));
            }
            regs[0]
                .0
                .declare_scene("s1", &node("s3://bucket/in"))
                .await
                .unwrap();
            let refused = regs[1]
                .0
                .declare_scene("s2", &node("s3://bucket/in/today"))
                .await
                .unwrap_err();
            let lines = refused.lines();
            assert!(
                lines[0].contains("held by node n of scene s1"),
                "{label}: {lines:?}"
            );
            // A scene this instance doesn't hold takes nothing.
            let refused = regs[1].0.declare_scene("s1", &node("s3://other")).await;
            assert!(
                matches!(&refused, Err(Refusal::Failed(e)) if e.contains("doesn't hold scene s1")),
                "{label}: {refused:?}"
            );
            // s1 stops on a: released, and b may take it.
            regs[0].0.release_scene("s1");
            let mut taken = false;
            for _ in 0..50 {
                if regs[1]
                    .0
                    .declare_scene("s2", &node("s3://bucket/in/today"))
                    .await
                    .is_ok()
                {
                    taken = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(taken, "{label}: never released");
        }
    }
}
