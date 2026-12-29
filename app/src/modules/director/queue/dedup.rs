//! Dedup by an idempotency key (a node's `runtime.dedup`): an event whose key
//! the node was given within the window already doesn't go into its queue.
//!
//! The check is part of the queue's push, so it covers whatever puts events
//! there: routing, events forwarded from another host. A key counts as seen
//! once its event is in the queue, for a durable or shared queue once it's
//! committed: a push that failed forgets it, so the producer's retry goes
//! through. While an event with the same key is being pushed, the next one
//! waits for how that ends.
//!
//! Keys (the first 16 bytes of their SHA-256) are kept in memory, and with
//! `store` also in the node's queue store ([`DedupStore`]), written in
//! batches right after their events; a queue that starts reads them back.
//! Where several instances push for the node (a cool scene's, a spread
//! one's) the store is asked for every key this instance doesn't know.
//! Whatever goes wrong with a key or the store lets the event through.

use super::store::QueueBackend;
use crate::modules::hub::wire::DataEvent;
use crate::modules::node_config::DedupConfig;
use crate::modules::rate_limit::RateLimit;
use crate::modules::slots::KeySource;
use async_trait::async_trait;
use flwrs_core::store::StoreError;
use flwrs_plugin::schema::payload::PluginPayload;
use flwrs_types::value::Value;
use parking_lot::Mutex;
use prost::Message;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// A key as it's kept.
pub(crate) type KeyId = [u8; 16];

/// Keys written together: whatever came within this.
const WRITE_EVERY: Duration = Duration::from_millis(50);
/// Most keys per write.
const WRITE_BATCH: usize = 1000;
/// After a failed store call, how long keys are only looked up in memory.
const RETRY_AFTER: Duration = Duration::from_secs(5);
/// How often keys out of the window (or beyond `max_keys`) are deleted.
const TRIM_EVERY: Duration = Duration::from_secs(60);

/// Where a queue store keeps nodes' seen keys (times: ms since the epoch).
#[async_trait]
pub(crate) trait DedupStore: Send + Sync {
    /// The node's newest keys seen at `since` or later, oldest first.
    async fn load(
        &self,
        scene: &str,
        node: &str,
        since: i64,
        limit: usize,
    ) -> Result<Vec<(KeyId, i64)>, StoreError>;
    /// When a key was seen, if at `since` or later.
    async fn seen(
        &self,
        scene: &str,
        node: &str,
        key: &KeyId,
        since: i64,
    ) -> Result<Option<i64>, StoreError>;
    /// Records keys (each once in `keys`); a later time replaces an earlier.
    async fn mark(&self, scene: &str, node: &str, keys: &[(KeyId, i64)]) -> Result<(), StoreError>;
    /// Deletes keys seen before `before`, and all but about the newest `max`.
    async fn trim(
        &self,
        scene: &str,
        node: &str,
        before: i64,
        max: usize,
    ) -> Result<(), StoreError>;
    /// Deletes a node's keys (`None`: the whole scene's).
    async fn clear(&self, scene: &str, node: Option<&str>) -> Result<(), StoreError>;
    /// The (scene, node) pairs it keeps keys of.
    async fn nodes(&self) -> Result<Vec<(String, String)>, StoreError>;
}

/// A node's dedup, resolved.
#[derive(Clone)]
pub(crate) struct DedupSettings {
    /// What it was made from: a reload that doesn't change it keeps the keys.
    pub config: DedupConfig,
    pub key: Arc<KeySource>,
    pub window: Duration,
    pub max_keys: usize,
    /// The queue store keeping the keys too, by name.
    pub store: Option<Arc<dyn QueueBackend>>,
    pub scene: String,
    pub node: String,
    /// Other instances push for the node as well.
    pub shared: bool,
}

impl std::fmt::Debug for DedupSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "DedupSettings({:?})", self.config)
    }
}

