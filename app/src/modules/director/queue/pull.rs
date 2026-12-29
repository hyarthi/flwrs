//! Shared pull queues: a cool scene's node input, one queue per node in the
//! shared queue store, however many instances run the node's replicas.
//!
//! Kept like the other node queues ([`super::store`]): a registry row per
//! queue (`pull_queues`: store, scene, node, layout) and, by `[director]
//! queue_tables`, a table of its own (`pull_<registry id>`, the default) or
//! the shared table `pull_events` (for a role that may not create tables).
//!
//! Producers append wherever they run (every instance routing to the node
//! writes the same queue), and nudge the node's replicas on other instances
//! (a datagram on the internal channel, [`nudged`]: at most one per queue
//! every [`NUDGE_EVERY`]); each replica's core leases rows: picked with
//! `FOR UPDATE SKIP LOCKED`, made invisible for [`VISIBILITY`] under a token
//! of its own, and kept so while they're held (extended every
//! [`EXTEND_EVERY`]). An ack deletes the row, a requeue makes it visible
//! again (with its new attempt), and a row whose lease runs out (its
//! instance died, or stalled) is leased again by any replica, one attempt
//! further: at least once. Every ack, extension and release names its
//! token, so a stale holder's does nothing.
//!
//! The same core serves a node whose replicas run elsewhere: it only
//! appends (nothing leases until a consumer pops). An empty queue is polled
//! from [`POLL_MIN`] up to [`POLL_MAX`]: the backstop for a lost nudge and
//! for rows whose lease ran out. Back-pressure comes from the queue's depth
//! in the store (counted every [`DEPTH_EVERY`], more often while a push
//! waits; by one of the node's cores at a time, the others reading what it
//! stored: [`PullBackend::shared_depth`]): `block` waits for room, the other
//! policies drop the new event. Order between replicas isn't kept; one replica gets its
//! leased rows oldest first.

use super::{Counters, FailedTickets, Hold, Next, Queued};
use crate::modules::hub::wire::DataEvent;
use crate::modules::node_config::WhenFull;
use crate::modules::rate_limit::RateLimit;
use async_trait::async_trait;
use flwrs_core::store::StoreError;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;

/// How long a leased row stays invisible to other replicas.
pub(crate) const VISIBILITY: Duration = Duration::from_secs(30);
/// How often a core extends the leases it holds.
const EXTEND_EVERY: Duration = Duration::from_secs(10);
/// Rows (and bytes) a replica leases ahead of its plugin.
const PREFETCH: usize = 64;
const PREFETCH_BYTES: usize = 4 * 1024 * 1024;
/// A batch of appends: at most this many rows and bytes.
const BATCH: usize = 256;
const BATCH_BYTES: usize = 4 * 1024 * 1024;
/// How long to wait for more appends before writing a partial batch.
const BATCH_WINDOW: Duration = Duration::from_millis(5);
/// How often the depth is counted, and while a push waits for room.
const DEPTH_EVERY: Duration = Duration::from_secs(1);
const DEPTH_BLOCKED: Duration = Duration::from_millis(200);
/// An empty queue is polled after this, doubling up to [`POLL_MAX`]
/// (nudges bring it back to the start).
const POLL_MIN: Duration = Duration::from_millis(20);
const POLL_MAX: Duration = Duration::from_secs(5);
/// Nudges of a queue's replicas elsewhere at most this often (a later
/// change is nudged at the end of it).
const NUDGE_EVERY: Duration = Duration::from_millis(50);
/// A broadcast reader that's no longer one of the node's replicas goes
/// once it hasn't read for this long.
const READER_GRACE: Duration = Duration::from_secs(60);
/// After a store error, the next try.
const RETRY: Duration = Duration::from_secs(1);
/// How long `finish` waits for the last appends.
const FINISH_WAIT: Duration = Duration::from_secs(5);

/// A row to append.
#[cfg_attr(
    not(any(feature = "postgres", feature = "mysql")),
    allow(
        dead_code,
        reason = "read by the database and broker stores' pull queues (the brokers keep the time and attempt in the event's header)"
    )
)]
pub(crate) struct NewRow {
    pub enqueue_time: i64,
    pub size: usize,
    pub header: Vec<u8>,
    pub event: Vec<u8>,
    pub attempt: u32,
    /// Its partition (a keyed node's; 0 for the others).
    pub part: u32,
}

/// A leased row: its event with the attempt it's on now (`None` if it
/// can't be read: it's deleted as it's acked).
pub(crate) struct Leased {
    pub seq: i64,
    pub size: usize,
    pub part: u32,
    pub event: Option<DataEvent>,
}

/// Which rows a lease may take: any, or a keyed node's partitions held
/// here, each with the epoch of its lease (a partition whose fence another
/// holder has raised past it gives nothing).
#[derive(Clone, Copy, Debug)]
pub(crate) enum Parts<'a> {
    All,
    #[cfg_attr(
        not(any(
            feature = "postgres",
            feature = "mysql",
            feature = "nats",
            feature = "kafka"
        )),
        allow(dead_code, reason = "read by the database and broker stores")
    )]
    Held(&'a [(u32, i64)]),
}

/// Where a pull queue's rows are: its registry id and layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PullPlace {
    pub id: i64,
    /// A table of its own (`pull_<id>`), else the shared `pull_events`.
    pub per_queue: bool,
}

#[cfg_attr(
    not(any(feature = "postgres", feature = "mysql")),
    allow(dead_code, reason = "read by the database stores' pull queues")
)]
impl PullPlace {
    /// Its table, as SQL names it (in the feature's schema).
    pub(crate) fn table(&self) -> String {
        format!("~.{}", self.table_name())
    }

    /// Its table's name (the id is ours, from the registry: a number
    /// spliced in).
    pub(crate) fn table_name(&self) -> String {
        if self.per_queue {
            format!("pull_{}", self.id)
        } else {
            "pull_events".to_string()
        }
    }

    /// Its rows' condition (`queue_id = <id>` in the shared table).
    pub(crate) fn scope(&self) -> String {
        if self.per_queue {
            "TRUE".to_string()
        } else {
            format!("queue_id = {}", self.id)
        }
    }

    /// The `queue_id` column and value of an insert, in the shared table.
    pub(crate) fn insert(&self) -> (&'static str, String) {
        if self.per_queue {
            ("", String::new())
        } else {
            ("queue_id, ", format!("{}, ", self.id))
        }
    }
}

/// A pull queue as listed for collection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PullQueue {
    pub place: PullPlace,
    pub scene: String,
    pub node: String,
}

/// What a store offers pull queues (Postgres and MySQL / MariaDB stores).
#[async_trait]
pub(crate) trait PullBackend: Send + Sync {
    /// The node's queue (made if missing, in the store's layout), for
    /// replicas sharing it as `mode` says (a broker lays its partitions out
    /// by it).
    async fn open_pull(
        &self,
        scene: &str,
        node: &str,
        mode: &PullMode,
    ) -> Result<PullPlace, StoreError>;
    /// Appends rows, in order, in one transaction.
    async fn append(&self, queue: PullPlace, rows: Vec<NewRow>) -> Result<(), StoreError>;
    /// Leases up to `max` visible rows, oldest first (at least one if any
    /// is visible, else within `max_bytes`), for `visibility`, under
    /// `token`. A row whose earlier lease ran out comes back one attempt
    /// further.
    async fn lease(
        &self,
        queue: PullPlace,
        parts: Parts<'_>,
        max: usize,
        max_bytes: usize,
        visibility: Duration,
        token: &str,
    ) -> Result<Vec<Leased>, StoreError>;
    /// A keyed node's partitions taken at their epochs: each one's fence
    /// raised to it; those whose fence stands higher (another holder's
    /// since) are returned, refused.
    async fn claim_parts(
        &self,
        queue: PullPlace,
        held: &[(u32, i64)],
    ) -> Result<Vec<u32>, StoreError>;
    /// A broadcast reader's place: where it read up to (a new one starts
    /// after the newest row).
    async fn open_reader(&self, queue: PullPlace, reader: &str) -> Result<i64, StoreError>;
    /// Rows after `after`, oldest first (at least one if there is one, else
    /// within `max_bytes`), nothing leased: a broadcast reader's.
    async fn read(
        &self,
        queue: PullPlace,
        after: i64,
        max: usize,
        max_bytes: usize,
    ) -> Result<Vec<Leased>, StoreError>;
    /// A broadcast reader has read up to `seq` (never back).
    async fn confirm(&self, queue: PullPlace, reader: &str, seq: i64) -> Result<(), StoreError>;
    /// Drops readers not in `live` that haven't read for `grace` (none
    /// given: none dropped; a reader `live` doesn't know of yet keeps its
    /// place meanwhile), then rows every reader has read; how many rows
    /// went.
    async fn trim(
        &self,
        queue: PullPlace,
        live: &[String],
        grace: Duration,
    ) -> Result<u64, StoreError>;
    /// Keeps `seqs` leased under `token` for `visibility` from now.
    async fn extend(
        &self,
        queue: PullPlace,
        seqs: &[i64],
        token: &str,
        visibility: Duration,
    ) -> Result<(), StoreError>;
    /// Deletes `seqs` still leased under `token`.
    async fn ack(&self, queue: PullPlace, seqs: &[i64], token: &str) -> Result<(), StoreError>;
    /// Makes `rows` (seq, attempt) still leased under `token` visible again,
    /// at that attempt.
    async fn release(
        &self,
        queue: PullPlace,
        rows: &[(i64, u32)],
        token: &str,
    ) -> Result<(), StoreError>;
    /// Rows and bytes queued (leased ones too).
    async fn depth(&self, queue: PullPlace) -> Result<(u64, u64), StoreError>;
    /// [`Self::depth`], counted by one core at a time: the core that finds
    /// the stored count older than `every` counts (and stores it), the
    /// others read the stored one, so a queue with many replicas is
    /// counted once per interval. Default: counted each time.
    async fn shared_depth(
        &self,
        queue: PullPlace,
        _every: Duration,
    ) -> Result<(u64, u64), StoreError> {
        self.depth(queue).await
    }
    /// Deletes every row; how many went.
    async fn purge(&self, queue: PullPlace) -> Result<u64, StoreError>;
    /// This store's pull queues.
    async fn pull_queues(&self) -> Result<Vec<PullQueue>, StoreError>;
    /// Drops queues, with their rows; how many rows went.
    async fn drop_pull(&self, queues: &[PullPlace]) -> Result<u64, StoreError>;
    /// This instance stops using a queue (after giving back what it held):
    /// a broker's readers leave their groups, so others take over at once.
    async fn close_pull(&self, _queue: PullPlace) {}
}

