//! Cool scenes' shared queues in Kafka (`backend = "kafka"`): a topic per
//! node queue, `<topic_prefix>_p<ulid>` (the lowest one the ledger lists
//! for the node, so instances opening it at once agree), laid out by the
//! node's delivery:
//!
//! - **shared**: `partitions` partitions (the store's), records spread by
//!   the producer. On brokers with share groups (KIP-932: the `share.version`
//!   feature, Kafka 4.2+) a share group per topic (`flwrs-<topic>`, from the
//!   earliest record) hands each record to one replica at a time; the
//!   broker's acquisition lock is the lease's visibility, and an extension
//!   renews it. On older brokers the replicas split the partitions as a
//!   consumer group instead: each reads the partitions it's given.
//! - **keyed**: one partition per node partition; each replica reads the
//!   partitions it holds, fenced in the ledger.
//! - **broadcast**: one partition; each reader reads from its place, kept in
//!   the ledger, and a trim deletes what every reader has read.
//!
//! Outside share groups, acks go to the ledger (they may come out of
//! order): each partition's committed offset follows its oldest row not
//! acknowledged, and records behind it are deleted. A row's seq is its
//! offset and partition (`offset << 12 | partition`), so a replica's rows
//! sort oldest first. Its attempt is the attempt it was written with plus
//! its deliveries since (the broker's count in a share group, this
//! instance's otherwise). Leases are held by the instance that took them.

use super::broker::{self, PART, SIZE};
use super::ledger::{Claim, LedgerQueue, QueueLedger};
use super::pull::{Leased, NewRow, Parts, PullBackend, PullMode, PullPlace, PullQueue};
use super::store_kafka::{KafkaQueues, unavailable};
use async_trait::async_trait;
use flwrs_core::kafka::krafka::{self, ConsumerRecord};
use flwrs_core::store::StoreError;
use krafka::admin::{
    ConfigOp, ConfigResource, CreatePartitionsOptions, DeleteRecordsOptions,
    DescribeFeaturesOptions, DescribeShareGroupOffsetsOptions, DescribeTopicsOptions,
    IncrementalAlterConfigsOptions, ListOffsetsOptions, OffsetSpec, TopicPartition,
};
use krafka::consumer::Consumer;
use krafka::share_consumer::{AcknowledgementMode, ShareConsumer};
use parking_lot::Mutex;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::OnceCell;

/// How long a lease waits for records.
const POLL: Duration = Duration::from_millis(20);
/// A share consumer's records per poll.
const SHARE_POLL: usize = 64;
/// Records behind the committed offsets are deleted at most this often.
const TRIM_EVERY: Duration = Duration::from_secs(10);
/// Bits of a seq holding the partition.
const PART_BITS: u32 = 12;

fn seq_of(part: i32, offset: i64) -> i64 {
    (offset << PART_BITS) | i64::from(part)
}

fn part_of(seq: i64) -> (i32, i64) {
    (
        i32::try_from(seq & ((1 << PART_BITS) - 1)).unwrap_or(0),
        seq >> PART_BITS,
    )
}

/// How a pull topic's replicas share it (the ledger's kind).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Shared,
    Keyed,
    Broadcast,
}

impl Kind {
    fn of(mode: &PullMode) -> Self {
        match mode {
            PullMode::Shared => Kind::Shared,
            PullMode::Keyed { .. } => Kind::Keyed,
            PullMode::Broadcast { .. } => Kind::Broadcast,
        }
    }

    fn ledger_kind(self) -> &'static str {
        match self {
            Kind::Shared => "pull-shared",
            Kind::Keyed => "pull-keyed",
            Kind::Broadcast => "pull-broadcast",
        }
    }

    fn from_ledger(kind: &str) -> Option<Self> {
        match kind {
            "pull-shared" => Some(Kind::Shared),
            "pull-keyed" => Some(Kind::Keyed),
            "pull-broadcast" => Some(Kind::Broadcast),
            _ => None,
        }
    }
}

/// A row held under a token.
enum Holding {
    /// From a share group: settled through the member that took it.
    Share(Arc<Member>, ConsumerRecord),
    /// Read by this instance: settled in the ledger.
    Local {
        part: i32,
        offset: i64,
        epoch: Option<i64>,
        size: usize,
        payload: bytes::Bytes,
    },
}

/// A partition this instance reads (outside share groups).
#[derive(Default)]
struct PartState {
    /// The next offset to read.
    cursor: i64,
    /// Delivered, not acknowledged.
    pending: BTreeSet<i64>,
    /// Acknowledged past the committed offset (in the ledger already).
    acked: HashSet<i64>,
    /// Deliveries by offset (attempts).
    deliveries: HashMap<i64, u32>,
    /// The epoch it's held at (keyed).
    epoch: Option<i64>,
}

impl PartState {
    fn committed(&self) -> i64 {
        self.pending.first().copied().unwrap_or(self.cursor)
    }
}

/// A row given back, served again before new ones.
struct Back {
    part: i32,
    offset: i64,
    size: usize,
    payload: bytes::Bytes,
}

/// The reader of the partitions this instance reads.
struct Reader {
    consumer: Consumer,
    /// A consumer group's (the shared fallback): its partitions come from
    /// the group.
    grouped: bool,
    parts: HashMap<i32, PartState>,
    back: VecDeque<Back>,
}

/// One of this instance's share-group members on a topic. A member polls
/// again only once it has settled every record of its last poll, so a
/// lease takes a member holding nothing (more join as needed).
pub(super) struct Member {
    consumer: ShareConsumer,
    /// Records of its last poll not settled yet.
    holding: AtomicUsize,
}

