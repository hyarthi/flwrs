//! Scene tunnels at run time (`modules/tunnel.rs`): which tunnel sources are
//! subscribed to which broadcast id, the sink's publisher and the source's
//! relay.
//!
//! A running tunnel source has a **subscription queue** (its node queue,
//! configured like any, but never `block`), registered under its broadcast
//! id while the source runs. The sink's publisher takes each event off the
//! sink's own queue and pushes a copy into every subscription queue (a full
//! one drops it, by its policy), then counts it delivered: a slow subscriber
//! never holds the publishing scene back. A source's relay hands its queue's
//! events to the source's router, which routes them like a transform's
//! outputs: the trace goes on, the hop count too, a new event id per hop.
//!
//! With a log (`transport.type = "log"`) the sink's queue is drained into
//! the tunnel's log instead ([`log_publish`]), and a source has no
//! subscription queue: it reads the log from its position
//! ([`log_relay`]), confirmed in the store once routed.

use super::queue::{NodeQueue, Pushed, Queued};
use super::tunnel_log::Fence;
use super::tunnel_log::{TunnelLog, TunnelLogs, now_ms};
use crate::modules::hub::slots::SceneSlots;
use crate::modules::hub::wire::DataEvent;
use crate::modules::rate_limit::RateLimit;
use crate::modules::tunnel::{LogSettings, StartFrom};
use parking_lot::Mutex;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use utoipa::ToSchema;

/// Before a relay tries again an event its router couldn't store.
const RETRY_DELAY: Duration = Duration::from_secs(1);

/// The subscriptions of every running tunnel source, server-wide. Cheap to clone.
#[derive(Clone, Default)]
pub(crate) struct Tunnels {
    inner: Arc<Inner>,
}

#[derive(Default)]
struct Inner {
    subscribers: Mutex<HashMap<String, Vec<Subscriber>>>,
    next_id: AtomicU64,
}

#[derive(Clone)]
struct Subscriber {
    id: u64,
    /// The source: (scene id, node id).
    #[cfg_attr(
        not(feature = "cluster"),
        allow(dead_code, reason = "cluster mode's remote subscribers")
    )]
    key: SubscriberKey,
    queue: Arc<NodeQueue>,
}

/// A tunnel source: (scene id, node id).
pub(crate) type SubscriberKey = (String, String);

/// A source's subscription: it ends when this is dropped.
pub(crate) struct Subscription {
    tunnels: Tunnels,
    broadcast_id: String,
    id: u64,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let mut subscribers = self.tunnels.inner.subscribers.lock();
        if let Some(list) = subscribers.get_mut(&self.broadcast_id) {
            list.retain(|s| s.id != self.id);
            if list.is_empty() {
                subscribers.remove(&self.broadcast_id);
            }
        }
    }
}

impl Tunnels {
    /// Events published on `broadcast_id` go into `queue` (source `key`'s)
    /// from now on.
    pub(crate) fn subscribe(
        &self,
        broadcast_id: &str,
        key: SubscriberKey,
        queue: Arc<NodeQueue>,
    ) -> Subscription {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        self.inner
            .subscribers
            .lock()
            .entry(broadcast_id.to_string())
            .or_default()
            .push(Subscriber { id, key, queue });
        Subscription {
            tunnels: self.clone(),
            broadcast_id: broadcast_id.to_string(),
            id,
        }
    }

    fn subscribers(&self, broadcast_id: &str) -> Vec<Subscriber> {
        self.inner
            .subscribers
            .lock()
            .get(broadcast_id)
            .cloned()
            .unwrap_or_default()
    }

