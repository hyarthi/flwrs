pub(crate) mod apply;
pub(crate) mod checks;
#[cfg(test)]
mod checks_tests;
#[cfg(all(test, unix))]
mod configure_tests;
pub(crate) mod draft;
#[cfg(test)]
mod draft_tests;
#[cfg(test)]
mod groups_tests;
pub(crate) mod managed;
#[cfg(test)]
mod managed_tests;
pub(crate) mod mapping_test;
pub(crate) mod preflight;
#[cfg(test)]
mod state_tests;
pub(crate) mod states;
mod transfer;
pub(crate) mod tunnels;
#[cfg(test)]
mod tunnels_tests;
pub(crate) mod uploads;

pub(crate) use uploads::{NodeFiles, NodeUpload, stored_name};

use crate::modules::changes::ChangeLock;
use crate::modules::configurator;
use crate::modules::director::DirectorHandle;
use crate::modules::director::handle::{SceneState, SceneStatus};
use crate::modules::mapping::{self, MappingSpec};
use crate::modules::node_config::{NodeConfig, SceneDefaults, WhenFull};
use crate::modules::plugin::node_rules::{NodeRules, Side};
use crate::modules::plugin::service::{
    Plugin, Service as PluginService, ServiceError as PluginError,
};
use crate::modules::reservations::{self, Declared, ResourceType, Scope};
use crate::modules::scene::graph;
use crate::modules::scene::groups::{self as scene_groups, Member, NodeDevice, NodeThreads, Split};
use crate::modules::scene::placement::{self, Needs, nowhere};
pub(crate) use crate::storage::Store;
use crate::storage::{EdgeValues, MainStore, NodeValues, Ops, StoreError, Topic};
use chrono::Local;
use flwrs_plugin::package::configure::{self, Configured};
use flwrs_plugin::schema::payload::SchemaDefinition;
use flwrs_types::groups::{self, Group};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use thiserror::Error;
use ulid::Ulid;

const MAX_NAME_CHARS: usize = 200;

#[derive(Debug, Clone)]
pub(crate) struct Scene {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    /// Hop limit for this scene; `None` = the server default.
    pub max_hops: Option<u32>,
    /// Defaults for the scene's nodes (durable queues, remote auth).
    pub defaults: SceneDefaults,
    /// Groups of the scene's nodes (membership is on the nodes).
    pub groups: Vec<Group>,
    /// Counts committed changes to the live graph (settings, nodes, edges,
    /// uploads); a draft remembers the one it's based on.
    pub revision: i64,
    /// Who keeps the scene from outside (`managed.rs`): only it changes it.
    pub managed_by: Option<String>,
    pub create_time: chrono::DateTime<Local>,
    pub update_time: chrono::DateTime<Local>,
}

#[derive(Debug, Clone)]
pub(crate) struct NodeRow {
    pub id: String,
    pub name: Option<String>,
    pub scene_id: String,
    pub node_type: String,
    pub plugin_id: String,
    pub plugin_version: Option<String>,
    pub config: String,
    /// Layout (`Position` as JSON); not part of the node's content.
    pub ui: Option<String>,
    pub create_time: chrono::DateTime<Local>,
    pub update_time: chrono::DateTime<Local>,
}

/// Where a node sits on the editor's canvas. Layout only: setting it is no
/// change to the graph (no revision, no reload, no draft change).
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Position {
    pub x: f64,
    pub y: f64,
}

/// Canvas coordinates beyond this are refused (a typo, not a layout).
const MAX_COORDINATE: f64 = 1e7;

impl Position {
    pub(crate) fn check(&self) -> Result<(), String> {
        if self.x.is_finite()
            && self.y.is_finite()
            && self.x.abs() <= MAX_COORDINATE
            && self.y.abs() <= MAX_COORDINATE
        {
            Ok(())
        } else {
            Err(format!(
                "position: x and y must be finite numbers within ±{MAX_COORDINATE}"
            ))
        }
    }

    /// As stored in the `ui` column.
    pub(crate) fn to_json(self) -> String {
        serde_json::to_string(&self).expect("a position serializes")
    }

    /// From the `ui` column; anything unreadable counts as no position.
    pub(crate) fn from_json(text: Option<&str>) -> Option<Self> {
        text.and_then(|t| serde_json::from_str::<Self>(t).ok())
            .filter(|p| p.check().is_ok())
    }
}

/// Where a graph setting's inner nodes sit, by setting and inner node id.
pub(crate) type InnerLayout = BTreeMap<String, BTreeMap<String, Position>>;

/// Inner nodes one setting of a node may place.
const MAX_INNER_POSITIONS: usize = 4096;
/// The longest setting or inner node id in a layout.
const MAX_INNER_KEY: usize = 128;

/// A node's `ui` column: its place on the canvas and, beside it, those of
/// the inner nodes of its graph settings.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct NodeLayout {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    x: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    y: Option<f64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    inner: InnerLayout,
}

impl NodeLayout {
    /// From the `ui` column; what's unreadable counts as not placed.
    pub(crate) fn from_json(text: Option<&str>) -> Self {
        let mut layout: Self = text
            .and_then(|t| serde_json::from_str(t).ok())
            .unwrap_or_default();
        layout.keep_valid();
        layout
    }

    fn keep_valid(&mut self) {
        if self.position().is_none() {
            (self.x, self.y) = (None, None);
        }
        self.inner.retain(|setting, places| {
            places.retain(|id, p| id.len() <= MAX_INNER_KEY && p.check().is_ok());
            setting.len() <= MAX_INNER_KEY && !places.is_empty()
        });
    }

    pub(crate) fn position(&self) -> Option<Position> {
        let p = Position {
            x: self.x?,
            y: self.y?,
        };
        p.check().is_ok().then_some(p)
    }

    pub(crate) fn set_position(&mut self, position: Option<Position>) {
        (self.x, self.y) = (position.map(|p| p.x), position.map(|p| p.y));
    }

    /// Takes a file's inner layout; bad entries are dropped.
    pub(crate) fn set_inner(&mut self, inner: InnerLayout) {
        self.inner = inner;
        self.keep_valid();
    }

    /// Places (or, with `None`, forgets) inner nodes of one setting.
    fn place_inner(&mut self, setting: &str, places: &BTreeMap<String, Option<Position>>) {
        let entry = self.inner.entry(setting.to_string()).or_default();
        for (id, position) in places {
            match position {
                Some(p) => {
                    entry.insert(id.clone(), *p);
                }
                None => {
                    entry.remove(id);
                }
            }
        }
        if entry.is_empty() {
            self.inner.remove(setting);
        }
    }

    /// As the `ui` column holds it; `None` when there's nothing to hold.
    pub(crate) fn to_json(&self) -> Option<String> {
        (self.x.is_some() || !self.inner.is_empty())
            .then(|| serde_json::to_string(self).expect("a layout serializes"))
    }
}

/// What a layout request places inside nodes: node → setting → inner node.
pub(crate) type InnerPlaces =
    BTreeMap<String, BTreeMap<String, BTreeMap<String, Option<Position>>>>;

/// A node using a plugin.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub(crate) struct PluginUse {
    pub plugin_id: String,
    pub scene_id: String,
    pub scene_name: String,
    pub node_id: String,
    pub node_name: Option<String>,
    /// Only in the scene's draft (not live yet): it doesn't keep the plugin
    /// from being deleted.
    pub draft_only: bool,
}

/// A node's inbound queue as the director sets it up.
#[derive(Debug, Clone, PartialEq, serde::Serialize, utoipa::ToSchema)]
pub(crate) struct NodeQueueView {
    pub kind: QueueKindView,
    #[schema(value_type = String)]
    pub when_full: crate::modules::node_config::WhenFull,
}

/// Where a queue keeps its events.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum QueueKindView {
    /// In memory; lost on a restart.
    Memory,
    /// In memory, overflowing to disk.
    Spill,
    /// On disk until delivered; survives a restart.
    Durable,
    /// A cool scene's node in a cluster: one queue in the shared queue
    /// store, every replica's.
    Shared,
}

/// A scene node: one plugin instance.
#[derive(Debug, Clone)]
pub(crate) struct Node {
    pub id: String,
    pub name: Option<String>,
    pub scene_id: String,
    /// SOURCE, SINK or TRANSFORM. Created through the API it's the plugin's
    /// type; an imported node keeps its type even if this server's plugin
    /// differs (then the scene has a problem).
    pub node_type: String,
    /// Registry id of the plugin. Not a foreign key: an imported scene may
    /// name a plugin this server doesn't have.
    pub plugin_id: String,
    /// The plugin version the node was configured with, if known.
    pub plugin_version: Option<String>,
    pub config: NodeConfig,
    /// Where the node sits on the editor's canvas, if placed.
    pub position: Option<Position>,
    /// Where the inner nodes of its graph settings sit (layout, like `position`).
    pub inner_layout: InnerLayout,
    pub create_time: chrono::DateTime<Local>,
    pub update_time: chrono::DateTime<Local>,
    /// The launch-args secrets the plugin declares (JSON pointers) and
    /// whether this node has each set. Filled by the API-facing reads and
    /// writes; empty when the plugin isn't installed.
    pub secrets: BTreeMap<String, bool>,
    /// The files uploaded to the node. Filled for the director's snapshot
    /// and for `check`.
    pub uploads: Vec<NodeUpload>,
    /// What a save has to say about the change it made (e.g. the node's
    /// state starting over somewhere else). Empty but on saves.
    pub warnings: Vec<String>,
}

impl TryFrom<NodeRow> for Node {
    type Error = ServiceError;

    fn try_from(row: NodeRow) -> Result<Self, ServiceError> {
        let value: Value = serde_json::from_str(&row.config).map_err(|e| {
            ServiceError::Unknown(format!("node {} has unreadable config: {e}", row.id))
        })?;
        let config = NodeConfig::parse(&value).map_err(|e| {
            ServiceError::Unknown(format!("node {} has an outdated config: {e}", row.id))
        })?;
        let layout = NodeLayout::from_json(row.ui.as_deref());
        Ok(Self {
            id: row.id,
            name: row.name,
            scene_id: row.scene_id,
            node_type: row.node_type,
            plugin_id: row.plugin_id,
            plugin_version: row.plugin_version,
            config,
            position: layout.position(),
            inner_layout: layout.inner,
            create_time: row.create_time,
            update_time: row.update_time,
            secrets: BTreeMap::new(),
            uploads: vec![],
            warnings: vec![],
        })
    }
}

#[derive(Debug, Clone)]
pub(crate) struct EdgeRow {
    pub id: String,
    pub name: Option<String>,
    pub scene_id: String,
    pub source_node_id: String,
    pub target_node_id: String,
    pub mapping: Option<String>,
    /// Layout (`Position` as JSON: where the edge's box sits); not content.
    pub ui: Option<String>,
    pub create_time: chrono::DateTime<Local>,
    pub update_time: chrono::DateTime<Local>,
}

/// A directed data handover between two nodes of a scene.
#[derive(Debug, Clone)]
pub(crate) struct Edge {
    pub id: String,
    pub name: Option<String>,
    pub scene_id: String,
    pub source_node_id: String,
    pub target_node_id: String,
    /// `None` = pass events through as-is.
    pub mapping: Option<Value>,
    /// The point the edge passes through on the canvas (its box), if placed.
    pub via: Option<Position>,
    pub create_time: chrono::DateTime<Local>,
    pub update_time: chrono::DateTime<Local>,
}

/// The scene's settings a node is saved under.
#[derive(Clone, Copy)]
pub(super) struct SceneSettings<'a> {
    pub defaults: &'a SceneDefaults,
    pub groups: &'a [Group],
}

/// What the director runs: a scene, its graph, and the registry entries of
/// the plugins its nodes use (a missing entry means the plugin isn't registered).
#[derive(Debug, Clone)]
pub(crate) struct SceneSnapshot {
    pub scene: Scene,
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
    pub plugins: HashMap<String, crate::modules::plugin::service::Plugin>,
}

impl From<EdgeRow> for Edge {
    fn from(row: EdgeRow) -> Self {
        Self {
            mapping: row
                .mapping
                .as_deref()
                .and_then(|m| serde_json::from_str(m).ok()),
            via: Position::from_json(row.ui.as_deref()),
            id: row.id,
            name: row.name,
            scene_id: row.scene_id,
            source_node_id: row.source_node_id,
            target_node_id: row.target_node_id,
            create_time: row.create_time,
            update_time: row.update_time,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct NodeInput {
    pub name: Option<String>,
    pub plugin_id: String,
    /// Optional; if given it must match the plugin's type.
    pub node_type: Option<String>,
    pub config: Value,
    /// Where to place the node; `None` keeps its position (or none, new).
    pub position: Option<Position>,
}

#[derive(Debug, Clone)]
pub(crate) struct EdgeInput {
    pub name: Option<String>,
    pub source_node_id: String,
    pub target_node_id: String,
    pub mapping: Value,
}

#[derive(Error, Debug)]
pub(crate) enum ServiceError {
    #[error("{0} not found")]
    NotFound(&'static str),
    #[error("invalid request")]
    Invalid(Vec<String>),
    #[error("{0}")]
    Conflict(String, Vec<String>),
    #[error("storage error: {0}")]
    Store(StoreError),
    #[error("unknown error occurred: {0}")]
    Unknown(String),
    /// A service this one needs (e.g. the director) isn't answering.
    #[error("{0}")]
    Unavailable(String),
    /// Not something the API hands out (e.g. a secret upload's content).
    #[error("{0}")]
    Forbidden(String),
}

impl From<StoreError> for ServiceError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::NotFound => ServiceError::NotFound("record"),
            StoreError::Unique(_) => ServiceError::Conflict("already exists".into(), vec![]),
            StoreError::ForeignKey(_) => {
                ServiceError::Invalid(vec!["refers to something that doesn't exist".into()])
            }
            other => ServiceError::Store(other),
        }
    }
}

/// Maps "not found" to a not-found error for `what`.
fn not_found(what: &'static str) -> impl Fn(StoreError) -> ServiceError {
    move |e| match e {
        StoreError::NotFound => ServiceError::NotFound(what),
        other => other.into(),
    }
}

/// A page of a list: offset, limit and search words.
pub(crate) type ListFilters = crate::storage::PageQuery;

/// Config-time management of scenes and their graphs (nodes and edges).
/// Committed changes to enabled scenes are passed to the director.
pub(crate) struct Service {
    db: &'static dyn MainStore,
    plugins: &'static PluginService,
    director: DirectorHandle,
    /// Where nodes' folders and uploaded files are.
    files: NodeFiles,
    /// Serializes graph changes, so whole-scene checks see a stable graph.
    /// Also held while uploaded files are stored or removed. Its release
    /// counts as a change for the live views (`changes()`).
    lock: ChangeLock,
    /// `[director] preflight_retry`: how a held-back draft submit retries.
    preflight_retry: crate::modules::node_config::PreflightRetryConfig,
    /// The draft submits waiting on their pre-flight checks, by scene.
    submit_waits: parking_lot::Mutex<HashMap<String, draft::submit::SubmitWait>>,
    /// What the director runs (for pre-flight checks' `releasing`).
    running: parking_lot::Mutex<preflight::RunningScenes>,
    /// Enabled scenes' placement needs as [`Service::placement_needs`] last
    /// worked them out, by scene: kept while the scene's revision and the
    /// plugin registry's change counter stay, so the assigner's rounds read
    /// only the scenes that changed.
    needs_cache: parking_lot::Mutex<HashMap<String, CachedNeeds>>,
    /// The label names scenes' needs asked for so far: only these tell
    /// instances apart for the stored checks (`checks.rs`).
    label_names: parking_lot::Mutex<BTreeSet<String>>,
}

/// A scene's placement needs, and what they were worked out from.
struct CachedNeeds {
    revision: i64,
    plugins: u64,
    needs: Needs,
}

type Conn = Box<dyn Ops>;

/// A node in a scene that several instances run at once: its state (if
/// any) must be on the server, split by slots (manifest `slots`), so each
/// instance keeps its slots' share and a slot's share moves with it.
/// A node's problems and warnings as a cool scene runs it (its replicas on
/// several instances, sharing its queue), or settings only a cool scene
/// uses.
fn cool_notes(
    node: &Node,
    plugin: &Plugin,
    rules: &NodeRules,
    defaults: &SceneDefaults,
) -> (Vec<String>, Vec<String>) {
    let (mut problems, mut warnings) = (vec![], vec![]);
    if !defaults.is_cool() {
        if node.config.replicas.is_some() || node.config.delivery.is_some() {
            warnings.push(
                "config.replicas and config.delivery are a cool scene's (defaults.mode: cool): \
                 ignored"
                    .into(),
            );
        }
        return (problems, warnings);
    }
    let manifest = plugin.parsed_manifest();
    let alone = crate::modules::cool::runs_alone(
        &node.node_type,
        &node.plugin_id,
        manifest.as_ref(),
        &node.config.launch_args,
    );
    let replicas = if alone {
        1
    } else {
        crate::modules::cool::Replicas::of(node.config.replicas, defaults.replicas).count()
    };
    if node.plugin_id == crate::modules::catch::CATCH {
        if node.config.replicas.is_some() {
            warnings.push(
                "config.replicas: an error catch runs on every instance running a replica of \
                 the scene: ignored"
                    .into(),
            );
        }
        return (problems, warnings);
    }
    if crate::modules::tunnel::is_tunnel(&node.plugin_id) {
        // One instance runs it at a time, under a lease of its own.
        if node.config.replicas.is_some() || node.config.delivery.is_some() {
            warnings.push(
                "config.replicas and config.delivery: a tunnel node runs on one instance at a \
                 time: ignored"
                    .into(),
            );
        }
        return (problems, warnings);
    }
    if node
        .config
        .partition
        .as_ref()
        .is_some_and(|p| p.run.is_some())
    {
        warnings.push(
            "config.partition.run: a cool scene's nodes run as their replicas: ignored".into(),
        );
    }
    let delivery = node.config.delivery.clone().unwrap_or_default();
    if node.node_type == "SOURCE" && node.config.delivery.is_some() {
        problems.push("config.delivery: a source has no input to share".into());
    }
    if alone && node.config.replicas.is_some_and(|r| r.most() > 1) {
        warnings.push(
            "config.replicas: a source that keeps its place on the server runs on one instance \
             at a time: ignored"
                .into(),
        );
    }
    if !alone
        && let Some(manifest) = &manifest
        && let Some(kind) = manifest
            .state
            .as_ref()
            .and_then(|s| s.kind_for(&node.config.launch_args))
        && kind != flwrs_plugin::package::StateKind::Shared
    {
        match &delivery {
            _ if node.node_type == "SOURCE" => problems.push(format!(
                "it keeps how far it has read ({}): in a cool scene that must be on the server, \
                 so that it goes on from there on another instance",
                kind.as_str()
            )),
            crate::modules::cool::Delivery::Keyed(_) => {
                if let Some(p) = spread_state_problem(manifest, &node.config.launch_args) {
                    problems.push(p);
                }
            }
            other => problems.push(format!(
                "it keeps state ({}): its replicas share its input ({}), so they must be \
                 stateless; a keyed node (config.delivery.type: keyed) keeps state per partition",
                kind.as_str(),
                other.name()
            )),
        }
    }
    let shares = manifest
        .as_ref()
        .is_some_and(|m| m.shares_input(&node.config.launch_args));
    if node.node_type == "SOURCE" && replicas > 1 && shares {
        warnings.extend(remote_share_warning(node));
    }
    if node.node_type == "SOURCE" && replicas > 1 && !shares {
        problems.push(format!(
            "config.replicas: {replicas}, but its plugin doesn't share its input between \
             instances (manifest `partitioning`, `shares_input`), so each replica would read the \
             same events"
        ));
    }
    if replicas > 1 {
        let (declared, _) = crate::modules::reservations::declared(
            &rules.spec,
            &node.config.launch_args,
            &crate::modules::reservations::Scope::Remote,
        );
        if declared.iter().any(|d| {
            d.resource.resource_type == crate::modules::reservations::ResourceType::Location
        }) {
            problems.push(format!(
                "config.replicas: {replicas}, but it reserves a location, which only one \
                 replica can hold"
            ));
        }
    }
    if node.node_type != "SOURCE" {
        let when_full = node.config.runtime.queue.as_ref().and_then(|q| q.when_full);
        if when_full == Some(crate::modules::node_config::WhenFull::DropOldest) {
            warnings.push(
                "config.runtime.queue.when_full: drop_oldest acts as drop_newest on a cool \
                 node's shared queue"
                    .into(),
            );
        }
    }
    (problems, warnings)
}

/// A remote source that several instances run: the server starts none of its
/// plugins, so it can't tell them to share their input.
fn remote_share_warning(node: &Node) -> Option<String> {
    (node.config.launch == crate::modules::node_config::LaunchMode::Remote).then(|| {
        "a remote source on several instances: set up its plugins so that each takes its own \
         share of the input (e.g. a shared subscription); the server can't do it for them"
            .to_string()
    })
}

pub(crate) fn spread_state_problem(
    manifest: &flwrs_plugin::package::Manifest,
    launch_args: &Value,
) -> Option<String> {
    use flwrs_plugin::package::StateKind;
    match manifest.state.as_ref()?.kind_for(launch_args)? {
        // Any number of instances may use it at once.
        StateKind::Shared => None,
        StateKind::Server if manifest.slots => None,
        StateKind::Server => Some(
            "it keeps state on the server, but its plugin doesn't split it by slots (manifest \
             `slots`), which a scene that several instances run at once needs"
                .into(),
        ),
        kind => Some(format!(
            "it keeps state ({}), which in a scene that several instances run at once must be \
             on the server (each instance has its slots' share)",
            kind.as_str()
        )),
    }
}

impl Service {
    pub(crate) fn new(
        db: &'static dyn MainStore,
        plugins: &'static PluginService,
        director: DirectorHandle,
        files: NodeFiles,
    ) -> Self {
        Self {
            db,
            plugins,
            director,
            files,
            lock: ChangeLock::new(),
            preflight_retry: Default::default(),
            submit_waits: Default::default(),
            needs_cache: Default::default(),
            label_names: Default::default(),
            running: Default::default(),
        }
    }

    /// With the server's `[director] preflight_retry`.
    pub(crate) fn with_preflight_retry(
        mut self,
        retry: crate::modules::node_config::PreflightRetryConfig,
    ) -> Self {
        if retry.resolve().is_ok() {
            self.preflight_retry = retry;
        }
        self
    }

    /// Bumped after every change to scenes, nodes, edges or uploads (for the
    /// live views).
    pub(crate) fn changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.lock.subscribe()
    }