/// Share-group members per topic, at most.
const MEMBERS: usize = 8;

/// One pull topic, as this instance uses it.
struct PullTopic {
    key: String,
    kind: Kind,
    members: tokio::sync::Mutex<Vec<Arc<Member>>>,
    /// Where the next lease starts looking for a free member.
    next_member: AtomicUsize,
    reader: tokio::sync::Mutex<Option<Reader>>,
    trimmed: Mutex<Instant>,
}

/// The pull queues this instance uses, and the leases it holds.
#[derive(Default)]
pub(crate) struct KafkaPulls {
    topics: Mutex<HashMap<i64, Arc<PullTopic>>>,
    held: Mutex<HashMap<(i64, i64), (String, Holding)>>,
    producer: OnceCell<Arc<krafka::producer::Producer>>,
    share_groups: OnceCell<bool>,
}

fn place_of(key: &str) -> PullPlace {
    PullPlace {
        id: broker::collect_id(key),
        per_queue: true,
    }
}

fn group_of(key: &str) -> String {
    format!("flwrs-{key}")
}

/// The payload of a row (the event's header, length-prefixed, and body).
fn payload_of(row: &NewRow) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + row.header.len() + row.event.len());
    out.extend_from_slice(
        &u32::try_from(row.header.len())
            .unwrap_or(u32::MAX)
            .to_le_bytes(),
    );
    out.extend_from_slice(&row.header);
    out.extend_from_slice(&row.event);
    out
}

fn size_of(r: &ConsumerRecord) -> usize {
    r.headers
        .get_str(SIZE)
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| r.value.as_ref().map_or(0, |v| v.len()))
}

/// A leased row from its parts; `deliveries` since it was written.
fn leased(part: i32, offset: i64, size: usize, payload: &[u8], deliveries: u32) -> Leased {
    Leased {
        seq: seq_of(part, offset),
        size,
        part: u32::try_from(part).unwrap_or(0),
        event: broker::event_of(payload).map(|mut e| {
            e.attempt = e.attempt.saturating_add(deliveries.saturating_sub(1));
            e
        }),
    }
}

impl KafkaQueues {
    fn pulls(&self) -> &KafkaPulls {
        &self.pulls
    }

    async fn ledger_now(&self) -> Result<Arc<dyn QueueLedger>, StoreError> {
        self.ledger.get().await
    }

    /// Whether the brokers have share groups (`share.version` ≥ 1).
    async fn share_groups(&self) -> Result<bool, StoreError> {
        let kafka = self.kafka().await?;
        self.pulls()
            .share_groups
            .get_or_try_init(|| async {
                let features = kafka
                    .admin()
                    .describe_features(DescribeFeaturesOptions::default())
                    .await
                    .map_err(|e| unavailable(&self.name, e))?;
                Ok::<_, StoreError>(
                    features
                        .finalized
                        .iter()
                        .any(|f| f.name == "share.version" && f.max_version_level >= 1),
                )
            })
            .await
            .copied()
    }

    async fn producer(&self) -> Result<Arc<krafka::producer::Producer>, StoreError> {
        let kafka = self.kafka().await?;
        self.pulls()
            .producer
            .get_or_try_init(|| async {
                kafka
                    .producer()
                    .build()
                    .await
                    .map(Arc::new)
                    .map_err(|e| unavailable(&self.name, e))
            })
            .await
            .cloned()
    }

    /// A pull topic by its place (this instance's, else the ledger's).
    async fn topic(&self, place: PullPlace) -> Result<Arc<PullTopic>, StoreError> {
        if let Some(t) = self.pulls().topics.lock().get(&place.id) {
            return Ok(t.clone());
        }
        self.pull_queues().await?;
        self.pulls()
            .topics
            .lock()
            .get(&place.id)
            .cloned()
            .ok_or(StoreError::NotFound)
    }

    fn remember(&self, key: &str, kind: Kind) -> Arc<PullTopic> {
        self.pulls()
            .topics
            .lock()
            .entry(place_of(key).id)
            .or_insert_with(|| {
                Arc::new(PullTopic {
                    key: key.to_string(),
                    kind,
                    members: tokio::sync::Mutex::new(vec![]),
                    next_member: AtomicUsize::new(0),
                    reader: tokio::sync::Mutex::new(None),
                    trimmed: Mutex::new(Instant::now()),
                })
            })
            .clone()
    }

    /// The topic's partitions.
    async fn partitions(&self, key: &str) -> Result<Vec<i32>, StoreError> {
        let described = self
            .kafka()
            .await?
            .admin()
            .describe_topics([key], DescribeTopicsOptions::default())
            .await
            .map_err(|e| unavailable(&self.name, e))?;
        let topic = described
            .into_values()
            .next()
            .ok_or(StoreError::NotFound)?
            .map_err(|e| unavailable(&self.name, e))?;
        let mut parts: Vec<i32> = topic.partitions.iter().map(|p| p.partition).collect();
        parts.sort_unstable();
        Ok(parts)
    }

