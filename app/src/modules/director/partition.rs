//! Partitioned scenes at run time (`defaults.partitioning`).
//!
//! A partitioned scene's events belong to its slots: an event starting a
//! trace gets its producer's partition key (`config.partition.key`) and its
//! hash in the metadata, and every event of the trace keeps them, so its
//! slot is `hash mod slots` wherever it goes. Each host runs every node for
//! the slots it holds: an event whose slot another host holds is forwarded
//! there (after its out-edges' mappings, so the other host needs only the
//! target nodes' queues), and that host queues it as if its own producer
//! had routed it. The producer is answered once the other host has queued
//! it (committed, for durable queues).
//!
//! [`Partition`] is a running scene's view of its slots; [`register`] makes
//! its nodes' queues reachable from other hosts ([`accept`]); the
//! forwarding itself is `forward.rs` (cluster mode).

use super::catch::Catchers;
use super::queue::store::Fencing;
use super::queue::{DropReason, NodeQueue, Pushed};
use crate::modules::catch::{Failure, Kind as FailureKind};
use crate::modules::hub::slots::SceneSlots;
use crate::modules::hub::wire::DataEvent;
use crate::modules::hub::{LinkSender, Routed};
use crate::modules::slots::{Layout, OwnedSlots, SlotRange, slot_of};
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Weak};
use std::time::Duration;
use tokio::sync::{oneshot, watch};

#[cfg(feature = "cluster")]
pub(crate) mod forward;

/// How long an event another host forwarded waits for its slot, assigned
/// here but not taken over yet, before the sender is told to ask again.
const TAKEOVER_WAIT: Duration = Duration::from_secs(10);

/// Events being routed when a slot is cut off: given this long to reach
/// their queues before the handover counts what's left there.
const ROUTING_GRACE: Duration = Duration::from_millis(100);

/// Before a new queue's fences are raised again after its store failed.
const CLAIM_RETRY: Duration = Duration::from_secs(1);

/// A running partitioned scene's slots.
pub(crate) struct Partition {
    /// Itself, for work it starts in the background.
    weak: std::sync::Weak<Partition>,
    pub scene_id: String,
    pub layout: Layout,
    /// The slots held here: claimed to its plugins, checked for their state
    /// requests. Shared with the running scene, which holds slot 0 of a
    /// scene that isn't partitioned.
    pub slots: SceneSlots,
    /// Cluster mode: the slots whose new events stay here (held, and not
    /// being handed over), by slot; `None` off it (every slot is here).
    routing: Option<watch::Sender<Vec<bool>>>,
    /// Cluster mode: the slot ranges whose leases this instance holds,
    /// with their epochs (the runtime's).
    leased: Option<watch::Receiver<Arc<OwnedSlots>>>,
    /// The scene's queues and plugins' links, for handovers.
    members: Mutex<Members>,
    /// Held while slots are taken over and while queues join: each queue's
    /// fences are raised for every slot, whichever comes first.
    taking: tokio::sync::Mutex<()>,
    /// Slots being handed over now, for the status.
    handing_over: Mutex<Vec<SlotRange>>,
    /// Slot ranges handed over, and how many of those waited past their
    /// timeout.
    pub handovers: AtomicU64,
    pub handover_timeouts: AtomicU64,
    /// Events forwarded to other hosts, waiting for their answer.
    #[cfg(feature = "cluster")]
    forwarder: Option<Arc<forward::Forwarder>>,
    /// Events other hosts forwarded here and that were queued.
    pub arrived: AtomicU64,
    /// Per slot: the events routed here (by its producers, or forwarded
    /// here) and their bytes, since the scene started here: each slot's
    /// share of the host's load.
    events: Box<[AtomicU64]>,
    bytes: Box<[AtomicU64]>,
    /// Claims and handovers as the leases change (cluster mode).
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

#[derive(Default)]
struct Members {
    queues: Vec<Arc<NodeQueue>>,
    /// Queues kept under another scene id (a push tunnel sink's, for
    /// sources on other instances): their slots move with the scene's. They
    /// are fed by the scene's own, so they're drained after them.
    fed: Vec<(String, Arc<NodeQueue>)>,
    links: Vec<LinkSender>,
    drain_timeout: Option<Duration>,
}

impl Drop for Partition {
    fn drop(&mut self) {
        if let Some(task) = self.task.lock().take() {
            task.abort();
        }
    }
}

impl Partition {
    /// The scene's view of its slots; `None` for a scene that isn't
    /// partitioned (its events carry no key, everything runs here).
    pub(crate) fn of(
        scene_id: &str,
        layout: Option<Layout>,
        slots: &SceneSlots,
    ) -> Option<Arc<Self>> {
        let layout = layout?;
        let leased = crate::modules::cluster::slots_watch();
        let routing = leased
            .is_some()
            .then(|| watch::channel(vec![false; layout.slots as usize]).0);
        if leased.is_none() {
            // Every slot is here, at no particular epoch.
            slots.claim(layout.slots, 0, layout.slots, 0);
        }
        let partition = Arc::new_cyclic(|weak| Self {
            weak: weak.clone(),
            scene_id: scene_id.to_string(),
            layout,
            slots: slots.clone(),
            #[cfg(feature = "cluster")]
            forwarder: leased
                .is_some()
                .then(|| forward::Forwarder::start(scene_id))
                .flatten(),
            routing,
            leased: leased.clone(),
            members: Mutex::new(Members::default()),
            taking: tokio::sync::Mutex::new(()),
            handing_over: Mutex::new(vec![]),
            handovers: AtomicU64::new(0),
            handover_timeouts: AtomicU64::new(0),
            arrived: AtomicU64::new(0),
            events: (0..layout.slots).map(|_| AtomicU64::new(0)).collect(),
            bytes: (0..layout.slots).map(|_| AtomicU64::new(0)).collect(),
            task: Mutex::new(None),
        });
        if let Some(leased) = leased {
            let task = tokio::spawn(reconcile(Arc::downgrade(&partition), leased));
            *partition.task.lock() = Some(task);
        }
        Some(partition)
    }

