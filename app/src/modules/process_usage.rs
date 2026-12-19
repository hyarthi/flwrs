//! CPU and memory of the local plugins' process trees, and of the server
//! itself: what a scene costs its instance (the cluster's load model, the
//! Stats tab).
//!
//! One task samples every [`SAMPLE_EVERY`] on a blocking thread: every
//! process is read once (`sysinfo`), the server's children (the plugins it
//! launched) are each summed with their descendants, and the newest sample
//! is kept for [`of`] and [`server`] to read. CPU is the share of a core used
//! since the previous sample (2.0 = two cores' worth); memory is resident.
//! Where the OS isn't supported (`System::new` fails), nothing is known.

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::Duration;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use tokio_util::sync::CancellationToken;
use utoipa::ToSchema;

/// How often processes are read.
pub(crate) const SAMPLE_EVERY: Duration = Duration::from_secs(2);

/// What a process (with its descendants) uses.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub(crate) struct ProcessUsage {
    /// Cores' worth of CPU since the previous sample.
    pub cpu_cores: f64,
    /// Resident memory.
    pub memory_bytes: u64,
}

impl ProcessUsage {
    pub(crate) fn add(&mut self, other: ProcessUsage) {
        self.cpu_cores += other.cpu_cores;
        self.memory_bytes += other.memory_bytes;
    }
}

#[derive(Default)]
struct Sample {
    /// By the pid of each of the server's children: it and its descendants.
    trees: HashMap<u32, ProcessUsage>,
    /// The server process alone.
    server: Option<ProcessUsage>,
}

static LATEST: LazyLock<RwLock<Sample>> = LazyLock::new(Default::default);

/// The newest sample of a plugin process (the pid the supervisor launched)
/// with its descendants; `None` before it's been sampled, or when it isn't
/// the server's child.
pub(crate) fn of(pid: u32) -> Option<ProcessUsage> {
    LATEST.read().trees.get(&pid).copied()
}

/// The server process itself (its plugins not included).
pub(crate) fn server() -> Option<ProcessUsage> {
    LATEST.read().server
}

/// One process as read: pid, parent, usage.
#[derive(Debug, Clone, Copy)]
struct Proc {
    pid: u32,
    parent: Option<u32>,
    usage: ProcessUsage,
}

/// Each child of `root` summed with its descendants, and `root` alone.
fn trees(root: u32, procs: &[Proc]) -> Sample {
    let mut children: HashMap<u32, Vec<usize>> = HashMap::new();
    let mut by_pid = HashMap::new();
    for (i, p) in procs.iter().enumerate() {
        by_pid.insert(p.pid, i);
        if let Some(parent) = p.parent
            && parent != p.pid
        {
            children.entry(parent).or_default().push(i);
        }
    }
    let mut out = Sample {
        server: by_pid.get(&root).map(|i| procs[*i].usage),
        ..Default::default()
    };
    for &child in children.get(&root).into_iter().flatten() {
        let mut total = ProcessUsage::default();
        // Depth-first over the tree; each pid counted once.
        let mut seen = std::collections::HashSet::new();
        let mut stack = vec![child];
        while let Some(i) = stack.pop() {
            if !seen.insert(procs[i].pid) {
                continue;
            }
            total.add(procs[i].usage);
            stack.extend(children.get(&procs[i].pid).into_iter().flatten().copied());
        }
        out.trees.insert(procs[child].pid, total);
    }
    out
}

fn read(system: &mut System) -> Vec<Proc> {
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().with_cpu().with_memory(),
    );
    system
        .processes()
        .iter()
        .map(|(pid, p)| Proc {
            pid: pid.as_u32(),
            parent: p.parent().map(Pid::as_u32),
            usage: ProcessUsage {
                cpu_cores: f64::from(p.cpu_usage()) / 100.0,
                memory_bytes: p.memory(),
            },
        })
        .collect()
}

/// Samples until `stop`; started once by the director's service.
pub(crate) async fn run(stop: CancellationToken) {
    let Ok(system) = System::new() else {
        log::debug!("process usage isn't sampled: not supported on this OS");
        return;
    };
    let system = std::sync::Arc::new(parking_lot::Mutex::new(system));
    let root = std::process::id();
    let mut tick = tokio::time::interval(SAMPLE_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = stop.cancelled() => return,
            _ = tick.tick() => {}
        }
        let system = system.clone();
        let sampled =
            tokio::task::spawn_blocking(move || trees(root, &read(&mut system.lock()))).await;
        if let Ok(sample) = sampled {
            *LATEST.write() = sample;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(pid: u32, parent: Option<u32>, cpu: f64, mem: u64) -> Proc {
        Proc {
            pid,
            parent,
            usage: ProcessUsage {
                cpu_cores: cpu,
                memory_bytes: mem,
            },
        }
    }

    #[test]
    fn each_child_is_summed_with_its_descendants() {
        let procs = [
            p(1, None, 0.0, 1),
            p(10, Some(1), 0.5, 100),  // the server
            p(20, Some(10), 1.0, 200), // a plugin
            p(21, Some(20), 0.25, 50), // its helper
            p(22, Some(21), 0.25, 50), // and the helper's child
            p(30, Some(10), 0.0, 10),  // another plugin
            p(40, Some(1), 3.0, 1000), // not ours
        ];
        let s = trees(10, &procs);
        assert_eq!(
            s.server,
            Some(ProcessUsage {
                cpu_cores: 0.5,
                memory_bytes: 100
            })
        );
        assert_eq!(
            s.trees[&20],
            ProcessUsage {
                cpu_cores: 1.5,
                memory_bytes: 300
            }
        );
        assert_eq!(s.trees[&30].memory_bytes, 10);
        assert!(!s.trees.contains_key(&40) && !s.trees.contains_key(&21));
    }

    #[tokio::test]
    async fn the_server_itself_is_sampled() {
        let Ok(mut system) = System::new() else {
            return; // not supported on this OS
        };
        let s = trees(std::process::id(), &read(&mut system));
        assert!(s.server.unwrap().memory_bytes > 0);
    }
}