    /// Each partition's offsets: earliest and latest.
    async fn bounds(&self, key: &str) -> Result<HashMap<i32, (i64, i64)>, StoreError> {
        let parts = self.partitions(key).await?;
        let admin = self.kafka().await?.admin();
        let spec = |s: fn() -> OffsetSpec| {
            parts
                .iter()
                .map(move |p| (TopicPartition::new(key.to_string(), *p), s()))
                .collect::<Vec<_>>()
        };
        let low = admin
            .list_offsets(spec(|| OffsetSpec::Earliest), ListOffsetsOptions::default())
            .await
            .map_err(|e| unavailable(&self.name, e))?;
        let high = admin
            .list_offsets(spec(|| OffsetSpec::Latest), ListOffsetsOptions::default())
            .await
            .map_err(|e| unavailable(&self.name, e))?;
        let mut out = HashMap::new();
        for p in parts {
            let tp = TopicPartition::new(key.to_string(), p);
            let get = |m: &HashMap<TopicPartition, krafka::Result<krafka::admin::ListedOffset>>| {
                m.get(&tp)
                    .and_then(|r| r.as_ref().ok())
                    .map_or(0, |o| o.offset)
            };
            out.insert(p, (get(&low), get(&high)));
        }
        Ok(out)
    }

    /// Deletes the records before `before` in each partition named.
    async fn delete_before(&self, key: &str, before: &HashMap<i32, i64>) {
        if before.is_empty() {
            return;
        }
        let Ok(kafka) = self.kafka().await else {
            return;
        };
        let wanted = before
            .iter()
            .filter(|(_, o)| **o > 0)
            .map(|(p, o)| (TopicPartition::new(key.to_string(), *p), *o));
        if let Err(e) = kafka
            .admin()
            .delete_records(wanted, DeleteRecordsOptions::default())
            .await
        {
            log::debug!(
                "Kafka store \"{}\": {key}: records not deleted: {e}",
                self.name
            );
        }
    }

    /// Each partition's share-group start and, where the broker counts it
    /// (KIP-1226), its lag: the records not acknowledged yet. None: the
    /// group hasn't started on it.
    async fn share_offsets(&self, key: &str) -> HashMap<i32, (i64, Option<i64>)> {
        let Ok(kafka) = self.kafka().await else {
            return HashMap::new();
        };
        match kafka
            .admin()
            .describe_share_group_offsets(
                group_of(key),
                DescribeShareGroupOffsetsOptions::default(),
            )
            .await
        {
            Ok(offsets) => offsets
                .into_iter()
                .filter(|(tp, _)| tp.topic == key)
                .filter_map(|(tp, r)| r.ok().map(|o| (tp.partition, (o.start_offset, o.lag))))
                .filter(|(_, (o, _))| *o >= 0)
                .collect(),
            Err(_) => HashMap::new(),
        }
    }

    /// A member of the topic's share group holding nothing (one more
    /// joins when every one holds rows; none past [`MEMBERS`]).
    async fn free_member(&self, t: &PullTopic) -> Result<Option<Arc<Member>>, StoreError> {
        let mut members = t.members.lock().await;
        // Free members in turn: each fetches in the background, and records
        // it has taken from the broker wait in it until it's polled again,
        // so one left alone would hold them until their lock ran out (30 s).
        let start = t.next_member.load(Ordering::Relaxed);
        let n = members.len();
        if let Some(i) = (0..n)
            .map(|k| (start + k) % n)
            .find(|i| members[*i].holding.load(Ordering::Acquire) == 0)
        {
            t.next_member.store(i + 1, Ordering::Relaxed);
            return Ok(Some(members[i].clone()));
        }
        if members.len() >= MEMBERS {
            return Ok(None);
        }
        let kafka = self.kafka().await?;
        let group = group_of(&t.key);
        if members.is_empty() {
            // A new share group starts at the log's end: ours from the
            // earliest record.
            let _ = kafka
                .admin()
                .incremental_alter_configs(
                    [(
                        ConfigResource::group(group.clone()),
                        vec![ConfigOp::Set {
                            name: "share.auto.offset.reset".into(),
                            value: "earliest".into(),
                        }],
                    )],
                    IncrementalAlterConfigsOptions::default(),
                )
                .await;
        }
        // A fetch no longer than a lease's poll: one still waiting on the
        // broker after the poll gave up would take the records that come
        // meanwhile into a member nobody polls until the next lease (krafka
        // sends `fetch_max_wait` as it is, 500 ms by default, whatever the
        // poll's timeout).
        let consumer = kafka
            .share_consumer(group)
            .acknowledgement_mode(AcknowledgementMode::Explicit)
            .fetch_max_wait(POLL)
            .max_poll_records(SHARE_POLL)
            .build()
            .await
            .map_err(|e| unavailable(&self.name, e))?;
        consumer
            .subscribe([t.key.as_str()])
            .await
            .map_err(|e| unavailable(&self.name, e))?;
        let member = Arc::new(Member {
            consumer,
            holding: AtomicUsize::new(0),
        });
        members.push(member.clone());
        Ok(Some(member))
    }

    /// Sets up a partition this instance starts reading: its committed
    /// offset and acks from the ledger.
    async fn start_part(
        &self,
        t: &PullTopic,
        consumer: &Consumer,
        part: i32,
        epoch: Option<i64>,
    ) -> Result<PartState, StoreError> {
        let ledger = self.ledger_now().await?;
        let committed = ledger
            .parts(&self.name, &t.key)
            .await?
            .iter()
            .find(|p| p.part == i64::from(part))
            .map_or(0, |p| p.committed);
        let acked = ledger.acked(&self.name, &t.key, i64::from(part)).await?;
        let (low, _) = consumer
            .fetch_watermarks(&t.key, part)
            .await
            .map_err(|e| unavailable(&self.name, e))?;
        let cursor = committed.max(low);
        consumer
            .seek(&t.key, part, cursor)
            .await
            .map_err(|e| unavailable(&self.name, e))?;
        Ok(PartState {
            cursor,
            acked: acked.into_iter().collect(),
            epoch,
            ..Default::default()
        })
    }