    /// Another instance changed scenes (cluster mode's change feed).
    #[cfg_attr(
        not(feature = "cluster"),
        allow(dead_code, reason = "cluster mode's change feed")
    )]
    pub(crate) fn changed_elsewhere(&self) {
        self.lock.bump();
    }

    /// The director this service reports to.
    pub(crate) fn director(&self) -> &DirectorHandle {
        &self.director
    }

    /// The plugin registry's changes (scenes' checks depend on it).
    pub(crate) fn plugin_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.plugins.changes()
    }

    async fn conn(&self) -> Result<Conn, ServiceError> {
        Ok(self.db.conn_on(Topic::Scenes).await?)
    }

    // ----- scenes -----

    pub(crate) async fn get_scene(&self, id: &str) -> Result<Scene, ServiceError> {
        let mut conn = self.conn().await?;
        conn.get_scene(id).await.map_err(not_found("scene"))
    }

    pub(crate) async fn create_scene(&self, input: &SceneInput) -> Result<Scene, ServiceError> {
        let (name, max_hops) = check_scene(input)?;
        let mut conn = self.conn().await?;
        let id = Ulid::generate().to_string();
        let groups = input.groups.clone().unwrap_or_default();
        let mut tx = conn.begin().await?;
        let scene = tx
            .create_scene(&id, &name, max_hops, &input.defaults, &groups)
            .await?;
        tx.commit().await?;
        log::debug!("Scene service: created scene [{}]", scene.id);
        self.lock.bump();
        Ok(scene)
    }

    /// Replaces the scene's settings (name, hop limit, defaults, and its
    /// groups unless the input leaves them out).
    pub(crate) async fn update_scene(
        &self,
        id: &str,
        input: &SceneInput,
    ) -> Result<Scene, ServiceError> {
        let (name, max_hops) = check_scene(input)?;
        let _guard = self.lock.lock().await;
        let mut conn = self.conn().await?;
        let before = conn.get_scene(id).await.map_err(not_found("scene"))?;
        let groups = input.groups.as_ref().unwrap_or(&before.groups);
        if *groups != before.groups {
            let entries = group_entries(&mut *conn, Store::Live, id).await?;
            self.refuse_group_problems(before.enabled, groups, &entries)
                .await?;
        }
        let mut tx = conn.begin().await?;
        unchanged_since(&mut *tx, &before).await?;
        let scene = tx
            .update_scene(id, &name, max_hops, &input.defaults, groups)
            .await
            .map_err(not_found("scene"))?;
        tx.bump_revision(id).await?;
        tx.commit().await?;
        let scene = Scene {
            revision: scene.revision + 1,
            ..scene
        };
        // A rename doesn't change the workflow; a new hop limit, new defaults
        // or new groups (the threads they give) do.
        if scene.enabled
            && (scene.max_hops != before.max_hops
                || scene.defaults != before.defaults
                || scene.groups != before.groups)
        {
            self.director.request_reload(id);
        }
        Ok(scene)
    }

    pub(crate) async fn delete_scene(&self, id: &str) -> Result<(), ServiceError> {
        let _guard = self.lock.lock().await;
        let mut conn = self.conn().await?;
        let mut tx = conn.begin().await?;
        tx.get_scene(id).await.map_err(not_found("scene"))?;
        self.unindex_keys(&mut *tx, id).await?;
        tx.delete_scene(id).await?;
        tx.commit().await?;
        // Its nodes' uploads went with them (cascade); so do unused files.
        self.collect_garbage(&mut *conn).await?;
        // A reload of a scene that's gone stops it (if it runs) and removes
        // its node folders and spool files, enabled or not.
        self.director.request_reload(id);
        Ok(())
    }

    /// Returns a page of scenes plus whether there are more.
    pub(crate) async fn list_scenes(
        &self,
        filters: ListFilters,
    ) -> Result<(Vec<Scene>, u64), ServiceError> {
        let mut conn = self.conn().await?;
        let total = conn.count_scenes(&filters).await?;
        let scenes = conn.scene_page(&filters).await?;
        Ok((
            scenes.into_iter().map(|row| row.scene).collect(),
            u64::try_from(total).unwrap_or_default(),
        ))
    }

    /// Enables (runs) or disables (stops) a scene's workflow. Enabling checks
    /// that every node's plugin is installed.
    pub(crate) async fn set_enabled(&self, id: &str, enabled: bool) -> Result<Scene, ServiceError> {
        if enabled {
            // Before the lock: these are processes, and may take a while.
            self.preflight_before_enable(id).await?;
        }
        let _guard = self.lock.lock().await;
        let mut conn = self.conn().await?;
        let scene = conn.get_scene(id).await.map_err(not_found("scene"))?;
        if scene.enabled == enabled {
            return Ok(scene);
        }
        if enabled {
            let check = self
                .check_nodes(&mut *conn, id, &mut Enabled::default())
                .await?;
            if !check.problems.is_empty() {
                return Err(ServiceError::Conflict(
                    "scene can't be enabled".into(),
                    check.problems,
                ));
            }
        }
        let mut tx = conn.begin().await?;
        unchanged_since(&mut *tx, &scene).await?;
        let scene = tx.set_scene_enabled(id, enabled).await?;
        if !enabled {
            // A disabled scene takes its draft as it is: no check to wait for.
            tx.clear_submit(id).await?;
        }
        tx.commit().await?;
        if enabled {
            self.director.request_reload(id);
        } else {
            self.director.request_stop(id);
        }
        log::info!(
            "Scene service: scene [{id}] {}",
            if enabled { "enabled" } else { "disabled" }
        );
        Ok(scene)
    }

    /// The scenes named, by id (the ones there are): their names, and what
    /// their stored checks say a move would lose.
    #[cfg_attr(
        not(feature = "cluster"),
        allow(dead_code, reason = "the cluster page's placements")
    )]
    pub(crate) async fn scene_names(
        &self,
        ids: &[String],
    ) -> Result<HashMap<String, SceneLabel>, ServiceError> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut conn = self.conn().await?;
        Ok(conn
            .scene_names(ids)
            .await?
            .into_iter()
            .map(|row| {
                let label = SceneLabel {
                    name: row.name,
                    // One a newer build wrote that doesn't read: left out.
                    mobility: row.mobility.and_then(|m| serde_json::from_str(&m).ok()),
                    mode: SceneDefaults::parse(&row.defaults)
                        .ok()
                        .and_then(|d| d.mode)
                        .unwrap_or_default(),
                };
                (row.id, label)
            })
            .collect())
    }

    /// One page of the live list (`filters`: offset, limit, search), each
    /// scene with its graph's size and its stored check, and how many scenes
    /// match the search in all. Nothing is checked here (`checks.rs` keeps
    /// the stored checks up to date).
    pub(crate) async fn overview_page(
        &self,
        filters: &ListFilters,
    ) -> Result<(Vec<SceneRow>, u64), ServiceError> {
        let mut conn = self.conn().await?;
        let total = conn.count_scenes(filters).await?;
        let rows = conn
            .scene_page(filters)
            .await?
            .into_iter()
            .map(|row| SceneRow {
                scene: row.scene,
                nodes: usize::try_from(row.nodes).unwrap_or_default(),
                edges: usize::try_from(row.edges).unwrap_or_default(),
                check: row.check,
            })
            .collect();
        Ok((rows, u64::try_from(total).unwrap_or_default()))
    }

    /// Whether the scene can run on this server, and why not. Enabling is
    /// refused while there are problems. A scene created here normally has
    /// none; an imported one (or one whose plugin was removed or replaced)
    /// may.
    pub(crate) async fn check(&self, id: &str) -> Result<SceneCheck, ServiceError> {
        let mut conn = self.conn().await?;
        conn.get_scene(id).await.map_err(not_found("scene"))?;
        self.check_nodes(&mut *conn, id, &mut Enabled::default())
            .await
    }

    /// Why a local node of `plugin` couldn't run where scenes run, for a
    /// package with targets: on a single server, this machine; in a
    /// cluster, when no live instance meets a target, or the assigner (which
    /// runs every scene for now) doesn't. Packages without targets were
    /// checked against `platforms` when they were installed.
    fn runnable_problem(&self, plugin: &crate::modules::plugin::service::Plugin) -> Option<String> {
        let manifest = plugin.parsed_manifest()?;
        if manifest.targets.is_none() || manifest.is_remote_only() {
            return None;
        }
        runnable_problem(
            &manifest,
            &self.plugins.host_capabilities(),
            crate::modules::cluster::placement(),
        )
    }

    /// Where a scene's local nodes listen: (label, setting, address), from
    /// their plugins' `x-flwrs-listen` settings (or those settings' defaults).
    async fn listeners(
        &self,
        conn: &mut (impl Ops + ?Sized),
        store: Store,
        scene_id: &str,
    ) -> Result<Vec<(String, String, String)>, ServiceError> {
        let mut out = vec![];
        for row in conn.list_nodes(store, scene_id).await? {
            let node = Node::try_from(row)?;
            if node.config.launch != crate::modules::node_config::LaunchMode::Local {
                continue;
            }
            let Ok(plugin) = self.plugins.get(&node.plugin_id).await else {
                continue;
            };
            let Ok(rules) = NodeRules::of(&plugin) else {
                continue;
            };
            let label = match &node.name {
                Some(name) => format!("node {} ({name})", node.id),
                None => format!("node {}", node.id),
            };
            for (field, address) in rules.spec.listen_addresses(&node.config.launch_args) {
                out.push((label.clone(), field, address));
            }
        }
        Ok(out)
    }

    async fn check_nodes(
        &self,
        conn: &mut (impl Ops + ?Sized),
        scene_id: &str,
        others: &mut Enabled,
    ) -> Result<SceneCheck, ServiceError> {
        let scene = conn.get_scene(scene_id).await.map_err(not_found("scene"))?;
        self.check_store(
            conn,
            Store::Live,
            scene_id,
            &scene.defaults,
            &scene.groups,
            others,
        )
        .await
    }

    /// What a scene's nodes declare they hold (`x-flwrs-resource`,
    /// `x-flwrs-device`), resolved as the director will: (label, node id,
    /// declared), plus the problems resolving them (a malformed path or URL).
    async fn declared_resources(
        &self,
        conn: &mut (impl Ops + ?Sized),
        store: Store,
        scene_id: &str,
    ) -> Result<(Vec<(String, String, Declared)>, Vec<String>), ServiceError> {
        let mut out = vec![];
        let mut problems = vec![];
        for row in conn.list_nodes(store, scene_id).await? {
            let node = Node::try_from(row)?;
            let scope = match node.config.launch {
                crate::modules::node_config::LaunchMode::Local => Scope::Local {
                    node_dir: crate::modules::supervisor::workdir::node_dir(
                        &self.files.nodes_dir,
                        scene_id,
                        &node.id,
                    ),
                },
                crate::modules::node_config::LaunchMode::Remote => Scope::Remote,
            };
            let Ok(plugin) = self.plugins.get(&node.plugin_id).await else {
                continue;
            };
            let Ok(rules) = NodeRules::of(&plugin) else {
                continue;
            };
            let label = match &node.name {
                Some(name) => format!("node {} ({name})", node.id),
                None => format!("node {}", node.id),
            };
            let (declared, errors) =
                reservations::declared(&rules.spec, &node.config.launch_args, &scope);
            problems.extend(errors.into_iter().map(|e| format!("{label}: {e}")));
            out.extend(
                declared
                    .into_iter()
                    .map(|d| (label.clone(), node.id.clone(), d)),
            );
        }
        Ok((out, problems))
    }

    /// The registry entries of the plugins named (those that exist).
    async fn plugins_named<'a>(
        &self,
        ids: impl Iterator<Item = &'a str>,
    ) -> Result<HashMap<String, Plugin>, ServiceError> {
        let mut plugins = HashMap::new();
        for id in ids {
            if plugins.contains_key(id) {
                continue;
            }
            match self.plugins.get(id).await {
                Ok(plugin) => {
                    plugins.insert(id.to_string(), plugin);
                }
                Err(PluginError::NotFound) => {}
                Err(e) => return Err(ServiceError::Unknown(e.to_string())),
            }
        }
        Ok(plugins)
    }

    /// Refuses what a live save mustn't leave behind: groups or memberships
    /// that are wrong, and on an enabled scene budgets that don't add up
    /// (its next load would fail). `entries`: (node id, config, plugin id).
    pub(super) async fn refuse_group_problems(
        &self,
        enabled: bool,
        groups: &[Group],
        entries: &[(String, NodeConfig, String)],
    ) -> Result<(), ServiceError> {
        if groups.is_empty() && entries.iter().all(|(_, c, _)| c.groups.is_empty()) {
            return Ok(());
        }
        let plugins = self
            .plugins_named(entries.iter().map(|(_, _, p)| p.as_str()))
            .await?;
        let members: Vec<Member> = entries
            .iter()
            .map(|(id, config, plugin)| Member::from_config(id, config, plugins.get(plugin)))
            .collect();
        let split = Split::of(groups, &members);
        let errors = if enabled {
            split.problems()
        } else {
            split.structure
        };
        if errors.is_empty() {
            Ok(())
        } else {
            Err(ServiceError::Invalid(errors))
        }
    }

    /// What the scene's groups come to (problems, warnings, each node's
    /// effective threads) and the devices its nodes claim, with any clash.
    async fn check_groups_and_devices(
        &self,
        conn: &mut (impl Ops + ?Sized),
        store: Store,
        scene_id: &str,
        groups: &[Group],
        check: &mut SceneCheck,
        others: &mut Enabled,
    ) -> Result<(), ServiceError> {
        let nodes: Vec<Node> = conn
            .list_nodes(store, scene_id)
            .await?
            .into_iter()
            .map(Node::try_from)
            .collect::<Result<_, _>>()?;
        let plugins = self
            .plugins_named(nodes.iter().map(|n| n.plugin_id.as_str()))
            .await?;
        let members: Vec<Member> = nodes
            .iter()
            .map(|n| Member::of(n, plugins.get(&n.plugin_id)))
            .collect();
        let split = Split::of(groups, &members);
        check.problems.extend(split.problems());
        check.warnings.extend(split.warnings.iter().cloned());
        let server = self.plugins.server_plugin_threads();
        for (node, member) in nodes.iter().zip(&members) {
            if !member.takes_threads {
                continue;
            }
            let manifest = plugins
                .get(&node.plugin_id)
                .and_then(Plugin::parsed_manifest)
                .and_then(|m| crate::modules::supervisor::runtime_defaults(&m).ok())
                .unwrap_or_default();
            check.threads.insert(
                node.id.clone(),
                scene_groups::effective_threads(
                    &node.config.runtime,
                    split.shares.get(&node.id),
                    &manifest,
                    server,
                ),
            );
        }

        // Two nodes holding overlapping resources (the same device, a folder
        // and a file in it): only one of them may run with it.
        let (mine, problems) = self.declared_resources(conn, store, scene_id).await?;
        check.problems.extend(problems);
        let clash = |a: &Declared, b: &Declared| {
            if a.resource == b.resource {
                a.resource.describe()
            } else {
                format!("{} and {}", a.resource.describe(), b.resource.describe())
            }
        };
        for (i, (a_label, a_id, a)) in mine.iter().enumerate() {
            for (b_label, b_id, b) in &mine[i + 1..] {
                if a_id != b_id && a.resource.overlaps(&b.resource) {
                    check.problems.push(format!(
                        "{a_label} and {b_label} both reserve {}: only one node may hold it",
                        clash(a, b)
                    ));
                }
            }
        }
        // In a cluster, devices and local paths are each instance's: the
        // assigner keeps scenes sharing one apart (tunnel partners too:
        // tunnels cross instances).
        let cluster = crate::modules::cluster::enabled();
        // Only the scenes holding something that may overlap (the index).
        let keys: Vec<String> = mine
            .iter()
            .map(|(_, _, d)| d.resource.check_key())
            .collect();
        let (exact, prefixes) = checks::key_matches(&keys);
        for other in conn
            .scenes_with_keys(scene_id, &exact, &prefixes, true)
            .await?
        {
            let theirs = self.enabled_declared(conn, others, &other).await?.to_vec();
            for (a_label, _, a) in &mine {
                for (b_label, _, b) in theirs
                    .iter()
                    .filter(|(_, _, b)| a.resource.overlaps(&b.resource))
                {
                    let what = clash(a, b);
                    if !cluster || a.resource.resource_type == ResourceType::Location {
                        check.problems.push(format!(
                            "{a_label} reserves {what}, as does {b_label} of enabled scene {other}: only one node may hold it"
                        ));
                        continue;
                    }
                    check.warnings.push(format!(
                        "{a_label} reserves {what}, as does {b_label} of enabled scene {other}: they run on different instances"
                    ));
                }
            }
        }
        for (_, node_id, declared) in mine {
            if declared.resource.resource_type == ResourceType::Device {
                check
                    .devices
                    .entry(node_id.clone())
                    .or_default()
                    .push(NodeDevice {
                        kind: declared.resource.class.clone().unwrap_or_default(),
                        device: declared.resource.key.clone(),
                        field: declared.field.clone(),
                    });
            }
            check
                .reservations
                .entry(node_id)
                .or_default()
                .push(declared);
        }
        let placement = crate::modules::cluster::placement().filter(|p| !p.members.is_empty());
        let scene = conn.get_scene(scene_id).await?;
        if scene.defaults.is_cool() && placement.is_some() {
            // Each node on its own.
            for n in self
                .cool_needs_in(conn, store, scene_id, groups, &scene.defaults)
                .await?
            {
                check.problems.extend(
                    placement_problem(
                        &n.needs,
                        &self.plugins.host_capabilities(),
                        placement.as_ref(),
                    )
                    .into_iter()
                    .map(|p| format!("node {}: {p}", n.node_id)),
                );
            }
        } else {
            let needs = self.needs_in(conn, store, scene_id, groups, None).await?;
            check.problems.extend(placement_problem(
                &needs,
                &self.plugins.host_capabilities(),
                placement.as_ref(),
            ));
        }
        Ok(())
    }

    /// What the scene (live, or its draft) needs of the machine that runs
    /// it (`placement.rs`).
    pub(crate) async fn needs_in(
        &self,
        conn: &mut (impl Ops + ?Sized),
        store: Store,
        scene_id: &str,
        groups: &[Group],
        only: Option<&str>,
    ) -> Result<Needs, ServiceError> {
        let mut needs = Needs {
            scene_id: scene_id.to_string(),
            selectors: placement::selectors(groups),
            ..Needs::default()
        };
        for g in groups {
            let groups::Policy::Placement(p) = &g.policy else {
                continue;
            };
            let weight = p.weight.unwrap_or(1);
            needs.tolerations.extend(p.tolerations.iter().cloned());
            if !p.apart_from.is_empty() {
                needs.apart.push(placement::Apart {
                    group: g.id.clone(),
                    tags: p.apart_from.iter().cloned().collect(),
                    required: p.required,
                    weight,
                });
            }
            if !p.with.is_empty() {
                needs.with.push(placement::With {
                    group: g.id.clone(),
                    tags: p.with.iter().cloned().collect(),
                    weight,
                });
            }
            if let Some(spread) = &p.spread {
                needs.spread.push(placement::SpreadRule {
                    group: g.id.clone(),
                    label: spread.label.clone(),
                    among: spread.among.clone(),
                    max_skew: spread.max_skew.unwrap_or(1),
                    required: p.required,
                    weight,
                });
            }
        }
        let (declared, _) = self.declared_resources(conn, store, scene_id).await?;
        for (_, node_id, d) in declared {
            if only.is_some_and(|o| o != node_id) {
                continue;
            }
            if d.resource.resource_type == ResourceType::Device {
                needs.devices.insert((
                    d.resource.class.clone().unwrap_or_default(),
                    d.resource.key.clone(),
                ));
            }
            if d.resource.resource_type != ResourceType::Location {
                needs.exclusive.push((scene_id.to_string(), d.resource));
            }
        }
        for edge in conn.list_edges(store, scene_id).await? {
            // A mapping runs on its producer's side.
            if only.is_some_and(|o| o != edge.source_node_id) {
                continue;
            }
            let spec = edge
                .mapping
                .as_deref()
                .and_then(|m| serde_json::from_str::<Value>(m).ok())
                .and_then(|v| MappingSpec::parse(&v).ok().flatten());
            if let Some(spec) = spec {
                needs
                    .features
                    .extend(spec.features().into_iter().map(String::from));
            }
        }
        for row in conn.list_nodes(store, scene_id).await? {
            let node = Node::try_from(row)?;
            if only.is_some_and(|o| o != node.id) {
                continue;
            }
            needs.nodes += 1;
            if node.config.inject.iter().any(|p| p.lua.is_some()) {
                needs.features.insert("mapping-lua".into());
            }
            if let Some(p) = &node.config.partition {
                needs
                    .features
                    .extend(p.features().into_iter().map(String::from));
            }
            if let Some(d) = &node.config.runtime.dedup {
                needs
                    .features
                    .extend(d.as_partition().features().into_iter().map(String::from));
            }
            if let Some(d) = &node.config.delivery {
                needs
                    .features
                    .extend(d.features().into_iter().map(String::from));
            }
            if node.config.launch == crate::modules::node_config::LaunchMode::Remote {
                needs.features.insert("remote".into());
            }
            if crate::modules::tunnel::is_tunnel(&node.plugin_id) {
                if let Some(id) = crate::modules::tunnel::broadcast_id(&node.config.launch_args) {
                    needs.tunnels.insert(id.to_string());
                }
                continue;
            }
            if node.config.launch != crate::modules::node_config::LaunchMode::Local {
                continue;
            }
            let Ok(plugin) = self.plugins.get(&node.plugin_id).await else {
                continue;
            };
            let requests = node.config.runtime.requests.or_else(|| {
                plugin
                    .parsed_manifest()
                    .and_then(|m| crate::modules::supervisor::runtime_defaults(&m).ok())
                    .and_then(|d| d.requests)
            });
            if let Some(r) = requests {
                needs.requests.add(&placement::Requested {
                    cpu: r.cpu.unwrap_or(0.0),
                    memory_bytes: r.memory_bytes.unwrap_or(0),
                });
            }
            if let Ok(rules) = NodeRules::of(&plugin) {
                for need in rules.needed(&node.config.launch_args) {
                    needs.settings.push((format!("node {}", node.id), need));
                }
            }
            if !needs.plugins.contains_key(&node.plugin_id)
                && let Some(manifest) = plugin.parsed_manifest()
            {
                needs
                    .plugins
                    .insert(node.plugin_id.clone(), std::sync::Arc::new(manifest));
            }
        }
        self.label_names.lock().extend(needs.label_names());
        Ok(needs)
    }

    /// A cool scene's nodes' needs, each on its own, with their replica
    /// counts. Error catches aren't placed: they run wherever any replica
    /// of the scene does.
    pub(crate) async fn cool_needs_in(
        &self,
        conn: &mut (impl Ops + ?Sized),
        store: Store,
        scene_id: &str,
        groups: &[Group],
        defaults: &SceneDefaults,
    ) -> Result<Vec<placement::NodeNeeds>, ServiceError> {
        let mut out = vec![];
        for row in conn.list_nodes(store, scene_id).await? {
            let node = Node::try_from(row)?;
            if node.plugin_id == crate::modules::catch::CATCH {
                continue;
            }
            let needs = self
                .needs_in(conn, store, scene_id, groups, Some(&node.id))
                .await?;
            // A node that runs alone has one owner: one replica, whose
            // lease is its one partition's.
            let manifest = match self.plugins.get(&node.plugin_id).await {
                Ok(plugin) => plugin.parsed_manifest(),
                Err(_) => None, // the check lists it
            };
            let single = crate::modules::cool::runs_alone(
                &node.node_type,
                &node.plugin_id,
                manifest.as_ref(),
                &node.config.launch_args,
            );
            let replicas = if single {
                Default::default()
            } else {
                crate::modules::cool::Replicas::of(node.config.replicas, defaults.replicas)
            };
            out.push(placement::NodeNeeds {
                node_id: node.id.clone(),
                replicas: replicas.count(),
                max_replicas: replicas.most(),
                target_backlog: replicas.target_backlog,
                single,
                partitions: if single {
                    Some(1)
                } else if node.node_type == "SOURCE" {
                    None
                } else {
                    node.config.delivery.as_ref().and_then(|d| d.partitions())
                },
                needs,
            });
        }
        Ok(out)
    }

    /// What moving a scene to another instance would lose
    /// ([`super::mobility`]): each node's queue kind and where it keeps its
    /// state, with `allow_lossy_moves` resolved (node → scene → off).
    pub(crate) async fn mobility_in(
        &self,
        conn: &mut (impl Ops + ?Sized),
        store: Store,
        scene_id: &str,
        defaults: &SceneDefaults,
    ) -> Result<super::mobility::SceneMobility, ServiceError> {
        use super::mobility::{self, NodeParts, Queue, State};
        use crate::modules::director::queue::QueueKind;
        let spill_default = self.plugins.server_spill_default();
        let mut nodes = vec![];
        for row in conn.list_nodes(store, scene_id).await? {
            let node = Node::try_from(row)?;
            let Ok(plugin) = self.plugins.get(&node.plugin_id).await else {
                continue; // the check lists it
            };
            let manifest = plugin.parsed_manifest();
            // Sources have no queue, but for the built-in ones (tunnel
            // sources and error catches: their subscription queues; a
            // tunnel source reading a log has none: its place is kept in
            // the log).
            let queue = (node.node_type != "SOURCE"
                || (crate::modules::builtin::is_builtin(&node.plugin_id)
                    && !crate::modules::tunnel::reads_log(
                        &node.plugin_id,
                        &node.config.launch_args,
                    )))
            .then(|| {
                let runtime_defaults = manifest
                    .as_ref()
                    .and_then(|m| crate::modules::supervisor::runtime_defaults(m).ok())
                    .unwrap_or_default();
                let spec = crate::modules::supervisor::QueueSpec::resolve(
                    &node.config.runtime,
                    &runtime_defaults,
                );
                match crate::modules::director::running::effective_queue(
                    &spec,
                    defaults.durable,
                    spill_default,
                    false,
                )
                .0
                {
                    QueueKind::Memory => Queue::Memory,
                    QueueKind::Spill => Queue::Spill,
                    QueueKind::Durable | QueueKind::Shared => Queue::Durable,
                }
            });
            // A remote plugin keeps its state wherever it runs.
            let state = match manifest.and_then(|m| m.state) {
                Some(decl)
                    if node.config.launch == crate::modules::node_config::LaunchMode::Local
                        && decl.kind_for(&node.config.launch_args)
                            == Some(flwrs_plugin::package::StateKind::Local) =>
                {
                    State::Local {
                        lossless_drain: decl.lossless_drain,
                    }
                }
                _ => State::Moves,
            };
            nodes.extend(mobility::node(&NodeParts {
                node_id: &node.id,
                name: node.name.as_deref(),
                queue,
                state,
                allowed: node
                    .config
                    .runtime
                    .allow_lossy_moves
                    .or(defaults.allow_lossy_moves)
                    .unwrap_or(false),
            }));
        }
        Ok(mobility::scene(nodes))
    }

    /// Every enabled scene's needs (the assigner's input).
    #[cfg_attr(
        not(feature = "cluster"),
        allow(dead_code, reason = "cluster mode's assigner")
    )]
    pub(crate) async fn placement_needs(&self) -> Result<Vec<Needs>, ServiceError> {
        let mut conn = self.conn().await?;
        self.placement_needs_in(&mut *conn).await
    }

    /// [`Self::placement_needs`] on `conn`.
    async fn placement_needs_in(
        &self,
        conn: &mut (impl Ops + ?Sized),
    ) -> Result<Vec<Needs>, ServiceError> {
        // Read before the scenes: a registry change meanwhile leaves the
        // needs under the older counter, so they're worked out again.
        let plugins = *self.plugins.changes().borrow();
        let scenes: Vec<Scene> = conn
            .all_scenes()
            .await?
            .into_iter()
            .filter(|s| s.enabled)
            .collect();
        let mut out = vec![];
        for scene in &scenes {
            let id = &scene.id;
            if let Some(cached) = self.needs_cache.lock().get(id)
                && cached.revision == scene.revision
                && cached.plugins == plugins
            {
                out.push(cached.needs.clone());
                continue;
            }
            let mut needs = self
                .needs_in(conn, Store::Live, id, &scene.groups, None)
                .await?;
            if scene.defaults.is_cool() {
                let nodes = self
                    .cool_needs_in(conn, Store::Live, id, &scene.groups, &scene.defaults)
                    .await?;
                // Nothing to replicate (no nodes, or error catches only):
                // placed as a hot scene, on one instance, where its catches
                // run (the director keeps them in a cool scene's plan).
                if !nodes.is_empty() {
                    needs.cool = Some(nodes);
                }
            }
            needs.tags = scene.defaults.tags.iter().cloned().collect();
            needs.layout = crate::modules::slots::Layout::of(scene.defaults.partitioning.as_ref());
            needs.mobility = self
                .mobility_in(conn, Store::Live, id, &scene.defaults)
                .await?;
            // The graph read is at least as new as `revision` (read first):
            // a change meanwhile has a later revision and is read again.
            self.needs_cache.lock().insert(
                id.clone(),
                CachedNeeds {
                    revision: scene.revision,
                    plugins,
                    needs: needs.clone(),
                },
            );
            out.push(needs);
        }
        let enabled: HashSet<&str> = scenes.iter().map(|s| s.id.as_str()).collect();
        self.needs_cache
            .lock()
            .retain(|id, _| enabled.contains(id.as_str()));
        Ok(out)
    }

    /// An enabled scene's listen addresses (live), read once per [`Enabled`].
    async fn enabled_listeners<'a>(
        &self,
        conn: &mut (impl Ops + ?Sized),
        others: &'a mut Enabled,
        scene_id: &str,
    ) -> Result<&'a [(String, String, String)], ServiceError> {
        if !others.listeners.contains_key(scene_id) {
            let found = self.listeners(conn, Store::Live, scene_id).await?;
            others.listeners.insert(scene_id.to_string(), found);
        }
        Ok(&others.listeners[scene_id])
    }

    /// What an enabled scene's nodes reserve (live), read once per [`Enabled`].
    async fn enabled_declared<'a>(
        &self,
        conn: &mut (impl Ops + ?Sized),
        others: &'a mut Enabled,
        scene_id: &str,
    ) -> Result<&'a [(String, String, Declared)], ServiceError> {
        if !others.declared.contains_key(scene_id) {
            let (found, _) = self.declared_resources(conn, Store::Live, scene_id).await?;
            others.declared.insert(scene_id.to_string(), found);
        }
        Ok(&others.declared[scene_id])
    }

    /// The scene's check, on its live graph or its draft (with the draft's
    /// scene defaults).
    async fn check_store(
        &self,
        conn: &mut (impl Ops + ?Sized),
        store: Store,
        scene_id: &str,
        defaults: &SceneDefaults,
        groups: &[Group],
        others: &mut Enabled,
    ) -> Result<SceneCheck, ServiceError> {
        let mut check = SceneCheck::default();
        let layout = crate::modules::slots::Layout::of(defaults.partitioning.as_ref());
        // Several hosts run it at once (cluster mode).
        let spread = crate::modules::cluster::enabled() && layout.max_hosts > 1;
        if spread {
            check.warnings.push(format!(
                "defaults.partitioning: up to {} instances run the scene at once, each its \
                 share of its {} slots; when a slot moves to another instance, the events \
                 queued for it in memory are lost",
                layout.max_hosts, layout.slots
            ));
        }
        if defaults.is_cool() && !crate::modules::cluster::enabled() {
            check.warnings.push(
                "defaults.mode: cool takes effect in a cluster; this server runs the scene whole, \
                 as a hot scene (one of each node)"
                    .into(),
            );
        }
        let mut tunnel_world = None;
        let rows = conn.list_nodes(store, scene_id).await?;
        let node_ids: BTreeSet<String> = rows.iter().map(|r| r.id.clone()).collect();
        for row in rows {
            let node = Node::try_from(row)?;
            let label = match &node.name {
                Some(name) => format!("node {} ({name})", node.id),
                None => format!("node {}", node.id),
            };
            let plugin = match self.plugins.get(&node.plugin_id).await {
                Ok(plugin) => plugin,
                Err(PluginError::NotFound) => {
                    check.problems.push(format!(
                        "{label}: plugin {} isn't installed on this server",
                        node.plugin_id
                    ));
                    // What doesn't depend on the plugin can still be listed.
                    check.problems.extend(
                        [
                            node.config.missing_token(defaults),
                            node.config.unsupported(),
                        ]
                        .into_iter()
                        .flatten()
                        .map(|p| format!("{label}: {p}")),
                    );
                    continue;
                }
                Err(e) => return Err(ServiceError::Unknown(e.to_string())),
            };
            if !self.plugins.is_installed(&plugin) {
                check.problems.push(format!(
                    "{label}: plugin {} is registered but its files are missing",
                    plugin.id
                ));
            }
            if plugin.plugin_type != node.node_type {
                check.problems.push(format!(
                    "{label}: it's a {}, but plugin {} on this server is a {}",
                    node.node_type, plugin.id, plugin.plugin_type
                ));
                continue;
            }
            if let Some(version) = &node.plugin_version
                && *version != plugin.version
            {
                check.warnings.push(format!(
                    "{label}: configured with plugin {} {version}; this server has {}",
                    plugin.id, plugin.version
                ));
            }
            if node.config.launch == crate::modules::node_config::LaunchMode::Local
                && let Some(problem) = self.runnable_problem(&plugin)
            {
                check.problems.push(format!("{label}: {problem}"));
            }
            check.problems.extend(
                validate_against_plugin(&node.config, &plugin, defaults)?
                    .into_iter()
                    .map(|p| format!("{label}: {p}")),
            );
            if plugin.id == crate::modules::catch::CATCH {
                let settings = crate::modules::catch::Settings::of(&node.config.launch_args);
                for id in settings.nodes.iter().filter(|id| !node_ids.contains(*id)) {
                    check.warnings.push(format!(
                        "{label}: config.launch_args.nodes: no node {id} in this scene"
                    ));
                }
                for id in settings
                    .groups
                    .iter()
                    .filter(|id| !groups.iter().any(|g| g.id == **id))
                {
                    check.warnings.push(format!(
                        "{label}: config.launch_args.groups: no group {id} in this scene"
                    ));
                }
            }
            if crate::modules::tunnel::is_tunnel(&plugin.id) {
                if tunnel_world.is_none() {
                    let name = conn.get_scene(scene_id).await?.name;
                    tunnel_world =
                        Some(tunnels::world(&mut *conn, store, scene_id, &name, None).await?);
                }
                let (problems, warnings) =
                    tunnels::check(tunnel_world.as_deref().unwrap_or_default(), &node);
                check
                    .problems
                    .extend(problems.into_iter().map(|p| format!("{label}: {p}")));
                check
                    .warnings
                    .extend(warnings.into_iter().map(|w| format!("{label}: {w}")));
            }
            if let Some(problem) = self.queue_store_problem(&node, &plugin, defaults) {
                check.problems.push(format!("{label}: {problem}"));
            }
            if let Some(problem) = self.tunnel_log_problem(&node) {
                check.problems.push(format!("{label}: {problem}"));
            }
            let rules = NodeRules::of(&plugin).map_err(ServiceError::Unknown)?;
            let (problems, warnings) =
                self.partition_notes(&node, &plugin, &rules, defaults, spread);
            check
                .problems
                .extend(problems.into_iter().map(|p| format!("{label}: {p}")));
            check
                .warnings
                .extend(warnings.into_iter().map(|w| format!("{label}: {w}")));
            let (problems, warnings) = cool_notes(&node, &plugin, &rules, defaults);
            check
                .problems
                .extend(problems.into_iter().map(|p| format!("{label}: {p}")));
            check
                .warnings
                .extend(warnings.into_iter().map(|w| format!("{label}: {w}")));
            let (problems, warnings) = inject_notes(&node.node_type, &node.config, &rules);
            check
                .problems
                .extend(problems.into_iter().map(|p| format!("{label}: {p}")));
            check
                .warnings
                .extend(warnings.into_iter().map(|w| format!("{label}: {w}")));
            // A local node's configured fields come from its plugin's configurator.
            if let Some(c) = &node.config.configurator {
                if !configurator::url_allowed(
                    &self.plugins.config().remote_configurator_urls,
                    &c.url,
                ) {
                    check.problems.push(format!(
                        "{label}: config.configurator.url {} isn't within [plugins] remote_configurator_urls",
                        c.url
                    ));
                }
                if c.url.to_ascii_lowercase().starts_with("http://") {
                    check.warnings.push(format!(
                        "{label}: config.configurator.url is plain http: the node's settings (and credentials) cross the network unencrypted; use it on a trusted network only"
                    ));
                }
            }
            let configured_here = node.config.launch
                == crate::modules::node_config::LaunchMode::Local
                || node.config.configurator.is_some();
            // What the configurator run behind these settings said.
            let notes = if configured_here {
                configurator::warnings(conn, &node.id, &node.config.launch_args).await?
            } else {
                None
            };
            let refused = notes.as_ref().is_some_and(|n| !n.errors.is_empty());
            if configured_here && !rules.spec.configured_fields().is_empty() {
                // A configurator may leave some of its fields unset; none set
                // means it hasn't run (e.g. waiting for an upload, or imported)
                // or refused these settings (said below).
                let never_ran = !rules
                    .spec
                    .configured_fields()
                    .iter()
                    .any(|f| node.config.launch_args.get(f.as_str()).is_some());
                let stale = node.plugin_version.as_deref() != Some(plugin.version.as_str());
                if (never_ran && !refused) || stale {
                    let why = if never_ran {
                        "its plugin's configurator hasn't set its configured settings yet"
                            .to_string()
                    } else {
                        format!(
                            "its configured settings come from another version of plugin {} than {}",
                            plugin.id, plugin.version
                        )
                    };
                    check.problems.push(format!(
                        "{label}: {why}; run its configurator: POST …/nodes/by-id/{}/configure (or save the node)",
                        node.id
                    ));
                }
            }
            if let Some(notes) = notes {
                let time = notes.time.format("%Y-%m-%d %H:%M:%S");
                check.problems.extend(notes.errors.into_iter().map(|e| {
                    format!("{label}: its configured settings aren't set (run {time}): {e}")
                }));
                check.warnings.extend(
                    notes
                        .warnings
                        .into_iter()
                        .map(|w| format!("{label}: configurator (run {time}): {w}")),
                );
            }
            // A core count the plugin wouldn't get.
            if node.config.runtime.threads.is_some_and(|n| n > 0) {
                if node.config.launch != crate::modules::node_config::LaunchMode::Local {
                    check.warnings.push(format!(
                        "{label}: config.runtime.threads only applies to local nodes (a remote plugin is started by whoever runs it)"
                    ));
                } else if plugin
                    .parsed_manifest()
                    .is_some_and(|m| m.threads.is_none())
                {
                    check.warnings.push(format!(
                        "{label}: config.runtime.threads is ignored: plugin {} doesn't say how it takes a core count (manifest threads)",
                        plugin.id
                    ));
                }
            }
            // State a move to another instance would lose.
            if crate::modules::cluster::enabled()
                && node.config.launch == crate::modules::node_config::LaunchMode::Local
                && let Some(state) = plugin.parsed_manifest().and_then(|m| m.state.clone())
                && state.kind_for(&node.config.launch_args)
                    == Some(flwrs_plugin::package::StateKind::Local)
            {
                let choice = match &state.setting {
                    Some(setting) => format!(
                        "; to keep it, set {setting} to keep it on the server or in a database"
                    ),
                    None => String::new(),
                };
                check.warnings.push(format!(
                    "{label}: keeps its state in its node folder: it starts over when the scene moves to another instance{}{choice}",
                    if state.lossless_drain {
                        " (unless the node was drained first)"
                    } else {
                        ""
                    }
                ));
            }
            if !rules.spec.code_fields().is_empty()
                && rules.code_problems(&node.config.launch_args).is_none()
            {
                check.warnings.push(format!(
                    "{label}: its code isn't checked here (this server is built without Lua); the plugin reports errors when it runs it"
                ));
            }
            // Uploaded files its launch args name (a local node gets them).
            if node.config.launch == crate::modules::node_config::LaunchMode::Local {
                for warning in rules.off_platform(&node.config.launch_args) {
                    check.warnings.push(format!("{label}: {warning}"));
                }
                // What its settings need of the machine: on a single server
                // this one; in a cluster, any live instance (one that must
                // hold is the placement check's, below).
                let members = crate::modules::cluster::placement()
                    .map(|p| p.members)
                    .filter(|m| !m.is_empty());
                for need in rules.needed(&node.config.launch_args) {
                    let what = need.describe();
                    match &members {
                        None => {
                            let Some(why) = need.unmet(&self.plugins.host_capabilities()) else {
                                continue;
                            };
                            if need.falls_back {
                                check.warnings.push(format!(
                                    "{label}: launch_args {what} needs {why}, which this server lacks: the plugin runs without it"
                                ));
                            } else {
                                check.problems.push(format!(
                                    "{label}: launch_args {what} needs {why}, which this server lacks"
                                ));
                            }
                        }
                        Some(members) if need.falls_back => {
                            if let Some(why) = need.unmet(&members[0].1)
                                && members.iter().all(|(_, caps)| need.unmet(caps).is_some())
                            {
                                check.warnings.push(format!(
                                    "{label}: launch_args {what} needs {why}, which no live instance of the cluster has: the plugin runs without it"
                                ));
                            }
                        }
                        Some(_) => {}
                    }
                }
                let uploads = conn.list_uploads(store, &node.id).await?;
                for (field, name, _) in rules.uploads_referenced(&node.config.launch_args) {
                    if !uploads.iter().any(|u| u.name == name) {
                        check.problems.push(format!(
                            "{label}: launch_args/{field} names the uploaded file {name:?}, which the node doesn't have (upload it to …/nodes/by-id/{}/uploads/{name})",
                            node.id
                        ));
                    }
                }
            }
        }
        // Two local nodes listening on the same address: only one can bind it.
        let mine = self.listeners(conn, store, scene_id).await?;
        for (i, (a_label, a_field, a)) in mine.iter().enumerate() {
            for (b_label, b_field, b) in &mine[i + 1..] {
                if listen_clash(a, b) {
                    check.warnings.push(format!(
                        "{a_label} ({a_field} {a}) and {b_label} ({b_field} {b}) listen on the same address: only one of them can bind it"
                    ));
                }
            }
        }
        // Only the scenes listening on one of the same ports (the index).
        let keys: Vec<String> = mine
            .iter()
            .filter_map(|(_, _, a)| checks::listen_key(a))
            .collect();
        for other in conn.scenes_with_keys(scene_id, &keys, &[], true).await? {
            let theirs = self.enabled_listeners(conn, others, &other).await?;
            for (a_label, a_field, a) in &mine {
                for (b_label, _, b) in theirs.iter().filter(|(_, _, b)| listen_clash(a, b)) {
                    check.warnings.push(format!(
                        "{a_label} ({a_field} {a}) listens on the same address as {b_label} ({b}) of enabled scene {other}: only one of them can bind it"
                    ));
                }
            }
        }
        self.check_groups_and_devices(conn, store, scene_id, groups, &mut check, others)
            .await?;
        // Mappings, against this server's plugin schemas.
        for edge in conn.list_edges(store, scene_id).await? {
            let Some(mapping) = edge.mapping.as_deref() else {
                continue;
            };
            let spec = serde_json::from_str::<Value>(mapping)
                .ok()
                .and_then(|v| MappingSpec::parse(&v).ok().flatten());
            let Some(spec) = spec else {
                check.problems.push(format!(
                    "edge {} → {}: the stored mapping is unreadable",
                    edge.source_node_id, edge.target_node_id
                ));
                continue;
            };
            let (source, target) = self
                .edge_schemas(
                    conn,
                    store,
                    scene_id,
                    &edge.source_node_id,
                    &edge.target_node_id,
                )
                .await?;
            if let Err(errors) = mapping::compile(
                &spec,
                mapping::Schemas {
                    source: source.as_ref(),
                    target: target.as_ref(),
                },
            ) {
                check.problems.extend(errors.into_iter().map(|e| {
                    format!(
                        "edge {} → {}: {e}",
                        edge.source_node_id, edge.target_node_id
                    )
                }));
            }
        }
        // In a cluster: what moving the scene would lose, and whether
        // rebalancing may.
        if crate::modules::cluster::enabled() {
            let mobility = self.mobility_in(conn, store, scene_id, defaults).await?;
            check.warnings.extend(mobility.pinned_by());
            check.mobility = Some(mobility);
        }
        Ok(check)
    }

    /// The source node's `out` and the target node's `in` schema, from their
    /// plugins (or the nodes' own, when the plugin takes them from the node),
    /// where those are installed with the node's type.
    async fn edge_schemas(
        &self,
        conn: &mut (impl Ops + ?Sized),
        store: Store,
        scene_id: &str,
        source_node_id: &str,
        target_node_id: &str,
    ) -> Result<(Option<SchemaDefinition>, Option<SchemaDefinition>), ServiceError> {
        let mut nodes = [None, None];
        for (slot, node_id) in nodes.iter_mut().zip([source_node_id, target_node_id]) {
            if let Ok(row) = conn.get_node(store, scene_id, node_id).await {
                *slot = Some(Node::try_from(row)?);
            }
        }
        let [source, target] = nodes;
        self.node_schemas(source.as_ref(), target.as_ref()).await
    }

    /// The source node's `out` and the target node's `in` schema (see
    /// [`Service::edge_schemas`]), for nodes at hand.
    pub(super) async fn node_schemas(
        &self,
        source: Option<&Node>,
        target: Option<&Node>,
    ) -> Result<(Option<SchemaDefinition>, Option<SchemaDefinition>), ServiceError> {
        let mut schemas = [None, None];
        for (slot, (node, side)) in schemas.iter_mut().zip([(source, "out"), (target, "in")]) {
            let Some(node) = node else {
                continue;
            };
            let plugin = match self.plugins.get(&node.plugin_id).await {
                Ok(plugin) if plugin.plugin_type == node.node_type => plugin,
                Ok(_) | Err(PluginError::NotFound) => continue,
                Err(e) => return Err(ServiceError::Unknown(e.to_string())),
            };
            let rules = NodeRules::of(&plugin).map_err(ServiceError::Unknown)?;
            let side = if side == "out" { Side::Out } else { Side::In };
            // A node's broken schema is its own problem (reported with it).
            *slot = rules
                .node_schema(side, &node.config.launch_args)
                .ok()
                .flatten();
        }
        let [source, target] = schemas;
        Ok((source, target))
    }

    /// The scene's run-time status from the director. A scene it hasn't run
    /// (e.g. disabled since the server started) reports `STOPPED`.
    pub(crate) async fn runtime_status(
        &self,
        id: &str,
    ) -> Result<(Scene, SceneStatus), ServiceError> {
        let scene = self.get_scene(id).await?;
        let status = self
            .director
            .status(id)
            .await
            .map_err(|e| ServiceError::Unavailable(format!("director: {e}")))?
            .unwrap_or(SceneStatus {
                state: SceneState::Stopped,
                errors: vec![],
                max_hops: None,
                nodes: vec![],
                preflight: vec![],
                preflight_retry: None,
                failed_update: None,
                drain: None,
                partition: None,
            });
        Ok((scene, status))
    }

    /// Starts the queues of the scene's nodes (or of one node) over: while the
    /// scene runs, their queued and in-flight events go and their spool files
    /// are replaced by fresh ones; otherwise its spool files are deleted
    /// (durable queues of a disabled scene keep theirs until then). Returns
    /// how many events went.
    pub(crate) async fn purge_spool(
        &self,
        scene_id: &str,
        node_id: Option<&str>,
    ) -> Result<u64, ServiceError> {
        self.get_scene(scene_id).await?;
        if let Some(node_id) = node_id {
            self.get_node(scene_id, node_id).await?;
        }
        self.director
            .purge(scene_id, node_id)
            .await
            .map_err(|e| match e {
                crate::modules::director::handle::DirectorError::Conflict(m) => {
                    ServiceError::Conflict(m, vec![])
                }
                e => ServiceError::Unavailable(format!("director: {e}")),
            })
    }

    /// Sends an event into the running scene as if `node_id` emitted it
    /// (`crate::modules::inject`); how it was routed.
    pub(crate) async fn inject(
        &self,
        scene_id: &str,
        node_id: &str,
        what: crate::modules::director::inject::InjectWhat,
    ) -> Result<crate::modules::director::inject::InjectReport, ServiceError> {
        use crate::modules::director::inject::InjectError as E;
        self.get_scene(scene_id).await?;
        self.get_node(scene_id, node_id).await?;
        self.director
            .inject(scene_id, node_id, what)
            .await
            .map_err(|e| match e {
                E::NotRunning | E::UnknownNode(_) => ServiceError::Conflict(e.to_string(), vec![]),
                E::UnknownPreset(..) => ServiceError::NotFound("inject preset"),
                E::NoOutput(_) | E::Invalid(_) => ServiceError::Invalid(vec![e.to_string()]),
                E::Unavailable => ServiceError::Unavailable(format!("director: {e}")),
            })
    }

    // ----- for the director -----

    /// Ids of the scenes that should run.
    /// Every scene, with its live nodes (what the director's stores keep).
    pub(crate) async fn live_nodes(
        &self,
    ) -> Result<std::collections::HashMap<String, std::collections::HashSet<String>>, ServiceError>
    {
        let mut conn = self.conn().await?;
        let mut out = std::collections::HashMap::new();
        for scene in conn.all_scenes().await? {
            let nodes = conn.list_nodes(Store::Live, &scene.id).await?;
            out.insert(scene.id, nodes.into_iter().map(|n| n.id).collect());
        }
        Ok(out)
    }

    /// These scenes' revisions and whether they're enabled (gone ones left
    /// out): what a running scene's reload depends on (cluster mode: changes
    /// made elsewhere).
    #[cfg_attr(not(feature = "cluster"), allow(dead_code, reason = "cluster mode"))]
    pub(crate) async fn scene_versions_of(
        &self,
        ids: &[String],
    ) -> Result<HashMap<String, (i64, bool)>, ServiceError> {
        let mut conn = self.conn().await?;
        let mut out = HashMap::new();
        for id in ids {
            match conn.get_scene(id).await {
                Ok(s) => {
                    out.insert(s.id, (s.revision, s.enabled));
                }
                Err(StoreError::NotFound) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(out)
    }

    pub(crate) async fn enabled_scene_ids(&self) -> Result<Vec<String>, ServiceError> {
        let mut conn = self.conn().await?;
        Ok(conn.enabled_scene_ids().await?)
    }

    /// A scene with its whole graph and the registry entries of its plugins,
    /// read under the service lock, so it never reflects a half-applied change.
    pub(crate) async fn snapshot(&self, id: &str) -> Result<SceneSnapshot, ServiceError> {
        self.snapshot_in(Store::Live, id).await
    }

    /// [`Service::snapshot`] of the live graph or the scene's draft.
    pub(crate) async fn snapshot_in(
        &self,
        store: Store,
        id: &str,
    ) -> Result<SceneSnapshot, ServiceError> {
        let _guard = self.lock.lock_read().await;
        let mut conn = self.conn().await?;
        let mut scene = conn.get_scene(id).await.map_err(not_found("scene"))?;
        if store == Store::Draft {
            // What the scene would run with once the draft is in.
            let row = conn
                .get_draft(id)
                .await?
                .ok_or(ServiceError::NotFound("draft"))?;
            scene.max_hops = row.max_hops;
            scene.defaults = row.defaults;
            scene.groups = row.groups;
        }
        let mut nodes = conn
            .list_nodes(store, id)
            .await?
            .into_iter()
            .map(Node::try_from)
            .collect::<Result<Vec<_>, _>>()?;
        let mut uploads = conn.list_scene_uploads(store, id).await?;
        for node in &mut nodes {
            node.uploads = uploads.extract_if(.., |u| u.node_id == node.id).collect();
        }
        let edges: Vec<Edge> = conn
            .list_edges(store, id)
            .await?
            .into_iter()
            .map(Edge::from)
            .collect();
        let mut plugins = HashMap::new();
        for node in &nodes {
            if plugins.contains_key(&node.plugin_id) {
                continue;
            }
            match self.plugins.get(&node.plugin_id).await {
                Ok(plugin) => {
                    plugins.insert(node.plugin_id.clone(), plugin);
                }
                Err(PluginError::NotFound) => {}
                Err(e) => return Err(ServiceError::Unknown(e.to_string())),
            }
        }
        Ok(SceneSnapshot {
            scene,
            nodes,
            edges,
            plugins,
        })
    }

    // ----- nodes -----

    pub(crate) async fn list_nodes(&self, scene_id: &str) -> Result<Vec<Node>, ServiceError> {
        let mut conn = self.conn().await?;
        conn.get_scene(scene_id).await.map_err(not_found("scene"))?;
        let mut nodes = vec![];
        for row in conn.list_nodes(Store::Live, scene_id).await? {
            nodes.push(self.with_secrets(row.try_into()?).await?);
        }
        Ok(nodes)
    }

    pub(crate) async fn get_node(&self, scene_id: &str, id: &str) -> Result<Node, ServiceError> {
        self.get_node_in(Store::Live, scene_id, id).await
    }

    pub(crate) async fn get_node_in(
        &self,
        store: Store,
        scene_id: &str,
        id: &str,
    ) -> Result<Node, ServiceError> {
        let mut conn = self.conn().await?;
        let node = conn
            .get_node(store, scene_id, id)
            .await
            .map_err(not_found("node"))?
            .try_into()?;
        self.with_secrets(node).await
    }

    /// Fills in which of its plugin's secrets the node has.
    async fn with_secrets(&self, mut node: Node) -> Result<Node, ServiceError> {
        match self.plugins.get(&node.plugin_id).await {
            Ok(plugin) => {
                if let Ok(rules) = NodeRules::of(&plugin) {
                    node.secrets = rules.secrets_set(&node.config.launch_args);
                }
                Ok(node)
            }
            Err(PluginError::NotFound) => Ok(node),
            Err(e) => Err(ServiceError::Unknown(e.to_string())),
        }
    }

    pub(crate) async fn create_node(
        &self,
        scene_id: &str,
        input: NodeInput,
    ) -> Result<Node, ServiceError> {
        self.save_node(Store::Live, scene_id, None, input).await
    }

    pub(crate) async fn update_node(
        &self,
        scene_id: &str,
        id: &str,
        input: NodeInput,
    ) -> Result<Node, ServiceError> {
        self.save_node(Store::Live, scene_id, Some(id), input).await
    }

    /// Creates (`id` = `None`) or replaces a node, live or in the scene's
    /// draft (started from live if there's none). A draft takes an incomplete
    /// node (its problems show in the draft's check); live refuses it.
    pub(crate) async fn save_node(
        &self,
        store: Store,
        scene_id: &str,
        id: Option<&str>,
        input: NodeInput,
    ) -> Result<Node, ServiceError> {
        let _guard = self.lock.lock().await;
        let mut conn = self.conn().await?;
        let scene = conn.get_scene(scene_id).await.map_err(not_found("scene"))?;
        let (defaults, groups) = self.settings_of(&mut *conn, store, &scene).await?;
        let existing: Option<Node> = match id {
            Some(id) => Some(
                conn.get_node(store, scene_id, id)
                    .await
                    .map_err(not_found("node"))?
                    .try_into()?,
            ),
            None => None,
        };
        let id = id.map_or_else(|| Ulid::generate().to_string(), str::to_string);
        let position = input.position;
        if let Some(p) = &position {
            p.check().map_err(|e| ServiceError::Invalid(vec![e]))?;
        }
        let prepared = self
            .prepare_node(
                store,
                scene_id,
                &id,
                input,
                existing.as_ref(),
                SceneSettings {
                    defaults: &defaults,
                    groups: &groups,
                },
            )
            .await?;
        // A change of where the node keeps its state: against what live has
        // (a draft's change reaches it on submit).
        let before = match store {
            Store::Live => existing
                .as_ref()
                .map(|n| n.config.clone())
                .zip(existing.as_ref().map(|n| n.plugin_id.clone())),
            Store::Draft => match conn.get_node(Store::Live, scene_id, &id).await {
                Ok(row) => {
                    let live = Node::try_from(row)?;
                    Some((live.config, live.plugin_id))
                }
                Err(StoreError::NotFound) => None,
                Err(e) => return Err(e.into()),
            },
        };
        let mut warnings = vec![];
        if let Some((config, plugin_id)) = before
            && plugin_id == prepared.plugin_id
        {
            let after: NodeConfig = serde_json::from_str(&prepared.config_json)
                .map_err(|e| ServiceError::Unknown(format!("config: {e}")))?;
            warnings.extend(
                self.state_moves(&plugin_id, &config.launch_args, &after.launch_args)
                    .await,
            );
        }
        let duplicates = match store {
            Store::Live => Some(tunnels::duplicate_ids(&mut *conn).await?),
            Store::Draft => None,
        };
        // A draft takes wrong memberships: its check lists them.
        if store == Store::Live {
            let config: NodeConfig = serde_json::from_str(&prepared.config_json)
                .map_err(|e| ServiceError::Unknown(format!("config: {e}")))?;
            let mut entries = group_entries(&mut *conn, Store::Live, scene_id).await?;
            entries.retain(|(node, _, _)| *node != id);
            entries.push((id.clone(), config, prepared.plugin_id.clone()));
            self.refuse_group_problems(scene.enabled, &scene.groups, &entries)
                .await?;
        }
        self.publish_configured(prepared.configured.as_ref())
            .await?;
        let mut tx = conn.begin().await?;
        if store == Store::Live {
            unchanged_since(&mut *tx, &scene).await?;
        }
        let mut row = match existing {
            None => {
                tx.insert_node(store, scene_id, &id, &prepared.values())
                    .await?
            }
            Some(_) => {
                let row = tx
                    .update_node(store, scene_id, &id, &prepared.values())
                    .await?;
                // A new plugin type or queue policy can break edges that
                // were valid before.
                check_graph(&mut *tx, store, scene_id).await?;
                row
            }
        };
        if let Some(p) = position {
            let mut layout = NodeLayout::from_json(row.ui.as_deref());
            layout.set_position(Some(p));
            let ui = layout.to_json();
            tx.set_ui(store, scene_id, &id, ui.as_deref()).await?;
            row.ui = ui;
        }
        self.store_configured(&mut *tx, store, &id, &prepared)
            .await?;
        if let Some(before) = &duplicates {
            tunnels::refuse_new_duplicates(&mut *tx, before).await?;
        }
        self.committed(&mut *tx, store, scene_id).await?;
        tx.commit().await?;
        if store == Store::Live {
            self.changed(&scene);
        }
        let mut node = self.with_secrets(row.try_into()?).await?;
        node.warnings = warnings;
        Ok(node)
    }

    /// Whether a node of plugin `plugin_id` whose settings go from `before`
    /// to `after` keeps its state somewhere else: a warning saying it starts
    /// over there. Nothing for a plugin this server doesn't have.
    pub(super) async fn state_moves(
        &self,
        plugin_id: &str,
        before: &serde_json::Value,
        after: &serde_json::Value,
    ) -> Option<String> {
        let plugin = self.plugins.get(plugin_id).await.ok()?;
        let (old, new) = plugin.parsed_manifest()?.state?.moves(before, after)?;
        Some(format!(
            "its state moves from {old} to {new}: it starts over there (nothing is carried over, and what {old} kept stays there)"
        ))
    }

    /// Places nodes on the canvas, live and in the draft (wherever each one
    /// is; tombstones too). All or nothing: an unknown node or a bad
    /// position refuses the whole request. Layout isn't content: no
    /// revision, no reload, no draft change (the change counter still moves,
    /// so live views see it).
    #[cfg(test)]
    pub(crate) async fn set_layout(
        &self,
        scene_id: &str,
        nodes: &BTreeMap<String, Option<Position>>,
        edges: &BTreeMap<String, Option<Position>>,
    ) -> Result<(), ServiceError> {
        self.set_layout_with(scene_id, nodes, edges, &InnerPlaces::new())
            .await
    }

    /// [`Self::set_layout`], also placing the inner nodes of graph settings.
    pub(crate) async fn set_layout_with(
        &self,
        scene_id: &str,
        nodes: &BTreeMap<String, Option<Position>>,
        edges: &BTreeMap<String, Option<Position>>,
        inner: &InnerPlaces,
    ) -> Result<(), ServiceError> {
        let mut errors: Vec<String> = nodes
            .iter()
            .chain(edges)
            .filter_map(|(id, p)| p.as_ref()?.check().err().map(|e| format!("{id}: {e}")))
            .collect();
        for (node, settings) in inner {
            for (setting, places) in settings {
                if setting.is_empty() || setting.len() > MAX_INNER_KEY {
                    errors.push(format!("{node}: a setting's name is empty or too long"));
                }
                for (id, p) in places {
                    if id.is_empty() || id.len() > MAX_INNER_KEY {
                        errors.push(format!(
                            "{node}.{setting}: an inner id is empty or too long"
                        ));
                    }
                    if let Some(Err(e)) = p.as_ref().map(Position::check) {
                        errors.push(format!("{node}.{setting}.{id}: {e}"));
                    }
                }
            }
        }
        if !errors.is_empty() {
            return Err(ServiceError::Invalid(errors));
        }
        let _guard = self.lock.lock().await;
        let mut conn = self.conn().await?;
        conn.get_scene(scene_id).await.map_err(not_found("scene"))?;
        let mut tx = conn.begin().await?;
        let mut unknown = vec![];
        let placed: BTreeSet<&String> = nodes.keys().chain(inner.keys()).collect();
        for id in placed {
            let mut found = false;
            for store in [Store::Live, Store::Draft] {
                let Some(ui) = tx.get_ui(store, scene_id, id).await? else {
                    continue;
                };
                found = true;
                let mut layout = NodeLayout::from_json(ui.as_deref());
                if let Some(position) = nodes.get(id) {
                    layout.set_position(*position);
                }
                for (setting, places) in inner.get(id).into_iter().flatten() {
                    layout.place_inner(setting, places);
                    let held = layout.inner.get(setting).map_or(0, BTreeMap::len);
                    if held > MAX_INNER_POSITIONS {
                        return Err(ServiceError::Invalid(vec![format!(
                            "{id}.{setting}: at most {MAX_INNER_POSITIONS} inner positions"
                        )]));
                    }
                }
                let ui = layout.to_json();
                tx.set_ui(store, scene_id, id, ui.as_deref()).await?;
            }
            if !found {
                unknown.push(format!("{id}: no such node in this scene"));
            }
        }
        for (id, via) in edges {
            let ui = via.map(Position::to_json);
            let live = tx
                .set_edge_ui(Store::Live, scene_id, id, ui.as_deref())
                .await?;
            let draft = tx
                .set_edge_ui(Store::Draft, scene_id, id, ui.as_deref())
                .await?;
            if !live && !draft {
                unknown.push(format!("{id}: no such edge in this scene"));
            }
        }
        if !unknown.is_empty() {
            return Err(ServiceError::Invalid(unknown));
        }
        // Moves are undoable too (when there's a draft).
        if tx.get_draft(scene_id).await?.is_some() {
            draft::history::record(&mut *tx, scene_id).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Each receiving node's inbound queue as the director would set it up
    /// (kind and when-full policy), for a graph that may not run yet (a
    /// stopped scene, a draft). Nodes whose plugin isn't installed, and
    /// sources, are left out.
    pub(crate) async fn node_queues(
        &self,
        nodes: &[Node],
        edges: &[(String, String)],
        scene: &SceneDefaults,
        spill_default: bool,
    ) -> BTreeMap<String, NodeQueueView> {
        // A cool scene in a cluster: its nodes' queues are shared.
        let cool = scene.is_cool() && crate::modules::cluster::enabled();
        use crate::modules::director::queue::QueueKind;
        let ids: Vec<&str> = nodes.iter().map(|n| n.id.as_str()).collect();
        let pairs: Vec<(&str, &str)> = edges
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let cyclic = super::graph::nodes_in_cycles(&ids, &pairs);
        let mut out = BTreeMap::new();
        for node in nodes.iter().filter(|n| n.node_type != "SOURCE") {
            let Ok(plugin) = self.plugins.get(&node.plugin_id).await else {
                continue;
            };
            let defaults = plugin
                .parsed_manifest()
                .and_then(|m| crate::modules::supervisor::runtime_defaults(&m).ok())
                .unwrap_or_default();
            let spec =
                crate::modules::supervisor::QueueSpec::resolve(&node.config.runtime, &defaults);
            let (kind, when_full) = crate::modules::director::running::effective_queue(
                &spec,
                scene.durable,
                spill_default,
                cyclic.contains(node.id.as_str()),
            );
            let kind = if cool && node.plugin_id != crate::modules::catch::CATCH {
                QueueKind::Shared
            } else {
                kind
            };
            out.insert(
                node.id.clone(),
                NodeQueueView {
                    kind: match kind {
                        QueueKind::Memory => QueueKindView::Memory,
                        QueueKind::Spill => QueueKindView::Spill,
                        QueueKind::Durable => QueueKindView::Durable,
                        QueueKind::Shared => QueueKindView::Shared,
                    },
                    when_full,
                },
            );
        }
        out
    }

    /// A node of a partitioned scene: its key, and (`spread`: several
    /// instances run the scene at once) what can't run that way yet.
    fn partition_notes(
        &self,
        node: &Node,
        plugin: &Plugin,
        rules: &NodeRules,
        defaults: &SceneDefaults,
        spread: bool,
    ) -> (Vec<String>, Vec<String>) {
        use crate::modules::plugin::node_rules::Side;
        let (mut problems, mut warnings) = (vec![], vec![]);
        let partition = node.config.partition.clone().unwrap_or_default();
        let keyed = !partition.key.is_empty();
        if node.config.partition.is_some() && defaults.partitioning.is_none() {
            warnings.push(
                "config.partition: the scene isn't partitioned (defaults.partitioning), so it's \
                 ignored"
                    .into(),
            );
        }
        let any_key = keyed
            || partition.constant.is_some()
            || partition.template.is_some()
            || partition.lua.is_some();
        if any_key && node.node_type == "SINK" {
            problems.push("config.partition: a sink produces no events to key".into());
        }
        if keyed
            && defaults.partitioning.is_some()
            && let Ok(Some(schema)) = rules.node_schema(Side::Out, &node.config.launch_args)
        {
            for (i, path) in partition.paths().iter().enumerate() {
                if let Err(e) = path.resolve(&schema) {
                    problems.push(format!(
                        "config.partition.key[{i}]: not in its output's schema: {e}"
                    ));
                }
            }
        }
        if !spread {
            return (problems, warnings);
        }
        if let Some(problem) = plugin
            .parsed_manifest()
            .and_then(|m| spread_state_problem(&m, &node.config.launch_args))
        {
            problems.push(problem);
        }
        let (declared, _) = crate::modules::reservations::declared(
            &rules.spec,
            &node.config.launch_args,
            &crate::modules::reservations::Scope::Remote,
        );
        if declared.iter().any(|d| {
            d.resource.resource_type == crate::modules::reservations::ResourceType::Location
        }) {
            problems.push(
                "it reserves a location, which only one instance can hold: not in a scene that \
                 several instances run at once"
                    .into(),
            );
        }
        let manifest = plugin.parsed_manifest();
        let declared = manifest.as_ref().and_then(|m| m.partitioning);
        let filter_keys = manifest
            .as_ref()
            .map(|m| m.filter_keys())
            .unwrap_or_default();
        let run = crate::modules::slots::run_of(
            &partition,
            &node.node_type,
            &node.plugin_id,
            declared,
            &filter_keys,
        );
        if declared == Some(flwrs_plugin::package::Partitioning::Filtered)
            && partition.run != Some(crate::modules::slots::RunOn::OneHost)
            && run.one_host
            && (partition.template.is_some() || partition.lua.is_some())
        {
            warnings.push(format!(
                "config.partition.{}: its plugin can't filter its input by this kind of key                  (manifest `filter_keys`), so it runs on one instance",
                if partition.lua.is_some() { "lua" } else { "template" }
            ));
        }
        let has_key = any_key;
        if node.node_type == "SOURCE" && !has_key && node.plugin_id != crate::modules::catch::CATCH
        {
            warnings.push(if run.one_host {
                "config.partition.key: none, so its events (it runs on one instance) all stay \
                 there"
                    .to_string()
            } else {
                "config.partition.key: none, so each instance's share of its events stays where \
                 it was produced"
                    .to_string()
            });
        }
        let shares = manifest
            .as_ref()
            .is_some_and(|m| m.shares_input(&node.config.launch_args));
        if shares && !run.one_host {
            warnings.extend(remote_share_warning(node));
        }
        // Its place is kept once, by the host of slot 0.
        if node.node_type == "SOURCE"
            && !run.one_host
            && !shares
            && declared != Some(flwrs_plugin::package::Partitioning::Filtered)
            && let Some(m) = &manifest
            && let Some(state) = &m.state
            && state.kind_for(&node.config.launch_args)
                == Some(flwrs_plugin::package::StateKind::Server)
        {
            problems.push(
                "config.partition.run: every host, but it keeps one place on the server that it \
                 has read up to, which only one instance can use"
                    .into(),
            );
        } else if crate::modules::slots::may_read_twice(
            &node.node_type,
            &node.plugin_id,
            run,
            shares,
        ) {
            warnings.push(
                "config.partition.run: every host, but its plugin doesn't say each instance gets \
                 its own share of the input (manifest `partitioning`, `shares_input`): every instance may read \
                 the same events"
                    .into(),
            );
        }
        (problems, warnings)
    }

    /// A spill or durable queue naming a store this server doesn't have
    /// (`[stores]`). Unchecked until the director has started (it knows the
    /// stores).
    fn queue_store_problem(
        &self,
        node: &Node,
        plugin: &Plugin,
        defaults: &SceneDefaults,
    ) -> Option<String> {
        use crate::modules::director::queue::QueueKind;
        use crate::modules::director::running::{effective_queue, effective_store};
        if node.node_type == "SOURCE" {
            // No inbound queue.
            return node.config.runtime.dedup.as_ref().map(|_| {
                "runtime.dedup: only nodes that receive events have it (set it on the nodes this source feeds)".into()
            });
        }
        let spill = self.director_context()?.spill;
        let manifest_defaults = plugin
            .parsed_manifest()
            .and_then(|m| crate::modules::supervisor::runtime_defaults(&m).ok())
            .unwrap_or_default();
        let spec = crate::modules::supervisor::QueueSpec::resolve(
            &node.config.runtime,
            &manifest_defaults,
        );
        let (kind, _) = effective_queue(&spec, defaults.durable, spill.default_enabled, false);
        // A cool scene's nodes share one queue each (in a cluster; a single
        // server runs it as a hot one).
        let kind = if defaults.is_cool() && crate::modules::cluster::enabled() {
            QueueKind::Shared
        } else {
            kind
        };
        let store = effective_store(kind, &spec, defaults, &spill.stores);
        if node.config.runtime.dedup.as_ref().is_some_and(|d| d.store)
            && let Err(e) = crate::modules::director::running::dedup_store(
                store.as_deref(),
                &spec,
                defaults,
                &spill.stores,
            )
        {
            return Some(e);
        }
        let store = store?;
        match spill.stores.get(&store) {
            Err(e) => Some(format!("queue store: {e}")),
            Ok(backend) if kind == QueueKind::Spill && backend.is_broker() => Some(format!(
                "queue store: store \"{store}\" is a message broker, and a spill queue needs \
                 a database or file store (runtime.queue.spill_store, the scene's \
                 defaults.spill_queue_store or [director] spill_queue_store)"
            )),
            Ok(_) => None,
        }
    }

    /// A tunnel node whose transport is a log in a store the director
    /// can't use for it (unknown here, or SQLite in cluster mode).
    fn tunnel_log_problem(&self, node: &Node) -> Option<String> {
        if !crate::modules::tunnel::is_tunnel(&node.plugin_id) {
            return None;
        }
        let log = crate::modules::tunnel::Transport::of(&node.config.launch_args)
            .and_then(|t| t.log())
            .ok()??;
        self.director_context()?
            .tunnel_logs
            .get(log.store.as_deref())
            .err()
            .map(|e| format!("tunnel log store: {e}"))
    }

    /// Which nodes use which plugins: live ones, and nodes only in a draft.
    pub(crate) async fn plugin_usage(
        &self,
        plugin_ids: &[String],
    ) -> Result<Vec<PluginUse>, ServiceError> {
        let mut conn = self.conn().await?;
        Ok(conn.plugin_usage(plugin_ids).await?)
    }

    /// Records a committed change in the transaction: the live graph's
    /// revision, or the draft's update time.
    pub(super) async fn committed(
        &self,
        tx: &mut (impl Ops + ?Sized),
        store: Store,
        scene_id: &str,
    ) -> Result<(), ServiceError> {
        match store {
            Store::Live => self.revised(&mut *tx, scene_id).await?,
            Store::Draft => draft::touch(&mut *tx, scene_id).await?,
        }
        Ok(())
    }

    /// Deletes a node and (by cascade) its edges.
    pub(crate) async fn delete_node(&self, scene_id: &str, id: &str) -> Result<(), ServiceError> {
        let _guard = self.lock.lock().await;
        let mut conn = self.conn().await?;
        let scene = conn.get_scene(scene_id).await.map_err(not_found("scene"))?;
        let mut tx = conn.begin().await?;
        unchanged_since(&mut *tx, &scene).await?;
        if tx.delete_node(Store::Live, scene_id, id).await? == 0 {
            return Err(ServiceError::NotFound("node"));
        }
        self.revised(&mut *tx, scene_id).await?;
        tx.commit().await?;
        self.collect_garbage(&mut *conn).await?;
        crate::modules::node_logs::forget(id);
        if !scene.enabled {
            // Nothing runs it: its folder goes now. (A running scene's
            // reload removes it once the node has stopped.)
            let dir =
                crate::modules::supervisor::workdir::node_dir(&self.files.nodes_dir, scene_id, id);
            let shown = dir.display().to_string();
            match tokio::task::spawn_blocking(move || {
                crate::modules::supervisor::workdir::remove(&dir)
            })
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(e)) => log::warn!("Scene service: couldn't remove node folder {shown}: {e}"),
                Err(e) => log::warn!("Scene service: couldn't remove node folder {shown}: {e}"),
            }
        }
        self.changed(&scene);
        Ok(())
    }

    /// The scene's defaults and groups, live or its draft's (started from
    /// live if there's none).
    async fn settings_of(
        &self,
        conn: &mut (impl Ops + ?Sized),
        store: Store,
        scene: &Scene,
    ) -> Result<(SceneDefaults, Vec<Group>), ServiceError> {
        Ok(match store {
            Store::Live => (scene.defaults.clone(), scene.groups.clone()),
            Store::Draft => {
                let row = self.ensure_draft(conn, scene).await?;
                (row.defaults, row.groups)
            }
        })
    }

    /// Validates a node request against its plugin. `existing` is the node
    /// being updated: a remote node's token and its launch-args secrets are
    /// kept if the request omits them.
    ///
    /// In a draft, a node that doesn't validate against its plugin yet is
    /// taken as it is (incomplete): its configurator doesn't run, and its
    /// configured fields are left out until it validates. Errors in its
    /// structure (an unknown plugin, an unreadable config, a wrong type) are
    /// refused either way.
    pub(super) async fn prepare_node(
        &self,
        store: Store,
        scene_id: &str,
        node_id: &str,
        input: NodeInput,
        existing: Option<&Node>,
        scene: SceneSettings<'_>,
    ) -> Result<PreparedNode, ServiceError> {
        let SceneSettings { defaults, groups } = scene;
        let lenient = store == Store::Draft;
        let mut errors = vec![];
        let name = optional_name(input.name, &mut errors);
        let plugin = match self.plugins.get(&input.plugin_id).await {
            Ok(p) => Some(p),
            Err(PluginError::NotFound) => {
                errors.push(format!(
                    "plugin_id {:?} isn't a registered plugin",
                    input.plugin_id
                ));
                None
            }
            Err(e) => return Err(ServiceError::Unknown(e.to_string())),
        };
        let mut config = match NodeConfig::parse(&input.config) {
            Ok(c) => Some(c),
            Err(e) => {
                errors.push(e);
                None
            }
        };
        if let (Some(config), Some(existing)) = (config.as_mut(), existing)
            && config.token.is_none()
            && config.launch == existing.config.launch
        {
            config.token = existing.config.token.clone();
        }
        // The configurator endpoint's secrets too (same auth type and user).
        if let (Some(config), Some(existing)) = (config.as_mut(), existing)
            && let (Some(new), Some(old)) = (
                config.configurator.as_mut(),
                existing.config.configurator.as_ref(),
            )
        {
            new.keep_secrets(old);
        }
        // Secrets the request leaves out are kept (same plugin); `null` clears one.
        if let (Some(plugin), Some(config)) = (&plugin, config.as_mut()) {
            let rules = NodeRules::of(plugin).map_err(ServiceError::Unknown)?;
            let empty = Value::Null;
            let before = existing
                .filter(|e| e.plugin_id == plugin.id)
                .map_or(&empty, |e| &e.config.launch_args);
            config.launch_args = rules.merge_secrets(&config.launch_args, before);
        }
        // A tunnel source's schema is its sink's (the server keeps the copy).
        if let (Some(plugin), Some(config)) = (&plugin, config.as_mut())
            && plugin.id == crate::modules::tunnel::SOURCE
        {
            self.fill_tunnel_schema(store, scene_id, config).await?;
        }
        let mut configured = None;
        let mut pending: &[String] = &[];
        let rules = plugin
            .as_ref()
            .map(NodeRules::of)
            .transpose()
            .map_err(ServiceError::Unknown)?;
        if let (Some(plugin), Some(t)) = (&plugin, &input.node_type)
            && *t != plugin.plugin_type
        {
            errors.push(format!(
                "type {t:?} doesn't match plugin {}, which is a {}",
                plugin.id, plugin.plugin_type
            ));
        }
        if let (Some(plugin), Some(config)) = (&plugin, &config)
            && plugin.plugin_type == "SINK"
            && !config.inject.is_empty()
        {
            errors.push("config.inject: a sink has no output to inject into".into());
        }
        if let (Some(plugin), Some(config)) = (&plugin, &config)
            && crate::modules::builtin::is_builtin(&plugin.id)
            && config.launch == crate::modules::node_config::LaunchMode::Remote
        {
            errors.push(format!(
                "config.launch: {} is built into the server; its nodes can't be remote",
                plugin.id
            ));
        }
        // Before the configurator: a definition has no program to run.
        if let (Some(rules), Some(config)) = (&rules, &config)
            && let Some(problem) = rules.launch_problem(config.launch)
        {
            errors.push(problem);
        }
        // What the configurator refused about a draft's unfinished settings.
        let mut refused = vec![];
        // A draft's incomplete node: stored without running its configurator.
        let mut incomplete = false;
        if lenient
            && errors.is_empty()
            && let (Some(plugin), Some(config), Some(rules)) = (&plugin, config.as_mut(), &rules)
        {
            let configured_fields = rules.spec.configured_fields();
            let user_part = configure::without_configured(&rules.spec, &config.launch_args);
            let mut probe = config.clone();
            probe.launch_args = user_part.clone();
            incomplete = validate_against_plugin(&probe, plugin, defaults)?
                .iter()
                .any(|e| {
                    !configured_fields
                        .iter()
                        .any(|f| e.starts_with(&format!("config.launch_args/{f}")))
                });
            if incomplete && !configured_fields.is_empty() {
                config.launch_args = user_part;
            }
        }
        if let (Some(plugin), Some(config)) = (&plugin, config.as_mut())
            && errors.is_empty()
            && !incomplete
        {
            match self
                .configure(store, node_id, plugin, config, existing, groups)
                .await?
            {
                // The configurator's own errors are the answer.
                Err(problems) => return Err(ServiceError::Invalid(problems)),
                Ok(Configure::Refused(problems)) => refused = problems,
                Ok(Configure::Ran(c)) => configured = Some(c),
                Ok(Configure::Pending) => {
                    pending = rules.as_ref().map_or(&[], |r| r.spec.configured_fields());
                }
                Ok(Configure::Kept | Configure::NotApplicable) => {}
            }
        }
        if let (Some(plugin), Some(config)) = (&plugin, &config)
            && !lenient
        {
            // Waiting for an upload, the configured fields aren't set yet:
            // that's for `check` to report, not a reason to refuse the node.
            errors.extend(
                validate_against_plugin(config, plugin, defaults)?
                    .into_iter()
                    .filter(|e| {
                        !pending
                            .iter()
                            .any(|f| e.starts_with(&format!("config.launch_args/{f}")))
                    }),
            );
        }
        if !errors.is_empty() {
            let mut seen = std::collections::HashSet::new();
            errors.retain(|e| seen.insert(e.clone())); // the launch check runs twice
            return Err(ServiceError::Invalid(errors));
        }
        let plugin = plugin.expect("no errors");
        let config = config.expect("no errors");
        Ok(PreparedNode {
            name,
            node_type: plugin.plugin_type,
            plugin_id: plugin.id,
            plugin_version: Some(plugin.version),
            config_json: serde_json::to_string(&config).expect("config serializes"),
            refusal: (!refused.is_empty()).then(|| (config.launch_args.clone(), refused)),
            configured,
        })
    }

    /// The configurator step of saving a local node whose plugin has one:
    /// values sent for its fields must be the stored ones (it sets them);
    /// it runs when the other settings (or the plugin's version) changed, and
    /// the stored values are kept otherwise. `Ok(Err(..))`: the request's
    /// problems.
    async fn configure(
        &self,
        store: Store,
        node_id: &str,
        plugin: &Plugin,
        config: &mut NodeConfig,
        existing: Option<&Node>,
        groups: &[Group],
    ) -> Result<Result<Configure, Vec<String>>, ServiceError> {
        // A remote node runs its configurator at its endpoint, if it has one;
        // without one, it sets the configured fields itself.
        let remote = match config.launch {
            crate::modules::node_config::LaunchMode::Local => None,
            crate::modules::node_config::LaunchMode::Remote => match &config.configurator {
                None => return Ok(Ok(Configure::NotApplicable)),
                Some(c) => Some(c.clone()),
            },
        };
        let Some(package) = configurator::PackageRef::of(plugin).filter(|p| p.has_configurator())
        else {
            return Ok(Ok(Configure::NotApplicable));
        };
        let rules = NodeRules::of(plugin).map_err(ServiceError::Unknown)?;
        let stored =
            existing.filter(|e| e.plugin_id == plugin.id && e.config.launch == config.launch);
        let mut errors = vec![];
        for field in rules.spec.configured_fields() {
            if let Some(value) = config.launch_args.get(field)
                && stored.and_then(|e| e.config.launch_args.get(field)) != Some(value)
            {
                errors.push(format!(
                    "launch_args/{field} is set by the plugin's configurator (leave it out, or send the stored value)"
                ));
            }
        }
        if !errors.is_empty() {
            return Ok(Err(errors));
        }
        let user_part = |args: &Value| configure::without_configured(&rules.spec, args);
        // It runs when the settings, the endpoint or the plugin's version changed.
        if let Some(stored) = stored
            && stored.plugin_version.as_deref() == Some(plugin.version.as_str())
            && user_part(&stored.config.launch_args) == user_part(&config.launch_args)
            && match (&remote, &stored.config.configurator) {
                (None, _) => true,
                (Some(r), Some(s)) => r.same_target(s),
                (Some(_), None) => false,
            }
        {
            config.launch_args = stored.config.launch_args.clone();
            return Ok(Ok(Configure::Kept));
        }
        // The save holds a connection meanwhile; fetching files needs none.
        let rows = self
            .db
            .lookup()
            .await?
            .upload_hashes(store, node_id)
            .await?;
        let uploads = configurator::local_files(&self.files.files_dir, rows).await?;
        // A file the settings name may not be uploaded yet (a new node can't
        // have uploads): the configurator runs once it is (`put_upload`);
        // meanwhile the node lacks its configured settings (a `check` problem).
        let endpoint_files = remote.as_ref().map(|r| r.uploads()).unwrap_or_default();
        if rules
            .uploads_referenced(&config.launch_args)
            .iter()
            .any(|(_, name, _)| !uploads.contains_key(name))
            || endpoint_files
                .iter()
                .any(|name| !uploads.contains_key(*name))
        {
            config.launch_args = user_part(&config.launch_args);
            return Ok(Ok(Configure::Pending));
        }
        match self
            .run_configurator(
                &package,
                node_id,
                &config.launch_args,
                uploads,
                remote.as_ref(),
                groups,
            )
            .await
        {
            Ok(c) => {
                config.launch_args = c.launch_args.clone();
                Ok(Ok(Configure::Ran(c)))
            }
            // A draft keeps unfinished settings. Values configured from
            // earlier settings would look valid, so they go.
            Err(problems) if store == Store::Draft => {
                config.launch_args = user_part(&config.launch_args);
                Ok(Ok(Configure::Refused(problems)))
            }
            Err(problems) => Ok(Err(problems)),
        }
    }

    async fn run_configurator(
        &self,
        package: &configurator::PackageRef,
        node_id: &str,
        launch_args: &Value,
        uploads: HashMap<String, std::path::PathBuf>,
        remote: Option<&crate::modules::node_config::RemoteConfigurator>,
        groups: &[Group],
    ) -> Result<Configured, Vec<String>> {
        let limits = self.configure_limits();
        let ran = match remote {
            None => {
                let required = placement::selectors(groups);
                configurator::run(package, launch_args, node_id, uploads, &limits, &required).await
            }
            #[cfg(feature = "remote")]
            Some(remote) => {
                let allowed = &self.plugins.config().remote_configurator_urls;
                configurator::run_remote(
                    package,
                    remote,
                    launch_args,
                    node_id,
                    uploads,
                    &limits,
                    allowed,
                )
                .await
            }
            #[cfg(not(feature = "remote"))]
            Some(_) => Err(vec!["remote nodes aren't supported by this build".into()]),
        };
        let configured = ran.map_err(|errors| {
            errors
                .into_iter()
                .map(|e| format!("configurator: {e}"))
                .collect::<Vec<_>>()
        })?;
        for warning in &configured.warnings {
            log::debug!("Scene service: node [{node_id}]: configurator: {warning}");
        }
        Ok(configured)
    }

    pub(crate) fn configure_limits(&self) -> configurator::Limits {
        let c = self.plugins.config();
        configurator::Limits {
            timeout: std::time::Duration::from_millis(c.configure_timeout_ms),
            max_response_bytes: c.configure_max_response_bytes,
            max_file_bytes: self.files.max_upload_bytes,
        }
    }

    /// What [`Service::store_configured`] stores, shared with the cluster:
    /// before its transaction, which mustn't wait for an upload.
    pub(super) async fn publish_configured(
        &self,
        configured: Option<&Configured>,
    ) -> Result<(), ServiceError> {
        match configured {
            Some(c) => configurator::publish_files(&self.files.files_dir, c)
                .await
                .map_err(ServiceError::Unknown),
            None => Ok(()),
        }
    }

    /// Stores a configurator's files as the node's uploads (in `tx`).
    pub(super) async fn store_configured(
        &self,
        tx: &mut (impl Ops + ?Sized),
        store: Store,
        node_id: &str,
        prepared: &PreparedNode,
    ) -> Result<(), ServiceError> {
        if let Some(configured) = &prepared.configured {
            configurator::store_files(tx, store, &self.files.files_dir, node_id, configured)
                .await
                .map_err(ServiceError::Unknown)?;
        }
        if let Some((args, errors)) = &prepared.refusal {
            configurator::store_refusal(tx, node_id, args, errors).await?;
        }
        Ok(())
    }

    /// Runs a local node's configurator again (e.g. after an import from a
    /// server with another version of the plugin) and stores the result.
    pub(crate) async fn reconfigure_node(
        &self,
        scene_id: &str,
        id: &str,
    ) -> Result<Node, ServiceError> {
        self.reconfigure_node_in(Store::Live, scene_id, id).await
    }

    /// As [`Service::reconfigure_node`], live or in the scene's draft
    /// (started from live if there's none).
    pub(crate) async fn reconfigure_node_in(
        &self,
        store: Store,
        scene_id: &str,
        id: &str,
    ) -> Result<Node, ServiceError> {
        let _guard = self.lock.lock().await;
        let mut conn = self.conn().await?;
        let scene = conn.get_scene(scene_id).await.map_err(not_found("scene"))?;
        let (defaults, groups) = self.settings_of(&mut *conn, store, &scene).await?;
        let node: Node = conn
            .get_node(store, scene_id, id)
            .await
            .map_err(not_found("node"))?
            .try_into()?;
        let plugin = match self.plugins.get(&node.plugin_id).await {
            Ok(p) => p,
            Err(PluginError::NotFound) => {
                return Err(ServiceError::Invalid(vec![format!(
                    "plugin {} isn't installed",
                    node.plugin_id
                )]));
            }
            Err(e) => return Err(ServiceError::Unknown(e.to_string())),
        };
        let package = configurator::PackageRef::of(&plugin)
            .filter(|p| p.has_configurator())
            .ok_or_else(|| {
                ServiceError::Invalid(vec![format!("plugin {} has no configurator", plugin.id)])
            })?;
        let remote = match node.config.launch {
            crate::modules::node_config::LaunchMode::Local => None,
            crate::modules::node_config::LaunchMode::Remote => match &node.config.configurator {
                Some(c) => Some(c.clone()),
                None => {
                    return Err(ServiceError::Invalid(vec![
                        "a remote node without config.configurator sets its configured fields itself".into(),
                    ]));
                }
            },
        };
        let uploads = configurator::uploads(&mut *conn, store, &self.files.files_dir, id).await?;
        let configured = self
            .run_configurator(
                &package,
                id,
                &node.config.launch_args,
                uploads,
                remote.as_ref(),
                &groups,
            )
            .await
            .map_err(ServiceError::Invalid)?;
        let mut config = node.config.clone();
        config.launch_args = configured.launch_args.clone();
        let mut errors = validate_against_plugin(&config, &plugin, &defaults)?;
        if !errors.is_empty() {
            errors.insert(0, "the configured node isn't valid".into());
            return Err(ServiceError::Invalid(errors));
        }
        let prepared = PreparedNode {
            name: node.name.clone(),
            node_type: plugin.plugin_type.clone(),
            plugin_id: plugin.id.clone(),
            plugin_version: Some(plugin.version.clone()),
            config_json: serde_json::to_string(&config).expect("config serializes"),
            configured: Some(configured),
            refusal: None,
        };
        self.publish_configured(prepared.configured.as_ref())
            .await?;
        let mut tx = conn.begin().await?;
        if store == Store::Live {
            unchanged_since(&mut *tx, &scene).await?;
        }
        let row = tx
            .update_node(store, scene_id, id, &prepared.values())
            .await?;
        self.store_configured(&mut *tx, store, id, &prepared)
            .await?;
        self.committed(&mut *tx, store, scene_id).await?;
        tx.commit().await?;
        self.collect_garbage(&mut *conn).await?;
        if store == Store::Live {
            self.changed(&scene);
        }
        self.with_secrets(row.try_into()?).await
    }

    // ----- edges -----

    pub(crate) async fn list_edges(&self, scene_id: &str) -> Result<Vec<Edge>, ServiceError> {
        let mut conn = self.conn().await?;
        conn.get_scene(scene_id).await.map_err(not_found("scene"))?;
        Ok(conn
            .list_edges(Store::Live, scene_id)
            .await?
            .into_iter()
            .map(Edge::from)
            .collect())
    }

    pub(crate) async fn get_edge(&self, scene_id: &str, id: &str) -> Result<Edge, ServiceError> {
        self.get_edge_in(Store::Live, scene_id, id).await
    }

    pub(crate) async fn get_edge_in(
        &self,
        store: Store,
        scene_id: &str,
        id: &str,
    ) -> Result<Edge, ServiceError> {
        let mut conn = self.conn().await?;
        Ok(conn
            .get_edge(store, scene_id, id)
            .await
            .map_err(not_found("edge"))?
            .into())
    }

    pub(crate) async fn create_edge(
        &self,
        scene_id: &str,
        input: EdgeInput,
    ) -> Result<Edge, ServiceError> {
        self.write_edge(Store::Live, scene_id, None, input).await
    }

    pub(crate) async fn update_edge(
        &self,
        scene_id: &str,
        id: &str,
        input: EdgeInput,
    ) -> Result<Edge, ServiceError> {
        self.write_edge(Store::Live, scene_id, Some(id), input)
            .await
    }

    pub(crate) async fn delete_edge(&self, scene_id: &str, id: &str) -> Result<(), ServiceError> {
        let _guard = self.lock.lock().await;
        let mut conn = self.conn().await?;
        let scene = conn.get_scene(scene_id).await.map_err(not_found("scene"))?;
        let mut tx = conn.begin().await?;
        unchanged_since(&mut *tx, &scene).await?;
        if tx.delete_edge(Store::Live, scene_id, id).await? == 0 {
            return Err(ServiceError::NotFound("edge"));
        }
        tx.bump_revision(scene_id).await?;
        tx.commit().await?;
        self.changed(&scene);
        Ok(())
    }

    /// Creates (`id` = `None`) or replaces an edge, live or in the scene's
    /// draft (started from live if there's none). Edges are checked the same
    /// way in both: their mapping must compile against the nodes' schemas.
    pub(super) async fn write_edge(
        &self,
        store: Store,
        scene_id: &str,
        id: Option<&str>,
        input: EdgeInput,
    ) -> Result<Edge, ServiceError> {
        let _guard = self.lock.lock().await;
        let mut errors = vec![];
        let name = optional_name(input.name, &mut errors);
        let mapping = match MappingSpec::parse(&input.mapping) {
            Ok(spec) => spec.map(|s| serde_json::to_string(&s).expect("mapping serializes")),
            Err(e) => {
                errors.extend(e);
                None
            }
        };
        let mut conn = self.conn().await?;
        let scene = conn.get_scene(scene_id).await.map_err(not_found("scene"))?;
        if store == Store::Draft {
            self.ensure_draft(&mut *conn, &scene).await?;
        }
        for (field, node_id) in [
            ("source_node_id", &input.source_node_id),
            ("target_node_id", &input.target_node_id),
        ] {
            if let Err(StoreError::NotFound) = conn.get_node(store, scene_id, node_id).await {
                errors.push(format!("{field} {node_id:?} isn't a node of this scene"));
            }
        }
        if errors.is_empty()
            && let Ok(Some(spec)) = MappingSpec::parse(&input.mapping)
        {
            let (source, target) = self
                .edge_schemas(
                    &mut *conn,
                    store,
                    scene_id,
                    &input.source_node_id,
                    &input.target_node_id,
                )
                .await?;
            if let Err(problems) = mapping::compile(
                &spec,
                mapping::Schemas {
                    source: source.as_ref(),
                    target: target.as_ref(),
                },
            ) {
                errors.extend(problems);
            }
        }
        if !errors.is_empty() {
            return Err(ServiceError::Invalid(errors));
        }
        let values = EdgeValues {
            name: name.as_deref(),
            source_node_id: &input.source_node_id,
            target_node_id: &input.target_node_id,
            mapping: mapping.as_deref(),
        };
        let mut tx = conn.begin().await?;
        if store == Store::Live {
            unchanged_since(&mut *tx, &scene).await?;
        }
        let written = match id {
            None => {
                let id = Ulid::generate().to_string();
                tx.insert_edge(store, scene_id, &id, &values).await
            }
            Some(id) => tx.update_edge(store, scene_id, id, &values).await,
        };
        let row = written.map_err(|e| match e {
            StoreError::NotFound => ServiceError::NotFound("edge"),
            StoreError::Unique(_) => ServiceError::Conflict(
                "edge already exists".into(),
                vec![format!(
                    "there is already an edge from {} to {}",
                    input.source_node_id, input.target_node_id
                )],
            ),
            e => e.into(),
        })?;
        check_graph(&mut *tx, store, scene_id).await?;
        self.committed(&mut *tx, store, scene_id).await?;
        tx.commit().await?;
        if store == Store::Live {
            self.changed(&scene);
        }
        Ok(row.into())
    }

    /// Tells the director about a committed change to an enabled scene.
    fn changed(&self, scene: &Scene) {
        if scene.enabled {
            self.director.request_reload(&scene.id);
        }
    }
}

/// What the configurator step of saving a node did.
enum Configure {
    /// It ran: its result.
    Ran(Configured),
    /// The settings didn't change: the stored configured values are kept.
    Kept,
    /// A file the settings name isn't uploaded yet: it runs once it is.
    Pending,
    /// A draft's settings it refused: kept, without configured values.
    Refused(Vec<String>),
    /// A remote node, or a plugin without a configurator.
    NotApplicable,
}

pub(super) struct PreparedNode {
    name: Option<String>,
    node_type: String,
    plugin_id: String,
    plugin_version: Option<String>,
    config_json: String,
    /// The configurator's run, if it ran: its files become the node's uploads.
    configured: Option<flwrs_plugin::package::configure::Configured>,
    /// A draft's settings its configurator refused, and why.
    refusal: Option<(Value, Vec<String>)>,
}

impl PreparedNode {
    fn values(&self) -> NodeValues<'_> {
        NodeValues {
            name: self.name.as_deref(),
            node_type: &self.node_type,
            plugin_id: &self.plugin_id,
            plugin_version: self.plugin_version.as_deref(),
            config: &self.config_json,
        }
    }
}

