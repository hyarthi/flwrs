#!/usr/bin/env python3
"""flwrs next to other workflow tools: the same workflow, one container each.

  compare.py --image <flwrs image> --plugins <folder> [--tools …] [--flows …] [--quick]

See README.md. Results are appended to --out, a JSON object a line.
"""

import argparse
import json
import os
import ssl
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
STEPS = 18  # of the flow `chain`
NETWORK, TOOL, BROKER = "flwrs-compare", "flwrs-compare-tool", "flwrs-compare-mqtt"
LIMITS = ["--cpus", "3", "--memory", "3g", "--network", NETWORK, "--name", TOOL]
IMAGES = {
    "broker": "docker.io/library/eclipse-mosquitto:2.1.4-alpine",
    "load": "docker.io/library/python:3.14-alpine",
    "nodered": "docker.io/nodered/node-red:4.1.20-22",
    "ekuiper": "docker.io/lfedge/ekuiper:2.4.5",
    "n8n": "docker.io/n8nio/n8n:3.7.7",
    "nifi": "docker.io/apache/nifi:2.13.0",
}
PASSWORD = "benchmark-benchmark"  # of throwaway containers, on loopback


def run(*command, stdin=None, check=True):
    done = subprocess.run(command, capture_output=True, text=True, input=stdin)
    if check and done.returncode:
        raise RuntimeError(f"{' '.join(command)}: {done.stdout[-600:]} {done.stderr[-600:]}")
    return done.stdout.strip()


def podman(*args, **kwargs):
    return run("podman", *args, **kwargs)


ONE_SCORE = "const score = a.reduce((s, x) => s + x.distance, 0) + Math.max(...a.map((x) => x.kurtosis)) / 3;\n"


class NotPossible(Exception):
    pass


def start(image, *options, command=(), files=()):
    """Starts the tool; `files`: (path here, path in the container)."""
    podman("create", *LIMITS, *options, image, *command)
    for source, target in files:
        podman("cp", source, f"{TOOL}:{target}")
    podman("start", TOOL)


def clean():
    # With their volumes: some images keep gigabytes in unnamed ones.
    podman("rm", "--force", "--volumes", "--ignore", TOOL, BROKER)


def http(method, url, body=None, headers=None, form=None, context=None):
    data = None if body is None else json.dumps(body).encode()
    headers = {"content-type": "application/json", **(headers or {})}
    if form:
        data = urllib.parse.urlencode(form).encode()
        headers["content-type"] = "application/x-www-form-urlencoded"
    request = urllib.request.Request(url, method=method, data=data, headers=headers)
    try:
        return urllib.request.urlopen(request, timeout=60, context=context).read().decode()
    except urllib.error.HTTPError as e:
        raise RuntimeError(f"{method} {url}: {e.code} {e.read()[:900]}") from e


def wait(ready, seconds=180):
    end = time.time() + seconds
    while True:
        try:
            return ready()
        except (OSError, RuntimeError):
            if time.time() > end:
                raise
            time.sleep(1)


def written(folder, name, content):
    path = os.path.join(folder, name)
    with open(path, "w") as f:
        json.dump(content, f)
    os.chmod(path, 0o644)
    return path


# The tools. Each function starts one with the flow running:
#   one    a calculation on each message (Celsius to Fahrenheit)
#   chain  18 steps, each adding 1 to `n`
#   analysis  a vibration measurement: three axes analysed, joined and scored;
#          and `one` next to it, on topics of its own (in/y, out/y)


def script(name):
    with open(os.path.join(HERE, "analysis", name)) as f:
        return f.read()


