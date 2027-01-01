//! What a `FlwrsCluster` consists of in Kubernetes: worked out from its
//! spec alone, so it can be tested without a cluster. The same set-up as the
//! Helm chart's cluster (`deploy/helm/flwrs`).

use crate::crd::{FlwrsCluster, SecretProviderClass, ServiceOptions};
use k8s_openapi::api::apps::v1::StatefulSet;
use k8s_openapi::api::core::v1::{ConfigMap, Secret, Service};
use k8s_openapi::api::policy::v1::PodDisruptionBudget;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference;
use kube::{Resource, ResourceExt};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

const IMAGE: &str = "docker.io/hyarthi/flwrs";
/// Where the pods have the keys the operator made up, the Secret the spec
/// names, and the vault's files. Apart, so that no name clashes.
const KEYS_DIR: &str = "/etc/flwrs/keys";
const SECRETS_DIR: &str = "/etc/flwrs/secrets";
const STORE_DIR: &str = "/etc/flwrs/secrets-store";
/// The keys the operator makes up, in the Secret `<name>-keys`, unless they
/// come from a vault.
pub const KEYS: [&str; 4] = [
    "secret-key",
    "admin-token",
    "cluster-secret",
    "metrics-token",
];

/// Everything but the keys' Secret, which is only made once.
#[derive(Debug)]
pub struct Objects {
    pub config: ConfigMap,
    /// The vault's, when the spec describes one.
    pub provider_class: Option<SecretProviderClass>,
    pub services: Vec<Service>,
    pub budget: PodDisruptionBudget,
    pub set: StatefulSet,
}

pub fn keys_name(cluster: &FlwrsCluster) -> String {
    format!("{}-keys", cluster.name_any())
}

/// The labels that select a cluster's pods.
pub fn selector(cluster: &FlwrsCluster) -> BTreeMap<String, String> {
    [
        ("app.kubernetes.io/name", "flwrs".to_string()),
        ("app.kubernetes.io/instance", cluster.name_any()),
        ("app.kubernetes.io/managed-by", "flwrs-operator".to_string()),
    ]
    .map(|(k, v)| (k.to_string(), v))
    .into()
}

fn owner(cluster: &FlwrsCluster) -> Vec<OwnerReference> {
    cluster.controller_owner_ref(&()).into_iter().collect()
}

fn metadata(cluster: &FlwrsCluster, name: &str) -> Value {
    json!({
        "name": name,
        "namespace": cluster.namespace(),
        "labels": selector(cluster),
        "ownerReferences": owner(cluster),
    })
}

/// Whether one of the operator's keys comes from the vault.
fn in_store(cluster: &FlwrsCluster, key: &str) -> bool {
    let store = cluster.spec.secrets_store.as_ref();
    store.is_some_and(|s| s.keys.iter().any(|k| k.name() == key))
}

/// The file the pods have one of the operator's keys in.
fn key_file(cluster: &FlwrsCluster, key: &str) -> String {
    let dir = if in_store(cluster, key) {
        STORE_DIR
    } else {
        KEYS_DIR
    };
    format!("{dir}/{key}")
}

/// The Secret with the keys `old` doesn't have yet made up. `None`: it has
/// them all.
pub fn keys(cluster: &FlwrsCluster, old: Option<&Secret>) -> Option<Secret> {
    let has = |key: &str| {
        old.and_then(|s| s.data.as_ref())
            .and_then(|d| d.get(key))
            .is_some_and(|v| !v.0.is_empty())
    };
    let missing: BTreeMap<&str, String> = KEYS
        .into_iter()
        .filter(|key| !has(key) && !in_store(cluster, key))
        .map(|key| (key, random()))
        .collect();
    (!missing.is_empty()).then(|| {
        typed(json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": metadata(cluster, &keys_name(cluster)),
            "stringData": missing,
        }))
    })
}

fn random() -> String {
    let mut bytes = [0u8; 32];
    aws_lc_rs::rand::fill(&mut bytes).expect("the system has randomness");
    hex::encode(bytes)
}