    /// The same view for `layout`: `self` if it's unchanged.
    pub(crate) fn same_for(self: &Arc<Self>, layout: Option<Layout>) -> Option<Arc<Self>> {
        match layout {
            Some(l) if l == self.layout => Some(self.clone()),
            other => Self::of(&self.scene_id, other, &self.slots),
        }
    }

    /// Counts an event of `slot` (of `size` bytes) routed here.
    pub(crate) fn count(&self, slot: u32, size: usize) {
        if let (Some(e), Some(b)) = (
            self.events.get(slot as usize),
            self.bytes.get(slot as usize),
        ) {
            e.fetch_add(1, Ordering::Relaxed);
            b.fetch_add(size as u64, Ordering::Relaxed);
        }
    }

    /// The slots held here (with their leases' epochs; every slot at 0
    /// off cluster mode).
    fn held(&self) -> Vec<(SlotRange, i64)> {
        match &self.leased {
            None => SlotRange::new(0, self.layout.slots)
                .into_iter()
                .map(|r| (r, 0))
                .collect(),
            Some(leased) => {
                let mut held = leased
                    .borrow()
                    .get(&self.scene_id)
                    .cloned()
                    .unwrap_or_default();
                held.sort_by_key(|(r, _)| *r);
                held
            }
        }
    }

    /// Each held slot's figures (`SceneSummary.slots`).
    pub(crate) fn figures(&self) -> super::handle::SlotFigures {
        let held = self.held();
        let queued = {
            let members = self.members.lock();
            let mut queued: HashMap<u32, u64> = HashMap::new();
            for q in members
                .queues
                .iter()
                .chain(members.fed.iter().map(|(_, q)| q))
            {
                for (slot, n) in q.tally().counts() {
                    *queued.entry(slot).or_default() += n;
                }
            }
            queued
        };
        let mut f = super::handle::SlotFigures {
            slots: self.layout.slots,
            ..Default::default()
        };
        for (range, epoch) in held {
            f.held.push(super::handle::HeldSlots { range, epoch });
            for slot in range.from..range.to.min(self.layout.slots) {
                let at = slot as usize;
                f.events.push(self.events[at].load(Ordering::Relaxed));
                f.bytes.push(self.bytes[at].load(Ordering::Relaxed));
                f.queued.push(queued.get(&slot).copied().unwrap_or(0));
            }
        }
        f
    }

    /// Whether several instances may run it at once.
    pub(crate) fn spread(&self) -> bool {
        self.routing.is_some() && self.layout.max_hosts > 1
    }

    /// The slot of an event with `hash`.
    pub(crate) fn slot(&self, hash: u64) -> u32 {
        slot_of(hash, self.layout.slots)
    }

    /// Whether this instance runs `slot`'s new events now.
    pub(crate) fn holds(&self, slot: u32) -> bool {
        match &self.routing {
            None => true,
            Some(routing) => routing.borrow().get(slot as usize).copied() == Some(true),
        }
    }

    /// Whether `slot`'s lease is held here (it may still be taken over):
    /// what decides where the nodes running on one host run.
    pub(crate) fn leases(&self, slot: u32) -> bool {
        match &self.leased {
            None => true,
            Some(leased) => leased
                .borrow()
                .get(&self.scene_id)
                .is_some_and(|ranges| ranges.iter().any(|(r, _)| r.contains(slot))),
        }
    }

