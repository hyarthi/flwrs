//! Node queues in NATS JetStream (`backend = "nats"`, feature `nats`):
//! durable queues of hot scenes here, cool scenes' shared queues in
//! `pull_nats`. Each queue is a stream of its own, `<stream_prefix>_<ulid>`
//! with one subject of the same name (dots for underscores), file storage,
//! no limits; a row's seq is its stream sequence, an ack deletes the
//! message. The ledger (`super::ledger`) lists the queues (for adoption and
//! collection) and keeps the scenes' fences per slot (`broker::Fences`):
//! raised when a scene's queues are prepared, opened or purged, checked
//! before every write, so a former owner's writes are refused. A write that
//! slipped in between the check and the broker is kept and delivered (at
//! least once); every message carries the slot and epoch it was written
//! under.

use super::broker::{self, EPOCH, Fences, SIZE, SLOT, held_slots};
use super::index::Listing;
use super::ledger::{Ledger, QueueLedger};
use super::store::{
    Adopted, Durability, Fence, LiveQueues, Opened, QueueBackend, QueueId, QueueStore, Row, Stored,
    StoredQueue, slot_and_epoch, write_slots,
};
use crate::modules::hub::wire::DataEvent;
use async_nats::jetstream::{self, consumer, stream};
use async_trait::async_trait;
use flwrs_core::nats::async_nats;
use flwrs_core::store::{NatsStore, StoreError};
use futures_util::{StreamExt, TryStreamExt};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::OnceCell;

/// Deletes and publishes in flight at once.
const IN_FLIGHT: usize = 64;

/// A NATS store as node queues use it.
pub(crate) struct NatsQueues {
    pub(super) name: String,
    pub(super) config: NatsStore,
    pub(super) ledger: Ledger,
    js: Arc<OnceCell<jetstream::Context>>,
    /// The server's `max_payload`, once connected.
    limit: Arc<super::broker::Limit>,
    /// Pull queues' leases this instance holds (`pull_nats`).
    pub(super) pulls: super::pull_nats::Pulls,
}

impl NatsQueues {
    pub(crate) fn new(name: &str, config: NatsStore, ledger: Ledger) -> Self {
        Self {
            name: name.to_string(),
            config,
            ledger,
            js: Arc::default(),
            limit: Arc::default(),
            pulls: super::pull_nats::Pulls::default(),
        }
    }

    /// Another handle on the same store (its connection and ledger shared).
    fn clone_handle(&self) -> Self {
        Self {
            name: self.name.clone(),
            config: self.config.clone(),
            ledger: self.ledger.clone(),
            js: self.js.clone(),
            limit: self.limit.clone(),
            pulls: super::pull_nats::Pulls::default(),
        }
    }

    /// The JetStream context (connected on first use, again after a
    /// failure).
    pub(super) async fn js(&self) -> Result<jetstream::Context, StoreError> {
        self.js
            .get_or_try_init(|| async {
                let (client, js) = flwrs_core::nats::connect(&self.config).await?;
                self.limit.known(&self.name, client.max_payload());
                Ok::<_, StoreError>(js)
            })
            .await
            .cloned()
    }

    pub(super) async fn ledger(&self) -> Result<Arc<dyn QueueLedger>, StoreError> {
        self.ledger.get().await
    }

    /// Makes a stream (and its subject).
    pub(super) async fn create(&self, key: &str, describe: String) -> Result<(), StoreError> {
        self.js()
            .await?
            .get_or_create_stream(stream::Config {
                name: key.to_string(),
                subjects: vec![subject(key)],
                description: Some(describe),
                storage: stream::StorageType::File,
                retention: stream::RetentionPolicy::Limits,
                num_replicas: self.config.replicas,
                allow_direct: true,
                ..Default::default()
            })
            .await
            .map_err(|e| unavailable(&self.name, e))?;
        Ok(())
    }

    /// Deletes a stream and forgets it; how many messages went.
    pub(super) async fn destroy(&self, key: &str) -> Result<u64, StoreError> {
        let js = self.js().await?;
        let count = match js.get_stream(key).await {
            Ok(mut s) => s.info().await.map(|i| i.state.messages).unwrap_or(0),
            Err(_) => 0,
        };
        match js.delete_stream(key).await {
            Ok(_) => {}
            Err(e) if e.to_string().contains("not found") => {}
            Err(e) => return Err(unavailable(&self.name, e)),
        }
        self.ledger()
            .await?
            .forget(&self.name, &[key.to_string()])
            .await?;
        Ok(count)
    }
}

