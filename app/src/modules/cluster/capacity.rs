//! What this instance may use: the denominators of the cluster's load
//! shares. Not the machine's figures where something narrower applies (in
//! Kubernetes, containers or systemd slices the host's cores and memory
//! aren't ours).
//!
//! Each figure comes from the first that knows it:
//! 1. `[cluster.capacity]`;
//! 2. the orchestrator's requests and limits, as env vars
//!    (`FLWRS_CPU_REQUEST_MILLICORES`, `FLWRS_CPU_LIMIT_MILLICORES`,
//!    `FLWRS_MEMORY_REQUEST_BYTES`, `FLWRS_MEMORY_LIMIT_BYTES`; Kubernetes'
//!    downward API fills them, see `deploy/kubernetes/`);
//! 3. cgroup quotas (Linux: v2 `cpu.max` / `memory.max`, v1
//!    `cpu.cfs_quota_us` / `memory.limit_in_bytes`; the tightest along the
//!    process' cgroup and its parents): limits;
//! 4. the machine (the CPUs this process may run on, its memory).
//!
//! With `basis = "request"` (the default) a request wins where one is
//! known, else the limit; with `limit`, the limit. Memory is never taken
//! above a known limit.

use super::config::{CapacityBasis, CapacityConfig};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub(crate) const CPU_REQUEST_ENV: &str = "FLWRS_CPU_REQUEST_MILLICORES";
pub(crate) const CPU_LIMIT_ENV: &str = "FLWRS_CPU_LIMIT_MILLICORES";
pub(crate) const MEMORY_REQUEST_ENV: &str = "FLWRS_MEMORY_REQUEST_BYTES";
pub(crate) const MEMORY_LIMIT_ENV: &str = "FLWRS_MEMORY_LIMIT_BYTES";

/// cgroup v1 writes "no limit" as a huge number.
const V1_UNLIMITED: u64 = 1 << 62;

/// The capacity an instance advertises (its capabilities row's `capacity`).
/// Read leniently: a newer instance's fields are skipped.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(default)]
pub(crate) struct Capacity {
    pub cores: f64,
    pub memory_bytes: u64,
    pub events_per_second: f64,
    pub bytes_per_second: f64,
    pub max_scenes: Option<u64>,
    pub max_nodes: Option<u64>,
    /// Which figure counted where both were known.
    pub basis: CapacityBasis,
    /// Where each figure came from (`cores`, `memory_bytes`, …): `config`,
    /// `orchestrator request`, `orchestrator limit`, `cgroup`, `machine`, or
    /// `per core` for the rates.
    pub sources: BTreeMap<String, String>,
}

impl Default for Capacity {
    fn default() -> Self {
        Self {
            cores: 1.0,
            memory_bytes: 0,
            events_per_second: 0.0,
            bytes_per_second: 0.0,
            max_scenes: None,
            max_nodes: None,
            basis: CapacityBasis::Request,
            sources: BTreeMap::new(),
        }
    }
}

/// What was found, before choosing.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct Detected {
    pub cpu_request: Option<f64>,
    pub cpu_limit_env: Option<f64>,
    pub cpu_cgroup: Option<f64>,
    pub cpu_machine: Option<f64>,
    pub memory_request: Option<u64>,
    pub memory_limit_env: Option<u64>,
    pub memory_cgroup: Option<u64>,
    pub memory_machine: Option<u64>,
}

/// Reads the environment, cgroups (under `root`, `/` but in tests) and the
/// machine.
pub(crate) fn detect(env: &dyn Fn(&str) -> Option<String>, root: &Path) -> Detected {
    let number = |name: &str| {
        env(name)
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| *v > 0.0)
    };
    let (cpu_cgroup, memory_cgroup) = cgroups(root);
    Detected {
        cpu_request: number(CPU_REQUEST_ENV).map(|m| m / 1000.0),
        cpu_limit_env: number(CPU_LIMIT_ENV).map(|m| m / 1000.0),
        cpu_cgroup,
        cpu_machine: std::thread::available_parallelism()
            .ok()
            .map(|n| n.get() as f64),
        memory_request: number(MEMORY_REQUEST_ENV).map(|b| b as u64),
        memory_limit_env: number(MEMORY_LIMIT_ENV).map(|b| b as u64),
        memory_cgroup,
        memory_machine: machine_memory(),
    }
}