    /// The scene's queues and links now (after each load; new queues have
    /// [`join`](Self::join)ed before), and its own drain timeout.
    pub(crate) fn set_members(
        &self,
        queues: Vec<Arc<NodeQueue>>,
        links: Vec<LinkSender>,
        drain_timeout: Option<Duration>,
    ) {
        let mut members = self.members.lock();
        members.queues = queues;
        members.links = links;
        members.drain_timeout = drain_timeout;
    }

    /// Queues of the scene that events are about to reach: from now on they
    /// follow its slots. Returns once their stores' fences stand at the held
    /// slots' epochs, so their first event isn't refused.
    pub(crate) async fn join(&self, queues: impl IntoIterator<Item = Arc<NodeQueue>>) {
        let new = {
            let _taking = self.taking.lock().await;
            let new: Vec<(String, Arc<NodeQueue>)> = {
                let mut members = self.members.lock();
                let new: Vec<_> = queues
                    .into_iter()
                    .filter(|q| !members.queues.iter().any(|m| Arc::ptr_eq(m, q)))
                    .collect();
                members.queues.extend(new.iter().cloned());
                new.into_iter()
                    .map(|q| (self.scene_id.clone(), q))
                    .collect()
            };
            self.claim_held(&new).await;
            new
        };
        self.adopt_held(new);
    }

    /// [`join`](Self::join) for a queue under another scene id (see
    /// [`Members::fed`]).
    #[cfg(feature = "cluster")]
    pub(crate) async fn add_fed(&self, scene: String, queue: Arc<NodeQueue>) {
        let new = vec![(scene, queue)];
        {
            let _taking = self.taking.lock().await;
            self.members.lock().fed.extend(new.iter().cloned());
            self.claim_held(&new).await;
        }
        self.adopt_held(new);
    }

