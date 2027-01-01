#!/usr/bin/env python3
"""Tries the Kubernetes operator on a throwaway cluster (kind).

    ci/kube_operator.py <folder with the release artefacts> [<the operator's program>]

Installs the operator with its chart, from the image image.sh made
(flwrs-operator:<version>). Given a program, that runs here instead, outside
the cluster, with the cluster's kubeconfig. Else as ci/chart.py, whose helpers
and kind cluster it uses. UPGRADE_FROM names a server image of an older version
for the cluster to start with (default: the same one under another name).

A FlwrsCluster with a bad config is refused and says why; mended, it comes up
and runs a scene; an upgrade to the next version, a changed config and a
scale-down roll through while the scene goes on; what isn't the operator's is
left alone; deleted, everything but the volumes goes. A Scene waits for its
cluster, its plugins and its Secret, runs, follows its changes, can't be changed
by others, and goes with its resource. A Plugin waits for its cluster and its
package in a bucket (versitygw), follows the package under running scenes, and
goes once none uses it. The passwords move from a Secret to a vault (HashiCorp's,
through the Secrets Store CSI driver). An upgrade of the chart upgrades the
resource definitions; uninstalled, it leaves them, and can be installed again,
for one namespace too.
"""

import hashlib
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile
import time
import zipfile

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent.parent / "release"))
from smoke import free_port  # noqa: E402

from chart import (
    ARCH, CONTEXT, ENGINE, NAME, POSTGRES, ROOT, Forward, flowing, helm, kubectl, load, open_vault, packages_of, run, scene_of, secret, upload,
)

CLUSTER = "flwrscluster/demo"
DEFINITIONS = tuple(f"crd/{k}.flwrs.hyarthi.github.io" for k in ("flwrsclusters", "scenes", "plugins"))
OPERATOR = "flwrs-operator"  # its release, namespace and Deployment
S3_KEY, S3_SECRET = "flwrs", "flwrs-secret"
S3 = f"""
apiVersion: v1
kind: Service
metadata: {{ name: s3 }}
spec: {{ selector: {{ app: s3 }}, ports: [{{ port: 7070 }}] }}
---
apiVersion: apps/v1
kind: Deployment
metadata: {{ name: s3 }}
spec:
  selector: {{ matchLabels: {{ app: s3 }} }}
  template:
    metadata: {{ labels: {{ app: s3 }} }}
    spec:
      containers:
        - name: s3
          image: docker.io/versity/versitygw:v1.12.0
          args: [--port, ":7070", posix, /data]
          env: [{{ name: ROOT_ACCESS_KEY, value: {S3_KEY} }}, {{ name: ROOT_SECRET_KEY, value: {S3_SECRET} }}]
          readinessProbe: {{ tcpSocket: {{ port: 7070 }}, periodSeconds: 1 }}
          volumeMounts: [{{ name: data, mountPath: /data }}]
      volumes: [{{ name: data, emptyDir: {{}} }}]
"""