fn machine_memory() -> Option<u64> {
    let mut system = sysinfo::System::new().ok()?;
    system.refresh_memory();
    Some(system.total_memory()).filter(|m| *m > 0)
}

/// The configured values over what was detected.
pub(crate) fn choose(config: &CapacityConfig, found: &Detected) -> Capacity {
    let mut sources = BTreeMap::new();
    let limit = |env: Option<f64>, cgroup: Option<f64>| match (env, cgroup) {
        (Some(e), Some(c)) if c < e => Some((c, "cgroup")),
        (Some(e), _) => Some((e, "orchestrator limit")),
        (None, Some(c)) => Some((c, "cgroup")),
        (None, None) => None,
    };
    let pick = |configured: Option<f64>,
                request: Option<f64>,
                limit: Option<(f64, &'static str)>,
                machine: Option<f64>,
                cap_by_limit: bool| {
        if let Some(v) = configured {
            return Some((v, "config"));
        }
        let by_basis = match config.basis {
            CapacityBasis::Request => request.map(|r| (r, "orchestrator request")).or(limit),
            CapacityBasis::Limit => limit.or(request.map(|r| (r, "orchestrator request"))),
        };
        let chosen = by_basis.or(machine.map(|m| (m, "machine")))?;
        Some(match limit {
            Some((l, from)) if cap_by_limit && chosen.0 > l => (l, from),
            _ => chosen,
        })
    };
    let cores = pick(
        config.cores,
        found.cpu_request,
        limit(found.cpu_limit_env, found.cpu_cgroup),
        found.cpu_machine,
        false,
    )
    .unwrap_or((1.0, "default"));
    sources.insert("cores".to_string(), cores.1.to_string());
    let as_f64 = |v: Option<u64>| v.map(|v| v as f64);
    let memory = pick(
        as_f64(config.memory_bytes),
        as_f64(found.memory_request),
        limit(as_f64(found.memory_limit_env), as_f64(found.memory_cgroup)),
        as_f64(found.memory_machine),
        true,
    );
    if let Some((_, from)) = memory {
        sources.insert("memory_bytes".to_string(), from.to_string());
    }
    let rate =
        |set: Option<f64>, per_core: f64, name: &str, sources: &mut BTreeMap<String, String>| {
            let (v, from) = match set {
                Some(v) => (v, "config"),
                None => (per_core * cores.0, "per core"),
            };
            sources.insert(name.to_string(), from.to_string());
            v
        };
    let events_per_second = rate(
        config.events_per_second,
        config.events_per_core,
        "events_per_second",
        &mut sources,
    );
    let bytes_per_second = rate(
        as_f64(config.bytes_per_second),
        config.bytes_per_core as f64,
        "bytes_per_second",
        &mut sources,
    );
    Capacity {
        cores: cores.0,
        memory_bytes: memory.map_or(0, |m| m.0 as u64),
        events_per_second,
        bytes_per_second,
        max_scenes: config.max_scenes,
        max_nodes: config.max_nodes,
        basis: config.basis,
        sources,
    }
}

/// The tightest CPU (cores) and memory (bytes) quotas of this process'
/// cgroups and their parents; nothing off Linux or without limits.
fn cgroups(root: &Path) -> (Option<f64>, Option<u64>) {
    let Ok(text) = std::fs::read_to_string(root.join("proc/self/cgroup")) else {
        return (None, None);
    };
    let mount = root.join("sys/fs/cgroup");
    let mut cpu: Option<f64> = None;
    let mut memory: Option<u64> = None;
    let mut tighter_cpu = |v: f64| cpu = Some(cpu.map_or(v, |c| c.min(v)));
    let mut tighter_memory = |v: u64| memory = Some(memory.map_or(v, |m| m.min(v)));
    for line in text.lines() {
        let mut parts = line.splitn(3, ':');
        let (Some(_), Some(controllers), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if controllers.is_empty() {
            // cgroup v2: one hierarchy.
            for dir in ancestors(&mount, path) {
                if let Some(v) = read(&dir.join("cpu.max")).and_then(|t| v2_cpu(&t)) {
                    tighter_cpu(v);
                }
                if let Some(v) = read(&dir.join("memory.max")).and_then(|t| t.trim().parse().ok()) {
                    tighter_memory(v);
                }
            }
            continue;
        }
        let names: Vec<&str> = controllers.split(',').collect();
        let base = [mount.join(controllers), mount.join(names[0])]
            .into_iter()
            .find(|p| p.is_dir());
        let Some(base) = base else { continue };
        if names.contains(&"cpu") {
            for dir in ancestors(&base, path) {
                let quota =
                    read(&dir.join("cpu.cfs_quota_us")).and_then(|t| t.trim().parse::<i64>().ok());
                let period =
                    read(&dir.join("cpu.cfs_period_us")).and_then(|t| t.trim().parse::<i64>().ok());
                if let (Some(q), Some(p)) = (quota, period)
                    && q > 0
                    && p > 0
                {
                    tighter_cpu(q as f64 / p as f64);
                }
            }
        }
        if names.contains(&"memory") {
            for dir in ancestors(&base, path) {
                if let Some(v) = read(&dir.join("memory.limit_in_bytes"))
                    .and_then(|t| t.trim().parse::<u64>().ok())
                    .filter(|v| *v < V1_UNLIMITED)
                {
                    tighter_memory(v);
                }
            }
        }
    }
    (cpu, memory)
}

/// `path`'s folder under `mount` and each parent up to `mount`. In a
/// container (its own cgroup namespace or mount) the path may name the
/// host's hierarchy: then only `mount` itself is ours.
fn ancestors(mount: &Path, path: &str) -> Vec<PathBuf> {
    let rel = path.trim_start_matches('/');
    let mut dir = mount.join(rel);
    if !dir.is_dir() {
        return vec![mount.to_path_buf()];
    }
    let mut out = vec![];
    loop {
        out.push(dir.clone());
        if dir == mount || !dir.pop() || !dir.starts_with(mount) {
            break;
        }
    }
    out
}

fn read(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

/// `cpu.max`: `"<quota> <period>"` or `"max <period>"`.
fn v2_cpu(text: &str) -> Option<f64> {
    let mut parts = text.split_whitespace();
    let quota = parts.next()?.parse::<f64>().ok()?;
    let period = parts
        .next()
        .and_then(|p| p.parse::<f64>().ok())
        .unwrap_or(100_000.0);
    (quota > 0.0 && period > 0.0).then(|| quota / period)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, rel: &str, text: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn cgroup_v2_takes_the_tightest_along_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "proc/self/cgroup", "0::/kubepods/pod1/ctr\n");
        write(root, "sys/fs/cgroup/kubepods/cpu.max", "max 100000\n");
        write(
            root,
            "sys/fs/cgroup/kubepods/pod1/cpu.max",
            "300000 100000\n",
        );
        write(
            root,
            "sys/fs/cgroup/kubepods/pod1/ctr/cpu.max",
            "150000 100000\n",
        );
        write(
            root,
            "sys/fs/cgroup/kubepods/pod1/memory.max",
            "2147483648\n",
        );
        write(root, "sys/fs/cgroup/kubepods/pod1/ctr/memory.max", "max\n");
        assert_eq!(cgroups(root), (Some(1.5), Some(2 << 30)));
    }

    #[test]
    fn a_container_sees_its_own_hierarchy_at_the_mount() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // The path names the host's hierarchy; the mount is the container's.
        write(
            root,
            "proc/self/cgroup",
            "0::/system.slice/docker-1.scope\n",
        );
        write(root, "sys/fs/cgroup/cpu.max", "50000 100000\n");
        write(root, "sys/fs/cgroup/memory.max", "536870912\n");
        assert_eq!(cgroups(root), (Some(0.5), Some(512 << 20)));
    }

    #[test]
    fn cgroup_v1_quotas_and_no_limits() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "proc/self/cgroup",
            "4:memory:/docker/abc\n3:cpu,cpuacct:/docker/abc\n1:name=systemd:/x\n",
        );
        write(
            root,
            "sys/fs/cgroup/cpu,cpuacct/docker/abc/cpu.cfs_quota_us",
            "200000\n",
        );
        write(
            root,
            "sys/fs/cgroup/cpu,cpuacct/docker/abc/cpu.cfs_period_us",
            "100000\n",
        );
        write(root, "sys/fs/cgroup/cpu,cpuacct/cpu.cfs_quota_us", "-1\n");
        write(
            root,
            "sys/fs/cgroup/cpu,cpuacct/cpu.cfs_period_us",
            "100000\n",
        );
        write(
            root,
            "sys/fs/cgroup/memory/docker/abc/memory.limit_in_bytes",
            "9223372036854771712\n",
        );
        assert_eq!(cgroups(root), (Some(2.0), None));
    }

    #[test]
    fn nothing_without_cgroups() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(cgroups(dir.path()), (None, None));
    }

    fn found() -> Detected {
        Detected {
            cpu_request: Some(0.5),
            cpu_limit_env: Some(2.0),
            cpu_cgroup: Some(2.0),
            cpu_machine: Some(16.0),
            memory_request: Some(1 << 30),
            memory_limit_env: Some(4 << 30),
            memory_cgroup: Some(4 << 30),
            memory_machine: Some(64 << 30),
        }
    }

    #[test]
    fn request_by_default_limit_when_asked() {
        let c = choose(&CapacityConfig::default(), &found());
        assert_eq!((c.cores, c.memory_bytes), (0.5, 1 << 30));
        assert_eq!(c.sources["cores"], "orchestrator request");
        assert_eq!(c.events_per_second, 10_000.0);
        assert_eq!(c.sources["events_per_second"], "per core");
        let limit = CapacityConfig {
            basis: CapacityBasis::Limit,
            ..Default::default()
        };
        let c = choose(&limit, &found());
        assert_eq!((c.cores, c.memory_bytes), (2.0, 4 << 30));
        assert_eq!(c.sources["memory_bytes"], "orchestrator limit");
    }

    #[test]
    fn what_is_known_is_used_and_memory_stays_under_its_limit() {
        // A container with quotas only (no requests): the limits.
        let only_cgroup = Detected {
            cpu_cgroup: Some(1.5),
            cpu_machine: Some(8.0),
            memory_cgroup: Some(2 << 30),
            memory_machine: Some(32 << 30),
            ..Default::default()
        };
        let c = choose(&CapacityConfig::default(), &only_cgroup);
        assert_eq!((c.cores, c.memory_bytes), (1.5, 2 << 30));
        assert_eq!(c.sources["cores"], "cgroup");
        // Nothing narrower: the machine.
        let bare = Detected {
            cpu_machine: Some(8.0),
            memory_machine: Some(32 << 30),
            ..Default::default()
        };
        let c = choose(&CapacityConfig::default(), &bare);
        assert_eq!((c.cores, c.sources["cores"].as_str()), (8.0, "machine"));
        // A request above the limit (a mistake) is held to the limit.
        let odd = Detected {
            memory_request: Some(8 << 30),
            memory_cgroup: Some(2 << 30),
            ..Default::default()
        };
        assert_eq!(
            choose(&CapacityConfig::default(), &odd).memory_bytes,
            2 << 30
        );
        // The tighter of the orchestrator's limit and the cgroup's.
        let both = Detected {
            cpu_limit_env: Some(4.0),
            cpu_cgroup: Some(3.0),
            ..Default::default()
        };
        let limit = CapacityConfig {
            basis: CapacityBasis::Limit,
            ..Default::default()
        };
        assert_eq!(choose(&limit, &both).cores, 3.0);
    }

    #[test]
    fn the_config_wins() {
        let config = CapacityConfig {
            cores: Some(3.0),
            memory_bytes: Some(1 << 20),
            events_per_second: Some(5.0),
            max_scenes: Some(10),
            ..Default::default()
        };
        let c = choose(&config, &found());
        assert_eq!(
            (c.cores, c.memory_bytes, c.events_per_second),
            (3.0, 1 << 20, 5.0)
        );
        assert_eq!(c.bytes_per_second, 3.0 * 50.0 * 1024.0 * 1024.0);
        assert_eq!(c.max_scenes, Some(10));
        assert!(c.sources.values().filter(|s| *s == "config").count() >= 3);
    }

    #[test]
    fn env_values_are_millicores_and_bytes() {
        let env = |name: &str| match name {
            CPU_REQUEST_ENV => Some("250".to_string()),
            MEMORY_LIMIT_ENV => Some("1073741824".to_string()),
            CPU_LIMIT_ENV => Some("nonsense".to_string()),
            _ => None,
        };
        let dir = tempfile::tempdir().unwrap();
        let d = detect(&env, dir.path());
        assert_eq!(d.cpu_request, Some(0.25));
        assert_eq!(d.memory_limit_env, Some(1 << 30));
        assert_eq!(d.cpu_limit_env, None);
    }
}