def flwrs(flow, options):
    start(
        options.image, "--init", "-p", "18080:8080", "-e", f"FLWRS_SECRET_KEY={PASSWORD}", "--tmpfs", "/tmp",
        "-v", f"{os.path.abspath(options.plugins)}:/opt/flwrs/plugins:ro",
    )  # fmt: skip
    base = "http://127.0.0.1:18080/api"

    def call(method, path, body=None):
        return json.loads(http(method, base + path, body, {"authorization": f"Bearer {PASSWORD}"}) or "{}")

    wait(lambda: call("GET", "/scenes"))
    scene = call("POST", "/scenes", {"name": "compare"})["id"]
    broker = {"broker_url": "mqtt://mqtt:1883"}

    def node(key, plugin, args, threads=None):
        config = {"launch_args": args, **({"runtime": {"threads": threads}} if threads else {})}
        return {"op": "create_node", "key": key, "name": key, "plugin_id": plugin, "config": config}

    def edge(source, target, mapping=None):
        op = {"op": "create_edge", "source_node_id": f"${source}", "target_node_id": f"${target}"}
        return {**op, "mapping": mapping} if mapping else op

    lua = (
        "local p = json.decode(payload.payload)\n"
        "p.fahrenheit = p.celsius * 9 / 5 + 32\n"
        "return { payload = json.encode(p) }"
    )
    ops = [
        node("in", "mqtt-source", {**broker, "subscriptions": [{"filter": "in/x", "qos": 1}]}),
        node("out", "mqtt-sink", {**broker, "default_topic": "out/x"}),
    ]
    if flow == "one":
        ops.append(edge("in", "out", {"script": {"lua": lua}}))
    elif flow == "analysis":
        fields = lambda types: {"fields": [{"key": k, "type": t} for k, t in types.items()]}  # noqa: E731
        ids = {"device": "STRING", "t": "I64", "v": "I64"}
        result = {**ids, "rms": "F64", "kurtosis": "F64", "nearest": "I64", "distance": "F64"}
        ops += [
            node("in2", "mqtt-source", {**broker, "subscriptions": [{"filter": "in/y", "qos": 1}]}),
            node("out2", "mqtt-sink", {**broker, "default_topic": "out/y"}),
            edge("in2", "out2", {"script": {"lua": lua}}),
        ]
        if options.single:
            lua = "local p = payload\nreturn { payload = json.encode({ device = p.device, t = p.t, v = p.v, score = p.distance + p.kurtosis / 3 }) }"
            decode = {"target": ".", "source": "payload", "decode": "json"}
            ops += [
                node("all", "compare-spectrum", {"axis": "all"}, options.threads),
                edge("in", "all", {"mode": "replace", "rules": [decode]}),
                edge("all", "out", {"script": {"lua": lua}}),
            ]
        else:
            ops.append(node("join", "join", {"schema": fields(result), "group_by": "t", "count": 3, "timeout": "1m"}))
        for axis in "" if options.single else "xyz":
            rules = [{"target": ".", "source": "payload", "decode": "json"}]
            if options.lua:
                schemas = {"in": fields({**ids, axis: "PACKED_I32"}), "out": fields(result)}
                limits = {"max_instructions": 100_000_000, "timeout_ms": 5000}
                code = script("analysis.lua").replace("payload.samples", f"payload.{axis}")
                ops.append(node(axis, "script-transform", {"schemas": schemas, "script": code, "limits": limits}))
            else:
                ops.append(node(axis, "compare-spectrum", {"axis": axis}))
                rules += [{"target": other, "delete": True} for other in "xyz" if other != axis]
            ops += [edge("in", axis, {"mode": "replace", "rules": rules}), edge(axis, "join")]
        score = (
            "local a, sum, kurtosis, nearest = payload.items, 0, 0, {}\n"
            "for i = 1, #a do\n"
            "  sum = sum + a[i].distance\n"
            "  kurtosis = math.max(kurtosis, a[i].kurtosis)\n"
            "  nearest[i] = a[i].nearest\n"
            "end\n"
            "return { payload = json.encode({ device = a[1].device, t = a[1].t, v = a[1].v,"
            " score = sum + kurtosis / 3, nearest = nearest }) }"
        )
        if not options.single:
            ops.append(edge("join", "out", {"script": {"lua": score}}))
    else:
        types = {"device": "STRING", "celsius": "F64", "n": "I64", "t": "I64"}
        schema = {"fields": [{"key": k, "type": t} for k, t in types.items()]}
        code = "return { device = payload.device, celsius = payload.celsius, t = payload.t, n = payload.n + 1 }"
        args = {"schemas": {"in": schema, "out": schema}, "script": code}
        ops += [node(f"s{k}", "script-transform", args) for k in range(STEPS)]
        decode = {"target": ".", "source": "payload", "decode": "json"}
        encode = {"target": "payload", "source": ".", "encode": "json"}
        ops.append(edge("in", "s0", {"mode": "replace", "rules": [decode]}))
        ops += [edge(f"s{k}", f"s{k + 1}") for k in range(STEPS - 1)]
        ops.append(edge(f"s{STEPS - 1}", "out", {"mode": "replace", "rules": [encode]}))
    call("POST", f"/scenes/by-id/{scene}/graph/batch", {"ops": ops})
    call("POST", f"/scenes/by-id/{scene}/enable")