class Installed:
    """The operator in the cluster, by its chart: an older one at first."""

    def bucket_at(self, port):
        return "http://s3.default.svc:7070"  # the operator has a namespace of its own

    def __init__(self, repository, version, tmp):
        self.values = ["--set", f"image.repository={repository},image.tag={version}"]
        old = tmp / "older-chart"
        shutil.copytree(ROOT / "deploy/helm/flwrs-operator", old)
        definitions = old / "files/crds.yaml"
        text = definitions.read_text()
        assert text.count("name: Reason\n") == 3
        definitions.write_text(text.replace("name: Reason\n", "name: Why\n"))
        self.install(old)
        assert self.columns() == ["Why"] * 3

    def install(self, chart, *more):
        helm("upgrade", "--install", OPERATOR, str(chart), "-n", OPERATOR, "--create-namespace", "--wait", "--timeout", "3m", *self.values, *more)

    def columns(self):
        """How the definitions call the reason: tells the older from the new."""
        path = "jsonpath={.spec.versions[0].additionalPrinterColumns[*].name}"
        return [n for d in DEFINITIONS for n in kubectl("get", d, "-o", path).split() if n in ("Why", "Reason")]

    def upgrade(self):
        self.install(ROOT / "deploy/helm/flwrs-operator", "--set", "logLevel=debug")
        assert self.columns() == ["Reason"] * 3, "the definitions weren't upgraded"

    def assert_well(self):
        restarts = kubectl("get", "pods", "-n", OPERATOR, "-o", "jsonpath={.items[*].status.containerStatuses[*].restartCount}")
        assert set(restarts.split()) == {"0"}, f"the operator restarted: {restarts}"
        assert "orbidden" not in self.log(), "it lacks a right"

    def log(self):
        shown = subprocess.run(["kubectl", "logs", "-n", OPERATOR, f"deployment/{OPERATOR}", "--tail=-1"], capture_output=True, text=True)
        return shown.stdout + shown.stderr

    def stop(self):
        helm("uninstall", OPERATOR, "-n", OPERATOR, "--wait")
        kubectl("get", *DEFINITIONS)  # still there

    def check_one_namespace(self):
        """Installed again, with rights in one namespace alone."""
        self.install(ROOT / "deploy/helm/flwrs-operator", "--set", "watchNamespace=default")
        kubectl("create", "namespace", "elsewhere")
        for namespace in ("default", "elsewhere"):
            kubectl("apply", "-n", namespace, "-f", "-", stdin=json.dumps({
                "apiVersion": "flwrs.hyarthi.github.io/v1alpha1", "kind": "FlwrsCluster",
                "metadata": {"name": "narrow"}, "spec": {"version": "0.0.0", "config": {}},
            }))
        kubectl("wait", "--for=jsonpath={.status.conditions[0].reason}=InvalidSpec", "flwrscluster/narrow", "--timeout=60s")
        assert not kubectl("get", "flwrscluster/narrow", "-n", "elsewhere", "-o", "jsonpath={.status}")
        self.assert_well()
        self.stop()


class Here:
    """The operator as a program on this machine."""

    def bucket_at(self, port):
        return f"http://127.0.0.1:{port}"

    def __init__(self, program, port, tmp):
        self.file = tmp / "operator.log"
        # Client-side apply keeps the whole definition in an annotation: it must fit.
        kubectl("apply", "-f", "-", stdin=run(str(program), "crds"))
        kubectl("wait", "--for=condition=Established", *DEFINITIONS, "--timeout=60s")
        self.process = subprocess.Popen(
            [str(program), "run", "--server-url", f"http://127.0.0.1:{port}"], stdout=open(self.file, "w"), stderr=subprocess.STDOUT
        )

    def upgrade(self):
        pass

    def assert_well(self):
        assert self.process.poll() is None, "the operator stopped"

    def log(self):
        return self.file.read_text()

    def stop(self):
        self.process.terminate()
        self.process.wait(20)


def main():
    dist = pathlib.Path(sys.argv[1])
    program = pathlib.Path(sys.argv[2]).resolve() if len(sys.argv) > 2 else None
    [bundle] = dist.glob(f"flwrs-cluster-[0-9]*-linux-{ARCH}.tar.gz")
    version = re.fullmatch(r"flwrs-cluster-(.+)-linux-\w+\.tar\.gz", bundle.name)[1]
    # What the engine calls its images, and what Kubernetes does.
    local, seen = ("localhost/", "localhost/") if ENGINE == "podman" else ("", "docker.io/library/")
    new, old = f"flwrs:{version}-cluster", os.environ.get("UPGRADE_FROM")
    if not old:
        run(ENGINE, "tag", f"{local}{new}", f"{local}flwrs:before")
    tmp = pathlib.Path(tempfile.mkdtemp())
    subprocess.run(["kind", "delete", "cluster", "--name", NAME], capture_output=True)
    operator = None
    port = free_port()
    try:
        run("kind", "create", "cluster", "--name", NAME, "--wait", "180s")
        for image in [f"{local}{new}", old or f"{local}flwrs:before", *([] if program else [f"{local}flwrs-operator:{version}"])]:
            load(image)
        kubectl("apply", "-f", "-", stdin=POSTGRES + "---" + S3)
        kubectl("create", "secret", "generic", "demo-files", "--from-literal=postgres-password=flwrs")
        operator = Here(program, port, tmp) if program else Installed(f"{seen}flwrs-operator", version, tmp)
        check(version, f"{seen}{new}", old or f"{seen}flwrs:before", packages_of(dist, "linux", ARCH, tmp), port, operator)
        operator.assert_well()
        operator.stop()
        if isinstance(operator, Installed):
            operator.check_one_namespace()
        operator = None
        print(f"ok   the operator (a cluster upgraded from {old or 'the same image'})", flush=True)
    except BaseException:
        if operator:
            print("---- operator\n" + operator.log()[-5000:], flush=True)
        for args in (["get", "flwrsclusters,scenes.flwrs.hyarthi.github.io,plugins.flwrs.hyarthi.github.io,statefulsets,pods,services", "-A", "-o", "wide"], ["get", CLUSTER, "-o", "jsonpath={.status}"], ["logs", "-l", "app.kubernetes.io/name=flwrs", "--tail=25", "--prefix"]):
            shown = subprocess.run(["kubectl", *args], capture_output=True, text=True)
            print(f"---- {' '.join(args)}\n{shown.stdout[-4000:]}{shown.stderr[-500:]}", flush=True)
        raise
    finally:
        if isinstance(operator, Here):
            operator.stop()
        shutil.rmtree(tmp)
        if not os.environ.get("KEEP"):
            subprocess.run(["kind", "delete", "cluster", "--name", NAME], capture_output=True)


