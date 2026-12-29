# The flwrs operator

Runs flwrs clusters on Kubernetes from a resource of their own, `FlwrsCluster`: you say which version, how many instances and which config, and the operator keeps it so. For a single server, or without an operator, use the [Helm chart](../deploy/helm/flwrs/README.md).

> In the making: there's no published image or chart of the operator yet.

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

`config` takes every key of [the server's configuration](../docs/configuration.md) and is merged over what the operator sets; `null` takes a key away. It must name a shared database, a queue store and a file store. Ports, `cluster.enabled` and the instance ids are the operator's. The other fields are described in the resource itself: `kubectl explain flwrscluster.spec`.

## What it does

- **Creates** a StatefulSet with its config, Services (`<name>` for the API and web UI, `<name>-hub` with `hubService`) and a disruption budget. The keys go into the Secret `<name>-keys`, made up once and then left alone: `secret-key` (what the web UI asks for), `admin-token`, `cluster-secret` and `metrics-token`. A Secret of that name that's there first is used, with only the missing keys added.
- **Rolls changes out** one instance at a time: a new version, config or secret restarts an instance, its scenes move to the others first, and the next one waits until it's ready. The Secret in `secretName` is looked at every minute.
- **Scales:** `instances` is the resource's scale, so `kubectl scale` and a HorizontalPodAutoscaler set it. With `metrics: true` every instance reports `flwrs_cluster_load` (1 = full) for an autoscaler to go by.
- **Says how it stands:** the condition `Ready`, with the reason when it isn't. A config that can't work (`InvalidSpec`) is refused, and what runs goes on as it was.
- **Leaves alone** objects of the same names that aren't its own (`Error`).

Deleting a `FlwrsCluster` deletes all of it, the keys included, but not the instances' volumes, the database or the file store.

## Running it

It needs Kubernetes 1.33 or newer. `flwrs-operator crds` prints the resource definitions, `flwrs-operator run` runs the operator, inside Kubernetes or with your kubeconfig, for every namespace or one (`--namespace`).

```sh
cargo run -p flwrs-operator -- crds | kubectl apply -f -
cargo run -p flwrs-operator -- run
```

`ci/kube_operator.py` tries it on a throwaway [kind](https://kind.sigs.k8s.io/) cluster.
