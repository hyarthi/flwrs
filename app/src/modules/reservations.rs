//! Reservations: resources a node holds exclusively while it runs (devices,
//! local paths, remote locations), so no two nodes use them at once.
//!
//! - **Declared** reservations come from a node's settings (its plugin's
//!   `x-flwrs-resource` / `x-flwrs-device` annotations): the scene check
//!   reports overlaps at save, and the director takes them all before it
//!   starts a scene's nodes, or refuses the load.
//! - **Requested** ones come from a running plugin over the hub
//!   (`RESERVATIONS`), for what it only finds out while running.
//!
//! Both belong to a node (scene id + node id): a node never conflicts with
//! itself, and its reservations go when it stops. Paths and locations
//! overlap when one contains the other; devices when they're the same.
//! Devices and local paths are on the machine a node runs on, so only local
//! nodes' take part; a remote node's locations do.
//!
//! In cluster mode devices and local paths stay per instance (the assigner
//! keeps scenes that share one apart), and locations are cluster-wide: the
//! registry takes them in a [`SharedLocations`] store as well (the cluster
//! database's, `cluster/locations.rs`), after its own check.

use async_trait::async_trait;
use flwrs_plugin::package::{LaunchSpec, ResourceType as AnnotatedType};
use flwrs_plugin::schema::protocol::{
    ReservationConflict, Resource as WireResource, resource_type::Enum as WireType,
};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use utoipa::ToSchema;

/// What sort of resource.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ResourceType {
    Device,
    Path,
    Location,
}

impl ResourceType {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Device => "device",
            Self::Path => "path",
            Self::Location => "location",
        }
    }
}

impl From<AnnotatedType> for ResourceType {
    fn from(t: AnnotatedType) -> Self {
        match t {
            AnnotatedType::Device => Self::Device,
            AnnotatedType::Path => Self::Path,
            AnnotatedType::Location => Self::Location,
        }
    }
}

/// A resource as the server compares it: a path absolute and normalised, a
/// location as a canonical URL.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ToSchema)]
pub(crate) struct Resource {
    #[serde(rename = "type")]
    pub resource_type: ResourceType,
    /// Devices: what sort (`camera`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    /// The device's name, the absolute path, or the URL.
    pub key: String,
}

impl Resource {
    /// `path /data/in`, `camera device "default"`.
    pub(crate) fn describe(&self) -> String {
        match (&self.resource_type, &self.class) {
            (ResourceType::Device, Some(class)) => format!("{class} device {:?}", self.key),
            (t, _) => format!("{} {}", t.name(), self.key),
        }
    }

    pub(crate) fn to_wire(&self) -> WireResource {
        WireResource {
            r#type: match self.resource_type {
                ResourceType::Device => WireType::Device,
                ResourceType::Path => WireType::Path,
                ResourceType::Location => WireType::Location,
            } as i32,
            class: self.class.clone().unwrap_or_default(),
            key: self.key.clone(),
        }
    }

    /// Whether two nodes holding `self` and `other` would clash.
    pub(crate) fn overlaps(&self, other: &Resource) -> bool {
        if self.resource_type != other.resource_type {
            return false;
        }
        match self.resource_type {
            ResourceType::Device => self.class == other.class && self.key == other.key,
            ResourceType::Path => prefix_of_either(&path_parts(&self.key), &path_parts(&other.key)),
            ResourceType::Location => locations_overlap(&self.key, &other.key),
        }
    }
}

/// Separates the parts of a path or location in a check key (the index
/// scene checks find each other by, `scene/checks.rs`).
pub(crate) const KEY_SEP: char = '\u{1f}';

impl Resource {
    /// Its key in the scene check index: `device:<class>:<name>`, or a path
    /// or location by its parts, each ended by [`KEY_SEP`], so what it
    /// contains starts with its key and what contains it is a prefix.
    pub(crate) fn check_key(&self) -> String {
        let parts = |kind: &str, parts: &[String]| {
            let mut key = format!("{kind}:");
            for part in parts {
                key.push_str(part);
                key.push(KEY_SEP);
            }
            key
        };
        match self.resource_type {
            ResourceType::Device => format!(
                "device:{}:{}",
                self.class.as_deref().unwrap_or_default(),
                self.key
            ),
            ResourceType::Path => parts("path", &path_parts(&self.key)),
            ResourceType::Location => {
                let (authority, rest) = location_parts(&self.key);
                let mut all = vec![authority];
                all.extend(rest.into_iter().filter(|p| !p.is_empty()));
                parts("location", &all)
            }
        }
    }
}

