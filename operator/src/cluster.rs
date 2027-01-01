//! Keeps a `FlwrsCluster`'s objects as its spec says, and its status as they
//! are.

use crate::crd::{ClusterStatus, FlwrsCluster, SecretProviderClass};
use crate::objects;
use futures_util::StreamExt;
use k8s_openapi::api::apps::v1::StatefulSet;
use k8s_openapi::api::core::v1::{ConfigMap, Secret, Service};
use k8s_openapi::api::policy::v1::PodDisruptionBudget;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{Condition, Time};
use kube::api::{DeleteParams, Patch, PatchParams};
use kube::runtime::controller::{Action, Controller};
use kube::runtime::watcher;
use kube::{Api, Client, Resource, ResourceExt};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use std::fmt::Debug;
use std::sync::Arc;
use std::time::Duration;

pub const MANAGER: &str = "flwrs-operator";
/// How often a cluster is looked at with nothing to say it changed: the
/// Secret its spec names isn't watched.
const RECHECK: Duration = Duration::from_secs(60);

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("{0}")]
    Kube(#[from] kube::Error),
    #[error("{0} {1} is there already and isn't this cluster's")]
    Foreign(String, String),
    #[error(
        "secretsStore.provider: this Kubernetes cluster has no SecretProviderClass resources; install the Secrets Store CSI driver (or your cloud's add-on)"
    )]
    NoSecretsStore,
}

/// The resources of a kind, everywhere or in the one namespace watched.
pub fn watched<K>(client: &Client, namespace: Option<&str>) -> Api<K>
where
    K: Resource<Scope = kube::core::NamespaceResourceScope, DynamicType = ()>,
{
    match namespace {
        Some(ns) => Api::namespaced(client.clone(), ns),
        None => Api::all(client.clone()),
    }
}

/// Runs until the process is told to stop. `namespace`: only there.
pub async fn run(client: Client, namespace: Option<&str>) {
    let ours = watcher::Config::default().labels("app.kubernetes.io/managed-by=flwrs-operator");
    Controller::new(
        watched::<FlwrsCluster>(&client, namespace),
        watcher::Config::default(),
    )
    .owns(watched::<StatefulSet>(&client, namespace), ours.clone())
    .owns(watched::<ConfigMap>(&client, namespace), ours.clone())
    .owns(watched::<Service>(&client, namespace), ours.clone())
    .owns(
        watched::<PodDisruptionBudget>(&client, namespace),
        ours.clone(),
    )
    .owns(watched::<Secret>(&client, namespace), ours)
    .shutdown_on_signal()
    .run(reconcile, on_error, Arc::new(client))
    .for_each(|result| async move {
        match result {
            Ok((cluster, _)) => log::debug!("reconciled {cluster}"),
            Err(e) => log::debug!("reconcile: {e}"),
        }
    })
    .await;
}

fn on_error(cluster: Arc<FlwrsCluster>, error: &Error, _: Arc<Client>) -> Action {
    log::warn!("{}: {error}", describe(&cluster));
    Action::requeue(Duration::from_secs(15))
}

fn describe(cluster: &FlwrsCluster) -> String {
    format!(
        "FlwrsCluster {}/{}",
        cluster.namespace().unwrap_or_default(),
        cluster.name_any()
    )
}

async fn reconcile(cluster: Arc<FlwrsCluster>, client: Arc<Client>) -> Result<Action, Error> {
    if cluster.metadata.deletion_timestamp.is_some() {
        // Its objects go with it (owner references); the volumes stay.
        return Ok(Action::await_change());
    }
    let outcome = apply(&cluster, &client).await;
    let (set, problem) = match &outcome {
        Ok(Applied::Set(set)) => (Some(set.as_ref()), None),
        Ok(Applied::Refused(problems, set)) => {
            (set.as_deref(), Some(("InvalidSpec", problems.join("; "))))
        }
        Err(e) => (None, Some(("Error", e.to_string()))),
    };
    let status = status(&cluster, set, problem);
    // Unknown while an error lasts: the counts stay as they were.
    let status = match (&outcome, &cluster.status) {
        (Err(_), Some(old)) => ClusterStatus {
            conditions: status.conditions,
            ..old.clone()
        },
        _ => status,
    };
    if cluster.status.as_ref() != Some(&status) {
        for condition in &status.conditions {
            log::info!(
                "{}: {}={} ({}): {}",
                describe(&cluster),
                condition.type_,
                condition.status,
                condition.reason,
                condition.message
            );
        }
        let clusters: Api<FlwrsCluster> = namespaced(&*cluster, &client);
        clusters
            .patch_status(
                &cluster.name_any(),
                &PatchParams::default(),
                &Patch::Merge(json!({ "status": status })),
            )
            .await?;
    }
    outcome.map(|_| Action::requeue(RECHECK))
}