struct Seen {
    time: i64,
    /// Its event is on its way into the queue.
    pushing: bool,
    /// Its event isn't committed yet.
    ticket: Option<u64>,
}

#[derive(Default)]
struct State {
    seen: HashMap<KeyId, Seen>,
    /// By time (entries whose key was forgotten or seen again are stale).
    order: VecDeque<(i64, KeyId)>,
    by_ticket: HashMap<u64, KeyId>,
    /// For the store, not written yet.
    unwritten: HashMap<KeyId, i64>,
}

impl State {
    fn drop_front(&mut self) -> bool {
        let Some((time, key)) = self.order.pop_front() else {
            return false;
        };
        if self
            .seen
            .get(&key)
            .is_some_and(|s| s.time == time && !s.pushing)
            && let Some(ticket) = self.seen.remove(&key).and_then(|s| s.ticket)
        {
            self.by_ticket.remove(&ticket);
        }
        true
    }

    fn expire(&mut self, before: i64) {
        while self.order.front().is_some_and(|(time, _)| *time < before) {
            self.drop_front();
        }
    }

    fn insert(&mut self, key: KeyId, time: i64, ticket: Option<u64>, max: usize) {
        self.seen.insert(
            key,
            Seen {
                time,
                pushing: false,
                ticket,
            },
        );
        self.order.push_back((time, key));
        while self.seen.len() > max && self.drop_front() {}
    }
}

/// What a check of an event's key says.
pub(super) enum Checked {
    /// Not seen (or it has no key): push it, then [`Claim::pushed`].
    New(Option<Claim>),
    /// Seen; the first event's ticket if it isn't committed yet.
    Duplicate(Option<u64>),
}

/// A key whose event is being pushed; dropped without [`Claim::pushed`], it
/// counts as not seen.
pub(super) struct Claim {
    dedup: Arc<Dedup>,
    key: KeyId,
    done: bool,
}

impl Claim {
    /// Its event is in the queue (`ticket`: once that's committed).
    pub(super) fn pushed(mut self, ticket: Option<u64>) {
        self.done = true;
        let d = &self.dedup;
        let time = now_ms();
        let max = d.settings.lock().max_keys;
        {
            let mut state = d.state.lock();
            state.insert(self.key, time, ticket, max);
            match ticket {
                Some(t) => {
                    state.by_ticket.insert(t, self.key);
                }
                None if d.stored() => {
                    state.unwritten.insert(self.key, time);
                }
                None => {}
            }
        }
        d.changed.notify_waiters();
        d.work.notify_one();
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if !self.done {
            self.dedup.state.lock().seen.remove(&self.key);
            self.dedup.changed.notify_waiters();
        }
    }
}

