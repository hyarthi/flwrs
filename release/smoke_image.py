#!/usr/bin/env python3
"""Runs the server images image.sh made on this machine: do they work?

    release/smoke_image.py <x86_64|aarch64> <folder with the artefacts> [<server> ...]

Each image runs as a locked-down cluster would run it (read-only root file
system, no capabilities): it gets ready and healthy, asks for its key, takes
one plugin from the mounted folder and one uploaded with the admin token (both
from the artefacts' plugin packages), runs a scene, stops cleanly, and a new
container on the same volume still has everything. The operator's image
(`operator`) only prints its resource definitions here: ci/kube_operator.py runs
it in Kubernetes.
"""

import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import urllib.request
import uuid

from smoke import SERVERS, Api, check_features, run_scene

KEY, TOKEN = "smoke-test-secret-key", "smoke-test-admin-token"
BUNDLES = {"edge": "nix-musl", "single": "linux", "cluster": "linux"}
ENGINE = os.environ.get("RELEASE_ENGINE") or ("podman" if shutil.which("podman") else "docker")


def engine(*args):
    done = subprocess.run([ENGINE, *args], capture_output=True, text=True, timeout=300)
    if done.returncode:
        raise RuntimeError(f"{ENGINE} {args[0]}: {done.stderr.strip()}")
    return done.stdout.strip()


class Container(Api):
    token = TOKEN

    def __init__(self, image, volume, packages):
        self.id = engine(
            "run", "-d", "--read-only", "--tmpfs", "/tmp", "--cap-drop", "ALL",
            "--security-opt", "no-new-privileges",
            "-e", f"FLWRS_SECRET_KEY={KEY}", "-e", f"FLWRS_ADMIN_TOKEN={TOKEN}",
            "-v", f"{volume}:/data", "-v", f"{packages}:/opt/flwrs/plugins:ro",
            "-p", "127.0.0.1::8080", image,
        )
        address = engine("port", self.id, "8080").splitlines()[0]
        super().__init__(f"http://{address}/api", {"Authorization": f"Bearer {KEY}"})

    def state(self, field):
        return engine("inspect", "--format", "{{.State." + field + "}}", self.id)

    def ended(self):
        return None if self.state("Running") == "true" else self.state("ExitCode")

    def upload(self, package):
        """POST /plugins as the web UI does it, with the admin token."""
        boundary = uuid.uuid4().hex
        body = (
            f'--{boundary}\r\nContent-Disposition: form-data; name="file"; '
            f'filename="{package.name}"\r\nContent-Type: application/zip\r\n\r\n'
        ).encode() + package.read_bytes() + f"\r\n--{boundary}--\r\n".encode()
        request = urllib.request.Request(self.base + "/plugins", data=body, method="POST")
        for name, value in self.headers.items():
            request.add_header(name, value)
        request.add_header("X-Flwrs-Admin-Token", self.token)
        request.add_header("Content-Type", f"multipart/form-data; boundary={boundary}")
        with urllib.request.urlopen(request, timeout=60) as answer:
            return json.loads(answer.read())["id"]


def packages_of(dist, flavour, arch, to):
    """The ticker's and the debug sink's packages, from any archive with plugins."""
    archives = sorted(dist.glob(f"flwrs-*plugins-[0-9]*-{flavour}-{arch}.tar.gz"), key=lambda p: p.stat().st_size)
    assert archives, f"no archive with plugins for {flavour}-{arch}"
    with tarfile.open(archives[0]) as archive:
        for member in archive:
            name = pathlib.PurePath(member.name).name
            if re.match(r"(ticker|debug-sink)-\d.*\.zip$", name):
                (to / name).write_bytes(archive.extractfile(member).read())
    [ticker], [sink] = to.glob("ticker-*.zip"), to.glob("debug-sink-*.zip")
    return ticker, sink