def check(version, image, old_image, packages, port, operator):
    spec = {
        "version": "0.0.0-before",
        "image": old_image,
        "secretName": "demo-files",
        "resources": {"requests": {"cpu": "100m", "memory": "128Mi"}},
        "pod": {
            "volumes": [{"name": "shared", "persistentVolumeClaim": {"claimName": "shared"}}],
            "volumeMounts": [{"name": "shared", "mountPath": "/shared"}],
        },
        "config": {
            "stores": {"pg": {
                "backend": "postgres", "url": "postgres://flwrs@postgres:5432/flwrs", "tls": "disable",
                "password_file": "/etc/flwrs/secrets/postgres-password",
            }},
            "director": {"queue_store": "pg"},
            "cluster": {"files": {"type": "local", "root": "/shared"}},
        },
    }

    def apply():
        kubectl("apply", "-f", "-", stdin=json.dumps({
            "apiVersion": "flwrs.hyarthi.github.io/v1alpha1", "kind": "FlwrsCluster",
            "metadata": {"name": "demo"}, "spec": spec,
        }))
        return kubectl("get", CLUSTER, "-o", "jsonpath={.metadata.generation}")

    def ready(generation):
        # The status of this very spec.
        kubectl("wait", f"--for=jsonpath={{.status.observedGeneration}}={generation}", CLUSTER, "--timeout=60s")
        kubectl("wait", "--for=condition=Ready", CLUSTER, "--timeout=300s")
        status = json.loads(kubectl("get", CLUSTER, "-o", "jsonpath={.status}"))
        assert status["readyInstances"] == spec.get("instances", 3), status
        assert status["version"] == spec["version"], status

    # A scene before there's a cluster.
    declared = DeclaredScene()
    declared.apply()
    declared.until("ClusterNotFound")
    ticker, sink_package = packages
    plugin = DeclaredPlugin(ticker, operator)
    plugin.apply()
    plugin.until("ClusterNotFound")

    # No main database named.
    apply()
    kubectl("wait", "--for=jsonpath={.status.conditions[0].reason}=InvalidSpec", CLUSTER, "--timeout=60s")
    assert "db.main.store" in kubectl("get", CLUSTER, "-o", "jsonpath={.status.conditions[0].message}")
    spec["config"]["db"] = {"main": {"store": "pg"}}
    kubectl("rollout", "status", "deployment/postgres", "--timeout=180s")
    ready(apply())

    key, token = secret("demo-keys", "secret-key"), secret("demo-keys", "admin-token")
    api = Forward("service/demo", key, token, port)
    try:
        api.until("the API", lambda: api.call("GET", "/health/ready"))
        upload(api, [sink_package])
        plugin.install(api)
        scene, sink = scene_of(api)
        flowing(api, scene, sink)

        # The next version, an instance at a time.
        spec["version"], spec["image"] = version, image
        generation, fewest = apply(), 3
        deadline = time.monotonic() + 300
        while kubectl("get", CLUSTER, "-o", "jsonpath={.status.version}") != version:
            assert time.monotonic() < deadline, "the upgrade isn't through"
            up = kubectl("get", "statefulset/demo", "-o", "jsonpath={.status.readyReplicas}")
            fewest = min(fewest, int(up or 0))
            time.sleep(0.3)
        ready(generation)
        assert fewest == 2, f"{fewest} of 3 instances were ready at one time of the upgrade"
        api.again()
        assert secret("demo-keys", "secret-key") == key, "the key changed"
        running = {i["id"] for i in api.call("GET", "/cluster/instances?alive=true")["instances"]}
        assert running == {"demo-0", "demo-1", "demo-2"}, running
        flowing(api, scene, sink)
        declared.check(api)
        plugin.follow(api)
        flowing(api, scene, sink)

        operator.upgrade()

        # A vault without the CSI driver: refused, and nothing is touched. Taken
        # back, or the operator would try it again once the driver is there.
        spec["secretsStore"] = {"provider": "vault", "parameters": {}}
        refused = apply()
        kubectl("wait", f"--for=jsonpath={{.status.conditions[0].observedGeneration}}={refused}", CLUSTER, "--timeout=60s")
        kubectl("wait", "--for=jsonpath={.status.conditions[0].reason}=Error", CLUSTER, "--timeout=60s")
        assert "CSI driver" in kubectl("get", CLUSTER, "-o", "jsonpath={.status.conditions[0].message}")
        del spec["secretsStore"]
        ready(apply())
        # Another setting, and the passwords from a vault instead of the Secret
        # (the instances' own secret too: the same, since they change over one
        # at a time).
        spec["config"]["director"]["max_hops"] = 20
        store = open_vault("default", postgres_password="flwrs", cluster_secret=secret("demo-keys", "cluster-secret"))
        spec["secretsStore"] = {**store, "keys": ["cluster-secret"]}
        del spec["secretName"]
        spec["config"]["stores"]["pg"]["password_file"] = "/etc/flwrs/secrets-store/postgres-password"
        ready(apply())
        kubectl("delete", "secret", "demo-files")
        api.again()
        assert api.call("GET", "/server/info")["max_hops"] == 20
        flowing(api, scene, sink)
        # The first pods, the next version's, these: the operator's own upgrade
        # restarted none.
        revisions = kubectl("get", "controllerrevisions", "-l", "app.kubernetes.io/instance=demo", "-o", "name").split()
        assert len(revisions) == 3, revisions

        # As an autoscaler does it.
        kubectl("scale", CLUSTER, "--replicas=2")
        spec["instances"] = 2
        ready(kubectl("get", CLUSTER, "-o", "jsonpath={.metadata.generation}"))
        api.again()
        api.until("two instances", lambda: api.call("GET", "/cluster/instances?alive=true")["total"] == 2)
        flowing(api, scene, sink)
        plugin.go(api)
    finally:
        plugin.close()
        api.close()

    # A Service of somebody else's with the name the hub's would have.
    kubectl("create", "service", "clusterip", "demo-hub", "--tcp=1:1")
    spec["hubService"] = {}
    apply()
    kubectl("wait", "--for=jsonpath={.status.conditions[0].reason}=Error", CLUSTER, "--timeout=60s")
    assert kubectl("get", "service", "demo-hub", "-o", "jsonpath={.spec.ports[0].port}") == "1"
    kubectl("delete", "service", "demo-hub")
    ready(apply())
    assert kubectl("get", "service", "demo-hub", "-o", "jsonpath={.spec.ports[0].port}") == "7400"

    kubectl("delete", CLUSTER, "--timeout=60s")
    kubectl("wait", "--for=delete", "pod", "-l", "app.kubernetes.io/instance=demo", "--timeout=180s")
    kubectl("wait", "--for=delete", "secret/demo-keys", "--timeout=60s")
    assert "data-demo-0" in kubectl("get", "pvc", "-o", "name"), "the volumes went too"