/// Whether two canonical location URLs overlap (the cluster database's
/// rows, compared as [`Resource::overlaps`] does).
pub(crate) fn locations_overlap(a: &str, b: &str) -> bool {
    let (a, b) = (location_parts(a), location_parts(b));
    a.0 == b.0 && prefix_of_either(&a.1, &b.1)
}

/// Where a node runs: what relative paths resolve against, and whether its
/// devices and paths are on this machine at all.
#[derive(Debug, Clone)]
pub(crate) enum Scope {
    /// A local node, with its folder (its working directory).
    Local { node_dir: PathBuf },
    /// A remote node: only its locations are compared.
    Remote,
}

/// A resource the node's settings declare.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub(crate) struct Declared {
    #[serde(flatten)]
    pub resource: Resource,
    /// The launch-args setting it comes from.
    pub field: String,
}

/// Resolves what a plugin names into what the server compares. `Ok(None)`:
/// nothing to compare (a remote node's device or local path).
pub(crate) fn resolve(
    resource_type: ResourceType,
    class: Option<&str>,
    value: &str,
    scope: &Scope,
) -> Result<Option<Resource>, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err(format!("an empty {}", resource_type.name()));
    }
    let local = match (resource_type, scope) {
        (ResourceType::Device | ResourceType::Path, Scope::Remote) => return Ok(None),
        (_, Scope::Local { node_dir }) => Some(node_dir),
        (ResourceType::Location, Scope::Remote) => None,
    };
    let key = match resource_type {
        ResourceType::Device => {
            if class.is_none_or(str::is_empty) {
                return Err(format!("device {value:?} has no class"));
            }
            value.to_string()
        }
        ResourceType::Path => {
            let base = local.expect("paths of local nodes only");
            resolve_path(value, base)?.to_string_lossy().into_owned()
        }
        ResourceType::Location => canonical_location(value)?,
    };
    Ok(Some(Resource {
        resource_type,
        class: match resource_type {
            ResourceType::Device => class.map(str::to_string),
            _ => None,
        },
        key,
    }))
}

/// What a node's launch args declare, resolved, with the problems found
/// (a malformed path or URL).
pub(crate) fn declared(
    spec: &LaunchSpec,
    launch_args: &serde_json::Value,
    scope: &Scope,
) -> (Vec<Declared>, Vec<String>) {
    let mut out: Vec<Declared> = vec![];
    let mut problems = vec![];
    for claim in spec.resource_claims(launch_args) {
        match resolve(
            claim.resource_type.into(),
            claim.class.as_deref(),
            &claim.value,
            scope,
        ) {
            Ok(Some(resource)) => {
                if !out.iter().any(|d| d.resource == resource) {
                    out.push(Declared {
                        resource,
                        field: claim.field,
                    });
                }
            }
            Ok(None) => {}
            Err(e) => problems.push(format!("{}: {e}", claim.field)),
        }
    }
    (out, problems)
}

/// A resource from the protocol, resolved for a node in `scope`.
pub(crate) fn from_wire(r: &WireResource, scope: &Scope) -> Result<Option<Resource>, String> {
    let resource_type = match WireType::try_from(r.r#type) {
        Ok(WireType::Device) => ResourceType::Device,
        Ok(WireType::Path) => ResourceType::Path,
        Ok(WireType::Location) => ResourceType::Location,
        _ => return Err(format!("resource {:?}: no type", r.key)),
    };
    resolve(resource_type, Some(&r.class), &r.key, scope)
}

