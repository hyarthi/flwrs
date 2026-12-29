//! Managed scenes: kept from outside as data (GitOps: the Kubernetes
//! operator's `Scene` resources, or a script), under the manager's name for
//! them (`Scene::managed_by`, e.g. `kubernetes:apps/orders`).
//! [`Service::put_managed`] makes such a scene as given, whatever it was,
//! and touches nothing when it's so already, so it can be asked over and
//! over. Nodes go by keys of the manager's; their ids follow from the scene's
//! id and the key, so a node keeps its id (its queue, its state) as long as
//! it keeps its key.
//!
//! Everybody else's changes to a managed scene are refused by the API
//! ([`Service::refuse_managed`]) until it's released.

use super::apply::{
    TargetEdge, TargetGraph, TargetNode, check_rules, layout, live_target, prefix_error,
    target_node,
};
use super::*;

const MAX_MANAGER: usize = 400;
const MAX_KEY: usize = 64;

/// A scene as its manager wants it.
#[derive(Debug, Clone)]
pub(crate) struct ManagedInput {
    pub scene: SceneInput,
    pub enabled: bool,
    pub nodes: BTreeMap<String, NodeInput>,
    pub edges: Vec<ManagedEdge>,
    /// The scene this manager had before, if it knows: if that's released,
    /// it isn't made a second time.
    pub known_id: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct ManagedEdge {
    pub name: Option<String>,
    /// Keys of nodes.
    pub from: String,
    pub to: String,
    pub mapping: Value,
}

#[derive(Debug)]
pub(crate) struct Managed {
    pub scene: Scene,
    /// Whether this call changed anything.
    pub changed: bool,
    /// Node keys → ids.
    pub nodes: BTreeMap<String, String>,
    /// Why it couldn't be enabled, though it's to be.
    pub not_enabled: Vec<String>,
}

/// The id of what `key` names in the scene: always the same one, a ULID in
/// form.
fn id_of(scene_id: &str, kind: &str, key: &str) -> String {
    let digest = aws_lc_rs::digest::digest(
        &aws_lc_rs::digest::SHA256,
        // A key has no control characters.
        format!("{scene_id}\n{kind}\n{key}").as_bytes(),
    );
    let bytes: [u8; 16] = digest.as_ref()[..16].try_into().expect("16 of 32 bytes");
    Ulid::from_bytes(bytes).to_string()
}

/// The id of the managed scene's node with this key.
pub(crate) fn node_id(scene_id: &str, key: &str) -> String {
    id_of(scene_id, "node", key)
}

fn check_manager(manager: &str) -> Result<(), ServiceError> {
    if manager.is_empty() || manager.len() > MAX_MANAGER || manager.chars().any(char::is_control) {
        return Err(ServiceError::Invalid(vec![format!(
            "the manager's name must have 1 to {MAX_MANAGER} bytes and no control characters"
        )]));
    }
    Ok(())
}

fn check_keys(input: &ManagedInput) -> Result<(), ServiceError> {
    let mut problems = vec![];
    for key in input.nodes.keys() {
        let fine = !key.is_empty()
            && key.len() <= MAX_KEY
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
        if !fine {
            problems.push(format!(
                "nodes: the key {key:?} must be 1 to {MAX_KEY} letters, digits, '-', '_' or '.'"
            ));
        }
    }
    let mut seen = HashSet::new();
    for (i, edge) in input.edges.iter().enumerate() {
        for (end, key) in [("from", &edge.from), ("to", &edge.to)] {
            if !input.nodes.contains_key(key) {
                problems.push(format!("edges[{i}].{end}: there's no node {key:?}"));
            }
        }
        if !seen.insert((&edge.from, &edge.to)) {
            problems.push(format!(
                "edges[{i}]: there's already an edge from {:?} to {:?}",
                edge.from, edge.to
            ));
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(ServiceError::Invalid(problems))
    }
}

impl Service {
    /// The scene as `manager` wants it: made if it's new, changed where it
    /// differs, enabled or disabled. Its graph is written at once or not at
    /// all; a graph that's there but can't run says so in `not_enabled`.
    pub(crate) async fn put_managed(
        &self,
        manager: &str,
        input: ManagedInput,
    ) -> Result<Managed, ServiceError> {
        check_manager(manager)?;
        check_keys(&input)?;
        let (name, max_hops) = check_scene(&input.scene)?;
        let (enabled, known) = (input.enabled, input.known_id.clone());
        let (id, created) = self.managed_or_new(manager, &name, known).await?;
        let (nodes, applied) = self.apply_managed(&id, name, max_hops, input).await?;

        let mut scene = self.get_scene(&id).await?;
        let mut not_enabled = vec![];
        let switched = scene.enabled != enabled;
        if switched {
            match self.set_enabled(&id, enabled).await {
                Ok(now) => scene = now,
                Err(ServiceError::Conflict(message, details)) => {
                    not_enabled = if details.is_empty() {
                        vec![message]
                    } else {
                        details
                    };
                }
                Err(e) => return Err(e),
            }
        }
        let changed = created || applied || (switched && not_enabled.is_empty());
        if changed {
            log::info!("Scene service: scene [{id}] is as {manager:?} wants it");
        }
        Ok(Managed {
            scene,
            changed,
            nodes,
            not_enabled,
        })
    }

    /// The manager's scene (empty and disabled if it's new).
    async fn managed_or_new(
        &self,
        manager: &str,
        name: &str,
        known: Option<String>,
    ) -> Result<(String, bool), ServiceError> {
        let _guard = self.lock.lock().await;
        let mut conn = self.conn().await?;
        let mut tx = conn.begin().await?;
        if let Some(id) = tx.managed_scene_id(manager).await? {
            return Ok((id, false));
        }
        if let Some(known) = known {
            match tx.get_scene(&known).await {
                Ok(_) => {
                    return Err(ServiceError::Conflict(
                        format!(
                            "scene {known} was released: {manager:?} doesn't manage it any more"
                        ),
                        vec!["delete that scene to have it made again, or stop managing it".into()],
                    ));
                }
                Err(StoreError::NotFound) => {}
                Err(e) => return Err(e.into()),
            }
        }
        let id = Ulid::generate().to_string();
        tx.create_scene(&id, name, None, &SceneDefaults::default(), &[])
            .await?;
        tx.set_managed_by(&id, Some(manager)).await?;
        tx.commit().await?;
        Ok((id, true))
    }

    /// Makes the live graph as wanted; false if it was so already.
    async fn apply_managed(
        &self,
        scene_id: &str,
        name: String,
        max_hops: Option<u32>,
        input: ManagedInput,
    ) -> Result<(BTreeMap<String, String>, bool), ServiceError> {
        let _guard = self.lock.lock().await;
        let mut conn = self.conn().await?;
        let scene = conn.get_scene(scene_id).await.map_err(not_found("scene"))?;
        let mut target = live_target(&mut *conn, &scene).await?;
        drop(conn);
        let before = Print::of(&target);

        target.name = name;
        target.max_hops = max_hops;
        target.defaults = input.scene.defaults;
        target.groups = input.scene.groups.unwrap_or_default();

        let keys: BTreeMap<String, String> = input
            .nodes
            .keys()
            .map(|key| (key.clone(), node_id(scene_id, key)))
            .collect();
        let edge_id = |e: &ManagedEdge| id_of(scene_id, "edge", &format!("{}\n{}", e.from, e.to));
        let edge_ids: HashSet<String> = input.edges.iter().map(edge_id).collect();
        target.nodes.retain(|n| keys.values().any(|id| *id == n.id));
        target.edges.retain(|e| edge_ids.contains(&e.id));

        for (key, node) in input.nodes {
            self.managed_node(scene_id, &mut target, &keys[&key], node)
                .await
                .map_err(|e| prefix_error(e, &format!("nodes.{key}")))?;
        }
        for (i, edge) in input.edges.into_iter().enumerate() {
            let id = edge_id(&edge);
            let input = EdgeInput {
                name: edge.name,
                source_node_id: format!("${}", edge.from),
                target_node_id: format!("${}", edge.to),
                mapping: edge.mapping,
            };
            let made = self
                .batch_edge(scene_id, &target, &keys, &id, input)
                .await
                .map_err(|e| prefix_error(e, &format!("edges[{i}]")))?;
            put(&mut target.edges, made, |e: &TargetEdge| &e.id);
        }
        check_rules(scene_id, &target)?;
        let entries = target
            .nodes
            .iter()
            .map(|n| {
                let node = n.as_node(scene_id)?;
                Ok((node.id, node.config, node.plugin_id))
            })
            .collect::<Result<Vec<_>, ServiceError>>()?;
        self.refuse_group_problems(scene.enabled, &target.groups, &entries)
            .await?;

        if Print::of(&target) == before {
            return Ok((keys, false));
        }
        for node in &target.nodes {
            self.publish_configured(node.configured.as_ref()).await?;
        }
        let mut conn = self.conn().await?;
        let mut tx = conn.begin().await?;
        let applied = self.apply_graph(&mut *tx, &scene, &target).await?;
        tx.commit().await?;
        self.after_apply(&mut *conn, &scene, &applied, false)
            .await?;
        Ok((keys, true))
    }

    async fn managed_node(
        &self,
        scene_id: &str,
        target: &mut TargetGraph,
        id: &str,
        input: NodeInput,
    ) -> Result<(), ServiceError> {
        let position = layout(&input)?;
        let old = target.nodes.iter_mut().find(|n| n.id == id);
        let (existing, ui, files) = match old {
            None => (None, None, vec![]),
            Some(old) => (
                Some(old.as_node(scene_id)?),
                old.ui.take(),
                std::mem::take(&mut old.uploads),
            ),
        };
        let ui = match position {
            Some(p) => {
                let mut merged = NodeLayout::from_json(ui.as_deref());
                merged.set_position(Some(p));
                merged.to_json()
            }
            None => ui,
        };
        // The manager gives the whole node: a secret it leaves out is gone,
        // not kept as an editor's would be.
        let existing = match existing {
            Some(node) => Some(self.without_omitted_secrets(node, &input).await?),
            None => None,
        };
        let prepared = self
            .prepare_node(
                Store::Live,
                scene_id,
                id,
                input,
                existing.as_ref(),
                target.settings(),
            )
            .await?;
        let mut node = target_node(id, prepared, files);
        node.ui = ui;
        put(&mut target.nodes, node, |n: &TargetNode| &n.id);
        Ok(())
    }

    async fn without_omitted_secrets(
        &self,
        mut node: Node,
        input: &NodeInput,
    ) -> Result<Node, ServiceError> {
        node.config.token = None;
        node.config.configurator = None;
        let Ok(plugin) = self.plugins.get(&node.plugin_id).await else {
            return Ok(node);
        };
        let rules = NodeRules::of(&plugin).map_err(ServiceError::Unknown)?;
        let given = input.config.get("launch_args");
        if let Some(args) = node.config.launch_args.as_object_mut() {
            for pointer in rules.spec.secrets() {
                let key = pointer.trim_start_matches('/');
                if given.and_then(|g| g.get(key)).is_none() {
                    args.remove(key);
                }
            }
        }
        Ok(node)
    }

    /// The manager's scene.
    pub(crate) async fn get_managed(&self, manager: &str) -> Result<Scene, ServiceError> {
        let mut conn = self.conn().await?;
        let id = conn
            .managed_scene_id(manager)
            .await?
            .ok_or(ServiceError::NotFound("scene"))?;
        Ok(conn.get_scene(&id).await?)
    }

    pub(crate) async fn delete_managed(&self, manager: &str) -> Result<(), ServiceError> {
        let id = self.get_managed(manager).await?.id;
        self.delete_scene(&id).await
    }

    /// From now on nobody manages the scene: it stays as it is, and people
    /// may change it.
    pub(crate) async fn release(&self, id: &str) -> Result<Scene, ServiceError> {
        let _guard = self.lock.lock().await;
        let mut conn = self.conn().await?;
        let mut tx = conn.begin().await?;
        let scene = tx.get_scene(id).await.map_err(not_found("scene"))?;
        if let Some(manager) = &scene.managed_by {
            tx.set_managed_by(id, None).await?;
            tx.commit().await?;
            log::info!("Scene service: scene [{id}] released from {manager:?}");
        }
        Ok(Scene {
            managed_by: None,
            ..scene
        })
    }

    /// Refuses a change to a managed scene (one that isn't there passes: the
    /// change itself says so).
    pub(crate) async fn refuse_managed(&self, id: &str) -> Result<(), ServiceError> {
        match self.get_scene(id).await {
            Ok(Scene {
                managed_by: Some(manager),
                ..
            }) => Err(ServiceError::Conflict(
                format!("this scene is managed by {manager}"),
                vec!["change it there, or release it to change it here".into()],
            )),
            Ok(_) | Err(ServiceError::NotFound(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

/// `item` in the place of the one with its id, or at the end.
fn put<T>(items: &mut Vec<T>, item: T, id: impl Fn(&T) -> &String) {
    match items.iter().position(|i| id(i) == id(&item)) {
        Some(at) => items[at] = item,
        None => items.push(item),
    }
}

/// What tells one graph from another: settings, content and layout.
#[derive(PartialEq)]
struct Print {
    name: String,
    max_hops: Option<u32>,
    defaults: SceneDefaults,
    groups: Vec<Group>,
    rows: BTreeMap<String, (String, Option<String>)>,
}

impl Print {
    fn of(graph: &TargetGraph) -> Self {
        let nodes = graph.nodes.iter().map(|n| (&n.id, n.hash(), &n.ui));
        let edges = graph.edges.iter().map(|e| (&e.id, e.hash(), &e.ui));
        Self {
            name: graph.name.clone(),
            max_hops: graph.max_hops,
            defaults: graph.defaults.clone(),
            groups: graph.groups.clone(),
            rows: nodes
                .chain(edges)
                .map(|(id, hash, ui)| (id.clone(), (hash, ui.clone())))
                .collect(),
        }
    }
}