/// A node's inject presets against its plugin: a sink has nothing to inject
/// into (a problem), and set values that don't fit the node's out schema
/// would fail when sent (a warning: they're the user's to fix, and a script's
/// output is only known when it runs).
fn inject_notes(
    node_type: &str,
    config: &NodeConfig,
    rules: &NodeRules,
) -> (Vec<String>, Vec<String>) {
    use crate::modules::inject::{Ctx, Make, build};
    if config.inject.is_empty() {
        return (vec![], vec![]);
    }
    if node_type == "SINK" {
        return (
            vec!["config.inject: a sink has no output to inject into".into()],
            vec![],
        );
    }
    let Ok(schema) = rules.node_schema(Side::Out, &config.launch_args) else {
        return (vec![], vec![]); // reported with the launch args
    };
    let ctx = Ctx {
        scene_id: "",
        node_id: "",
        preset: None,
        count: 0,
        time_ms: 0,
    };
    let warnings = config
        .inject
        .iter()
        .enumerate()
        .filter_map(|(i, preset)| {
            let values = preset.payload.clone()?;
            build(&Make::Values(values), &ctx, schema.as_ref())
                .err()
                .map(|e| {
                    format!(
                        "config.inject[{i}] ({}): its values don't fit the node's out schema: {e}",
                        preset.name
                    )
                })
        })
        .collect();
    (vec![], warnings)
}