pub(crate) struct Dedup {
    settings: Mutex<DedupSettings>,
    state: Mutex<State>,
    /// A push with a key ended.
    changed: Notify,
    /// Keys to write.
    work: Notify,
    /// The stored keys were read (a lock: the first event does it).
    loaded: tokio::sync::Mutex<bool>,
    /// The store isn't asked before this.
    retry_at: Mutex<Option<Instant>>,
    warned: RateLimit,
    stop: CancellationToken,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Dedup {
    pub(super) fn new(settings: DedupSettings) -> Arc<Self> {
        let stored = settings.store.is_some();
        let dedup = Arc::new(Self {
            settings: Mutex::new(settings),
            state: Mutex::default(),
            changed: Notify::new(),
            work: Notify::new(),
            loaded: tokio::sync::Mutex::new(!stored),
            retry_at: Mutex::new(None),
            warned: RateLimit::new(Duration::from_secs(60)),
            stop: CancellationToken::new(),
            task: Mutex::new(None),
        });
        if stored {
            *dedup.task.lock() = Some(tokio::spawn(write(dedup.clone())));
        }
        dedup
    }

    /// Takes new settings over; `false` when they need a new one (another
    /// key or store).
    pub(super) fn reconfigure(&self, new: &DedupSettings) -> bool {
        let mut current = self.settings.lock();
        let name = |s: &DedupSettings| s.store.as_ref().map(|b| b.name().to_string());
        let same = current.config.same_key(&new.config)
            && name(&current) == name(new)
            && current.shared == new.shared;
        if same {
            *current = new.clone();
        }
        same
    }

    fn stored(&self) -> bool {
        self.settings.lock().store.is_some()
    }

    fn warn(&self, what: &str, err: &dyn std::fmt::Display) {
        *self.retry_at.lock() = Some(Instant::now() + RETRY_AFTER);
        if self.warned.allow() {
            let s = self.settings.lock();
            log::warn!(
                "[{}/{}] dedup: couldn't {what}, so duplicates may get through: {err}",
                s.scene,
                s.node
            );
        }
    }

    fn may_ask(&self) -> bool {
        self.retry_at.lock().is_none_or(|t| Instant::now() >= t)
    }

    /// Reads the stored keys once.
    async fn load(&self, settings: &DedupSettings) {
        let mut loaded = self.loaded.lock().await;
        if *loaded || !self.may_ask() {
            return;
        }
        let Some(store) = settings.store.as_ref().and_then(|b| b.dedup()) else {
            return;
        };
        let since = now_ms() - millis(settings.window);
        match store
            .load(&settings.scene, &settings.node, since, settings.max_keys)
            .await
        {
            Ok(keys) => {
                let mut state = self.state.lock();
                // Before those that came while the store couldn't be read.
                let later = std::mem::take(&mut state.order);
                for (key, time) in keys {
                    if !state.seen.contains_key(&key) {
                        state.insert(key, time, None, settings.max_keys);
                    }
                }
                state.order.extend(later);
                *loaded = true;
            }
            Err(e) => self.warn("read the keys seen", &e),
        }
    }

    pub(super) async fn check(self: &Arc<Self>, event: &DataEvent) -> Checked {
        let settings = self.settings.lock().clone();
        let key = match key_of(&settings.key, event).await {
            Ok(Some(key)) => key,
            Ok(None) => return Checked::New(None),
            Err(e) => {
                if self.warned.allow() {
                    log::warn!(
                        "[{}/{}] dedup: couldn't work out an event's key, so it isn't checked: {e}",
                        settings.scene,
                        settings.node
                    );
                }
                return Checked::New(None);
            }
        };
        self.load(&settings).await;
        let claim = loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let mut state = self.state.lock();
                state.expire(now_ms() - millis(settings.window));
                match state.seen.get(&key) {
                    Some(s) if s.pushing => {}
                    Some(s) => return Checked::Duplicate(s.ticket),
                    None => {
                        state.seen.insert(
                            key,
                            Seen {
                                time: 0,
                                pushing: true,
                                ticket: None,
                            },
                        );
                        break Claim {
                            dedup: self.clone(),
                            key,
                            done: false,
                        };
                    }
                }
            }
            changed.await;
        };
        if settings.shared
            && self.may_ask()
            && let Some(store) = settings.store.as_ref().and_then(|b| b.dedup())
        {
            let since = now_ms() - millis(settings.window);
            match store
                .seen(&settings.scene, &settings.node, &key, since)
                .await
            {
                // Dropping the claim forgets it here: the store knows it.
                Ok(Some(_)) => return Checked::Duplicate(None),
                Ok(None) => {}
                Err(e) => self.warn("look a key up", &e),
            }
        }
        Checked::New(Some(claim))
    }

    /// The event pushed with `ticket` was committed, or not: then its key is
    /// forgotten.
    pub(super) fn committed(&self, ticket: u64, ok: bool) {
        let mut state = self.state.lock();
        let Some(key) = state.by_ticket.remove(&ticket) else {
            return;
        };
        let Some(seen) = state
            .seen
            .get_mut(&key)
            .filter(|s| s.ticket == Some(ticket))
        else {
            return;
        };
        if ok {
            seen.ticket = None;
            let time = seen.time;
            if self.stored() {
                state.unwritten.insert(key, time);
                self.work.notify_one();
            }
        } else {
            state.seen.remove(&key);
        }
    }

    /// Forgets every key (a purge: the node starts over).
    pub(super) async fn clear(&self) {
        *self.state.lock() = State::default();
        self.changed.notify_waiters();
        let settings = self.settings.lock().clone();
        if let Some(store) = settings.store.as_ref().and_then(|b| b.dedup())
            && let Err(e) = store.clear(&settings.scene, Some(&settings.node)).await
        {
            self.warn("forget the keys seen", &e);
        }
    }

    /// Writes what's left and stops.
    pub(super) async fn finish(&self) {
        self.stop.cancel();
        let task = self.task.lock().take();
        if let Some(task) = task {
            let _ = task.await;
        }
    }

    /// Writes the keys waiting; `false` if the store refused (they wait on).
    async fn write_batch(&self) -> bool {
        let settings = self.settings.lock().clone();
        let Some(store) = settings.store.as_ref().and_then(|b| b.dedup()) else {
            return true;
        };
        loop {
            let batch: Vec<(KeyId, i64)> = {
                let state = self.state.lock();
                let next = state.unwritten.iter().take(WRITE_BATCH);
                next.map(|(k, t)| (*k, *t)).collect()
            };
            if batch.is_empty() {
                return true;
            }
            if let Err(e) = store.mark(&settings.scene, &settings.node, &batch).await {
                self.warn("write the keys seen", &e);
                let mut state = self.state.lock();
                // What memory has forgotten needn't be kept for the store.
                let State {
                    unwritten, seen, ..
                } = &mut *state;
                unwritten.retain(|k, _| seen.contains_key(k));
                return false;
            }
            let mut state = self.state.lock();
            for (key, time) in batch {
                if state.unwritten.get(&key) == Some(&time) {
                    state.unwritten.remove(&key);
                }
            }
        }
    }

    async fn trim(&self) {
        let settings = self.settings.lock().clone();
        if let Some(store) = settings.store.as_ref().and_then(|b| b.dedup())
            && let Err(e) = store
                .trim(
                    &settings.scene,
                    &settings.node,
                    now_ms() - millis(settings.window),
                    settings.max_keys,
                )
                .await
        {
            log::debug!(
                "[{}/{}] dedup: couldn't delete old keys: {e}",
                settings.scene,
                settings.node
            );
        }
    }
}