/// The server's config: the operator's part, the spec's over it. `Err`: what
/// a cluster needs and the spec doesn't have, or sets and may not.
pub fn config(cluster: &FlwrsCluster) -> Result<String, Vec<String>> {
    let spec = &cluster.spec;
    let mut config = json!({
        "http": {
            "host": "0.0.0.0", "port": 8080,
            "auth": { "secret_key_file": key_file(cluster, "secret-key") },
        },
        "logging": {
            "format": "PLAIN", "level": "INFO",
            "sinks": [{ "sink_type": "CONSOLE" }],
        },
        "hub": { "host": "0.0.0.0", "port": 7400 },
        "plugins": {
            "dir": "/data/plugins", "state_dir": "/data/state",
            "install_dir": "/opt/flwrs/plugins", "allow_upload": true,
            "admin_token_file": key_file(cluster, "admin-token"),
        },
        "director": {
            "spool_dir": "/data/scenes", "nodes_dir": "/data/nodes", "files_dir": "/data/files",
        },
        "blobs": { "dir": "/data/blobs" },
        "capabilities": { "probes_dir": "/opt/flwrs/probes" },
        "cluster": {
            "enabled": true,
            "labels_file": "/etc/flwrs/podinfo/labels",
            "secret_file": key_file(cluster, "cluster-secret"),
            "internal": { "host": "0.0.0.0", "port": 7402 },
            "remote_plugins": { "redirect": false },
        },
    });
    if spec.metrics {
        config["telemetry"] =
            json!({ "prometheus": { "token_file": key_file(cluster, "metrics-token") } });
    }
    merge(&mut config, &Value::Object(spec.config.clone()));

    let mut problems = vec![];
    let text = |at: &str| config.pointer(at).and_then(Value::as_str);
    match text("/db/main/store") {
        None => problems.push(
            "config needs a shared database: stores.<name>, and db.main.store naming it".into(),
        ),
        Some(store) => {
            let known = config["stores"].get(store).is_some_and(|s| s.is_object());
            if !known {
                problems.push(format!(
                    "config.db.main.store names {store:?}, which config.stores doesn't have"
                ));
            }
        }
    }
    if text("/director/queue_store").is_none() {
        problems.push("config.director.queue_store must name a store every instance shares".into());
    }
    if text("/cluster/files/type").is_none() {
        problems.push("config.cluster.files is needed: a file store every instance shares".into());
    }
    // The ports and paths the pods are made for, and the keys the operator
    // itself reaches the cluster with.
    for (at, fixed) in [
        ("/http/port", json!(8080)),
        ("/hub/port", json!(7400)),
        ("/cluster/internal/port", json!(7402)),
        ("/cluster/enabled", json!(true)),
        (
            "/http/auth/secret_key_file",
            json!(key_file(cluster, "secret-key")),
        ),
        (
            "/plugins/admin_token_file",
            json!(key_file(cluster, "admin-token")),
        ),
    ] {
        if config.pointer(at) != Some(&fixed) {
            let key = at[1..].replace('/', ".");
            problems.push(format!("config.{key} is the operator's: leave it out"));
        }
    }
    for (at, key) in [
        ("/http/auth/secret_key", "secret-key"),
        ("/plugins/admin_token", "admin-token"),
    ] {
        if config.pointer(at).is_some() {
            problems.push(format!(
                "config.{} is the operator's: leave it out, and put a key of your own in the Secret {} ({key})",
                at[1..].replace('/', "."),
                keys_name(cluster),
            ));
        }
    }
    if config.pointer("/cluster/instance_id").is_some() {
        problems.push("config.cluster.instance_id is each pod's name: leave it out".into());
    }
    if !problems.is_empty() {
        return Err(problems);
    }
    let text = toml::to_string(&config).map_err(|e| vec![format!("config: {e}")])?;
    Ok(format!(
        "# Made by flwrs-operator from the FlwrsCluster.\n{text}"
    ))
}