def nodered(flow, options):
    fahrenheit = "msg.payload.fahrenheit = msg.payload.celsius * 9 / 5 + 32;\nreturn msg;"
    codes = {
        "one": [fahrenheit],
        "chain": ["msg.payload.n += 1;\nreturn msg;"] * STEPS,
        "analysis": [],
    }[flow]
    common = {"z": "tab", "x": 0, "y": 0}
    mqtt = {**common, "qos": "1", "broker": "broker"}
    nodes = [
        {"id": "tab", "type": "tab", "label": "compare"},
        {"id": "broker", "type": "mqtt-broker", "broker": "mqtt", "port": "1883", "clientid": "nodered",
         "autoConnect": True, "protocolVersion": "4", "keepalive": "60", "cleansession": True},
        {**mqtt, "id": "in", "type": "mqtt in", "topic": "in/x", "datatype": "json", "wires": [["f0"]]},
        {**mqtt, "id": "out", "type": "mqtt out", "topic": "out/x", "wires": []},
    ]  # fmt: skip
    for k, code in enumerate(codes):
        following = f"f{k + 1}" if k + 1 < len(codes) else "out"
        nodes.append({**common, "id": f"f{k}", "type": "function", "func": code, "outputs": 1, "wires": [[following]]})
    if flow == "analysis":
        function = {**common, "type": "function", "outputs": 1}
        for k, axis in enumerate("xyz"):
            code = (
                "const { device, t, v } = msg.payload;\n"
                f"const a = context.get('analyse')(msg.payload.{axis}, context.get('references'));\n"
                "msg.payload = { device, t, v, ...a };\n"
                f"msg.parts = {{ id: String(t), index: {k}, count: 3, type: 'array' }};\n"
                "return msg;"
            )
            # Once, when the node starts: the signatures are kept in memory.
            begin = script("analysis.js") + "\ncontext.set('analyse', analyse);\ncontext.set('references', references());"
            nodes.append({**function, "id": axis, "func": code, "initialize": begin, "wires": [["join"]]})
        score = (
            "const a = msg.payload, { device, t, v } = a[0];\n"
            "const score = a.reduce((s, x) => s + x.distance, 0) + Math.max(...a.map((x) => x.kurtosis)) / 3;\n"
            "msg.payload = { device, t, v, score, nearest: a.map((x) => x.nearest) };\nreturn msg;"
        )
        nodes[2]["wires"] = [["x", "y", "z"]]
        nodes += [
            {**common, "id": "join", "type": "join", "mode": "auto", "wires": [["score"]]},
            {**function, "id": "score", "func": score, "wires": [["out"]]},
            {**mqtt, "id": "in2", "type": "mqtt in", "topic": "in/y", "datatype": "json", "wires": [["f"]]},
            {**function, "id": "f", "func": fahrenheit, "wires": [["out2"]]},
            {**mqtt, "id": "out2", "type": "mqtt out", "topic": "out/y", "wires": []},
        ]
        if options.single:
            code = (
                "const { device, t, v, x, y, z } = msg.payload, analyse = context.get('analyse');\n"
                "const a = [x, y, z].map((s) => analyse(s, context.get('references')));\n" + ONE_SCORE +
                "msg.payload = { device, t, v, score, nearest: a.map((x) => x.nearest) };\nreturn msg;"
            )  # fmt: skip
            nodes[2]["wires"] = [["all"]]
            nodes = [n for n in nodes if n["id"] not in ("x", "y", "z", "join", "score")]
            nodes.append({**function, "id": "all", "func": code, "initialize": begin, "wires": [["out"]]})
    with tempfile.TemporaryDirectory() as folder:
        start(IMAGES["nodered"], files=[(written(folder, "flows.json", nodes), "/data/flows.json")])


