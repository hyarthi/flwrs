#!/usr/bin/env python3
"""Tries the Helm chart, and the example without Helm, on a throwaway
Kubernetes cluster (kind).

    ci/chart.py <folder with the release artefacts> [single] [vault] [cluster] [example]

Needs kind, kubectl, helm, and docker or podman with the images image.sh made
(flwrs:<version>-single and -cluster); the folder is for its plugin packages.
KEEP=1 leaves the kind cluster (flwrs-chart) for a look: `kind export kubeconfig
--name flwrs-chart` adds it to kubectl's config.

single: installed as it comes, tested, a plugin uploaded and a scene run; an
upgrade keeps the key, and the scene survives its pod.
vault: one server whose keys come from a vault (HashiCorp's, in its dev mode)
through the Secrets Store CSI driver, without a Kubernetes Secret.
cluster: three instances on a Postgres of its own; plugins uploaded once; a
scene goes on elsewhere when its pod is deleted, and through a rolling upgrade.
example: the same with deploy/kubernetes/ (kubectl apply -k), its placeholders
filled in, on a Postgres and an S3 store (versitygw) of its own.
"""

import base64
import json
import os
import pathlib
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

ROOT = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "release"))
from smoke import check_features, free_port  # noqa: E402
from smoke_image import ENGINE, Container, packages_of  # noqa: E402

CHART = str(ROOT / "deploy/helm/flwrs")
NAME, CONTEXT = "flwrs-chart", "kind-flwrs-chart"
ARCH = {"arm64": "aarch64", "aarch64": "aarch64", "x86_64": "x86_64"}[platform.machine()]
POSTGRES = """
apiVersion: v1
kind: Service
metadata: { name: postgres }
spec: { selector: { app: postgres }, ports: [{ port: 5432 }] }
---
apiVersion: apps/v1
kind: Deployment
metadata: { name: postgres }
spec:
  selector: { matchLabels: { app: postgres } }
  template:
    metadata: { labels: { app: postgres } }
    spec:
      containers:
        - name: postgres
          image: docker.io/library/postgres:17-alpine
          env: [{ name: POSTGRES_USER, value: flwrs }, { name: POSTGRES_PASSWORD, value: flwrs }]
          readinessProbe: { exec: { command: [pg_isready, -U, flwrs, -h, 127.0.0.1] }, periodSeconds: 1 }
---
# One folder for all instances: they're on one node here.
apiVersion: v1
kind: PersistentVolumeClaim
metadata: { name: shared }
spec: { accessModes: [ReadWriteOnce], resources: { requests: { storage: 1Gi } } }
"""
S3 = """
apiVersion: v1
kind: Service
metadata: { name: s3 }
spec: { selector: { app: s3 }, ports: [{ port: 7070 }] }
---
apiVersion: apps/v1
kind: Deployment
metadata: { name: s3 }
spec:
  selector: { matchLabels: { app: s3 } }
  template:
    metadata: { labels: { app: s3 } }
    spec:
      initContainers:   # a bucket is a folder
        - name: bucket
          image: docker.io/library/busybox:1.37
          command: [mkdir, -p, /data/flwrs-files]
          volumeMounts: [{ name: data, mountPath: /data }]
      containers:
        - name: s3
          image: docker.io/versity/versitygw:v1.12.0
          args: [--port, ":7070", posix, /data]
          env: [{ name: ROOT_ACCESS_KEY, value: example }, { name: ROOT_SECRET_KEY, value: example-files-secret }]
          readinessProbe: { tcpSocket: { port: 7070 }, periodSeconds: 1 }
          volumeMounts: [{ name: data, mountPath: /data }]
      volumes: [{ name: data, emptyDir: {} }]
"""

# For the vault's case: the CSI driver, and a vault with its provider.
CSI_DRIVER = ("https://kubernetes-sigs.github.io/secrets-store-csi-driver/charts", "1.6.2")
VAULT = ("https://helm.releases.hashicorp.com", "0.35.0")
VAULT_SETUP = """
vault kv put secret/flwrs {values}
vault auth enable kubernetes
vault write auth/kubernetes/config kubernetes_host=https://kubernetes.default.svc
echo 'path "secret/data/flwrs" {{ capabilities = ["read"] }}' | vault policy write flwrs -
vault write auth/kubernetes/role/flwrs policies=flwrs audience=vault \\
    bound_service_account_names={account} bound_service_account_namespaces=default
"""


