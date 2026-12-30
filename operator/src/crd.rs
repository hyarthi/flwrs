//! The resources the operator manages.

use k8s_openapi::api::core::v1 as core;
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Condition;
use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// The resources' API group: a domain this project has (its pages').
pub const GROUP: &str = "flwrs.hyarthi.github.io";

/// Several flwrs instances sharing a database and a file store.
#[allow(
    clippy::duplicated_attributes,
    reason = "each printcolumn has a type_ of its own"
)]
#[derive(CustomResource, Serialize, Deserialize, Clone, Debug, JsonSchema)]
#[kube(
    group = "flwrs.hyarthi.github.io",
    version = "v1alpha1",
    kind = "FlwrsCluster",
    doc = "Several flwrs instances sharing a database and a file store",
    plural = "flwrsclusters",
    namespaced,
    status = "ClusterStatus",
    scale(
        spec_replicas_path = ".spec.instances",
        status_replicas_path = ".status.instances",
        label_selector_path = ".status.selector"
    ),
    printcolumn(
        name = "Ready",
        type_ = "string",
        json_path = ".status.conditions[?(@.type=='Ready')].status"
    ),
    printcolumn(
        name = "Instances",
        type_ = "integer",
        json_path = ".status.readyInstances"
    ),
    printcolumn(name = "Version", type_ = "string", json_path = ".status.version"),
    printcolumn(
        name = "Reason",
        type_ = "string",
        json_path = ".status.conditions[?(@.type=='Ready')].reason"
    ),
    printcolumn(
        name = "Age",
        type_ = "date",
        json_path = ".metadata.creationTimestamp"
    )
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FlwrsClusterSpec {
    /// The flwrs version to run, e.g. 0.0.1. Changing it upgrades the
    /// cluster, one instance at a time.
    pub version: String,
    /// The image, when it isn't docker.io/hyarthi/flwrs:<version>-cluster.
    pub image: Option<String>,
    #[serde(default)]
    pub image_pull_secrets: Vec<core::LocalObjectReference>,
    /// Three or more, so that a scene moves when its instance goes. An
    /// autoscaler may set it (the scale subresource).
    #[serde(default = "three")]
    #[schemars(range(min = 1))]
    pub instances: i32,
    /// The server's config file as an object, merged over what the operator
    /// sets. It must name the shared database (stores, db.main.store,
    /// director.queue_store) and file store (cluster.files).
    #[schemars(schema_with = "any_object")]
    pub config: Map<String, Value>,
    /// A Secret whose keys become files in /etc/flwrs/secrets, for the
    /// config's password_file and the like. Changing it restarts the instances.
    pub secret_name: Option<String>,
    /// Each instance's volume: its caches and node folders.
    #[serde(default)]
    pub storage: Storage,
    /// Scenes are placed by what instances request.
    #[serde(default = "default_resources")]
    pub resources: core::ResourceRequirements,
    /// GET /metrics, with the token in the Secret <name>-keys (metrics-token).
    #[serde(default)]
    pub metrics: bool,
    /// The API's and web UI's Service.
    #[serde(default)]
    pub service: ServiceOptions,
    /// A Service for plugins on other machines (the hub's port).
    pub hub_service: Option<ServiceOptions>,
    #[serde(default)]
    pub pod: PodOptions,
}

fn three() -> i32 {
    3
}

fn default_resources() -> core::ResourceRequirements {
    let quantities = |list: &[(&str, &str)]| {
        list.iter()
            .map(|(k, v)| (k.to_string(), Quantity(v.to_string())))
            .collect()
    };
    core::ResourceRequirements {
        requests: Some(quantities(&[("cpu", "500m"), ("memory", "512Mi")])),
        limits: Some(quantities(&[("memory", "2Gi")])),
        ..Default::default()
    }
}

/// An object whose keys Kubernetes keeps without knowing them.
fn any_object(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": "object",
        "x-kubernetes-preserve-unknown-fields": true
    })
}

#[derive(Serialize, Deserialize, Clone, Debug, JsonSchema)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct Storage {
    pub size: Quantity,
    /// Default: the Kubernetes cluster's default class.
    pub storage_class_name: Option<String>,
}