def ekuiper(flow, _):
    if flow == "analysis":
        raise NotPossible("its SQL has no FFT, and its standard image no script functions: it needs a plugin")
    start(
        IMAGES["ekuiper"], "-p", "19081:9081", "-e", "MQTT_SOURCE__DEFAULT__SERVER=tcp://mqtt:1883",
        "-e", "KUIPER__BASIC__RESTIP=0.0.0.0",
    )  # fmt: skip
    base = "http://127.0.0.1:19081"
    wait(lambda: http("GET", base + "/"))

    def stream(name, source, kind):
        sql = f'CREATE STREAM {name} () WITH (DATASOURCE="{source}", FORMAT="JSON", TYPE="{kind}")'
        http("POST", base + "/streams", {"sql": sql})

    steps = 1 if flow == "one" else STEPS
    stream("s0", "in/x", "mqtt")
    for k in range(1, steps):
        stream(f"s{k}", f"step/{k}", "memory")
    for k in reversed(range(steps)):
        sql = {
            "one": "SELECT *, celsius*9/5+32 AS fahrenheit FROM s0",
            "chain": f"SELECT device, celsius, t, n+1 AS n FROM s{k}",
        }[flow]
        action = {"memory": {"topic": f"step/{k + 1}", "sendSingle": True}}
        if k + 1 == steps:
            action = {"mqtt": {"server": "tcp://mqtt:1883", "topic": "out/x", "qos": 1, "sendSingle": True}}
        http("POST", base + "/rules", {"id": f"r{k}", "sql": sql, "actions": [action]})