/// Checks a node's config against its plugin's manifest and launch-args schema.
fn validate_against_plugin(
    config: &NodeConfig,
    plugin: &Plugin,
    defaults: &SceneDefaults,
) -> Result<Vec<String>, ServiceError> {
    let rules = NodeRules::of(plugin).map_err(ServiceError::Unknown)?;
    Ok(config.validate(&rules.plugin_rules(), defaults))
}

/// A scene's nodes as the group rules read them: (id, config, plugin id).
pub(super) async fn group_entries(
    conn: &mut (impl Ops + ?Sized),
    store: Store,
    scene_id: &str,
) -> Result<Vec<(String, NodeConfig, String)>, ServiceError> {
    conn.list_nodes(store, scene_id)
        .await?
        .into_iter()
        .map(|row| {
            let node = Node::try_from(row)?;
            Ok((node.id, node.config, node.plugin_id))
        })
        .collect()
}

/// Whole-scene rules the DB can't express, checked before commit:
/// - a SINK can't be an edge source, and a SOURCE can't be an edge target;
/// - a node on a cycle can't use the `block` queue policy (it can deadlock).
pub(super) async fn check_graph(
    conn: &mut (impl Ops + ?Sized),
    store: Store,
    scene_id: &str,
) -> Result<(), ServiceError> {
    let nodes: Vec<Node> = conn
        .list_nodes(store, scene_id)
        .await?
        .into_iter()
        .map(Node::try_from)
        .collect::<Result<_, _>>()?;
    let edges = conn.list_edges(store, scene_id).await?;
    let pairs: Vec<(&str, &str)> = edges
        .iter()
        .map(|e| (e.source_node_id.as_str(), e.target_node_id.as_str()))
        .collect();
    let errors = graph_rule_errors(&nodes, &pairs);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(ServiceError::Invalid(errors))
    }
}