    /// Raises the fences of `new` queues to the epochs of the slots held
    /// here (cluster mode). Call it holding `taking`: slots taken later are
    /// claimed for them too. One whose store doesn't answer is tried again
    /// in the background (its writes are refused meanwhile).
    async fn claim_held(&self, new: &[(String, Arc<NodeQueue>)]) {
        if self.spread() {
            for (_, queue) in new {
                queue.track_slots(self.layout.slots);
            }
        }
        if self.leased.is_none() {
            return;
        }
        let slots = Fencing::Held(self.slots.clone()).held();
        if slots.is_empty() {
            return;
        }
        for (scene, queue) in new {
            let Err(err) = queue.claim_slots(scene, &slots).await else {
                continue;
            };
            log::warn!(
                "[{}] couldn't claim the slots held here for a new queue (it tries again): {err}",
                self.scene_id
            );
            let (partition, scene, queue) =
                (self.weak.clone(), scene.clone(), Arc::downgrade(queue));
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(CLAIM_RETRY).await;
                    let (Some(p), Some(queue)) = (partition.upgrade(), queue.upgrade()) else {
                        return;
                    };
                    let _taking = p.taking.lock().await;
                    let slots = Fencing::Held(p.slots.clone()).held();
                    if slots.is_empty() || queue.claim_slots(&scene, &slots).await.is_ok() {
                        return;
                    }
                }
            });
        }
    }

    /// It's gone.
    #[cfg(feature = "cluster")]
    pub(crate) fn remove_fed(&self, queue: &Arc<NodeQueue>) {
        self.members
            .lock()
            .fed
            .retain(|(_, q)| !Arc::ptr_eq(q, queue));
    }

    /// New queues take over what the held slots' previous hosts left of
    /// them. In the background: their rows come after the events already
    /// queued.
    fn adopt_held(&self, new: Vec<(String, Arc<NodeQueue>)>) {
        let slots = Fencing::Held(self.slots.clone()).held();
        if !self.spread() || new.is_empty() || slots.is_empty() {
            return;
        }
        let partition = self.weak.clone();
        let new: Vec<_> = new.into_iter().map(|(_, q)| q).collect();
        tokio::spawn(async move {
            if let Some(p) = partition.upgrade() {
                p.adopt(&new, &slots, "held here").await;
            }
        });
    }

    /// Waits until `slot` runs here, while its lease is (being taken over);
    /// `false` if it isn't this instance's, or past [`TAKEOVER_WAIT`].
    async fn arrives(&self, slot: u32) -> bool {
        let Some(routing) = &self.routing else {
            return true;
        };
        let mut rx = routing.subscribe();
        let deadline = tokio::time::Instant::now() + TAKEOVER_WAIT;
        loop {
            if rx.borrow_and_update().get(slot as usize).copied() == Some(true) {
                return true;
            }
            if !self.leases(slot) {
                return false;
            }
            match tokio::time::timeout_at(deadline, rx.changed()).await {
                Ok(Ok(())) => {}
                _ => return false,
            }
        }
    }

    fn set_routing(&self, range: SlotRange, on: bool) {
        if let Some(routing) = &self.routing {
            routing.send_modify(|r| {
                for slot in range.from..range.to.min(r.len() as u32) {
                    r[slot as usize] = on;
                }
            });
        }
    }

    /// Sends `parts` (one event, mapped for each of its targets) to the
    /// host of `slot`; answers once that host has queued them, or refused.
    pub(crate) fn forward(&self, slot: u32, parts: Vec<Part>) -> oneshot::Receiver<Answer> {
        let (tx, rx) = oneshot::channel();
        #[cfg(feature = "cluster")]
        if let Some(f) = &self.forwarder {
            f.forward(slot, parts, tx);
            return rx;
        }
        // Off cluster mode every slot is here, so nothing is forwarded.
        let _ = (slot, parts);
        let _ = tx.send(Answer::Rejected {
            reason: "no other host to forward it to".into(),
            retry: true,
        });
        rx
    }

    /// What the scene's status shows.
    pub(crate) fn status(&self) -> super::handle::PartitionStatus {
        let here = match &self.routing {
            None => SlotRange::new(0, self.layout.slots).into_iter().collect(),
            Some(routing) => ranges_of(routing.borrow().iter().copied()),
        };
        super::handle::PartitionStatus {
            slots: self.layout.slots,
            here,
            handing_over: self.handing_over.lock().clone(),
            handovers: self.handovers.load(Ordering::Relaxed),
            handover_timeouts: self.handover_timeouts.load(Ordering::Relaxed),
            forwarded: self.forwarded(),
            arrived: self.arrived.load(Ordering::Relaxed),
            figures: self.figures(),
        }
    }

    /// Events forwarded to other hosts so far.
    pub(crate) fn forwarded(&self) -> u64 {
        #[cfg(feature = "cluster")]
        if let Some(f) = &self.forwarder {
            return f.forwarded.load(Ordering::Relaxed);
        }
        0
    }

    /// Takes over `range` at `epoch`: then its plugins hold it and its new
    /// events stay here.
    /// Takes `range` over at `epoch`: the stores' fences raised first (so a
    /// write never sees a slot held here that's still fenced for its previous
    /// host), then the slots claimed (plugins told), the previous hosts'
    /// stored rows of them taken over, and only then their new events routed
    /// here. A store that refuses leaves the slots unrouted: the next lease
    /// change tries again.
    async fn take(&self, range: SlotRange, epoch: i64) {
        let _taking = self.taking.lock().await;
        let slots: Vec<(i32, i64)> = (range.from..range.to)
            .map(|slot| (i32::try_from(slot).unwrap_or(i32::MAX), epoch))
            .collect();
        let queues: Vec<(String, Arc<NodeQueue>)> = {
            let members = self.members.lock();
            let own = members.queues.iter();
            own.map(|q| (self.scene_id.clone(), q.clone()))
                .chain(members.fed.iter().cloned())
                .collect()
        };
        for (scene, queue) in &queues {
            if let Err(err) = queue.claim_slots(scene, &slots).await {
                log::warn!(
                    "[{}] couldn't take slots {range} over: {err}",
                    self.scene_id
                );
                return;
            }
        }
        self.slots.claim(
            self.layout.slots,
            range.from,
            range.to,
            u64::try_from(epoch).unwrap_or(0),
        );
        let queues: Vec<_> = queues.into_iter().map(|(_, q)| q).collect();
        self.adopt(&queues, &slots, range).await;
        self.set_routing(range, true);
        log::info!("[{}] slots {range} run here (epoch {epoch})", self.scene_id);
    }

    /// The previous hosts' stored rows of `slots`, into `queues` (durable
    /// ones; see `NodeQueue::adopt_slots`).
    async fn adopt(
        &self,
        queues: &[Arc<NodeQueue>],
        slots: &[(i32, i64)],
        what: impl std::fmt::Display,
    ) {
        if !self.spread() {
            return;
        }
        let mut taken = 0;
        for queue in queues {
            match queue.adopt_slots(slots).await {
                Ok(n) => taken += n,
                Err(err) => log::warn!(
                    "[{}] couldn't take over the stored events of slots {what}: {err}",
                    self.scene_id
                ),
            }
        }
        if taken > 0 {
            log::info!(
                "[{}] took over {taken} stored events of slots {what}",
                self.scene_id
            );
        }
    }

    /// Hands `range` over to its next host: its new events go there from now
    /// on; once this instance's queues have finished its events, and its
    /// plugins have released it, the runtime may let its leases go.
    async fn hand_over(&self, range: SlotRange) {
        let started = std::time::Instant::now();
        self.handing_over.lock().push(range);
        self.set_routing(range, false);
        let (queues, links, timeout) = {
            let m = self.members.lock();
            (
                m.queues
                    .iter()
                    .chain(m.fed.iter().map(|(_, q)| q))
                    .cloned()
                    .collect::<Vec<_>>(),
                m.links.clone(),
                m.drain_timeout
                    .or_else(crate::modules::cluster::drain_timeout)
                    .unwrap_or(Duration::from_secs(60)),
            )
        };
        let deadline = tokio::time::Instant::now() + timeout;
        tokio::time::sleep(ROUTING_GRACE).await;
        let mut finished = true;
        for queue in &queues {
            finished &= queue
                .tally()
                .drained(|slot| range.contains(slot), deadline)
                .await;
        }
        self.slots.start_release(range.from, range.to);
        for link in &links {
            finished &=
                tokio::time::timeout_at(deadline, link.slots_released(range.from, range.to))
                    .await
                    .is_ok();
        }
        self.slots.release(range.from, range.to);
        self.handing_over.lock().retain(|r| *r != range);
        self.handovers.fetch_add(1, Ordering::Relaxed);
        if finished {
            log::info!(
                "[{}] slots {range} handed over in {:?}",
                self.scene_id,
                started.elapsed()
            );
        } else {
            self.handover_timeouts.fetch_add(1, Ordering::Relaxed);
            log::warn!(
                "[{}] slots {range} handed over after {timeout:?} with events or plugins not finished with them",
                self.scene_id
            );
        }
        crate::modules::cluster::slots_released(&self.scene_id, range);
    }
}