def n8n(flow, options):
    credentials = {"mqtt": {"id": "broker", "name": "broker"}}

    def node(name, kind, version, parameters, **more):
        kind = f"n8n-nodes-base.{kind}"
        return {"id": name, "name": name, "type": kind, "typeVersion": version, "position": [0, 0],
                "parameters": parameters, **more}  # fmt: skip

    def receive(topic):
        return {"topics": f"{topic}:1", "options": {"jsonParseBody": True, "onlyMessage": False}}

    nodes = [node("in", "mqttTrigger", 1, receive("in/x"), credentials=credentials)]
    for k in range({"one": 1, "chain": STEPS, "analysis": 0}[flow]):
        item = "$json.message" if k == 0 else "$json"
        change = {"one": f"fahrenheit: {item}.celsius*9/5+32", "chain": f"n: {item}.n+1"}[flow]
        output = "={{ JSON.stringify({..." + item + ", " + change + "}) }}"
        nodes.append(node(f"s{k}", "set", 3.4, {"mode": "raw", "jsonOutput": output, "options": {}}))
    send = {"topic": "out/x", "sendInputData": True, "options": {"qos": 1}}
    nodes.append(node("out", "mqtt", 1, send, credentials=credentials))
    links = {
        a["name"]: {"main": [[{"node": b["name"], "type": "main", "index": 0}]]} for a, b in zip(nodes, nodes[1:])
    }
    others = []
    if flow == "analysis":
        to = lambda name, index=0: {"node": name, "type": "main", "index": index}  # noqa: E731
        for axis in "xyz":
            code = script("analysis.js") + (
                "\nconst refs = references();\nreturn $input.all().map(({ json: { message: p } }) =>"
                f" ({{ json: {{ device: p.device, t: p.t, v: p.v, ...analyse(p.{axis}, refs) }} }}));"
            )
            nodes.append(node(axis, "code", 2, {"jsCode": code}))
        score = (
            "const a = $input.all().map((i) => i.json), { device, t, v } = a[0];\n"
            "const score = a.reduce((s, x) => s + x.distance, 0) + Math.max(...a.map((x) => x.kurtosis)) / 3;\n"
            "return [{ json: { device, t, v, score, nearest: a.map((x) => x.nearest) } }];"
        )
        nodes += [node("join", "merge", 3, {"mode": "append", "numberInputs": 3}), node("score", "code", 2, {"jsCode": score})]
        links = {
            "in": {"main": [[to(axis) for axis in "xyz"]]},
            **{axis: {"main": [[to("join", k)]]} for k, axis in enumerate("xyz")},
            "join": {"main": [[to("score")]]},
            "score": {"main": [[to("out")]]},
        }
        if options.single:
            code = script("analysis.js") + (
                "\nconst refs = references();\nreturn $input.all().map(({ json: { message: p } }) => {\n"
                "const { device, t, v } = p, a = [p.x, p.y, p.z].map((s) => analyse(s, refs));\n" + ONE_SCORE +
                "return { json: { device, t, v, score, nearest: a.map((x) => x.nearest) } };\n});"
            )  # fmt: skip
            nodes = [n for n in nodes if n["name"] in ("in", "out")] + [node("all", "code", 2, {"jsCode": code})]
            links = {"in": {"main": [[to("all")]]}, "all": {"main": [[to("out")]]}}
        output = "={{ JSON.stringify({...$json.message, fahrenheit: $json.message.celsius*9/5+32}) }}"
        light = [
            node("in2", "mqttTrigger", 1, receive("in/y"), credentials=credentials),
            node("f", "set", 3.4, {"mode": "raw", "jsonOutput": output, "options": {}}),
            node("out2", "mqtt", 1, {**send, "topic": "out/y"}, credentials=credentials),
        ]
        others = [(light, {"in2": {"main": [[to("f")]]}, "f": {"main": [[to("out2")]]}})]
    # Runs aren't stored: they'd be most of the work.
    settings = {"executionOrder": "v1", "saveDataSuccessExecution": "none", "saveExecutionProgress": False}
    workflows = [
        {"id": f"compare{k}", "name": f"compare{k}", "active": False, "nodes": nodes, "connections": links,
         "settings": settings}
        for k, (nodes, links) in enumerate([(nodes, links), *others])
    ]  # fmt: skip
    broker = {"id": "broker", "name": "broker", "type": "mqtt",
              "data": {"protocol": "mqtt", "host": "mqtt", "port": 1883, "clean": True}}  # fmt: skip
    off = ["N8N_DIAGNOSTICS_ENABLED", "N8N_VERSION_NOTIFICATIONS_ENABLED", "N8N_TEMPLATES_ENABLED"]
    environment = ["EXECUTIONS_DATA_SAVE_ON_SUCCESS=none", *(f"{name}=false" for name in off)]
    with tempfile.TemporaryDirectory() as folder:
        files = [
            (written(folder, "workflow.json", workflows), "/tmp/workflow.json"),
            (written(folder, "credentials.json", [broker]), "/tmp/credentials.json"),
        ]
        start(IMAGES["n8n"], "-p", "15678:5678", *(x for e in environment for x in ("-e", e)), files=files)
    ready = lambda: http("GET", "http://127.0.0.1:15678/healthz/readiness")  # noqa: E731
    wait(ready)
    podman("exec", TOOL, "n8n", "import:credentials", "--input=/tmp/credentials.json")
    podman("exec", TOOL, "n8n", "import:workflow", "--input=/tmp/workflow.json")
    for workflow in workflows:
        podman("exec", TOOL, "n8n", "publish:workflow", f"--id={workflow['id']}")
    podman("restart", TOOL)
    wait(ready)