# Not the user's own kubectl config.
os.environ["KUBECONFIG"] = str(pathlib.Path(tempfile.gettempdir()) / "flwrs-chart.kubeconfig")
if ENGINE == "podman":
    os.environ["KIND_EXPERIMENTAL_PROVIDER"] = "podman"


def run(*args, stdin=None, timeout=600):
    done = subprocess.run(args, input=stdin, capture_output=True, text=True, timeout=timeout)
    if done.returncode:
        raise RuntimeError(f"{' '.join(args[:6])}…: {(done.stderr or done.stdout).strip()[-1500:]}")
    return done.stdout


def kubectl(*args, **more):
    return run("kubectl", "--context", CONTEXT, *args, **more)


def helm(*args):
    return run("helm", "--kube-context", CONTEXT, *args)


class Forward(Container):
    """The API through `kubectl port-forward`, opened again when its pod goes."""

    def __init__(self, target, key, token, port=None):
        self.target, self.port, self.process, self.token = target, port or free_port(), None, token
        super(Container, self).__init__(f"http://127.0.0.1:{self.port}/api", {"Authorization": f"Bearer {key}"})

    def ended(self):
        if self.process is None or self.process.poll() is not None:
            self.process = subprocess.Popen(
                ["kubectl", "--context", CONTEXT, "port-forward", self.target, f"{self.port}:8080"],
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
        return None

    def again(self):
        """The forward follows its first pod: start over after pods changed."""
        self.close()
        self.until("the API", lambda: self.call("GET", "/health/ready"))

    def status_of(self, path, token):
        """The HTTP status of a GET with another bearer token."""
        request = urllib.request.Request(
            f"http://127.0.0.1:{self.port}{path}", headers={"Authorization": f"Bearer {token}"}
        )
        try:
            return urllib.request.urlopen(request, timeout=20).status
        except urllib.error.HTTPError as e:
            return e.code

    def close(self):
        if self.process:
            self.process.kill()
            self.process.wait()
            self.process = None


def load(image):
    """An image from this machine's engine into the kind cluster."""
    with tempfile.TemporaryDirectory(dir=pathlib.Path.home(), prefix=".flwrs-chart-") as tmp:
        archive = f"{tmp}/image.tar"
        run(ENGINE, "save", "-o", archive, image)
        run("kind", "load", "image-archive", archive, "--name", NAME)


def install(release, *values):
    helm("upgrade", "--install", release, CHART, "--wait", "--timeout", "5m", *values)


def secret(release, key):
    return base64.b64decode(kubectl("get", "secret", release, "-o", f"jsonpath={{.data.{key}}}")).decode()


def scene_of(api):
    """A running scene: ticker to debug sink. Its id, and the sink's."""
    scene = api.call("POST", "/scenes", {"name": "chart"})["id"]
    at = f"/scenes/by-id/{scene}"

    def node(plugin, args):
        config = {"launch": "local", "launch_args": args}
        return api.call("POST", f"{at}/nodes", {"plugin_id": plugin, "config": config})["id"]

    ticker, sink = node("ticker", {"interval": "200ms"}), node("debug-sink", {})
    api.call("POST", f"{at}/edges", {"source_node_id": ticker, "target_node_id": sink})
    api.call("POST", f"{at}/enable")
    return scene, sink


def flowing(api, scene, sink):
    """Events reach the sink after now."""
    since = int(time.time() * 1000)
    path = f"/scenes/by-id/{scene}/nodes/by-id/{sink}/events?limit=5&from_time={since}"
    api.until("events in the debug sink", lambda: len(api.call("GET", path)["entries"]) >= 3, 120)


def upload(api, packages):
    for package in packages:
        api.upload(package)


def single(image, packages):
    values = ["--set", f"image.repository={image[0]},image.tag={image[1]}-single"]
    install("one", *values)
    helm("test", "one")
    key, token = secret("one-flwrs", "secret-key"), secret("one-flwrs", "admin-token")
    api = Forward("service/one-flwrs", key, token)
    try:
        api.until("the API", lambda: api.call("GET", "/health/ready"))
        check_features(api, "single")
        upload(api, packages)
        scene, sink = scene_of(api)
        flowing(api, scene, sink)
        # The plugins get the server's environment, but not its secrets.
        script = r"for p in /proc/[0-9]*; do [[ $(readlink $p/exe) == */flwrs-ticker ]] && tr '\0' '\n' <$p/environ; done; true"
        plugin = kubectl("exec", "one-flwrs-0", "--", "bash", "-c", script)
        assert "FLWRS_TOKEN=" in plugin, "the ticker's process wasn't found"
        assert key not in plugin and token not in plugin, "a plugin sees the server's secrets"
        # A changed config restarts the pod; the key stays, and so does the scene.
        install("one", *values, "--set", "config.director.max_hops=20,metrics.enabled=true")
        assert secret("one-flwrs", "secret-key") == key, "the upgrade changed the key"
        api.again()
        assert api.call("GET", "/server/info")["max_hops"] == 20
        flowing(api, scene, sink)
        # Prometheus' token opens the metrics, and nothing else.
        metrics = secret("one-flwrs", "metrics-token")
        assert [api.status_of(p, metrics) for p in ("/metrics", "/api/scenes")] == [200, 401]
    finally:
        api.close()
    helm("uninstall", "one", "--wait")
    print("ok   one server", flush=True)


def open_vault(account, **values):
    """Installs the CSI driver and a vault (in its dev mode) with these secrets,
    for pods of the service account; what a secretsStore needs to mount them."""
    for name, (repository, version), setting in [
        ("secrets-store-csi-driver", CSI_DRIVER, "linux.enabled=true"),
        ("vault", VAULT, "server.dev.enabled=true,injector.enabled=false,csi.enabled=true"),
    ]:
        helm("upgrade", "--install", name, name, "--repo", repository, "--version", version,
             "--wait", "--timeout", "5m", "--set", setting)
    # Helm doesn't wait for the vault (its chart updates it `OnDelete`), nor
    # for a daemon set whose one pod may be unavailable.
    kubectl("wait", "--for=create", "pod/vault-0", "--timeout=60s")
    kubectl("wait", "--for=condition=Ready", "pod/vault-0", "--timeout=180s")
    for name in ["secrets-store-csi-driver", "vault-csi-provider"]:
        kubectl("rollout", "status", f"daemonset/{name}", "--timeout=180s")
    values = {name.replace("_", "-"): value for name, value in values.items()}
    pairs = " ".join(f"{name}={value}" for name, value in values.items())
    kubectl("exec", "vault-0", "--", "sh", "-ec", VAULT_SETUP.format(values=pairs, account=account))
    return {"provider": "vault", "parameters": {
        "roleName": "flwrs", "audience": "vault", "vaultAddress": "http://vault.default:8200",
        "objects": [{"objectName": name, "secretPath": "secret/data/flwrs", "secretKey": name} for name in values],
    }}


def vault(image, packages):
    key, token = "vaulted-secret-key", "vaulted-admin-token"
    store = open_vault("vaulted-flwrs", secret_key=key, admin_token=token)
    values = {
        "image": {"repository": image[0], "tag": f"{image[1]}-single"},
        "secretsStore": {"enabled": True, **store},
    }
    with tempfile.NamedTemporaryFile("w", suffix=".json") as f:
        json.dump(values, f)
        f.flush()
        install("vaulted", "-f", f.name)
    helm("test", "vaulted")
    ours = kubectl("get", "secrets", "-l", "app.kubernetes.io/instance=vaulted,app.kubernetes.io/name=flwrs", "-o", "name")
    assert not ours.strip(), f"the chart made a Secret: {ours}"
    api = Forward("service/vaulted-flwrs", key, token)
    try:
        api.until("the API", lambda: api.call("GET", "/health/ready"))
        # Uploads need the admin token.
        upload(api, packages)
        flowing(api, *scene_of(api))
    finally:
        api.close()
    helm("uninstall", "vaulted", "--wait")
    print("ok   one server with its keys from a vault", flush=True)


def goes_on(api, name, packages, upgrade):
    """The three instances of the StatefulSet `name`: a scene goes on elsewhere
    when its pod is deleted, and through `upgrade`, which sets max_hops to 20."""

    def alive():
        found = api.call("GET", "/cluster/instances?alive=true")["instances"]
        return sorted(i["id"] for i in found)

    def host(scene):
        status = api.call("GET", f"/scenes/by-id/{scene}/status")
        return status["answered_by"] if status["state"] == "RUNNING" else None

    everyone = [f"{name}-{n}" for n in range(3)]
    api.until("three instances", lambda: alive() == everyone)
    check_features(api, "cluster")
    upload(api, packages)
    scene, sink = scene_of(api)
    flowing(api, scene, sink)
    first = api.until("the scene's instance", lambda: host(scene))
    # No room for its replacement at first: a pod back at once under the
    # same name may keep its scene.
    node = f"{NAME}-control-plane"
    kubectl("cordon", node)
    kubectl("delete", "pod", first, "--wait=true")
    api.again()
    second = api.until("the scene elsewhere", lambda: (h := host(scene)) and h != first and h, 120)
    flowing(api, scene, sink)
    kubectl("uncordon", node)
    kubectl("rollout", "status", f"statefulset/{name}", "--timeout=180s")
    # A rolling upgrade: every instance restarts, the scene goes on.
    upgrade()
    api.again()
    api.until("three instances", lambda: alive() == everyone)
    assert api.call("GET", "/server/info")["max_hops"] == 20
    flowing(api, scene, sink)
    return f"the scene went {first} → {second}"


def databases(*manifests):
    """An empty Postgres (and what else is named)."""
    kubectl("delete", "deployment/postgres", "--ignore-not-found", "--wait=true")
    kubectl("apply", "-f", "-", stdin="---".join([POSTGRES, *manifests]))
    for name in ["postgres", *(["s3"] if manifests else [])]:
        kubectl("rollout", "status", f"deployment/{name}", "--timeout=180s")


def cluster(image, packages):
    databases()
    config = {
        "stores": {"pg": {
            "backend": "postgres", "url": "postgres://flwrs@postgres:5432/flwrs", "tls": "disable",
            "password_file": "/etc/flwrs/secrets/postgres-password",
        }},
        "db": {"main": {"store": "pg"}},
        "director": {"queue_store": "pg"},
        "cluster": {"files": {"type": "local", "root": "/shared"}},
    }
    values = {
        "image": {"repository": image[0], "tag": f"{image[1]}-cluster"},
        "cluster": {"enabled": True},
        "config": config,
        "secrets": {"postgres-password": "flwrs"},
        "resources": {"requests": {"cpu": "100m", "memory": "128Mi"}},
        "extraVolumes": [{"name": "shared", "persistentVolumeClaim": {"claimName": "shared"}}],
        "extraVolumeMounts": [{"name": "shared", "mountPath": "/shared"}],
    }

    def apply():
        with tempfile.NamedTemporaryFile("w", suffix=".json") as f:
            json.dump(values, f)
            f.flush()
            install("many", "-f", f.name)

    def upgrade():
        config["director"]["max_hops"] = 20
        apply()

    apply()
    helm("test", "many")
    api = Forward("service/many-flwrs", secret("many-flwrs", "secret-key"), secret("many-flwrs", "admin-token"))
    try:
        done = goes_on(api, "many-flwrs", packages, upgrade)
        print(f"ok   a cluster ({done})", flush=True)
    finally:
        api.close()
    helm("uninstall", "many", "--wait")


def example(image, packages):
    databases(S3)
    with tempfile.TemporaryDirectory() as tmp:
        folder = pathlib.Path(shutil.copytree(ROOT / "deploy/kubernetes", f"{tmp}/kubernetes"))

        def fill(file, *changes):
            """As its comments tell a user to. A pattern that's gone is an error."""
            text = (folder / file).read_text()
            for pattern, value in changes:
                text, found = re.subn(pattern, lambda _: value, text, flags=re.M)
                assert found == 1, f"{file}: {pattern} is there {found} times"
            (folder / file).write_text(text)

        def apply():
            kubectl("apply", "-k", str(folder))
            kubectl("rollout", "status", "statefulset/flwrs", "--timeout=120s")

        def upgrade():
            fill("config.toml", (r'^spool_dir = .*', 'spool_dir = "/data/scenes"\nmax_hops = 20'))
            apply()

        key, token = "example-secret-key", "example-admin-token"
        fill(
            "secret.yaml",
            (r'^  secret-key: .*', f"  secret-key: {key}"),
            (r'^  admin-token: .*', f"  admin-token: {token}"),
            (r'^  cluster-secret: .*', "  cluster-secret: example-cluster-secret"),
            (r'^  postgres-password: .*', "  postgres-password: flwrs"),
            (r'^  files-secret: .*', "  files-secret: example-files-secret"),
        )
        fill(
            "config.toml",
            (r'^url = "postgres:.*', 'url = "postgres://flwrs@postgres:5432/flwrs"'),
            (r'^tls = "verify_full".*', 'tls = "disable"'),
            (r'^provider = "aws"', 'provider = "custom"\nendpoint = "http://s3:7070"\npath_style = true'),
            (r'^region = .*', 'region = "us-east-1"'),
            (r'^access_key_id = .*', 'access_key_id = "example"'),
        )
        fill("kustomization.yaml", (r'^    newName: .*', f"    newName: {image[0]}"), (r'^    newTag: .*', f"    newTag: {image[1]}-cluster"))
        apply()
        api = Forward("service/flwrs", key, token)
        try:
            done = goes_on(api, "flwrs", packages, upgrade)
            print(f"ok   the example without Helm ({done})", flush=True)
        finally:
            api.close()
        kubectl("delete", "-k", str(folder), "--wait=true")


def main():
    dist = pathlib.Path(sys.argv[1])
    what = sys.argv[2:] or ["single", "vault", "cluster", "example"]
    [bundle] = dist.glob(f"flwrs-single-[0-9]*-linux-{ARCH}.tar.gz")
    version = re.fullmatch(r"flwrs-single-(.+)-linux-\w+?\.tar\.gz", bundle.name)[1].removesuffix("-linux")
    repository = "localhost/flwrs" if ENGINE == "podman" else "docker.io/library/flwrs"
    local = "localhost/flwrs" if ENGINE == "podman" else "flwrs"
    subprocess.run(["kind", "delete", "cluster", "--name", NAME], capture_output=True)
    tmp = pathlib.Path(tempfile.mkdtemp())
    try:
        run("kind", "create", "cluster", "--name", NAME, "--wait", "180s")
        packages = packages_of(dist, "linux", ARCH, tmp)
        cases = {"single": (single, "single"), "vault": (vault, "single"), "cluster": (cluster, "cluster"), "example": (example, "cluster")}
        for flavour in sorted({cases[name][1] for name in what}):
            load(f"{local}:{version}-{flavour}")
        for name in what:
            cases[name][0]((repository, version), packages)
    except Exception:
        for args in (["get", "pods,pvc,events", "-A"], ["describe", "pods"], ["logs", "-l", "app.kubernetes.io/name=flwrs", "--tail=60", "--prefix"]):
            shown = subprocess.run(["kubectl", "--context", CONTEXT, *args], capture_output=True, text=True)
            print(f"---- kubectl {' '.join(args)}\n{shown.stdout[-6000:]}{shown.stderr[-500:]}", flush=True)
        raise
    finally:
        shutil.rmtree(tmp)
        if not os.environ.get("KEEP"):
            run("kind", "delete", "cluster", "--name", NAME)
            pathlib.Path(os.environ["KUBECONFIG"]).unlink(missing_ok=True)


if __name__ == "__main__":
    main()