    /// The subscription queue of source `key` on `broadcast_id`, while it
    /// runs here.
    #[cfg_attr(
        not(feature = "cluster"),
        allow(dead_code, reason = "cluster mode's remote subscribers")
    )]
    pub(crate) fn local(&self, broadcast_id: &str, key: &SubscriberKey) -> Option<Arc<NodeQueue>> {
        self.inner
            .subscribers
            .lock()
            .get(broadcast_id)?
            .iter()
            .find(|s| &s.key == key)
            .map(|s| s.queue.clone())
    }

    /// Running sources subscribed to `broadcast_id`.
    pub(crate) fn count(&self, broadcast_id: &str) -> usize {
        self.inner
            .subscribers
            .lock()
            .get(broadcast_id)
            .map_or(0, Vec::len)
    }

    /// [`count`](Self::count) once it's `want`, or after a few seconds.
    #[cfg(test)]
    pub(crate) async fn count_eventually(&self, broadcast_id: &str, want: usize) -> usize {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let n = self.count(broadcast_id);
            if n == want || tokio::time::Instant::now() >= deadline {
                return n;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

/// What a tunnel node reports, for status.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub(crate) struct TunnelReport {
    pub broadcast_id: String,
    /// `push` or `log`.
    pub transport: String,
    /// Running tunnel sources subscribed now (a push sink's).
    pub subscribers: usize,
    /// Events handed to at least one subscriber, or appended to the log (a
    /// sink's).
    pub published: u64,
    /// Events dropped because no source was running (a push sink's).
    pub unsubscribed: u64,
    /// Log: the newest event's seq (a sink's: appended; a source's: seen).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_seq: Option<i64>,
    /// Log: the last event a source routed and confirmed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<i64>,
    /// Log: events a source never got, the log having dropped them first
    /// (retention).
    #[serde(default)]
    pub skipped: u64,
    /// A push sink in cluster mode: the subscribers it holds events for
    /// (those not running here), with what waits for each.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held: Vec<HeldSubscriber>,
}

/// A subscriber held for, as a sink's report shows it.
#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize, ToSchema)]
pub(crate) struct HeldSubscriber {
    pub scene_id: String,
    pub node_id: String,
    /// The instance it was last delivered to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    /// Events waiting for it.
    pub queued: u64,
    /// Events delivered to it (since the sink started).
    pub sent: u64,
}

/// What a planned tunnel node is.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TunnelPlan {
    pub broadcast_id: String,
    pub sink: bool,
    /// `Some`: the tunnel's transport is a log.
    pub log: Option<LogSettings>,
    /// A log source's start.
    pub start_from: StartFrom,
}

/// A running tunnel node's role and counters.
pub(crate) struct TunnelNode {
    pub plan: TunnelPlan,
    pub published: Arc<AtomicU64>,
    pub unsubscribed: Arc<AtomicU64>,
    pub last_seq: Arc<AtomicI64>,
    pub position: Arc<AtomicI64>,
    pub skipped: Arc<AtomicU64>,
    /// A push sink in cluster mode: its subscribers' queues.
    #[cfg(feature = "cluster")]
    pub outbound: Option<super::tunnel_remote::Outbound>,
}

impl TunnelNode {
    pub(crate) fn new(plan: &TunnelPlan) -> Self {
        Self {
            plan: plan.clone(),
            published: Arc::default(),
            unsubscribed: Arc::default(),
            last_seq: Arc::new(AtomicI64::new(-1)),
            position: Arc::new(AtomicI64::new(-1)),
            skipped: Arc::default(),
            #[cfg(feature = "cluster")]
            outbound: (plan.sink && plan.log.is_none() && crate::modules::cluster::enabled())
                .then(Default::default),
        }
    }

    /// Events held for subscribers elsewhere (cluster mode).
    pub(crate) fn held(&self) -> u64 {
        #[cfg(feature = "cluster")]
        if let Some(outbound) = &self.outbound {
            return outbound.pending();
        }
        0
    }

    pub(crate) fn sink(&self) -> bool {
        self.plan.sink
    }

    pub(crate) fn broadcast_id(&self) -> &str {
        &self.plan.broadcast_id
    }

