# The flwrs operator

Runs flwrs clusters on Kubernetes from resources of their own: a `FlwrsCluster` says which version, how many instances and which config, a `Scene` what runs on it, a `Plugin` what's installed for it, and the operator keeps them so. For a single server, or without an operator, use the [Helm chart](../deploy/helm/flwrs/README.md).

```sh
helm repo add flwrs https://hyarthi.github.io/flwrs
helm install flwrs-operator flwrs/flwrs-operator --namespace flwrs-operator --create-namespace
```

[Its chart](../deploy/helm/flwrs-operator/README.md) says more about installing and upgrading it.

```yaml
apiVersion: flwrs.hyarthi.github.io/v1alpha1
kind: FlwrsCluster
metadata:
  name: flwrs
spec:
  version: 0.1.0
  instances: 3
  secretName: flwrs-passwords        # keys become files in /etc/flwrs/secrets
  config:                            # the server's config.toml
    stores:
      pg:
        backend: postgres
        url: postgres://flwrs@postgres.example.com:5432/flwrs
        password_file: /etc/flwrs/secrets/postgres-password
    db: { main: { store: pg } }
    director: { queue_store: pg }
    cluster:
      files:
        type: s3
        provider: aws
        region: eu-central-1
        bucket: flwrs-files
        access_key_id: AKIA…
        secret_file: /etc/flwrs/secrets/files-secret
```

Instead of a key, the file store can use the pods' cloud role: `auth: identity`, and a service account that has it in `spec.pod.serviceAccountName` ([how](../docs/cluster-deploying.md#the-file-store-without-a-key)).

## Secrets from a vault