/// The task writing keys to the store.
async fn write(dedup: Arc<Dedup>) {
    let mut trim = tokio::time::interval(TRIM_EVERY);
    trim.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = dedup.stop.cancelled() => break,
            _ = trim.tick() => {
                dedup.trim().await;
                continue;
            }
            _ = dedup.work.notified() => {}
        }
        let mut pause = WRITE_EVERY;
        loop {
            tokio::select! {
                _ = dedup.stop.cancelled() => break,
                _ = tokio::time::sleep(pause) => {}
            }
            if dedup.write_batch().await {
                break;
            }
            pause = RETRY_AFTER;
        }
    }
    dedup.write_batch().await;
}

/// The event's key: `None` when it has none (every field missing or null,
/// or an empty text), so it can't be told from others.
async fn key_of(source: &KeySource, event: &DataEvent) -> Result<Option<KeyId>, String> {
    let payload = if event.blob {
        let bytes = crate::modules::blobs::fetch_event(event).await?;
        flwrs_plugin::schema::protocol::Event::decode(bytes.as_slice())
            .map_err(|e| e.to_string())?
            .payload
            .unwrap_or_default()
    } else {
        event.payload().map_err(|e| e.to_string())?
    };
    Ok(key_bytes(source, &payload, event)?
        .filter(|bytes| !bytes.is_empty())
        .map(|bytes| {
            let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, &bytes);
            let mut id = KeyId::default();
            id.copy_from_slice(&digest.as_ref()[..16]);
            id
        }))
}