/// Contiguous ranges of the slots that are on.
fn ranges_of(on: impl Iterator<Item = bool>) -> Vec<SlotRange> {
    let mut out: Vec<SlotRange> = vec![];
    for (slot, on) in on.enumerate() {
        let slot = slot as u32;
        if !on {
            continue;
        }
        match out.last_mut() {
            Some(last) if last.to == slot => last.to = slot + 1,
            _ => out.push(SlotRange {
                from: slot,
                to: slot + 1,
            }),
        }
    }
    out
}

/// What the leases say this instance runs of `partition`: slot → the epoch
/// its lease is held at.
fn target(partition: &Partition, leased: &OwnedSlots) -> BTreeMap<u32, i64> {
    let mut out = BTreeMap::new();
    for (range, epoch) in leased.get(&partition.scene_id).into_iter().flatten() {
        for slot in range.from..range.to.min(partition.layout.slots) {
            out.insert(slot, *epoch);
        }
    }
    out
}

/// Runs of consecutive slots: (range, value), each with one value.
pub(super) fn runs<V: PartialEq + Copy>(
    slots: impl IntoIterator<Item = (u32, V)>,
) -> Vec<(SlotRange, V)> {
    let mut out: Vec<(SlotRange, V)> = vec![];
    for (slot, v) in slots {
        match out.last_mut() {
            Some((last, lv)) if last.to == slot && *lv == v => last.to = slot + 1,
            _ => out.push((
                SlotRange {
                    from: slot,
                    to: slot + 1,
                },
                v,
            )),
        }
    }
    out
}

/// Cluster mode: takes over the slots whose leases this instance gets, and
/// hands over those whose leases go elsewhere (one at a time, in order).
async fn reconcile(partition: Weak<Partition>, mut leased: watch::Receiver<Arc<OwnedSlots>>) {
    loop {
        let now = leased.borrow_and_update().clone();
        let Some(p) = partition.upgrade() else {
            return;
        };
        let want = target(&p, &now);
        let held = p.slots.held();
        // New slots, or held at a new epoch.
        let taking = runs(
            want.iter()
                .filter(|(slot, epoch)| {
                    held.epoch(**slot) != u64::try_from(**epoch).ok() || !p.holds(**slot)
                })
                .map(|(slot, epoch)| (*slot, *epoch)),
        );
        for (range, epoch) in taking {
            p.take(range, epoch).await;
        }
        // Slots whose leases go elsewhere.
        let going = runs(
            held.epochs
                .keys()
                .filter(|slot| !want.contains_key(slot))
                .map(|slot| (*slot, ())),
        );
        for (range, ()) in going {
            p.hand_over(range).await;
        }
        drop(p);
        if leased.changed().await.is_err() {
            return;
        }
    }
}

/// One event for one target node, as its producer's host routed it.
#[cfg_attr(
    not(feature = "cluster"),
    allow(
        dead_code,
        reason = "events arrive from other hosts only in cluster mode"
    )
)]
#[derive(Debug, Clone)]
pub(crate) struct Part {
    pub node_id: String,
    pub event: DataEvent,
    pub size: usize,
    /// Where it comes from (the edge, its producer and the producer's
    /// plugin): what the receiving host's catch nodes are told of a drop.
    pub edge_id: String,
    pub from_node: String,
    pub from_plugin: String,
}

