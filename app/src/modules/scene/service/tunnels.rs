//! Scene tunnels in the scene service (`modules/tunnel.rs`): one sink per
//! broadcast id among the live scenes, the sources' copies of their sink's
//! payload schema and transport, the checks, and the server-wide list.

use super::{Node, Service, ServiceError};
use crate::modules::node_config::NodeConfig;
use crate::modules::tunnel::{self, TunnelNodeRow};
use crate::storage::{NodeValues, Ops, Store};
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use utoipa::ToSchema;

/// A tunnel node somewhere: what the rules need of it.
#[derive(Debug, Clone)]
pub(super) struct End {
    pub scene_name: String,
    pub node_id: String,
    pub broadcast_id: String,
    pub sink: bool,
    pub schema: Option<Value>,
    pub transport: Option<Value>,
}

impl End {
    fn of_row(row: &TunnelNodeRow) -> Option<Self> {
        let args = row.launch_args();
        Some(Self {
            scene_name: row.scene_name.clone(),
            node_id: row.node_id.clone(),
            broadcast_id: tunnel::broadcast_id(&args)?.to_string(),
            sink: row.is_sink(),
            schema: tunnel::schema(&args).cloned(),
            transport: copied(&args, "transport"),
        })
    }

    fn of_node(node: &Node, scene_name: &str) -> Option<Self> {
        if !tunnel::is_tunnel(&node.plugin_id) {
            return None;
        }
        Some(Self {
            scene_name: scene_name.to_string(),
            node_id: node.id.clone(),
            broadcast_id: tunnel::broadcast_id(&node.config.launch_args)?.to_string(),
            sink: node.plugin_id == tunnel::SINK,
            schema: tunnel::schema(&node.config.launch_args).cloned(),
            transport: copied(&node.config.launch_args, "transport"),
        })
    }

    fn label(&self) -> String {
        format!("node {} in scene {:?}", self.node_id, self.scene_name)
    }
}

/// A setting a source copies from its sink (`None` when unset).
fn copied(args: &Value, key: &str) -> Option<Value> {
    args.get(key).filter(|v| !v.is_null()).cloned()
}

/// The settings a tunnel source keeps copies of.
const COPIES: [&str; 2] = ["schema", "transport"];

/// The tunnel nodes a scene's store sees: this store's own (a draft's in
/// place of the scene's live ones), and the live ones of the other scenes
/// sharing a broadcast id with them (or `also`: a node about to be saved).
pub(super) async fn world(
    conn: &mut (impl Ops + ?Sized),
    store: Store,
    scene_id: &str,
    scene_name: &str,
    also: Option<&str>,
) -> Result<Vec<End>, ServiceError> {
    let mut ends = vec![];
    for row in conn.list_nodes(store, scene_id).await? {
        if tunnel::is_tunnel(&row.plugin_id) {
            let node = Node::try_from(row)?;
            ends.extend(End::of_node(&node, scene_name));
        }
    }
    // The other scenes with one of these broadcast ids (the check index).
    let keys: Vec<String> = ends
        .iter()
        .map(|e| e.broadcast_id.as_str())
        .chain(also)
        .map(super::checks::tunnel_key)
        .collect();
    for other in conn.scenes_with_keys(scene_id, &keys, &[], false).await? {
        let Ok(scene) = conn.get_scene(&other).await else {
            continue; // deleted meanwhile
        };
        for row in conn.list_nodes(Store::Live, &other).await? {
            if tunnel::is_tunnel(&row.plugin_id) {
                let node = Node::try_from(row)?;
                ends.extend(End::of_node(&node, &scene.name));
            }
        }
    }
    Ok(ends)
}

fn sinks<'a>(world: &'a [End], broadcast_id: &str) -> Vec<&'a End> {
    world
        .iter()
        .filter(|e| e.sink && e.broadcast_id == broadcast_id)
        .collect()
}

