# usage.sh <container id>, as root where the containers run: CPU time (µs),
# memory (PSS, kB: memory shared by several processes counted once), the
# number of processes, the time (ns).
dir=$(find /sys/fs/cgroup -type d \( -name "libpod-$1.scope" -o -name "$1" \) | head -1)
cpu=$(awk '/usage_usec/ {print $2}' "$dir/cpu.stat")
memory=0 processes=0
for pid in $(find "$dir" -name cgroup.procs -exec cat {} +); do
  kb=$(awk '/^Pss:/ {print $2}' "/proc/$pid/smaps_rollup" 2>/dev/null)
  [ -n "$kb" ] && memory=$((memory + kb)) && processes=$((processes + 1))
done
echo "$cpu $memory $processes $(date +%s%N)"
