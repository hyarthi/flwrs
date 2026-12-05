#!/usr/bin/env python3
"""Samples the machine under test, one JSON line per interval on stdout:
the flwrs server and every process under it (CPU time, RSS), the whole
machine's CPU time, memory, disk and network counters, and on a Raspberry Pi
its temperature, clock and throttling. Counters are cumulative: the
orchestrator turns them into rates per phase.

Usage: sample.py [interval_s] [server_name]. Linux (/proc) or macOS (ps).
Python 3 standard library only, so it runs on a fresh OS install.
"""

import json
import os
import shutil
import subprocess
import sys
import time

INTERVAL = float(sys.argv[1]) if len(sys.argv) > 1 else 1.0
SERVER = sys.argv[2] if len(sys.argv) > 2 else "flwrs-app"
LINUX = sys.platform.startswith("linux")


def read(path):
    try:
        with open(path) as f:
            return f.read()
    except OSError:
        return None


def linux_processes():
    """pid -> (ppid, name, cpu seconds, rss bytes, args)."""
    tick = os.sysconf("SC_CLK_TCK")
    page = os.sysconf("SC_PAGE_SIZE")
    procs = {}
    for d in os.listdir("/proc"):
        if not d.isdigit():
            continue
        stat = read(f"/proc/{d}/stat")
        statm = read(f"/proc/{d}/statm")
        cmd = read(f"/proc/{d}/cmdline")
        if not stat or not statm or cmd is None:
            continue
        # The name may hold spaces and brackets: split after the last ')'.
        rest = stat[stat.rfind(")") + 2:].split()
        args = [a for a in cmd.split("\0") if a]
        name = os.path.basename(args[0]) if args else stat[stat.find("(") + 1:stat.rfind(")")]
        procs[int(d)] = (int(rest[1]), name, (int(rest[11]) + int(rest[12])) / tick,
                         int(statm.split()[1]) * page, args)
    return procs


def mac_processes():
    out = subprocess.run(["ps", "-A", "-o", "pid=,ppid=,rss=,time=,command="],
                         capture_output=True, text=True).stdout
    procs = {}
    for line in out.splitlines():
        parts = line.split(None, 4)
        if len(parts) < 5:
            continue
        pid, ppid, rss, cpu, command = parts
        days, _, clock = cpu.rpartition("-")
        secs = 0.0
        for p in clock.split(":"):
            secs = secs * 60 + float(p)
        secs += int(days or 0) * 86400
        args = command.split()
        procs[int(pid)] = (int(ppid), os.path.basename(args[0]), secs, int(rss) * 1024, args)
    return procs


def tree(procs):
    """The server and its descendants."""
    roots = [p for p, v in procs.items() if v[1] == SERVER]
    keep, todo = set(roots), list(roots)
    children = {}
    for p, v in procs.items():
        children.setdefault(v[0], []).append(p)
    while todo:
        for c in children.get(todo.pop(), []):
            if c not in keep:
                keep.add(c)
                todo.append(c)
    return keep


def node_of(args):
    """A plugin's node id (its --id argument), to tell instances apart."""
    for i, a in enumerate(args):
        if a == "--id" and i + 1 < len(args):
            return args[i + 1]
        if a.startswith("--id="):
            return a[5:]
    return None


def machine():
    m = {}
    if LINUX:
        cpu = read("/proc/stat").splitlines()[0].split()[1:]
        tick = os.sysconf("SC_CLK_TCK")
        vals = [int(x) / tick for x in cpu]
        # user nice system idle iowait irq softirq steal
        m["cpu_busy_s"] = sum(vals) - vals[3] - vals[4]
        m["cpu_total_s"] = sum(vals)
        m["cpu_iowait_s"] = vals[4]
        mem = {}
        for line in read("/proc/meminfo").splitlines():
            k, v = line.split(":", 1)
            mem[k] = int(v.split()[0]) * 1024
        m["mem_total"] = mem.get("MemTotal")
        m["mem_available"] = mem.get("MemAvailable")
        written = 0
        for line in read("/proc/diskstats").splitlines():
            f = line.split()
            # Whole disks only (partitions would count twice), no RAM disks.
            if not os.path.isdir(f"/sys/block/{f[2]}") or f[2].startswith(("loop", "ram", "zram")):
                continue
            written += int(f[9]) * 512
        m["disk_written"] = written
        rx = tx = 0
        for line in read("/proc/net/dev").splitlines()[2:]:
            name, data = line.split(":", 1)
            if name.strip() == "lo":
                continue
            f = data.split()
            rx += int(f[0])
            tx += int(f[8])
        m["net_rx"], m["net_tx"] = rx, tx
        t = read("/sys/class/thermal/thermal_zone0/temp")
        if t:
            m["temp_c"] = int(t) / 1000
        f = read("/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq")
        if f:
            m["cpu_mhz"] = int(f) / 1000
        if shutil.which("vcgencmd"):
            out = subprocess.run(["vcgencmd", "get_throttled"], capture_output=True, text=True).stdout
            if "=" in out:
                m["throttled"] = int(out.strip().split("=")[1], 16)
    return m


def main():
    while True:
        start = time.time()
        procs = linux_processes() if LINUX else mac_processes()
        keep = tree(procs)
        sample = {"t": start, "machine": machine(), "procs": [
            {"pid": p, "name": procs[p][1], "node": node_of(procs[p][4]),
             "cpu_s": procs[p][2], "rss": procs[p][3]}
            for p in sorted(keep)]}
        print(json.dumps(sample), flush=True)
        time.sleep(max(0.0, INTERVAL - (time.time() - start)))


if __name__ == "__main__":
    try:
        main()
    except (KeyboardInterrupt, BrokenPipeError):
        pass