/// `value` as an absolute, normalised path: relative to `base`; `.` and
/// `..` resolved; symlinks resolved in the part that exists.
fn resolve_path(value: &str, base: &Path) -> Result<PathBuf, String> {
    let given = Path::new(value);
    let joined = if given.is_absolute() {
        given.to_path_buf()
    } else {
        base.join(given)
    };
    let joined = std::path::absolute(&joined).unwrap_or(joined);
    let mut normal = PathBuf::new();
    let mut depth = 0usize;
    for part in joined.components() {
        match part {
            Component::Prefix(_) | Component::RootDir => normal.push(part.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if depth == 0 {
                    return Err(format!("path {value:?} goes above the root"));
                }
                normal.pop();
                depth -= 1;
            }
            Component::Normal(name) => {
                normal.push(name);
                depth += 1;
            }
        }
    }
    // Symlinks resolved where the path exists, so two names for one folder
    // are recognised; the rest (not created yet) is kept as written.
    let mut existing = normal.clone();
    let mut rest = vec![];
    loop {
        if let Ok(real) = std::fs::canonicalize(&existing) {
            let mut out = without_verbatim(real);
            out.extend(rest.iter().rev());
            return Ok(out);
        }
        match existing.file_name() {
            Some(name) => {
                rest.push(name.to_os_string());
                existing.pop();
            }
            None => return Ok(normal),
        }
    }
}

/// Windows' `canonicalize` answers `\\?\C:\…`: back to `C:\…`.
fn without_verbatim(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path
    }
}

/// A path's components for comparison: case folded where the usual file
/// systems ignore case (Windows, macOS; a case-sensitive volume there may see
/// a clash that isn't one, never miss one).
fn path_parts(key: &str) -> Vec<String> {
    Path::new(key)
        .components()
        .filter(|c| !matches!(c, Component::CurDir))
        .map(|c| {
            let part = c.as_os_str().to_string_lossy();
            if cfg!(any(windows, target_os = "macos")) {
                part.to_lowercase()
            } else {
                part.into_owned()
            }
        })
        .collect()
}

/// `scheme://host[:port]/a/b`: scheme and host lower-case, no user, query or
/// fragment, `.` / `..` / empty segments resolved, no trailing slash. `ftps`
/// is `ftp` (one server).
fn canonical_location(value: &str) -> Result<String, String> {
    let url = url::Url::parse(value).map_err(|e| format!("location {value:?}: {e}"))?;
    let host = url
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| format!("location {value:?} names no host or bucket (scheme://host/path)"))?
        .to_lowercase();
    if url.query().is_some() || url.fragment().is_some() {
        return Err(format!("location {value:?}: no query or fragment"));
    }
    let scheme = match url.scheme() {
        "ftps" => "ftp",
        other => other,
    };
    let mut segments: Vec<&str> = vec![];
    for segment in url.path().split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            s => segments.push(s),
        }
    }
    let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
    let mut key = format!("{scheme}://{host}{port}");
    for s in segments {
        key.push('/');
        key.push_str(s);
    }
    Ok(key)
}

/// (scheme://authority, path segments) of a canonical location.
fn location_parts(key: &str) -> (String, Vec<String>) {
    let (scheme, rest) = key.split_once("://").unwrap_or(("", key));
    let mut parts = rest.split('/');
    let authority = format!("{scheme}://{}", parts.next().unwrap_or_default());
    (authority, parts.map(str::to_string).collect())
}

fn prefix_of_either(a: &[String], b: &[String]) -> bool {
    let n = a.len().min(b.len());
    a[..n] == b[..n]
}

/// A clash: what a node wants, and the other node holding an overlapping
/// resource.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Conflict {
    pub wanted: Resource,
    pub held: Resource,
    pub scene_id: String,
    pub node_id: String,
}

impl Conflict {
    /// `node a wants path /x, which overlaps path /x/y held by node b of
    /// scene s`.
    pub(crate) fn line(&self, who: &str) -> String {
        let held = if self.held == self.wanted {
            "held".to_string()
        } else {
            format!("which overlaps {} held", self.held.describe())
        };
        format!(
            "{who} needs {}, {held} by node {} of scene {}",
            self.wanted.describe(),
            self.node_id,
            self.scene_id
        )
    }

    pub(crate) fn to_wire(&self) -> ReservationConflict {
        ReservationConflict {
            resource: Some(self.wanted.to_wire()),
            held: Some(self.held.to_wire()),
            scene_id: self.scene_id.clone(),
            node_id: self.node_id.clone(),
        }
    }
}