    pub(crate) fn report(&self, tunnels: &Tunnels) -> TunnelReport {
        let known = |v: &AtomicI64| Some(v.load(Ordering::Relaxed)).filter(|v| *v >= 0);
        let log = self.plan.log.is_some();
        TunnelReport {
            broadcast_id: self.plan.broadcast_id.clone(),
            transport: if log { "log" } else { "push" }.to_string(),
            subscribers: if self.plan.sink && !log {
                tunnels.count(&self.plan.broadcast_id)
            } else {
                0
            },
            published: self.published.load(Ordering::Relaxed),
            unsubscribed: self.unsubscribed.load(Ordering::Relaxed),
            last_seq: if log { known(&self.last_seq) } else { None },
            position: if log && !self.plan.sink {
                known(&self.position)
            } else {
                None
            },
            skipped: self.skipped.load(Ordering::Relaxed),
            #[cfg(feature = "cluster")]
            held: self
                .outbound
                .as_ref()
                .map(|o| o.report())
                .unwrap_or_default(),
            #[cfg(not(feature = "cluster"))]
            held: vec![],
        }
    }
}

/// A tunnel sink's publisher: its queue's events to every subscriber.
pub(super) struct Publisher {
    pub tag: String,
    pub broadcast_id: String,
    pub queue: Arc<NodeQueue>,
    pub tunnels: Tunnels,
    pub published: Arc<AtomicU64>,
    pub unsubscribed: Arc<AtomicU64>,
    /// Cluster mode: subscribers not running here, each with its queue.
    #[cfg(feature = "cluster")]
    pub outbound: Option<super::tunnel_remote::Outbound>,
    pub stop: CancellationToken,
}

pub(super) async fn publish(p: Publisher) {
    #[cfg(feature = "cluster")]
    if let Some(outbound) = &p.outbound {
        tokio::select! {
            _ = p.stop.cancelled() => return,
            () = outbound.known() => {}
        }
    }
    loop {
        let item = tokio::select! {
            _ = p.stop.cancelled() => return,
            item = p.queue.pop() => item,
        };
        let Some(item) = item else {
            return; // closed
        };
        p.queue.set_in_flight(1);
        let mut subscribers: Vec<(Arc<NodeQueue>, bool)> = vec![];
        let local = p.tunnels.subscribers(&p.broadcast_id);
        #[cfg(feature = "cluster")]
        if let Some(outbound) = &p.outbound {
            // Those running here get it directly; the others (elsewhere,
            // or not running now) are held for them.
            for (key, queue) in outbound.queues() {
                if !local.iter().any(|s| s.key == key) {
                    subscribers.push((queue, true));
                }
            }
        }
        subscribers.extend(local.into_iter().map(|s| (s.queue, false)));
        if subscribers.is_empty() {
            p.unsubscribed.fetch_add(1, Ordering::Relaxed);
        } else {
            let mut tickets = vec![];
            for (queue, held) in subscribers {
                // Each subscriber's queue owns its event's blob (the sink's
                // own goes when it's delivered below).
                let event = match crate::modules::blobs::own_copy(&item.event).await {
                    Ok(mut event) => {
                        p.queue.hand_on(&mut event);
                        event
                    }
                    Err(e) => {
                        log::warn!(
                            "{} a blob event couldn't be copied for a subscriber, dropped: {e}",
                            p.tag
                        );
                        continue;
                    }
                };
                let (pushed, stored) = queue.push_stored(event, item.size).await;
                tickets.extend(stored);
                if let Pushed::Dropped(reason) = pushed {
                    if held {
                        log::debug!(
                            "{} a held subscriber's queue dropped an event: {reason:?}",
                            p.tag
                        );
                    } else {
                        log::debug!("{} a subscriber dropped an event: {reason:?}", p.tag);
                    }
                }
            }
            // Durable subscribers have it stored before the sink lets it go.
            for ticket in tickets {
                if !ticket.wait().await {
                    log::warn!("{} a durable subscriber couldn't store an event", p.tag);
                }
            }
            p.published.fetch_add(1, Ordering::Relaxed);
        }
        p.queue.delivered(item);
        p.queue.set_in_flight(0);
    }
}

/// An event a tunnel source's relay hands to its router; `done` says
/// whether it was routed (and stored where that's needed).
pub(super) struct Relayed {
    pub event: DataEvent,
    pub size: usize,
    pub done: oneshot::Sender<bool>,
}