enum Applied {
    Set(Box<StatefulSet>),
    /// The spec has problems: what runs goes on as it was.
    Refused(Vec<String>, Option<Box<StatefulSet>>),
}

async fn apply(cluster: &FlwrsCluster, client: &Client) -> Result<Applied, Error> {
    let secrets: Api<Secret> = namespaced(cluster, client);
    let keys_name = objects::keys_name(cluster);
    let mut keys = secrets.get_opt(&keys_name).await?;
    if let Some(more) = objects::keys(cluster, keys.as_ref()) {
        // A merge: the keys it has stay whoever set them.
        keys = Some(match &keys {
            None => secrets.create(&Default::default(), &more).await?,
            Some(_) => {
                let patch = json!({ "stringData": more.string_data });
                secrets
                    .patch(&keys_name, &PatchParams::default(), &Patch::Merge(patch))
                    .await?
            }
        });
    }
    let mut problems = vec![];
    let named = match &cluster.spec.secret_name {
        None => None,
        Some(name) => {
            let secret = secrets.get_opt(name).await?;
            if secret.is_none() {
                problems.push(format!("secretName: there's no Secret {name}"));
            }
            secret
        }
    };
    let digest = objects::secret_digest(keys.as_ref()) + &objects::secret_digest(named.as_ref());
    let wanted = match objects::objects(cluster, &digest) {
        Ok(wanted) if problems.is_empty() => wanted,
        other => {
            problems.extend(other.err().unwrap_or_default());
            let sets: Api<StatefulSet> = namespaced(cluster, client);
            let set = sets.get_opt(&cluster.name_any()).await?;
            return Ok(Applied::Refused(problems, set.map(Box::new)));
        }
    };
    // First: without it, the config would name files the pods don't have.
    match &wanted.provider_class {
        Some(class) => match put(cluster, client, class).await {
            Err(Error::Kube(kube::Error::Api(e))) if e.code == 404 => {
                return Err(Error::NoSecretsStore);
            }
            done => drop(done?),
        },
        // One from before. Without the right to look (roles of the user's own,
        // from before this was there), the operator hasn't made one.
        None => match drop_owned::<SecretProviderClass>(cluster, client, &cluster.name_any()).await
        {
            Err(Error::Kube(kube::Error::Api(e))) if e.code == 403 => {}
            done => done?,
        },
    }
    put(cluster, client, &wanted.config).await?;
    for service in &wanted.services {
        put(cluster, client, service).await?;
    }
    if cluster.spec.hub_service.is_none() {
        drop_owned::<Service>(cluster, client, &objects::hub_name(cluster)).await?;
    }
    put(cluster, client, &wanted.budget).await?;
    let set = put(cluster, client, &wanted.set).await?;
    Ok(Applied::Set(Box::new(set)))
}

/// The resources of a kind beside this one.
pub fn namespaced<K>(beside: &impl ResourceExt, client: &Client) -> Api<K>
where
    K: Resource<Scope = kube::core::NamespaceResourceScope, DynamicType = ()>,
{
    let namespace = beside.namespace().unwrap_or_default();
    Api::namespaced(client.clone(), &namespace)
}

fn is_ours(cluster: &FlwrsCluster, object: &impl Resource<DynamicType = ()>) -> bool {
    object
        .owner_references()
        .iter()
        .any(|o| Some(&o.uid) == cluster.metadata.uid.as_ref())
}

/// The object as wanted (server-side apply: what others set beside it
/// stays). One of the name that isn't the cluster's is left alone.
async fn put<K>(cluster: &FlwrsCluster, client: &Client, wanted: &K) -> Result<K, Error>
where
    K: Resource<Scope = kube::core::NamespaceResourceScope, DynamicType = ()>
        + Clone
        + Debug
        + Serialize
        + DeserializeOwned,
{
    let api: Api<K> = namespaced(cluster, client);
    let name = wanted.name_any();
    if let Some(there) = api.get_opt(&name).await?
        && !is_ours(cluster, &there)
    {
        return Err(Error::Foreign(K::kind(&()).into_owned(), name));
    }
    let params = PatchParams::apply(MANAGER).force();
    Ok(api.patch(&name, &params, &Patch::Apply(wanted)).await?)
}

async fn drop_owned<K>(cluster: &FlwrsCluster, client: &Client, name: &str) -> Result<(), Error>
where
    K: Resource<Scope = kube::core::NamespaceResourceScope, DynamicType = ()>
        + Clone
        + Debug
        + DeserializeOwned,
{
    let api: Api<K> = namespaced(cluster, client);
    if let Some(there) = api.get_opt(name).await?
        && is_ours(cluster, &there)
    {
        api.delete(name, &DeleteParams::default()).await?;
    }
    Ok(())
}