class Declared:
    """A resource of the operator's."""

    def apply(self, name=None):
        kubectl("apply", "-f", "-", stdin=json.dumps({
            "apiVersion": "flwrs.hyarthi.github.io/v1alpha1", "kind": self.KIND.split(".")[0].capitalize(),
            "metadata": {"name": name or self.NAME}, "spec": self.spec,
        }))

    def status(self, name=None):
        return json.loads(kubectl("get", f"{self.KIND}/{name or self.NAME}", "-o", "jsonpath={.status}"))

    def until(self, reason, name=None):
        at = f"{self.KIND}/{name or self.NAME}"
        generation = kubectl("get", at, "-o", "jsonpath={.metadata.generation}")
        for path in (f"{{.status.observedGeneration}}={generation}", f"{{.status.conditions[0].reason}}={reason}"):
            kubectl("wait", f"--for=jsonpath={path}", at, "--timeout=120s")
        return self.status(name)


class DeclaredPlugin(Declared):
    """A Plugin resource: the ticker, from a bucket."""

    KIND, NAME = "plugin.flwrs.hyarthi.github.io", "ticker"

    def __init__(self, package, operator):
        self.package, self.port, self.forward = package, free_port(), None
        self.spec = {
            "clusterName": "demo", "checkEvery": "10s",
            "source": {"s3": {
                "bucket": "packages", "path": "plugins/ticker.zip", "provider": "custom", "endpoint": operator.bucket_at(self.port),
                "accessKeyId": S3_KEY, "secretAccessKeyRef": {"name": "bucket", "key": "secret"},
            }},
        }

    def curl(self, *args):
        for _ in range(60):
            if self.forward is None or self.forward.poll() is not None:
                self.forward = subprocess.Popen(
                    ["kubectl", "--context", CONTEXT, "port-forward", "service/s3", f"{self.port}:7070"],
                    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                )
            url = f"http://127.0.0.1:{self.port}/packages"
            done = subprocess.run(
                ["curl", "-sS", "--fail-with-body", "--aws-sigv4", "aws:amz:us-east-1:s3", "--user", f"{S3_KEY}:{S3_SECRET}", *args[:-1], url + args[-1]],
                capture_output=True, text=True,
            )
            if done.returncode == 0:
                return
            time.sleep(1)
        raise RuntimeError(f"the bucket: {done.stdout} {done.stderr}")

    def close(self):
        if self.forward:
            self.forward.kill()
            self.forward.wait()

    def put(self, package):
        self.curl("-T", str(package), "/plugins/ticker.zip")

    def install(self, api):
        self.until("InvalidSpec")  # its Secret isn't there
        kubectl("create", "secret", "generic", "bucket", f"--from-literal=secret={S3_SECRET}")
        self.curl("-X", "PUT", "")
        self.until("SourceMissing")
        self.put(self.package)
        version = self.until("Installed")["version"]
        assert api.call("GET", "/plugins/by-id/ticker")["version"] == version

        # Without a Secret, and nothing said of where that's fine.
        kubectl("apply", "-f", "-", stdin=json.dumps({
            "apiVersion": "flwrs.hyarthi.github.io/v1alpha1", "kind": "Plugin", "metadata": {"name": "nobodys"},
            "spec": {"clusterName": "demo", "source": {"s3": {"bucket": "packages", "path": "x.zip"}}},
        }))
        self.until("SourceNotAllowed", "nobodys")
        kubectl("delete", f"{self.KIND}/nobodys", "--timeout=60s")

    def follow(self, api):
        """Another package in its place, under running scenes. Its version stays: the program has to say the same."""
        newer = self.package.with_name("newer.zip")
        with zipfile.ZipFile(self.package) as old, zipfile.ZipFile(newer, "w", zipfile.ZIP_DEFLATED) as new:
            for entry in old.infolist():
                data = old.read(entry)
                if entry.filename == "manifest.json":
                    data = json.dumps(json.loads(data) | {"x-rebuilt": True})
                new.writestr(entry, data)
        self.put(newer)
        sha256 = hashlib.sha256(newer.read_bytes()).hexdigest()
        kubectl("wait", f"--for=jsonpath={{.status.sourceSha256}}={sha256}", f"{self.KIND}/ticker", "--timeout=120s")

        def installed():
            return api.call("GET", "/plugins/by-id/ticker")["archive_sha256"]

        assert installed() == sha256
        self.curl("-X", "DELETE", "/plugins/ticker.zip")
        self.until("SourceMissing")
        assert installed() == sha256, "the plugin went with its package"

    def go(self, api):
        kubectl("delete", f"{self.KIND}/ticker", "--wait=false")
        kubectl("wait", "--for=jsonpath={.status.conditions[0].reason}=InUse", f"{self.KIND}/ticker", "--timeout=60s")
        for left in api.call("GET", "/scenes")["scenes"]:
            if left["enabled"]:
                api.call("POST", f"/scenes/by-id/{left['id']}/disable")
            api.call("DELETE", f"/scenes/by-id/{left['id']}")
        kubectl("wait", "--for=delete", f"{self.KIND}/ticker", "--timeout=60s")
        assert "ticker" not in {p["id"] for p in api.call("GET", "/plugins?limit=200")["plugins"]}