/// The SecretProviderClass the spec describes, if the operator is to make
/// one. `Err`: what `secretsStore` lacks.
fn provider_class(cluster: &FlwrsCluster) -> Result<Option<SecretProviderClass>, Vec<String>> {
    let Some(store) = &cluster.spec.secrets_store else {
        return Ok(None);
    };
    let ways = [
        store.secret_provider_class.is_some(),
        store.provider.is_some(),
        !store.volume_attributes.is_empty(),
    ];
    let mut problems = vec![];
    if ways.into_iter().filter(|way| *way).count() != 1 {
        problems.push(
            "secretsStore needs one of secretProviderClass (yours), provider (with parameters: the operator makes one) and volumeAttributes (another CSI driver)".into(),
        );
    }
    if store.provider.is_none() && !store.parameters.is_empty() {
        problems.push("secretsStore.parameters go with secretsStore.provider".into());
    }
    let mut parameters = BTreeMap::new();
    for (name, value) in &store.parameters {
        // Every parameter is text to the providers, lists and maps as YAML.
        let text = match value {
            Value::Null => continue,
            Value::String(text) => text.clone(),
            Value::Array(_) | Value::Object(_) => match yaml_serde::to_string(value) {
                Ok(text) => text,
                Err(e) => {
                    problems.push(format!("secretsStore.parameters.{name}: {e}"));
                    continue;
                }
            },
            other => other.to_string(),
        };
        parameters.insert(name.clone(), text);
    }
    if !problems.is_empty() {
        return Err(problems);
    }
    Ok(store.provider.as_ref().map(|provider| {
        typed(json!({
            "apiVersion": "secrets-store.csi.x-k8s.io/v1",
            "kind": "SecretProviderClass",
            "metadata": metadata(cluster, &cluster.name_any()),
            "spec": { "provider": provider, "parameters": parameters },
        }))
    }))
}

/// `over` into `base`: objects key by key, anything else replaced, `null`
/// taken away (TOML has none).
fn merge(base: &mut Value, over: &Value) {
    let (Some(base), Value::Object(over)) = (base.as_object_mut(), over) else {
        return;
    };
    for (key, value) in over {
        match value {
            Value::Null => {
                base.remove(key);
            }
            Value::Object(_) => {
                let slot = base.entry(key).or_insert_with(|| Value::Object(Map::new()));
                if !slot.is_object() {
                    *slot = Value::Object(Map::new());
                }
                merge(slot, value);
            }
            _ => {
                base.insert(key.clone(), value.clone());
            }
        }
    }
}

fn sha256(parts: impl IntoIterator<Item = impl AsRef<[u8]>>) -> String {
    let mut digest = aws_lc_rs::digest::Context::new(&aws_lc_rs::digest::SHA256);
    for part in parts {
        let part = part.as_ref();
        digest.update(&(part.len() as u64).to_le_bytes());
        digest.update(part);
    }
    hex::encode(digest.finish())
}

/// What a Secret holds, as a digest: pods restart when it changes.
pub fn secret_digest(secret: Option<&Secret>) -> String {
    let data = secret.and_then(|s| s.data.as_ref());
    sha256(
        data.into_iter()
            .flatten()
            .flat_map(|(k, v)| [k.as_bytes(), v.0.as_slice()]),
    )
}

fn typed<T: DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).expect("the operator's own objects are well-formed")
}

/// `secrets`: a digest of the Secrets the pods use.
pub fn objects(cluster: &FlwrsCluster, secrets: &str) -> Result<Objects, Vec<String>> {
    let name = cluster.name_any();
    let (config, provider_class) = match (config(cluster), provider_class(cluster)) {
        (Ok(config), Ok(class)) => (config, class),
        (config, class) => {
            let problems = [config.err(), class.err()];
            return Err(problems.into_iter().flatten().flatten().collect());
        }
    };
    // Other parameters are other secrets, or other versions of them.
    let store = json!(cluster.spec.secrets_store).to_string();
    let digest = sha256([config.as_str(), secrets, &store]);
    let internal = format!("{name}-internal");
    let service = |name: &str, options: &ServiceOptions, port: Value| -> Service {
        let mut metadata = metadata(cluster, name);
        metadata["annotations"] = json!(options.annotations);
        typed(json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": metadata,
            "spec": {
                "type": options.service_type.as_deref().unwrap_or("ClusterIP"),
                "selector": selector(cluster),
                "ports": [port],
            },
        }))
    };
    let mut services = vec![
        // The API and web UI: any ready instance answers for all.
        service(
            &name,
            &cluster.spec.service,
            json!({ "name": "http", "port": 8080, "targetPort": "http" }),
        ),
        // The StatefulSet's own, and the instances' channel.
        typed(json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": metadata(cluster, &internal),
            "spec": {
                "clusterIP": "None",
                "publishNotReadyAddresses": true,
                "selector": selector(cluster),
                "ports": [
                    { "name": "internal-tcp", "port": 7402, "protocol": "TCP" },
                    { "name": "internal-udp", "port": 7402, "protocol": "UDP" },
                ],
            },
        })),
    ];
    if let Some(options) = &cluster.spec.hub_service {
        services.push(service(
            &hub_name(cluster),
            options,
            json!({ "name": "hub", "port": 7400, "targetPort": "hub" }),
        ));
    }
    Ok(Objects {
        set: stateful_set(cluster, &internal, &digest),
        config: typed(json!({
            "apiVersion": "v1",
            "kind": "ConfigMap",
            "metadata": metadata(cluster, &name),
            "data": { "config.toml": config },
        })),
        provider_class,
        services,
        budget: typed(json!({
            "apiVersion": "policy/v1",
            "kind": "PodDisruptionBudget",
            "metadata": metadata(cluster, &name),
            "spec": { "maxUnavailable": 1, "selector": { "matchLabels": selector(cluster) } },
        })),
    })
}