/// Where a pull queue is, and how its replicas share it.
#[derive(Clone)]
pub(crate) struct PullSettings {
    pub store: Arc<dyn super::store::QueueBackend>,
    pub scene: String,
    pub node: String,
    pub mode: PullMode,
}

/// How a pull queue's replicas share it (the node's `config.delivery`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PullMode {
    /// Any replica takes the next row.
    Shared,
    /// Rows by partition (`partitions` of them): a replica leases only the
    /// partitions it holds ([`PullCore::set_parts`]).
    Keyed { partitions: u32 },
    /// Every replica reads every row, as `reader` (its instance), from its
    /// place; rows go once every live reader has read them.
    Broadcast { reader: String },
}

/// The partition of an event of a keyed node with `partitions`: its
/// trace's key hash modulo them. An event without one gets its own id's
/// (stamped on it, so the plugin's slot and what follows agree).
pub(crate) fn part_of(event: &mut DataEvent, partitions: u32) -> u32 {
    let meta = event.metadata.get_or_insert_with(Default::default);
    let hash = *meta.partition_hash.get_or_insert_with(|| {
        let bytes = meta.event_id.as_bytes().to_vec();
        let hash = twox_hash::XxHash3_64::oneshot(&bytes);
        meta.partition_key = bytes;
        hash
    });
    (hash % u64::from(partitions.max(1))) as u32
}

struct Pending {
    event: DataEvent,
    size: usize,
    ticket: u64,
    part: u32,
}

/// A row this core holds: the attempt it was leased (or read) at, and its
/// partition.
#[derive(Clone, Copy)]
struct Lease {
    attempt: u32,
    part: u32,
}

#[derive(Default)]
struct State {
    pending: VecDeque<Pending>,
    pending_bytes: usize,
    writing: usize,
    writing_bytes: usize,
    next_ticket: u64,
    failed: FailedTickets,
    /// Leased, not handed out yet.
    items: VecDeque<Queued>,
    bytes: usize,
    /// Every row this core holds leased (in `items`, or handed out).
    leased: HashMap<i64, Lease>,
    /// Keyed: the partitions it may lease, with their leases' epochs, and
    /// those claimed in the store (fences raised) so far.
    parts: Vec<(u32, i64)>,
    claimed: Vec<(u32, i64)>,
    /// Broadcast: where it has read up to (`None` until its place is
    /// read), the rows read and not finished with (seq → done), up to where
    /// every one is, and what the store has of that.
    cursor: Option<i64>,
    reading: std::collections::BTreeMap<i64, bool>,
    confirmed: i64,
    confirmed_sent: i64,
    acks: Vec<i64>,
    releases: Vec<(i64, u32)>,
    /// A consumer pops: lease rows for it.
    wanted: bool,
    /// Another instance nudged: lease now.
    nudged: bool,
    /// The queue's rows and bytes, as last counted (appends since added).
    depth: (u64, u64),
    /// Counted at least once: pushes wait for that.
    depth_known: bool,
    /// Pushes waiting for room.
    blocked: usize,
    epoch: u64,
    closed: bool,
    delete_on_close: bool,
    purge: Option<tokio::sync::oneshot::Sender<u64>>,
}

pub(super) struct PullCore {
    settings: PullSettings,
    /// This core's lease token.
    token: String,
    state: Mutex<State>,
    pushed: Notify,
    room: Notify,
    work: Notify,
    committed: watch::Sender<u64>,
    task: Mutex<Option<JoinHandle<()>>>,
    counters: Arc<Counters>,
}

pub(super) struct PullStats {
    pub len: u64,
    pub bytes: u64,
    pub held: usize,
}

impl PullCore {
    /// Its store's limit on an event ([`super::store::QueueBackend::max_event_bytes`]).
    #[cfg(any(feature = "nats", feature = "kafka"))]
    pub(super) fn store_limit(&self) -> Option<usize> {
        self.settings.store.max_event_bytes()
    }

    pub(super) fn new(settings: PullSettings, counters: Arc<Counters>) -> Arc<Self> {
        Arc::new(Self {
            settings,
            token: ulid::Ulid::generate().to_string(),
            state: Mutex::new(State {
                next_ticket: 1,
                ..Default::default()
            }),
            pushed: Notify::new(),
            room: Notify::new(),
            work: Notify::new(),
            committed: watch::Sender::new(0),
            task: Mutex::new(None),
            counters,
        })
    }

    pub(super) fn start(self: &Arc<Self>) {
        let key = (self.settings.scene.clone(), self.settings.node.clone());
        {
            let mut cores = CORES.lock();
            let list = cores.entry(key).or_default();
            list.retain(|c| c.strong_count() > 0);
            list.push(Arc::downgrade(self));
        }
        let task = tokio::spawn(run(self.clone()));
        *self.task.lock() = Some(task);
    }

    pub(super) fn store_name(&self) -> &str {
        self.settings.store.name()
    }

    /// Room for one more of `size` within `capacity` events and `max_bytes`.
    fn has_room(state: &State, size: usize, capacity: usize, max_bytes: usize) -> bool {
        let events = state.depth.0 + (state.pending.len() + state.writing) as u64;
        let bytes = state.depth.1 + (state.pending_bytes + state.writing_bytes) as u64;
        events < capacity as u64 && (bytes + size as u64 <= max_bytes as u64 || events == 0)
    }

    /// Queues an event to be appended: a ticket to wait on, or why not.
    pub(super) async fn push(
        &self,
        event: DataEvent,
        size: usize,
        capacity: usize,
        max_bytes: usize,
        when_full: WhenFull,
        block_timeout: Duration,
    ) -> super::durable::Push {
        use super::durable::Push;
        let mut event = Some(event);
        let mut counted = false;
        let attempt = async {
            loop {
                let room = self.room.notified();
                tokio::pin!(room);
                room.as_mut().enable();
                let decided = {
                    let mut state = self.state.lock();
                    if state.closed {
                        Some(Push::Closed)
                    } else if !state.depth_known {
                        // Not counted yet: whatever the policy, wait for it.
                        if !counted {
                            counted = true;
                            state.blocked += 1;
                        }
                        None
                    } else if Self::has_room(&state, size, capacity, max_bytes) {
                        let ticket = state.next_ticket;
                        state.next_ticket += 1;
                        state.pending_bytes += size;
                        let mut event = event.take().expect("pushed once");
                        let part = match self.settings.mode {
                            PullMode::Keyed { partitions } => part_of(&mut event, partitions),
                            _ => 0,
                        };
                        state.pending.push_back(Pending {
                            event,
                            size,
                            ticket,
                            part,
                        });
                        if counted {
                            state.blocked -= 1;
                        }
                        Some(Push::Queued(ticket))
                    } else if when_full != WhenFull::Block {
                        Some(Push::Full)
                    } else {
                        if !counted {
                            counted = true;
                            state.blocked += 1;
                        }
                        None
                    }
                };
                match decided {
                    Some(result) => {
                        self.work.notify_one();
                        return result;
                    }
                    None => {
                        // The task counts again soon.
                        self.work.notify_one();
                        room.await;
                    }
                }
            }
        };
        let result = tokio::time::timeout(block_timeout, attempt)
            .await
            .unwrap_or(super::durable::Push::Timeout);
        if counted && !matches!(result, super::durable::Push::Queued(_)) {
            self.state.lock().blocked -= 1;
        }
        result
    }