/// A tunnel node's problems and warnings, against `world` (which holds it).
pub(super) fn check(world: &[End], node: &Node) -> (Vec<String>, Vec<String>) {
    let (mut problems, mut warnings) = (vec![], vec![]);
    let Some(id) = tunnel::broadcast_id(&node.config.launch_args) else {
        return (problems, warnings); // the launch-args check says so
    };
    let found = sinks(world, id);
    if node.plugin_id == tunnel::SINK
        && let Err(e) = tunnel::Transport::of(&node.config.launch_args).and_then(|t| t.log())
    {
        problems.push(e);
    }
    if node.plugin_id == tunnel::SINK {
        let others: Vec<String> = found
            .iter()
            .filter(|e| e.node_id != node.id)
            .map(|e| e.label())
            .collect();
        if !others.is_empty() {
            problems.push(format!(
                "broadcast_id {id:?} is taken by another tunnel sink ({}); each id has one sink on the server",
                others.join(", ")
            ));
        }
    } else {
        match found.as_slice() {
            [] => problems.push(format!(
                "no tunnel sink has broadcast_id {id:?}: add one (in this scene or another) or pick another id"
            )),
            [sink] if sink.schema.as_ref() != tunnel::schema(&node.config.launch_args) => {
                warnings.push(format!(
                    "its copy of the sink's payload schema ({}) is out of date; it's updated when the node is saved or the change goes live",
                    sink.label()
                ));
            }
            [sink] if sink.transport != copied(&node.config.launch_args, "transport") => {
                warnings.push(format!(
                    "its copy of the sink's transport ({}) is out of date; it's updated when the node is saved or the change goes live",
                    sink.label()
                ));
            }
            _ => {} // the sinks' own problem
        }
    }
    (problems, warnings)
}

/// Broadcast ids with more than one live sink.
fn duplicates(rows: &[TunnelNodeRow]) -> BTreeMap<String, Vec<String>> {
    let mut by_id: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for end in rows.iter().filter_map(End::of_row).filter(|e| e.sink) {
        by_id
            .entry(end.broadcast_id.clone())
            .or_default()
            .push(end.label());
    }
    by_id.retain(|_, sinks| sinks.len() > 1);
    by_id
}

/// The broadcast ids already shared by several live sinks (an import can
/// leave such a clash; only new ones refuse a live save).
pub(super) async fn duplicate_ids(
    conn: &mut (impl Ops + ?Sized),
) -> Result<BTreeSet<String>, ServiceError> {
    Ok(duplicates(&conn.tunnel_nodes().await?)
        .into_keys()
        .collect())
}

/// Refuses a live change (in its transaction) that gives a broadcast id a
/// second sink.
pub(super) async fn refuse_new_duplicates(
    tx: &mut (impl Ops + ?Sized),
    before: &BTreeSet<String>,
) -> Result<(), ServiceError> {
    let details: Vec<String> = duplicates(&tx.tunnel_nodes().await?)
        .into_iter()
        .filter(|(id, _)| !before.contains(id))
        .map(|(id, sinks)| format!("broadcast_id {id:?}: tunnel sinks {}", sinks.join(", ")))
        .collect();
    if details.is_empty() {
        Ok(())
    } else {
        Err(ServiceError::Conflict(
            "a broadcast id has one tunnel sink on the server".into(),
            details,
        ))
    }
}

/// What a tunnel source copies of its sink, as its world sees it (by
/// [`COPIES`]' order): `None`s when there's no single sink with its id.
fn sink_copies(world: &[End], launch_args: &Value) -> [Option<Value>; 2] {
    let Some(id) = tunnel::broadcast_id(launch_args) else {
        return [None, None];
    };
    match sinks(world, id).as_slice() {
        [sink] => [sink.schema.clone(), sink.transport.clone()],
        _ => [None, None],
    }
}

/// Sets a source's copies (or removes them); whether any changed.
fn set_copies(launch_args: &mut Value, copies: [Option<Value>; 2]) -> bool {
    let Some(args) = launch_args.as_object_mut() else {
        return false;
    };
    let mut changed = false;
    for (key, value) in COPIES.into_iter().zip(copies) {
        let before = args.get(key).cloned();
        match value {
            Some(v) => {
                args.insert(key.into(), v);
            }
            None => {
                args.remove(key);
            }
        }
        changed |= before != args.get(key).cloned();
    }
    changed
}