fn key_bytes(
    source: &KeySource,
    payload: &PluginPayload,
    event: &DataEvent,
) -> Result<Option<Vec<u8>>, String> {
    #[cfg(not(feature = "mapping-lua"))]
    let _ = event;
    match source {
        KeySource::None => Ok(None),
        KeySource::Constant(key) => Ok(Some(key.bytes.clone())),
        KeySource::Fields(paths) => {
            let value = Value::from_payload(payload);
            let any = paths
                .iter()
                .any(|p| p.get(&value).is_some_and(|v| *v != Value::Null));
            Ok(any.then(|| crate::modules::slots::key_of(&value, paths).bytes))
        }
        #[cfg(feature = "mapping-template")]
        KeySource::Template(t) => t.render(payload).map(|text| Some(text.into_bytes())),
        #[cfg(feature = "mapping-lua")]
        KeySource::Lua(script) => script
            .key(&Value::from_payload(payload), event.metadata.as_ref())
            .map(|key| Some(key.bytes)),
    }
}

fn millis(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, millis)
}

/// What every store does alike.
#[cfg(test)]
pub(crate) async fn check_dedup_store(backend: &dyn QueueBackend) {
    let store = backend.dedup().expect("keeps keys");
    let key = |n: u8| [n; 16];
    store
        .mark("s", "n", &[(key(1), 100), (key(2), 200), (key(3), 300)])
        .await
        .unwrap();
    store.mark("s", "other", &[(key(1), 900)]).await.unwrap();
    store.mark("t", "n", &[(key(9), 900)]).await.unwrap();
    store.mark("s", "n", &[]).await.unwrap();
    assert_eq!(
        store.load("s", "n", 150, 10).await.unwrap(),
        [(key(2), 200), (key(3), 300)]
    );
    assert_eq!(
        store.load("s", "n", 0, 2).await.unwrap(),
        [(key(2), 200), (key(3), 300)],
        "the newest"
    );
    assert_eq!(store.seen("s", "n", &key(1), 100).await.unwrap(), Some(100));
    assert_eq!(store.seen("s", "n", &key(1), 101).await.unwrap(), None);
    assert_eq!(store.seen("s", "n", &key(9), 0).await.unwrap(), None);
    // Seen again: the later time.
    store
        .mark("s", "n", &[(key(1), 400), (key(3), 250)])
        .await
        .unwrap();
    assert_eq!(
        store.load("s", "n", 0, 10).await.unwrap(),
        [(key(2), 200), (key(3), 300), (key(1), 400)]
    );
    store.trim("s", "n", 250, 10).await.unwrap();
    assert_eq!(store.load("s", "n", 0, 10).await.unwrap().len(), 2);
    store.trim("s", "n", 0, 1).await.unwrap();
    assert_eq!(store.load("s", "n", 0, 10).await.unwrap(), [(key(1), 400)]);
    let mut nodes = store.nodes().await.unwrap();
    nodes.sort();
    let pair = |s: &str, n: &str| (s.to_string(), n.to_string());
    assert_eq!(nodes, [pair("s", "n"), pair("s", "other"), pair("t", "n")]);
    store.clear("s", Some("n")).await.unwrap();
    assert!(store.load("s", "n", 0, 10).await.unwrap().is_empty());
    assert_eq!(store.load("s", "other", 0, 10).await.unwrap().len(), 1);
    // Cleared, it can be used again.
    store.mark("s", "n", &[(key(5), 500)]).await.unwrap();
    assert_eq!(store.load("s", "n", 0, 10).await.unwrap().len(), 1);
    store.clear("s", None).await.unwrap();
    store.clear("t", None).await.unwrap();
    assert!(store.nodes().await.unwrap().is_empty());
}

