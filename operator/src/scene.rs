//! Keeps a `Scene` on its cluster's server as its spec says: a managed scene
//! there (`PUT /api/scenes/managed/{manager}`), which the server compares
//! itself, so it's asked again and again.

use crate::cluster::{namespaced, ready, watched};
use crate::crd::{DeletionPolicy, FileSource, FlwrsCluster, GROUP, Scene, SceneStatus};
use crate::objects;
use futures_util::StreamExt;
use k8s_openapi::api::core::v1::{ConfigMap, Secret};
use kube::api::{Patch, PatchParams};
use kube::runtime::controller::{Action, Controller};
use kube::runtime::finalizer::{Event, finalizer};
use kube::runtime::reflector::ObjectRef;
use kube::runtime::watcher;
use kube::{Api, Client, ResourceExt};
use reqwest::Method;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

/// A cluster's API as pods reach it.
pub const SERVER_URL: &str = "http://{name}.{namespace}.svc:8080";
/// How often a scene that runs is looked at: Secrets, ConfigMaps and the
/// server aren't watched.
const RECHECK: Duration = Duration::from_secs(60);
/// And one that doesn't yet.
const RETRY: Duration = Duration::from_secs(10);

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("{0}")]
    Kube(#[from] kube::Error),
    #[error("{0}")]
    Finalizer(#[from] Box<kube::runtime::finalizer::Error<Error>>),
    #[error("{0}")]
    Server(#[from] Failure),
}

/// Why the server didn't do what it was asked.
#[derive(thiserror::Error, Debug)]
pub enum Failure {
    #[error("the server doesn't answer: {0}")]
    Unreachable(String),
    #[error("{message}")]
    Refused { status: u16, message: String },
}

struct Context {
    client: Client,
    http: reqwest::Client,
    server_url: String,
}

/// Runs until the process is told to stop. `namespace`: only there.
pub async fn run(client: Client, namespace: Option<&str>, server_url: String) {
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        // Configurators may run in a request.
        .timeout(Duration::from_secs(120))
        .no_proxy()
        .build()
        .expect("an HTTP client");
    let controller = Controller::new(
        watched::<Scene>(&client, namespace),
        watcher::Config::default(),
    );
    let scenes = controller.store();
    let context = Context {
        client: client.clone(),
        http,
        server_url,
    };
    controller
        .watches(
            watched::<FlwrsCluster>(&client, namespace),
            watcher::Config::default(),
            move |cluster| {
                let on_it = |s: &Arc<Scene>| {
                    s.spec.cluster_name == cluster.name_any()
                        && s.namespace() == cluster.namespace()
                };
                let scenes = scenes.state().into_iter().filter(on_it);
                scenes.map(|s| ObjectRef::from_obj(&*s)).collect::<Vec<_>>()
            },
        )
        .shutdown_on_signal()
        .run(reconcile, on_error, Arc::new(context))
        .for_each(|result| async move {
            match result {
                Ok((scene, _)) => log::debug!("reconciled {scene}"),
                Err(e) => log::debug!("reconcile: {e}"),
            }
        })
        .await;
}

fn on_error(scene: Arc<Scene>, error: &Error, _: Arc<Context>) -> Action {
    log::warn!("Scene {}: {error}", path(&scene));
    Action::requeue(Duration::from_secs(15))
}

fn path(scene: &Scene) -> String {
    format!(
        "{}/{}",
        scene.namespace().unwrap_or_default(),
        scene.name_any()
    )
}

async fn reconcile(scene: Arc<Scene>, context: Arc<Context>) -> Result<Action, Error> {
    let scenes: Api<Scene> = namespaced(&*scene, &context.client);
    let name = format!("{GROUP}/scene");
    finalizer(&scenes, &name, scene, |event| async {
        match event {
            Event::Apply(scene) => keep(&scene, &context).await,
            Event::Cleanup(scene) => clean_up(&scene, &context).await,
        }
    })
    .await
    .map_err(|e| Error::Finalizer(Box::new(e)))
}

/// What to say of a scene, with its id once it has one.
struct Outcome {
    scene_id: Option<String>,
    status: &'static str,
    reason: &'static str,
    message: String,
}

impl Outcome {
    fn no(reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            scene_id: None,
            status: "False",
            reason,
            message: message.into(),
        }
    }
}

async fn keep(scene: &Scene, context: &Context) -> Result<Action, Error> {
    let outcome = apply(scene, context).await?;
    let old = scene.status.clone().unwrap_or_default();
    let fine = outcome.status == "True";
    let condition = ready(
        &old.conditions,
        scene.metadata.generation,
        (outcome.status, outcome.reason, outcome.message),
    );
    let status = SceneStatus {
        observed_generation: scene.metadata.generation,
        scene_id: outcome.scene_id.or(old.scene_id),
        conditions: vec![condition],
    };
    if scene.status.as_ref() != Some(&status) {
        let c = &status.conditions[0];
        log::info!(
            "Scene {}: Ready={} ({}): {}",
            path(scene),
            c.status,
            c.reason,
            c.message
        );
        let scenes: Api<Scene> = namespaced(scene, &context.client);
        let patch = Patch::Merge(json!({ "status": status }));
        scenes
            .patch_status(&scene.name_any(), &PatchParams::default(), &patch)
            .await?;
    }
    Ok(Action::requeue(if fine { RECHECK } else { RETRY }))
}

async fn apply(scene: &Scene, context: &Context) -> Result<Outcome, Error> {
    let server = match Server::of(scene, context).await? {
        Ok(server) => server,
        Err(outcome) => return Ok(outcome),
    };
    let sources = Sources::read(scene, &context.client).await?;
    let (body, files) = match body(scene, &sources) {
        Ok(wanted) => wanted,
        Err(problems) => return Ok(Outcome::no("InvalidSpec", problems.join("; "))),
    };
    match server.put(&body, &files).await {
        Ok(outcome) => Ok(outcome),
        Err(e @ Failure::Unreachable(_)) => Ok(Outcome::no("ClusterUnavailable", e.to_string())),
        Err(Failure::Refused { status, message }) => {
            let reason = match status {
                409 => "Conflict",
                422 => "Refused",
                _ => "ServerError",
            };
            Ok(Outcome::no(reason, message))
        }
    }
}

/// The scene goes, or is let go, before its resource does.
async fn clean_up(scene: &Scene, context: &Context) -> Result<Action, Error> {
    let server = match Server::of(scene, context).await? {
        Ok(server) => server,
        // Its cluster is gone, or never ran: so is the scene.
        Err(_) => return Ok(Action::await_change()),
    };
    server.let_go(scene.spec.deletion_policy).await?;
    log::info!(
        "Scene {}: {}",
        path(scene),
        match scene.spec.deletion_policy {
            DeletionPolicy::Delete => "deleted",
            DeletionPolicy::Keep => "released",
        }
    );
    Ok(Action::await_change())
}

/// The Secrets and ConfigMaps a scene names (the ones there are).
#[derive(Default)]
struct Sources {
    secrets: BTreeMap<String, Secret>,
    config_maps: BTreeMap<String, ConfigMap>,
}

impl Sources {
    async fn read(scene: &Scene, client: &Client) -> Result<Self, Error> {
        let mut found = Self::default();
        let secrets: Api<Secret> = namespaced(scene, client);
        let config_maps: Api<ConfigMap> = namespaced(scene, client);
        for node in scene.spec.nodes.values() {
            let files = node.files.values();
            let of_files = files.clone().filter_map(|f| f.secret_key_ref.as_ref());
            let of_values = node.secrets.iter().map(|s| &s.secret_key_ref);
            for selector in of_values.chain(of_files) {
                if !found.secrets.contains_key(&selector.name)
                    && let Some(secret) = secrets.get_opt(&selector.name).await?
                {
                    found.secrets.insert(selector.name.clone(), secret);
                }
            }
            for selector in files.filter_map(|f| f.config_map_key_ref.as_ref()) {
                if !found.config_maps.contains_key(&selector.name)
                    && let Some(map) = config_maps.get_opt(&selector.name).await?
                {
                    found.config_maps.insert(selector.name.clone(), map);
                }
            }
        }
        Ok(found)
    }

    fn secret(&self, name: &str, key: &str) -> Result<Vec<u8>, String> {
        self.secrets
            .get(name)
            .and_then(|s| s.data.as_ref()?.get(key))
            .map(|v| v.0.clone())
            .ok_or_else(|| format!("there's no Secret {name} with a key {key}"))
    }

    fn file(&self, source: &FileSource) -> Result<Vec<u8>, String> {
        match (&source.config_map_key_ref, &source.secret_key_ref) {
            (None, Some(s)) => self.secret(&s.name, &s.key),
            (Some(c), None) => {
                let map = self.config_maps.get(&c.name);
                let text = map.and_then(|m| m.data.as_ref()?.get(&c.key));
                let binary = map.and_then(|m| m.binary_data.as_ref()?.get(&c.key));
                text.map(|t| t.clone().into_bytes())
                    .or_else(|| binary.map(|b| b.0.clone()))
                    .ok_or_else(|| format!("there's no ConfigMap {} with a key {}", c.name, c.key))
            }
            _ => Err("it needs one of configMapKeyRef and secretKeyRef".into()),
        }
    }
}

/// A file for a node: the node's key, its name, its bytes.
type File = (String, String, Vec<u8>);

/// The request for the server and the nodes' files, or every problem.
fn body(scene: &Scene, sources: &Sources) -> Result<(Value, Vec<File>), Vec<String>> {
    let spec = &scene.spec;
    let mut problems = vec![];
    let mut nodes = Map::new();
    let mut files = vec![];
    for (key, node) in &spec.nodes {
        let mut config = Value::Object(node.config.clone());
        for secret in &node.secrets {
            let selector = &secret.secret_key_ref;
            let set = sources
                .secret(&selector.name, &selector.key)
                .and_then(|v| {
                    String::from_utf8(v).map_err(|_| "the Secret's value isn't text".to_string())
                })
                .and_then(|v| set_at(&mut config, &secret.path, v));
            if let Err(e) = set {
                problems.push(format!("nodes.{key}.secrets {}: {e}", secret.path));
            }
        }
        for (name, source) in &node.files {
            match sources.file(source) {
                Ok(bytes) => files.push((key.clone(), name.clone(), bytes)),
                Err(e) => problems.push(format!("nodes.{key}.files.{name}: {e}")),
            }
        }
        let wanted = json!({
            "name": node.name,
            "plugin_id": node.plugin,
            "config": config,
            "position": node.position.map(|[x, y]| json!({ "x": x, "y": y })),
        });
        nodes.insert(key.clone(), wanted);
    }
    if !problems.is_empty() {
        return Err(problems);
    }
    let edges: Vec<Value> = spec
        .edges
        .iter()
        .map(|e| {
            let mapping = (!e.mapping.is_empty()).then_some(&e.mapping);
            json!({ "name": e.name, "from": e.from, "to": e.to, "mapping": mapping })
        })
        .collect();
    let body = json!({
        "scene": {
            "name": spec.name.clone().unwrap_or_else(|| scene.name_any()),
            "max_hops": spec.max_hops,
            "defaults": spec.defaults,
            "groups": spec.groups,
        },
        "enabled": spec.enabled,
        "nodes": nodes,
        "edges": edges,
        "scene_id": scene.status.as_ref().and_then(|s| s.scene_id.clone()),
    });
    Ok((body, files))
}

/// Puts a text at a JSON pointer, making the objects on its way.
fn set_at(config: &mut Value, pointer: &str, text: String) -> Result<(), String> {
    let Some(path) = pointer.strip_prefix('/').filter(|p| !p.is_empty()) else {
        return Err("the path must be a JSON pointer, as /launch_args/password".into());
    };
    let mut at = config;
    for part in path.split('/') {
        let key = part.replace("~1", "/").replace("~0", "~");
        at = match at {
            Value::Object(map) => map.entry(key).or_insert(Value::Null),
            Value::Null => {
                *at = json!({});
                &mut at[key.as_str()]
            }
            Value::Array(items) => key
                .parse::<usize>()
                .ok()
                .and_then(|i| items.get_mut(i))
                .ok_or_else(|| format!("there's no item {key}"))?,
            _ => return Err(format!("what {key:?} is to be in is no object")),
        };
    }
    *at = Value::String(text);
    Ok(())
}

/// The API of a scene's cluster, for the scene.
struct Server {
    http: reqwest::Client,
    base: reqwest::Url,
    key: String,
    /// The operator's name for the scene there.
    manager: String,
}

impl Server {
    /// `Err`: there's none to talk to, and why.
    async fn of(scene: &Scene, context: &Context) -> Result<Result<Self, Outcome>, Error> {
        let name = &scene.spec.cluster_name;
        let namespace = scene.namespace().unwrap_or_default();
        let clusters: Api<FlwrsCluster> = namespaced(scene, &context.client);
        let Some(cluster) = clusters.get_opt(name).await? else {
            return Ok(Err(Outcome::no(
                "ClusterNotFound",
                format!("there's no FlwrsCluster {name} in the namespace {namespace}"),
            )));
        };
        let secrets: Api<Secret> = namespaced(scene, &context.client);
        let keys = secrets.get_opt(&objects::keys_name(&cluster)).await?;
        let key = keys
            .and_then(|s| s.data?.remove("secret-key"))
            .and_then(|k| String::from_utf8(k.0).ok());
        let Some(key) = key else {
            return Ok(Err(Outcome::no(
                "ClusterUnavailable",
                format!("the FlwrsCluster {name} isn't set up yet"),
            )));
        };
        let url = context
            .server_url
            .replace("{name}", name)
            .replace("{namespace}", &namespace);
        let base = match reqwest::Url::parse(&url) {
            Ok(base) if !base.cannot_be_a_base() => base,
            _ => {
                return Ok(Err(Outcome::no(
                    "ClusterUnavailable",
                    format!("{url:?} is no server URL"),
                )));
            }
        };
        Ok(Ok(Self {
            http: context.http.clone(),
            base,
            key,
            manager: format!("kubernetes:{}", path(scene)),
        }))
    }

    async fn call(
        &self,
        method: Method,
        path: &[&str],
        fill: impl FnOnce(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
    ) -> Result<Value, Failure> {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .expect("checked: a base URL")
            .pop_if_empty()
            .extend(["api", "scenes"])
            .extend(path);
        let request = self.http.request(method, url).bearer_auth(&self.key);
        let unreachable = |e: reqwest::Error| {
            let e = e.without_url();
            let cause = std::error::Error::source(&e).map(|c| format!(": {c}"));
            Failure::Unreachable(format!("{e}{}", cause.unwrap_or_default()))
        };
        let response = fill(request).send().await.map_err(unreachable)?;
        let status = response.status();
        let bytes = response.bytes().await.map_err(unreachable)?;
        let answer: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        if status.is_success() {
            return Ok(answer);
        }
        let error = answer["error"].as_str().unwrap_or("no reason given");
        let details = texts(&answer["details"]);
        // Instances starting or stopping, and proxies.
        if matches!(status.as_u16(), 502..=504) {
            return Err(Failure::Unreachable(format!("{status}: {error}")));
        }
        Err(Failure::Refused {
            status: status.as_u16(),
            message: match details.is_empty() {
                true => format!("{error} ({status})"),
                false => format!("{error}: {}", details.join("; ")),
            },
        })
    }

    async fn put(&self, body: &Value, files: &[File]) -> Result<Outcome, Failure> {
        let mut put = self.put_scene(body).await?;
        if self.put_files(files).await? {
            // It may have waited for them.
            put = self.put_scene(body).await?;
        }
        let id = put["scene"]["id"].as_str().unwrap_or_default().to_string();
        let not_enabled = texts(&put["not_enabled"]);
        let mut outcome = if !not_enabled.is_empty() {
            Outcome::no("CannotRun", not_enabled.join("; "))
        } else if body["enabled"] == false {
            Outcome {
                status: "True",
                ..Outcome::no("Disabled", "in place, and disabled as wanted")
            }
        } else {
            let status = self
                .call(Method::GET, &["by-id", &id, "status"], |r| r)
                .await?;
            standing(&status)
        };
        outcome.scene_id = Some(id);
        Ok(outcome)
    }

    async fn put_scene(&self, body: &Value) -> Result<Value, Failure> {
        self.call(Method::PUT, &["managed", &self.manager], |r| {
            r.header("Content-Type", "application/json")
                .body(body.to_string())
        })
        .await
    }

    /// Uploads the files that aren't there as they are here; whether there
    /// were any.
    async fn put_files(&self, files: &[File]) -> Result<bool, Failure> {
        let mut uploaded = false;
        for of_node in files.chunk_by(|a, b| a.0 == b.0) {
            let uploads = ["managed", &self.manager, "nodes", &of_node[0].0, "uploads"];
            let there = self.call(Method::GET, &uploads, |r| r).await?;
            for (_, name, bytes) in of_node {
                let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, bytes);
                let digest = hex::encode(digest);
                let same = there
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|u| u["name"] == **name && u["sha256"] == *digest);
                if !same {
                    let path = [&uploads[..], &[name]].concat();
                    self.call(Method::PUT, &path, |r| r.body(bytes.clone()))
                        .await?;
                    uploaded = true;
                }
            }
        }
        Ok(uploaded)
    }

    async fn let_go(&self, policy: DeletionPolicy) -> Result<(), Failure> {
        let managed = ["managed", self.manager.as_str()];
        let gone = match policy {
            DeletionPolicy::Delete => self.call(Method::DELETE, &managed, |r| r).await,
            DeletionPolicy::Keep => match self.call(Method::GET, &managed, |r| r).await {
                Ok(scene) => {
                    let id = scene["id"].as_str().unwrap_or_default();
                    self.call(Method::POST, &["by-id", id, "release"], |r| r)
                        .await
                }
                Err(e) => Err(e),
            },
        };
        match gone {
            Ok(_) | Err(Failure::Refused { status: 404, .. }) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

fn texts(list: &Value) -> Vec<String> {
    let items = list.as_array().into_iter().flatten();
    items.filter_map(|v| v.as_str().map(String::from)).collect()
}

/// How an enabled scene stands, from the server's status of it.
fn standing(status: &Value) -> Outcome {
    let errors = texts(&status["errors"]).join("; ");
    let nodes = status["nodes"].as_array().map_or(&[][..], Vec::as_slice);
    let running = nodes
        .iter()
        .filter(|n| n["status"]["state"] == "RUNNING")
        .count();
    match status["state"].as_str() {
        Some("FAILED") => Outcome::no("Failed", errors),
        Some("WAITING") => Outcome::no("Waiting", format!("pre-flight checks: {errors}")),
        Some("RUNNING") if status["failed_update"].is_object() => Outcome::no(
            "UpdateFailed",
            format!(
                "it runs as it was before: {}",
                texts(&status["failed_update"]["errors"]).join("; ")
            ),
        ),
        Some("RUNNING") if running == nodes.len() => Outcome {
            status: "True",
            ..Outcome::no("Running", format!("{running} nodes run"))
        },
        Some("RUNNING") => Outcome::no(
            "Starting",
            format!("{running} of {} nodes run", nodes.len()),
        ),
        _ => {
            let nowhere = status["placement"]["problem"].as_str();
            Outcome::no("Starting", nowhere.unwrap_or("no instance runs it yet"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scene(spec: Value) -> Scene {
        serde_json::from_value(json!({
            "apiVersion": "flwrs.hyarthi.github.io/v1alpha1",
            "kind": "Scene",
            "metadata": { "name": "orders", "namespace": "apps" },
            "spec": spec,
        }))
        .unwrap()
    }

    fn sources() -> Sources {
        let secret =
            json!({ "metadata": { "name": "s" }, "data": { "pw": "aHVudGVy", "bin": "/w==" } });
        let map = json!({ "metadata": { "name": "m" }, "data": { "a": "text" } });
        Sources {
            secrets: [("s".to_string(), serde_json::from_value(secret).unwrap())].into(),
            config_maps: [("m".to_string(), serde_json::from_value(map).unwrap())].into(),
        }
    }

    #[test]
    fn a_spec_becomes_the_servers_request() {
        let mut s = scene(json!({
            "clusterName": "c",
            "nodes": {
                "in": { "plugin": "ticker", "config": { "launch_args": { "interval": "1s" } } },
                "out": {
                    "plugin": "mqtt-sink",
                    "position": [300, 0],
                    "secrets": [{ "path": "/launch_args/password", "secretKeyRef": { "name": "s", "key": "pw" } }],
                    "files": {
                        "ca.pem": { "configMapKeyRef": { "name": "m", "key": "a" } },
                        "key.pem": { "secretKeyRef": { "name": "s", "key": "bin" } },
                    },
                },
            },
            "edges": [{ "from": "in", "to": "out" }],
        }));
        let (body, files) = body(&s, &sources()).unwrap();
        assert_eq!(body["scene"]["name"], "orders");
        assert_eq!(body["enabled"], true);
        assert_eq!(body["scene_id"], Value::Null);
        assert_eq!(
            body["nodes"]["in"]["config"]["launch_args"]["interval"],
            "1s"
        );
        assert_eq!(
            body["nodes"]["out"]["config"],
            json!({ "launch_args": { "password": "hunter" } })
        );
        assert_eq!(
            body["nodes"]["out"]["position"],
            json!({ "x": 300.0, "y": 0.0 })
        );
        assert_eq!(body["edges"][0]["mapping"], Value::Null);
        let bytes: Vec<_> = files
            .iter()
            .map(|f| (f.1.as_str(), f.2.as_slice()))
            .collect();
        assert_eq!(bytes, [("ca.pem", &b"text"[..]), ("key.pem", &[0xff][..])]);

        s.status = Some(SceneStatus {
            scene_id: Some("01X".into()),
            ..Default::default()
        });
        assert_eq!(super::body(&s, &sources()).unwrap().0["scene_id"], "01X");
        // Nothing's sent while something's missing, and all of it is named.
        let problems = super::body(&s, &Sources::default()).unwrap_err();
        assert_eq!(problems.len(), 3, "{problems:?}");
    }

    #[test]
    fn values_go_where_the_pointer_says() {
        let mut config = json!({ "a": { "b": 1 }, "l": [{}] });
        for (path, fine) in [
            ("/a/c/d", true),
            ("/l/0/x~1y", true),
            ("/a/b/c", false),
            ("/l/1", false),
            ("a", false),
            ("/", false),
        ] {
            let set = set_at(&mut config, path, "v".into());
            assert_eq!(set.is_ok(), fine, "{path}: {set:?}");
        }
        assert_eq!(
            config,
            json!({ "a": { "b": 1, "c": { "d": "v" } }, "l": [{ "x/y": "v" }] })
        );
    }

    #[test]
    fn ready_once_every_node_runs() {
        let node = |state: &str| json!({ "status": { "state": state } });
        let of = |status: Value| {
            let o = standing(&status);
            (o.status, o.reason)
        };
        let running = json!({ "state": "RUNNING", "nodes": [node("RUNNING"), node("RUNNING")] });
        assert_eq!(of(running), ("True", "Running"));
        let one = json!({ "state": "RUNNING", "nodes": [node("RUNNING"), node("LAUNCHING")] });
        assert_eq!(of(one), ("False", "Starting"));
        assert_eq!(
            of(json!({ "state": "STOPPED", "nodes": [] })),
            ("False", "Starting")
        );
        let update =
            json!({ "state": "RUNNING", "nodes": [], "failed_update": { "errors": ["x"] } });
        assert_eq!(of(update), ("False", "UpdateFailed"));
        let failed = standing(&json!({ "state": "FAILED", "errors": ["a", "b"] }));
        assert_eq!((failed.reason, failed.message.as_str()), ("Failed", "a; b"));
    }
}
