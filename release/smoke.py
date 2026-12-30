#!/usr/bin/env python3
"""Runs release bundles on this machine: does what we ship start and work?

    release/smoke.py <flavour>-<arch> <folder with the artefacts>

For each server flavour: unpacks its bundle with plugins, starts the server
with the bundle's own config (on a free port), waits until it's ready and
every plugin package of the bundle is installed, then runs a scene (ticker to
debug sink) until events arrive. The bundle without plugins must start too.
Python's standard library only, so it runs on every platform's runner.
"""

import json
import pathlib
import socket
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.error
import urllib.request
import zipfile

# Each server flavour, and what tells it from the others: features it has, and
# ones it must not have.
SERVERS = {
    "edge": ({"web-ui", "remote"}, {"postgres", "mysql", "swagger-ui", "cluster"}),
    "single": ({"web-ui", "remote", "postgres", "mysql", "swagger-ui"}, {"cluster"}),
    "cluster": ({"web-ui", "remote", "postgres", "mysql", "swagger-ui", "cluster"}, set()),
}
START = 120  # seconds: the plugins are unpacked and installed meanwhile


def unpack(archive, to):
    if archive.suffix == ".zip":
        with zipfile.ZipFile(archive) as z:
            z.extractall(to)
    else:
        with tarfile.open(archive) as t:
            t.extractall(to, filter="data")
    [folder] = to.iterdir()
    return folder


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Api:
    """A running server's API."""

    def __init__(self, base, headers=None):
        self.base, self.headers = base, headers or {}

    def ended(self):
        """What the server exited with, None while it runs."""

    def call(self, method, path, body=None):
        data = None if body is None else json.dumps(body).encode()
        request = urllib.request.Request(self.base + path, data=data, method=method, headers=self.headers)
        if data is not None:
            request.add_header("Content-Type", "application/json")
        try:
            with urllib.request.urlopen(request, timeout=60) as r:
                text = r.read()
        except urllib.error.HTTPError as e:
            raise RuntimeError(f"{method} {path}: {e.code} {e.read().decode()}") from None
        return json.loads(text) if text.strip() else None

    def until(self, what, check, seconds=START):
        """Waits until `check` returns something true."""
        deadline, last = time.monotonic() + seconds, None
        while time.monotonic() < deadline:
            if (code := self.ended()) is not None:
                raise RuntimeError(f"the server exited with {code}")
            try:
                last = check()
                if last:
                    return last
            except (OSError, RuntimeError) as e:
                last = e
            time.sleep(0.3)
        raise RuntimeError(f"{what}: not within {seconds} s ({last})")


class Server(Api):
    """A bundle's server, started in its folder."""

    def __init__(self, folder):
        config = folder / "config.toml"
        port = free_port()
        text = config.read_text(encoding="utf-8")
        assert text.count("port = 8080") == 1, "the bundle's config changed: update smoke.py"
        config.write_text(text.replace("port = 8080", f"port = {port}"), encoding="utf-8")
        super().__init__(f"http://127.0.0.1:{port}/api")
        self.log = open(folder / "server.log", "w+b")
        [exe] = [p for p in folder.iterdir() if p.name in ("flwrs-app", "flwrs-app.exe")]
        self.process = subprocess.Popen(
            [str(exe)], cwd=folder, stdout=self.log, stderr=subprocess.STDOUT
        )

    def ended(self):
        return self.process.poll()

    def stop(self):
        self.process.terminate()
        try:
            self.process.wait(30)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait()

    def tail(self):
        self.log.flush()
        self.log.seek(0)
        return self.log.read().decode("utf-8", "replace")[-6000:]


def check_features(server, flavour):
    features = set(server.call("GET", "/server/info")["features"])
    has, lacks = SERVERS[flavour]
    assert has <= features and not lacks & features, f"not {flavour}: {sorted(features)}"


def run_scene(server):
    scene = server.call("POST", "/scenes", {"name": "smoke"})["id"]
    at = f"/scenes/by-id/{scene}"

    def node(plugin, args):
        config = {"launch": "local", "launch_args": args}
        return server.call("POST", f"{at}/nodes", {"plugin_id": plugin, "config": config})["id"]

    ticker, sink = node("ticker", {"interval": "200ms"}), node("debug-sink", {})
    server.call("POST", f"{at}/edges", {"source_node_id": ticker, "target_node_id": sink})
    server.call("POST", f"{at}/enable")
    server.until(
        "events in the debug sink",
        lambda: len(server.call("GET", f"{at}/nodes/by-id/{sink}/events?limit=5")["entries"]) >= 3,
        60,
    )
    server.call("POST", f"{at}/disable")


def check(archive, flavour, scene):
    # Windows may hold a stopped program's files a little longer.
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as tmp:
        folder = unpack(archive, pathlib.Path(tmp))
        packages = len(list(folder.glob("plugins/*.zip")))
        server = Server(folder)
        try:
            server.until("ready", lambda: server.call("GET", "/health/ready"))
            check_features(server, flavour)
            # The list has the built-in node types too.
            def installed():
                found = server.call("GET", "/plugins?limit=200")["plugins"]
                return sum(1 for p in found if not p["id"].startswith("flwrs."))
            if scene:
                assert packages > 30, f"only {packages} plugin packages in the bundle"
                server.until(f"{packages} plugins", lambda: installed() == packages)
                run_scene(server)
            print(f"ok   {archive.name}: {packages} plugins", flush=True)
        except Exception:
            print(f"---- the server's log ({archive.name})\n{server.tail()}", flush=True)
            raise
        finally:
            server.stop()
            server.log.close()


def main():
    platform, dist = sys.argv[1], pathlib.Path(sys.argv[2])
    failed = []
    for server in SERVERS:
        for kind in ("", "with-plugins-"):
            found = [
                p for p in dist.glob(f"flwrs-{server}-{kind}[0-9]*-{platform}.*")
                if p.name.endswith((".tar.gz", ".zip"))
            ]
            name = f"flwrs-{server}-{kind}…-{platform}"
            try:
                assert len(found) == 1, f"{len(found)} archives"
                check(found[0], server, scene=bool(kind))
            except Exception as e:
                print(f"FAIL {name}: {e}", flush=True)
                failed.append(f"{name}: {e}")
    if failed:
        sys.exit("\n".join(failed))


if __name__ == "__main__":
    main()
