//! Node queues in Kafka (`backend = "kafka"`, feature `kafka`): durable
//! queues of hot scenes here, cool scenes' shared queues in `pull_kafka`.
//! Each durable queue is a topic of its own, `<topic_prefix>_<ulid>`, one
//! partition, no retention limits; a row's seq is its offset. Writes go
//! through a transactional producer whose `transactional.id` is the topic's
//! name, so the broker fences a former owner's producer as soon as the new
//! owner opens the queue; reads are `read_committed`. Kafka can't delete
//! single records: acks go to the ledger (`super::ledger`), the committed
//! offset follows the oldest row not acknowledged, and the records behind
//! it are deleted (`DeleteRecords`). The ledger also lists the queues and
//! keeps the scenes' fences (`broker::Fences`), checked before every write.

use super::broker::{self, EPOCH, Fences, SIZE, SLOT, Streams, held_slots};
use super::index::Listing;
use super::ledger::{Ledger, QueueLedger};
use super::store::{
    Adopted, Durability, Fence, LiveQueues, Opened, QueueBackend, QueueId, QueueStore, Row, Stored,
    StoredQueue, slot_and_epoch, write_slots,
};
use crate::modules::hub::wire::DataEvent;
use async_trait::async_trait;
use flwrs_core::kafka::krafka::{self, Kafka, KrafkaError};
use flwrs_core::store::{KafkaStore, StoreError};
use krafka::admin::{
    CreateTopicsOptions, DeleteRecordsOptions, DeleteTopicsOptions, NewTopic, TopicPartition,
};
use krafka::consumer::{Consumer, IsolationLevel};
use krafka::producer::TransactionalProducer;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::OnceCell;

/// How long a read waits for records that should be there.
const POLL: Duration = Duration::from_millis(200);
/// How long a new topic may take until its brokers answer for it.
const MADE_WITHIN: Duration = Duration::from_secs(5);
/// How long a scan may go without getting further before it gives up.
const SCAN_STUCK: Duration = Duration::from_secs(15);

/// A Kafka store as node queues use it.
pub(crate) struct KafkaQueues {
    pub(super) name: String,
    pub(super) config: KafkaStore,
    pub(super) ledger: Ledger,
    kafka: Arc<OnceCell<Kafka>>,
    /// The topics' `max.message.bytes`, once one is made.
    limit: Arc<super::broker::Limit>,
    /// Pull queues this instance uses (`pull_kafka`).
    pub(super) pulls: super::pull_kafka::KafkaPulls,
}

pub(super) fn unavailable(store: &str, e: impl std::fmt::Display) -> StoreError {
    StoreError::Unavailable(format!("Kafka store \"{store}\": {e}"))
}

/// A Kafka error as a store's: a fenced producer is [`StoreError::Fenced`].
pub(super) fn kafka_error(store: &str, e: KrafkaError) -> StoreError {
    match e {
        KrafkaError::Fenced { .. } => StoreError::Fenced(format!(
            "Kafka store \"{store}\": {e}: another owner writes it"
        )),
        e => unavailable(store, e),
    }
}

/// A record read back.
pub(super) struct Record {
    pub offset: i64,
    pub size: usize,
    pub slot: i32,
    pub payload: bytes::Bytes,
}

fn record_of(r: krafka::ConsumerRecord) -> Option<Record> {
    let payload = r.value?;
    let size = r.headers.get_str(SIZE).and_then(|v| v.parse().ok());
    let slot = r.headers.get_str(SLOT).and_then(|v| v.parse().ok());
    Some(Record {
        offset: r.offset,
        size: size.unwrap_or(payload.len()),
        slot: slot.unwrap_or(0),
        payload,
    })
}

impl KafkaQueues {
    pub(crate) fn new(name: &str, config: KafkaStore, ledger: Ledger) -> Self {
        Self {
            name: name.to_string(),
            config,
            ledger,
            kafka: Arc::default(),
            limit: Arc::default(),
            pulls: super::pull_kafka::KafkaPulls::default(),
        }
    }

    fn clone_handle(&self) -> Self {
        Self {
            name: self.name.clone(),
            config: self.config.clone(),
            ledger: self.ledger.clone(),
            kafka: self.kafka.clone(),
            limit: self.limit.clone(),
            pulls: super::pull_kafka::KafkaPulls::default(),
        }
    }