    /// Reads up to `max` rows (within `max_bytes` past the first) from the
    /// partitions `reader` holds, rows given back first.
    async fn read_parts(
        &self,
        reader: &mut Reader,
        max: usize,
        max_bytes: usize,
        token: &str,
        place: PullPlace,
    ) -> Result<Vec<Leased>, StoreError> {
        let mut out = vec![];
        let mut used = 0usize;
        let fits = |out: &Vec<Leased>, used: usize, size: usize| {
            out.len() < max && (out.is_empty() || used + size <= max_bytes)
        };
        let mut held = vec![];
        let mut kept = VecDeque::new();
        while let Some(b) = reader.back.pop_front() {
            let Some(state) = reader.parts.get_mut(&b.part) else {
                continue; // a partition no longer read here
            };
            if !fits(&out, used, b.size) {
                kept.push_back(b);
                continue;
            }
            let n = state.deliveries.entry(b.offset).or_default();
            *n += 1;
            used += b.size;
            out.push(leased(b.part, b.offset, b.size, &b.payload, *n));
            held.push((b.part, b.offset, state.epoch, b.size, b.payload));
        }
        reader.back = kept;
        while out.len() < max && !reader.parts.is_empty() {
            let records = reader
                .consumer
                .poll(POLL)
                .await
                .map_err(|e| unavailable(&self.name, e))?;
            if records.is_empty() {
                break;
            }
            for r in records {
                let Some(state) = reader.parts.get_mut(&r.partition) else {
                    continue;
                };
                if r.offset < state.cursor.min(state.committed()) || state.acked.contains(&r.offset)
                {
                    state.cursor = state.cursor.max(r.offset + 1);
                    continue;
                }
                state.cursor = state.cursor.max(r.offset + 1);
                let Some(payload) = r.value.clone() else {
                    continue;
                };
                let size = size_of(&r);
                state.pending.insert(r.offset);
                if !fits(&out, used, size) {
                    reader.back.push_back(Back {
                        part: r.partition,
                        offset: r.offset,
                        size,
                        payload,
                    });
                    continue;
                }
                let n = state.deliveries.entry(r.offset).or_default();
                *n += 1;
                used += size;
                out.push(leased(r.partition, r.offset, size, &payload, *n));
                held.push((r.partition, r.offset, state.epoch, size, payload));
            }
        }
        let mut map = self.pulls().held.lock();
        for (part, offset, epoch, size, payload) in held {
            map.insert(
                (place.id, seq_of(part, offset)),
                (
                    token.to_string(),
                    Holding::Local {
                        part,
                        offset,
                        epoch,
                        size,
                        payload,
                    },
                ),
            );
        }
        out.sort_by_key(|l| l.seq);
        Ok(out)
    }

    /// Takes rows the share group hands this instance.
    async fn lease_share(
        &self,
        t: &PullTopic,
        place: PullPlace,
        max: usize,
        max_bytes: usize,
        token: &str,
    ) -> Result<Vec<Leased>, StoreError> {
        let Some(member) = self.free_member(t).await? else {
            return Ok(vec![]);
        };
        // One short poll (a lease mustn't hold up the queue's task, which
        // also appends).
        let records = member
            .consumer
            .poll(POLL)
            .await
            .map_err(|e| unavailable(&self.name, e))?;
        let mut out = vec![];
        let mut used = 0usize;
        let mut settled = false;
        let mut taken = vec![];
        for r in records {
            let size = size_of(&r);
            if out.len() >= max || (!out.is_empty() && used + size > max_bytes) {
                let _ = member.consumer.release(&r);
                settled = true;
                continue;
            }
            let Some(payload) = r.value.clone() else {
                let _ = member.consumer.reject(&r);
                settled = true;
                continue;
            };
            used += size;
            let deliveries = u32::try_from(r.delivery_count.unwrap_or(1).max(1)).unwrap_or(1);
            out.push(leased(r.partition, r.offset, size, &payload, deliveries));
            taken.push(((place.id, seq_of(r.partition, r.offset)), r));
        }
        member.holding.store(taken.len(), Ordering::Release);
        {
            let mut map = self.pulls().held.lock();
            for (key, r) in taken {
                map.insert(key, (token.to_string(), Holding::Share(member.clone(), r)));
            }
        }
        if settled {
            let _ = member.consumer.commit().await;
        }
        out.sort_by_key(|l| l.seq);
        Ok(out)
    }

    /// Settles share-group rows (`accept`: acknowledged, else released),
    /// member by member.
    async fn settle_share(
        &self,
        rows: Vec<(Arc<Member>, ConsumerRecord)>,
        accept: bool,
    ) -> Result<(), StoreError> {
        let mut members: Vec<Arc<Member>> = vec![];
        for (member, r) in &rows {
            let _ = if accept {
                member.consumer.ack(r)
            } else {
                member.consumer.release(r)
            };
            if !members.iter().any(|m| Arc::ptr_eq(m, member)) {
                members.push(member.clone());
            }
        }
        for member in members {
            member
                .consumer
                .commit()
                .await
                .map_err(|e| unavailable(&self.name, e))?;
        }
        for (member, _) in &rows {
            member.holding.fetch_sub(1, Ordering::AcqRel);
        }
        Ok(())
    }