#[cfg(test)]
mod tests {
    use super::super::store::{Durability, Fence, LiveQueues, Opened, QueueId, QueueStores};
    use super::super::{Budget, NodeQueue, Pushed, QueueSettings};
    use super::*;
    use std::collections::HashSet;

    fn event(id: Option<&str>) -> DataEvent {
        let fields = id.map(|id| ("id".to_string(), Value::String(id.into())));
        let payload = Value::Object(fields.into_iter().collect());
        DataEvent::from_payload(payload.into_payload().unwrap())
    }

    fn settings(config: serde_json::Value, store: Option<Arc<dyn QueueBackend>>) -> DedupSettings {
        let config: DedupConfig = serde_json::from_value(config).unwrap();
        DedupSettings {
            key: Arc::new(config.as_partition().key_source()),
            window: config.window(),
            max_keys: config.max_keys(),
            config,
            store,
            scene: "s".into(),
            node: "n".into(),
            shared: false,
        }
    }

    fn queue(capacity: usize, dedup: DedupSettings) -> Arc<NodeQueue> {
        let q = NodeQueue::new(
            QueueSettings {
                capacity,
                max_bytes: 1000,
                when_full: crate::modules::node_config::WhenFull::DropNewest,
                block_timeout: Duration::from_millis(200),
                max_evictions: None,
                blob_over: None,
            },
            Budget::new(1000),
            None,
        );
        q.set_dedup(Some(dedup));
        q
    }

    fn sqlite(dir: &std::path::Path) -> Arc<dyn QueueBackend> {
        QueueStores::sqlite_at(dir, 0)
            .get(flwrs_core::store::BUILT_IN)
            .unwrap()
    }

    #[tokio::test]
    async fn a_repeated_key_isnt_queued_again() {
        let q = queue(10, settings(serde_json::json!({"key": ["id"]}), None));
        assert_eq!(q.push(event(Some("a")), 1).await, Pushed::Queued);
        assert_eq!(q.push(event(Some("a")), 1).await, Pushed::Duplicate);
        assert_eq!(q.push(event(Some("b")), 1).await, Pushed::Queued);
        // Without a key, events aren't told apart.
        assert_eq!(q.push(event(None), 1).await, Pushed::Queued);
        assert_eq!(q.push(event(None), 1).await, Pushed::Queued);
        let stats = q.stats();
        assert_eq!((stats.queued, stats.deduplicated), (4, 1));
        // New settings with the same key keep what was seen; another key not.
        q.set_dedup(Some(settings(
            serde_json::json!({"key": ["id"], "window": "2h"}),
            None,
        )));
        assert_eq!(q.push(event(Some("a")), 1).await, Pushed::Duplicate);
        q.purge().await;
        assert_eq!(q.push(event(Some("a")), 1).await, Pushed::Queued);
        q.set_dedup(None);
        assert_eq!(q.push(event(Some("a")), 1).await, Pushed::Queued);
    }

    #[tokio::test]
    async fn a_dropped_event_doesnt_swallow_its_retry() {
        let q = queue(1, settings(serde_json::json!({"key": ["id"]}), None));
        assert_eq!(q.push(event(Some("a")), 1).await, Pushed::Queued);
        assert!(matches!(
            q.push(event(Some("b")), 1).await,
            Pushed::Dropped(_)
        ));
        assert!(q.pop().await.is_some());
        assert_eq!(q.push(event(Some("b")), 1).await, Pushed::Queued);
    }

    #[tokio::test]
    async fn keys_go_by_age_and_number() {
        let q = queue(
            10,
            settings(serde_json::json!({"key": ["id"], "max_keys": 2}), None),
        );
        for id in ["a", "b", "c"] {
            assert_eq!(q.push(event(Some(id)), 1).await, Pushed::Queued);
        }
        assert_eq!(q.push(event(Some("c")), 1).await, Pushed::Duplicate);
        assert_eq!(q.push(event(Some("a")), 1).await, Pushed::Queued);

        let mut state = State::default();
        state.insert([1; 16], 100, None, 10);
        state.insert([2; 16], 200, Some(7), 10);
        state.by_ticket.insert(7, [2; 16]);
        state.expire(200);
        assert_eq!(state.seen.len(), 1);
        state.expire(201);
        assert!(state.seen.is_empty() && state.order.is_empty() && state.by_ticket.is_empty());
    }

