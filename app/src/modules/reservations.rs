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

use flwrs_plugin::package::{LaunchSpec, ResourceType as AnnotatedType};
use flwrs_plugin::schema::protocol::{
    ReservationConflict, Resource as WireResource, resource_type::Enum as WireType,
};
use parking_lot::Mutex;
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
            ResourceType::Location => {
                let (a, b) = (location_parts(&self.key), location_parts(&other.key));
                a.0 == b.0 && prefix_of_either(&a.1, &b.1)
            }
        }
    }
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

/// The server's reservations, by node. Shared by the hub (requests) and the
/// director (declared ones).
#[derive(Clone, Default)]
pub(crate) struct Reservations {
    nodes: Arc<Mutex<BTreeMap<Holder, NodeReservations>>>,
}

/// A node of a scene about to run, for [`Reservations::declare_scene`].
#[derive(Debug, Clone, Default)]
pub(crate) struct NodeDeclared {
    pub declared: Vec<Declared>,
    /// It starts afresh (added or changed): what its plugin asked for goes.
    pub fresh: bool,
}

impl Reservations {
    /// Makes `nodes` the scene's nodes with their declared reservations, all
    /// at once: nodes not listed lose everything, fresh ones what they asked
    /// for. Refused with every clash (each pair once), changing nothing.
    pub(crate) fn declare_scene(
        &self,
        scene_id: &str,
        nodes: &BTreeMap<String, NodeDeclared>,
    ) -> Result<(), Vec<(String, Conflict)>> {
        let mut state = self.nodes.lock();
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
        if conflicts.is_empty() {
            *state = next;
            Ok(())
        } else {
            Err(conflicts)
        }
    }

    /// The scene stopped: its nodes hold nothing.
    pub(crate) fn release_scene(&self, scene_id: &str) {
        self.nodes.lock().retain(|(scene, _), _| scene != scene_id);
    }

    /// A running node asks for `resources` (resolved): all, or none if
    /// another node holds an overlapping one.
    pub(crate) fn request(
        &self,
        scene_id: &str,
        node_id: &str,
        resources: Vec<Resource>,
    ) -> Result<(), Vec<Conflict>> {
        let mut state = self.nodes.lock();
        let me: Holder = (scene_id.to_string(), node_id.to_string());
        let mut conflicts = vec![];
        for wanted in &resources {
            for ((scene, other), held) in state.iter().filter(|(holder, _)| **holder != me) {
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
            return Err(conflicts);
        }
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
        if let Some(mine) = state.get_mut(&(scene_id.to_string(), node_id.to_string())) {
            if resources.is_empty() {
                mine.requested.clear();
            } else {
                mine.requested.retain(|r| !resources.contains(r));
            }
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
        let root = tmp.path().canonicalize().unwrap();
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

    #[test]
    fn the_registry_keeps_nodes_apart() {
        let r = Reservations::default();
        let a = location("s3://b/in");
        let b = location("s3://b/in/x");
        let c = location("s3://b/out");
        // Two nodes of one scene clash: refused, once, nothing changed.
        let both = BTreeMap::from([
            ("n1".to_string(), declared(&[&a], true)),
            ("n2".to_string(), declared(&[&b], true)),
        ]);
        let refused = r.declare_scene("s", &both).unwrap_err();
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert_eq!(refused[0].0, "n1");
        assert!(r.of("s", "n1").is_empty());
        r.declare_scene(
            "s",
            &BTreeMap::from([("n1".to_string(), declared(&[&a], true))]),
        )
        .unwrap();
        // Another scene's node: refused; a node asking at run time too.
        let other = BTreeMap::from([("m".to_string(), declared(&[&b], true))]);
        let refused = r.declare_scene("t", &other).unwrap_err();
        assert!(
            refused[0]
                .1
                .line("node m")
                .contains("held by node n1 of scene s")
        );
        assert_eq!(r.request("t", "m", vec![b.clone()]).unwrap_err().len(), 1);
        r.request("t", "m", vec![c.clone()]).unwrap();
        // A node never clashes with itself.
        r.request("s", "n1", vec![b.clone()]).unwrap();
        assert_eq!(r.of("s", "n1").requested, std::slice::from_ref(&b));
        // Kept across a reload unless the node starts afresh.
        r.declare_scene(
            "s",
            &BTreeMap::from([("n1".to_string(), declared(&[&a], false))]),
        )
        .unwrap();
        assert_eq!(r.of("s", "n1").requested, std::slice::from_ref(&b));
        r.release("s", "n1", &[]);
        assert!(r.of("s", "n1").requested.is_empty());
        // The scene goes: so do its reservations.
        r.release_scene("s");
        let kept = BTreeMap::from([("m".to_string(), declared(&[&b], false))]);
        r.declare_scene("t", &kept).unwrap();
        assert_eq!(r.of("t", "m").requested, [c]);
    }
}