    pub(super) async fn kafka(&self) -> Result<Kafka, StoreError> {
        self.kafka
            .get_or_try_init(|| flwrs_core::kafka::connect(&self.config))
            .await
            .cloned()
    }

    /// Makes a topic (kept if it's there).
    pub(super) async fn create(&self, key: &str, partitions: i32) -> Result<(), StoreError> {
        let mut topic = NewTopic::new(
            key,
            partitions,
            self.config.replication_factor.unwrap_or(-1),
        )
        .map_err(|e| unavailable(&self.name, e))?;
        topic.configs.insert("retention.ms".into(), "-1".into());
        topic.configs.insert("retention.bytes".into(), "-1".into());
        topic
            .configs
            .insert("cleanup.policy".into(), "delete".into());
        let created = self
            .kafka()
            .await?
            .admin()
            .create_topics([topic], CreateTopicsOptions::default())
            .await
            .map_err(|e| unavailable(&self.name, e))?;
        for (_, result) in created {
            match result {
                Ok(_) => self.wait_made(key, partitions).await,
                Err(KrafkaError::Broker {
                    code: krafka::error::ErrorCode::TopicAlreadyExists,
                    ..
                }) => {}
                Err(e) => return Err(unavailable(&self.name, e)),
            }
        }
        if self.limit.get().is_none() {
            self.learn_limit(key).await;
        }
        Ok(())
    }

