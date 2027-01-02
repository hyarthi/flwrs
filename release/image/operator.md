# flwrs operator

Runs [flwrs](https://github.com/hyarthi/flwrs) clusters on Kubernetes. flwrs is a lightweight server for event workflows built from plugins, and the operator keeps its clusters, scenes (workflows) and plugins as Kubernetes resources.

## Installing it

With its Helm chart, which also sets up the resource definitions and the permissions:

```sh
helm repo add flwrs https://hyarthi.github.io/flwrs
helm install flwrs-operator flwrs/flwrs-operator --namespace flwrs-operator --create-namespace
```

## Tags

`<version>` (such as `0.1.0`) and `latest`, for `amd64` and `arm64`.

## More

- [Using the operator](https://github.com/hyarthi/flwrs/blob/main/operator/README.md)
- [The chart's settings](https://github.com/hyarthi/flwrs/blob/main/deploy/helm/flwrs-operator/README.md)
- [The server's images](https://hub.docker.com/r/hyarthi/flwrs)
- [Documentation](https://hyarthi.github.io/flwrs/docs/)

License: [Apache 2.0](https://github.com/hyarthi/flwrs/blob/main/LICENSE).
