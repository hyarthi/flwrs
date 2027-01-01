# flwrs-operator Helm chart

Installs the [flwrs operator](https://github.com/hyarthi/flwrs/blob/main/operator/README.md): flwrs clusters as `FlwrsCluster` resources, what runs on them as `Scene` resources, and the plugins for it as `Plugin` resources. For a single server, or a cluster without an operator, there's the [flwrs chart](https://github.com/hyarthi/flwrs/blob/main/deploy/helm/flwrs/README.md).

It needs Kubernetes 1.33 or newer.

```sh
helm repo add flwrs https://hyarthi.github.io/flwrs
helm install flwrs-operator flwrs/flwrs-operator --namespace flwrs-operator --create-namespace
```

Then make a [`FlwrsCluster`](https://github.com/hyarthi/flwrs/blob/main/operator/README.md), in any namespace.

- **One operator** looks after every namespace. With `watchNamespace` it looks after that one alone, and has rights there only; the resource definitions are the whole Kubernetes cluster's all the same, so further releases need `crds.install=false`. Never let two operators watch the same namespace.
- **Its rights** (`rbac.create`): the three resources, and the StatefulSets, Services, ConfigMaps, Secrets, disruption budgets and (with `secretsStore`) SecretProviderClasses clusters consist of. That includes reading every Secret where it watches: clusters, scenes and plugins name theirs.
- **A `Plugin` is code your clusters run.** Give the right to make one only to people who may decide that, as you would for Deployments.
- **Buckets without a key:** `pluginSources` lists the locations `Plugin`s may be read from with the operator's own cloud identity, which `serviceAccount.annotations` (and `podLabels` on AKS) give it ([how](https://github.com/hyarthi/flwrs/blob/main/docs/cluster-deploying.md#the-file-store-without-a-key)). It needs no more than to read there.
- **Upgrading** the chart (`helm repo update`, `helm upgrade`) upgrades the resource definitions too. Clusters keep running, on their own version: `spec.version` of each `FlwrsCluster` says which.
- **Uninstalling** it leaves the resource definitions, and so the clusters and scenes, which run on without an operator. Deleting a definition deletes all its resources: `Scene`s first, then `Plugin`s, while the operator still runs, since each waits for it to be taken off its server.
- **Definitions that are there already** (applied with `kubectl`, or left by a release of another name) stop the installation: Helm doesn't take over what isn't its own. Add `--take-ownership`, or `--set crds.install=false` to look after them yourself.
- Every value: [`values.yaml`](https://github.com/hyarthi/flwrs/blob/main/deploy/helm/flwrs-operator/values.yaml).