/// A relay: hands a queue's events to a node's router, one at a time (a
/// tunnel source's subscription queue, a catch node's queue). It holds the
/// node's subscription (`guard`) while it runs, or while `pause` doesn't
/// say paused (a drain-move: no more events come in, what's queued still
/// goes on; given up, it subscribes again).
pub(super) struct Relay {
    pub guard: Box<dyn Send + Sync>,
    pub pause: Option<Pause>,
    pub queue: Arc<NodeQueue>,
    pub router: mpsc::Sender<Relayed>,
    pub stop: CancellationToken,
}

/// A tunnel source's subscription, paused and resumed.
pub(super) struct Pause {
    /// `true`: paused.
    pub paused: watch::Receiver<bool>,
    /// Subscribes again.
    pub subscribe: Box<dyn Fn() -> Box<dyn Send + Sync> + Send>,
}

pub(super) async fn relay(r: Relay) {
    let mut guard = Some(r.guard);
    let mut pause = r.pause;
    loop {
        let changed = async {
            match pause.as_mut() {
                Some(p) => p.paused.changed().await.is_ok(),
                None => std::future::pending().await,
            }
        };
        let item = tokio::select! {
            _ = r.stop.cancelled() => return,
            open = changed => {
                match pause.as_ref() {
                    Some(p) if open => {
                        let paused = *p.paused.borrow();
                        if paused {
                            guard = None;
                        } else if guard.is_none() {
                            guard = Some((p.subscribe)());
                        }
                    }
                    _ => pause = None, // its sender went: stays as it is
                }
                continue;
            }
            item = r.queue.pop() => item,
        };
        let Some(item) = item else {
            return; // closed
        };
        r.queue.set_in_flight(1);
        let (done, routed) = oneshot::channel();
        let relayed = Relayed {
            event: item.event.clone(),
            size: item.size,
            done,
        };
        if r.router.send(relayed).await.is_err() {
            r.queue.requeue(item); // the router stopped: kept for later
            r.queue.set_in_flight(0);
            return;
        }
        match routed.await {
            Ok(true) => r.queue.delivered(item),
            Ok(false) => {
                r.queue.count_redelivered();
                r.queue.requeue(item);
                tokio::select! {
                    _ = r.stop.cancelled() => {
                        r.queue.set_in_flight(0);
                        return;
                    }
                    _ = tokio::time::sleep(RETRY_DELAY) => {}
                }
            }
            Err(_) => {
                r.queue.requeue(item);
                r.queue.set_in_flight(0);
                return;
            }
        }
        r.queue.set_in_flight(0);
    }
}

/// Before a log's appender or reader tries its store again.
const LOG_RETRY: Duration = Duration::from_secs(1);
/// A log reader with nothing to read looks again after this (appends on
/// this instance wake it sooner).
const LOG_POLL: Duration = Duration::from_millis(500);
/// How often a log's appender trims it to its retention.
const LOG_TRIM_EVERY: Duration = Duration::from_secs(30);
/// At most this many events per append, and per read.
const LOG_BATCH: usize = 256;
/// At most this many bytes per append, and per read.
const LOG_BATCH_BYTES: usize = 4 * 1024 * 1024;

/// Opens a tunnel's log, trying again until it opens or `stop`.
async fn open_log(
    tag: &str,
    logs: &TunnelLogs,
    store: Option<&str>,
    broadcast_id: &str,
    stop: &CancellationToken,
) -> Option<Arc<dyn TunnelLog>> {
    let warned = RateLimit::new(Duration::from_secs(60));
    loop {
        match logs.open(store, broadcast_id).await {
            Ok(log) => return Some(log),
            Err(err) => {
                if warned.allow() {
                    log::warn!("{tag} can't open the tunnel's log: {err}");
                }
            }
        }
        tokio::select! {
            _ = stop.cancelled() => return None,
            _ = tokio::time::sleep(LOG_RETRY) => {}
        }
    }
}