    /// The rows of `seqs` held under `token`, taken off the books.
    fn take_held(&self, place: PullPlace, seqs: &[i64], token: &str) -> Vec<Holding> {
        let mut held = self.pulls().held.lock();
        seqs.iter()
            .filter_map(|seq| {
                let key = (place.id, *seq);
                if held.get(&key).is_some_and(|(t, _)| t == token) {
                    held.remove(&key).map(|(_, h)| h)
                } else {
                    None
                }
            })
            .collect()
    }

    /// Settles locally read rows: acknowledged in the ledger, each
    /// partition's committed offset moved up, old records deleted.
    async fn ack_local(
        &self,
        t: &PullTopic,
        rows: Vec<(i32, i64, Option<i64>)>,
    ) -> Result<(), StoreError> {
        let ledger = self.ledger_now().await?;
        let mut guard = t.reader.lock().await;
        let mut by_part: HashMap<i32, (Vec<i64>, Option<i64>)> = HashMap::new();
        for (part, offset, epoch) in rows {
            let e = by_part.entry(part).or_default();
            e.0.push(offset);
            e.1 = e.1.or(epoch);
        }
        let mut commits = HashMap::new();
        for (part, (offsets, epoch)) in by_part {
            let committed = match guard.as_mut().and_then(|r| r.parts.get_mut(&part)) {
                Some(state) => {
                    for o in &offsets {
                        state.pending.remove(o);
                        state.deliveries.remove(o);
                    }
                    let committed = state.committed();
                    state
                        .acked
                        .extend(offsets.iter().filter(|o| **o >= committed));
                    state.acked.retain(|o| *o >= committed);
                    committed
                }
                None => 0,
            };
            ledger
                .ack(
                    &self.name,
                    &t.key,
                    i64::from(part),
                    epoch,
                    &offsets,
                    committed,
                )
                .await?;
            commits.insert(part, committed);
        }
        if let Some(reader) = guard.as_ref()
            && reader.grouped
        {
            let offsets: Vec<_> = commits
                .iter()
                .map(|(p, o)| {
                    (
                        TopicPartition::new(t.key.clone(), *p),
                        krafka::consumer::OffsetAndMetadata::new(*o),
                    )
                })
                .collect();
            let _ = reader.consumer.commit_offsets(offsets).await;
        }
        drop(guard);
        let due = {
            let mut last = t.trimmed.lock();
            let due = last.elapsed() >= TRIM_EVERY;
            if due {
                *last = Instant::now();
            }
            due
        };
        if due {
            self.delete_before(&t.key, &commits).await;
        }
        Ok(())
    }

    /// Opens (or finds) the node's topic, laid out for `kind`.
    async fn open_topic(
        &self,
        scene: &str,
        node: &str,
        kind: Kind,
        partitions: i32,
    ) -> Result<String, StoreError> {
        let ledger = self.ledger_now().await?;
        let mine = |queues: &[LedgerQueue]| {
            let mut keys: Vec<String> = queues
                .iter()
                .filter(|q| {
                    q.scene == scene && q.node == node && Kind::from_ledger(&q.kind).is_some()
                })
                .map(|q| q.key.clone())
                .collect();
            keys.sort();
            keys
        };
        let mut keys = mine(&ledger.queues(&self.name).await?);
        if keys.is_empty() {
            let key = format!(
                "{}_p{}",
                self.config.topic_prefix,
                broker::new_key("").trim_start_matches('_')
            );
            ledger
                .register(&LedgerQueue {
                    store: self.name.clone(),
                    key: key.clone(),
                    scene: scene.to_string(),
                    node: node.to_string(),
                    kind: kind.ledger_kind().into(),
                    owner: None,
                })
                .await?;
            keys = mine(&ledger.queues(&self.name).await?);
            // Another instance's made at the same time: the lowest wins.
            if keys.first() != Some(&key) {
                ledger.forget(&self.name, &[key]).await?;
            }
        }
        let key = keys.first().cloned().ok_or(StoreError::NotFound)?;
        self.create(&key, partitions).await?;
        if kind == Kind::Keyed {
            let have = i32::try_from(self.partitions(&key).await?.len()).unwrap_or(0);
            if have < partitions {
                let grown = self
                    .kafka()
                    .await?
                    .admin()
                    .create_partitions(
                        [(key.as_str(), partitions)],
                        CreatePartitionsOptions::default(),
                    )
                    .await
                    .map_err(|e| unavailable(&self.name, e))?;
                for (_, r) in grown {
                    r.map_err(|e| unavailable(&self.name, e))?;
                }
            }
        }
        Ok(key)
    }
}

#[async_trait]
impl PullBackend for KafkaQueues {
    async fn open_pull(
        &self,
        scene: &str,
        node: &str,
        mode: &PullMode,
    ) -> Result<PullPlace, StoreError> {
        let kind = Kind::of(mode);
        let partitions = match mode {
            PullMode::Shared => i32::try_from(self.config.partitions).unwrap_or(i32::MAX),
            PullMode::Keyed { partitions } => i32::try_from(*partitions).unwrap_or(i32::MAX),
            PullMode::Broadcast { .. } => 1,
        };
        let key = self
            .open_topic(scene, node, kind, partitions.max(1))
            .await?;
        self.remember(&key, kind);
        Ok(place_of(&key))
    }