pub fn hub_name(cluster: &FlwrsCluster) -> String {
    format!("{}-hub", cluster.name_any())
}

fn stateful_set(cluster: &FlwrsCluster, internal: &str, digest: &str) -> StatefulSet {
    let spec = &cluster.spec;
    let pod = &spec.pod;
    let selector = selector(cluster);
    let image = spec
        .image
        .clone()
        .unwrap_or_else(|| format!("{IMAGE}:{}-cluster", spec.version));

    let mut labels = pod.labels.clone();
    labels.extend(selector.clone());
    let mut annotations = pod.annotations.clone();
    annotations.insert(format!("{}/config", crate::crd::GROUP), digest.into());

    let field = |var: &str, path: &str| json!({ "name": var, "valueFrom": { "fieldRef": { "apiVersion": "v1", "fieldPath": path } } });
    // What an instance may use, for placing scenes by load. A limit that
    // isn't set reads as the node's allocatable amount.
    let resource = |var: &str, resource: &str, divisor: &str| {
        json!({ "name": var, "valueFrom": { "resourceFieldRef": {
            "containerName": "flwrs", "resource": resource, "divisor": divisor,
        } } })
    };
    let mut env = vec![
        field("FLWRS_INSTANCE_ID", "metadata.name"),
        field("FLWRS_CLUSTER_ADVERTISE", "status.podIP"),
        resource("FLWRS_CPU_REQUEST_MILLICORES", "requests.cpu", "1m"),
        resource("FLWRS_CPU_LIMIT_MILLICORES", "limits.cpu", "1m"),
        resource("FLWRS_MEMORY_REQUEST_BYTES", "requests.memory", "1"),
        resource("FLWRS_MEMORY_LIMIT_BYTES", "limits.memory", "1"),
    ];
    env.extend(pod.env.iter().map(|e| json!(e)));

    let mut volumes = vec![
        json!({ "name": "config", "configMap": { "name": cluster.name_any() } }),
        json!({ "name": "keys", "secret": { "secretName": keys_name(cluster), "defaultMode": 0o440 } }),
        // The pod's labels, kept up to date by Kubernetes ([cluster] labels_file).
        json!({ "name": "podinfo", "downwardAPI": { "items": [
            { "path": "labels", "fieldRef": { "apiVersion": "v1", "fieldPath": "metadata.labels" } },
        ] } }),
        json!({ "name": "tmp", "emptyDir": {} }),
    ];
    if let Some(name) = &spec.secret_name {
        volumes.push(
            json!({ "name": "secrets", "secret": { "secretName": name, "defaultMode": 0o440 } }),
        );
    }
    if let Some(store) = &spec.secrets_store {
        let mut attributes = store.volume_attributes.clone();
        if attributes.is_empty() {
            let class = store.secret_provider_class.clone();
            attributes.insert(
                "secretProviderClass".into(),
                class.unwrap_or_else(|| cluster.name_any()),
            );
        }
        volumes.push(json!({ "name": "secrets-store", "csi": {
            "driver": store.driver, "readOnly": true, "volumeAttributes": attributes,
        } }));
    }
    volumes.extend(pod.volumes.iter().map(|v| json!(v)));
    let mut mounts = vec![
        json!({ "name": "config", "mountPath": "/etc/flwrs/config.toml", "subPath": "config.toml", "readOnly": true }),
        json!({ "name": "keys", "mountPath": KEYS_DIR, "readOnly": true }),
        json!({ "name": "podinfo", "mountPath": "/etc/flwrs/podinfo", "readOnly": true }),
        json!({ "name": "data", "mountPath": "/data" }),
        json!({ "name": "tmp", "mountPath": "/tmp" }),
    ];
    if spec.secret_name.is_some() {
        mounts.push(json!({ "name": "secrets", "mountPath": SECRETS_DIR, "readOnly": true }));
    }
    if spec.secrets_store.is_some() {
        mounts.push(json!({ "name": "secrets-store", "mountPath": STORE_DIR, "readOnly": true }));
    }
    mounts.extend(pod.volume_mounts.iter().map(|m| json!(m)));

    let affinity = pod.affinity.as_ref().map_or_else(
        || {
            json!({ "podAntiAffinity": { "preferredDuringSchedulingIgnoredDuringExecution": [{
                "weight": 100,
                "podAffinityTerm": {
                    "topologyKey": "kubernetes.io/hostname",
                    "labelSelector": { "matchLabels": selector },
                },
            }] } })
        },
        |a| json!(a),
    );
    let probe = |path: &str, period: i32, failures: i32| {
        json!({
            "httpGet": { "path": path, "port": "http" },
            "periodSeconds": period, "failureThreshold": failures,
        })
    };
    typed(json!({
        "apiVersion": "apps/v1",
        "kind": "StatefulSet",
        "metadata": metadata(cluster, &cluster.name_any()),
        "spec": {
            "serviceName": internal,
            "replicas": spec.instances,
            // Instances join on their own: no need to start in order. An
            // upgrade still takes one at a time, each ready (joined, its
            // databases answering) before the next stops.
            "podManagementPolicy": "Parallel",
            "updateStrategy": { "type": "RollingUpdate" },
            "minReadySeconds": 5,
            "selector": { "matchLabels": selector },
            "template": {
                "metadata": { "labels": labels, "annotations": annotations },
                "spec": {
                    "automountServiceAccountToken": false,
                    "serviceAccountName": pod.service_account_name,
                    "priorityClassName": pod.priority_class_name,
                    "terminationGracePeriodSeconds": pod.termination_grace_period_seconds.unwrap_or(90),
                    "imagePullSecrets": spec.image_pull_secrets,
                    "nodeSelector": pod.node_selector,
                    "tolerations": pod.tolerations,
                    "affinity": affinity,
                    "topologySpreadConstraints": pod.topology_spread_constraints,
                    "securityContext": {
                        "runAsNonRoot": true, "runAsUser": 10001, "runAsGroup": 10001,
                        "fsGroup": 10001, "fsGroupChangePolicy": "OnRootMismatch",
                        "seccompProfile": { "type": "RuntimeDefault" },
                    },
                    "containers": [{
                        "name": "flwrs",
                        "image": image,
                        "env": env,
                        "ports": [
                            { "name": "http", "containerPort": 8080, "protocol": "TCP" },
                            { "name": "hub", "containerPort": 7400, "protocol": "TCP" },
                            { "name": "internal-tcp", "containerPort": 7402, "protocol": "TCP" },
                            { "name": "internal-udp", "containerPort": 7402, "protocol": "UDP" },
                        ],
                        // A first start may install plugins: 5 minutes.
                        "startupProbe": probe("/api/health/ready", 5, 60),
                        "readinessProbe": probe("/api/health/ready", 5, 3),
                        "livenessProbe": probe("/api/health/live", 10, 6),
                        "resources": spec.resources,
                        "securityContext": {
                            "allowPrivilegeEscalation": false,
                            "readOnlyRootFilesystem": true,
                            "capabilities": { "drop": ["ALL"] },
                        },
                        "volumeMounts": mounts,
                    }],
                    "volumes": volumes,
                },
            },
            "volumeClaimTemplates": [{
                "apiVersion": "v1",
                "kind": "PersistentVolumeClaim",
                "metadata": { "name": "data", "labels": selector },
                "spec": {
                    "accessModes": ["ReadWriteOnce"],
                    "storageClassName": spec.storage.storage_class_name,
                    "resources": { "requests": { "storage": spec.storage.size } },
                },
            }],
        },
    }))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn cluster(spec: Value) -> FlwrsCluster {
        let mut full = json!({
            "version": "1.2.3",
            "config": {
                "stores": { "pg": { "backend": "postgres", "url": "postgres://x", "max_connections": 20 } },
                "db": { "main": { "store": "pg" } },
                "director": { "queue_store": "pg" },
                "cluster": { "files": { "type": "local", "root": "/shared" } },
            },
        });
        merge(&mut full, &spec);
        serde_json::from_value(json!({
            "apiVersion": "flwrs.hyarthi.github.io/v1alpha1", "kind": "FlwrsCluster",
            "metadata": { "name": "demo", "namespace": "apps", "uid": "u1" },
            "spec": full,
        }))
        .unwrap()
    }

    #[test]
    fn the_config_is_merged_toml() {
        let mut c = cluster(json!({ "metrics": true, "config": {
            "logging": { "level": "DEBUG" },
        } }));
        let without = json!({ "allow_upload": null });
        c.spec.config.insert("plugins".into(), without);
        let parsed: toml::Table = config(&c).unwrap().parse().unwrap();
        assert_eq!(parsed["logging"]["level"].as_str(), Some("DEBUG"));
        assert_eq!(parsed["logging"]["format"].as_str(), Some("PLAIN"));
        assert!(parsed["plugins"].get("allow_upload").is_none());
        let pg = &parsed["stores"]["pg"];
        assert_eq!(pg["max_connections"].as_integer(), Some(20));
        assert_eq!(
            parsed["telemetry"]["prometheus"]["token_file"].as_str(),
            Some("/etc/flwrs/keys/metrics-token")
        );
        assert_eq!(
            parsed["http"]["auth"]["secret_key_file"].as_str(),
            Some("/etc/flwrs/keys/secret-key")
        );
    }

    #[test]
    fn what_a_cluster_cant_run_with_is_refused() {
        let problems = |spec| config(&cluster(spec)).unwrap_err().join("\n");
        let none = problems(json!({ "config": {
            "stores": null, "db": null, "director": null, "cluster": null,
        } }));
        for part in ["shared database", "queue_store", "cluster.files"] {
            assert!(none.contains(part), "{none}");
        }
        let other = problems(json!({ "config": {
            "db": { "main": { "store": "nope" } },
            "http": { "port": 80, "auth": { "secret_key": "mine" } },
            "plugins": { "admin_token_file": "/mine" },
            "cluster": { "instance_id": "me" },
        } }));
        for part in [
            "\"nope\"",
            "config.http.port",
            "instance_id",
            "config.http.auth.secret_key ",
            "config.plugins.admin_token_file",
        ] {
            assert!(other.contains(part), "{other}");
        }
    }

    #[test]
    fn keys_are_made_once() {
        let c = cluster(json!({}));
        let made = keys(&c, None).unwrap();
        assert_eq!(made.string_data.as_ref().unwrap().len(), KEYS.len());
        // As Kubernetes gives it back.
        let mut stored: Secret = serde_json::from_value(json!({})).unwrap();
        stored.data = Some(
            made.string_data
                .unwrap()
                .into_iter()
                .map(|(k, v)| (k, k8s_openapi::ByteString(v.into_bytes())))
                .collect(),
        );
        assert!(keys(&c, Some(&stored)).is_none());
        stored.data.as_mut().unwrap().remove("metrics-token");
        let more = keys(&c, Some(&stored)).unwrap().string_data.unwrap();
        assert_eq!(more.keys().collect::<Vec<_>>(), ["metrics-token"]);
    }

    #[test]
    fn secrets_may_come_from_a_vault() {
        let with = |store: Value| {
            let c = cluster(json!({ "metrics": true }));
            let mut spec = json!(c.spec);
            spec["secretsStore"] = store;
            cluster(spec)
        };
        let volume = |o: &Objects| {
            let pod = o.set.spec.clone().unwrap().template.spec.unwrap();
            let mounts = pod.containers[0].volume_mounts.clone().unwrap();
            let mount = mounts.iter().find(|m| m.name == "secrets-store").unwrap();
            assert_eq!(mount.mount_path, "/etc/flwrs/secrets-store");
            let mut volumes = pod.volumes.unwrap().into_iter();
            volumes
                .find(|v| v.name == "secrets-store")
                .unwrap()
                .csi
                .unwrap()
        };

        // One the operator makes, with a key of its own there.
        let vault = json!({
            "provider": "vault", "keys": ["cluster-secret"],
            "parameters": {
                "roleName": "flwrs", "usePodIdentity": true, "left": null,
                "objects": [{ "objectName": "cluster-secret", "secretPath": "a/b" }],
            },
        });
        let c = with(vault.clone());
        let o = objects(&c, "s").unwrap();
        let class = o.provider_class.as_ref().unwrap();
        assert_eq!(class.metadata.name.as_deref(), Some("demo"));
        assert_eq!(class.metadata.owner_references.as_ref().unwrap().len(), 1);
        assert_eq!(class.spec.provider.as_deref(), Some("vault"));
        let p = &class.spec.parameters;
        assert_eq!((p.len(), p["roleName"].as_str()), (3, "flwrs"));
        assert_eq!(p["usePodIdentity"], "true");
        let listed: Value = yaml_serde::from_str(&p["objects"]).unwrap();
        assert_eq!(listed, vault["parameters"]["objects"]);
        let csi = volume(&o);
        assert_eq!(csi.driver, "secrets-store.csi.k8s.io");
        assert_eq!(
            csi.volume_attributes.unwrap()["secretProviderClass"],
            "demo"
        );
        let parsed: toml::Table = config(&c).unwrap().parse().unwrap();
        let file = |v: &toml::Value| v.as_str().unwrap().to_string();
        assert_eq!(
            file(&parsed["cluster"]["secret_file"]),
            "/etc/flwrs/secrets-store/cluster-secret"
        );
        assert_eq!(
            file(&parsed["telemetry"]["prometheus"]["token_file"]),
            "/etc/flwrs/keys/metrics-token"
        );
        // That one isn't made up.
        let made = keys(&c, None).unwrap().string_data.unwrap();
        assert_eq!(made.len(), 3);
        assert!(!made.contains_key("cluster-secret"));
        // Another version of a secret restarts the pods.
        let mut other = vault;
        other["parameters"]["objects"][0]["secretPath"] = json!("a/c");
        assert_ne!(objects(&with(other), "s").unwrap().set, o.set);

        // One of the user's, and a driver that takes none.
        let o = objects(&with(json!({ "secretProviderClass": "mine" })), "s").unwrap();
        assert!(o.provider_class.is_none());
        let attributes = volume(&o).volume_attributes.unwrap();
        assert_eq!(attributes["secretProviderClass"], "mine");
        let own = json!({ "driver": "csi.example.com", "volumeAttributes": { "a": "b" } });
        let csi = volume(&objects(&with(own), "s").unwrap());
        assert_eq!(csi.volume_attributes.unwrap().len(), 1);
        assert_eq!(csi.driver, "csi.example.com");

        for (wrong, part) in [
            (json!({}), "needs one of"),
            (
                json!({ "provider": "aws", "secretProviderClass": "mine" }),
                "needs one of",
            ),
            (
                json!({ "secretProviderClass": "mine", "parameters": { "a": "b" } }),
                "go with",
            ),
        ] {
            let problems = objects(&with(wrong), "s").unwrap_err().join("; ");
            assert!(problems.contains(part), "{problems}");
        }
    }

    #[test]
    fn the_pods_follow_the_spec() {
        let c = cluster(json!({
            "instances": 5, "secretName": "mine", "hubService": { "type": "NodePort" },
            "pod": { "labels": { "zone": "a", "app.kubernetes.io/name": "other" },
                     "env": [{ "name": "X", "value": "1" }] },
        }));
        let o = objects(&c, "s1").unwrap();
        let spec = o.set.spec.clone().unwrap();
        assert_eq!(spec.replicas, Some(5));
        let template = spec.template;
        let labels = template.metadata.as_ref().unwrap().labels.clone().unwrap();
        assert_eq!(labels["zone"], "a");
        // The selector's own can't be taken over.
        assert_eq!(labels["app.kubernetes.io/name"], "flwrs");
        let container = &template.spec.as_ref().unwrap().containers[0];
        assert_eq!(
            container.image.as_deref(),
            Some("docker.io/hyarthi/flwrs:1.2.3-cluster")
        );
        assert_eq!(container.env.as_ref().unwrap().last().unwrap().name, "X");
        assert_eq!(o.services.len(), 3);
        assert_eq!(
            o.set.metadata.owner_references.as_ref().unwrap()[0].uid,
            "u1"
        );
        // A changed secret or config restarts the pods; nothing else does.
        let again = objects(&c, "s1").unwrap().set;
        assert_eq!(again, o.set);
        assert_ne!(objects(&c, "s2").unwrap().set, o.set);
    }
}