    pub(super) async fn committed(&self, ticket: u64) -> bool {
        let mut rx = self.committed.subscribe();
        loop {
            if *rx.borrow_and_update() >= ticket {
                return !self.state.lock().failed.contains(ticket);
            }
            if self.state.lock().closed && self.task.lock().is_none() {
                return false;
            }
            if rx.changed().await.is_err() {
                return false;
            }
        }
    }

    pub(super) async fn pop(&self) -> Option<Queued> {
        let mut first = true;
        loop {
            let pushed = self.pushed.notified();
            tokio::pin!(pushed);
            pushed.as_mut().enable();
            let (next, wake) = {
                let mut state = self.state.lock();
                let wake = first && !state.wanted;
                state.wanted = true;
                if state.closed {
                    (Next::Closed, false)
                } else if let Some(item) = state.items.pop_front() {
                    state.bytes -= item.size;
                    (Next::Item(item), state.items.len() < PREFETCH / 2)
                } else {
                    (Next::Wait, wake)
                }
            };
            first = false;
            if wake {
                self.work.notify_one();
            }
            match next {
                Next::Closed => return None,
                Next::Item(item) => return Some(item),
                Next::Wait => pushed.await,
            }
        }
    }

    /// Back to the queue, at the attempt it's on now: any replica may take
    /// it (broadcast: this replica again, before what it read after it).
    pub(super) fn requeue(&self, item: Queued) {
        let Some(seq) = item.row else { return };
        {
            let mut state = self.state.lock();
            if item.epoch != state.epoch {
                return;
            }
            if matches!(self.settings.mode, PullMode::Broadcast { .. }) {
                if !state.leased.contains_key(&seq) {
                    return;
                }
                let at = state
                    .items
                    .iter()
                    .position(|i| i.row.is_some_and(|r| r > seq))
                    .unwrap_or(state.items.len());
                state.bytes += item.size;
                state.items.insert(at, item);
                drop(state);
                self.pushed.notify_waiters();
                return;
            }
            if state.leased.remove(&seq).is_none() {
                return;
            }
            state.releases.push((seq, item.event.attempt));
        }
        self.work.notify_one();
    }

    /// Done with (acked or dead-lettered): its row goes (broadcast: this
    /// replica has read it).
    pub(super) fn remove(&self, item: Queued) {
        let Some(seq) = item.row else { return };
        {
            let mut state = self.state.lock();
            if item.epoch != state.epoch || state.leased.remove(&seq).is_none() {
                return;
            }
            if matches!(self.settings.mode, PullMode::Broadcast { .. }) {
                if let Some(done) = state.reading.get_mut(&seq) {
                    *done = true;
                }
                // Up to where every row read is done.
                while let Some((&first, &done)) = state.reading.first_key_value() {
                    if !done {
                        break;
                    }
                    state.reading.remove(&first);
                    state.confirmed = state.confirmed.max(first);
                }
            } else {
                state.acks.push(seq);
            }
        }
        self.work.notify_one();
    }

    /// A keyed node's partitions this replica holds now (ranges with their
    /// leases' epochs): it leases only those; what it had leased of others
    /// and not handed out goes back.
    pub(super) fn set_parts(&self, ranges: &[(crate::modules::slots::SlotRange, i64)]) {
        let parts: Vec<(u32, i64)> = ranges
            .iter()
            .flat_map(|(r, e)| (r.from..r.to).map(move |p| (p, *e)))
            .collect();
        {
            let mut state = self.state.lock();
            if state.parts == parts {
                return;
            }
            let keep: HashSet<u32> = parts.iter().map(|(p, _)| *p).collect();
            state.claimed.retain(|c| parts.contains(c));
            let mut kept = VecDeque::new();
            for item in std::mem::take(&mut state.items) {
                let part = item.row.and_then(|r| state.leased.get(&r)).map(|l| l.part);
                match (item.row, part) {
                    (Some(row), Some(part)) if !keep.contains(&part) => {
                        state.bytes -= item.size;
                        if let Some(lease) = state.leased.remove(&row) {
                            state.releases.push((row, lease.attempt));
                        }
                    }
                    _ => kept.push_back(item),
                }
            }
            state.items = kept;
            state.parts = parts;
        }
        self.work.notify_one();
    }

    /// Whether it still holds rows of partitions `range` (handed out and
    /// not finished with, or not given back yet).
    pub(super) fn holds_parts(&self, range: crate::modules::slots::SlotRange) -> bool {
        let state = self.state.lock();
        state.leased.values().any(|l| range.contains(l.part)) || !state.releases.is_empty()
    }

    pub(super) fn stats(&self) -> PullStats {
        let state = self.state.lock();
        PullStats {
            len: state.depth.0 + (state.pending.len() + state.writing) as u64,
            bytes: state.depth.1 + (state.pending_bytes + state.writing_bytes) as u64,
            held: state.leased.len(),
        }
    }

    /// Drops every row of the queue (every replica's too); returns how many.
    pub(super) async fn purge(&self) -> u64 {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.state.lock().purge = Some(tx);
        self.work.notify_one();
        rx.await.unwrap_or(0)
    }

    /// Stops: the last appends written (within [`FINISH_WAIT`]), the rows it
    /// holds given back; with `delete` (the node is gone), the queue goes.
    pub(super) async fn finish(&self, delete: bool) {
        {
            let mut state = self.state.lock();
            state.closed = true;
            state.delete_on_close = delete;
        }
        self.pushed.notify_waiters();
        self.room.notify_waiters();
        self.work.notify_one();
        let task = self.task.lock().take();
        if let Some(task) = task {
            let _ = task.await;
        }
        self.committed.send_modify(|_| {});
    }
}

/// The running cores by scene and node, for nudges.
type CoreKey = (String, String);
static CORES: std::sync::LazyLock<Mutex<HashMap<CoreKey, Vec<std::sync::Weak<PullCore>>>>> =
    std::sync::LazyLock::new(Default::default);