/// A stream's subject: its name with dots for underscores.
pub(super) fn subject(key: &str) -> String {
    key.replace('_', ".")
}

/// A message that's gone already (deleted, purged).
pub(super) fn gone(e: &impl std::fmt::Display) -> bool {
    let text = e.to_string();
    text.contains("no message found") || text.contains("10043") || text.contains("10037")
}

pub(super) fn unavailable(store: &str, e: impl std::fmt::Display) -> StoreError {
    StoreError::Unavailable(format!("NATS store \"{store}\": {e}"))
}

#[async_trait]
impl broker::Streams for NatsQueues {
    fn store(&self) -> &str {
        &self.name
    }

    async fn ledger(&self) -> Result<Arc<dyn QueueLedger>, StoreError> {
        self.ledger.get().await
    }

    async fn destroy(&self, key: &str) -> Result<u64, StoreError> {
        NatsQueues::destroy(self, key).await
    }

    async fn is_empty(&self, key: &str) -> bool {
        let Ok(js) = self.js().await else {
            return false;
        };
        match js.get_stream(key).await {
            Ok(mut s) => s
                .info()
                .await
                .map(|i| i.state.messages == 0)
                .unwrap_or(false),
            Err(_) => true,
        }
    }
}

#[async_trait]
impl QueueBackend for NatsQueues {
    fn name(&self) -> &str {
        &self.name
    }

    fn is_broker(&self) -> bool {
        true
    }

    fn max_event_bytes(&self) -> Option<usize> {
        self.limit.get()
    }

    fn pull(&self) -> Option<&dyn super::pull::PullBackend> {
        Some(self)
    }

    async fn init(&self) -> Result<(), StoreError> {
        let js = self.js().await?;
        js.query_account()
            .await
            .map_err(|e| unavailable(&self.name, format!("JetStream: {e}")))?;
        Ok(())
    }

    async fn collect_garbage(&self, live: &LiveQueues) {
        broker::collect_garbage(self, live).await;
    }

    async fn stored(&self) -> Result<Stored, StoreError> {
        broker::stored(self).await
    }

    async fn collect(
        &self,
        queues: &[StoredQueue],
        fences: &[(String, i32, i64)],
    ) -> Result<u64, StoreError> {
        broker::collect(self, queues, fences).await
    }

    async fn prepare_scene(
        &self,
        scene: &str,
        durable: &HashSet<String>,
        fence: Fence,
    ) -> Result<(), StoreError> {
        broker::prepare_scene(self, scene, durable, &fence).await
    }

    async fn open(
        &self,
        queue: &QueueId,
        durability: Durability,
        adopt: bool,
    ) -> Result<Opened, StoreError> {
        if durability == Durability::Spill {
            return Err(broker::no_spill(&self.name));
        }
        broker::raise(self, &queue.scene, &queue.fence).await?;
        let ledger = self.ledger().await?;
        let (key, others) =
            broker::queue_to_open(self, &self.config.stream_prefix, queue, adopt).await?;
        self.create(
            &key,
            format!(
                "flwrs queue: store {}, scene {}, node {}",
                self.name, queue.scene, queue.node
            ),
        )
        .await?;
        let store = NatsQueue {
            backend: self.name.clone(),
            js: self.js().await?,
            key: key.clone(),
            fence: queue.fence.clone(),
            ledger,
            scene: queue.scene.clone(),
            node: queue.node.clone(),
            owner: queue.owner.clone(),
            others: Arc::new(self.clone_handle()),
        };
        // Newer queues of the node merged in after this one's rows.
        for other in others {
            store.copy_from(&other.key, None).await?;
            NatsQueues::destroy(self, &other.key).await?;
        }
        let info = store
            .stream()
            .await?
            .info()
            .await
            .map_err(|e| unavailable(&self.name, e))?
            .clone();
        Ok(Opened {
            store: Box::new(store),
            rows: info.state.messages,
            bytes: info.state.bytes,
            max_seq: i64::try_from(info.state.last_sequence).unwrap_or(i64::MAX),
        })
    }

    async fn claim_slots(&self, scene: &str, slots: &[(i32, i64)]) -> Result<(), StoreError> {
        broker::claim_slots(self, scene, slots).await
    }