def nifi(flow, options):
    # Two settings of the server: finished content isn't archived (with it,
    # NiFi stops writing while its disk is more than about 90 % full), and
    # its history is kept small. Neither is what's measured.
    properties = {
        "nifi.content.repository.archive.enabled": "false",
        "nifi.provenance.repository.max.storage.size": "500 MB",
    }
    edit = " ".join(f"-e 's/^{k}=.*/{k}={v}/'" for k, v in properties.items())
    start(
        IMAGES["nifi"], "-p", "18443:8443", "-e", "SINGLE_USER_CREDENTIALS_USERNAME=compare",
        "-e", f"SINGLE_USER_CREDENTIALS_PASSWORD={PASSWORD}", "-e", "NIFI_WEB_PROXY_HOST=127.0.0.1:18443",
        "--entrypoint", "bash", command=["-c", f"sed -i {edit} conf/nifi.properties && exec ../scripts/start.sh"],
    )  # fmt: skip
    base = "https://127.0.0.1:18443/nifi-api"
    context = ssl._create_unverified_context()  # its own certificate, on loopback
    token = {}

    def call(method, path, body=None):
        return json.loads(http(method, base + path, body, token, context=context) or "{}")

    def login():
        form = {"username": "compare", "password": PASSWORD}
        token["authorization"] = "Bearer " + http("POST", base + "/access/token", form=form, context=context)

    wait(login)
    root = call("GET", "/flow/process-groups/root")["processGroupFlow"]["id"]
    new = {"revision": {"version": 0}}

    def types(path, key):
        return {t["type"].split(".")[-1]: t for t in call("GET", path)[key]}

    processors = types("/flow/processor-types", "processorTypes")
    services = types("/flow/controller-service-types", "controllerServiceTypes")

    def service(name):
        kind = services[name]
        component = {"type": kind["type"], "bundle": kind["bundle"]}
        made = call("POST", f"/process-groups/{root}/controller-services", {**new, "component": component})
        enabled = {"revision": made["revision"], "state": "ENABLED"}
        call("PUT", f"/controller-services/{made['id']}/run-status", enabled)
        return made["id"]

    def processor(name, properties, unused=(), **config):
        kind = processors[name]
        component = {"type": kind["type"], "bundle": kind["bundle"], "position": {"x": 0, "y": 0}}
        made = call("POST", f"/process-groups/{root}/processors", {**new, "component": component})
        names = {d["displayName"]: key for key, d in made["component"]["config"]["descriptors"].items()}
        config = {
            "properties": {names.get(k, k): v for k, v in properties.items()},
            "autoTerminatedRelationships": list(unused),
            "schedulingPeriod": "0 sec",
            "yieldDuration": "1 ms",  # 1 s by default: up to a second of latency at low rates
            **config,
        }
        call("PUT", f"/processors/{made['id']}", {"revision": made["revision"], "component": {"id": made["id"], "config": config}})
        return made["id"]

    # Records, so that messages arriving together travel as one batch: how
    # NiFi's guides say to handle many small messages.
    records = {"Record Reader": service("JsonTreeReader"), "Record Writer": service("JsonRecordSetWriter")}
    mqtt = {"Broker URI": "tcp://mqtt:1883", "Quality of Service": "1", **records}
    receive = {**mqtt, "Topic Filter": "in/x", "Max Queue Size": "100000", "Add Attributes as Fields": "false"}
    send = {**mqtt, "Topic": "out/x", "Retain Message": "false"}
    publish = lambda settings: processor("PublishMQTT", settings, ["success"])  # noqa: E731

    def records_chain(change, steps, receive, send):
        chain = [processor("ConsumeMQTT", receive, ["parse.failure"])]
        for _ in range(steps):
            chain.append(processor("UpdateRecord", {**records, **change}, ["failure"], runDurationMillis=25))
        return [*chain, publish(send)]

    fahrenheit = {"/celsius": "${field.value:toDecimal():multiply(1.8):plus(32)}"}
    if flow == "one":
        chains = [records_chain(fahrenheit, 1, receive, send)]
    elif flow == "chain":
        chains = [records_chain({"/n": "${field.value:toNumber():plus(1)}"}, STEPS, receive, send)]
    else:
        # One script for the whole message, run on three messages at once.
        single = lambda settings: {k: v for k, v in settings.items() if k not in records}  # noqa: E731
        alone = {k: v for k, v in single(receive).items() if k != "Add Attributes as Fields"}
        body = {"Script Body": script("analysis.groovy")}
        chains = [
            [
                processor("ConsumeMQTT", alone),
                processor("ExecuteGroovyScript", body, ["failure"], concurrentlySchedulableTaskCount=options.nifi_tasks),
                publish(single(send)),
            ],
            records_chain(fahrenheit, 1, {**receive, "Topic Filter": "in/y"}, {**send, "Topic": "out/y"}),
        ]
    for chain in chains:
        for k, (a, b) in enumerate(zip(chain, chain[1:])):
            end = lambda i: {"id": i, "groupId": root, "type": "PROCESSOR"}  # noqa: E731
            chosen = ["Message" if k == 0 else "success"]
            link = {"source": end(a), "destination": end(b), "selectedRelationships": chosen}
            call("POST", f"/process-groups/{root}/connections", {**new, "component": link})
        # What couldn't be published is tried again.
        again = {"source": end(chain[-1]), "destination": end(chain[-1]), "selectedRelationships": ["failure"]}
        call("POST", f"/process-groups/{root}/connections", {**new, "component": again})
    time.sleep(3)
    for id in sum(chains, []):
        component = call("GET", f"/processors/{id}")["component"]
        if component["validationStatus"] != "VALID":
            raise RuntimeError(f"{component['name']}: {component.get('validationErrors')}")
    call("PUT", f"/flow/process-groups/{root}", {"id": root, "state": "RUNNING"})