    #[tokio::test]
    async fn events_with_one_key_at_the_same_time_wait_for_the_first() {
        let dedup = Dedup::new(settings(serde_json::json!({"key": ["id"]}), None));
        let Checked::New(Some(first)) = dedup.check(&event(Some("a"))).await else {
            panic!("not seen yet");
        };
        let second = tokio::spawn({
            let dedup = dedup.clone();
            async move { matches!(dedup.check(&event(Some("a"))).await, Checked::New(Some(_))) }
        });
        tokio::task::yield_now().await;
        assert!(!second.is_finished());
        // The first push failed (or was cancelled): the second goes ahead.
        drop(first);
        assert!(second.await.unwrap());

        // Committed or not: the ticket decides.
        let claim = |checked| match checked {
            Checked::New(Some(claim)) => claim,
            _ => panic!("not seen yet"),
        };
        claim(dedup.check(&event(Some("a"))).await).pushed(Some(1));
        assert!(matches!(
            dedup.check(&event(Some("a"))).await,
            Checked::Duplicate(Some(1))
        ));
        dedup.committed(1, false);
        claim(dedup.check(&event(Some("a"))).await).pushed(Some(2));
        dedup.committed(2, true);
        assert!(matches!(
            dedup.check(&event(Some("a"))).await,
            Checked::Duplicate(None)
        ));
    }

    #[cfg(feature = "mapping-template")]
    #[tokio::test]
    async fn an_empty_template_is_no_key() {
        let q = queue(
            10,
            settings(serde_json::json!({"template": "{{ id }}"}), None),
        );
        assert_eq!(q.push(event(None), 1).await, Pushed::Queued);
        assert_eq!(q.push(event(None), 1).await, Pushed::Queued);
        assert_eq!(q.push(event(Some("a")), 1).await, Pushed::Queued);
        assert_eq!(q.push(event(Some("a")), 1).await, Pushed::Duplicate);
    }

    #[cfg(feature = "mapping-lua")]
    #[tokio::test]
    async fn a_nil_from_lua_is_no_key() {
        let q = queue(
            10,
            settings(serde_json::json!({"lua": "return payload.id"}), None),
        );
        assert_eq!(q.push(event(None), 1).await, Pushed::Queued);
        assert_eq!(q.push(event(None), 1).await, Pushed::Queued);
        assert_eq!(q.push(event(Some("a")), 1).await, Pushed::Queued);
        assert_eq!(q.push(event(Some("a")), 1).await, Pushed::Duplicate);
    }

    #[tokio::test]
    async fn stored_keys_outlast_the_queue() {
        let dir = tempfile::tempdir().unwrap();
        let config = serde_json::json!({"key": ["id"], "store": true});
        let q = queue(10, settings(config.clone(), Some(sqlite(dir.path()))));
        assert_eq!(q.push(event(Some("a")), 1).await, Pushed::Queued);
        q.finish(false).await;
        drop(q); // with its store, as a restart: its file is closed

        let q = queue(10, settings(config.clone(), Some(sqlite(dir.path()))));
        assert_eq!(q.push(event(Some("a")), 1).await, Pushed::Duplicate);
        assert_eq!(q.push(event(Some("b")), 1).await, Pushed::Queued);
        q.purge().await;
        q.finish(false).await;
        drop(q); // with its store, as a restart: its file is closed

        let q = queue(10, settings(config, Some(sqlite(dir.path()))));
        assert_eq!(q.push(event(Some("a")), 1).await, Pushed::Queued);
        q.finish(false).await;
    }

