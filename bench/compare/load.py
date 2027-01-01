"""MQTT load for compare.py: publishes to in/x, reads out/x, on one clock.

  load.py <rate:EVENTS_PER_S|max:IN_FLIGHT> <seconds> <n expected in the results>
  load.py <rate:…|max:…> <seconds> analysis   three axes of 1,024 samples each

`max` keeps that many events in flight, so it finds the best rate. Prints one
JSON object; latencies are in ms, without the warm-up. Only the standard
library, so it runs in a plain Python image.
"""

import json
import math
import os
import random
import re
import socket
import struct
import sys
import threading
import time

began = time.monotonic()
mode, value = sys.argv[1].split(":")
value = int(value)
seconds = float(sys.argv[2])
analysis = sys.argv[3] == "analysis"
expected = None if analysis else int(sys.argv[3])
TOPIC_IN = os.environ.get("TOPIC_IN", "in/x").encode()  # out/x: the load's own limit
TOPIC_OUT = os.environ.get("TOPIC_OUT", "out/x").encode()
CLIENT = os.environ.get("CLIENT", "load").encode()


def connect(client_id):
    s = socket.create_connection(("mqtt", 1883))
    s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    body = struct.pack(">H4sBBH", 4, b"MQTT", 4, 2, 0) + struct.pack(">H", len(client_id)) + client_id
    s.sendall(bytes([0x10, len(body)]) + body)
    assert s.recv(4)[3] == 0, "the broker refused the connection"
    return s


def packets(s):
    """(first byte, body) of every MQTT packet received."""
    buffer = b""
    while True:
        at = 0
        while True:
            i, length, shift = at + 1, 0, 0
            while i < len(buffer):
                byte = buffer[i]
                i += 1
                length |= (byte & 127) << shift
                shift += 7
                if byte < 128:
                    break
            else:
                break
            if len(buffer) - i < length:
                break
            yield buffer[at], buffer[i : i + length]
            at = i + length
        data = s.recv(262144)
        if not data:
            return
        buffer = buffer[at:] + data


subscriber = connect(CLIENT + b"-sub")
subscriber.sendall(
    bytes([0x82, len(TOPIC_OUT) + 5]) + b"\0\1" + struct.pack(">H", len(TOPIC_OUT)) + TOPIC_OUT + b"\0"
)
publisher = connect(CLIENT + b"-pub")
threading.Thread(target=lambda: [None for _ in packets(publisher)], daemon=True).start()


def analyse(samples, references):
    """What the tools work out for one axis (analysis/analysis.js)."""
    n = 1024
    mean = sum(samples) / n
    d = [s - mean for s in samples]
    m2, m4 = sum(x * x for x in d), sum(x**4 for x in d)

    def fft(a):
        if len(a) == 1:
            return a
        even, odd, m = fft(a[::2]), fft(a[1::2]), len(a)
        odd = [o * complex(math.cos(-2 * math.pi * j / m), math.sin(-2 * math.pi * j / m)) for j, o in enumerate(odd)]
        return [e + o for e, o in zip(even, odd)] + [e - o for e, o in zip(even, odd)]

    power = [abs(c) ** 2 for c in fft([x * (0.5 - 0.5 * math.cos(2 * math.pi * i / n)) for i, x in enumerate(d)])[:512]]
    total = sum(power)
    q = [p / total for p in power]
    distances = [sum((a - b) ** 2 for a, b in zip(q, r)) for r in references]
    return n * m4 / (m2 * m2), min(distances)


def messages_to_analyse():
    """Ten measurements (JSON after the first fields) and their scores."""
    references = []
    for j in range(500):
        r = [math.exp(-(((k - j * 37 % 512) / (4 + j % 13)) ** 2)) for k in range(512)]
        total = sum(r)
        references.append([x / total for x in r])
    noise, bodies, scores = random.Random(7), [], []
    for v in range(10):
        axes = {}
        for a, axis in enumerate("xyz"):
            f = 20 + 41 * v + 13 * a
            axes[axis] = [
                round(900 * math.sin(2 * math.pi * f * i / 1024) + 250 * math.sin(2 * math.pi * 2 * f * i / 1024) + noise.gauss(0, 120))
                for i in range(1024)
            ]
        results = [analyse(s, references) for s in axes.values()]
        scores.append(sum(d for _, d in results) + max(k for k, _ in results) / 3)
        bodies.append(json.dumps(axes, separators=(",", ":"))[1:].encode())
    return bodies, scores


bodies, scores = messages_to_analyse() if analysis else ([], [])
changed = threading.Condition()
got = wrong = 0
latencies, arrivals = [], []
SENT_AT, N = re.compile(rb'"t": ?(\d+)'), re.compile(rb'"n": ?(\d+)')


def receive():
    global got, wrong
    for kind, body in packets(subscriber):
        if kind >> 4 != 3:
            continue
        now = time.monotonic_ns() // 1000
        sent_at, n = SENT_AT.search(body), N.search(body)
        if not sent_at:
            wrong += 1
            continue
        if analysis:
            result = json.loads(body[body.index(b"{") :])
            right = abs(result["score"] / scores[result["v"]] - 1) < 1e-6
        else:
            right = n is not None and int(n[1]) == expected
        wrong += not right
        with changed:
            got += 1
            changed.notify()
        if int(sent_at[1]) / 1e6 >= warm:
            latencies.append(now - int(sent_at[1]))
            arrivals.append(now)


warm = float("inf")
threading.Thread(target=receive, daemon=True).start()
# Two loads side by side start together: START_AFTER s from their launch.
time.sleep(max(0.5, float(os.environ.get("START_AFTER", 0)) - (time.monotonic() - began)))
warm = time.monotonic() + min(5, seconds / 4)


def message(i):
    if analysis:
        # `t` also tells the message's parts apart from other messages'.
        payload = b'{"device":"d%d","t":%d,"v":%d,' % (i % 10, time.monotonic_ns() // 1000, i % 10) + bodies[i % 10]
    else:
        payload = b'{"device":"d%d","celsius":21.5,"n":0,"t":%d}' % (i % 10, time.monotonic_ns() // 1000)
    body = struct.pack(">H", len(TOPIC_IN)) + TOPIC_IN + struct.pack(">H", i % 65535 + 1) + payload
    length, size = b"", len(body)
    while True:
        length += bytes([size % 128 | (128 if size > 127 else 0)])
        size //= 128
        if not size:
            return b"\x32" + length + body


sent = 0
start = time.monotonic()
end = start + seconds
while (now := time.monotonic()) < end:
    if mode == "rate":
        due = int((now - start) * value) - sent
        if due <= 0:
            time.sleep(0.0005)
    else:
        with changed:
            if sent - got >= value:
                changed.wait(0.05)
            due = value - (sent - got)
    if due > 0:
        publisher.sendall(b"".join(message(i) for i in range(sent, sent + due)))
        sent += due
stop = time.monotonic()
while got < sent and time.monotonic() < stop + 10:
    time.sleep(0.05)

latencies.sort()


def quantile(q):
    return round(latencies[min(len(latencies) - 1, int(len(latencies) * q))] / 1000, 2) if latencies else None


print(
    json.dumps(
        {
            "sent": sent,
            "missing": sent - got,
            "wrong": wrong,
            "rate": round(sum(a / 1e6 <= end for a in arrivals) / (end - warm)),
            "p50_ms": quantile(0.5),
            "p99_ms": quantile(0.99),
        }
    )
)
