//! A cool scene's keyed node on this instance (`config.delivery.type:
//! keyed`): its replica here holds some of the node's partitions, leased as
//! the unit `<scene>/<node>` ([`crate::modules::cluster`]'s runtime takes
//! them as it takes a scene's slots). This follows what it holds: the node's
//! shared queue leases only those partitions' rows, and the plugin is told
//! them as its slots (`SLOTS`; its state requests name them, and the hub
//! stamps each event with its partition). A partition going to another
//! replica is handed over as a scene's slots are: the queue stops leasing
//! it, the rows it had of it are finished with (or the drain timeout
//! passes), the plugin lets it go (`SLOT_RELEASE`), and only then is its
//! lease released for the next holder.

use super::partition::runs;
use super::queue::NodeQueue;
use crate::modules::hub::LinkSender;
use crate::modules::hub::slots::SceneSlots;
use crate::modules::slots::{OwnedSlots, SlotRange};
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// How often a handover looks whether the partition's rows are done with.
const DRAIN_POLL: Duration = Duration::from_millis(50);

pub(crate) struct Keyed {
    /// The lease unit (`<scene>/<node>`).
    unit: String,
    partitions: u32,
    queue: Arc<NodeQueue>,
    /// The node's own slots (its partitions), as the plugin is told them.
    pub(crate) slots: SceneSlots,
    link: Mutex<Option<LinkSender>>,
    drain_timeout: Option<Duration>,
    /// Its partition goes with the node, once that has stopped
    /// ([`finish`](Self::finish)): a tunnel sink's, which also guards what
    /// it publishes.
    with_node: bool,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl Keyed {
    /// Starts following the partitions this instance holds of the node
    /// (cluster mode; nothing to follow otherwise: it holds none).
    pub(crate) fn start(
        scene: &str,
        node: &str,
        partitions: u32,
        queue: Arc<NodeQueue>,
        drain_timeout: Option<Duration>,
        with_node: bool,
    ) -> Arc<Self> {
        let keyed = Arc::new(Self {
            unit: format!("{scene}/{node}"),
            partitions,
            queue,
            slots: SceneSlots::new(),
            link: Mutex::new(None),
            drain_timeout,
            with_node,
            task: Mutex::new(None),
        });
        if let Some(watch) = crate::modules::cluster::partitions_watch() {
            let task = tokio::spawn(follow(Arc::downgrade(&keyed), watch));
            *keyed.task.lock() = Some(task);
        }
        keyed
    }

    /// Whether it serves `queue` with `partitions` (else a new one is made).
    pub(crate) fn serves(&self, queue: &Arc<NodeQueue>, partitions: u32) -> bool {
        Arc::ptr_eq(&self.queue, queue) && self.partitions == partitions
    }

    /// The node's plugin connection, for its slot releases.
    pub(crate) fn set_link(&self, link: LinkSender) {
        *self.link.lock() = Some(link);
    }

    /// The node stopped here (or its queue went): it follows no more, and
    /// what it held is reported handed over (leases still assigned here
    /// stay with this instance).
    pub(crate) fn finish(&self) {
        if let Some(task) = self.task.lock().take() {
            task.abort();
        }
        let all = SlotRange {
            from: 0,
            to: self.partitions,
        };
        crate::modules::cluster::slots_released(&self.unit, all);
    }

    /// Hands `range` over: the queue no longer leases it (done by the
    /// caller), its rows here finished with, the plugin told; then the
    /// lease may go.
    async fn hand_over(&self, range: SlotRange) {
        let started = std::time::Instant::now();
        let timeout = self
            .drain_timeout
            .or_else(crate::modules::cluster::drain_timeout)
            .unwrap_or(Duration::from_secs(60));
        let deadline = tokio::time::Instant::now() + timeout;
        let mut finished = true;
        while self.queue.holds_parts(range) {
            if tokio::time::Instant::now() >= deadline {
                finished = false;
                break;
            }
            tokio::time::sleep(DRAIN_POLL).await;
        }
        self.slots.start_release(range.from, range.to);
        let link = self.link.lock().clone();
        if let Some(link) = link {
            finished &=
                tokio::time::timeout_at(deadline, link.slots_released(range.from, range.to))
                    .await
                    .is_ok();
        }
        self.slots.release(range.from, range.to);
        if finished {
            log::info!(
                "[{}] partitions {range} handed over in {:?}",
                self.unit,
                started.elapsed()
            );
        } else {
            log::warn!(
                "[{}] partitions {range} handed over after {timeout:?} with events or the plugin not finished with them",
                self.unit
            );
        }
        crate::modules::cluster::slots_released(&self.unit, range);
    }
}

/// Takes the partitions whose leases this instance gets and hands over
/// those whose leases go elsewhere.
async fn follow(keyed: Weak<Keyed>, mut leased: watch::Receiver<Arc<OwnedSlots>>) {
    loop {
        let now = leased.borrow_and_update().clone();
        let Some(k) = keyed.upgrade() else {
            return;
        };
        let want_ranges: Vec<(SlotRange, i64)> = now
            .get(&k.unit)
            .into_iter()
            .flatten()
            .map(|(r, e)| {
                (
                    SlotRange {
                        from: r.from.min(k.partitions),
                        to: r.to.min(k.partitions),
                    },
                    *e,
                )
            })
            .filter(|(r, _)| r.from < r.to)
            .collect();
        let want: BTreeMap<u32, i64> = want_ranges
            .iter()
            .flat_map(|(r, e)| (r.from..r.to).map(move |p| (p, *e)))
            .collect();
        let held = k.slots.held();
        // New partitions (or at a new epoch): the plugin first, then the
        // queue leases them.
        let taking = runs(
            want.iter()
                .filter(|(p, e)| held.epoch(**p) != u64::try_from(**e).ok())
                .map(|(p, e)| (*p, *e)),
        );
        for (range, epoch) in &taking {
            k.slots.claim(
                k.partitions,
                range.from,
                range.to,
                u64::try_from(*epoch).unwrap_or(0),
            );
        }
        // The queue leases what it holds now, and stops leasing the rest.
        k.queue.set_parts(&want_ranges);
        if !taking.is_empty() {
            log::info!(
                "[{}] partitions {} run here",
                k.unit,
                taking
                    .iter()
                    .map(|(r, e)| format!("{r} (epoch {e})"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        let going = runs(
            held.epochs
                .keys()
                .filter(|p| !want.contains_key(p))
                .map(|p| (*p, ())),
        );
        for (range, ()) in going {
            if k.with_node {
                k.slots.release(range.from, range.to);
                continue;
            }
            k.hand_over(range).await;
        }
        drop(k);
        if leased.changed().await.is_err() {
            return;
        }
    }
}