TOOLS = {"flwrs": flwrs, "nodered": nodered, "ekuiper": ekuiper, "n8n": n8n, "nifi": nifi}


def usage(id):
    with open(os.path.join(HERE, "usage.sh")) as f:
        script = f.read()
    # On Linux the containers run on this machine, else in podman's VM.
    root = ["sudo"] if os.uname().sysname == "Linux" else ["podman", "machine", "ssh", "sudo"]
    cpu, memory, processes, now = map(int, run(*root, "sh", "-s", id, stdin=script).split())
    return {"cpu": cpu / 1e6, "memory": memory / 1024, "processes": processes, "time": now / 1e9}


def cores(a, b):
    return round((b["cpu"] - a["cpu"]) / (b["time"] - a["time"]), 3)


def phases(tool, flow, quick):
    """(load, seconds, the load of `one` next to it)"""
    if flow == "analysis":
        if quick:
            return [("rate:5", 4, "rate:20")]
        return [
            ("rate:10", 15, None), ("max:4", 12, None), ("max:16", 12, None), ("max:64", 12, None),
            (None, 12, "rate:100"), ("rate:10", 12, "rate:100"), ("max:16", 12, "rate:100"),
        ]  # fmt: skip
    return [(load, seconds, None) for load, seconds in simple_phases(tool, quick)]


def simple_phases(tool, quick):
    if quick:
        return [("rate:20", 4)]
    if tool == "n8n":  # it runs out of memory at higher rates
        return [("rate:10", 15), ("rate:100", 20), ("max:16", 12), ("max:64", 12)]
    return [("rate:100", 15), ("rate:1000", 20), ("max:256", 12), ("max:1000", 12), ("max:4000", 12)]