/// The rules of [`check_graph`] on a graph at hand: edges as (source,
/// target) node ids.
pub(super) fn graph_rule_errors(nodes: &[Node], pairs: &[(&str, &str)]) -> Vec<String> {
    let type_of = |id: &str| {
        nodes
            .iter()
            .find(|n| n.id == id)
            .map(|n| n.node_type.as_str())
    };
    let mut errors = vec![];
    for (source, target) in pairs {
        if type_of(source) == Some("SINK") {
            errors.push(format!(
                "edge {source} → {target}: node {source} is a SINK, which can't send events"
            ));
        }
        if type_of(target) == Some("SOURCE") {
            errors.push(format!(
                "edge {source} → {target}: node {target} is a SOURCE, which can't receive events"
            ));
        }
    }
    let ids: Vec<&str> = nodes.iter().map(|n| n.id.as_str()).collect();
    let in_cycles = graph::nodes_in_cycles(&ids, pairs);
    for node in nodes {
        if in_cycles.contains(node.id.as_str())
            && node.config.runtime.when_full() == Some(WhenFull::Block)
        {
            errors.push(format!(
                "node {}: it's on a cycle, where queue.when_full \"block\" can deadlock; use \"drop_newest\" or \"drop_oldest\"",
                node.id
            ));
        }
    }
    errors
}