impl Default for Storage {
    fn default() -> Self {
        Self {
            size: Quantity("10Gi".into()),
            storage_class_name: None,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, JsonSchema)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct ServiceOptions {
    /// ClusterIP (the default), NodePort or LoadBalancer.
    #[serde(rename = "type")]
    pub service_type: Option<String>,
    pub annotations: BTreeMap<String, String>,
}

/// What the instances' pods have on top.
#[derive(Serialize, Deserialize, Clone, Debug, Default, JsonSchema)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct PodOptions {
    /// Also the instances' labels, which scenes' placement groups select by.
    pub labels: BTreeMap<String, String>,
    pub annotations: BTreeMap<String, String>,
    pub node_selector: BTreeMap<String, String>,
    pub tolerations: Vec<core::Toleration>,
    /// Default: instances on different nodes where possible.
    pub affinity: Option<core::Affinity>,
    pub topology_spread_constraints: Vec<core::TopologySpreadConstraint>,
    pub priority_class_name: Option<String>,
    pub service_account_name: Option<String>,
    /// Longer than the config's cluster.drain_timeout (60s): a stopping
    /// instance hands its scenes over first. Default: 90.
    pub termination_grace_period_seconds: Option<i64>,
    pub env: Vec<core::EnvVar>,
    /// E.g. one with plugin packages, mounted at /opt/flwrs/plugins:
    /// they're installed at each start.
    pub volumes: Vec<core::Volume>,
    pub volume_mounts: Vec<core::VolumeMount>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct ClusterStatus {
    pub observed_generation: Option<i64>,
    /// Pods there are, and how many of them are ready.
    pub instances: i32,
    pub ready_instances: i32,
    /// The version every instance runs (during an upgrade, the one before).
    pub version: Option<String>,
    /// The pods' label selector (for autoscalers).
    pub selector: Option<String>,
    pub conditions: Vec<Condition>,
}

/// A scene of a `FlwrsCluster`'s, kept as this resource says: in the web UI
/// and the API it can only be looked at.
#[allow(
    clippy::duplicated_attributes,
    reason = "each printcolumn has a type_ of its own"
)]
#[derive(CustomResource, Serialize, Deserialize, Clone, Debug, JsonSchema)]
#[kube(
    group = "flwrs.hyarthi.github.io",
    version = "v1alpha1",
    kind = "Scene",
    doc = "A scene kept on a FlwrsCluster",
    plural = "scenes",
    namespaced,
    status = "SceneStatus",
    printcolumn(name = "Cluster", type_ = "string", json_path = ".spec.clusterName"),
    printcolumn(
        name = "Ready",
        type_ = "string",
        json_path = ".status.conditions[?(@.type=='Ready')].status"
    ),
    printcolumn(
        name = "Reason",
        type_ = "string",
        json_path = ".status.conditions[?(@.type=='Ready')].reason"
    ),
    printcolumn(
        name = "Age",
        type_ = "date",
        json_path = ".metadata.creationTimestamp"
    )
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SceneSpec {
    /// The FlwrsCluster it runs on, in this namespace. It can't be changed.
    #[schemars(extend("x-kubernetes-validations" = [
        { "rule": "self == oldSelf", "message": "a scene can't change its cluster" }
    ]))]
    pub cluster_name: String,
    /// Its name in the web UI. Default: the resource's.
    pub name: Option<String>,
    #[serde(default = "yes")]
    pub enabled: bool,
    pub max_hops: Option<u32>,
    /// The scene's defaults, as in the API: mode, durable, tags, …
    #[serde(default)]
    #[schemars(schema_with = "any_object")]
    pub defaults: Map<String, Value>,
    #[serde(default)]
    #[schemars(schema_with = "any_objects")]
    pub groups: Vec<Value>,
    /// By keys of your own (letters, digits, '-', '_', '.'). A node keeps its
    /// queue and state while it keeps its key.
    #[serde(default)]
    pub nodes: BTreeMap<String, SceneNode>,
    #[serde(default)]
    pub edges: Vec<SceneEdge>,
    /// What becomes of the scene when this resource is deleted.
    #[serde(default)]
    pub deletion_policy: DeletionPolicy,
}

fn yes() -> bool {
    true
}

fn any_objects(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "type": "array", "items": any_object(generator) })
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, JsonSchema)]
pub enum DeletionPolicy {
    /// It's stopped and deleted, with its queued events.
    #[default]
    Delete,
    /// It stays and can be changed in the web UI.
    Keep,
}

#[derive(Serialize, Deserialize, Clone, Debug, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SceneNode {
    pub name: Option<String>,
    /// The id of an installed plugin.
    pub plugin: String,
    /// As in the API: launch, launch_args, runtime, …
    #[serde(default)]
    #[schemars(schema_with = "any_object")]
    pub config: Map<String, Value>,
    /// Values of the config that come from Secrets.
    #[serde(default)]
    pub secrets: Vec<SecretValue>,
    /// Files its settings name, by name.
    #[serde(default)]
    pub files: BTreeMap<String, FileSource>,
    /// Its place on the canvas, [x, y] (as an object's key, a bare `y` is
    /// `true` to kubectl's YAML). Left out, it's wherever people put it.
    pub position: Option<[f64; 2]>,
}

#[derive(Serialize, Deserialize, Clone, Debug, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SecretValue {
    /// Where it goes in the config, as a JSON pointer: /launch_args/password.
    pub path: String,
    pub secret_key_ref: core::SecretKeySelector,
}

/// One of the two.
#[derive(Serialize, Deserialize, Clone, Debug, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileSource {
    pub config_map_key_ref: Option<core::ConfigMapKeySelector>,
    pub secret_key_ref: Option<core::SecretKeySelector>,
}

#[derive(Serialize, Deserialize, Clone, Debug, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SceneEdge {
    pub name: Option<String>,
    /// The nodes' keys.
    pub from: String,
    pub to: String,
    /// As in the API: when, rules, script, …
    #[serde(default)]
    #[schemars(schema_with = "any_object")]
    pub mapping: Map<String, Value>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct SceneStatus {
    pub observed_generation: Option<i64>,
    /// The scene's id on the server.
    pub scene_id: Option<String>,
    pub conditions: Vec<Condition>,
}