/// Another instance nudged `node` of `scene`: its cores here lease now.
#[cfg_attr(
    not(feature = "cluster"),
    allow(dead_code, reason = "called by cluster mode's internal channel")
)]
pub(crate) fn nudged(scene: &str, node: &str) {
    let cores: Vec<Arc<PullCore>> = {
        let mut all = CORES.lock();
        let key = (scene.to_string(), node.to_string());
        let Some(list) = all.get_mut(&key) else {
            return;
        };
        list.retain(|c| c.strong_count() > 0);
        let alive = list.iter().filter_map(std::sync::Weak::upgrade).collect();
        if list.is_empty() {
            all.remove(&key);
        }
        alive
    };
    for core in cores {
        core.state.lock().nudged = true;
        core.work.notify_one();
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// The core's task: every store call, one at a time.
async fn run(core: Arc<PullCore>) {
    let errors = RateLimit::new(Duration::from_secs(60));
    let tag = format!("[{}/{}]", core.settings.scene, core.settings.node);
    let Some(backend) = core.settings.store.pull() else {
        log::error!(
            "{tag} queue store {} has no shared queues (a Postgres or MySQL store is needed)",
            core.store_name()
        );
        fail_all(&core);
        return;
    };
    let id = loop {
        match backend
            .open_pull(
                &core.settings.scene,
                &core.settings.node,
                &core.settings.mode,
            )
            .await
        {
            Ok(id) => break id,
            Err(err) => {
                if errors.allow() {
                    log::warn!("{tag} couldn't open its shared queue: {err}");
                }
                if core.state.lock().closed {
                    fail_all(&core);
                    return;
                }
                let work = core.work.notified();
                let _ = tokio::time::timeout(RETRY, work).await;
            }
        }
    };
    let broadcast = match &core.settings.mode {
        PullMode::Broadcast { reader } => Some(reader.clone()),
        _ => None,
    };
    let keyed = matches!(core.settings.mode, PullMode::Keyed { .. });
    let mut poll = POLL_MIN;
    let mut next_poll = Instant::now();
    let mut next_extend = Instant::now() + EXTEND_EVERY;
    let mut next_depth = Instant::now();
    let mut closing_since: Option<Instant> = None;
    // Nudges of the replicas elsewhere: one owed, and when the last went.
    let clustered = crate::modules::cluster::enabled();
    let mut nudge_owed = false;
    let mut last_nudge: Option<Instant> = None;
    loop {
        let work = core.work.notified();
        tokio::pin!(work);
        work.as_mut().enable();
        let now = Instant::now();
        let mut busy = false;
        if std::mem::take(&mut core.state.lock().nudged) {
            poll = POLL_MIN;
            next_poll = now;
        }

        // A purge first: whatever is pending for the queue goes with it.
        let purge = core.state.lock().purge.take();
        if let Some(done) = purge {
            let dropped_local = {
                let mut state = core.state.lock();
                state.epoch += 1;
                state.items.clear();
                state.bytes = 0;
                state.leased.clear();
                state.reading.clear();
                state.acks.clear();
                state.releases.clear();
                state.depth = (0, 0);
                0u64
            };
            let n = match backend.purge(id).await {
                Ok(n) => n,
                Err(err) => {
                    log::warn!("{tag} couldn't purge its shared queue: {err}");
                    0
                }
            };
            core.room.notify_waiters();
            let _ = done.send(n + dropped_local);
        }

        // Appends, a batch at a time (a moment's wait for a fuller one).
        let has_pending = !core.state.lock().pending.is_empty();
        if has_pending {
            let partial = {
                let s = core.state.lock();
                s.pending.len() < BATCH && s.pending_bytes < BATCH_BYTES && !s.closed
            };
            if partial {
                tokio::time::sleep(BATCH_WINDOW).await;
            }
            let batch: Vec<Pending> = {
                let mut state = core.state.lock();
                let mut batch = vec![];
                let mut bytes = 0;
                while let Some(p) = state.pending.front() {
                    if !batch.is_empty() && (batch.len() >= BATCH || bytes + p.size > BATCH_BYTES) {
                        break;
                    }
                    bytes += p.size;
                    batch.push(state.pending.pop_front().expect("peeked"));
                }
                state.pending_bytes -= bytes;
                state.writing = batch.len();
                state.writing_bytes = bytes;
                batch
            };
            let rows = batch
                .iter()
                .map(|p| NewRow {
                    enqueue_time: now_ms(),
                    size: p.size,
                    header: super::codec::encode_header(&p.event),
                    event: p.event.body.to_vec(),
                    attempt: p.event.attempt.max(1),
                    part: p.part,
                })
                .collect();
            let last = batch.last().map(|p| p.ticket).unwrap_or(0);
            match backend.append(id, rows).await {
                Ok(()) => {
                    let mut state = core.state.lock();
                    state.depth.0 += batch.len() as u64;
                    state.depth.1 += state.writing_bytes as u64;
                    state.writing = 0;
                    state.writing_bytes = 0;
                    drop(state);
                    core.counters.spilled.fetch_add(batch.len() as u64, Relaxed);
                    core.committed.send_replace(last);
                    // Rows of our own to pull, maybe, and others'.
                    poll = POLL_MIN;
                    next_poll = now;
                    nudge_owed = clustered;
                }
                Err(err) => {
                    if errors.allow() {
                        log::warn!("{tag} couldn't append to its shared queue: {err}");
                    }
                    let given_up = {
                        let mut state = core.state.lock();
                        state.writing = 0;
                        state.writing_bytes = 0;
                        let given_up = state.closed
                            && closing_since.is_some_and(|t| t.elapsed() > FINISH_WAIT);
                        if given_up {
                            // They're lost.
                            for p in &batch {
                                state.failed.insert(p.ticket);
                            }
                        }
                        given_up
                    };
                    if given_up {
                        core.counters
                            .dropped_disk_error
                            .fetch_add(batch.len() as u64, Relaxed);
                        core.committed.send_replace(last);
                    } else {
                        {
                            let mut state = core.state.lock();
                            for p in batch.into_iter().rev() {
                                state.pending_bytes += p.size;
                                state.pending.push_front(p);
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                }
            }
            busy = true;
        }

        // Acks and releases.
        let (acks, releases) = {
            let mut state = core.state.lock();
            (
                std::mem::take(&mut state.acks),
                std::mem::take(&mut state.releases),
            )
        };
        if !acks.is_empty() {
            if let Err(err) = backend.ack(id, &acks, &core.token).await {
                // Its lease runs out and it's delivered again.
                if errors.allow() {
                    log::warn!("{tag} couldn't delete delivered events: {err}");
                }
            } else {
                let mut state = core.state.lock();
                state.depth.0 = state.depth.0.saturating_sub(acks.len() as u64);
            }
            busy = true;
        }
        if !releases.is_empty() {
            if let Err(err) = backend.release(id, &releases, &core.token).await
                && errors.allow()
            {
                log::warn!("{tag} couldn't give events back: {err}");
            }
            // Ours again, maybe, or another replica's.
            poll = POLL_MIN;
            next_poll = now;
            nudge_owed = clustered;
            busy = true;
        }

        if nudge_owed && last_nudge.is_none_or(|t| t.elapsed() >= NUDGE_EVERY) {
            nudge_owed = false;
            last_nudge = Some(Instant::now());
            let (scene, node) = (core.settings.scene.clone(), core.settings.node.clone());
            tokio::spawn(async move {
                crate::modules::cluster::nudge_replicas(&scene, &node).await;
            });
        }

        let (closed, wanted, room_for) = {
            let s = core.state.lock();
            (s.closed, s.wanted, PREFETCH.saturating_sub(s.items.len()))
        };

        // Keyed: the partitions it holds now, claimed in the store (their
        // fences raised) before it leases them.
        if keyed && !closed {
            let unclaimed: Vec<(u32, i64)> = {
                let s = core.state.lock();
                s.parts
                    .iter()
                    .filter(|p| !s.claimed.contains(p))
                    .copied()
                    .collect()
            };
            if !unclaimed.is_empty() {
                match backend.claim_parts(id, &unclaimed).await {
                    Ok(refused) => {
                        if !refused.is_empty() {
                            log::warn!(
                                "{tag} partitions {refused:?} were taken by a newer holder: not leased here"
                            );
                        }
                        let mut s = core.state.lock();
                        let wanted = s.parts.clone();
                        s.claimed.extend(
                            unclaimed
                                .into_iter()
                                .filter(|(p, _)| !refused.contains(p))
                                .filter(|c| wanted.contains(c)),
                        );
                        poll = POLL_MIN;
                        next_poll = now;
                    }
                    Err(err) => {
                        if errors.allow() {
                            log::warn!("{tag} couldn't claim its partitions: {err}");
                        }
                    }
                }
                busy = true;
            }
        }

        // Broadcast: its place, then what it has read, confirmed (and the
        // rows every live reader has read, trimmed).
        if let Some(reader) = &broadcast {
            if core.state.lock().cursor.is_none() {
                match backend.open_reader(id, reader).await {
                    Ok(seq) => {
                        let mut s = core.state.lock();
                        s.cursor = Some(seq);
                        s.confirmed = seq;
                        s.confirmed_sent = seq;
                    }
                    Err(err) => {
                        if errors.allow() {
                            log::warn!("{tag} couldn't read its place in the queue: {err}");
                        }
                        next_poll = Instant::now() + RETRY;
                    }
                }
            }
            let (confirmed, sent) = {
                let s = core.state.lock();
                (s.confirmed, s.confirmed_sent)
            };
            // The node's replicas as last read; a reader not among them
            // goes once it hasn't read for a while.
            let readers = crate::modules::cluster::replica_instances(
                &core.settings.scene,
                &core.settings.node,
            );
            if confirmed > sent {
                match backend.confirm(id, reader, confirmed).await {
                    Ok(()) => {
                        core.state.lock().confirmed_sent = confirmed;
                        match backend.trim(id, &readers, READER_GRACE).await {
                            Ok(n) => {
                                let mut s = core.state.lock();
                                s.depth.0 = s.depth.0.saturating_sub(n);
                            }
                            Err(err) => {
                                if errors.allow() {
                                    log::warn!("{tag} couldn't trim its queue: {err}");
                                }
                            }
                        }
                    }
                    Err(err) => {
                        if errors.allow() {
                            log::warn!("{tag} couldn't save its place in the queue: {err}");
                        }
                    }
                }
                busy = true;
            }
        }

        // Leases (broadcast: reads) for a consumer here.
        let cursor = core.state.lock().cursor;
        let parts: Option<Vec<(u32, i64)>> = keyed.then(|| core.state.lock().claimed.clone());
        let ready = match (&broadcast, &parts) {
            (Some(_), _) => cursor.is_some(),
            (None, Some(p)) => !p.is_empty(),
            (None, None) => true,
        };
        if !closed && wanted && room_for > 0 && now >= next_poll && ready {
            let have_bytes = core.state.lock().bytes;
            let max_bytes = PREFETCH_BYTES.saturating_sub(have_bytes).max(1);
            let got = match (&broadcast, &parts) {
                (Some(_), _) => {
                    backend
                        .read(id, cursor.unwrap_or(0), room_for, max_bytes)
                        .await
                }
                (None, Some(p)) => {
                    backend
                        .lease(
                            id,
                            Parts::Held(p),
                            room_for,
                            max_bytes,
                            VISIBILITY,
                            &core.token,
                        )
                        .await
                }
                (None, None) => {
                    backend
                        .lease(id, Parts::All, room_for, max_bytes, VISIBILITY, &core.token)
                        .await
                }
            };
            match got {
                Ok(rows) if rows.is_empty() => {
                    next_poll = Instant::now() + poll;
                    poll = (poll * 2).min(POLL_MAX);
                }
                Ok(rows) => {
                    poll = POLL_MIN;
                    next_poll = Instant::now();
                    let mut state = core.state.lock();
                    let epoch = state.epoch;
                    // Rows leased for partitions it no longer holds go back.
                    let held: Option<HashSet<u32>> =
                        keyed.then(|| state.parts.iter().map(|(p, _)| *p).collect());
                    for row in rows {
                        if broadcast.is_some() {
                            state.cursor = Some(state.cursor.unwrap_or(0).max(row.seq));
                            state.reading.insert(row.seq, false);
                        }
                        let attempt = row.event.as_ref().map_or(1, |e| e.attempt);
                        if held.as_ref().is_some_and(|h| !h.contains(&row.part)) {
                            state.releases.push((row.seq, attempt));
                            continue;
                        }
                        state.leased.insert(
                            row.seq,
                            Lease {
                                attempt,
                                part: row.part,
                            },
                        );
                        match row.event {
                            Some(event) => {
                                state.bytes += row.size;
                                state.items.push_back(Queued {
                                    event,
                                    size: row.size,
                                    row: Some(row.seq),
                                    hop: Default::default(),
                                    epoch,
                                    _hold: Hold::None,
                                    _mark: None,
                                });
                            }
                            None => {
                                // Unreadable: dropped.
                                state.leased.remove(&row.seq);
                                if broadcast.is_some() {
                                    state.reading.insert(row.seq, true);
                                } else {
                                    state.acks.push(row.seq);
                                }
                                core.counters.dropped_disk_error.fetch_add(1, Relaxed);
                            }
                        }
                    }
                    drop(state);
                    core.counters.refilled.fetch_add(1, Relaxed);
                    core.pushed.notify_waiters();
                    busy = true;
                }
                Err(err) => {
                    if errors.allow() {
                        log::warn!("{tag} couldn't take events from its shared queue: {err}");
                    }
                    next_poll = Instant::now() + RETRY;
                }
            }
        }

        // Leases kept while held.
        if now >= next_extend && broadcast.is_none() {
            next_extend = now + EXTEND_EVERY;
            let held: Vec<i64> = core.state.lock().leased.keys().copied().collect();
            if !held.is_empty()
                && let Err(err) = backend.extend(id, &held, &core.token, VISIBILITY).await
                && errors.allow()
            {
                log::warn!("{tag} couldn't keep its events leased: {err}");
            }
        }

        // The depth, for back-pressure and status.
        let blocked = core.state.lock().blocked > 0;
        if now >= next_depth && !closed {
            next_depth = now + if blocked { DEPTH_BLOCKED } else { DEPTH_EVERY };
            let every = if blocked { DEPTH_BLOCKED } else { DEPTH_EVERY };
            match backend.shared_depth(id, every).await {
                Ok(depth) => {
                    let mut state = core.state.lock();
                    state.depth = depth;
                    state.depth_known = true;
                    drop(state);
                    core.room.notify_waiters();
                }
                Err(err) => {
                    if errors.allow() {
                        log::debug!("{tag} couldn't count its shared queue: {err}");
                    }
                }
            }
        }

        if closed {
            let since = *closing_since.get_or_insert(now);
            let left = {
                let s = core.state.lock();
                !s.pending.is_empty()
                    || s.writing > 0
                    || !s.acks.is_empty()
                    || !s.releases.is_empty()
            };
            if left && since.elapsed() < FINISH_WAIT {
                continue;
            }
            // What it still holds goes back; the rest of the pending is lost.
            let (held, delete, lost) = {
                let mut state = core.state.lock();
                // Handed out and never finished with (the deliverer gives
                // them back first, normally): at the attempt they were
                // leased at.
                let held: Vec<(i64, u32)> = if broadcast.is_some() {
                    state.leased.clear();
                    vec![]
                } else {
                    state
                        .leased
                        .drain()
                        .map(|(seq, l)| (seq, l.attempt))
                        .collect()
                };
                state.items.clear();
                let lost: Vec<u64> = state.pending.drain(..).map(|p| p.ticket).collect();
                (held, state.delete_on_close, lost)
            };
            if !held.is_empty() {
                let _ = backend.release(id, &held, &core.token).await;
            }
            backend.close_pull(id).await;
            if delete && let Err(err) = backend.drop_pull(&[id]).await {
                log::warn!("{tag} couldn't drop its shared queue: {err}");
            }
            if !lost.is_empty() {
                let mut state = core.state.lock();
                let last = lost.iter().copied().max().unwrap_or(0);
                state.failed.extend(lost);
                drop(state);
                core.committed.send_replace(last);
            }
            return;
        }

        if busy {
            continue;
        }
        let mut deadline = next_extend.min(next_depth);
        if wanted && room_for > 0 {
            deadline = deadline.min(next_poll);
        }
        if nudge_owed && let Some(t) = last_nudge {
            deadline = deadline.min(t + NUDGE_EVERY);
        }
        tokio::select! {
            _ = &mut work => {}
            _ = tokio::time::sleep_until(deadline.into()) => {}
        }
    }
}

/// The store can't take pull queues: every push fails.
fn fail_all(core: &PullCore) {
    let mut state = core.state.lock();
    state.closed = true;
    let tickets: Vec<u64> = state.pending.drain(..).map(|p| p.ticket).collect();
    let last = tickets.iter().copied().max().unwrap_or(0);
    state.failed.extend(tickets);
    drop(state);
    core.committed.send_replace(last);
    core.pushed.notify_waiters();
    core.room.notify_waiters();
}

/// A pull queue store in memory, for tests.
#[cfg(test)]
pub(crate) mod memory {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(Clone)]
    struct MemRow {
        size: usize,
        header: Vec<u8>,
        event: Vec<u8>,
        attempt: u32,
        visible: Instant,
        token: Option<String>,
        part: u32,
    }

    #[derive(Default)]
    pub(crate) struct MemPull {
        queues: Mutex<Vec<PullQueue>>,
        rows: Mutex<BTreeMap<(i64, i64), MemRow>>,
        seq: Mutex<i64>,
        fences: Mutex<HashMap<(i64, u32), i64>>,
        readers: Mutex<BTreeMap<(i64, String), (i64, Instant)>>,
    }

    impl MemPull {
        pub(crate) fn rows(&self, queue: PullPlace) -> usize {
            self.rows
                .lock()
                .keys()
                .filter(|(q, _)| *q == queue.id)
                .count()
        }
    }

    #[async_trait]
    impl PullBackend for MemPull {
        async fn open_pull(
            &self,
            scene: &str,
            node: &str,
            _mode: &PullMode,
        ) -> Result<PullPlace, StoreError> {
            let mut queues = self.queues.lock();
            if let Some(q) = queues.iter().find(|q| q.scene == scene && q.node == node) {
                return Ok(q.place);
            }
            let place = PullPlace {
                id: queues.len() as i64 + 1,
                per_queue: true,
            };
            queues.push(PullQueue {
                place,
                scene: scene.into(),
                node: node.into(),
            });
            Ok(place)
        }
        async fn append(&self, queue: PullPlace, rows: Vec<NewRow>) -> Result<(), StoreError> {
            let mut all = self.rows.lock();
            let mut seq = self.seq.lock();
            for r in rows {
                *seq += 1;
                all.insert(
                    (queue.id, *seq),
                    MemRow {
                        size: r.size,
                        header: r.header,
                        event: r.event,
                        attempt: r.attempt,
                        visible: Instant::now(),
                        token: None,
                        part: r.part,
                    },
                );
            }
            Ok(())
        }
        async fn lease(
            &self,
            queue: PullPlace,
            parts: Parts<'_>,
            max: usize,
            max_bytes: usize,
            visibility: Duration,
            token: &str,
        ) -> Result<Vec<Leased>, StoreError> {
            let now = Instant::now();
            let allowed: Option<HashSet<u32>> = match parts {
                Parts::All => None,
                Parts::Held(held) => {
                    let fences = self.fences.lock();
                    Some(
                        held.iter()
                            .filter(|(p, e)| fences.get(&(queue.id, *p)) == Some(e))
                            .map(|(p, _)| *p)
                            .collect(),
                    )
                }
            };
            let mut all = self.rows.lock();
            let mut out = vec![];
            let mut bytes = 0;
            for ((q, seq), row) in all.iter_mut() {
                if *q != queue.id || row.visible > now {
                    continue;
                }
                if allowed.as_ref().is_some_and(|a| !a.contains(&row.part)) {
                    continue;
                }
                if out.len() >= max || (!out.is_empty() && bytes + row.size > max_bytes) {
                    break;
                }
                if row.token.is_some() {
                    row.attempt += 1;
                }
                row.token = Some(token.into());
                row.visible = now + visibility;
                bytes += row.size;
                let mut event = super::super::codec::decode(&row.header, row.event.clone());
                if let Some(e) = &mut event {
                    e.attempt = row.attempt;
                }
                out.push(Leased {
                    seq: *seq,
                    size: row.size,
                    part: row.part,
                    event,
                });
            }
            Ok(out)
        }
        async fn claim_parts(
            &self,
            queue: PullPlace,
            held: &[(u32, i64)],
        ) -> Result<Vec<u32>, StoreError> {
            let mut fences = self.fences.lock();
            let mut refused = vec![];
            for (p, e) in held {
                let f = fences.entry((queue.id, *p)).or_insert(*e);
                if *f > *e {
                    refused.push(*p);
                } else {
                    *f = *e;
                }
            }
            Ok(refused)
        }
        async fn open_reader(&self, queue: PullPlace, reader: &str) -> Result<i64, StoreError> {
            let newest = self
                .rows
                .lock()
                .keys()
                .filter(|(q, _)| *q == queue.id)
                .map(|(_, s)| *s)
                .max()
                .unwrap_or(0);
            Ok(self
                .readers
                .lock()
                .entry((queue.id, reader.to_string()))
                .or_insert((newest, Instant::now()))
                .0)
        }
        async fn read(
            &self,
            queue: PullPlace,
            after: i64,
            max: usize,
            max_bytes: usize,
        ) -> Result<Vec<Leased>, StoreError> {
            let all = self.rows.lock();
            let mut out = vec![];
            let mut bytes = 0;
            for ((_, seq), row) in all.range((queue.id, after + 1)..=(queue.id, i64::MAX)) {
                if out.len() >= max || (!out.is_empty() && bytes + row.size > max_bytes) {
                    break;
                }
                bytes += row.size;
                let mut event = super::super::codec::decode(&row.header, row.event.clone());
                if let Some(e) = &mut event {
                    e.attempt = row.attempt;
                }
                out.push(Leased {
                    seq: *seq,
                    size: row.size,
                    part: row.part,
                    event,
                });
            }
            Ok(out)
        }
        async fn confirm(
            &self,
            queue: PullPlace,
            reader: &str,
            seq: i64,
        ) -> Result<(), StoreError> {
            let mut readers = self.readers.lock();
            let r = readers
                .entry((queue.id, reader.to_string()))
                .or_insert((seq, Instant::now()));
            *r = (r.0.max(seq), Instant::now());
            Ok(())
        }
        async fn trim(
            &self,
            queue: PullPlace,
            live: &[String],
            grace: Duration,
        ) -> Result<u64, StoreError> {
            let mut readers = self.readers.lock();
            if !live.is_empty() {
                readers.retain(|(q, r), (_, at)| {
                    *q != queue.id || live.contains(r) || at.elapsed() < grace
                });
            }
            let Some(min) = readers
                .iter()
                .filter(|((q, _), _)| *q == queue.id)
                .map(|(_, (s, _))| *s)
                .min()
            else {
                return Ok(0);
            };
            let mut all = self.rows.lock();
            let before = all.len();
            all.retain(|(q, s), _| *q != queue.id || *s > min);
            Ok((before - all.len()) as u64)
        }
        async fn extend(
            &self,
            queue: PullPlace,
            seqs: &[i64],
            token: &str,
            visibility: Duration,
        ) -> Result<(), StoreError> {
            let mut all = self.rows.lock();
            for s in seqs {
                if let Some(r) = all.get_mut(&(queue.id, *s))
                    && r.token.as_deref() == Some(token)
                {
                    r.visible = Instant::now() + visibility;
                }
            }
            Ok(())
        }
        async fn ack(&self, queue: PullPlace, seqs: &[i64], token: &str) -> Result<(), StoreError> {
            let mut all = self.rows.lock();
            for s in seqs {
                if all
                    .get(&(queue.id, *s))
                    .is_some_and(|r| r.token.as_deref() == Some(token))
                {
                    all.remove(&(queue.id, *s));
                }
            }
            Ok(())
        }
        async fn release(
            &self,
            queue: PullPlace,
            rows: &[(i64, u32)],
            token: &str,
        ) -> Result<(), StoreError> {
            let mut all = self.rows.lock();
            for (s, attempt) in rows {
                if let Some(r) = all.get_mut(&(queue.id, *s))
                    && r.token.as_deref() == Some(token)
                {
                    r.token = None;
                    r.attempt = *attempt;
                    r.visible = Instant::now();
                }
            }
            Ok(())
        }
        async fn depth(&self, queue: PullPlace) -> Result<(u64, u64), StoreError> {
            let all = self.rows.lock();
            let (n, b) = all
                .iter()
                .filter(|((q, _), _)| *q == queue.id)
                .fold((0, 0), |(n, b), (_, r)| (n + 1, b + r.size as u64));
            Ok((n, b))
        }
        async fn purge(&self, queue: PullPlace) -> Result<u64, StoreError> {
            let mut all = self.rows.lock();
            let before = all.len();
            all.retain(|(q, _), _| *q != queue.id);
            Ok((before - all.len()) as u64)
        }
        async fn pull_queues(&self) -> Result<Vec<PullQueue>, StoreError> {
            Ok(self.queues.lock().clone())
        }
        async fn drop_pull(&self, queues: &[PullPlace]) -> Result<u64, StoreError> {
            let ids: Vec<i64> = queues.iter().map(|q| q.id).collect();
            let mut all = self.rows.lock();
            let before = all.len();
            all.retain(|(q, _), _| !ids.contains(q));
            self.queues.lock().retain(|q| !ids.contains(&q.place.id));
            self.fences.lock().retain(|(q, _), _| !ids.contains(q));
            self.readers.lock().retain(|(q, _), _| !ids.contains(q));
            Ok((before - all.len()) as u64)
        }
    }
}

/// What every pull store does, on two instances' backends of one store
/// (the database backends' tests run it, every layout).
#[cfg(test)]
/// `exact`: the store keeps each lease's visibility, row sizes and attempts
/// as given (the databases); a broker has one visibility per queue, counts
/// a message's own bytes, and a released row's attempt is its delivery
/// count.
pub(crate) async fn check_pull(a: &dyn PullBackend, b: &dyn PullBackend, exact: bool) {
    fn row(n: u32) -> NewRow {
        part_row(n, 0)
    }
    fn part_row(n: u32, part: u32) -> NewRow {
        let event = DataEvent {
            body: n.to_string().into_bytes().into(),
            attempt: 1,
            ..Default::default()
        };
        NewRow {
            enqueue_time: 0,
            size: 10,
            header: super::codec::encode_header(&event),
            event: event.body.to_vec(),
            attempt: 1,
            part,
        }
    }
    fn bodies(rows: &[Leased]) -> Vec<String> {
        rows.iter()
            .map(|r| String::from_utf8(r.event.as_ref().unwrap().body.to_vec()).unwrap())
            .collect()
    }
    let long = Duration::from_secs(60);
    // A lease of `want` rows: at once from a database; a broker shares rows
    // with a new member a little later (a share group's first heartbeat), so
    // asked again until they come.
    #[allow(
        clippy::too_many_arguments,
        reason = "a test helper: a lease's arguments and what it waits for"
    )]
    async fn take(
        s: &dyn PullBackend,
        q: PullPlace,
        parts: Parts<'_>,
        max: usize,
        max_bytes: usize,
        token: &str,
        want: usize,
        exact: bool,
    ) -> Vec<Leased> {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let mut got = vec![];
        loop {
            let more = s
                .lease(
                    q,
                    parts,
                    max - got.len(),
                    max_bytes,
                    Duration::from_secs(60),
                    token,
                )
                .await
                .unwrap();
            got.extend(more);
            if exact || got.len() >= want || std::time::Instant::now() >= deadline {
                return got;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    // A queue's depth, once it reads `want`: at once from a database; a
    // broker moves a share group's start a moment after an ack.
    async fn depth_of(s: &dyn PullBackend, q: PullPlace, want: u64, exact: bool) -> u64 {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            let rows = s.depth(q).await.unwrap().0;
            if exact || rows == want || std::time::Instant::now() >= deadline {
                return rows;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    let q = a
        .open_pull("scene", "node", &PullMode::Shared)
        .await
        .unwrap();
    assert_eq!(
        b.open_pull("scene", "node", &PullMode::Shared)
            .await
            .unwrap(),
        q
    );
    let other = a
        .open_pull("scene", "other", &PullMode::Shared)
        .await
        .unwrap();
    assert_ne!(other, q);
    a.append(q, (1..=6).map(row).collect()).await.unwrap();
    b.append(q, vec![row(7)]).await.unwrap();
    if exact {
        assert_eq!(a.depth(q).await.unwrap(), (7, 70));
        // Counted by one of them per interval, the other reading that.
        let hour = Duration::from_secs(3600);
        assert_eq!(
            a.shared_depth(q, hour).await.unwrap(),
            (7, 70),
            "first count"
        );
        b.append(q, vec![row(8)]).await.unwrap();
        let shared = b.shared_depth(q, hour).await.unwrap();
        assert!(
            shared == (7, 70) || shared == (8, 80),
            "a database store keeps the count ({shared:?}); the default counts"
        );
        assert_eq!(
            b.shared_depth(q, Duration::ZERO).await.unwrap(),
            (8, 80),
            "counted again once it's older than asked"
        );
        // Back to 7 rows: the 8th leased and acked under its own token.
        let eighth = b
            .lease(q, Parts::All, 100, 1 << 20, long, "t8")
            .await
            .unwrap();
        let last = eighth.iter().map(|r| r.seq).max().unwrap();
        b.release(
            q,
            &eighth
                .iter()
                .filter(|r| r.seq != last)
                .map(|r| (r.seq, 1))
                .collect::<Vec<_>>(),
            "t8",
        )
        .await
        .unwrap();
        b.ack(q, &[last], "t8").await.unwrap();
    } else {
        assert_eq!(a.depth(q).await.unwrap().0, 7);
    }
    assert_eq!(b.depth(other).await.unwrap(), (0, 0));

    // Oldest first; what one holds, the other doesn't get.
    let first = take(a, q, Parts::All, 3, 1 << 20, "ta", 3, exact).await;
    assert_eq!(bodies(&first), ["1", "2", "3"]);
    let second = if exact {
        b.lease(q, Parts::All, 10, 25, long, "tb").await.unwrap()
    } else {
        take(b, q, Parts::All, 2, 1 << 20, "tb", 2, exact).await
    };
    assert_eq!(bodies(&second), ["4", "5"], "within the bytes asked for");
    let rest = take(b, q, Parts::All, 10, 1, "tb", 1, exact).await;
    assert_eq!(bodies(&rest), ["6"], "at least one");
    assert_eq!(
        take(a, q, Parts::All, 10, 1 << 20, "ta", 1, exact)
            .await
            .len(),
        1
    );

    // Acks and releases only under the token that holds them.
    let s1 = first[0].seq;
    b.ack(q, &[s1], "tb").await.unwrap();
    assert_eq!(
        a.depth(q).await.unwrap().0,
        7,
        "another token's ack does nothing"
    );
    a.ack(q, &[s1], "ta").await.unwrap();
    assert_eq!(depth_of(a, q, 6, exact).await, 6);
    a.release(q, &[(first[1].seq, 4)], "ta").await.unwrap();
    let again = take(b, q, Parts::All, 10, 1 << 20, "tb", 1, exact).await;
    assert_eq!(bodies(&again), ["2"]);
    assert_eq!(
        again[0].event.as_ref().unwrap().attempt,
        if exact { 4 } else { 2 },
        "released at its attempt (a broker: its delivery count)"
    );

    // A lease that runs out: anyone's, one attempt further; a kept one isn't.
    let short = Duration::from_millis(300);
    if exact {
        a.extend(q, &[first[2].seq], "ta", short).await.unwrap();
        b.extend(q, &[second[0].seq], "tb", Duration::from_secs(60))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        let expired = b
            .lease(q, Parts::All, 10, 1 << 20, long, "tb2")
            .await
            .unwrap();
        assert_eq!(bodies(&expired), ["3"]);
        assert_eq!(expired[0].event.as_ref().unwrap().attempt, 2);
        a.ack(q, &[first[2].seq], "ta").await.unwrap();
        assert_eq!(
            a.depth(q).await.unwrap().0,
            6,
            "the stale holder's ack does nothing"
        );
    }

    // Listing, purge, drop.
    let listed = a.pull_queues().await.unwrap();
    assert!(listed.iter().any(|l| l.place == q && l.node == "node"));
    assert_eq!(b.purge(q).await.unwrap(), 6);
    assert_eq!(a.depth(q).await.unwrap(), (0, 0));
    a.append(other, vec![row(1)]).await.unwrap();
    assert_eq!(a.drop_pull(&[other]).await.unwrap(), 1);
    assert!(
        !a.pull_queues()
            .await
            .unwrap()
            .iter()
            .any(|l| l.place == other)
    );
    // Made again on the next open.
    let reopened = b
        .open_pull("scene", "other", &PullMode::Shared)
        .await
        .unwrap();
    b.append(reopened, vec![row(2)]).await.unwrap();
    assert_eq!(b.depth(reopened).await.unwrap().0, 1);

    // Keyed: each holder leases only its partitions, at their epochs.
    let k = a
        .open_pull("scene", "keyed", &PullMode::Keyed { partitions: 4 })
        .await
        .unwrap();
    a.append(k, (0..8).map(|n| part_row(n, n % 4)).collect())
        .await
        .unwrap();
    assert!(
        a.claim_parts(k, &[(0, 1), (1, 1)])
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        b.claim_parts(k, &[(2, 1), (3, 1)])
            .await
            .unwrap()
            .is_empty()
    );
    let mine = take(
        a,
        k,
        Parts::Held(&[(0, 1), (1, 1)]),
        10,
        1 << 20,
        "ka",
        4,
        exact,
    )
    .await;
    assert_eq!(bodies(&mine), ["0", "1", "4", "5"]);
    assert!(mine.iter().all(|l| l.part < 2));
    // Partition 3 moves to `a` at a higher epoch: `b` gets none of it, and
    // can't take it back at its old one.
    assert!(a.claim_parts(k, &[(3, 2)]).await.unwrap().is_empty());
    assert_eq!(b.claim_parts(k, &[(3, 1)]).await.unwrap(), [3]);
    let theirs = take(
        b,
        k,
        Parts::Held(&[(2, 1), (3, 1)]),
        10,
        1 << 20,
        "kb",
        2,
        exact,
    )
    .await;
    assert_eq!(bodies(&theirs), ["2", "6"]);
    let moved = take(a, k, Parts::Held(&[(3, 2)]), 10, 1 << 20, "ka", 2, exact).await;
    assert_eq!(bodies(&moved), ["3", "7"]);

    // Broadcast: every reader reads every row from where it started; rows
    // go once every live reader has read them.
    let bq = a
        .open_pull(
            "scene",
            "broadcast",
            &PullMode::Broadcast {
                reader: "ra".into(),
            },
        )
        .await
        .unwrap();
    a.append(bq, (1..=2).map(row).collect()).await.unwrap();
    let ra = a.open_reader(bq, "ra").await.unwrap();
    assert!(
        a.read(bq, ra, 10, 1 << 20).await.unwrap().is_empty(),
        "from the newest on"
    );
    b.append(bq, (3..=4).map(row).collect()).await.unwrap();
    let read = a.read(bq, ra, 10, 1 << 20).await.unwrap();
    assert_eq!(bodies(&read), ["3", "4"]);
    let rb = b.open_reader(bq, "rb").await.unwrap();
    assert_eq!(rb, read[1].seq);
    assert_eq!(
        a.open_reader(bq, "ra").await.unwrap(),
        ra,
        "a reader keeps its place"
    );
    b.append(bq, vec![row(5)]).await.unwrap();
    assert_eq!(bodies(&b.read(bq, rb, 10, 1 << 20).await.unwrap()), ["5"]);
    assert_eq!(bodies(&a.read(bq, read[0].seq, 1, 1).await.unwrap()), ["4"]);
    a.confirm(bq, "ra", read[0].seq).await.unwrap();
    a.confirm(bq, "ra", ra).await.unwrap();
    assert_eq!(
        a.trim(bq, &[], Duration::ZERO).await.unwrap(),
        3,
        "1-3: read by both"
    );
    assert_eq!(a.depth(bq).await.unwrap().0, 2);
    assert_eq!(
        b.trim(bq, &["rb".into()], Duration::from_secs(60))
            .await
            .unwrap(),
        0,
        "`ra` isn't live, but read lately: kept"
    );
    assert_eq!(
        b.trim(bq, &["rb".into()], Duration::ZERO).await.unwrap(),
        1,
        "`ra` gone: 4, read by `rb`"
    );
    assert_eq!(a.depth(bq).await.unwrap().0, 1);
    assert_eq!(a.drop_pull(&[k, bq]).await.unwrap(), 9);

    // Clean-up: the rest of what the check made goes, each holder's readers
    // closed first (a broker's group with members left can't be deleted).
    for queue in [q, reopened] {
        b.close_pull(queue).await;
    }
    a.drop_pull(&[q, reopened]).await.unwrap();
    assert!(a.pull_queues().await.unwrap().is_empty(), "nothing left");
}

#[cfg(test)]
mod tests {
    use super::memory::MemPull;
    use super::*;

    #[tokio::test]
    async fn the_memory_store_does_what_stores_do() {
        let m = MemPull::default();
        check_pull(&m, &m, true).await;
    }

    use super::super::store::{Durability, Fence, LiveQueues, Opened, QueueBackend, QueueId};
    use super::super::{Budget, NodeQueue, Pushed, QueueSettings};

    /// A queue store holding nothing but pull queues, in memory; with a
    /// limit on events, as a broker has.
    #[cfg_attr(
        not(any(feature = "nats", feature = "kafka")),
        allow(dead_code, reason = "the limit is checked in broker builds")
    )]
    struct MemQueues(Arc<MemPull>, Option<usize>);

    #[async_trait]
    impl QueueBackend for MemQueues {
        fn name(&self) -> &str {
            "mem"
        }
        fn max_event_bytes(&self) -> Option<usize> {
            self.1
        }
        fn pull(&self) -> Option<&dyn PullBackend> {
            Some(&*self.0)
        }
        async fn init(&self) -> Result<(), StoreError> {
            Ok(())
        }
        async fn collect_garbage(&self, _: &LiveQueues) {}
        async fn prepare_scene(
            &self,
            _: &str,
            _: &HashSet<String>,
            _: Fence,
        ) -> Result<(), StoreError> {
            Ok(())
        }
        async fn open(&self, _: &QueueId, _: Durability, _: bool) -> Result<Opened, StoreError> {
            Err(StoreError::other("pull queues only"))
        }
        async fn drop_stored(&self, _: &str, _: Option<&str>, _: Fence) -> Result<u64, StoreError> {
            Ok(0)
        }
        async fn scene_stopped(&self, _: &str) {}
        async fn remove_scene(&self, _: &str) {}
        async fn has_room(&self, _: &str, _: u64) -> Result<(), String> {
            Ok(())
        }
    }

    fn settings(capacity: usize, when_full: WhenFull) -> QueueSettings {
        QueueSettings {
            capacity,
            max_bytes: 1 << 20,
            when_full,
            block_timeout: Duration::from_millis(300),
            max_evictions: None,
            blob_over: None,
        }
    }

    /// The node's queue on one instance.
    fn instance(store: &Arc<MemPull>, capacity: usize, when_full: WhenFull) -> Arc<NodeQueue> {
        NodeQueue::new_shared(
            settings(capacity, when_full),
            Budget::new(1 << 20),
            PullSettings {
                store: Arc::new(MemQueues(store.clone(), None)),
                scene: "s".into(),
                node: "n".into(),
                mode: PullMode::Shared,
            },
        )
    }

    /// An event too large for its store is dropped at push, the others
    /// queued as ever (nothing is written that the store would refuse).
    #[cfg(any(feature = "nats", feature = "kafka"))]
    #[tokio::test]
    async fn events_too_large_for_the_store_are_dropped_at_push() {
        use super::super::DropReason;
        let store = Arc::new(MemPull::default());
        let small = event(1);
        let limit = super::super::broker::stored_len(&small) + 10;
        let q = NodeQueue::new_shared(
            settings(100, WhenFull::Block),
            Budget::new(1 << 20),
            PullSettings {
                store: Arc::new(MemQueues(store.clone(), Some(limit))),
                scene: "s".into(),
                node: "n".into(),
                mode: PullMode::Shared,
            },
        );
        let big = DataEvent {
            body: vec![b'x'; 64].into(),
            attempt: 1,
            ..Default::default()
        };
        let (pushed, ticket) = q.push_tracked(big, 64).await;
        assert_eq!(
            (pushed, ticket),
            (Pushed::Dropped(DropReason::TooLargeForStore), None)
        );
        let (pushed, ticket) = q.push_tracked(small, 1).await;
        assert_eq!(pushed, Pushed::Queued);
        assert!(q.committed(ticket.unwrap()).await);
        assert_eq!(body(&pop(&q).await), "1");
        assert_eq!(
            q.counters
                .dropped_oversized
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        q.finish(false).await;
    }

    fn event(n: u32) -> DataEvent {
        DataEvent {
            body: n.to_string().into_bytes().into(),
            attempt: 1,
            ..Default::default()
        }
    }

    fn body(q: &Queued) -> String {
        String::from_utf8(q.event.body.to_vec()).unwrap()
    }

    async fn pop(q: &NodeQueue) -> Queued {
        tokio::time::timeout(Duration::from_secs(5), q.pop())
            .await
            .expect("an event in time")
            .expect("open")
    }

    #[tokio::test]
    async fn replicas_share_what_any_instance_queues() {
        let store = Arc::new(MemPull::default());
        let writer = instance(&store, 100, WhenFull::Block);
        let a = instance(&store, 100, WhenFull::Block);
        for n in 1..=4 {
            let (pushed, ticket) = writer.push_tracked(event(n), 10).await;
            assert_eq!(pushed, Pushed::Queued);
            assert!(writer.committed(ticket.expect("a ticket")).await);
        }
        let got: Vec<String> = [pop(&a).await, pop(&a).await].iter().map(body).collect();
        assert_eq!(got, ["1", "2"], "oldest first");
        // `a` holds the rest it leased; given back when it stops.
        let third = pop(&a).await;
        let fourth = pop(&a).await;
        a.delivered(third);
        let mut back = fourth;
        back.event.attempt = 2;
        a.requeue(back);
        a.finish(false).await;
        let b = instance(&store, 100, WhenFull::Block);
        let mut rest: Vec<(String, u32)> = vec![];
        for _ in 0..3 {
            let q = pop(&b).await;
            rest.push((body(&q), q.event.attempt));
            b.delivered(q);
        }
        rest.sort();
        assert_eq!(
            rest,
            [("1".into(), 1), ("2".into(), 1), ("4".into(), 2)],
            "what `a` held, given back; the requeued one at its attempt"
        );
        b.finish(false).await;
        writer.finish(false).await;
        assert_eq!(
            store.rows(PullPlace {
                id: 1,
                per_queue: true
            }),
            0
        );
    }

    /// A replica idle long enough to poll seldom leases at once when
    /// another instance nudges it about rows it appended.
    #[tokio::test]
    async fn a_nudge_wakes_an_idle_replica() {
        let store = Arc::new(MemPull::default());
        let replica = NodeQueue::new_shared(
            settings(100, WhenFull::Block),
            Budget::new(1 << 20),
            PullSettings {
                store: Arc::new(MemQueues(store.clone(), None)),
                scene: "nudged-scene".into(),
                node: "n".into(),
                mode: PullMode::Shared,
            },
        );
        let waiting = {
            let replica = replica.clone();
            tokio::spawn(async move { replica.pop().await })
        };
        // Its polls back off: after 3 s the next is 2 s away (at 5.1 s).
        tokio::time::sleep(Duration::from_secs(3)).await;
        // Another instance's append: nothing local wakes it.
        let place = store
            .open_pull("nudged-scene", "n", &PullMode::Shared)
            .await
            .unwrap();
        let e = event(1);
        store
            .append(
                place,
                vec![NewRow {
                    enqueue_time: 0,
                    size: 1,
                    header: super::super::codec::encode_header(&e),
                    event: e.body.to_vec(),
                    attempt: 1,
                    part: 0,
                }],
            )
            .await
            .unwrap();
        nudged("nudged-scene", "n");
        let got = tokio::time::timeout(Duration::from_millis(500), waiting)
            .await
            .expect("leased at once, not at the next poll")
            .unwrap()
            .expect("open");
        assert_eq!(body(&got), "1");
        replica.delivered(got);
        replica.finish(false).await;
    }

    #[tokio::test]
    async fn a_full_queue_pushes_back() {
        let store = Arc::new(MemPull::default());
        let q = instance(&store, 2, WhenFull::DropNewest);
        for n in 1..=2 {
            let (pushed, ticket) = q.push_tracked(event(n), 10).await;
            assert_eq!(pushed, Pushed::Queued);
            assert!(q.committed(ticket.unwrap()).await);
        }
        assert_eq!(
            q.push(event(3), 10).await,
            Pushed::Dropped(super::super::DropReason::Full)
        );
        let blocking = instance(&store, 2, WhenFull::Block);
        // Its depth is counted first; then it waits, and gives up.
        assert_eq!(
            blocking.push(event(4), 10).await,
            Pushed::Dropped(super::super::DropReason::Timeout)
        );
        // Room again once one is delivered.
        let taken = pop(&q).await;
        q.delivered(taken);
        let (pushed, _) = blocking.push_tracked(event(5), 10).await;
        assert_eq!(pushed, Pushed::Queued);
        for queue in [q, blocking] {
            queue.finish(false).await;
        }
    }
}