/// A scene's queues, for events other hosts forward.
#[cfg_attr(
    not(feature = "cluster"),
    allow(
        dead_code,
        reason = "events arrive from other hosts only in cluster mode"
    )
)]
struct Ingress {
    partition: Arc<Partition>,
    queues: HashMap<String, Arc<NodeQueue>>,
    catchers: Catchers,
}

static INGRESS: LazyLock<Mutex<HashMap<String, Arc<Ingress>>>> = LazyLock::new(Default::default);

/// Makes the scene's node queues reachable for events other hosts forward
/// (replacing what it registered before).
pub(crate) fn register(
    partition: &Arc<Partition>,
    queues: &HashMap<String, Arc<NodeQueue>>,
    catchers: &Catchers,
) {
    INGRESS.lock().insert(
        partition.scene_id.clone(),
        Arc::new(Ingress {
            partition: partition.clone(),
            queues: queues.clone(),
            catchers: catchers.clone(),
        }),
    );
}

/// The scene stopped here (or isn't partitioned any more).
pub(crate) fn unregister(scene_id: &str) {
    INGRESS.lock().remove(scene_id);
}

/// What a host answers about one forwarded event.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Answer {
    Accepted,
    Rejected {
        reason: String,
        retry: bool,
    },
    /// It doesn't run that slot (any more): the sender asks the slot map
    /// again.
    NotHere,
    /// Queued for some targets, dropped by others' when-full policies: the
    /// producer is told as for a drop here (refused, to try again), but
    /// nothing is lost that a retry of its input should bring back.
    Dropped {
        reason: String,
    },
}

#[cfg_attr(
    not(feature = "cluster"),
    allow(
        dead_code,
        reason = "events arrive from other hosts only in cluster mode"
    )
)]
impl Answer {
    /// What its producer is told, and whether the event is where it should
    /// be (queued, or dropped by a policy): `false` = it may be lost.
    pub(crate) fn outcome(self) -> (Routed, bool) {
        match self {
            Answer::Accepted => (Routed::Accepted, true),
            Answer::Dropped { reason } => (
                Routed::Rejected {
                    reason,
                    retry: true,
                },
                true,
            ),
            Answer::Rejected { reason, retry } => (Routed::Rejected { reason, retry }, false),
            Answer::NotHere => (
                Routed::Rejected {
                    reason: "no host holds its slot".into(),
                    retry: true,
                },
                false,
            ),
        }
    }
}

/// An event forwarded here, pushed into its target queues: what's left is
/// waiting for durable queues to commit.
#[cfg_attr(
    not(feature = "cluster"),
    allow(
        dead_code,
        reason = "events arrive from other hosts only in cluster mode"
    )
)]
pub(crate) struct Pushing {
    answer: Answer,
    tickets: Vec<super::queue::Stored>,
}

#[cfg_attr(
    not(feature = "cluster"),
    allow(
        dead_code,
        reason = "events arrive from other hosts only in cluster mode"
    )
)]
impl Pushing {
    /// The answer, once every durable target has committed.
    pub(crate) async fn settle(self) -> Answer {
        let mut stored = true;
        for ticket in self.tickets {
            stored &= ticket.wait().await;
        }
        match (self.answer, stored) {
            (Answer::Accepted | Answer::Dropped { .. }, false) => Answer::Rejected {
                reason: "couldn't store it".into(),
                retry: true,
            },
            (answer, _) => answer,
        }
    }
}