def check(server, arch, dist):
    [bundle] = dist.glob(f"flwrs-{server}-[0-9]*-{BUNDLES[server]}-{arch}.tar.gz")
    version = bundle.name.removeprefix(f"flwrs-{server}-").removesuffix(f"-{BUNDLES[server]}-{arch}.tar.gz")
    image = f"flwrs:{version}-{server}"
    if ENGINE == "podman":
        image = f"localhost/{image}"
    volume = f"flwrs-smoke-{uuid.uuid4().hex[:12]}"
    containers = []

    def start(packages):
        containers.append(Container(image, volume, packages))
        containers[-1].until("ready", lambda: containers[-1].call("GET", "/health/ready"))
        return containers[-1]

    # In the home folder: podman's machine on a Mac shares it, not /tmp.
    with tempfile.TemporaryDirectory(dir=pathlib.Path.home(), prefix=".flwrs-smoke-") as tmp:
        tmp = pathlib.Path(tmp)
        mounted = tmp / "plugins"
        mounted.mkdir()
        tmp.chmod(0o755)
        ticker, sink = packages_of(dist, BUNDLES[server], arch, tmp)
        shutil.copy(ticker, mounted)
        try:
            c = start(mounted)
            check_features(c, server)
            engine("exec", c.id, "test", "-s", "/etc/ssl/certs/ca-certificates.crt")  # else no HTTPS client starts
            try:
                Api(c.base).call("GET", "/scenes")
                raise AssertionError("the API answers without the key")
            except RuntimeError as e:
                assert ": 401 " in str(e), e
            assert c.upload(sink) == "debug-sink"
            run_scene(c)
            c.until("healthy", lambda: c.state("Health.Status") == "healthy", 90)
            engine("stop", "-t", "60", c.id)
            assert c.state("ExitCode") == "0", f"stopped with {c.state('ExitCode')}"
            c = start(mounted)
            plugins = {p["id"] for p in c.call("GET", "/plugins?limit=200")["plugins"]}
            assert {"ticker", "debug-sink"} <= plugins, f"after a restart: {sorted(plugins)}"
            assert [s["name"] for s in c.call("GET", "/scenes")["scenes"]] == ["smoke"]
            size = int(engine("image", "inspect", "--format", "{{.Size}}", image)) // 1_000_000
            print(f"ok   {image} ({arch}, {size} MB)", flush=True)
        except Exception:
            for c in containers:
                logs = subprocess.run([ENGINE, "logs", c.id], capture_output=True, text=True)
                print(f"---- {image}\n{(logs.stdout + logs.stderr)[-6000:]}", flush=True)
            raise
        finally:
            for c in containers:
                engine("rm", "-f", c.id)
            subprocess.run([ENGINE, "volume", "rm", "-f", volume], capture_output=True)


def check_operator(arch, dist):
    """It starts, locked down, and knows the resources its chart installs."""
    [bundle] = dist.glob(f"flwrs-operator-[0-9]*-nix-musl-{arch}.tar.gz")
    version = bundle.name.removeprefix("flwrs-operator-").removesuffix(f"-nix-musl-{arch}.tar.gz")
    image = f"{'localhost/' if ENGINE == 'podman' else ''}flwrs-operator:{version}"
    printed = engine("run", "--rm", "--read-only", "--cap-drop", "ALL", "--security-opt", "no-new-privileges", image, "crds")
    chart = pathlib.Path(__file__).resolve().parent.parent / "deploy/helm/flwrs-operator/files/crds.yaml"
    assert printed == chart.read_text().strip(), "its definitions aren't the chart's"
    size = int(engine("image", "inspect", "--format", "{{.Size}}", image)) // 1_000_000
    print(f"ok   {image} ({arch}, {size} MB)", flush=True)


def main():
    arch, dist = sys.argv[1], pathlib.Path(sys.argv[2])
    failed = []
    for server in sys.argv[3:] or [*SERVERS, "operator"]:
        try:
            if server == "operator":
                check_operator(arch, dist)
            else:
                check(server, arch, dist)
        except Exception as e:
            print(f"FAIL {server}: {type(e).__name__}: {e}", flush=True)
            failed.append(f"image {server} ({arch}): {e}")
    if failed:
        sys.exit("\n".join(failed))


if __name__ == "__main__":
    main()