/// A tunnel sink appending to its log.
pub(super) struct LogPublisher {
    pub tag: String,
    pub broadcast_id: String,
    pub settings: LogSettings,
    pub queue: Arc<NodeQueue>,
    pub logs: TunnelLogs,
    /// The sink scene's lease epoch (cluster mode).
    pub fence: Fence,
    /// A sink on several hosts (a partitioned scene): the slots held here,
    /// each event appended under its own's epoch.
    pub slots: Option<SceneSlots>,
    pub published: Arc<AtomicU64>,
    pub last_seq: Arc<AtomicI64>,
    pub stop: CancellationToken,
}

/// How long events of slots that aren't held here (any more) wait for them
/// before they're given up: the slots' next host has their stored rows.
const UNHELD_FOR: Duration = Duration::from_secs(10);

const UNHELD_POLL: Duration = Duration::from_millis(100);

/// What of `batch` may be appended: its events in slots held here, those
/// slots with their epochs, and the rest.
type Held = (Vec<Queued>, Vec<(i32, i64)>, Vec<Queued>);

fn held_of(slots: &SceneSlots, batch: Vec<Queued>) -> Held {
    let held = slots.held();
    let mut under = std::collections::BTreeMap::new();
    let (ours, rest) = batch.into_iter().partition(|q| {
        let hash = q.event.metadata.as_ref().and_then(|m| m.partition_hash);
        let slot = held.slot_of(hash);
        let epoch = held.epoch(slot).and_then(|e| i64::try_from(e).ok());
        if let (Some(epoch), Ok(slot)) = (epoch, i32::try_from(slot)) {
            under.insert(slot, epoch);
        }
        epoch.is_some()
    });
    (ours, under.into_iter().collect(), rest)
}

