#!/usr/bin/env python3
"""Tries the Kubernetes operator on a throwaway cluster (kind).

    ci/kube_operator.py <folder with the release artefacts> <the operator's program>

The program runs here, outside the cluster, with the cluster's kubeconfig. Else
as ci/chart.py, whose helpers and kind cluster it uses.

A FlwrsCluster with a bad config is refused and says why; mended, it comes up
and runs a scene; a changed config and a scale-down roll through while the scene
goes on; what isn't the operator's is left alone; deleted, everything but the
volumes goes.
"""

import json
import pathlib
import re
import subprocess
import sys
import tempfile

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
    log = open(tmp / "operator.log", "w")
    try:
        run("kind", "create", "cluster", "--name", NAME, "--wait", "180s")
        load(f"{local}:{version}-cluster")
        kubectl("apply", "-f", "-", stdin=POSTGRES)
        kubectl("create", "secret", "generic", "demo-files", "--from-literal=postgres-password=flwrs")
        # Client-side apply keeps the whole definition in an annotation: it must fit.
        kubectl("apply", "-f", "-", stdin=run(str(program), "crds"))
        kubectl("wait", "--for=condition=Established", "crd/flwrsclusters.flwrs.hyarthi.github.io", "--timeout=60s")
        operator = subprocess.Popen([str(program), "run"], stdout=log, stderr=subprocess.STDOUT)
        check(version, "docker.io/library/flwrs" if ENGINE != "podman" else local, packages_of(dist, "linux", ARCH, tmp))
        assert operator.poll() is None, "the operator stopped"
        print("ok   the operator", flush=True)
    except BaseException:
        log.flush()
        print("---- operator\n" + (tmp / "operator.log").read_text()[-5000:], flush=True)
        for args in (["get", "flwrsclusters,statefulsets,pods,services", "-o", "wide"], ["get", CLUSTER, "-o", "jsonpath={.status}"]):
            shown = subprocess.run(["kubectl", *args], capture_output=True, text=True)
            print(f"---- {' '.join(args)}\n{shown.stdout[-4000:]}{shown.stderr[-500:]}", flush=True)
        raise
    finally:
        if operator:
            operator.terminate()
            operator.wait(20)
        subprocess.run(["kind", "delete", "cluster", "--name", NAME], capture_output=True)


def check(version, repository, packages):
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

    # No main database named.
    apply()
    kubectl("wait", "--for=jsonpath={.status.conditions[0].reason}=InvalidSpec", CLUSTER, "--timeout=60s")
    assert "db.main.store" in kubectl("get", CLUSTER, "-o", "jsonpath={.status.conditions[0].message}")
    spec["config"]["db"] = {"main": {"store": "pg"}}
    kubectl("rollout", "status", "deployment/postgres", "--timeout=180s")
    ready(apply())

    key, token = secret("demo-keys", "secret-key"), secret("demo-keys", "admin-token")
    api = Forward("service/demo", key, token)
    try:
        api.until("the API", lambda: api.call("GET", "/health/ready"))
        upload(api, packages)
        scene, sink = scene_of(api)
        flowing(api, scene, sink)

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


if __name__ == "__main__":
    main()