    async fn append(&self, queue: PullPlace, rows: Vec<NewRow>) -> Result<(), StoreError> {
        let t = self.topic(queue).await?;
        let producer = self.producer().await?;
        let mut handles = Vec::with_capacity(rows.len());
        for row in rows {
            let mut record = krafka::Record::new(t.key.clone(), payload_of(&row))
                .header(SIZE, row.size.to_string())
                .header(PART, row.part.to_string());
            match t.kind {
                Kind::Shared => {}
                Kind::Keyed => record = record.partition(i32::try_from(row.part).unwrap_or(0)),
                Kind::Broadcast => record = record.partition(0),
            }
            handles.push(
                producer
                    .enqueue(record)
                    .await
                    .map_err(|e| unavailable(&self.name, e))?,
            );
        }
        producer
            .flush()
            .await
            .map_err(|e| unavailable(&self.name, e))?;
        for h in handles {
            let _ = h.await.map_err(|e| unavailable(&self.name, e))?;
        }
        Ok(())
    }

    async fn lease(
        &self,
        queue: PullPlace,
        parts: Parts<'_>,
        max: usize,
        max_bytes: usize,
        _visibility: Duration,
        token: &str,
    ) -> Result<Vec<Leased>, StoreError> {
        let t = self.topic(queue).await?;
        // The partitions to read here: a keyed node's held ones (still
        // fenced at our epoch), a consumer group's, or a share group's.
        let wanted: Option<Vec<(i32, Option<i64>)>> = match parts {
            Parts::Held(held) => {
                let fences: HashMap<i64, i64> = self
                    .ledger_now()
                    .await?
                    .parts(&self.name, &t.key)
                    .await?
                    .into_iter()
                    .map(|p| (p.part, p.epoch))
                    .collect();
                Some(
                    held.iter()
                        .filter(|(p, e)| fences.get(&i64::from(*p)).is_none_or(|f| f <= e))
                        .map(|(p, e)| (i32::try_from(*p).unwrap_or(0), Some(*e)))
                        .collect(),
                )
            }
            Parts::All if self.share_groups().await? => {
                return self.lease_share(&t, queue, max, max_bytes, token).await;
            }
            Parts::All => None,
        };
        let mut guard = t.reader.lock().await;
        if guard.is_none() {
            let kafka = self.kafka().await?;
            let grouped = wanted.is_none();
            let consumer = if grouped {
                let c = kafka
                    .consumer(group_of(&t.key))
                    .enable_auto_commit(false)
                    .build()
                    .await
                    .map_err(|e| unavailable(&self.name, e))?;
                c.subscribe([t.key.as_str()])
                    .await
                    .map_err(|e| unavailable(&self.name, e))?;
                c
            } else {
                kafka
                    .consumer_without_group()
                    .enable_auto_commit(false)
                    .build()
                    .await
                    .map_err(|e| unavailable(&self.name, e))?
            };
            *guard = Some(Reader {
                consumer,
                grouped,
                parts: HashMap::new(),
                back: VecDeque::new(),
            });
        }
        let reader = guard.as_mut().expect("set above");
        // The partitions read here now.
        let now: Vec<(i32, Option<i64>)> = match &wanted {
            Some(w) => w.clone(),
            None => {
                // A group's assignment shows after its first poll.
                if reader.parts.is_empty() {
                    let _ = reader.consumer.poll(Duration::ZERO).await;
                }
                reader
                    .consumer
                    .assignment()
                    .await
                    .remove(&t.key)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|p| (p, None))
                    .collect()
            }
        };
        let mut set: Vec<i32> = now.iter().map(|(p, _)| *p).collect();
        set.sort_unstable();
        let mut had: Vec<i32> = reader.parts.keys().copied().collect();
        had.sort_unstable();
        if set != had {
            if !reader.grouped {
                reader
                    .consumer
                    .assign(&t.key, set.clone())
                    .await
                    .map_err(|e| unavailable(&self.name, e))?;
            }
            reader.parts.retain(|p, _| set.contains(p));
            for (part, epoch) in &now {
                if !reader.parts.contains_key(part) {
                    let state = self.start_part(&t, &reader.consumer, *part, *epoch).await?;
                    reader.parts.insert(*part, state);
                }
            }
        }
        for (part, epoch) in &now {
            if let Some(state) = reader.parts.get_mut(part) {
                state.epoch = *epoch;
            }
        }
        self.read_parts(reader, max, max_bytes, token, queue).await
    }

    async fn claim_parts(
        &self,
        queue: PullPlace,
        held: &[(u32, i64)],
    ) -> Result<Vec<u32>, StoreError> {
        let t = self.topic(queue).await?;
        let ledger = self.ledger_now().await?;
        let mut refused = vec![];
        for (part, epoch) in held {
            if let Claim::Refused { .. } = ledger
                .claim(&self.name, &t.key, i64::from(*part), *epoch, -1)
                .await?
            {
                refused.push(*part);
            }
        }
        Ok(refused)
    }

    async fn open_reader(&self, queue: PullPlace, reader: &str) -> Result<i64, StoreError> {
        let t = self.topic(queue).await?;
        let high = self.bounds(&t.key).await?.get(&0).map_or(0, |(_, h)| *h);
        self.ledger_now()
            .await?
            .open_reader(&self.name, &t.key, reader, seq_of(0, high - 1).max(-1))
            .await
    }

    async fn read(
        &self,
        queue: PullPlace,
        after: i64,
        max: usize,
        max_bytes: usize,
    ) -> Result<Vec<Leased>, StoreError> {
        let t = self.topic(queue).await?;
        let from = if after < 0 { 0 } else { part_of(after).1 + 1 };
        let consumer = self.reader(&t.key, 0).await?;
        let records = self.scan(&consumer, &t.key, 0, from, i64::MAX, max).await;
        let _ = consumer.close().await;
        let mut out = vec![];
        let mut used = 0usize;
        for r in records? {
            if !out.is_empty() && used + r.size > max_bytes {
                break;
            }
            used += r.size;
            out.push(leased(0, r.offset, r.size, &r.payload, 1));
        }
        Ok(out)
    }

    async fn confirm(&self, queue: PullPlace, reader: &str, seq: i64) -> Result<(), StoreError> {
        let t = self.topic(queue).await?;
        self.ledger_now()
            .await?
            .confirm(&self.name, &t.key, reader, seq)
            .await
    }

    async fn trim(
        &self,
        queue: PullPlace,
        live: &[String],
        grace: Duration,
    ) -> Result<u64, StoreError> {
        let t = self.topic(queue).await?;
        let ledger = self.ledger_now().await?;
        let mut readers = ledger.readers(&self.name, &t.key).await?;
        if !live.is_empty() {
            let gone: Vec<String> = readers
                .iter()
                .filter(|r| !live.contains(&r.reader) && Duration::from_millis(r.idle_ms) >= grace)
                .map(|r| r.reader.clone())
                .collect();
            if !gone.is_empty() {
                ledger.drop_readers(&self.name, &t.key, &gone).await?;
                readers.retain(|r| !gone.contains(&r.reader));
            }
        }
        let Some(min) = readers.iter().map(|r| r.place).min() else {
            return Ok(0);
        };
        let before = part_of(min).1 + 1;
        let low = self.bounds(&t.key).await?.get(&0).map_or(0, |(l, _)| *l);
        if before <= low || min < 0 {
            return Ok(0);
        }
        self.delete_before(&t.key, &HashMap::from([(0, before)]))
            .await;
        Ok(u64::try_from(before - low).unwrap_or(0))
    }

    async fn extend(
        &self,
        queue: PullPlace,
        seqs: &[i64],
        token: &str,
        _visibility: Duration,
    ) -> Result<(), StoreError> {
        let renewed: Vec<Arc<Member>> = {
            let held = self.pulls().held.lock();
            let mut members: Vec<Arc<Member>> = vec![];
            for seq in seqs {
                if let Some((tok, Holding::Share(member, r))) = held.get(&(queue.id, *seq))
                    && tok == token
                {
                    let _ = member.consumer.renew(r);
                    if !members.iter().any(|m| Arc::ptr_eq(m, member)) {
                        members.push(member.clone());
                    }
                }
            }
            members
        };
        for member in renewed {
            member
                .consumer
                .commit()
                .await
                .map_err(|e| unavailable(&self.name, e))?;
        }
        Ok(())
    }

    async fn ack(&self, queue: PullPlace, seqs: &[i64], token: &str) -> Result<(), StoreError> {
        let rows = self.take_held(queue, seqs, token);
        if rows.is_empty() {
            return Ok(());
        }
        let t = self.topic(queue).await?;
        let mut local = vec![];
        let mut shared = vec![];
        for row in rows {
            match row {
                Holding::Share(member, r) => shared.push((member, r)),
                Holding::Local {
                    part,
                    offset,
                    epoch,
                    ..
                } => local.push((part, offset, epoch)),
            }
        }
        if !shared.is_empty() {
            self.settle_share(shared, true).await?;
        }
        if !local.is_empty() {
            self.ack_local(&t, local).await?;
        }
        Ok(())
    }

    async fn release(
        &self,
        queue: PullPlace,
        rows: &[(i64, u32)],
        token: &str,
    ) -> Result<(), StoreError> {
        let seqs: Vec<i64> = rows.iter().map(|(s, _)| *s).collect();
        let held = self.take_held(queue, &seqs, token);
        if held.is_empty() {
            return Ok(());
        }
        let t = self.topic(queue).await?;
        let mut shared = vec![];
        let mut guard = t.reader.lock().await;
        for row in held {
            match row {
                Holding::Share(member, r) => shared.push((member, r)),
                Holding::Local {
                    part,
                    offset,
                    size,
                    payload,
                    ..
                } => {
                    if let Some(reader) = guard.as_mut() {
                        reader.back.push_back(Back {
                            part,
                            offset,
                            size,
                            payload,
                        });
                    }
                }
            }
        }
        drop(guard);
        if !shared.is_empty() {
            self.settle_share(shared, false).await?;
        }
        Ok(())
    }

    async fn depth(&self, queue: PullPlace) -> Result<(u64, u64), StoreError> {
        let t = self.topic(queue).await?;
        let bounds = self.bounds(&t.key).await?;
        if t.kind == Kind::Shared && self.share_groups().await? {
            let offsets = self.share_offsets(&t.key).await;
            let due = {
                let mut last = t.trimmed.lock();
                let due = last.elapsed() >= TRIM_EVERY;
                if due {
                    *last = Instant::now();
                }
                due
            };
            if due {
                let starts = offsets.iter().map(|(p, (o, _))| (*p, *o)).collect();
                self.delete_before(&t.key, &starts).await;
            }
            let rows: i64 = bounds
                .iter()
                .map(|(p, (low, high))| match offsets.get(p) {
                    // A lag may predate records deleted since (a purge).
                    Some((start, Some(lag))) => (*lag).min(high - start.max(low)),
                    Some((start, None)) => high - start.max(low),
                    None => high - low,
                })
                .sum();
            return Ok((u64::try_from(rows).unwrap_or(0), 0));
        }
        let ledger = self.ledger_now().await?;
        let mut starts = HashMap::new();
        let mut acked = 0i64;
        for p in ledger.parts(&self.name, &t.key).await? {
            let part = i32::try_from(p.part).unwrap_or(0);
            starts.insert(part, p.committed);
            acked +=
                i64::try_from(ledger.acked(&self.name, &t.key, p.part).await?.len()).unwrap_or(0);
        }
        let rows: i64 = bounds
            .iter()
            .map(|(p, (low, high))| high - starts.get(p).copied().unwrap_or(0).max(*low))
            .sum();
        Ok((u64::try_from(rows - acked).unwrap_or(0), 0))
    }

    async fn purge(&self, queue: PullPlace) -> Result<u64, StoreError> {
        let (rows, _) = self.depth(queue).await?;
        let t = self.topic(queue).await?;
        let bounds = self.bounds(&t.key).await?;
        let ends: HashMap<i32, i64> = bounds.iter().map(|(p, (_, h))| (*p, *h)).collect();
        self.delete_before(&t.key, &ends).await;
        self.pulls()
            .held
            .lock()
            .retain(|(id, _), _| *id != queue.id);
        *t.reader.lock().await = None;
        Ok(rows)
    }

    async fn pull_queues(&self) -> Result<Vec<PullQueue>, StoreError> {
        let queues = self.ledger_now().await?.queues(&self.name).await?;
        Ok(queues
            .into_iter()
            .filter_map(|q| {
                let kind = Kind::from_ledger(&q.kind)?;
                self.remember(&q.key, kind);
                Some(PullQueue {
                    place: place_of(&q.key),
                    scene: q.scene,
                    node: q.node,
                })
            })
            .collect())
    }

    async fn close_pull(&self, queue: PullPlace) {
        let Some(t) = self.pulls().topics.lock().get(&queue.id).cloned() else {
            return;
        };
        let members: Vec<Arc<Member>> = t.members.lock().await.drain(..).collect();
        for member in members {
            let _ = member.consumer.close().await;
        }
        if let Some(reader) = t.reader.lock().await.take() {
            let _ = reader.consumer.close().await;
        }
        self.pulls()
            .held
            .lock()
            .retain(|(id, _), _| *id != queue.id);
    }

    async fn drop_pull(&self, queues: &[PullPlace]) -> Result<u64, StoreError> {
        let mut gone = 0;
        for place in queues {
            let Ok(t) = self.topic(*place).await else {
                continue;
            };
            gone += self.depth(*place).await.map(|(rows, _)| rows).unwrap_or(0);
            self.close_pull(*place).await;
            self.delete_topic(&t.key).await?;
            self.pulls().topics.lock().remove(&place.id);
            self.pulls()
                .held
                .lock()
                .retain(|(id, _), _| id != &place.id);
        }
        Ok(gone)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::hub::wire::DataEvent;

    fn row(n: u32) -> NewRow {
        let event = DataEvent {
            body: n.to_string().into_bytes().into(),
            attempt: 1,
            ..Default::default()
        };
        NewRow {
            enqueue_time: 0,
            size: 10,
            header: super::super::codec::encode_header(&event),
            event: event.body.to_vec(),
            attempt: 1,
            part: 0,
        }
    }

    fn bodies(rows: &[Leased]) -> Vec<String> {
        rows.iter()
            .map(|r| String::from_utf8(r.event.as_ref().unwrap().body.to_vec()).unwrap())
            .collect()
    }

    /// Leases until `want` rows came (a group member gets its partitions
    /// after joining).
    async fn take(s: &KafkaQueues, q: PullPlace, want: usize, token: &str) -> Vec<Leased> {
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut got = vec![];
        while got.len() < want && Instant::now() < deadline {
            got.extend(
                s.lease(
                    q,
                    Parts::All,
                    want - got.len(),
                    1 << 20,
                    Duration::ZERO,
                    token,
                )
                .await
                .unwrap(),
            );
        }
        got
    }

    /// Without share groups, a consumer group splits the partitions; acks
    /// go to the ledger out of order, and a new reader starts after what
    /// was acknowledged.
    #[tokio::test]
    async fn without_share_groups_partitions_are_split() {
        let Some((a, b, _dropped)) = super::super::store_kafka::tests::pair() else {
            return;
        };
        for s in [&a, &b] {
            s.pulls.share_groups.set(false).unwrap();
        }
        let q = a
            .open_pull("scene", "node", &PullMode::Shared)
            .await
            .unwrap();
        a.append(q, (1..=5).map(row).collect()).await.unwrap();
        let first = take(&a, q, 5, "ta").await;
        assert_eq!(bodies(&first), ["1", "2", "3", "4", "5"]);
        assert_eq!(a.depth(q).await.unwrap().0, 5);

        // Out of order: 3 acknowledged first, then 1; 2 released.
        a.ack(q, &[first[2].seq], "ta").await.unwrap();
        a.ack(q, &[first[0].seq], "ta").await.unwrap();
        assert_eq!(a.depth(q).await.unwrap().0, 3);
        a.release(q, &[(first[1].seq, 1)], "ta").await.unwrap();
        let again = take(&a, q, 1, "ta").await;
        assert_eq!(bodies(&again), ["2"]);
        assert_eq!(
            again[0].event.as_ref().unwrap().attempt,
            2,
            "delivered twice"
        );

        // Another instance starts after the acknowledged prefix and skips
        // the acknowledged row beyond it.
        a.close_pull(q).await;
        let rest = take(&b, q, 3, "tb").await;
        assert_eq!(bodies(&rest), ["2", "4", "5"]);
        b.ack(q, &rest.iter().map(|r| r.seq).collect::<Vec<_>>(), "tb")
            .await
            .unwrap();
        assert_eq!(b.depth(q).await.unwrap().0, 0);
        b.drop_pull(&[q]).await.unwrap();
    }
}