/// The status: `Ready` once every instance runs what the spec says.
fn status(
    cluster: &FlwrsCluster,
    set: Option<&StatefulSet>,
    problem: Option<(&str, String)>,
) -> ClusterStatus {
    let wanted = cluster.spec.instances;
    let there = set.and_then(|s| s.status.clone()).unwrap_or_default();
    // Kubernetes hasn't looked at the latest StatefulSet yet.
    let seen = set.is_some_and(|s| there.observed_generation == s.metadata.generation);
    let up = there.ready_replicas.unwrap_or(0);
    // Ready for a while (minReadySeconds). Kubernetes takes instances that
    // aren't yet for broken ones and replaces them all at once, so a cluster
    // that isn't settled mustn't look ready for its next change.
    let settled = there.available_replicas.unwrap_or(0);
    let updated = there.updated_replicas.unwrap_or(0);
    let rolled_out = seen && updated == wanted && there.replicas == wanted && settled == wanted;
    let (state, reason, message) = match problem {
        Some((reason, message)) => ("False", reason, message),
        None if rolled_out => (
            "True",
            "AllReady",
            format!("{settled} instances run {}", cluster.spec.version),
        ),
        None if seen && updated == wanted && there.replicas == wanted => (
            "False",
            "Waiting",
            format!("{settled} of {wanted} instances are ready and settled"),
        ),
        None => (
            "False",
            "RollingOut",
            format!("{updated} of {wanted} instances run the latest spec, {up} are ready"),
        ),
    };
    let old = cluster.status.clone().unwrap_or_default();
    ClusterStatus {
        observed_generation: cluster.metadata.generation,
        instances: there.replicas,
        ready_instances: up,
        version: if rolled_out && state == "True" {
            Some(cluster.spec.version.clone())
        } else {
            old.version
        },
        selector: Some(
            objects::selector(cluster)
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(","),
        ),
        conditions: vec![ready(
            &old.conditions,
            cluster.metadata.generation,
            (state, reason, message),
        )],
    }
}

/// The `Ready` condition: its status, reason and message, since when that
/// status holds.
pub fn ready(
    old: &[Condition],
    generation: Option<i64>,
    (status, reason, message): (&str, &str, String),
) -> Condition {
    let since = old
        .iter()
        .find(|c| c.type_ == "Ready" && c.status == status)
        .map(|c| c.last_transition_time.clone());
    Condition {
        type_: "Ready".into(),
        status: status.into(),
        reason: reason.into(),
        message,
        observed_generation: generation,
        last_transition_time: since.unwrap_or_else(|| Time(k8s_openapi::jiff::Timestamp::now())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::tests::cluster;

    fn set(generation: i64, observed: i64, replicas: i32, updated: i32, ready: i32) -> StatefulSet {
        serde_json::from_value(json!({
            "metadata": { "generation": generation },
            "spec": { "selector": {}, "serviceName": "x", "template": {} },
            "status": { "observedGeneration": observed, "replicas": replicas,
                        "updatedReplicas": updated, "readyReplicas": ready,
                        "availableReplicas": ready },
        }))
        .unwrap()
    }

    #[test]
    fn ready_once_every_instance_runs_the_spec() {
        let mut c = cluster(json!({}));
        let reason = |c: &FlwrsCluster, set: &StatefulSet| {
            status(c, Some(set), None).conditions[0].reason.clone()
        };
        assert_eq!(reason(&c, &set(2, 1, 3, 3, 3)), "RollingOut");
        assert_eq!(reason(&c, &set(2, 2, 3, 1, 3)), "RollingOut");
        assert_eq!(reason(&c, &set(2, 2, 3, 3, 2)), "Waiting");
        let mut fresh = set(2, 2, 3, 3, 3);
        fresh.status.as_mut().unwrap().available_replicas = Some(1);
        assert_eq!(reason(&c, &fresh), "Waiting");
        let done = status(&c, Some(&set(2, 2, 3, 3, 3)), None);
        assert_eq!(done.conditions[0].status, "True");
        assert_eq!(done.version.as_deref(), Some("1.2.3"));

        // The next version: the old one's still named until it's through.
        c.status = Some(done.clone());
        assert_eq!(status(&c, Some(&set(2, 2, 3, 3, 3)), None), done);
        c.spec.version = "1.3.0".into();
        let rolling = status(&c, Some(&set(3, 3, 3, 1, 2)), None);
        assert_eq!(rolling.version.as_deref(), Some("1.2.3"));
        assert_eq!(rolling.conditions[0].status, "False");
        let refused = status(&c, None, Some(("InvalidSpec", "x".into())));
        assert_eq!(refused.conditions[0].reason, "InvalidSpec");
    }
}