    async fn drop_stored(
        &self,
        scene: &str,
        node: Option<&str>,
        fence: Fence,
    ) -> Result<u64, StoreError> {
        broker::drop_stored(self, scene, node, &fence).await
    }

    async fn scene_stopped(&self, _scene: &str) {}

    async fn remove_scene(&self, scene: &str) {
        broker::remove_scene(self, scene).await;
    }

    async fn has_room(&self, _scene: &str, _bytes: u64) -> Result<(), String> {
        Ok(())
    }
}

/// One durable queue's stream.
struct NatsQueue {
    backend: String,
    js: jetstream::Context,
    key: String,
    fence: Fence,
    ledger: Arc<dyn QueueLedger>,
    scene: String,
    node: String,
    owner: Option<String>,
    /// The backend, for the node's other queues.
    others: Arc<NatsQueues>,
}

/// Messages of `stream` from `first` on, up to `max` (headers only with
/// `headers_only`), oldest first, through a short-lived consumer.
pub(super) async fn read_stream(
    stream: &stream::Stream,
    backend: &str,
    first: i64,
    max: usize,
    headers_only: bool,
) -> Result<Vec<Read>, StoreError> {
    let last = stream.cached_info().state.last_sequence;
    let start = u64::try_from(first.max(1)).unwrap_or(1);
    if start > last || max == 0 {
        return Ok(vec![]);
    }
    let consumer = stream
        .create_consumer(consumer::pull::Config {
            deliver_policy: consumer::DeliverPolicy::ByStartSequence {
                start_sequence: start,
            },
            ack_policy: consumer::AckPolicy::None,
            headers_only,
            memory_storage: true,
            inactive_threshold: Duration::from_secs(10),
            ..Default::default()
        })
        .await
        .map_err(|e| unavailable(backend, e))?;
    let name = consumer.cached_info().name.clone();
    let mut out = vec![];
    while out.len() < max {
        let batch: Vec<_> = consumer
            .fetch()
            .max_messages((max - out.len()).min(1024))
            .expires(Duration::from_millis(500))
            .messages()
            .await
            .map_err(|e| unavailable(backend, e))?
            .try_collect()
            .await
            .map_err(|e| unavailable(backend, e))?;
        if batch.is_empty() {
            break;
        }
        let mut done = false;
        for m in batch {
            let info = m.info().map_err(|e| unavailable(backend, e))?;
            let seq = i64::try_from(info.stream_sequence).unwrap_or(i64::MAX);
            done = info.pending == 0;
            let m = m.split().0;
            out.push(Read {
                seq,
                headers: m.headers,
                payload: m.payload,
            });
        }
        if done {
            break;
        }
    }
    let _ = stream.delete_consumer(&name).await;
    Ok(out)
}

/// A message read back: its seq, headers and payload.
pub(super) struct Read {
    pub seq: i64,
    pub headers: Option<async_nats::HeaderMap>,
    pub payload: bytes::Bytes,
}

pub(super) fn header<T: std::str::FromStr>(
    h: Option<&async_nats::HeaderMap>,
    name: &str,
) -> Option<T> {
    h?.get(name)?.as_str().parse().ok()
}

impl NatsQueue {
    /// Before a write: the fences of `slots` still stand.
    async fn check(&self, slots: &[(i32, i64)]) -> Result<(), StoreError> {
        Fences {
            store: &self.backend,
            ledger: self.ledger.as_ref(),
        }
        .check(&self.scene, slots)
        .await
    }

    async fn stream(&self) -> Result<stream::Stream, StoreError> {
        self.js
            .get_stream(&self.key)
            .await
            .map_err(|e| unavailable(&self.backend, e))
    }

    /// Messages from `first` on, up to `max` (headers only with
    /// `headers_only`), oldest first.
    async fn read_from(
        &self,
        first: i64,
        max: usize,
        headers_only: bool,
    ) -> Result<Vec<Read>, StoreError> {
        read_stream(
            &self.stream().await?,
            &self.backend,
            first,
            max,
            headers_only,
        )
        .await
    }

