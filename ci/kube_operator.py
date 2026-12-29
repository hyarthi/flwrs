#!/usr/bin/env python3
"""Tries the Kubernetes operator on a throwaway cluster (kind).

    ci/kube_operator.py <folder with the release artefacts> <the operator's program>

The program runs here, outside the cluster, with the cluster's kubeconfig. Else
as ci/chart.py, whose helpers and kind cluster it uses.

A FlwrsCluster with a bad config is refused and says why; mended, it comes up
and runs a scene; a changed config and a scale-down roll through while the scene
goes on; what isn't the operator's is left alone; deleted, everything but the
volumes goes. A Scene waits for its cluster, its plugins and its Secret, runs,
follows its changes, can't be changed by others, and goes with its resource.
"""

import json
import pathlib
import re
import subprocess
import sys
import tempfile

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent.parent / "release"))
from smoke import free_port  # noqa: E402

from chart import (
    ARCH, ENGINE, NAME, POSTGRES, Forward, flowing, kubectl, load, packages_of, run, scene_of, secret, upload,
)

CLUSTER = "flwrscluster/demo"


def main():
    dist, program = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2]).resolve()
    [bundle] = dist.glob(f"flwrs-cluster-[0-9]*-linux-{ARCH}.tar.gz")
    version = re.fullmatch(r"flwrs-cluster-(.+)-linux-\w+\.tar\.gz", bundle.name)[1]
    local = "localhost/flwrs" if ENGINE == "podman" else "flwrs"
    tmp = pathlib.Path(tempfile.mkdtemp())
    subprocess.run(["kind", "delete", "cluster", "--name", NAME], capture_output=True)
    operator = None
    port = free_port()
    log = open(tmp / "operator.log", "w")
    try:
        run("kind", "create", "cluster", "--name", NAME, "--wait", "180s")
        load(f"{local}:{version}-cluster")
        kubectl("apply", "-f", "-", stdin=POSTGRES)
        kubectl("create", "secret", "generic", "demo-files", "--from-literal=postgres-password=flwrs")
        # Client-side apply keeps the whole definition in an annotation: it must fit.
        kubectl("apply", "-f", "-", stdin=run(str(program), "crds"))
        kubectl("wait", "--for=condition=Established", "crd/flwrsclusters.flwrs.hyarthi.github.io", "crd/scenes.flwrs.hyarthi.github.io", "--timeout=60s")
        operator = subprocess.Popen([str(program), "run", "--server-url", f"http://127.0.0.1:{port}"], stdout=log, stderr=subprocess.STDOUT)
        check(version, "docker.io/library/flwrs" if ENGINE != "podman" else local, packages_of(dist, "linux", ARCH, tmp), port)
        assert operator.poll() is None, "the operator stopped"
        print("ok   the operator", flush=True)
    except BaseException:
        log.flush()
        print("---- operator\n" + (tmp / "operator.log").read_text()[-5000:], flush=True)
        for args in (["get", "flwrsclusters,scenes.flwrs.hyarthi.github.io,statefulsets,pods,services", "-o", "wide"], ["get", CLUSTER, "-o", "jsonpath={.status}"]):
            shown = subprocess.run(["kubectl", *args], capture_output=True, text=True)
            print(f"---- {' '.join(args)}\n{shown.stdout[-4000:]}{shown.stderr[-500:]}", flush=True)
        raise
    finally:
        if operator:
            operator.terminate()
            operator.wait(20)
        subprocess.run(["kind", "delete", "cluster", "--name", NAME], capture_output=True)


def check(version, repository, packages, port):
    spec = {
        "version": version,
        "image": f"{repository}:{version}-cluster",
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
        assert status["version"] == version, status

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
        declared.check(api)

        spec["config"]["director"]["max_hops"] = 20
        ready(apply())
        api.again()
        assert api.call("GET", "/server/info")["max_hops"] == 20
        flowing(api, scene, sink)
        assert secret("demo-keys", "secret-key") == key, "the key changed"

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