/// Pushes an event another host forwarded (its `parts`) into this host's
/// queues of `scene_id`, if it runs `slot`. In order: the caller pushes
/// one event after the other, then settles them.
#[cfg_attr(
    not(feature = "cluster"),
    allow(
        dead_code,
        reason = "events arrive from other hosts only in cluster mode"
    )
)]
pub(crate) async fn accept(scene_id: &str, slot: u32, parts: Vec<Part>) -> Pushing {
    let ingress = INGRESS.lock().get(scene_id).cloned();
    let not_here = Pushing {
        answer: Answer::NotHere,
        tickets: vec![],
    };
    let Some(ingress) = ingress else {
        return not_here;
    };
    if !ingress.partition.holds(slot) && !ingress.partition.arrives(slot).await {
        return not_here;
    }
    let mut tickets = vec![];
    let mut dropped: Vec<String> = vec![];
    // The event's size as its producer sent it isn't known here: its
    // largest mapped part stands for it.
    let size = parts.iter().map(|p| p.size).max().unwrap_or(0);
    for part in parts {
        let Some(queue) = ingress.queues.get(&part.node_id) else {
            return Pushing {
                answer: Answer::Rejected {
                    reason: format!("node {} doesn't run here", part.node_id),
                    retry: true,
                },
                tickets,
            };
        };
        // Kept for a catch node, if one would take the drop.
        let kept = ingress
            .catchers
            .wants(FailureKind::Dropped, &part.from_node)
            .then(|| part.event.clone());
        let twin = ingress
            .catchers
            .wants(FailureKind::Duplicate, &part.from_node)
            .then(|| part.event.clone());
        let (pushed, stored) = queue.push_stored(part.event, part.size).await;
        tickets.extend(stored);
        match pushed {
            Pushed::Queued => {}
            Pushed::Duplicate => {
                if let Some(event) = twin {
                    ingress.catchers.report(Failure::duplicate(
                        &part.from_node,
                        &part.from_plugin,
                        &part.edge_id,
                        &part.node_id,
                        event,
                    ));
                }
            }
            Pushed::Dropped(DropReason::Closed) => return not_here,
            Pushed::Dropped(reason) => {
                if let Some(event) = kept {
                    let mut failure = Failure::new(
                        FailureKind::Dropped,
                        &part.from_node,
                        &part.from_plugin,
                        format!(
                            "dropped for node {} (forwarded from another host): {reason:?}",
                            part.node_id
                        ),
                    );
                    failure.edge_id = Some(part.edge_id.clone());
                    failure.target_node_id = Some(part.node_id.clone());
                    failure.event = Some(event);
                    ingress.catchers.report(failure);
                }
                dropped.push(format!("{}: {reason:?}", part.node_id));
            }
        }
    }
    ingress.partition.arrived.fetch_add(1, Ordering::Relaxed);
    ingress.partition.count(slot, size);
    let answer = if dropped.is_empty() {
        Answer::Accepted
    } else {
        Answer::Dropped {
            reason: format!("dropped for {}", dropped.join(", ")),
        }
    };
    Pushing { answer, tickets }
}

// ---- wire format (inside the internal channel's sealed records) ----

/// A batch: `u32` count, then per event `u32` slot, `u16` parts, and per
/// part the node id, edge id, producing node and its plugin (each `u16`
/// length + text), `u32` header length + header
/// (`queue::codec`: metadata and attempt), `u32` body length + body.
#[cfg_attr(
    not(feature = "cluster"),
    allow(dead_code, reason = "forwarding is cluster mode's")
)]
pub(crate) fn encode_batch<'a>(events: impl Iterator<Item = (u32, &'a [Part])>) -> Vec<u8> {
    let mut out = vec![0u8; 4];
    let mut n = 0u32;
    for (slot, parts) in events {
        n += 1;
        out.extend_from_slice(&slot.to_le_bytes());
        out.extend_from_slice(&(parts.len() as u16).to_le_bytes());
        for p in parts {
            for text in [&p.node_id, &p.edge_id, &p.from_node, &p.from_plugin] {
                out.extend_from_slice(&(text.len() as u16).to_le_bytes());
                out.extend_from_slice(text.as_bytes());
            }
            let header = super::queue::codec::encode_header(&p.event);
            out.extend_from_slice(&(header.len() as u32).to_le_bytes());
            out.extend_from_slice(&header);
            out.extend_from_slice(&(p.event.body.len() as u32).to_le_bytes());
            out.extend_from_slice(&p.event.body);
        }
    }
    out[..4].copy_from_slice(&n.to_le_bytes());
    out
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        if self.0.len() < n {
            return Err("a batch cut short".into());
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }
    fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_le_bytes(
            self.take(2)?.try_into().expect("2 bytes"),
        ))
    }
    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().expect("4 bytes"),
        ))
    }
    /// A `u16` length + UTF-8 text.
    fn text(&mut self) -> Result<String, String> {
        let len = self.u16()? as usize;
        Ok(std::str::from_utf8(self.take(len)?)
            .map_err(|_| "an id that isn't text")?
            .to_string())
    }
}

/// A batch back as (slot, parts) per event.
#[cfg_attr(
    not(feature = "cluster"),
    allow(dead_code, reason = "forwarding is cluster mode's")
)]
pub(crate) fn decode_batch(bytes: &[u8]) -> Result<Vec<(u32, Vec<Part>)>, String> {
    let mut r = Reader(bytes);
    let n = r.u32()?;
    let mut events = Vec::with_capacity(n.min(4096) as usize);
    for _ in 0..n {
        let slot = r.u32()?;
        let count = r.u16()?;
        let mut parts = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let node_id = r.text()?;
            let edge_id = r.text()?;
            let from_node = r.text()?;
            let from_plugin = r.text()?;
            let len = r.u32()? as usize;
            let header = r.take(len)?;
            let len = r.u32()? as usize;
            let body = r.take(len)?.to_vec();
            let size = body.len();
            let event =
                super::queue::codec::decode(header, body).ok_or("an event that doesn't decode")?;
            parts.push(Part {
                node_id,
                event,
                size,
                edge_id,
                from_node,
                from_plugin,
            });
        }
        events.push((slot, parts));
    }
    if !r.0.is_empty() {
        return Err("bytes after the batch".into());
    }
    Ok(events)
}

