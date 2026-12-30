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
by others, and goes with its resource. An upgrade of the chart upgrades the
resource definitions; uninstalled, it leaves them, and can be installed again,
for one namespace too.
"""

import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent.parent / "release"))
from smoke import free_port  # noqa: E402

from chart import (
    ARCH, ENGINE, NAME, POSTGRES, ROOT, Forward, flowing, helm, kubectl, load, packages_of, run, scene_of, secret, upload,
)

CLUSTER = "flwrscluster/demo"
DEFINITIONS = ("crd/flwrsclusters.flwrs.hyarthi.github.io", "crd/scenes.flwrs.hyarthi.github.io")
OPERATOR = "flwrs-operator"  # its release, namespace and Deployment


class Installed:
    """The operator in the cluster, by its chart: an older one at first."""

    def __init__(self, repository, version, tmp):
        self.values = ["--set", f"image.repository={repository},image.tag={version}"]
        old = tmp / "older-chart"
        shutil.copytree(ROOT / "deploy/helm/flwrs-operator", old)
        definitions = old / "files/crds.yaml"
        text = definitions.read_text()
        assert text.count("name: Reason\n") == 2
        definitions.write_text(text.replace("name: Reason\n", "name: Why\n"))
        self.install(old)
        assert self.columns() == ["Why", "Why"]

    def install(self, chart, *more):
        helm("upgrade", "--install", OPERATOR, str(chart), "-n", OPERATOR, "--create-namespace", "--wait", "--timeout", "3m", *self.values, *more)

    def columns(self):
        """How the definitions call the reason: tells the older from the new."""
        path = "jsonpath={.spec.versions[0].additionalPrinterColumns[*].name}"
        return [n for d in DEFINITIONS for n in kubectl("get", d, "-o", path).split() if n in ("Why", "Reason")]

    def upgrade(self):
        self.install(ROOT / "deploy/helm/flwrs-operator", "--set", "logLevel=debug")
        assert self.columns() == ["Reason", "Reason"], "the definitions weren't upgraded"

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
        kubectl("apply", "-f", "-", stdin=POSTGRES)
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
        for args in (["get", "flwrsclusters,scenes.flwrs.hyarthi.github.io,statefulsets,pods,services", "-A", "-o", "wide"], ["get", CLUSTER, "-o", "jsonpath={.status}"], ["logs", "-l", "app.kubernetes.io/name=flwrs", "--tail=25", "--prefix"]):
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
        upload(api, packages)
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

        operator.upgrade()

        spec["config"]["director"]["max_hops"] = 20
        ready(apply())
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
    finally:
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


class DeclaredScene:
    """A Scene resource: ticker to debug sink, the ticker's label from a Secret."""

    KIND = "scene.flwrs.hyarthi.github.io"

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

    def apply(self, name="declared"):
        kubectl("apply", "-f", "-", stdin=json.dumps({
            "apiVersion": "flwrs.hyarthi.github.io/v1alpha1", "kind": "Scene", "metadata": {"name": name}, "spec": self.spec,
        }))

    def status(self, name="declared"):
        return json.loads(kubectl("get", f"{self.KIND}/{name}", "-o", "jsonpath={.status}"))

    def until(self, reason, name="declared"):
        generation = kubectl("get", f"{self.KIND}/{name}", "-o", "jsonpath={.metadata.generation}")
        for path in (f"{{.status.observedGeneration}}={generation}", f"{{.status.conditions[0].reason}}={reason}"):
            kubectl("wait", f"--for=jsonpath={path}", f"{self.KIND}/{name}", "--timeout=120s")
        return self.status(name)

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
