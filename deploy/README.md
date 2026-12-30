# Deployment examples

Starting points for running flwrs, to adapt rather than apply as they are.
How the pieces fit, and what a cluster needs: [docs/cluster.md](../docs/cluster.md#deploying).

- [`helm/flwrs/`](helm/flwrs/): the Helm chart: one server, or a cluster
  (`helm repo add flwrs https://hyarthi.github.io/flwrs`). For Kubernetes,
  start here.
- [The operator](../operator/README.md): clusters as Kubernetes resources (in the
  making).
- [`kubernetes/`](kubernetes/): the same without Helm: a cluster of three instances as a
  StatefulSet (`kubectl apply -k deploy/kubernetes/`), from the
  `hyarthi/flwrs` image, with Postgres and an S3 bucket outside it. Fill in
  `config.toml` (the database, the bucket) and `secret.yaml` (the keys and
  passwords) first.
- [`systemd/`](systemd/): a single server (or, with the cluster sections
  added, one instance of a cluster) from a release bundle unpacked into
  `/opt/flwrs`; the install steps are at the top of `flwrs.service`.

Both configs are checked by the server's own config check in its tests
(`sample_configs_pass_the_check`).