With a [Secrets Store CSI driver](https://secrets-store-csi-driver.sigs.k8s.io/) in the Kubernetes cluster, the instances can mount their passwords straight from AWS Secrets Manager, Google Secret Manager, Azure Key Vault or HashiCorp Vault, in place of `secretName` or beside it:

```yaml
spec:
  pod: { serviceAccountName: flwrs }   # who may read them in the vault
  secretsStore:
    provider: aws
    parameters:
      usePodIdentity: true
      objects:
        - { objectName: flwrs/postgres-password, objectType: secretsmanager, objectAlias: postgres-password }
        - { objectName: flwrs/cluster-secret, objectType: secretsmanager, objectAlias: cluster-secret }
    keys: [cluster-secret]
  config:
    stores:
      pg:
        password_file: /etc/flwrs/secrets-store/postgres-password
```

- **Each secret is a file** in `/etc/flwrs/secrets-store`. The operator makes the `SecretProviderClass`; name one of yours in `secretProviderClass` instead of `provider`, or, for a CSI driver that takes none, give `driver` and `volumeAttributes`. [Google, Azure, HashiCorp Vault, and what each needs set up](../docs/cluster-deploying.md#secrets-from-a-vault).
- **`keys`** names which of the operator's own keys are in the vault too: `cluster-secret`, `metrics-token` or both. `secret-key` and `admin-token` stay in the Secret `<name>-keys`, because the operator itself uses them, to put scenes and plugins on the cluster.
- **Changing `secretsStore`** restarts the instances one at a time. A secret changed in the vault alone doesn't: `kubectl rollout restart statefulset/<name>`.
- **Moving `cluster-secret` to the vault,** put the value from `<name>-keys` there first: while the instances restart, those with another value can't talk to the rest.

## The config

`config` takes every key of [the server's configuration](../docs/configuration.md) and is merged over what the operator sets; `null` takes a key away. It must name a shared database, a queue store and a file store. Ports, `cluster.enabled`, the instance ids, the API's key and the admin token are the operator's (for a key of your own, see `<name>-keys` below). The other fields are described in the resource itself: `kubectl explain flwrscluster.spec`.

## What it does with a cluster

- **Creates** a StatefulSet with its config, Services (`<name>` for the API and web UI, `<name>-hub` with `hubService`) and a disruption budget. The keys go into the Secret `<name>-keys`, made up once and then left alone: `secret-key` (what the web UI asks for), `admin-token`, `cluster-secret` and `metrics-token`. The instances have them as files. A Secret of that name that's there first is used, with only the missing keys added.
- **Rolls changes out** one instance at a time: a new version, config or secret restarts an instance, its scenes move to the others first, and the next one waits until it's ready. The Secret in `secretName` is looked at every minute.
- **Scales:** `instances` is the resource's scale, so `kubectl scale` and a HorizontalPodAutoscaler set it. With `metrics: true` every instance reports `flwrs_cluster_load` (1 = full) for an autoscaler to go by.
- **Says how it stands:** the condition `Ready` (every instance runs the spec and has been up for a few seconds), with the reason when it isn't. Wait for it between two changes: instances that have only just started are all replaced at once. A config that can't work (`InvalidSpec`) is refused, and what runs goes on as it was.
- **Leaves alone** objects of the same names that aren't its own (`Error`).

Deleting a `FlwrsCluster` deletes all of it, the keys included, but not the instances' volumes, the database or the file store.

## Scenes

```yaml
apiVersion: flwrs.hyarthi.github.io/v1alpha1
kind: Scene
metadata:
  name: readings
spec:
  clusterName: flwrs                 # a FlwrsCluster in this namespace
  defaults: { durable: true }
  nodes:
    tick:
      plugin: ticker
      config: { launch_args: { interval: 10s } }
    publish:
      plugin: mqtt-sink
      config:
        launch_args: { broker_url: mqtts://broker.example.com, default_topic: readings, username: flwrs, tls_ca: ca.pem }
      secrets:
        - path: /launch_args/password
          secretKeyRef: { name: broker, key: password }
      files:
        ca.pem: { configMapKeyRef: { name: broker-ca, key: ca.pem } }
  edges:
    - from: tick
      to: publish
      mapping:
        mode: replace
        rules: [{ source: ".", target: payload, encode: json }]
```

`defaults`, `groups`, a node's `config` and an edge's `mapping` are the API's own ([scenes and nodes](../README.md)); an easy way to them is to build the scene in the web UI and copy each node's settings from `GET /api/scenes/by-id/{id}/nodes`.

- **The resource has the say:** in the web UI and the API the scene can only be looked at ([managed scenes](../docs/managed-scenes.md)). Its node keys are what nodes are known by: with a new key a node starts over, without its queue and state.
- **It waits** for its cluster, its plugins, its Secrets and ConfigMaps, and says for what in the condition `Ready`. They're looked at every minute; a changed Secret or file goes to the scene then.
- **A mistake changes nothing:** the scene runs on as it was (`Refused`, `InvalidSpec`).
- **Plugins** aren't installed by it: make [`Plugin`s](#plugins) beside it, upload them, or mount a volume with their packages (`pod.volumes` of the cluster).
- **Files** come from ConfigMaps and Secrets, so they're small (1 MiB): models and the like can be uploaded to the node by a script, [as its manager](../docs/managed-scenes.md#putting-a-scene) `kubernetes:<namespace>/<name>`.
- **Deleted,** it takes the scene and its queued events along, or with `deletionPolicy: Keep` lets it go: it runs on and can be changed in the web UI. While the cluster can't be reached, the resource waits; once the `FlwrsCluster` is deleted, it goes at once.
- **Released in the web UI,** the scene is no longer the resource's (`Conflict`); delete it there to have it made again.

## Plugins

```yaml
apiVersion: flwrs.hyarthi.github.io/v1alpha1
kind: Plugin
metadata:
  name: my-plugin                    # the plugin's id, unless spec.id says it
spec:
  clusterName: flwrs                 # a FlwrsCluster in this namespace
  source:
    s3:
      bucket: my-packages
      path: plugins/my-plugin.zip    # the package, as `trellis package` makes it
      region: eu-central-1
      accessKeyId: AKIA…
      secretAccessKeyRef: { name: my-packages, key: secret-access-key }
```

The operator reads the package from the bucket and installs it as an upload would be; every instance of the cluster gets it from there ([shared packages](../docs/cluster-how-it-works.md#shared-plugin-packages)). The bucket isn't needed after that.

- **Where from:** one of `s3` (and compatible services: `provider`, `endpoint`), `gcs` (`bucket`, `path`, `credentialsRef`) and `azure` (`account`, `container`, `path`, and one of `keyRef`, `sasTokenRef` and `clientSecretRef`). `ca` names a certificate to trust for a service of your own.
- **Without a Secret,** the operator's own cloud identity reads the package, but only from the locations its setting `pluginSources` lists ([its chart](../deploy/helm/flwrs-operator/README.md)), and only from the cloud's own service. Otherwise whoever may make a `Plugin` could reach every bucket the operator can.
- **A changed package** is installed when it's noticed: it's looked at every `checkEvery` (`5m`). An older version is installed as well: what's in the bucket counts. With `sha256`, nothing but that content is.
- **What it changes, the server checks** as with every upgrade: when a scene's settings don't fit the new version, it's refused (`Refused`, with the scene), and the installed one stays. It's tried again every five minutes.
- **A package that's gone** is an error (`SourceMissing`); the installed plugin and its scenes stay.
- **Changed or removed by hand,** the plugin is put back at the next look. The web UI doesn't show that a resource keeps it.
- **Deleted,** it removes the plugin once no scene uses it (`InUse` until then), or with `deletionPolicy: Keep` leaves it installed. Once the `FlwrsCluster` is deleted, it goes at once.
- **Two for the same plugin** don't fight: the older one has it (`Conflict`).
- **A `Plugin` is code the cluster runs,** with the server's rights: let only those make one who may decide that.

## Without Helm

It needs Kubernetes 1.33 or newer; the image is `hyarthi/flwrs-operator:<version>`. `flwrs-operator crds` prints the resource definitions, `flwrs-operator run` runs the operator, inside Kubernetes or with your kubeconfig, for every namespace or one (`--namespace`). Outside, `--server-url` says how it reaches the clusters' API for `Scene`s and `Plugin`s, e.g. `http://127.0.0.1:8080` for a `kubectl port-forward service/<name> 8080`; `--plugin-sources` is `pluginSources`.

```sh
cargo run -p flwrs-operator -- crds | kubectl apply -f -
cargo run -p flwrs-operator -- run
```

`ci/kube_operator.py` tries it on a throwaway [kind](https://kind.sigs.k8s.io/) cluster: installed by its chart, or as a program on your machine. After a change to the resources (`src/crd.rs`), `FLWRS_UPDATE=1 cargo test -p flwrs-operator` writes the chart's copy of the definitions.