/// A node's reservations, for status.
#[derive(Debug, Clone, Default, PartialEq, Serialize, ToSchema)]
pub(crate) struct NodeReservations {
    /// From its settings, taken before it started.
    pub declared: Vec<Declared>,
    /// Asked for by the running plugin.
    pub requested: Vec<Resource>,
}

impl NodeReservations {
    fn all(&self) -> impl Iterator<Item = &Resource> {
        self.declared
            .iter()
            .map(|d| &d.resource)
            .chain(&self.requested)
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.declared.is_empty() && self.requested.is_empty()
    }
}

type Holder = (String, String);

/// Why reservations were refused: the clashes, or the shared store failed.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Refusal<C> {
    Conflicts(Vec<C>),
    #[cfg_attr(
        not(feature = "cluster"),
        allow(dead_code, reason = "cluster mode's store")
    )]
    Failed(String),
}

impl Refusal<(String, Conflict)> {
    /// A line per clash (`node <id> needs …`), or the failure.
    pub(crate) fn lines(&self) -> Vec<String> {
        match self {
            Self::Conflicts(c) => c
                .iter()
                .map(|(node, c)| c.line(&format!("node {node}")))
                .collect(),
            Self::Failed(e) => vec![format!("its locations couldn't be reserved: {e}")],
        }
    }
}

/// Locations held across servers (cluster mode: every instance's). Each call
/// checks against other scenes' locations and changes nothing when refused.
#[async_trait]
pub(crate) trait SharedLocations: Send + Sync {
    /// The scene's declared locations become `declared` (node id,
    /// location); what the `kept` nodes asked for stays, the rest of the
    /// scene's goes.
    async fn declare(
        &self,
        scene_id: &str,
        declared: &[(String, Resource)],
        kept: &[String],
    ) -> Result<(), Refusal<(String, Conflict)>>;

    /// A running node asks for `wanted` (locations).
    async fn request(
        &self,
        scene_id: &str,
        node_id: &str,
        wanted: &[Resource],
    ) -> Result<(), Refusal<Conflict>>;

    /// What a node asked for goes (`resources`; empty: all of it), or with
    /// no node the whole scene's. Best effort: what this server holds is
    /// dropped by its store anyway once the scene isn't its own any more.
    async fn release(&self, scene_id: &str, node_id: Option<&str>, resources: &[Resource]);
}

/// The server's reservations, by node. Shared by the hub (requests) and the
/// director (declared ones).
#[derive(Clone, Default)]
pub(crate) struct Reservations {
    nodes: Arc<Mutex<BTreeMap<Holder, NodeReservations>>>,
    shared: Arc<RwLock<Option<Arc<dyn SharedLocations>>>>,
    /// Calls that go to the shared store, one at a time: the local check
    /// and the shared one together.
    serial: Arc<tokio::sync::Mutex<()>>,
}

fn is_location(r: &Resource) -> bool {
    r.resource_type == ResourceType::Location
}

/// A node of a scene about to run, for [`Reservations::declare_scene`].
#[derive(Debug, Clone, Default)]
pub(crate) struct NodeDeclared {
    pub declared: Vec<Declared>,
    /// It starts afresh (added or changed): what its plugin asked for goes.
    pub fresh: bool,
}

