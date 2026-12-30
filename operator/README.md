# The flwrs operator

Runs flwrs clusters on Kubernetes from resources of their own: a `FlwrsCluster` says which version, how many instances and which config, a `Scene` what runs on it, and the operator keeps them so. For a single server, or without an operator, use the [Helm chart](../deploy/helm/flwrs/README.md).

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
  version: 0.0.1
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

Instead of a key, the file store can use the pods' cloud role: `auth: identity`, and a service account that has it in `spec.pod.serviceAccountName` ([how](../docs/cluster.md#the-file-store-without-a-key)).

`config` takes every key of [the server's configuration](../docs/configuration.md) and is merged over what the operator sets; `null` takes a key away. It must name a shared database, a queue store and a file store. Ports, `cluster.enabled` and the instance ids are the operator's. The other fields are described in the resource itself: `kubectl explain flwrscluster.spec`.

## What it does with a cluster

- **Creates** a StatefulSet with its config, Services (`<name>` for the API and web UI, `<name>-hub` with `hubService`) and a disruption budget. The keys go into the Secret `<name>-keys`, made up once and then left alone: `secret-key` (what the web UI asks for), `admin-token`, `cluster-secret` and `metrics-token`. A Secret of that name that's there first is used, with only the missing keys added.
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
- **Plugins** aren't installed by it: upload them, or mount a volume with their packages (`pod.volumes` of the cluster).
- **Files** come from ConfigMaps and Secrets, so they're small (1 MiB): models and the like can be uploaded to the node by a script, [as its manager](../docs/managed-scenes.md#putting-a-scene) `kubernetes:<namespace>/<name>`.
- **Deleted,** it takes the scene and its queued events along, or with `deletionPolicy: Keep` lets it go: it runs on and can be changed in the web UI. While the cluster can't be reached, the resource waits; once the `FlwrsCluster` is deleted, it goes at once.
- **Released in the web UI,** the scene is no longer the resource's (`Conflict`); delete it there to have it made again.

## Without Helm

It needs Kubernetes 1.33 or newer; the image is `hyarthi/flwrs-operator:<version>`. `flwrs-operator crds` prints the resource definitions, `flwrs-operator run` runs the operator, inside Kubernetes or with your kubeconfig, for every namespace or one (`--namespace`). Outside, `--server-url` says how it reaches the clusters' API for `Scene`s, e.g. `http://127.0.0.1:8080` for a `kubectl port-forward service/<name> 8080`.

```sh
cargo run -p flwrs-operator -- crds | kubectl apply -f -
cargo run -p flwrs-operator -- run
```

`ci/kube_operator.py` tries it on a throwaway [kind](https://kind.sigs.k8s.io/) cluster: installed by its chart, or as a program on your machine. After a change to the resources (`src/crd.rs`), `FLWRS_UPDATE=1 cargo test -p flwrs-operator` writes the chart's copy of the definitions.