    /// Copies another stream's messages here (a merge at adoption, or a
    /// slot's rows: `slots`), deleting what was copied there; the rows and
    /// bytes that came, by slot.
    async fn copy_from(
        &self,
        other: &str,
        slots: Option<&[(i32, i64)]>,
    ) -> Result<Adopted, StoreError> {
        let from = NatsQueue {
            backend: self.backend.clone(),
            js: self.js.clone(),
            key: other.to_string(),
            fence: None,
            ledger: self.ledger.clone(),
            scene: self.scene.clone(),
            node: self.node.clone(),
            owner: None,
            others: self.others.clone(),
        };
        let mut adopted = Adopted::default();
        let mut next = 1;
        loop {
            let rows = from.read_from(next, 1024, false).await?;
            let Some(last) = rows.last() else { break };
            next = last.seq + 1;
            let mut moved = vec![];
            let mut events = vec![];
            for row in rows {
                let slot: i32 = header(row.headers.as_ref(), SLOT).unwrap_or(0);
                if slots.is_some_and(|s| !s.iter().any(|(held, _)| *held == slot)) {
                    continue;
                }
                let size: usize = header(row.headers.as_ref(), SIZE).unwrap_or(row.payload.len());
                let Some(event) = broker::event_of(&row.payload) else {
                    moved.push(row.seq);
                    continue;
                };
                adopted.rows += 1;
                adopted.bytes += size as u64;
                *adopted
                    .by_slot
                    .entry(u32::try_from(slot).unwrap_or(0))
                    .or_default() += 1;
                moved.push(row.seq);
                events.push((event, size));
            }
            let batch: Vec<_> = events.iter().map(|(e, s)| (e, *s)).collect();
            if let Some(max) = self.append(&batch).await?.into_iter().max() {
                adopted.max_seq = adopted.max_seq.max(max);
            }
            from.delete(&moved).await?;
        }
        Ok(adopted)
    }
}

#[async_trait]
impl QueueStore for NatsQueue {
    fn describe(&self) -> String {
        format!("NATS store \"{}\", stream {}", self.backend, self.key)
    }

    async fn append(&self, batch: &[(&DataEvent, usize)]) -> Result<Vec<i64>, StoreError> {
        if let Some(fencing) = &self.fence {
            self.check(&write_slots(&self.scene, fencing, batch)?)
                .await?;
        }
        let subject = subject(&self.key);
        let mut acks = vec![];
        for (event, size) in batch {
            let (slot, epoch) = slot_and_epoch(self.fence.as_ref(), event);
            let mut headers = async_nats::HeaderMap::new();
            headers.insert(SIZE, size.to_string().as_str());
            headers.insert(SLOT, slot.to_string().as_str());
            headers.insert(EPOCH, epoch.unwrap_or(0).to_string().as_str());
            acks.push(
                self.js
                    .publish_with_headers(subject.clone(), headers, broker::payload(event).into())
                    .await
                    .map_err(|e| unavailable(&self.backend, e))?,
            );
        }
        let mut seqs = Vec::with_capacity(acks.len());
        for ack in acks {
            let ack = ack.await.map_err(|e| unavailable(&self.backend, e))?;
            seqs.push(i64::try_from(ack.sequence).unwrap_or(i64::MAX));
        }
        Ok(seqs)
    }

    async fn read_range(&self, first: i64, last: i64) -> Result<Vec<Row>, StoreError> {
        let want = usize::try_from(last.saturating_sub(first.max(0)).saturating_add(1))
            .unwrap_or(usize::MAX);
        let rows = self.read_from(first, want, false).await?;
        Ok(rows
            .into_iter()
            .filter(|r| r.seq <= last)
            .map(|r| Row {
                seq: r.seq,
                size: header(r.headers.as_ref(), SIZE).unwrap_or(r.payload.len()),
                event: broker::event_of(&r.payload),
            })
            .collect())
    }

    async fn list(&self, listing: &Listing) -> Result<Vec<(i64, usize)>, StoreError> {
        let rows = self
            .read_from(listing.after + 1, listing.max_rows, true)
            .await?;
        let mut out = vec![];
        let mut bytes = 0u64;
        for r in rows {
            let size: usize = header(r.headers.as_ref(), SIZE).unwrap_or(0);
            if let Some(want) = listing.want_bytes
                && bytes >= want
            {
                break;
            }
            bytes += size as u64;
            out.push((r.seq, size));
        }
        Ok(out)
    }

    async fn delete_through(&self, last: i64) -> Result<(), StoreError> {
        self.check(&held_slots(&self.fence)).await?;
        let stream = self.stream().await?;
        stream
            .purge()
            .sequence(u64::try_from(last + 1).unwrap_or(0))
            .await
            .map_err(|e| unavailable(&self.backend, e))?;
        Ok(())
    }