impl Reservations {
    /// Takes locations in `shared` as well from now on (cluster mode).
    #[cfg_attr(
        not(any(test, feature = "cluster")),
        allow(dead_code, reason = "cluster mode's")
    )]
    pub(crate) fn set_shared(&self, shared: Arc<dyn SharedLocations>) {
        *self.shared.write() = Some(shared);
    }

    fn shared(&self) -> Option<Arc<dyn SharedLocations>> {
        self.shared.read().clone()
    }

    /// Whether the scene holds a location here.
    fn has_locations(&self, scene_id: &str) -> bool {
        self.nodes
            .lock()
            .iter()
            .any(|((scene, _), r)| scene == scene_id && r.all().any(is_location))
    }

    /// Makes `nodes` the scene's nodes with their declared reservations, all
    /// at once: nodes not listed lose everything, fresh ones what they asked
    /// for. Refused with every clash (each pair once), changing nothing; in
    /// a cluster, also with clashes of its locations elsewhere.
    pub(crate) async fn declare_scene(
        &self,
        scene_id: &str,
        nodes: &BTreeMap<String, NodeDeclared>,
    ) -> Result<(), Refusal<(String, Conflict)>> {
        let shared = self.shared();
        let _serial = match &shared {
            Some(_) => Some(self.serial.lock().await),
            None => None,
        };
        let conflicts = self.local_conflicts(scene_id, nodes);
        if !conflicts.is_empty() {
            return Err(Refusal::Conflicts(conflicts));
        }
        if let Some(shared) = shared {
            let declared: Vec<(String, Resource)> = nodes
                .iter()
                .flat_map(|(id, n)| {
                    n.declared
                        .iter()
                        .filter(|d| is_location(&d.resource))
                        .map(|d| (id.clone(), d.resource.clone()))
                })
                .collect();
            if !declared.is_empty() || self.has_locations(scene_id) {
                let kept: Vec<String> = nodes
                    .iter()
                    .filter(|(_, n)| !n.fresh)
                    .map(|(id, _)| id.clone())
                    .collect();
                shared.declare(scene_id, &declared, &kept).await?;
            }
        }
        let mut state = self.nodes.lock();
        let old: BTreeMap<String, NodeReservations> = state
            .iter()
            .filter(|((scene, _), _)| scene == scene_id)
            .map(|((_, node), r)| (node.clone(), r.clone()))
            .collect();
        state.retain(|(scene, _), _| scene != scene_id);
        for (node_id, node) in nodes {
            let requested = match old.get(node_id) {
                Some(old) if !node.fresh => old.requested.clone(),
                _ => vec![],
            };
            state.insert(
                (scene_id.to_string(), node_id.clone()),
                NodeReservations {
                    declared: node.declared.clone(),
                    requested,
                },
            );
        }
        Ok(())
    }

    /// The clashes `declare_scene` would meet here.
    fn local_conflicts(
        &self,
        scene_id: &str,
        nodes: &BTreeMap<String, NodeDeclared>,
    ) -> Vec<(String, Conflict)> {
        let state = self.nodes.lock();
        let mut next: BTreeMap<Holder, NodeReservations> = state
            .iter()
            .filter(|((scene, _), _)| scene != scene_id)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (node_id, node) in nodes {
            let holder = (scene_id.to_string(), node_id.clone());
            let requested = match state.get(&holder) {
                Some(old) if !node.fresh => old.requested.clone(),
                _ => vec![],
            };
            next.insert(
                holder,
                NodeReservations {
                    declared: node.declared.clone(),
                    requested,
                },
            );
        }
        let mut conflicts = vec![];
        for (node_id, node) in nodes {
            for wanted in node.declared.iter().map(|d| &d.resource) {
                for ((scene, other), held) in &next {
                    // Within the scene, each pair once.
                    if scene == scene_id && other <= node_id {
                        continue;
                    }
                    for held in held.all().filter(|h| h.overlaps(wanted)) {
                        conflicts.push((
                            node_id.clone(),
                            Conflict {
                                wanted: wanted.clone(),
                                held: held.clone(),
                                scene_id: scene.clone(),
                                node_id: other.clone(),
                            },
                        ));
                    }
                }
            }
        }
        conflicts
    }

    /// The scene stopped: its nodes hold nothing.
    pub(crate) fn release_scene(&self, scene_id: &str) {
        let had = self.has_locations(scene_id);
        self.nodes.lock().retain(|(scene, _), _| scene != scene_id);
        if had && let Some(shared) = self.shared() {
            let scene_id = scene_id.to_string();
            spawn(async move { shared.release(&scene_id, None, &[]).await });
        }
    }

    /// A running node asks for `resources` (resolved): all, or none if
    /// another node holds an overlapping one (in a cluster, its locations
    /// anywhere).
    pub(crate) async fn request(
        &self,
        scene_id: &str,
        node_id: &str,
        resources: Vec<Resource>,
    ) -> Result<(), Refusal<Conflict>> {
        let shared = self.shared().filter(|_| resources.iter().any(is_location));
        let _serial = match &shared {
            Some(_) => Some(self.serial.lock().await),
            None => None,
        };
        let me: Holder = (scene_id.to_string(), node_id.to_string());
        let mut conflicts = vec![];
        for wanted in &resources {
            for ((scene, other), held) in self
                .nodes
                .lock()
                .iter()
                .filter(|(holder, _)| **holder != me)
            {
                for held in held.all().filter(|h| h.overlaps(wanted)) {
                    conflicts.push(Conflict {
                        wanted: wanted.clone(),
                        held: held.clone(),
                        scene_id: scene.clone(),
                        node_id: other.clone(),
                    });
                }
            }
        }
        if !conflicts.is_empty() {
            return Err(Refusal::Conflicts(conflicts));
        }
        if let Some(shared) = shared {
            let locations: Vec<Resource> = resources
                .iter()
                .filter(|r| is_location(r))
                .cloned()
                .collect();
            shared.request(scene_id, node_id, &locations).await?;
        }
        let mut state = self.nodes.lock();
        let mine = state.entry(me).or_default();
        for resource in resources {
            if !mine.requested.contains(&resource) {
                mine.requested.push(resource);
            }
        }
        Ok(())
    }

    /// A running node releases what it asked for (`resources`; empty: all).
    pub(crate) fn release(&self, scene_id: &str, node_id: &str, resources: &[Resource]) {
        let mut state = self.nodes.lock();
        let Some(mine) = state.get_mut(&(scene_id.to_string(), node_id.to_string())) else {
            return;
        };
        let locations: Vec<Resource> = mine
            .requested
            .iter()
            .filter(|r| is_location(r) && (resources.is_empty() || resources.contains(r)))
            .cloned()
            .collect();
        if resources.is_empty() {
            mine.requested.clear();
        } else {
            mine.requested.retain(|r| !resources.contains(r));
        }
        drop(state);
        if !locations.is_empty()
            && let Some(shared) = self.shared()
        {
            let (scene_id, node_id) = (scene_id.to_string(), node_id.to_string());
            spawn(async move { shared.release(&scene_id, Some(&node_id), &locations).await });
        }
    }

    /// A node's reservations.
    pub(crate) fn of(&self, scene_id: &str, node_id: &str) -> NodeReservations {
        self.nodes
            .lock()
            .get(&(scene_id.to_string(), node_id.to_string()))
            .cloned()
            .unwrap_or_default()
    }
}