class DeclaredScene(Declared):
    """A Scene resource: ticker to debug sink, the ticker's label from a Secret."""

    KIND, NAME = "scene.flwrs.hyarthi.github.io", "declared"

    def __init__(self):
        label = {"path": "/launch_args/label", "secretKeyRef": {"name": "label", "key": "text"}}
        note = {"configMapKeyRef": {"name": "note", "key": "note.txt"}}
        self.spec = {
            "clusterName": "demo",
            "nodes": {
                "tick": {"plugin": "ticker", "config": {"launch_args": {"interval": "200ms"}}, "secrets": [label]},
                "log": {"plugin": "debug-sink", "files": {"note.txt": note}, "position": [300, 0]},
            },
            "edges": [{"from": "tick", "to": "log"}],
        }

    def check(self, api):
        self.until("InvalidSpec")  # neither the Secret nor the ConfigMap
        kubectl("create", "secret", "generic", "label", "--from-literal=text=from a secret")
        kubectl("create", "configmap", "note", "--from-literal=note.txt=hello")
        scene = self.until("Running")["sceneId"]
        at = f"/scenes/by-id/{scene}"
        assert api.call("GET", at)["managed_by"] == "kubernetes:default/declared"

        def nodes():
            return {n["plugin_id"]: n for n in api.call("GET", f"{at}/nodes")}

        first = nodes()
        assert first["ticker"]["config"]["launch_args"]["label"] == "from a secret"
        sink = first["debug-sink"]["id"]
        assert api.call("GET", f"{at}/nodes/by-id/{sink}/uploads")[0]["name"] == "note.txt"
        flowing(api, scene, sink)

        # People can't change it; the resource can, and the nodes stay the same ones.
        try:
            api.call("POST", f"{at}/disable")
            raise AssertionError("a managed scene was disabled")
        except RuntimeError as e:
            assert ": 409 " in str(e), e
        self.spec["nodes"]["tick"]["config"]["launch_args"]["interval"] = "100ms"
        self.apply()
        self.until("Running")
        second = nodes()
        assert second["ticker"]["config"]["launch_args"]["interval"] == "100ms"
        assert {p: n["id"] for p, n in second.items()} == {p: n["id"] for p, n in first.items()}
        flowing(api, scene, sink)

        self.spec["nodes"]["tick"]["plugin"] = "no-such-plugin"
        self.apply()
        assert "no-such-plugin" in self.until("Refused")["conditions"][0]["message"]
        flowing(api, scene, sink)  # as it was

        self.spec["nodes"]["tick"]["plugin"] = "ticker"
        self.spec["enabled"] = False
        self.apply()
        self.until("Disabled")
        assert api.call("GET", at)["enabled"] is False

        # One is kept, the other goes.
        self.spec["deletionPolicy"] = "Keep"
        self.apply("kept")
        kept = self.until("Disabled", "kept")["sceneId"]
        assert kept != scene
        kubectl("delete", self.KIND, "declared", "kept", "--timeout=60s")
        left = {s["id"]: s for s in api.call("GET", "/scenes")["scenes"]}
        assert scene not in left and "managed_by" not in left[kept], left


if __name__ == "__main__":
    main()