pub(super) async fn log_publish(p: LogPublisher) {
    let store = p.logs.store_of(p.settings.store.as_deref()).to_string();
    let Some(log) = open_log(&p.tag, &p.logs, Some(&store), &p.broadcast_id, &p.stop).await else {
        return;
    };
    let warned = RateLimit::new(Duration::from_secs(60));
    // The writer epoch is claimed before the first append.
    // (Several hosts: each append raises its slots' epochs.)
    while p.slots.is_none() {
        match log.claim_writer(p.fence).await {
            Ok(()) => break,
            Err(err) => {
                if warned.allow() {
                    log::warn!("{} can't take the tunnel's log over: {err}", p.tag);
                }
            }
        }
        tokio::select! {
            _ = p.stop.cancelled() => return,
            _ = tokio::time::sleep(LOG_RETRY) => {}
        }
    }
    if let Ok(figures) = log.figures().await {
        p.last_seq.store(figures.last_seq, Ordering::Relaxed);
    }
    log::debug!(
        "{} appends to the tunnel's log in {}",
        p.tag,
        log.describe()
    );
    let mut trim_at = tokio::time::Instant::now();
    let mut unheld_since: Option<tokio::time::Instant> = None;
    loop {
        if tokio::time::Instant::now() >= trim_at {
            trim_at = tokio::time::Instant::now() + LOG_TRIM_EVERY;
            let before =
                now_ms() - i64::try_from(p.settings.retention.as_millis()).unwrap_or(i64::MAX);
            match log.trim(before, p.settings.max_bytes).await {
                Ok(0) => {}
                Ok(n) => log::debug!("{} dropped {n} old event(s) from its log", p.tag),
                Err(err) => log::warn!("{} couldn't trim its log: {err}", p.tag),
            }
        }
        let first = tokio::select! {
            _ = p.stop.cancelled() => return,
            _ = tokio::time::sleep_until(trim_at) => continue,
            item = p.queue.pop() => item,
        };
        let Some(first) = first else {
            return; // closed
        };
        // What else is there now, up to a batch.
        let mut batch: Vec<Queued> = vec![first];
        let mut bytes = batch[0].size;
        while batch.len() < LOG_BATCH && bytes < LOG_BATCH_BYTES {
            match tokio::time::timeout(Duration::ZERO, p.queue.pop()).await {
                Ok(Some(item)) => {
                    bytes += item.size;
                    batch.push(item);
                }
                _ => break,
            }
        }
        let mut under = vec![];
        if let Some(slots) = &p.slots {
            let (ours, epochs, rest) = held_of(slots, batch);
            (batch, under) = (ours, epochs);
            if rest.is_empty() {
                unheld_since = None;
            } else {
                let since = *unheld_since.get_or_insert_with(tokio::time::Instant::now);
                if since.elapsed() > UNHELD_FOR {
                    log::warn!(
                        "{} gave up {} event(s) of slots that went to another instance",
                        p.tag,
                        rest.len()
                    );
                    for item in rest {
                        p.queue.delivered(item);
                    }
                } else {
                    for item in rest.into_iter().rev() {
                        p.queue.requeue(item);
                    }
                }
            }
            if batch.is_empty() {
                p.queue.set_in_flight(0);
                tokio::select! {
                    _ = p.stop.cancelled() => return,
                    _ = tokio::time::sleep(UNHELD_POLL) => {}
                }
                continue;
            }
        }
        p.queue.set_in_flight(batch.len());
        // The log keeps its own copy of a blob event's blob (the queue's goes
        // when it's delivered): readers read it later, so it lives until the
        // blob store's TTL, not the log's retention.
        let mut events = Vec::with_capacity(batch.len());
        for q in &batch {
            match crate::modules::blobs::own_copy(&q.event).await {
                Ok(mut event) => {
                    p.queue.hand_on(&mut event);
                    events.push((event, q.size));
                }
                Err(e) => log::warn!(
                    "{} a blob event couldn't be copied into the log, dropped: {e}",
                    p.tag
                ),
            }
        }
        let mut steps: Vec<_> = batch
            .iter()
            .filter_map(|q| p.queue.step(&q.event, "append"))
            .collect();
        let appended = match &p.slots {
            Some(_) => log.append_slots(&events, now_ms(), &under).await,
            None => log.append(&events, now_ms(), p.fence).await,
        };
        if let Err(e) = &appended {
            for step in &mut steps {
                step.error = Some(e.to_string());
            }
        }
        drop(steps);
        match appended {
            Ok(last) => {
                p.last_seq.store(last, Ordering::Relaxed);
                p.published.fetch_add(batch.len() as u64, Ordering::Relaxed);
                p.logs.appended(&store, &p.broadcast_id);
                for item in batch {
                    p.queue.delivered(item);
                }
                p.queue.set_in_flight(0);
            }
            Err(err) => {
                if warned.allow() {
                    log::warn!(
                        "{} couldn't append to the tunnel's log (it tries again): {err}",
                        p.tag
                    );
                }
                // Back in front, in order.
                for item in batch.into_iter().rev() {
                    p.queue.requeue(item);
                }
                p.queue.set_in_flight(0);
                tokio::select! {
                    _ = p.stop.cancelled() => return,
                    _ = tokio::time::sleep(LOG_RETRY) => {}
                }
            }
        }
    }
}

/// A tunnel source reading its sink's log.
pub(super) struct LogRelay {
    pub tag: String,
    /// The reader's name in the log: `<scene id>/<node id>`.
    pub reader: String,
    pub broadcast_id: String,
    pub settings: LogSettings,
    pub start_from: StartFrom,
    pub logs: TunnelLogs,
    /// The source scene's lease epoch (cluster mode).
    pub fence: Fence,
    /// `true`: paused (a drain-move).
    pub paused: watch::Receiver<bool>,
    pub router: mpsc::Sender<Relayed>,
    pub position: Arc<AtomicI64>,
    pub last_seq: Arc<AtomicI64>,
    pub skipped: Arc<AtomicU64>,
    /// The source has no queue here: its events' spans are made as they're
    /// routed.
    pub tracer: Arc<crate::modules::telemetry::traces::NodeTracer>,
    pub stop: CancellationToken,
}