/// What checks compare a scene against: the live facts of the other
/// enabled scenes the check index names, each read once when first needed.
/// The checker shares one across a round.
#[derive(Default)]
pub(crate) struct Enabled {
    listeners: HashMap<String, Vec<(String, String, String)>>,
    declared: HashMap<String, Vec<(String, String, Declared)>>,
}

/// A scene as the live list shows it.
#[derive(Debug)]
pub(crate) struct SceneRow {
    pub scene: Scene,
    pub nodes: usize,
    pub edges: usize,
    /// As last stored (`None`: not checked yet).
    pub check: Option<crate::storage::StoredCheck>,
}

/// A scene's name, and what its stored check says a move would lose.
#[derive(Debug, Clone, Default)]
#[cfg_attr(
    not(feature = "cluster"),
    allow(dead_code, reason = "the cluster page's placements")
)]
pub(crate) struct SceneLabel {
    pub name: String,
    pub mobility: Option<super::mobility::SceneMobility>,
    /// How it runs in a cluster (`defaults.mode`).
    pub mode: crate::modules::slots::SceneMode,
}

/// What [`Service::check`] found.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct SceneCheck {
    /// Why the scene can't be enabled (e.g. a plugin isn't installed, a remote
    /// node has no token). Empty = it can run.
    pub problems: Vec<String>,
    /// Worth knowing, but not blocking (e.g. a different plugin version).
    pub warnings: Vec<String>,
    /// The core count of each local node whose plugin takes one.
    pub threads: BTreeMap<String, NodeThreads>,
    /// The devices each local node claims.
    pub devices: BTreeMap<String, Vec<NodeDevice>>,
    /// What each node's settings reserve (devices too), resolved.
    pub reservations: BTreeMap<String, Vec<Declared>>,
    /// In cluster mode: what moving the scene would lose.
    pub mobility: Option<super::mobility::SceneMobility>,
}

/// Upper bound for a scene's `max_hops` (the DB has the same CHECK). High
/// enough for complex scenes; low enough that a typo can't make a cycle
/// effectively unbounded.
pub(crate) const MAX_HOPS_LIMIT: u32 = 10_000;

/// A scene's own settings, for create and update.
#[derive(Debug, Clone, Default)]
pub(crate) struct SceneInput {
    pub name: String,
    /// `None` = use the server default (`[director] max_hops`).
    pub max_hops: Option<u32>,
    pub defaults: SceneDefaults,
    /// `None` keeps the groups the scene (or draft) has.
    pub groups: Option<Vec<Group>>,
}

impl SceneInput {
    #[cfg(test)]
    pub(crate) fn named(name: &str) -> Self {
        Self {
            name: name.into(),
            ..Default::default()
        }
    }
}

/// Checks a scene's settings; returns every problem.
fn check_scene(input: &SceneInput) -> Result<(String, Option<u32>), ServiceError> {
    let mut problems = vec![];
    let name = match required_name(&input.name) {
        Ok(name) => name,
        Err(ServiceError::Invalid(mut errors)) => {
            problems.append(&mut errors);
            String::new()
        }
        Err(other) => return Err(other),
    };
    if let Some(hops) = input.max_hops
        && !(1..=MAX_HOPS_LIMIT).contains(&hops)
    {
        problems.push(format!("max_hops must be between 1 and {MAX_HOPS_LIMIT}"));
    }
    problems.extend(input.defaults.validate());
    if let Some(groups) = &input.groups {
        problems.extend(scene_groups::settings_problems(groups));
    }
    if problems.is_empty() {
        Ok((name, input.max_hops))
    } else {
        Err(ServiceError::Invalid(problems))
    }
}

fn required_name(name: &str) -> Result<String, ServiceError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(ServiceError::Invalid(vec!["name is empty".into()]));
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(ServiceError::Invalid(vec![format!(
            "name is longer than {MAX_NAME_CHARS} characters"
        )]));
    }
    Ok(name.to_string())
}

fn optional_name(name: Option<String>, errors: &mut Vec<String>) -> Option<String> {
    let name = name.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
    if name
        .as_ref()
        .is_some_and(|n| n.chars().count() > MAX_NAME_CHARS)
    {
        errors.push(format!("name is longer than {MAX_NAME_CHARS} characters"));
    }
    name
}

/// Whether two listen addresses (`host:port`) can't both be bound: the same
/// port (not 0) on the same address, or on a wildcard one (`0.0.0.0`, `::`).
/// Addresses that aren't IP:port (host names) clash when they're equal.
fn listen_clash(a: &str, b: &str) -> bool {
    match (
        a.parse::<std::net::SocketAddr>(),
        b.parse::<std::net::SocketAddr>(),
    ) {
        (Ok(a), Ok(b)) => {
            a.port() != 0
                && a.port() == b.port()
                && (a.ip() == b.ip() || a.ip().is_unspecified() || b.ip().is_unspecified())
        }
        _ => a == b,
    }
}

/// Why a local node of a plugin with targets (`manifest`) couldn't run:
/// on a single server (or before the cluster was read), when this machine
/// meets none of them; in a cluster, when no live instance does.
fn runnable_problem(
    manifest: &crate::modules::plugin::manifest::Manifest,
    here: &flwrs_plugin::package::Capabilities,
    placement: Option<crate::modules::cluster::Placement>,
) -> Option<String> {
    use crate::modules::capabilities::fit_on;
    let id = &manifest.id;
    let Some(placement) = placement.filter(|p| !p.members.is_empty()) else {
        return fit_on(manifest, here)
            .err()
            .map(|no| format!("this server can't run plugin {id}: {no}"));
    };
    if placement
        .members
        .iter()
        .any(|(_, caps)| fit_on(manifest, caps).is_ok())
    {
        return None;
    }
    let why = fit_on(manifest, here)
        .err()
        .map(|no| format!(" (this one: {no})"))
        .unwrap_or_default();
    Some(format!(
        "no live instance of the cluster can run plugin {id}{why}"
    ))
}

/// What a write refused by [`unchanged_since`] answers.
pub(crate) const CHANGED_ELSEWHERE: &str = "the scene changed while this change was being prepared (another request, or another instance of the cluster): try again";

/// Refuses a write prepared from reads of `scene` made before its
/// transaction when the scene has changed since (its revision, or whether
/// it's enabled). On one server the service's lock already keeps writers
/// apart; in a cluster another instance may have committed meanwhile. Called
/// first in the write transaction, whose lock every instance's writers take
/// (`BEGIN IMMEDIATE`, the Postgres / MySQL write lock), so the comparison
/// is exact.
pub(super) async fn unchanged_since(
    tx: &mut (impl Ops + ?Sized),
    scene: &Scene,
) -> Result<(), ServiceError> {
    let now = tx.get_scene(&scene.id).await.map_err(not_found("scene"))?;
    if now.revision != scene.revision || now.enabled != scene.enabled {
        return Err(ServiceError::Conflict(CHANGED_ELSEWHERE.into(), vec![]));
    }
    Ok(())
}

/// Where the scene can't run: on a single server, the required labels this
/// server hasn't (its plugins are checked per node); in a cluster, when no
/// live instance meets every need at once.
static NO_FEATURES: BTreeSet<String> = BTreeSet::new();