    #[tokio::test]
    async fn another_instances_keys_are_looked_up() {
        let dir = tempfile::tempdir().unwrap();
        let store = sqlite(dir.path());
        let shared = || DedupSettings {
            shared: true,
            ..settings(
                serde_json::json!({"key": ["id"], "store": true}),
                Some(store.clone()),
            )
        };
        let (a, b) = (queue(10, shared()), queue(10, shared()));
        // Both have read the stored keys (none yet).
        a.push(event(Some("x")), 1).await;
        b.push(event(Some("y")), 1).await;
        assert_eq!(a.push(event(Some("1")), 1).await, Pushed::Queued);
        a.finish(false).await; // written
        assert_eq!(b.push(event(Some("1")), 1).await, Pushed::Duplicate);
        b.finish(false).await;
    }

    /// A store that's down.
    struct Down;

    #[async_trait]
    impl DedupStore for Down {
        async fn load(
            &self,
            _: &str,
            _: &str,
            _: i64,
            _: usize,
        ) -> Result<Vec<(KeyId, i64)>, StoreError> {
            Err(StoreError::Unavailable("down".into()))
        }
        async fn seen(
            &self,
            _: &str,
            _: &str,
            _: &KeyId,
            _: i64,
        ) -> Result<Option<i64>, StoreError> {
            Err(StoreError::Unavailable("down".into()))
        }
        async fn mark(&self, _: &str, _: &str, _: &[(KeyId, i64)]) -> Result<(), StoreError> {
            Err(StoreError::Unavailable("down".into()))
        }
        async fn trim(&self, _: &str, _: &str, _: i64, _: usize) -> Result<(), StoreError> {
            Err(StoreError::Unavailable("down".into()))
        }
        async fn clear(&self, _: &str, _: Option<&str>) -> Result<(), StoreError> {
            Err(StoreError::Unavailable("down".into()))
        }
        async fn nodes(&self) -> Result<Vec<(String, String)>, StoreError> {
            Err(StoreError::Unavailable("down".into()))
        }
    }

    #[async_trait]
    impl QueueBackend for Down {
        fn name(&self) -> &str {
            "down"
        }
        fn dedup(&self) -> Option<&dyn DedupStore> {
            Some(self)
        }
        async fn init(&self) -> Result<(), StoreError> {
            Ok(())
        }
        async fn collect_garbage(&self, _: &LiveQueues) {}
        async fn open(&self, _: &QueueId, _: Durability, _: bool) -> Result<Opened, StoreError> {
            Err(StoreError::Unavailable("down".into()))
        }
        async fn prepare_scene(
            &self,
            _: &str,
            _: &HashSet<String>,
            _: Fence,
        ) -> Result<(), StoreError> {
            Ok(())
        }
        async fn drop_stored(&self, _: &str, _: Option<&str>, _: Fence) -> Result<u64, StoreError> {
            Ok(0)
        }
        async fn has_room(&self, _: &str, _: u64) -> Result<(), String> {
            Ok(())
        }
        async fn scene_stopped(&self, _: &str) {}
        async fn remove_scene(&self, _: &str) {}
    }

    #[tokio::test]
    async fn events_go_through_while_the_store_is_down() {
        let q = queue(
            10,
            settings(
                serde_json::json!({"key": ["id"], "store": true}),
                Some(Arc::new(Down)),
            ),
        );
        assert_eq!(q.push(event(Some("a")), 1).await, Pushed::Queued);
        assert_eq!(q.push(event(Some("a")), 1).await, Pushed::Duplicate);
        assert_eq!(q.push(event(Some("b")), 1).await, Pushed::Queued);
        tokio::time::timeout(Duration::from_secs(5), q.finish(false))
            .await
            .expect("stops without the store");
    }

    #[tokio::test]
    async fn the_file_store_keeps_keys() {
        let dir = tempfile::tempdir().unwrap();
        check_dedup_store(&*sqlite(dir.path())).await;
    }
}