def measure(tool, flow, options, record):
    clean()
    podman(
        "run", "-d", "--name", BROKER, "--network", NETWORK, "--network-alias", "mqtt", "--cpus", "1.5",
        "-v", f"{HERE}/mosquitto.conf:/mosquitto/config/mosquitto.conf:ro", IMAGES["broker"],
    )  # fmt: skip
    TOOLS[tool](flow, options)
    time.sleep(4 if options.quick else 12)
    id = podman("inspect", "-f", "{{.Id}}", TOOL)
    before = usage(id)
    time.sleep(2 if options.quick else 10)
    idle = usage(id)
    record(phase="idle", memory_mb=round(idle["memory"]), cores=cores(before, idle), processes=idle["processes"])
    for load, seconds, beside in phases(tool, flow, options.quick):
        if options.phases and "+".join(filter(None, (load, beside))) not in options.phases.split(","):
            continue
        during = {}
        lead = 6 if flow == "analysis" else 0  # the load works out the right answers first

        def sample():
            time.sleep(lead)
            before.update(usage(id))
            time.sleep(seconds * 0.8)
            during.update(usage(id))

        before = {}
        sampler = threading.Thread(target=sample)
        sampler.start()
        results = {}

        def send(name, load, expected, *environment):
            results[name] = json.loads(podman(
                "run", "--rm", "--network", NETWORK, "-v", f"{HERE}/load.py:/load.py:ro", "-e", f"START_AFTER={lead}", *environment,
                IMAGES["load"], "python", "/load.py", load, str(seconds), expected,
            ))  # fmt: skip

        expected = {"one": "0", "chain": str(STEPS), "analysis": "analysis"}[flow]
        second = ["-e", "TOPIC_IN=in/y", "-e", "TOPIC_OUT=out/y", "-e", "CLIENT=beside"]
        loads = [threading.Thread(target=send, args=("main", load, expected))] if load else []
        if beside:
            loads.append(threading.Thread(target=send, args=("beside", beside, "0", *second)))
        for thread in loads:
            thread.start()
        for thread in loads:
            thread.join()
        sampler.join()
        if len(results) < len(loads):
            raise RuntimeError(f"{tool}: a load failed during {load}")
        result = {**results.get("main", {}), **({"beside": results["beside"]} if beside else {})}
        if not during:
            raise RuntimeError(f"{tool} stopped during {load}")
        record(phase=load, memory_mb=round(during["memory"]), cores=cores(before, during), **result)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--image", help="the flwrs server image")
    parser.add_argument("--plugins", help="a folder with the MQTT and script transform plugins' packages")
    parser.add_argument("--tools", default=",".join(TOOLS))
    parser.add_argument("--flows", default="one,chain,analysis")
    parser.add_argument("--lua", action="store_true", help="flwrs: `analysis` in Lua scripts instead of a plugin")
    parser.add_argument("--out", default="compare.jsonl")
    parser.add_argument("--threads", type=int, help="flwrs: messages the node of `analysis --single` works on at once (default 1)")
    parser.add_argument("--nifi-tasks", type=int, default=3, help="nifi: messages analysed at once")
    parser.add_argument("--single", action="store_true", help="`analysis` as one step (NiFi: always)")
    parser.add_argument("--phases", help="only these of a flow's phases, e.g. max:64,max:16+rate:100")
    parser.add_argument("--quick", action="store_true", help="only see whether each flow works")
    options = parser.parse_args()
    tools, flows = options.tools.split(","), options.flows.split(",")
    if unknown := set(tools) - set(TOOLS) | set(flows) - {"one", "chain", "analysis"}:
        parser.error(f"unknown: {', '.join(unknown)}")
    if "flwrs" in tools and not (options.image and options.plugins):
        parser.error("flwrs needs --image and --plugins")
    podman("network", "create", "--ignore", NETWORK)
    try:
        for tool in tools:
            for flow in flows:

                def record(**row):
                    line = json.dumps({"tool": tool + ("-lua" if options.lua and tool == "flwrs" else ""), "flow": flow + ("-single" if options.single or (tool, flow) == ("nifi", "analysis") else ""), **({"threads": options.threads} if options.threads and tool == "flwrs" else {}), **row})
                    print(line, flush=True)
                    with open(options.out, "a") as f:
                        f.write(line + "\n")

                try:
                    measure(tool, flow, options, record)
                except NotPossible as e:
                    print(f"{tool}: no {flow}: {e}", flush=True)
    finally:
        clean()
        podman("network", "rm", NETWORK, check=False)


main()