/// One tunnel in the server-wide list.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub(crate) struct TunnelInfo {
    pub broadcast_id: String,
    /// Its sink(s): one, unless an import left a clash (a check problem).
    pub sinks: Vec<TunnelEnd>,
    pub sources: Vec<TunnelEnd>,
}

/// A live tunnel node, for the list.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub(crate) struct TunnelEnd {
    pub scene_id: String,
    pub scene_name: String,
    pub scene_enabled: bool,
    pub node_id: String,
    pub node_name: Option<String>,
}

impl Service {
    /// A tunnel source's copies of its sink's schema and transport, for a
    /// save in `store`.
    pub(super) async fn fill_tunnel_schema(
        &self,
        store: Store,
        scene_id: &str,
        config: &mut NodeConfig,
    ) -> Result<(), ServiceError> {
        // The save holds a connection meanwhile.
        let mut conn = self.db.lookup().await?;
        let name = match conn.get_scene(scene_id).await {
            Ok(scene) => scene.name,
            Err(_) => String::new(),
        };
        let id = tunnel::broadcast_id(&config.launch_args);
        let world = world(&mut *conn, store, scene_id, &name, id).await?;
        let copies = sink_copies(&world, &config.launch_args);
        set_copies(&mut config.launch_args, copies);
        Ok(())
    }