fn placement_problem(
    needs: &Needs,
    here: &flwrs_plugin::package::Capabilities,
    placement: Option<&crate::modules::cluster::Placement>,
) -> Option<String> {
    match placement.filter(|p| !p.members.is_empty()) {
        Some(placement) => nowhere(
            needs,
            placement.members.iter().map(|(id, caps)| {
                let features = placement.features.get(id).unwrap_or(&NO_FEATURES);
                (id.as_str(), caps, Some(features))
            }),
        ),
        None => {
            let unmet: Vec<String> = needs
                .selectors
                .iter()
                .filter(|s| s.required)
                .filter(|s| !s.labels.iter().all(|(k, v)| here.labels.get(k) == Some(v)))
                .map(|s| {
                    let labels: Vec<String> =
                        s.labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
                    format!("{} (group {})", labels.join(", "), s.group)
                })
                .collect();
            (!unmet.is_empty()).then(|| {
                format!(
                    "this server hasn't the labels the scene requires: {} ([capabilities] labels)",
                    unmet.join("; ")
                )
            })
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::modules::director::handle::DirectorCommand;
    use crate::modules::plugin::service::tests::{
        Fixture as PluginFixture, fixture as plugin_fixture,
    };
    use serde_json::json;
    use tokio::sync::mpsc;

    /// A write prepared before another one committed (in a cluster: on
    /// another instance) is refused, not applied over it.
    #[tokio::test]
    async fn writes_prepared_on_a_stale_scene_are_refused() {
        let f = fixture().await;
        let scene = f.scene().await;
        let mut conn = f.service.conn().await.unwrap();
        let mut tx = conn.begin().await.unwrap();
        unchanged_since(&mut *tx, &scene).await.unwrap();
        // Committed elsewhere meanwhile.
        tx.bump_revision(&scene.id).await.unwrap();
        let err = unchanged_since(&mut *tx, &scene).await.unwrap_err();
        assert!(
            matches!(&err, ServiceError::Conflict(m, _) if m == CHANGED_ELSEWHERE),
            "{err:?}"
        );
        tx.commit().await.unwrap();
        drop(conn);
        // The service's own writes, which read again, go through.
        let renamed = f
            .service
            .update_scene(&scene.id, &SceneInput::named("renamed"))
            .await
            .unwrap();
        assert_eq!(renamed.revision, scene.revision + 2);
    }

    pub(crate) struct Fixture {
        /// Keeps the temp dir and the plugin registry alive for the test.
        #[allow(dead_code)]
        pub plugins: PluginFixture,
        pub service: &'static Service,
        pub director: tokio::sync::Mutex<mpsc::Receiver<DirectorCommand>>,
    }

    pub(crate) async fn fixture() -> Fixture {
        fixture_with(|_| {}).await
    }

    /// A fixture with the plugin registry's settings adjusted.
    pub(crate) async fn fixture_with(
        config: impl FnOnce(&mut crate::modules::plugin::config::PluginsConfig),
    ) -> Fixture {
        let plugins = plugin_fixture(config).await;
        // test-sink: a SINK with a launch-args schema (timeout: integer >= 1)
        plugins
            .service
            .install(&plugins.upload("test-sink", "1.0.0"))
            .await
            .unwrap();
        install_other_types(&plugins).await;
        let (director, rx) = DirectorHandle::channel();
        let files = NodeFiles {
            nodes_dir: plugins.dir.path().join("nodes"),
            files_dir: plugins.dir.path().join("files"),
            max_upload_bytes: 64 * 1024,
            max_import_bytes: 1024 * 1024,
            max_import_entries: 100,
        };
        let service: &'static Service = Box::leak(Box::new(Service::new(
            plugins.service.db(),
            plugins.service,
            director,
            files,
        )));
        Fixture {
            plugins,
            service,
            director: tokio::sync::Mutex::new(rx),
        }
    }

    #[test]
    fn in_a_cluster_some_live_instance_must_run_it() {
        use crate::modules::cluster::Placement;
        use flwrs_plugin::package::Capabilities;
        let manifest: crate::modules::plugin::manifest::Manifest = serde_json::from_value(json!({
            "manifest_version": 3, "id": "gpu", "name": "G", "version": "1.0.0", "type": "SOURCE",
            "executable": "run", "payload_schemas": {"out": "o.json"},
            "targets": [{"key": "cuda", "dir": "t", "requires": {"accelerators": {"cuda": "12"}}}]
        }))
        .unwrap();
        let plain = Capabilities::of_platform("linux", "x86_64");
        let mut gpu = plain.clone();
        gpu.accelerators.insert("cuda".into(), "12.4".into());
        let placement = |members: &[(&str, &Capabilities)]| {
            Some(Placement {
                members: members
                    .iter()
                    .map(|(id, caps)| (id.to_string(), (*caps).clone()))
                    .collect(),
                features: Default::default(),
            })
        };
        // Another instance could: fine, whatever this one (or the assigner) is.
        assert_eq!(
            runnable_problem(&manifest, &plain, placement(&[("a", &plain), ("b", &gpu)])),
            None
        );
        // Nobody can.
        let p = runnable_problem(&manifest, &plain, placement(&[("a", &plain)])).unwrap();
        assert!(
            p.starts_with("no live instance") && p.contains("this one"),
            "{p}"
        );
        // Not read yet / a single server: this machine.
        assert!(runnable_problem(&manifest, &gpu, None).is_none());
        assert!(
            runnable_problem(&manifest, &plain, placement(&[]))
                .unwrap()
                .starts_with("this server can't run")
        );
    }

    #[tokio::test]
    async fn a_plugin_with_no_target_here_is_a_problem() {
        let f = fixture().await;
        let db = f.plugins.service.db().raw();
        for (id, os) in [("far", "otheros"), ("near", "testos")] {
            let manifest = format!(
                r#"{{"manifest_version":3,"id":"{id}","name":"T","version":"1.0.0","type":"SOURCE","executable":"run","payload_schemas":{{"out":"o.json"}},"targets":[{{"key":"only","dir":"t","requires":{{"os":"{os}"}}}}]}}"#
            );
            db.execute(
                "INSERT INTO plugins (id, name, version, \"type\", manifest, install_path, archive_sha256) VALUES (?1, ?1, '1.0.0', 'SOURCE', ?2, '/nonexistent', 'x')",
                flwrs_core::sqlite::args![id, manifest],
            )
            .await
            .unwrap();
        }
        let s = f.scene().await;
        // Nodes can be set up; the check says it can't run here.
        let far = f.node(&s.id, "far", json!({})).await;
        f.node(&s.id, "near", json!({})).await;
        let check = f.service.check(&s.id).await.unwrap();
        let unrunnable: Vec<_> = check
            .problems
            .iter()
            .filter(|p| p.contains("can't run plugin"))
            .collect();
        assert_eq!(unrunnable.len(), 1, "{check:?}");
        assert!(
            unrunnable[0].starts_with(&format!("node {}", far.id))
                && unrunnable[0].contains("os otheros"),
            "{unrunnable:?}"
        );
        assert!(f.service.set_enabled(&s.id, true).await.is_err());
        // A remote node of it is fine.
        db.execute(
            "UPDATE scene_nodes SET config = ?1 WHERE id = ?2",
            flwrs_core::sqlite::args![
                r#"{"launch":"remote","token":"a-long-enough-token"}"#,
                &far.id
            ],
        )
        .await
        .unwrap();
        let check = f.service.check(&s.id).await.unwrap();
        assert!(
            !check
                .problems
                .iter()
                .any(|p| p.contains("can't run plugin")),
            "{check:?}"
        );
    }

    /// Registers a SOURCE (`test-source`), a TRANSFORM (`test-transform`) and
    /// a manifest v2 TRANSFORM (`test-script`: payload schemas from its
    /// launch args, a Lua code field, secrets) straight in the DB; their
    /// files aren't needed for config-time tests.
    async fn install_other_types(plugins: &PluginFixture) {
        let db = plugins.service.db().raw();
        db.execute(
        "INSERT INTO plugins (id, name, version, \"type\", manifest, launch_args_schema, out_schema, install_path, archive_sha256) VALUES ('test-script', 'Script', '1.0.0', 'TRANSFORM', ?1, ?2, ?3, '/nonexistent/test-script', 'x')",
        flwrs_core::sqlite::args![r#"{"manifest_version":2,"id":"test-script","name":"Script","version":"1.0.0","type":"TRANSFORM","executable":"run","launch_args_schema":"l.json","payload_schemas":{"in":{"from_launch_args":"/schemas/in"},"out":{"from_launch_args":"/schemas/out","default":"o.json"}}}"#, r#"{"type":"object","additionalProperties":false,"properties":{
                "schemas":{"type":"object","properties":{"in":{"type":"object"},"out":{"type":"object"}}},
                "script":{"type":"string","x-flwrs-launch":{"via":"file"},"x-flwrs-code":{"language":"lua","params":["payload","meta"]}},
                "api_key":{"type":"string","writeOnly":true,"x-flwrs-launch":{"via":"env"}},
                "model":{"type":"string","x-flwrs-launch":{"via":"file","source":"upload"}},
                "key":{"type":"string","writeOnly":true,"x-flwrs-launch":{"via":"file","source":"upload"}}}}"#, r#"{"fields":[{"key":"text","type":"STRING"}]}"#],
    )
    .await
    .unwrap();
        for (id, t, manifest) in [
            (
                "test-source",
                "SOURCE",
                r#"{"manifest_version":1,"id":"test-source","name":"S","version":"1.0.0","type":"SOURCE","executable":"run","payload_schemas":{"out":"o.json"}}"#,
            ),
            (
                "test-transform",
                "TRANSFORM",
                r#"{"manifest_version":1,"id":"test-transform","name":"T","version":"1.0.0","type":"TRANSFORM","executable":"run","payload_schemas":{"in":"i.json","out":"o.json"}}"#,
            ),
        ] {
            db.execute(
        "INSERT INTO plugins (id, name, version, \"type\", manifest, install_path, archive_sha256) VALUES (?1, ?1, '1.0.0', ?2, ?3, ?4, 'x')",
        flwrs_core::sqlite::args![id, t, manifest, format!("/nonexistent/{id}")],
    )
    .await
    .unwrap();
        }
    }

    impl Fixture {
        pub(crate) async fn scene(&self) -> Scene {
            self.service
                .create_scene(&SceneInput::named("scene"))
                .await
                .unwrap()
        }

        pub(crate) async fn node(&self, scene: &str, plugin: &str, config: Value) -> Node {
            self.service
                .create_node(scene, node_input(plugin, config))
                .await
                .unwrap()
        }

        pub(crate) async fn edge(
            &self,
            scene: &str,
            from: &str,
            to: &str,
        ) -> Result<Edge, ServiceError> {
            self.service
                .create_edge(scene, edge_input(from, to, Value::Null))
                .await
        }

        /// Commands the director received so far.
        pub(crate) async fn commands(&self) -> Vec<String> {
            let mut rx = self.director.lock().await;
            let mut out = vec![];
            while let Ok(cmd) = rx.try_recv() {
                out.push(match cmd {
                    DirectorCommand::Reload { scene_id, .. } => format!("reload {scene_id}"),
                    DirectorCommand::Stop { scene_id, .. } => format!("stop {scene_id}"),
                    DirectorCommand::Status { scene_id, .. } => format!("status {scene_id}"),
                    DirectorCommand::Purge {
                        scene_id, node_id, ..
                    } => format!("purge {scene_id} {}", node_id.unwrap_or_default()),
                    DirectorCommand::Inject {
                        scene_id, node_id, ..
                    } => format!("inject {scene_id} {node_id}"),
                    DirectorCommand::Overview { .. } => "overview".to_string(),
                    DirectorCommand::Snapshot { .. } => "snapshot".to_string(),
                    DirectorCommand::Ping { .. } => "ping".to_string(),
                });
            }
            out
        }
    }

    pub(crate) fn node_input(plugin: &str, config: Value) -> NodeInput {
        NodeInput {
            name: None,
            plugin_id: plugin.into(),
            node_type: None,
            config,
            position: None,
        }
    }

    pub(crate) fn edge_input(from: &str, to: &str, mapping: Value) -> EdgeInput {
        EdgeInput {
            name: None,
            source_node_id: from.into(),
            target_node_id: to.into(),
            mapping,
        }
    }

    fn invalid(e: ServiceError) -> Vec<String> {
        match e {
            ServiceError::Invalid(errors) => errors,
            other => panic!("expected Invalid, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn node_type_comes_from_the_plugin() {
        let f = fixture().await;
        let s = f.scene().await;
        let node = f
            .node(&s.id, "test-sink", json!({"launch_args": {"timeout": 5}}))
            .await;
        assert_eq!(node.node_type, "SINK");
        assert_eq!(node.config.launch_args, json!({"timeout": 5}));

        let mut input = node_input("test-sink", Value::Null);
        input.node_type = Some("SOURCE".into());
        let errors = invalid(f.service.create_node(&s.id, input).await.unwrap_err());
        assert!(
            errors[0].contains("doesn't match plugin test-sink, which is a SINK"),
            "{errors:?}"
        );
    }

    #[tokio::test]
    async fn inject_presets_are_checked() {
        let f = fixture().await;
        let s = f.scene().await;
        // Not on a sink.
        let preset = json!({"inject": [{"name": "p", "payload": {}}]});
        let errors = invalid(
            f.service
                .create_node(&s.id, node_input("test-sink", preset.clone()))
                .await
                .unwrap_err(),
        );
        assert!(
            errors.iter().any(|e| e.contains("config.inject: a sink")),
            "{errors:?}"
        );
        // Their own rules, on save.
        let errors = invalid(
            f.service
                .create_node(
                    &s.id,
                    node_input("test-source", json!({"inject": [{"name": "p"}]})),
                )
                .await
                .unwrap_err(),
        );
        assert!(
            errors[0].contains("config.inject[0]: give either"),
            "{errors:?}"
        );
        // Values that don't fit the out schema: saved, with a warning.
        // (test-script's out schema: `text`, a string.)
        let text = json!({"fields": [{"key": "text", "type": "STRING"}]});
        f.node(
            &s.id,
            "test-script",
            json!({
                "launch_args": {"schemas": {"in": text}},
                "inject": [
                    {"name": "fine", "payload": {"text": "x"}},
                    {"name": "odd", "payload": {"definitely_not_a_field": 1}},
                ],
            }),
        )
        .await;
        let check = f.service.check(&s.id).await.unwrap();
        // (test-script is registered without files.)
        assert!(
            check
                .problems
                .iter()
                .all(|p| p.contains("files are missing")),
            "{:?}",
            check.problems
        );
        assert!(
            check
                .warnings
                .iter()
                .any(|w| w.contains("config.inject[1] (odd): its values don't fit")),
            "{:?}",
            check.warnings
        );
        assert!(!check.warnings.iter().any(|w| w.contains("(fine)")));
    }

    #[tokio::test]
    async fn node_validation_reports_every_problem() {
        let f = fixture().await;
        let s = f.scene().await;
        let errors = invalid(
            f.service
                .create_node(&s.id, node_input("nope", json!({"launch": "remote"})))
                .await
                .unwrap_err(),
        );
        assert!(
            errors
                .iter()
                .any(|e| e.contains("isn't a registered plugin")),
            "{errors:?}"
        );

        let errors = invalid(
            f.service
                .create_node(
                    &s.id,
                    node_input(
                        "test-sink",
                        json!({"launch_args": {"timeout": 0, "host": "evil"}, "runtime": {"kill_grace_ms": 0}}),
                    ),
                )
                .await
                .unwrap_err(),
        );
        for fragment in [
            "launch_args/timeout",
            "--host is set by the hub",
            "kill_grace_ms must be at least 1",
        ] {
            assert!(
                errors.iter().any(|e| e.contains(fragment)),
                "missing {fragment:?}: {errors:?}"
            );
        }
        assert!(matches!(
            f.service
                .create_node("missing-scene", node_input("test-sink", Value::Null))
                .await
                .unwrap_err(),
            ServiceError::NotFound("scene")
        ));
    }

    #[cfg(feature = "remote")]
    #[tokio::test]
    async fn a_remote_definitions_nodes_must_be_remote() {
        let f = fixture().await;
        let def: crate::modules::plugin::definition::Definition = serde_json::from_value(json!({
            "manifest": {"manifest_version": 2, "id": "far", "name": "Far", "version": "1.0.0",
                         "type": "SINK", "launch": "remote", "payload_schemas": {"in": "in.json"}},
            "files": {"in.json": {"json": {"fields": [{"key": "a", "type": "STRING"}]}}}
        }))
        .unwrap();
        f.plugins.service.register_definition(&def).await.unwrap();
        let s = f.scene().await;
        let errors = invalid(
            f.service
                .create_node(&s.id, node_input("far", json!({})))
                .await
                .unwrap_err(),
        );
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].starts_with("config.launch: plugin far is a remote plugin definition"));
        let remote = f
            .node(
                &s.id,
                "far",
                json!({"launch": "remote", "token": "a-long-enough-token"}),
            )
            .await;
        assert_eq!(remote.node_type, "SINK");
        // One made local behind the service's back (an import, an old row): the check lists it.
        let db = f.plugins.service.db().raw();
        db.execute(
            "UPDATE scene_nodes SET config = '{}' WHERE id = ?1",
            flwrs_core::sqlite::args![&remote.id],
        )
        .await
        .unwrap();
        let check = f.service.check(&s.id).await.unwrap();
        assert!(
            check
                .problems
                .iter()
                .any(|p| p.contains("remote plugin definition")),
            "{check:?}"
        );
    }

    #[cfg(not(feature = "remote"))]
    #[tokio::test]
    async fn remote_nodes_need_the_remote_feature() {
        let f = fixture().await;
        let scene = f.scene().await;
        let err = f
            .service
            .create_node(
                &scene.id,
                node_input(
                    "test-sink",
                    json!({"launch": "remote", "token": "a-long-enough-token"}),
                ),
            )
            .await
            .unwrap_err();
        let ServiceError::Invalid(problems) = err else {
            panic!("expected Invalid, got {err:?}");
        };
        assert!(
            problems
                .iter()
                .any(|p| p.contains("built without the remote feature")),
            "{problems:?}"
        );
    }

    #[cfg(feature = "remote")] // creates remote nodes
    #[tokio::test]
    async fn remote_token_is_kept_on_update_and_never_lost() {
        let f = fixture().await;
        let s = f.scene().await;
        let token = "a-long-enough-shared-secret";
        let node = f
            .node(
                &s.id,
                "test-sink",
                json!({"launch": "remote", "token": token}),
            )
            .await;
        assert_eq!(node.config.token.as_deref(), Some(token));
        // update without the token keeps it
        let mut input = node_input("test-sink", json!({"launch": "remote"}));
        input.name = Some("renamed".into());
        let updated = f.service.update_node(&s.id, &node.id, input).await.unwrap();
        assert_eq!(updated.config.token.as_deref(), Some(token));
        assert_eq!(updated.name.as_deref(), Some("renamed"));
        // switching to local requires dropping the token, which the request does by omitting it
        let local = f
            .service
            .update_node(&s.id, &node.id, node_input("test-sink", json!({})))
            .await
            .unwrap();
        assert_eq!(local.config.token, None);
    }

    #[tokio::test]
    async fn edge_direction_rules() {
        let f = fixture().await;
        let s = f.scene().await;
        let src = f.node(&s.id, "test-source", Value::Null).await;
        let tr = f.node(&s.id, "test-transform", Value::Null).await;
        let sink = f.node(&s.id, "test-sink", Value::Null).await;
        f.edge(&s.id, &src.id, &tr.id).await.unwrap();
        f.edge(&s.id, &tr.id, &sink.id).await.unwrap();
        f.edge(&s.id, &src.id, &sink.id).await.unwrap();

        let errors = invalid(f.edge(&s.id, &sink.id, &tr.id).await.unwrap_err());
        assert!(
            errors[0].contains("is a SINK, which can't send events"),
            "{errors:?}"
        );
        let errors = invalid(f.edge(&s.id, &tr.id, &src.id).await.unwrap_err());
        assert!(
            errors[0].contains("is a SOURCE, which can't receive events"),
            "{errors:?}"
        );
        assert_eq!(
            f.service.list_edges(&s.id).await.unwrap().len(),
            3,
            "rejected edges weren't committed"
        );
    }

    #[tokio::test]
    async fn edges_need_nodes_of_the_same_scene_and_are_unique() {
        let f = fixture().await;
        let s1 = f.scene().await;
        let s2 = f.scene().await;
        let a = f.node(&s1.id, "test-source", Value::Null).await;
        let b = f.node(&s1.id, "test-sink", Value::Null).await;
        let other = f.node(&s2.id, "test-sink", Value::Null).await;
        let errors = invalid(f.edge(&s1.id, &a.id, &other.id).await.unwrap_err());
        assert!(
            errors[0].contains("isn't a node of this scene"),
            "{errors:?}"
        );
        f.edge(&s1.id, &a.id, &b.id).await.unwrap();
        assert!(matches!(
            f.edge(&s1.id, &a.id, &b.id).await.unwrap_err(),
            ServiceError::Conflict(..)
        ));
    }

    #[tokio::test]
    async fn mapping_is_validated_and_stored() {
        let f = fixture().await;
        let s = f.scene().await;
        let a = f.node(&s.id, "test-source", Value::Null).await;
        let b = f.node(&s.id, "test-sink", Value::Null).await;
        let bad = json!({"rules": [{"target": "x"}]});
        let errors = invalid(
            f.service
                .create_edge(&s.id, edge_input(&a.id, &b.id, bad))
                .await
                .unwrap_err(),
        );
        assert!(errors[0].contains("exactly one of"), "{errors:?}");
        let good = json!({"rules": [{"target": "url", "value": "http://example.com"}]});
        let edge = f
            .service
            .create_edge(&s.id, edge_input(&a.id, &b.id, good.clone()))
            .await
            .unwrap();
        assert_eq!(edge.mapping, Some(good));
    }

    #[tokio::test]
    async fn block_policy_rejected_on_cycles() {
        let f = fixture().await;
        let s = f.scene().await;
        let t1 = f
            .node(
                &s.id,
                "test-transform",
                json!({"runtime": {"queue": {"when_full": "block"}}}),
            )
            .await;
        let t2 = f.node(&s.id, "test-transform", Value::Null).await;
        f.edge(&s.id, &t1.id, &t2.id).await.unwrap();
        // closing the cycle puts t1 (explicit block) on it
        let errors = invalid(f.edge(&s.id, &t2.id, &t1.id).await.unwrap_err());
        assert!(errors[0].contains("on a cycle"), "{errors:?}");
        // with a drop policy the cycle is fine
        f.service
            .update_node(
                &s.id,
                &t1.id,
                node_input(
                    "test-transform",
                    json!({"runtime": {"queue": {"when_full": "drop_newest"}}}),
                ),
            )
            .await
            .unwrap();
        f.edge(&s.id, &t2.id, &t1.id).await.unwrap();
        // and switching back to block on a node that's now on the cycle is rejected
        let errors = invalid(
            f.service
                .update_node(
                    &s.id,
                    &t2.id,
                    node_input(
                        "test-transform",
                        json!({"runtime": {"queue": {"when_full": "block"}}}),
                    ),
                )
                .await
                .unwrap_err(),
        );
        assert!(errors[0].contains("on a cycle"), "{errors:?}");
        // self-loops count too
        let t3 = f
            .node(
                &s.id,
                "test-transform",
                json!({"runtime": {"queue": {"when_full": "block"}}}),
            )
            .await;
        assert!(f.edge(&s.id, &t3.id, &t3.id).await.is_err());
    }

    #[tokio::test]
    async fn changing_a_nodes_plugin_rechecks_its_edges() {
        let f = fixture().await;
        let s = f.scene().await;
        let src = f.node(&s.id, "test-source", Value::Null).await;
        let tr = f.node(&s.id, "test-transform", Value::Null).await;
        let sink = f.node(&s.id, "test-sink", Value::Null).await;
        f.edge(&s.id, &src.id, &tr.id).await.unwrap();
        f.edge(&s.id, &tr.id, &sink.id).await.unwrap();
        // the transform can't become a sink: it still has an outgoing edge
        let errors = invalid(
            f.service
                .update_node(&s.id, &tr.id, node_input("test-sink", Value::Null))
                .await
                .unwrap_err(),
        );
        assert!(
            errors[0].contains("is a SINK, which can't send events"),
            "{errors:?}"
        );
        assert_eq!(
            f.service.get_node(&s.id, &tr.id).await.unwrap().node_type,
            "TRANSFORM",
            "rolled back"
        );
    }

    #[tokio::test]
    async fn deleting_a_node_removes_its_edges() {
        let f = fixture().await;
        let s = f.scene().await;
        let a = f.node(&s.id, "test-source", Value::Null).await;
        let b = f.node(&s.id, "test-sink", Value::Null).await;
        f.edge(&s.id, &a.id, &b.id).await.unwrap();
        f.service.delete_node(&s.id, &b.id).await.unwrap();
        assert!(f.service.list_edges(&s.id).await.unwrap().is_empty());
        assert!(matches!(
            f.service.delete_node(&s.id, &b.id).await.unwrap_err(),
            ServiceError::NotFound("node")
        ));
    }

    #[tokio::test]
    async fn director_is_told_about_enabled_scenes_only() {
        let f = fixture().await;
        let s = f.scene().await;
        let sink = f.node(&s.id, "test-sink", Value::Null).await;
        assert!(f.commands().await.is_empty(), "disabled scene: no commands");

        let enabled = f.service.set_enabled(&s.id, true).await.unwrap();
        assert!(enabled.enabled);
        assert_eq!(f.commands().await, [format!("reload {}", s.id)]);
        f.service.set_enabled(&s.id, true).await.unwrap();
        assert!(f.commands().await.is_empty(), "enabling twice is a no-op");

        f.service
            .update_node(
                &s.id,
                &sink.id,
                node_input("test-sink", json!({"launch_args": {"timeout": 9}})),
            )
            .await
            .unwrap();
        f.service
            .update_scene(&s.id, &SceneInput::named("renamed"))
            .await
            .unwrap();
        assert_eq!(
            f.commands().await,
            [format!("reload {}", s.id)],
            "graph change reloads, rename doesn't"
        );
        let with_limit = SceneInput {
            name: "renamed".into(),
            max_hops: Some(100),
            ..Default::default()
        };
        let scene = f.service.update_scene(&s.id, &with_limit).await.unwrap();
        assert_eq!(scene.max_hops, Some(100));
        f.service.update_scene(&s.id, &with_limit).await.unwrap();
        assert_eq!(
            f.commands().await,
            [format!("reload {}", s.id)],
            "a new hop limit reloads; the same one again doesn't"
        );

        f.service.set_enabled(&s.id, false).await.unwrap();
        assert_eq!(f.commands().await, [format!("stop {}", s.id)]);

        f.service.set_enabled(&s.id, true).await.unwrap();
        f.commands().await;
        f.service.delete_scene(&s.id).await.unwrap();
        // A reload of a deleted scene stops it and removes its files.
        assert_eq!(f.commands().await, [format!("reload {}", s.id)]);
        // A disabled one too: its node folders and durable spool files go.
        let s2 = f.scene().await;
        f.service.delete_scene(&s2.id).await.unwrap();
        assert_eq!(f.commands().await, [format!("reload {}", s2.id)]);
    }

    #[tokio::test]
    async fn scene_settings_are_validated() {
        let f = fixture().await;
        let bad = SceneInput {
            name: " ".into(),
            max_hops: Some(0),
            ..Default::default()
        };
        assert_eq!(
            invalid(f.service.create_scene(&bad).await.unwrap_err()),
            ["name is empty", "max_hops must be between 1 and 10000"]
        );
        let too_high = SceneInput {
            name: "x".into(),
            max_hops: Some(MAX_HOPS_LIMIT + 1),
            ..Default::default()
        };
        assert!(f.service.create_scene(&too_high).await.is_err());
        let ok = SceneInput {
            name: "x".into(),
            max_hops: Some(MAX_HOPS_LIMIT),
            ..Default::default()
        };
        let scene = f.service.create_scene(&ok).await.unwrap();
        assert_eq!(scene.max_hops, Some(MAX_HOPS_LIMIT));
        // Back to the server default.
        let scene = f
            .service
            .update_scene(&scene.id, &SceneInput::named("x"))
            .await
            .unwrap();
        assert_eq!(scene.max_hops, None);
    }

    #[test]
    fn listen_clashes() {
        assert!(listen_clash("127.0.0.1:8080", "127.0.0.1:8080"));
        assert!(listen_clash("0.0.0.0:8080", "127.0.0.1:8080"));
        assert!(listen_clash("[::]:8080", "127.0.0.1:8080"));
        assert!(!listen_clash("127.0.0.1:8080", "127.0.0.2:8080"));
        assert!(!listen_clash("127.0.0.1:8080", "127.0.0.1:8081"));
        assert!(!listen_clash("127.0.0.1:0", "127.0.0.1:0"));
        assert!(listen_clash("host:1", "host:1") && !listen_clash("host:1", "other:1"));
    }

    #[tokio::test]
    async fn partition_keys_are_checked() {
        let f = fixture().await;
        let scene = f.scene().await;
        let keyed = |key: &[&str]| {
            json!({
                "launch": "local",
                "partition": {"key": key},
                "launch_args": {"schemas": {"in": {"fields": [{"key": "text", "type": "STRING"}]}}},
            })
        };
        f.node(&scene.id, "test-script", keyed(&["text"])).await;
        let check = f.service.check(&scene.id).await.unwrap();
        assert!(
            check
                .warnings
                .iter()
                .any(|w| w.contains("the scene isn't partitioned")),
            "{check:?}"
        );
        // A malformed path is refused when saved.
        let refused = f
            .service
            .create_node(&scene.id, node_input("test-script", keyed(&["a..b"])))
            .await;
        assert!(
            matches!(&refused, Err(ServiceError::Invalid(d)) if d.iter().any(|d| d.contains("partition.key[0]"))),
            "{refused:?}"
        );
        let input = SceneInput {
            name: scene.name.clone(),
            defaults: crate::modules::node_config::SceneDefaults {
                partitioning: Some(serde_json::from_value(json!({"slots": 8})).unwrap()),
                ..Default::default()
            },
            ..Default::default()
        };
        f.service.update_scene(&scene.id, &input).await.unwrap();
        f.node(&scene.id, "test-script", keyed(&["nope"])).await;
        f.node(
            &scene.id,
            "test-sink",
            json!({"launch": "local", "partition": {"key": ["text"]}}),
        )
        .await;
        let check = f.service.check(&scene.id).await.unwrap();
        let about_keys: Vec<&String> = check
            .problems
            .iter()
            .filter(|p| p.contains("config.partition"))
            .collect();
        assert_eq!(about_keys.len(), 2, "{check:?}");
        assert!(
            about_keys
                .iter()
                .any(|p| p.contains("not in its output's schema"))
        );
        assert!(
            about_keys
                .iter()
                .any(|p| p.contains("a sink produces no events"))
        );
        assert!(
            !check
                .warnings
                .iter()
                .any(|w| w.contains("isn't partitioned"))
        );
    }

    #[cfg(feature = "remote")]
    #[tokio::test]
    async fn remote_nodes_may_be_on_several_hosts() {
        let f = fixture().await;
        let scene = f.scene().await;
        let input = SceneInput {
            name: scene.name.clone(),
            defaults: crate::modules::node_config::SceneDefaults {
                partitioning: Some(
                    serde_json::from_value(json!({"slots": 8, "hosts": {"min": 1, "max": 2}}))
                        .unwrap(),
                ),
                ..Default::default()
            },
            ..Default::default()
        };
        f.service.update_scene(&scene.id, &input).await.unwrap();
        let remote = |id: &str| json!({"launch": "remote", "remote_id": id, "token": "0123456789abcdef0123"});
        f.node(&scene.id, "test-sink", remote("sink")).await;
        f.node(&scene.id, "test-source", remote("source")).await;
        let check = f.service.check(&scene.id).await.unwrap();
        // (The fixture's plugins have no files.)
        let problems = check.problems.iter();
        let ours: Vec<_> = problems
            .filter(|p| !p.contains("files are missing"))
            .collect();
        assert!(ours.is_empty(), "{ours:?}");
        // The source runs on one host: nothing to share.
        assert!(
            !check.warnings.iter().any(|w| w.contains("a remote source")),
            "{check:?}"
        );
    }

    #[tokio::test]
    async fn cool_scenes_are_checked() {
        let f = fixture().await;
        let scene = f.scene().await;
        f.node(
            &scene.id,
            "test-sink",
            json!({"launch": "local", "replicas": {"min": 2}}),
        )
        .await;
        // Hot: replicas mean nothing.
        let check = f.service.check(&scene.id).await.unwrap();
        assert!(
            check
                .warnings
                .iter()
                .any(|w| w.contains("config.replicas and config.delivery")),
            "{check:?}"
        );
        let input = SceneInput {
            name: scene.name.clone(),
            defaults: crate::modules::node_config::SceneDefaults {
                mode: Some(crate::modules::slots::SceneMode::Cool),
                replicas: Some(crate::modules::cool::Replicas {
                    min: 3,
                    max: None,
                    target_backlog: None,
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        f.service.update_scene(&scene.id, &input).await.unwrap();
        f.node(&scene.id, "test-source", json!({"launch": "local"}))
            .await;
        f.node(
            &scene.id,
            "test-sink",
            json!({"launch": "local", "partition": {"run": "every_host"}}),
        )
        .await;
        let check = f.service.check(&scene.id).await.unwrap();
        // A single server runs it whole.
        assert!(
            check
                .warnings
                .iter()
                .any(|w| w.contains("defaults.mode: cool takes effect")),
            "{check:?}"
        );
        // Three replicas of a source that can't share its input (the
        // scene's default), and a partition setting.
        assert!(
            check
                .problems
                .iter()
                .any(|p| p.contains("config.replicas: 3") && p.contains("same events")),
            "{check:?}"
        );
        assert!(
            !check
                .problems
                .iter()
                .any(|p| p.contains("config.partition")),
            "a key is allowed: {check:?}"
        );
        assert!(
            check
                .warnings
                .iter()
                .any(|w| w.contains("config.partition.run: a cool scene's nodes")),
            "{check:?}"
        );
        // Partitioning a cool scene is refused.
        let refused = f
            .service
            .update_scene(
                &scene.id,
                &SceneInput {
                    defaults: crate::modules::node_config::SceneDefaults {
                        partitioning: Some(serde_json::from_value(json!({"slots": 8})).unwrap()),
                        ..input.defaults.clone()
                    },
                    ..input.clone()
                },
            )
            .await;
        assert!(
            matches!(refused, Err(ServiceError::Invalid(_))),
            "{refused:?}"
        );
    }

    #[tokio::test]
    async fn a_key_and_a_constant_are_refused_together() {
        let f = fixture().await;
        let scene = f.scene().await;
        let refused = f
            .service
            .create_node(
                &scene.id,
                node_input(
                    "test-source",
                    json!({"launch": "local", "partition": {"key": ["x"], "constant": "c"}}),
                ),
            )
            .await;
        assert!(
            matches!(&refused, Err(ServiceError::Invalid(d)) if d.iter().any(|d| d.contains("not several"))),
            "{refused:?}"
        );
    }

    #[tokio::test]
    async fn a_core_count_the_plugin_wont_get_is_warned_about() {
        let f = fixture().await;
        let scene = f.scene().await;
        // test-sink's manifest has no `threads`.
        f.node(
            &scene.id,
            "test-sink",
            json!({"launch": "local", "runtime": {"threads": 2}}),
        )
        .await;
        f.node(
            &scene.id,
            "test-sink",
            json!({"launch": "local", "runtime": {"threads": 0}}),
        )
        .await;
        let check = f.service.check(&scene.id).await.unwrap();
        let found: Vec<_> = check
            .warnings
            .iter()
            .filter(|w| w.contains("runtime.threads"))
            .collect();
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].contains("doesn't say how it takes a core count"),
            "{found:?}"
        );
        // Out of range: refused when saved.
        let refused = f
            .service
            .create_node(
                &scene.id,
                node_input(
                    "test-sink",
                    json!({"launch": "local", "runtime": {"threads": 100000}}),
                ),
            )
            .await;
        assert!(
            matches!(refused, Err(ServiceError::Invalid(e)) if e.join(" ").contains("threads can't exceed"))
        );
    }

    #[tokio::test]
    async fn nodes_listening_on_the_same_address_are_warned_about() {
        let f = fixture().await;
        {
            let db = f.service.plugins.db().raw();
            db.execute(
        "INSERT INTO plugins (id, name, version, \"type\", manifest, launch_args_schema, in_schema, install_path, archive_sha256) VALUES ('test-listener', 'L', '1.0.0', 'SINK', ?1, ?2, ?3, '/nonexistent/test-listener', 'x')",
        flwrs_core::sqlite::args![r#"{"manifest_version":2,"id":"test-listener","name":"L","version":"1.0.0","type":"SINK","executable":"run","launch_args_schema":"l.json","payload_schemas":{"in":"i.json"}}"#, r#"{"type":"object","additionalProperties":false,"properties":{
                    "listen":{"type":"string","default":"127.0.0.1:8080","x-flwrs-listen":true}}}"#, r#"{"fields":[{"key":"text","type":"STRING"}]}"#],
    )
    .await
    .unwrap();
        }
        let listen = |at: Option<&str>| match at {
            Some(at) => json!({"launch": "local", "launch_args": {"listen": at}}),
            None => json!({"launch": "local", "launch_args": {}}),
        };
        let warnings = |c: SceneCheck| {
            c.warnings
                .into_iter()
                .filter(|w| w.contains("same address"))
                .collect::<Vec<_>>()
        };
        let scene = f.scene().await;
        // Both on the default: a clash; port 0 and another port don't.
        let a = f.node(&scene.id, "test-listener", listen(None)).await;
        let b = f.node(&scene.id, "test-listener", listen(None)).await;
        f.node(&scene.id, "test-listener", listen(Some("127.0.0.1:0")))
            .await;
        f.node(&scene.id, "test-listener", listen(Some("127.0.0.1:9000")))
            .await;
        let found = warnings(f.service.check(&scene.id).await.unwrap());
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].contains(&a.id)
                && found[0].contains(&b.id)
                && found[0].contains("127.0.0.1:8080"),
            "{found:?}"
        );
        // Another scene: a wildcard on 9000 clashes with this one's 127.0.0.1:9000, once it's enabled.
        let other = f
            .service
            .create_scene(&SceneInput::named("other"))
            .await
            .unwrap();
        f.node(&other.id, "test-listener", listen(Some("0.0.0.0:9000")))
            .await;
        assert_eq!(warnings(f.service.check(&scene.id).await.unwrap()).len(), 1);
        {
            let db = f.service.plugins.db().raw();
            db.execute(
                "UPDATE scenes SET enabled = TRUE WHERE id = ?1",
                flwrs_core::sqlite::args![&other.id],
            )
            .await
            .unwrap();
        }
        let found = warnings(f.service.check(&scene.id).await.unwrap());
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(
            found[1].contains(&other.id) && found[1].contains("0.0.0.0:9000"),
            "{found:?}"
        );
    }

    #[tokio::test]
    async fn edge_mappings_are_checked_against_the_plugin_schemas() {
        let f = fixture().await;
        let s = f.scene().await;
        let source = f.node(&s.id, "test-source", Value::Null).await;
        let sink = f.node(&s.id, "test-sink", Value::Null).await;
        let create = |mapping: Value| {
            f.service
                .create_edge(&s.id, edge_input(&source.id, &sink.id, mapping))
        };
        // test-sink takes {url: STRING, body: BYTES}.
        let errors = invalid(
            create(json!({"rules": [
                {"target": "nope", "value": "x"},
                {"target": "url", "value": 5},
                {"target": "body", "value": "bytes from a string"}
            ]}))
            .await
            .unwrap_err(),
        );
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors[0].contains("no field \"nope\""), "{errors:?}");
        assert!(errors[1].contains("5 can't be a STRING"), "{errors:?}");
        // Lua: compiled when saved (with the mapping-lua feature), refused without it.
        let lua = create(json!({"rules": [{"target": "url", "lua": "return 'x'"}]})).await;
        #[cfg(feature = "mapping-lua")]
        {
            let edge = lua.unwrap();
            f.service.delete_edge(&s.id, &edge.id).await.unwrap();
            let errors = invalid(
                create(json!({"rules": [{"target": "url", "lua": "return ("}]}))
                    .await
                    .unwrap_err(),
            );
            assert!(errors[0].starts_with("mapping.rules[0].lua:"), "{errors:?}");
        }
        #[cfg(not(feature = "mapping-lua"))]
        {
            let errors = invalid(lua.unwrap_err());
            assert!(
                errors[0].contains("built without Lua support"),
                "{errors:?}"
            );
        }
        let errors = invalid(
            create(json!({"rules": [{"target": "a..b", "value": 1}]}))
                .await
                .unwrap_err(),
        );
        assert!(errors[0].contains("path \"a..b\""), "{errors:?}");
        create(json!({"mode": "replace", "rules": [{"target": "url", "value": "http://x"}]}))
            .await
            .unwrap();
        assert!(
            f.service
                .check(&s.id)
                .await
                .unwrap()
                .problems
                .iter()
                .all(|p| !p.contains("mapping"))
        );
    }

    #[tokio::test]
    async fn enabling_requires_installed_plugins() {
        let f = fixture().await;
        let s = f.scene().await;
        // test-source is registered without files
        f.node(&s.id, "test-source", Value::Null).await;
        match f.service.set_enabled(&s.id, true).await.unwrap_err() {
            ServiceError::Conflict(_, problems) => {
                assert!(problems[0].contains("files are missing"), "{problems:?}")
            }
            other => panic!("expected Conflict, got {other:?}"),
        }
        assert!(!f.service.get_scene(&s.id).await.unwrap().enabled);
        assert!(f.commands().await.is_empty());
    }

    fn script_config(extra: Value) -> Value {
        let mut args = json!({
            "schemas": {"in": {"fields": [{"key": "msg", "type": "STRING"}]}},
            "script": "return { url = payload.msg }"
        });
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        json!({"launch_args": args})
    }

    #[tokio::test]
    async fn secrets_are_reported_kept_and_cleared() {
        let f = fixture().await;
        let s = f.scene().await;
        let node = f
            .node(
                &s.id,
                "test-script",
                script_config(json!({"api_key": "k1"})),
            )
            .await;
        assert_eq!(
            node.secrets,
            BTreeMap::from([("/api_key".into(), true), ("/key".into(), false)])
        );
        // left out: kept
        let update = |config: Value| {
            f.service
                .update_node(&s.id, &node.id, node_input("test-script", config))
        };
        let kept = update(script_config(json!({}))).await.unwrap();
        assert_eq!(kept.config.launch_args["api_key"], "k1");
        assert!(kept.secrets["/api_key"]);
        // null: cleared
        let cleared = update(script_config(json!({"api_key": null})))
            .await
            .unwrap();
        assert!(cleared.config.launch_args.get("api_key").is_none());
        assert!(!cleared.secrets["/api_key"]);
        // a value: replaced
        let replaced = update(script_config(json!({"api_key": "k2"})))
            .await
            .unwrap();
        assert_eq!(replaced.config.launch_args["api_key"], "k2");
        assert!(f.service.get_node(&s.id, &node.id).await.unwrap().secrets["/api_key"]);

        // exports leave them out (and say so), unless asked
        let export = f.service.export_scene(&s.id, false).await.unwrap();
        let file = crate::modules::scene::scene_file::decode(&export.bytes).unwrap();
        let config: Value = serde_json::from_str(&file.nodes[0].config_json).unwrap();
        assert!(config["launch_args"].get("api_key").is_none());
        assert_eq!(file.nodes[0].omitted_secrets, ["/api_key"]);
        let imported = f.service.import_scene(&export.bytes).await.unwrap();
        assert!(
            imported
                .check
                .warnings
                .iter()
                .any(|w| w.contains("left out its secrets /api_key")),
            "{:?}",
            imported.check
        );
        let with = f.service.export_scene(&s.id, true).await.unwrap();
        let file = crate::modules::scene::scene_file::decode(&with.bytes).unwrap();
        let config: Value = serde_json::from_str(&file.nodes[0].config_json).unwrap();
        assert_eq!(config["launch_args"]["api_key"], "k2");
        assert!(file.nodes[0].omitted_secrets.is_empty());
    }

    #[tokio::test]
    async fn node_schemas_and_code_are_checked_when_saved() {
        let f = fixture().await;
        let s = f.scene().await;
        let create = |config: Value| {
            f.service
                .create_node(&s.id, node_input("test-script", config))
        };
        let errors = invalid(
            create(json!({"launch_args": {"script": "return 1"}}))
                .await
                .unwrap_err(),
        );
        assert!(
            errors.iter().any(
                |e| e.contains("launch_args/schemas/in: the node's payload schema is required")
            ),
            "{errors:?}"
        );
        let errors = invalid(
            create(script_config(
                json!({"schemas": {"in": {"fields": [{"key": "a"}]}}}),
            ))
            .await
            .unwrap_err(),
        );
        assert!(
            errors.iter().any(|e| e.contains("launch_args/schemas/in")),
            "{errors:?}"
        );
        #[cfg(feature = "mapping-lua")]
        {
            let errors = invalid(
                create(script_config(json!({"script": "local x =\nreturn ("})))
                    .await
                    .unwrap_err(),
            );
            assert!(
                errors[0].starts_with("config.launch_args/script: launch_args/script:2:"),
                "{errors:?}"
            );
        }
        assert!(create(script_config(json!({}))).await.is_ok());
    }

    #[tokio::test]
    async fn mappings_use_the_nodes_own_schemas() {
        let f = fixture().await;
        let s = f.scene().await;
        let source = f.node(&s.id, "test-source", Value::Null).await;
        // its out schema is the package's default: {text: STRING}
        let script = f.node(&s.id, "test-script", script_config(json!({}))).await;
        let sink = f.node(&s.id, "test-sink", Value::Null).await;
        // into the script: its own in schema {msg: STRING}
        let to_script = |mapping: Value| {
            f.service
                .create_edge(&s.id, edge_input(&source.id, &script.id, mapping))
        };
        let errors = invalid(
            to_script(json!({"rules": [{"target": "text", "value": "x"}]}))
                .await
                .unwrap_err(),
        );
        assert!(errors[0].contains("no field \"text\""), "{errors:?}");
        to_script(json!({"rules": [{"target": "msg", "value": "x"}]}))
            .await
            .unwrap();
        // out of the script: the default out schema {text: STRING}
        f.service
            .create_edge(
                &s.id,
                edge_input(
                    &script.id,
                    &sink.id,
                    json!({"rules": [{"target": "url", "source": "text"}]}),
                ),
            )
            .await
            .unwrap();
        // the node changes its in schema: the mapping into it no longer fits
        f.service
            .update_node(
                &s.id,
                &script.id,
                node_input(
                    "test-script",
                    script_config(json!({"schemas": {"in": {"fields": [{"key": "other", "type": "STRING"}]}}})),
                ),
            )
            .await
            .unwrap();
        let check = f.service.check(&s.id).await.unwrap();
        assert!(
            check
                .problems
                .iter()
                .any(|p| p.contains("no field \"msg\"")),
            "{check:?}"
        );
    }

    #[cfg(feature = "remote")] // creates remote nodes
    #[tokio::test]
    async fn remote_nodes_may_carry_launch_args_for_their_schemas() {
        let f = fixture().await;
        let s = f.scene().await;
        let mut config = script_config(json!({}));
        config["launch"] = json!("remote");
        config["token"] = json!("a-long-enough-shared-secret");
        assert!(
            f.service
                .create_node(&s.id, node_input("test-script", config))
                .await
                .is_ok()
        );
        // a plugin without per-node schemas: still refused
        let errors = invalid(
            f.service
                .create_node(
                    &s.id,
                    node_input(
                        "test-sink",
                        json!({"launch": "remote", "token": "a-long-enough-shared-secret", "launch_args": {"timeout": 1}}),
                    ),
                )
                .await
                .unwrap_err(),
        );
        assert!(
            errors[0].contains("only used for local nodes"),
            "{errors:?}"
        );
    }

    async fn upload(f: &Fixture, scene: &str, node: &str, name: &str, content: &[u8]) {
        let path = f.service.incoming_path().await.unwrap();
        std::fs::write(&path, content).unwrap();
        f.service
            .put_upload(scene, node, name, &path)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn archives_carry_uploads_and_leave_secret_ones_out() {
        let f = fixture().await;
        let s = f.scene().await;
        let node = f
            .node(
                &s.id,
                "test-script",
                script_config(json!({"model": "model.onnx", "key": "k.pem"})),
            )
            .await;
        upload(&f, &s.id, &node.id, "model.onnx", b"weights").await;
        upload(&f, &s.id, &node.id, "k.pem", b"PRIVATE").await;

        // the scene file lists every upload
        let plain = f.service.export_scene(&s.id, false).await.unwrap();
        let file = crate::modules::scene::scene_file::decode(&plain.bytes).unwrap();
        let names: Vec<_> = file.nodes[0]
            .files
            .iter()
            .map(|f| f.name.as_str())
            .collect();
        assert_eq!(names, ["k.pem", "model.onnx"]);

        // .far without secrets: the secret field's file stays behind
        let far = f.service.export_archive(&s.id, false).await.unwrap();
        assert!(far.file_name.ends_with(".far"));
        let imported = f.service.import_file(&far.path).await.unwrap();
        assert!(!far.path.exists(), "the import removes its input");
        let snapshot = f.service.snapshot(&imported.scene.id).await.unwrap();
        let uploads: Vec<_> = snapshot.nodes[0]
            .uploads
            .iter()
            .map(|u| u.name.as_str())
            .collect();
        assert_eq!(uploads, ["model.onnx"]);
        assert!(
            imported
                .check
                .warnings
                .iter()
                .any(|w| w.contains("\"k.pem\" isn't in the import")),
            "{:?}",
            imported.check
        );
        let content = f
            .service
            .upload_content(&imported.scene.id, &snapshot.nodes[0].id, "model.onnx")
            .await
            .unwrap();
        assert_eq!(std::fs::read(content.1).unwrap(), b"weights");

        // with secrets: both
        let far = f.service.export_archive(&s.id, true).await.unwrap();
        let imported = f.service.import_file(&far.path).await.unwrap();
        let snapshot = f.service.snapshot(&imported.scene.id).await.unwrap();
        assert_eq!(snapshot.nodes[0].uploads.len(), 2);
    }

    #[tokio::test]
    async fn hand_made_tar_gz_imports_find_files_by_content() {
        use std::io::Write;
        let f = fixture().await;
        let s = f.scene().await;
        let node = f
            .node(
                &s.id,
                "test-script",
                script_config(json!({"model": "model.onnx"})),
            )
            .await;
        upload(&f, &s.id, &node.id, "model.onnx", b"weights").await;
        let plain = f.service.export_scene(&s.id, false).await.unwrap();

        let mut builder = tar::Builder::new(vec![]);
        for (name, data) in [
            ("exported.flwr", &plain.bytes[..]),
            ("models/whatever.bin", b"weights"),
            ("notes.txt", b"unreferenced"),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, name, data).unwrap();
        }
        let mut gz = flate2::write::GzEncoder::new(vec![], flate2::Compression::default());
        gz.write_all(&builder.into_inner().unwrap()).unwrap();
        let path = f.service.incoming_path().await.unwrap();
        std::fs::write(&path, gz.finish().unwrap()).unwrap();

        let imported = f.service.import_file(&path).await.unwrap();
        let snapshot = f.service.snapshot(&imported.scene.id).await.unwrap();
        assert_eq!(snapshot.nodes[0].uploads[0].name, "model.onnx");
        // nothing left in the work area; one stored file serves both nodes
        let incoming = f.service.files().files_dir.join(".incoming");
        assert_eq!(std::fs::read_dir(&incoming).unwrap().count(), 0);
        let stored = std::fs::read_dir(&f.service.files().files_dir)
            .unwrap()
            .filter(|e| {
                !e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with('.')
            })
            .count();
        assert_eq!(stored, 1);

        // not a scene or an archive
        let path = f.service.incoming_path().await.unwrap();
        std::fs::write(&path, b"hello").unwrap();
        assert!(matches!(
            f.service.import_file(&path).await,
            Err(ServiceError::Invalid(_))
        ));
    }
}