    async fn delete(&self, seqs: &[i64]) -> Result<(), StoreError> {
        if seqs.is_empty() {
            return Ok(());
        }
        self.check(&held_slots(&self.fence)).await?;
        let stream = self.stream().await?;
        futures_util::stream::iter(seqs.iter().copied())
            .map(|seq| {
                let stream = &stream;
                async move {
                    match stream.delete_message(u64::try_from(seq).unwrap_or(0)).await {
                        Ok(_) => Ok(()),
                        // Gone already (a second ack, a purge).
                        Err(e) if gone(&e) => Ok(()),
                        Err(e) => Err(unavailable(&self.backend, e)),
                    }
                }
            })
            .buffer_unordered(IN_FLIGHT)
            .try_collect::<Vec<()>>()
            .await?;
        Ok(())
    }

    async fn compact(&self) {}

    async fn close(self: Box<Self>, destroy: bool) {
        if !destroy {
            return;
        }
        if let Err(e) = self.check(&held_slots(&self.fence)).await {
            log::warn!("{}: not dropped: {e}", self.describe());
            return;
        }
        if let Err(e) = self.js.delete_stream(&self.key).await
            && !e.to_string().contains("not found")
        {
            log::warn!("{}: {e}", self.describe());
            return;
        }
        if let Err(e) = self
            .ledger
            .forget(&self.backend, std::slice::from_ref(&self.key))
            .await
        {
            log::warn!("{}: {e}", self.describe());
        }
    }

    async fn adopt_slots(&self, slots: &[(i32, i64)]) -> Result<Adopted, StoreError> {
        if slots.is_empty() {
            return Ok(Adopted::default());
        }
        let others = broker::others_of(
            self.others.as_ref(),
            &self.scene,
            &self.node,
            &self.key,
            &self.owner,
        )
        .await?;
        let mut total = Adopted::default();
        for other in others {
            let got = self.copy_from(&other.key, Some(slots)).await?;
            total.rows += got.rows;
            total.bytes += got.bytes;
            total.max_seq = total.max_seq.max(got.max_seq);
            for (slot, n) in got.by_slot {
                *total.by_slot.entry(slot).or_default() += n;
            }
        }
        Ok(total)
    }
}

#[cfg(test)]
mod tests_support {
    use super::*;
    use crate::modules::director::queue::ledger::MemoryLedger;