    /// Waits until a topic just made answers: the controller confirms it a
    /// moment before the partitions' brokers know it, and until then they
    /// refuse what's asked of it ("unknown topic"). After `MADE_WITHIN` it
    /// goes on anyway: what's asked next reports what's wrong.
    async fn wait_made(&self, key: &str, partitions: i32) {
        let started = Instant::now();
        loop {
            let ends =
                futures_util::future::join_all((0..partitions).map(|p| self.end_of(key, p))).await;
            let Some(Err(e)) = ends.into_iter().find(Result::is_err) else {
                return;
            };
            if started.elapsed() >= MADE_WITHIN {
                log::warn!("Kafka store \"{}\": new topic {key}: {e}", self.name);
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The topic's `max.message.bytes` (its own, else the broker's), as
    /// the store's limit. A topic just made may not be described yet: asked
    /// a few times; left unknown (the next topic made asks again) when it
    /// can't be read.
    async fn learn_limit(&self, key: &str) {
        let Ok(kafka) = self.kafka().await else {
            return;
        };
        let resource = krafka::admin::ConfigResource::topic(key);
        for _ in 0..10 {
            let described = kafka
                .admin()
                .describe_configs(
                    [resource.clone()],
                    krafka::admin::DescribeConfigsOptions::default()
                        .config_names(vec!["max.message.bytes".into()]),
                )
                .await;
            let value = match described {
                Ok(mut by) => by
                    .remove(&resource)
                    .and_then(Result::ok)
                    .into_iter()
                    .flatten()
                    .find(|e| e.name == "max.message.bytes")
                    .and_then(|e| e.value)
                    .and_then(|v| v.parse::<usize>().ok()),
                Err(e) => {
                    log::debug!("Kafka store \"{}\": topic {key}'s limit: {e}", self.name);
                    None
                }
            };
            if let Some(limit) = value {
                self.limit.known(&self.name, limit);
                return;
            }
            tokio::time::sleep(POLL).await;
        }
    }

    /// The end of partition `part` of `key`, uncommitted records and
    /// transaction markers included (the high watermark).
    async fn end_of(&self, key: &str, part: i32) -> Result<i64, StoreError> {
        let tp = krafka::consumer::TopicPartition::new(key, part);
        let mut listed = self
            .kafka()
            .await?
            .admin()
            .list_offsets(
                [(tp.clone(), krafka::admin::OffsetSpec::Latest)],
                krafka::admin::ListOffsetsOptions::default(),
            )
            .await
            .map_err(|e| unavailable(&self.name, e))?;
        match listed.remove(&tp) {
            Some(Ok(offset)) => Ok(offset.offset),
            Some(Err(e)) => Err(unavailable(&self.name, e)),
            None => Err(StoreError::Unavailable(format!(
                "store \"{}\": {key}: no end offset",
                self.name
            ))),
        }
    }

    /// Deletes a topic (gone already is fine) and forgets it.
    pub(super) async fn delete_topic(&self, key: &str) -> Result<(), StoreError> {
        let deleted = self
            .kafka()
            .await?
            .admin()
            .delete_topics([key], DeleteTopicsOptions::default())
            .await
            .map_err(|e| unavailable(&self.name, e))?;
        for (_, result) in deleted {
            match result {
                Ok(()) => {}
                Err(KrafkaError::UnknownTopic { .. }) => {}
                Err(KrafkaError::Broker {
                    code: krafka::error::ErrorCode::UnknownTopicOrPartition,
                    ..
                }) => {}
                Err(e) => return Err(unavailable(&self.name, e)),
            }
        }
        self.ledger
            .get()
            .await?
            .forget(&self.name, &[key.to_string()])
            .await
    }

    /// A reader of partition `part` of `key` (read committed).
    pub(super) async fn reader(&self, key: &str, part: i32) -> Result<Consumer, StoreError> {
        let consumer = self
            .kafka()
            .await?
            .consumer_without_group()
            .isolation_level(IsolationLevel::ReadCommitted)
            .enable_auto_commit(false)
            .build()
            .await
            .map_err(|e| unavailable(&self.name, e))?;
        consumer
            .assign(key, vec![part])
            .await
            .map_err(|e| unavailable(&self.name, e))?;
        Ok(consumer)
    }

    /// The records of a partition from `from` on, up to `last` (and `max`),
    /// oldest first: every committed one written before the scan began, or
    /// an error, never fewer. A committed transaction's records turn visible
    /// to `read_committed` readers only once the broker has written its
    /// markers, a moment after the commit, so the scan first waits until
    /// every transaction below the partition's end has been settled (an open
    /// one of a former owner is aborted when the queue's producer takes the
    /// transactional id).
    pub(super) async fn scan(
        &self,
        consumer: &Consumer,
        key: &str,
        part: i32,
        from: i64,
        last: i64,
        max: usize,
    ) -> Result<Vec<Record>, StoreError> {
        let end = self.end_of(key, part).await?;
        let waiting = Instant::now();
        let high = loop {
            let (_, stable) = consumer
                .fetch_watermarks(key, part)
                .await
                .map_err(|e| unavailable(&self.name, e))?;
            if stable >= end {
                break stable;
            }
            if waiting.elapsed() >= SCAN_STUCK {
                return Err(StoreError::Unavailable(format!(
                    "store \"{}\": {key}: a transaction still open at offset {stable} (of {end}) after {SCAN_STUCK:?}",
                    self.name
                )));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let mut out = vec![];
        if from >= high || from > last || max == 0 {
            return Ok(out);
        }
        consumer
            .seek(key, part, from)
            .await
            .map_err(|e| unavailable(&self.name, e))?;
        let mut progress = (Instant::now(), from);
        while out.len() < max {
            let records = consumer
                .poll(POLL)
                .await
                .map_err(|e| unavailable(&self.name, e))?;
            let mut done = false;
            for r in records {
                if r.offset > last {
                    done = true;
                    break;
                }
                if let Some(r) = record_of(r) {
                    out.push(r);
                }
            }
            let position = consumer.position(key, part).await.unwrap_or(progress.1);
            if done || position >= high || out.last().is_some_and(|r| r.offset >= last) {
                break;
            }
            // Moving on (records, or past transaction markers), else how long
            // it has been stuck.
            if position > progress.1 {
                progress = (Instant::now(), position);
            } else if progress.0.elapsed() >= SCAN_STUCK {
                return Err(StoreError::Unavailable(format!(
                    "store \"{}\": {key}: no progress past offset {position} (of {high}) in {SCAN_STUCK:?}",
                    self.name
                )));
            }
        }
        out.truncate(max);
        Ok(out)
    }

    /// A durable queue's rows not acknowledged yet, oldest first, with its
    /// committed offset.
    async fn live_rows(&self, key: &str) -> Result<(Vec<Record>, i64), StoreError> {
        let ledger = self.ledger.get().await?;
        let committed = ledger
            .parts(&self.name, key)
            .await?
            .iter()
            .find(|p| p.part == 0)
            .map_or(0, |p| p.committed);
        let acked: HashSet<i64> = ledger
            .acked(&self.name, key, 0)
            .await?
            .into_iter()
            .collect();
        let consumer = self.reader(key, 0).await?;
        let rows = self
            .scan(&consumer, key, 0, committed, i64::MAX, usize::MAX)
            .await;
        let _ = consumer.close().await;
        let mut rows = rows?;
        rows.retain(|r| !acked.contains(&r.offset));
        Ok((rows, committed))
    }
}

#[async_trait]
impl Streams for KafkaQueues {
    fn store(&self) -> &str {
        &self.name
    }

    async fn ledger(&self) -> Result<Arc<dyn QueueLedger>, StoreError> {
        self.ledger.get().await
    }

    async fn destroy(&self, key: &str) -> Result<u64, StoreError> {
        let count = match self.live_rows(key).await {
            Ok((rows, _)) => rows.len() as u64,
            Err(_) => 0,
        };
        self.delete_topic(key).await?;
        Ok(count)
    }

    async fn is_empty(&self, key: &str) -> bool {
        self.live_rows(key)
            .await
            .map(|(rows, _)| rows.is_empty())
            .unwrap_or(false)
    }
}

#[async_trait]
impl QueueBackend for KafkaQueues {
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
        self.kafka().await.map(drop)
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
        let (key, others) =
            broker::queue_to_open(self, &self.config.topic_prefix, queue, adopt).await?;
        self.create(&key, 1).await?;
        let kafka = self.kafka().await?;
        // Taking the transactional id fences a former owner's producer.
        let producer = kafka
            .producer()
            .build_transactional(key.clone())
            .await
            .map_err(|e| kafka_error(&self.name, e))?;
        let (rows, committed) = self.live_rows(&key).await?;
        let reader = self.reader(&key, 0).await?;
        let next = rows.last().map_or(committed, |r| r.offset + 1);
        let store = KafkaQueue {
            backend: self.name.clone(),
            key,
            fence: queue.fence.clone(),
            ledger: self.ledger.get().await?,
            scene: queue.scene.clone(),
            node: queue.node.clone(),
            owner: queue.owner.clone(),
            queues: Arc::new(self.clone_handle()),
            kafka,
            producer: tokio::sync::Mutex::new(producer),
            reader: tokio::sync::Mutex::new(reader),
            live: parking_lot::Mutex::new(Live {
                rows: rows.iter().map(|r| (r.offset, (r.size, r.slot))).collect(),
                next,
                committed,
            }),
        };
        // Newer queues of the node merged in after this one's rows.
        for other in others {
            store.copy_from(&other.key, None).await?;
            Streams::destroy(self, &other.key).await?;
        }
        let (rows, bytes, max_seq) = {
            let live = store.live.lock();
            (
                live.rows.len() as u64,
                live.rows.values().map(|(size, _)| *size as u64).sum(),
                live.rows.keys().next_back().copied().unwrap_or(0),
            )
        };
        Ok(Opened {
            store: Box::new(store),
            rows,
            bytes,
            max_seq,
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

/// A durable queue's rows as this owner knows them.
struct Live {
    /// Offset → size and slot, of every row not acknowledged.
    rows: BTreeMap<i64, (usize, i32)>,
    /// One past the last row written.
    next: i64,
    /// Every offset below it is acknowledged (and deleted in Kafka).
    committed: i64,
}

/// One durable queue's topic.
struct KafkaQueue {
    backend: String,
    key: String,
    fence: Fence,
    ledger: Arc<dyn QueueLedger>,
    scene: String,
    node: String,
    owner: Option<String>,
    queues: Arc<KafkaQueues>,
    kafka: Kafka,
    producer: tokio::sync::Mutex<TransactionalProducer>,
    reader: tokio::sync::Mutex<Consumer>,
    live: parking_lot::Mutex<Live>,
}

impl KafkaQueue {
    /// Before a write: the fences of `slots` still stand.
    async fn check(&self, slots: &[(i32, i64)]) -> Result<(), StoreError> {
        Fences {
            store: &self.backend,
            ledger: self.ledger.as_ref(),
        }
        .check(&self.scene, slots)
        .await
    }

    /// Writes events (with their sizes and slots) in one transaction;
    /// their offsets.
    async fn write(&self, batch: &[(&DataEvent, usize)]) -> Result<Vec<i64>, StoreError> {
        let producer = self.producer.lock().await;
        producer
            .begin()
            .map_err(|e| kafka_error(&self.backend, e))?;
        let sent = async {
            let mut handles = Vec::with_capacity(batch.len());
            for (event, size) in batch {
                let (slot, epoch) = slot_and_epoch(self.fence.as_ref(), event);
                let record = krafka::Record::new(self.key.clone(), broker::payload(event))
                    .partition(0)
                    .header(SIZE, size.to_string())
                    .header(SLOT, slot.to_string())
                    .header(EPOCH, epoch.unwrap_or(0).to_string());
                handles.push(producer.enqueue(record).await?);
            }
            // The commit flushes them; a record that failed fails it.
            producer.commit().await?;
            let mut offsets = Vec::with_capacity(handles.len());
            for handle in handles {
                offsets.push(handle.await?.offset);
            }
            Ok::<_, KrafkaError>(offsets)
        }
        .await;
        match sent {
            Ok(offsets) => {
                let mut live = self.live.lock();
                for ((event, size), offset) in batch.iter().zip(&offsets) {
                    let slot = slot_and_epoch(self.fence.as_ref(), event).0;
                    live.rows.insert(*offset, (*size, slot));
                    live.next = live.next.max(offset + 1);
                }
                Ok(offsets)
            }
            Err(e) => {
                let _ = producer.abort().await;
                Err(kafka_error(&self.backend, e))
            }
        }
    }

    /// Acknowledges rows: recorded in the ledger, the committed offset moved
    /// up to the oldest left, and the records behind it deleted.
    async fn acknowledge(&self, seqs: &[i64]) -> Result<(), StoreError> {
        let (before, committed) = {
            let mut live = self.live.lock();
            for seq in seqs {
                live.rows.remove(seq);
            }
            let before = live.committed;
            live.committed = live.rows.keys().next().copied().unwrap_or(live.next);
            (before, live.committed)
        };
        self.ledger
            .ack(&self.backend, &self.key, 0, None, seqs, committed)
            .await?;
        if committed > before {
            let trimmed = self
                .kafka
                .admin()
                .delete_records(
                    [(TopicPartition::new(self.key.clone(), 0), committed)],
                    DeleteRecordsOptions::default(),
                )
                .await;
            if let Err(e) = trimmed {
                log::debug!("{}: records not deleted yet: {e}", self.describe());
            }
        }
        Ok(())
    }

    /// Copies another queue's rows here (all, or those of `slots`),
    /// acknowledging them there; how many came.
    async fn copy_from(
        &self,
        other: &str,
        slots: Option<&[(i32, i64)]>,
    ) -> Result<Adopted, StoreError> {
        let (rows, committed) = self.queues.live_rows(other).await?;
        let mut adopted = Adopted::default();
        let mut events = vec![];
        let mut moved = vec![];
        for row in rows {
            if slots.is_some_and(|s| !s.iter().any(|(held, _)| *held == row.slot)) {
                continue;
            }
            moved.push(row.offset);
            let Some(event) = broker::event_of(&row.payload) else {
                continue;
            };
            adopted.rows += 1;
            adopted.bytes += row.size as u64;
            *adopted
                .by_slot
                .entry(u32::try_from(row.slot).unwrap_or(0))
                .or_default() += 1;
            events.push((event, row.size));
        }
        for chunk in events.chunks(256) {
            let batch: Vec<_> = chunk.iter().map(|(e, s)| (e, *s)).collect();
            if let Some(max) = self.write(&batch).await?.into_iter().max() {
                adopted.max_seq = adopted.max_seq.max(max);
            }
        }
        if !moved.is_empty() {
            self.ledger
                .ack(&self.backend, other, 0, None, &moved, committed)
                .await?;
        }
        Ok(adopted)
    }
}

#[async_trait]
impl QueueStore for KafkaQueue {
    fn describe(&self) -> String {
        format!("Kafka store \"{}\", topic {}", self.backend, self.key)
    }

    async fn append(&self, batch: &[(&DataEvent, usize)]) -> Result<Vec<i64>, StoreError> {
        if let Some(fencing) = &self.fence {
            self.check(&write_slots(&self.scene, fencing, batch)?)
                .await?;
        }
        self.write(batch).await
    }

    async fn read_range(&self, first: i64, last: i64) -> Result<Vec<Row>, StoreError> {
        // Rows another owner adopted (a slot taken over) are acknowledged
        // here in the ledger only.
        let acked = self.ledger.acked(&self.backend, &self.key, 0).await?;
        let (start, want): (i64, HashMap<i64, usize>) = {
            let mut live = self.live.lock();
            for seq in &acked {
                live.rows.remove(seq);
            }
            let want: HashMap<i64, usize> = live
                .rows
                .range(first..=last)
                .map(|(seq, (size, _))| (*seq, *size))
                .collect();
            (want.keys().min().copied().unwrap_or(i64::MAX), want)
        };
        if want.is_empty() {
            return Ok(vec![]);
        }
        let reader = self.reader.lock().await;
        let records = self
            .queues
            .scan(&reader, &self.key, 0, start, last, usize::MAX)
            .await?;
        Ok(records
            .into_iter()
            .filter_map(|r| {
                want.get(&r.offset).map(|size| Row {
                    seq: r.offset,
                    size: *size,
                    event: broker::event_of(&r.payload),
                })
            })
            .collect())
    }

    async fn list(&self, listing: &Listing) -> Result<Vec<(i64, usize)>, StoreError> {
        let live = self.live.lock();
        let mut out = vec![];
        let mut bytes = 0u64;
        for (seq, (size, _)) in live.rows.range(listing.after.saturating_add(1)..) {
            if out.len() >= listing.max_rows || listing.want_bytes.is_some_and(|want| bytes >= want)
            {
                break;
            }
            bytes += *size as u64;
            out.push((*seq, *size));
        }
        Ok(out)
    }

    async fn delete_through(&self, last: i64) -> Result<(), StoreError> {
        self.check(&held_slots(&self.fence)).await?;
        let seqs: Vec<i64> = self
            .live
            .lock()
            .rows
            .range(..=last)
            .map(|(s, _)| *s)
            .collect();
        self.acknowledge(&seqs).await
    }

    async fn delete(&self, seqs: &[i64]) -> Result<(), StoreError> {
        if seqs.is_empty() {
            return Ok(());
        }
        self.check(&held_slots(&self.fence)).await?;
        self.acknowledge(seqs).await
    }

    async fn compact(&self) {}

    async fn close(self: Box<Self>, destroy: bool) {
        let _ = self.producer.lock().await.close().await;
        let _ = self.reader.lock().await.close().await;
        if !destroy {
            return;
        }
        if let Err(e) = self.check(&held_slots(&self.fence)).await {
            log::warn!("{}: not dropped: {e}", self.describe());
            return;
        }
        if let Err(e) = Streams::destroy(self.queues.as_ref(), &self.key).await {
            log::warn!("{}: {e}", self.describe());
        }
    }

    async fn adopt_slots(&self, slots: &[(i32, i64)]) -> Result<Adopted, StoreError> {
        if slots.is_empty() {
            return Ok(Adopted::default());
        }
        let others = broker::others_of(
            self.queues.as_ref(),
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
pub(crate) mod tests {
    use super::*;
    use crate::modules::director::queue::ledger::MemoryLedger;

    /// Two instances' backends on the test brokers (`FLWRS_TEST_KAFKA`),
    /// sharing one ledger, under a prefix of their own, and the clean-up of
    /// what they make there (kept until the test ends).
    pub(crate) fn pair() -> Option<(KafkaQueues, KafkaQueues, flwrs_core::testing::Cleanup)> {
        let mut config = flwrs_core::kafka::test_store()?;
        config.topic_prefix = flwrs_core::testing::test_name();
        let dropped = flwrs_core::kafka::drop_topics_later(&config, &config.topic_prefix);
        config.replication_factor = Some(1);
        // One partition: the conformance check's order is a partition's.
        config.partitions = 1;
        let ledger = Ledger::fixed(Arc::new(MemoryLedger::default()));
        Some((
            KafkaQueues::new("kafka", config.clone(), ledger.clone()),
            KafkaQueues::new("kafka", config, ledger),
            dropped,
        ))
    }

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
        store.close(false).await;

        // Opened again (a restart), it adopts what's left, acks included.
        let again = q.open(&id("n"), Durability::Durable, true).await.unwrap();
        assert_eq!((again.rows, again.bytes), (3, 30));
        let rows = again.store.read_range(0, i64::MAX).await.unwrap();
        assert_eq!(bodies(&rows), ["2", "3", "4"]);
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

    #[tokio::test]
    async fn pull_queues_lease_and_return_their_rows() {
        let Some((a, b, _dropped)) = pair() else {
            return;
        };
        super::super::pull::check_pull(&a, &b, false).await;
    }
}