/// Runs a release in the background (none without a runtime: a test's
/// synchronous end).
fn spawn(f: impl std::future::Future<Output = ()> + Send + 'static) {
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        rt.spawn(f);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local(dir: &Path) -> Scope {
        Scope::Local {
            node_dir: dir.to_path_buf(),
        }
    }

    fn path(scope: &Scope, value: &str) -> Resource {
        resolve(ResourceType::Path, None, value, scope)
            .unwrap()
            .unwrap()
    }

    fn location(value: &str) -> Resource {
        resolve(ResourceType::Location, None, value, &Scope::Remote)
            .unwrap()
            .unwrap()
    }

    #[test]
    fn paths_resolve_and_overlap() {
        let tmp = tempfile::tempdir().unwrap();
        let root = without_verbatim(tmp.path().canonicalize().unwrap());
        let node = local(&root.join("node"));
        std::fs::create_dir_all(root.join("data/in")).unwrap();
        let data = path(&node, root.join("data").to_str().unwrap());
        let file = path(&node, root.join("data/in/./x/../a.csv").to_str().unwrap());
        assert_eq!(file.key, root.join("data/in/a.csv").to_string_lossy());
        assert!(data.overlaps(&file) && file.overlaps(&data));
        // A sibling with a common name prefix doesn't.
        let other = path(&node, root.join("data2").to_str().unwrap());
        assert!(!data.overlaps(&other));
        // Relative: in the node's folder.
        assert_eq!(
            path(&node, "out").key,
            root.join("node/out").to_string_lossy()
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("data"), root.join("alias")).unwrap();
            assert!(path(&node, root.join("alias/in/b").to_str().unwrap()).overlaps(&data));
        }
        // Remote nodes' paths and devices aren't compared.
        for t in [ResourceType::Path, ResourceType::Device] {
            assert_eq!(resolve(t, Some("camera"), "/x", &Scope::Remote), Ok(None));
        }
    }

    #[test]
    fn locations_are_canonical() {
        assert_eq!(
            location("S3://My-Bucket/a//b/./c/"),
            location("s3://my-bucket/a/b/c")
        );
        assert_eq!(location("sftp://user@Host:22/x").key, "sftp://host:22/x");
        assert_eq!(location("ftps://h/x").key, "ftp://h/x");
        assert!(location("s3://b/a").overlaps(&location("s3://b/a/b/c")));
        assert!(location("s3://b").overlaps(&location("s3://b/a")));
        assert!(!location("s3://b/a").overlaps(&location("s3://b/ab")));
        assert!(!location("s3://b/a").overlaps(&location("gcs://b/a")));
        for bad in ["not a url", "s3:///x", "s3://b/a?x=1"] {
            assert!(
                resolve(ResourceType::Location, None, bad, &Scope::Remote).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn devices_compare_by_class_and_name() {
        let scope = local(Path::new("/n"));
        let cam = |name: &str| {
            resolve(ResourceType::Device, Some("camera"), name, &scope)
                .unwrap()
                .unwrap()
        };
        assert!(cam("0").overlaps(&cam("0")));
        assert!(!cam("0").overlaps(&cam("1")));
        let serial = resolve(ResourceType::Device, Some("serial"), "0", &scope)
            .unwrap()
            .unwrap();
        assert!(!cam("0").overlaps(&serial));
        assert!(resolve(ResourceType::Device, None, "0", &scope).is_err());
    }

    fn declared(resources: &[&Resource], fresh: bool) -> NodeDeclared {
        NodeDeclared {
            declared: resources
                .iter()
                .map(|r| Declared {
                    resource: (*r).clone(),
                    field: "f".into(),
                })
                .collect(),
            fresh,
        }
    }

    #[tokio::test]
    async fn the_registry_keeps_nodes_apart() {
        let r = Reservations::default();
        let a = location("s3://b/in");
        let b = location("s3://b/in/x");
        let c = location("s3://b/out");
        // Two nodes of one scene clash: refused, once, nothing changed.
        let both = BTreeMap::from([
            ("n1".to_string(), declared(&[&a], true)),
            ("n2".to_string(), declared(&[&b], true)),
        ]);
        let refused = conflicts(r.declare_scene("s", &both).await);
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert_eq!(refused[0].0, "n1");
        assert!(r.of("s", "n1").is_empty());
        r.declare_scene(
            "s",
            &BTreeMap::from([("n1".to_string(), declared(&[&a], true))]),
        )
        .await
        .unwrap();
        // Another scene's node: refused; a node asking at run time too.
        let other = BTreeMap::from([("m".to_string(), declared(&[&b], true))]);
        let refused = conflicts(r.declare_scene("t", &other).await);
        assert!(
            refused[0]
                .1
                .line("node m")
                .contains("held by node n1 of scene s")
        );
        assert!(matches!(
            r.request("t", "m", vec![b.clone()]).await,
            Err(Refusal::Conflicts(c)) if c.len() == 1
        ));
        r.request("t", "m", vec![c.clone()]).await.unwrap();
        // A node never clashes with itself.
        r.request("s", "n1", vec![b.clone()]).await.unwrap();
        assert_eq!(r.of("s", "n1").requested, std::slice::from_ref(&b));
        // Kept across a reload unless the node starts afresh.
        r.declare_scene(
            "s",
            &BTreeMap::from([("n1".to_string(), declared(&[&a], false))]),
        )
        .await
        .unwrap();
        assert_eq!(r.of("s", "n1").requested, std::slice::from_ref(&b));
        r.release("s", "n1", &[]);
        assert!(r.of("s", "n1").requested.is_empty());
        // The scene goes: so do its reservations.
        r.release_scene("s");
        let kept = BTreeMap::from([("m".to_string(), declared(&[&b], false))]);
        r.declare_scene("t", &kept).await.unwrap();
        assert_eq!(r.of("t", "m").requested, [c]);
    }

    fn conflicts<C: std::fmt::Debug>(r: Result<(), Refusal<C>>) -> Vec<C> {
        match r {
            Err(Refusal::Conflicts(c)) => c,
            other => panic!("not refused for clashes: {other:?}"),
        }
    }

    /// A shared store holding one other server's location, recording calls.
    #[derive(Default)]
    struct Fake {
        elsewhere: Vec<Resource>,
        down: bool,
        calls: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl SharedLocations for Fake {
        async fn declare(
            &self,
            scene_id: &str,
            declared: &[(String, Resource)],
            kept: &[String],
        ) -> Result<(), Refusal<(String, Conflict)>> {
            self.calls.lock().push(format!(
                "declare {scene_id} {} kept {kept:?}",
                declared.len()
            ));
            if self.down {
                return Err(Refusal::Failed("down".into()));
            }
            let c: Vec<_> = declared
                .iter()
                .flat_map(|(node, r)| {
                    self.elsewhere.iter().filter(|e| e.overlaps(r)).map(|e| {
                        (
                            node.clone(),
                            Conflict {
                                wanted: r.clone(),
                                held: e.clone(),
                                scene_id: "far".into(),
                                node_id: "x".into(),
                            },
                        )
                    })
                })
                .collect();
            if c.is_empty() {
                Ok(())
            } else {
                Err(Refusal::Conflicts(c))
            }
        }

        async fn request(
            &self,
            scene_id: &str,
            node_id: &str,
            wanted: &[Resource],
        ) -> Result<(), Refusal<Conflict>> {
            self.calls
                .lock()
                .push(format!("request {scene_id}/{node_id} {}", wanted.len()));
            Ok(())
        }

        async fn release(&self, scene_id: &str, node_id: Option<&str>, resources: &[Resource]) {
            self.calls.lock().push(format!(
                "release {scene_id} {node_id:?} {}",
                resources.len()
            ));
        }
    }

    #[tokio::test]
    async fn locations_are_taken_in_the_shared_store_too() {
        let r = Reservations::default();
        let fake = Arc::new(Fake {
            elsewhere: vec![location("s3://b/far")],
            ..Fake::default()
        });
        r.set_shared(fake.clone());
        let dir = tempfile::tempdir().unwrap();
        let local_path = path(&local(dir.path()), "/data/x");
        // No locations, none held: nothing asked of the store.
        r.declare_scene(
            "s",
            &BTreeMap::from([("n".to_string(), declared(&[&local_path], true))]),
        )
        .await
        .unwrap();
        assert!(fake.calls.lock().is_empty());
        // Held elsewhere: refused, nothing taken here either.
        let far = location("s3://b/far/in");
        let refused = conflicts(
            r.declare_scene(
                "t",
                &BTreeMap::from([("m".to_string(), declared(&[&far], true))]),
            )
            .await,
        );
        assert_eq!(refused[0].1.scene_id, "far");
        assert!(r.of("t", "m").is_empty());
        // Free: taken in both; a request for a location goes there too, a
        // device's doesn't.
        let near = location("s3://b/near");
        r.declare_scene(
            "t",
            &BTreeMap::from([("m".to_string(), declared(&[&near], true))]),
        )
        .await
        .unwrap();
        r.request("t", "m", vec![location("s3://b/more")])
            .await
            .unwrap();
        r.request("t", "m", vec![path(&local(dir.path()), "/data/y")])
            .await
            .unwrap();
        // A reload keeping m: what it asked for stays.
        r.declare_scene(
            "t",
            &BTreeMap::from([("m".to_string(), declared(&[], false))]),
        )
        .await
        .unwrap();
        r.release("t", "m", &[]);
        // Nothing left there: the scene's stop asks nothing more.
        r.release_scene("t");
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert_eq!(
            *fake.calls.lock(),
            [
                "declare t 1 kept []",
                "declare t 1 kept []",
                "request t/m 1",
                "declare t 0 kept [\"m\"]",
                "release t Some(\"m\") 1",
            ]
        );
        // The store down: a scene with locations can't start.
        let down = Reservations::default();
        down.set_shared(Arc::new(Fake {
            down: true,
            ..Fake::default()
        }));
        let failed = down
            .declare_scene(
                "u",
                &BTreeMap::from([("k".to_string(), declared(&[&near], true))]),
            )
            .await
            .unwrap_err();
        assert!(
            failed.lines()[0].contains("couldn't be reserved: down"),
            "{failed:?}"
        );
    }
}
