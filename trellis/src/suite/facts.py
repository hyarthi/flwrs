"""The target's hardware and OS, as JSON on stdout: run by the benchmark
suite (trellis suite) once per run. Python 3 standard library only."""
import json, os, platform, subprocess
f = {"system": platform.system(), "machine": platform.machine(), "release": platform.release(),
     "cpus": os.cpu_count()}
def read(p):
    try:
        return open(p).read().strip("\x00\n ")
    except OSError:
        return None
f["model"] = read("/proc/device-tree/model")
if f["system"] == "Linux":
    info = read("/proc/cpuinfo") or ""
    names = [l.split(":", 1)[1].strip() for l in info.splitlines() if l.startswith("model name")]
    f["cpu"] = names[0] if names else None
    os_release = dict(l.split("=", 1) for l in (read("/etc/os-release") or "").splitlines() if "=" in l)
    f["os"] = os_release.get("PRETTY_NAME", "").strip('"')
    mem = [l for l in (read("/proc/meminfo") or "").splitlines() if l.startswith("MemTotal")]
    f["mem_bytes"] = int(mem[0].split()[1]) * 1024 if mem else None
    f["cpu_max_mhz"] = int(read("/sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_max_freq") or 0) / 1000
    f["cpu_min_mhz"] = int(read("/sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_min_freq") or 0) / 1000
    # Clock scaling changes low-load latency: compare runs with the same one.
    f["cpu_governor"] = read("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor")
else:
    def sysctl(k):
        return subprocess.run(["sysctl", "-n", k], capture_output=True, text=True).stdout.strip()
    f["cpu"] = sysctl("machdep.cpu.brand_string")
    f["mem_bytes"] = int(sysctl("hw.memsize") or 0)
    f["os"] = "macOS " + platform.mac_ver()[0]
    f["model"] = sysctl("hw.model")
print(json.dumps(f))