    #[cfg_attr(
        not(feature = "cluster"),
        allow(dead_code, reason = "cluster mode's remote subscribers")
    )]
    /// A push tunnel's subscribers: the live tunnel sources of enabled
    /// scenes with this broadcast id whose copy of the sink's transport is
    /// push, as (scene id, node id).
    pub(crate) async fn push_subscribers(
        &self,
        broadcast_id: &str,
    ) -> Result<Vec<(String, String)>, ServiceError> {
        let mut conn = self.conn().await?;
        Ok(conn
            .tunnel_nodes()
            .await?
            .into_iter()
            .filter(|row| !row.is_sink() && row.scene_enabled)
            .filter(|row| {
                let args = row.launch_args();
                tunnel::broadcast_id(&args) == Some(broadcast_id)
                    && !tunnel::reads_log(&row.plugin_id, &args)
            })
            .map(|row| (row.scene_id, row.node_id))
            .collect())
    }

    /// What tunnel logs are in use: per log store (`None`: the default)
    /// and broadcast id, the readers (`<scene id>/<node id>`) of the live
    /// log sources. A live log sink keeps its log; sources keep their
    /// place in it while their sink's settings (their copy) say log.
    pub(crate) async fn tunnel_logs_in_use(
        &self,
    ) -> Result<
        std::collections::HashMap<(Option<String>, String), std::collections::HashSet<String>>,
        ServiceError,
    > {
        let mut conn = self.conn().await?;
        let mut out: std::collections::HashMap<_, std::collections::HashSet<String>> =
            Default::default();
        for row in conn.tunnel_nodes().await? {
            let args = row.launch_args();
            let Some(id) = tunnel::broadcast_id(&args) else {
                continue;
            };
            let Ok(Some(log)) = tunnel::Transport::of(&args).and_then(|t| t.log()) else {
                continue;
            };
            let readers = out.entry((log.store, id.to_string())).or_default();
            if !row.is_sink() {
                readers.insert(format!("{}/{}", row.scene_id, row.node_id));
            }
        }
        Ok(out)
    }

    /// Brings every live tunnel source's copies up to date with its
    /// sink, and reloads the enabled scenes that changed. Returns how many
    /// sources changed.
    pub(crate) async fn sync_tunnels(&self) -> Result<usize, ServiceError> {
        let _guard = self.lock.lock().await;
        let mut conn = self.conn().await?;
        let rows = conn.tunnel_nodes().await?;
        let world: Vec<End> = rows.iter().filter_map(End::of_row).collect();
        let mut stale = vec![];
        for row in rows.iter().filter(|r| !r.is_sink()) {
            let mut args = row.launch_args();
            // Several sinks (a clash): left alone until it's resolved.
            let Some(id) = tunnel::broadcast_id(&args) else {
                continue;
            };
            if sinks(&world, id).len() > 1 {
                continue;
            }
            let copies = sink_copies(&world, &args);
            if set_copies(&mut args, copies) {
                stale.push((row, args));
            }
        }
        if stale.is_empty() {
            return Ok(0);
        }
        let mut tx = conn.begin().await?;
        let mut scenes = BTreeSet::new();
        for (row, args) in &stale {
            let node = tx
                .get_node(Store::Live, &row.scene_id, &row.node_id)
                .await?;
            let mut config: Value = serde_json::from_str(&node.config)
                .map_err(|e| ServiceError::Unknown(format!("node {}: config: {e}", node.id)))?;
            config["launch_args"] = args.clone();
            let config = config.to_string();
            tx.update_node(
                Store::Live,
                &row.scene_id,
                &row.node_id,
                &NodeValues {
                    name: node.name.as_deref(),
                    node_type: &node.node_type,
                    plugin_id: &node.plugin_id,
                    plugin_version: node.plugin_version.as_deref(),
                    config: &config,
                },
            )
            .await?;
            if scenes.insert(row.scene_id.clone()) {
                tx.bump_revision(&row.scene_id).await?;
            }
        }
        tx.commit().await?;
        for row in &stale {
            log::info!(
                "Tunnel source {} in scene {:?}: now in step with its sink (payload schema, transport)",
                row.0.node_id,
                row.0.scene_name
            );
        }
        for scene_id in scenes {
            if stale
                .iter()
                .any(|(r, _)| r.scene_id == scene_id && r.scene_enabled)
            {
                self.director.request_reload(&scene_id);
            }
        }
        Ok(stale.len())
    }

    /// Keeps the tunnel sources in step with their sinks: a sync after each
    /// change to the scenes (and once at start), where the stored checks are
    /// written (a single server, or the cluster's assigner: one instance
    /// writes the copies, the others hear of them).
    pub(crate) fn watch_tunnels(&'static self) {
        let mut changes = self.changes();
        tokio::spawn(async move {
            let mut role = crate::modules::cluster::role_watch();
            loop {
                if super::checks::may_check()
                    && let Err(e) = self.sync_tunnels().await
                {
                    log::warn!("Scene tunnels: couldn't update the sources' schemas: {e}");
                }
                // The sync's own change wakes this once more; it finds nothing.
                changes.borrow_and_update();
                tokio::select! {
                    changed = changes.changed() => if changed.is_err() { return },
                    // Becoming the assigner: a sync of everything.
                    Some(()) = role.changed() => {}
                }
            }
        });
    }

    /// Every broadcast id with a live tunnel node, server-wide.
    pub(crate) async fn tunnels(&self) -> Result<Vec<TunnelInfo>, ServiceError> {
        let mut conn = self.conn().await?;
        let mut list: BTreeMap<String, TunnelInfo> = BTreeMap::new();
        for row in conn.tunnel_nodes().await? {
            let Some(id) = tunnel::broadcast_id(&row.launch_args()).map(str::to_string) else {
                continue;
            };
            let info = list.entry(id.clone()).or_insert_with(|| TunnelInfo {
                broadcast_id: id,
                sinks: vec![],
                sources: vec![],
            });
            let end = TunnelEnd {
                scene_id: row.scene_id.clone(),
                scene_name: row.scene_name.clone(),
                scene_enabled: row.scene_enabled,
                node_id: row.node_id.clone(),
                node_name: row.node_name.clone(),
            };
            if row.is_sink() {
                info.sinks.push(end);
            } else {
                info.sources.push(end);
            }
        }
        Ok(list.into_values().collect())
    }
}