    /// Two instances' backends on the test server (`FLWRS_TEST_NATS`),
    /// sharing one ledger, under a prefix of their own, and the clean-up of
    /// what they make there (kept until the test ends).
    pub(super) fn pair() -> Option<(NatsQueues, NatsQueues, flwrs_core::testing::Cleanup)> {
        let mut config = flwrs_core::nats::test_store()?;
        config.stream_prefix = flwrs_core::testing::test_name();
        let dropped = flwrs_core::nats::drop_streams_later(&config, &config.stream_prefix);
        let ledger = Ledger::fixed(Arc::new(MemoryLedger::default()));
        Some((
            NatsQueues::new("nats", config.clone(), ledger.clone()),
            NatsQueues::new("nats", config, ledger),
            dropped,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::tests_support::pair;
    use super::*;
    use crate::modules::director::queue::ledger::LedgerQueue;

    fn event(n: usize) -> DataEvent {
        DataEvent {
            body: n.to_string().into(),
            attempt: 1,
            ..Default::default()
        }
    }

    fn bodies(rows: &[Row]) -> Vec<String> {
        rows.iter()
            .map(|r| String::from_utf8(r.event.as_ref().unwrap().body.to_vec()).unwrap())
            .collect()
    }

    fn id(node: &str) -> QueueId {
        QueueId {
            scene: "s".into(),
            node: node.into(),
            fence: None,
            owner: None,
            spread: false,
        }
    }

    /// The broker's limit is known once connected, an event within it (as
    /// the push check measures it) is stored, and one over it is refused by
    /// the broker: the push check keeps such events away from its writes.
    #[tokio::test]
    async fn the_brokers_limit_is_known_and_kept() {
        let Some((q, _, _dropped)) = pair() else {
            return;
        };
        q.init().await.unwrap();
        let opened = q
            .open(&id("big"), Durability::Durable, false)
            .await
            .unwrap();
        let limit = q.max_event_bytes().expect("known once connected");
        assert!(limit >= 64 * 1024, "{limit}");
        let sized = |stored: usize| {
            let empty = DataEvent {
                attempt: 1,
                ..Default::default()
            };
            let body = stored - broker::stored_len(&empty);
            DataEvent {
                body: vec![b'x'; body].into(),
                attempt: 1,
                ..Default::default()
            }
        };
        let fits = sized(limit);
        assert_eq!(broker::stored_len(&fits), limit);
        opened.store.append(&[(&fits, fits.size())]).await.unwrap();
        // Its payload alone over the broker's limit.
        let over = sized(limit + broker::MESSAGE_OVERHEAD + 1);
        assert!(opened.store.append(&[(&over, over.size())]).await.is_err());
        opened.store.close(true).await;
    }

    #[tokio::test]
    async fn rows_are_stored_listed_read_and_deleted() {
        let Some((q, _, _dropped)) = pair() else {
            return;
        };
        q.init().await.unwrap();
        assert!(matches!(
            q.open(&id("n"), Durability::Spill, false).await.map(drop),
            Err(StoreError::Refused(_))
        ));
        let opened = q.open(&id("n"), Durability::Durable, true).await.unwrap();
        assert_eq!(opened.rows, 0);
        let store = opened.store;
        let events: Vec<_> = (0..5).map(event).collect();
        let batch: Vec<_> = events.iter().map(|e| (e, 10)).collect();
        let seqs = store.append(&batch).await.unwrap();
        assert!(seqs.windows(2).all(|w| w[0] < w[1]));
        let listed = store
            .list(&Listing {
                after: seqs[0],
                max_rows: 2,
                want_bytes: None,
            })
            .await
            .unwrap();
        assert_eq!(listed, [(seqs[1], 10), (seqs[2], 10)]);
        let rows = store.read_range(seqs[1], seqs[3]).await.unwrap();
        assert_eq!(bodies(&rows), ["1", "2", "3"]);
        store.delete(&[seqs[1], seqs[1]]).await.unwrap();
        store.delete_through(seqs[0]).await.unwrap();
        let rows = store.read_range(0, i64::MAX).await.unwrap();
        assert_eq!(bodies(&rows), ["2", "3", "4"]);
        drop(store);

        // Opened again (a restart), it adopts what's there; a second queue
        // of the node is merged in after it.
        let second = broker::new_key(&q.config.stream_prefix);
        q.ledger()
            .await
            .unwrap()
            .register(&LedgerQueue {
                store: "nats".into(),
                key: second.clone(),
                scene: "s".into(),
                node: "n".into(),
                kind: "durable".into(),
                owner: None,
            })
            .await
            .unwrap();
        q.create(&second, "test".into()).await.unwrap();
        let extra = event(9);
        q.js()
            .await
            .unwrap()
            .publish_with_headers(
                subject(&second),
                {
                    let mut h = async_nats::HeaderMap::new();
                    h.insert(SIZE, "10");
                    h
                },
                broker::payload(&extra).into(),
            )
            .await
            .unwrap()
            .await
            .unwrap();
        let again = q.open(&id("n"), Durability::Durable, true).await.unwrap();
        assert_eq!((again.rows, again.bytes > 0), (4, true));
        let rows = again.store.read_range(0, i64::MAX).await.unwrap();
        assert_eq!(bodies(&rows), ["2", "3", "4", "9"]);
        assert_eq!(again.max_seq, rows.last().unwrap().seq);
        again.store.close(true).await;
        assert!(q.stored().await.unwrap().queues.is_empty());
    }

    #[tokio::test]
    async fn writes_of_a_previous_owner_are_fenced() {
        let Some((a, b, _dropped)) = pair() else {
            return;
        };
        super::super::store::check_fencing(&a, &b, false).await;
    }

    #[tokio::test]
    async fn slots_are_fenced_and_taken_over() {
        let Some((a, b, _dropped)) = pair() else {
            return;
        };
        super::super::store::check_slots(&a, &b).await;
    }

    #[tokio::test]
    async fn collection_drops_only_what_was_listed() {
        let Some((a, b, _dropped)) = pair() else {
            return;
        };
        super::super::store::check_collecting(&a, &b, false).await;
    }
}

#[cfg(test)]
mod pull_tests {
    use super::tests_support::pair;

    #[tokio::test]
    async fn pull_queues_lease_and_return_their_rows() {
        let Some((a, b, _dropped)) = pair() else {
            return;
        };
        super::super::pull::check_pull(&a, &b, false).await;
    }
}