/// Answers, one per event: `u8` kind (0 accepted, 1 refused for good, 2
/// refused for now, 3 not here, 4 dropped by a policy) + `u16` reason
/// length + reason.
#[cfg_attr(
    not(feature = "cluster"),
    allow(dead_code, reason = "forwarding is cluster mode's")
)]
pub(crate) fn encode_answers(answers: &[Answer]) -> Vec<u8> {
    let mut out = vec![];
    out.extend_from_slice(&(answers.len() as u32).to_le_bytes());
    for a in answers {
        let (kind, reason) = match a {
            Answer::Accepted => (0u8, ""),
            Answer::Rejected {
                reason,
                retry: false,
            } => (1, reason.as_str()),
            Answer::Rejected {
                reason,
                retry: true,
            } => (2, reason.as_str()),
            Answer::NotHere => (3, ""),
            Answer::Dropped { reason } => (4, reason.as_str()),
        };
        let reason = &reason.as_bytes()[..reason.len().min(u16::MAX as usize)];
        out.push(kind);
        out.extend_from_slice(&(reason.len() as u16).to_le_bytes());
        out.extend_from_slice(reason);
    }
    out
}

#[cfg_attr(
    not(feature = "cluster"),
    allow(dead_code, reason = "forwarding is cluster mode's")
)]
pub(crate) fn decode_answers(bytes: &[u8]) -> Result<Vec<Answer>, String> {
    let mut r = Reader(bytes);
    let n = r.u32()?;
    let mut out = Vec::with_capacity(n.min(4096) as usize);
    for _ in 0..n {
        let kind = r.take(1)?[0];
        let len = r.u16()? as usize;
        let reason = String::from_utf8_lossy(r.take(len)?).into_owned();
        out.push(match kind {
            0 => Answer::Accepted,
            1 => Answer::Rejected {
                reason,
                retry: false,
            },
            2 => Answer::Rejected {
                reason,
                retry: true,
            },
            3 => Answer::NotHere,
            4 => Answer::Dropped { reason },
            other => return Err(format!("an answer of unknown kind {other}")),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use flwrs_plugin::schema::protocol::EventMetadata;

    fn part(node: &str, body: &[u8], hash: u64) -> Part {
        Part {
            node_id: node.into(),
            event: DataEvent {
                body: Bytes::copy_from_slice(body),
                metadata: Some(EventMetadata {
                    event_id: "e".into(),
                    trace_id: "t".into(),
                    hops: 2,
                    partition_key: b"k".to_vec(),
                    partition_hash: Some(hash),
                    ..Default::default()
                }),
                attempt: 1,
                blob: false,
            },
            size: body.len(),
            edge_id: "e1".into(),
            from_node: "src".into(),
            from_plugin: "ticker".into(),
        }
    }

    #[test]
    fn batches_round_trip() {
        let a = vec![part("n1", b"one", 1), part("n2", b"", 1)];
        let b = vec![part("n1", b"two", 9)];
        let bytes = encode_batch([(1u32, a.as_slice()), (9, b.as_slice())].into_iter());
        let back = decode_batch(&bytes).unwrap();
        assert_eq!(back.len(), 2);
        assert_eq!(back[0].0, 1);
        assert_eq!(back[0].1.len(), 2);
        assert_eq!(back[0].1[0].node_id, "n1");
        assert_eq!(
            (
                back[0].1[0].edge_id.as_str(),
                back[0].1[0].from_node.as_str(),
                back[0].1[0].from_plugin.as_str()
            ),
            ("e1", "src", "ticker")
        );
        assert_eq!(&back[0].1[0].event.body[..], b"one");
        assert_eq!(back[0].1[0].event.metadata, a[0].event.metadata);
        assert_eq!(
            back[1].1[0].event.metadata.as_ref().unwrap().partition_hash,
            Some(9)
        );
        assert!(decode_batch(&bytes[..bytes.len() - 1]).is_err());

        let answers = vec![
            Answer::Accepted,
            Answer::Rejected {
                reason: "full".into(),
                retry: true,
            },
            Answer::Rejected {
                reason: "no".into(),
                retry: false,
            },
            Answer::NotHere,
        ];
        assert_eq!(decode_answers(&encode_answers(&answers)).unwrap(), answers);
    }

    #[tokio::test]
    async fn accepts_only_its_scenes() {
        let pushing = accept("nowhere", 0, vec![part("n", b"x", 0)]).await;
        assert_eq!(pushing.settle().await, Answer::NotHere);
    }
}
