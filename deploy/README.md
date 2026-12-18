# Deployment examples

Starting points for running flwrs, to adapt rather than apply as they are.
How the pieces fit, and what a cluster needs: [docs/cluster.md](../docs/cluster.md#deploying).

- [`kubernetes/`](kubernetes/): a cluster of three instances as a
  StatefulSet (`kubectl apply -k deploy/kubernetes/`), from the release's
  `flwrs-cluster` image, with Postgres and an S3 bucket outside it. Fill in
  `config.toml` (the database, the bucket), `secret.yaml` (the keys and
  passwords) and the image in `kustomization.yaml` first.
- [`systemd/`](systemd/): a single server (or, with the cluster sections
  added, one instance of a cluster) from a release bundle unpacked into
  `/opt/flwrs`; the install steps are at the top of `flwrs.service`.

Both configs are checked by the server's own config check in its tests
(`sample_configs_pass_the_check`).
