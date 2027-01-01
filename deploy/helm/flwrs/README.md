# flwrs

[flwrs](https://github.com/hyarthi/flwrs) runs pluggable workflows (data flows). This chart installs one server, or a cluster of them, from the [`hyarthi/flwrs`](https://hub.docker.com/r/hyarthi/flwrs) images (amd64 and arm64).

## One server

```sh
helm repo add flwrs https://hyarthi.github.io/flwrs
helm install flwrs flwrs/flwrs
```

It keeps everything in one volume (`persistence.size`, 10Gi), with SQLite as its database. The notes Helm prints say how to reach the web UI and where its key is. For a database server instead of SQLite, name it in `config`, as below.

## A cluster

Several instances share the scenes, and take over from each other. They need a database server (Postgres, MySQL or MariaDB) and a file store (S3, GCS, Azure, or a folder they all mount), which this chart doesn't install:

```yaml
cluster:
  enabled: true
  replicas: 3
config:
  stores:
    pg:
      backend: postgres
      url: postgres://flwrs@postgres.example.com:5432/flwrs
      password_file: /etc/flwrs/secrets/postgres-password
  db:
    main: { store: pg }
  director:
    queue_store: pg
  cluster:
    files:
      type: s3
      provider: aws
      region: eu-central-1
      bucket: flwrs-files
      access_key_id: AKIA…
      secret_file: /etc/flwrs/secrets/files-secret
secrets:
  postgres-password: …
  files-secret: …
```

On EKS, GKE and AKS the file store needs no key: `auth: identity` instead of `access_key_id` and `secret_file` (S3), with the role in `serviceAccount.annotations` ([how](https://github.com/hyarthi/flwrs/blob/main/docs/cluster-deploying.md#the-file-store-without-a-key)).

How clusters work, what the database must allow, and sizing: [clusters](https://github.com/hyarthi/flwrs/blob/main/docs/cluster.md).

- **Upgrades and restarts** go one instance at a time: each hands its scenes over before it stops (within `[cluster] drain_timeout`; keep `terminationGracePeriodSeconds` above it), and the next one follows once it's ready.
- **Scenes are placed by `resources.requests`**, so give instances what your plugins need, and labels to choose instances by in `podLabels`.

## Configuration

- **`config`** is the server's [config file](https://github.com/hyarthi/flwrs/blob/main/docs/configuration.md) as YAML, merged over what the chart sets (listeners, folders under `/data`, cluster mode). A change restarts the pods.
- **`metrics.enabled`** turns `/metrics` on. Each pod answers for itself, so scrape the pods, with the `metrics-token` as a bearer token; `metrics.serviceMonitor.enabled` tells the Prometheus Operator to.
- **`secrets`** become files in `/etc/flwrs/secrets`, to name in `config`. The web UI's key (`secret-key`), the token plugin uploads need (`admin-token`) and a cluster's shared secret (`cluster-secret`) are made up at the first install unless you set them, and with `metrics.enabled` a token for Prometheus (`metrics-token`). **With `helm template`, Argo CD or Flux's dry runs they'd change each time: set them, or use `existingSecret`**, a Secret of your own with those keys.
- **`secretsStore`** mounts secrets from a vault instead, [below](#secrets-from-a-vault).
- Every value: [`values.yaml`](https://github.com/hyarthi/flwrs/blob/main/deploy/helm/flwrs/values.yaml).

## Secrets from a vault

With a [Secrets Store CSI driver](https://secrets-store-csi-driver.sigs.k8s.io/) in your Kubernetes cluster, the pods can mount their secrets straight from AWS Secrets Manager, Google Secret Manager, Azure Key Vault or HashiCorp Vault, and nothing is kept in a Kubernetes Secret. Put `secret-key` and `admin-token` (and `cluster-secret` for a cluster) in the vault, with the passwords your `config` needs, and say how to get them:

```yaml
secretsStore:
  enabled: true
  provider: aws
  parameters:
    usePodIdentity: true
    objects:
      - { objectName: flwrs/secret-key, objectType: secretsmanager, objectAlias: secret-key }
      - { objectName: flwrs/admin-token, objectType: secretsmanager, objectAlias: admin-token }
      - { objectName: flwrs/postgres-password, objectType: secretsmanager, objectAlias: postgres-password }
config:
  stores:
    pg:
      password_file: /etc/flwrs/secrets-store/postgres-password
```

Each secret is a file in `/etc/flwrs/secrets-store`, under the name you give it there. The chart makes the `SecretProviderClass`; to use one of yours, name it in `secretProviderClass` instead of `provider`.

[Google, Azure, HashiCorp Vault, and what each needs set up](https://github.com/hyarthi/flwrs/blob/main/docs/cluster-deploying.md#secrets-from-a-vault).

- **Some from the vault, some not:** `secretsStore.keys` lists which of the chart's own keys the vault has (by default all three). The others, and what's in `secrets`, stay in the Secret, in `/etc/flwrs/secrets`. With `keys: []`, only your own passwords come from the vault.
- **A changed secret** is read at the next start: `kubectl rollout restart statefulset/flwrs`, even where the driver updates the files of running pods.
- **`metrics-token`** can be in the vault too (add it to `keys`), but not with `metrics.serviceMonitor`: the Prometheus Operator reads it from a Secret.
- **Other tools that write Kubernetes Secrets** (External Secrets, Sealed Secrets, …) work with `existingSecret`.

## Plugins

The images come without plugins. Download `flwrs-plugins-<version>-linux-<arch>` from the [release](https://github.com/hyarthi/flwrs/releases) and upload the packages you need on the web UI's Plugins page (it asks for the admin token); in a cluster, once for all instances. Or have them installed at each start: from an image of your own (`FROM hyarthi/flwrs:…`, packages copied to `/opt/flwrs/plugins/`, named in `image`), or a volume mounted there (`extraVolumes`, `extraVolumeMounts`).

Plugins on other machines connect to the hub: `hub.service.enabled`, with a `type` they can reach. That connection isn't encrypted unless you set up `[hub.tls]`.

A cluster whose nodes mix amd64 and arm64 needs plugin packages with both: [how to combine them](https://github.com/hyarthi/flwrs/blob/main/release/README.md#artefacts), or keep the pods on one kind with `nodeSelector`.

## Uninstall

`helm uninstall flwrs` leaves the volumes (`kubectl delete pvc -l app.kubernetes.io/instance=flwrs` removes them, and a single server's data with them).