pub(super) async fn log_relay(mut r: LogRelay) {
    let store = r.logs.store_of(r.settings.store.as_deref()).to_string();
    let Some(log) = open_log(&r.tag, &r.logs, Some(&store), &r.broadcast_id, &r.stop).await else {
        return;
    };
    let mut appended = r.logs.watch(&store, &r.broadcast_id);
    let warned = RateLimit::new(Duration::from_secs(60));
    let mut position = loop {
        match log.open_reader(&r.reader, r.start_from, r.fence).await {
            Ok(p) => break p,
            Err(err) => {
                if warned.allow() {
                    log::warn!("{} can't take its place in the tunnel's log: {err}", r.tag);
                }
            }
        }
        tokio::select! {
            _ = r.stop.cancelled() => return,
            _ = tokio::time::sleep(LOG_RETRY) => {}
        }
    };
    r.position.store(position, Ordering::Relaxed);
    log::debug!(
        "{} reads the tunnel's log in {} after seq {position}",
        r.tag,
        log.describe()
    );
    loop {
        // Paused: nothing read until it goes on.
        while *r.paused.borrow_and_update() {
            tokio::select! {
                _ = r.stop.cancelled() => return,
                changed = r.paused.changed() => if changed.is_err() { break },
            }
        }
        appended.borrow_and_update();
        let read = match log.read(position, LOG_BATCH, LOG_BATCH_BYTES as u64).await {
            Ok(read) => read,
            Err(err) => {
                if warned.allow() {
                    log::warn!(
                        "{} can't read the tunnel's log (it tries again): {err}",
                        r.tag
                    );
                }
                tokio::select! {
                    _ = r.stop.cancelled() => return,
                    _ = tokio::time::sleep(LOG_RETRY) => {}
                }
                continue;
            }
        };
        r.last_seq.store(read.last_seq, Ordering::Relaxed);
        if read.skipped > 0 {
            r.skipped.fetch_add(read.skipped, Ordering::Relaxed);
            log::warn!(
                "{} missed {} event(s) of the tunnel's log: it dropped them (retention) before they were read",
                r.tag,
                read.skipped
            );
        }
        let before = position;
        match read.rows.first() {
            Some(row) => position = position.max(row.seq - 1),
            None => position = position.max(read.last_seq),
        }
        for row in read.rows {
            let Some(event) = row.event else {
                log::warn!(
                    "{} skipped an event of the log it couldn't read (seq {})",
                    r.tag,
                    row.seq
                );
                position = row.seq;
                continue;
            };
            loop {
                let (done, routed) = oneshot::channel();
                let relayed = Relayed {
                    event: event.clone(),
                    size: row.size,
                    done,
                };
                if r.router.send(relayed).await.is_err() {
                    return; // the router stopped; the position is where it was
                }
                match routed.await {
                    Ok(true) => {
                        if let Some(meta) = event.metadata.as_ref().filter(|m| m.sampled) {
                            r.tracer.finish(meta, 1, row.size, None);
                        }
                        break;
                    }
                    Ok(false) => {
                        tokio::select! {
                            _ = r.stop.cancelled() => return,
                            _ = tokio::time::sleep(RETRY_DELAY) => {}
                        }
                    }
                    Err(_) => return,
                }
            }
            position = row.seq;
        }
        if position != before {
            match log.confirm(&r.reader, position, r.fence).await {
                Ok(()) => r.position.store(position, Ordering::Relaxed),
                Err(err @ flwrs_core::store::StoreError::Fenced(_)) => {
                    log::warn!("{} stops reading the tunnel's log: {err}", r.tag);
                    r.stop.cancelled().await;
                    return;
                }
                Err(err) => {
                    // Saved with the next confirmation; a restart before
                    // then routes what came since the last one again (at
                    // least once).
                    if warned.allow() {
                        log::warn!(
                            "{} couldn't save its place in the tunnel's log: {err}",
                            r.tag
                        );
                    }
                }
            }
            continue; // there may be more
        }
        tokio::select! {
            _ = r.stop.cancelled() => return,
            _ = appended.changed() => {}
            _ = r.paused.changed() => {}
            _ = tokio::time::sleep(LOG_POLL) => {}
        }
    }
}
