//! Cool scenes' shared queues in NATS JetStream (`backend = "nats"`): one
//! stream per node queue, named for the scene and node
//! (`<stream_prefix>_p<hash>`, so every instance finds the same one), a
//! subject per partition (`<stream>.<part>`, dots for underscores; 0 for
//! all but keyed nodes). Shared: a durable work consumer (`work`) on every
//! subject; keyed: one per partition (`p<part>`), its fence in the ledger;
//! the broker's ack wait (`pull::VISIBILITY`) is every lease's visibility,
//! an extension says "still working". A row's attempt is the attempt it was
//! written with plus its deliveries since (the broker's count). An ack
//! deletes the message. Broadcast readers read through short-lived
//! consumers from their places, kept in the ledger; a trim purges what
//! every reader has read. Leases are held by the instance that took them:
//! another instance's ack, extension or release does nothing.

use super::broker::{self, PART, SIZE};
use super::ledger::{Claim, LedgerQueue};
use super::pull::{Leased, NewRow, Parts, PullBackend, PullPlace, PullQueue, VISIBILITY};
use super::store_nats::{NatsQueues, header, read_stream, subject, unavailable};
use async_nats::jetstream::{self, AckKind, consumer, stream};
use async_trait::async_trait;
use flwrs_core::nats::async_nats;
use flwrs_core::store::StoreError;
use futures_util::StreamExt;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::time::Duration;

/// The ledger's kind for pull queues (their mode is the node's, not the
/// queue's).
pub(super) const PULL_KIND: &str = "pull";

/// The leases an instance holds, by queue and seq: the token and the
/// delivered message (acked through it).
#[derive(Default)]
pub(crate) struct Pulls {
    held: Mutex<HashMap<(i64, i64), (String, jetstream::Message)>>,
    /// Pull queues' keys by place id.
    keys: Mutex<HashMap<i64, String>>,
}

/// A pull queue's stream: named for its scene and node.
fn pull_key(prefix: &str, scene: &str, node: &str) -> String {
    let digest = aws_lc_rs::digest::digest(
        &aws_lc_rs::digest::SHA256,
        format!("{scene}\n{node}").as_bytes(),
    );
    let hex: String = digest.as_ref()[..10]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("{prefix}_p{hex}")
}

fn place_of(key: &str) -> PullPlace {
    PullPlace {
        id: broker::collect_id(key),
        per_queue: true,
    }
}

impl NatsQueues {
    /// A pull queue's stream name, from this instance's map or the ledger.
    async fn key_of(&self, place: PullPlace) -> Result<String, StoreError> {
        if let Some(key) = self.pulls.keys.lock().get(&place.id) {
            return Ok(key.clone());
        }
        self.pull_queues().await?;
        self.pulls
            .keys
            .lock()
            .get(&place.id)
            .cloned()
            .ok_or_else(|| StoreError::NotFound)
    }

    async fn pull_stream(&self, key: &str) -> Result<stream::Stream, StoreError> {
        self.js()
            .await?
            .get_stream(key)
            .await
            .map_err(|e| unavailable(&self.name, e))
    }

    /// The durable consumer `name` on `filter`, made if missing.
    async fn worker(
        &self,
        stream: &stream::Stream,
        name: &str,
        filter: String,
    ) -> Result<consumer::Consumer<consumer::pull::Config>, StoreError> {
        stream
            .get_or_create_consumer(
                name,
                consumer::pull::Config {
                    durable_name: Some(name.to_string()),
                    filter_subject: filter,
                    ack_policy: consumer::AckPolicy::Explicit,
                    ack_wait: VISIBILITY,
                    max_ack_pending: -1,
                    max_deliver: -1,
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| unavailable(&self.name, e))
    }

    /// Up to `max` messages from `consumer` (the first whatever its size,
    /// the rest within `max_bytes`).
    async fn take(
        &self,
        consumer: &consumer::Consumer<consumer::pull::Config>,
        max: usize,
        max_bytes: usize,
    ) -> Result<Vec<jetstream::Message>, StoreError> {
        let mut out = vec![];
        let mut used = 0usize;
        while out.len() < max {
            let mut fetch =
                consumer
                    .fetch()
                    .max_messages(if out.is_empty() { 1 } else { max - out.len() });
            if !out.is_empty() {
                if used >= max_bytes {
                    break;
                }
                fetch = fetch.max_bytes(max_bytes - used);
            }
            let mut batch = fetch
                .messages()
                .await
                .map_err(|e| unavailable(&self.name, e))?;
            let before = out.len();
            // Past the byte limit the broker answers with a status, not
            // messages: the lease ends there.
            while let Some(Ok(m)) = batch.next().await {
                used += m.payload.len();
                out.push(m);
            }
            if out.len() == before || before > 0 {
                break;
            }
        }
        Ok(out)
    }

    /// Holds `messages` under `token`, and turns them into leased rows.
    fn hold(
        &self,
        place: PullPlace,
        token: &str,
        messages: Vec<jetstream::Message>,
    ) -> Vec<Leased> {
        let mut out = Vec::with_capacity(messages.len());
        let mut held = self.pulls.held.lock();
        for m in messages {
            let Ok(info) = m.info() else { continue };
            let seq = i64::try_from(info.stream_sequence).unwrap_or(i64::MAX);
            let deliveries = u32::try_from(info.delivered.max(1)).unwrap_or(u32::MAX);
            let size = header(m.headers.as_ref(), SIZE).unwrap_or(m.payload.len());
            let part = header(m.headers.as_ref(), PART).unwrap_or(0);
            let event = broker::event_of(&m.payload).map(|mut e| {
                e.attempt = e.attempt.saturating_add(deliveries - 1);
                e
            });
            held.insert((place.id, seq), (token.to_string(), m));
            out.push(Leased {
                seq,
                size,
                part,
                event,
            });
        }
        out
    }

    /// The messages of `seqs` held under `token`, taken off the books.
    fn release_held(&self, place: PullPlace, seqs: &[i64], token: &str) -> Vec<jetstream::Message> {
        let mut held = self.pulls.held.lock();
        seqs.iter()
            .filter_map(|seq| {
                let key = (place.id, *seq);
                (held.get(&key).is_some_and(|(t, _)| t == token))
                    .then(|| held.remove(&key).map(|(_, m)| m))
                    .flatten()
            })
            .collect()
    }
}

#[async_trait]
impl PullBackend for NatsQueues {
    async fn open_pull(
        &self,
        scene: &str,
        node: &str,
        _mode: &super::pull::PullMode,
    ) -> Result<PullPlace, StoreError> {
        let key = pull_key(&self.config.stream_prefix, scene, node);
        self.ledger()
            .await?
            .register(&LedgerQueue {
                store: self.name.clone(),
                key: key.clone(),
                scene: scene.to_string(),
                node: node.to_string(),
                kind: PULL_KIND.into(),
                owner: None,
            })
            .await?;
        self.js()
            .await?
            .get_or_create_stream(stream::Config {
                name: key.clone(),
                subjects: vec![format!("{}.*", subject(&key))],
                description: Some(format!(
                    "flwrs shared queue: store {}, scene {scene}, node {node}",
                    self.name
                )),
                storage: stream::StorageType::File,
                retention: stream::RetentionPolicy::Limits,
                num_replicas: self.config.replicas,
                allow_direct: true,
                ..Default::default()
            })
            .await
            .map_err(|e| unavailable(&self.name, e))?;
        let place = place_of(&key);
        self.pulls.keys.lock().insert(place.id, key);
        Ok(place)
    }

    async fn append(&self, queue: PullPlace, rows: Vec<NewRow>) -> Result<(), StoreError> {
        let key = self.key_of(queue).await?;
        let js = self.js().await?;
        let base = subject(&key);
        let mut acks = Vec::with_capacity(rows.len());
        for row in rows {
            let mut headers = async_nats::HeaderMap::new();
            headers.insert(SIZE, row.size.to_string().as_str());
            headers.insert(PART, row.part.to_string().as_str());
            let mut payload = Vec::with_capacity(4 + row.header.len() + row.event.len());
            payload.extend_from_slice(
                &u32::try_from(row.header.len())
                    .unwrap_or(u32::MAX)
                    .to_le_bytes(),
            );
            payload.extend_from_slice(&row.header);
            payload.extend_from_slice(&row.event);
            acks.push(
                js.publish_with_headers(format!("{base}.{}", row.part), headers, payload.into())
                    .await
                    .map_err(|e| unavailable(&self.name, e))?,
            );
        }
        for ack in acks {
            ack.await.map_err(|e| unavailable(&self.name, e))?;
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
        let key = self.key_of(queue).await?;
        let stream = self.pull_stream(&key).await?;
        let base = subject(&key);
        let mut messages = vec![];
        match parts {
            Parts::All => {
                let worker = self.worker(&stream, "work", format!("{base}.*")).await?;
                messages = self.take(&worker, max, max_bytes).await?;
            }
            Parts::Held(held) => {
                // Only partitions whose fence still stands at our epoch.
                let fences: HashMap<i64, i64> = self
                    .ledger()
                    .await?
                    .parts(&self.name, &key)
                    .await?
                    .into_iter()
                    .map(|p| (p.part, p.epoch))
                    .collect();
                let mut used = 0usize;
                for (part, epoch) in held {
                    if messages.len() >= max || (!messages.is_empty() && used >= max_bytes) {
                        break;
                    }
                    if fences.get(&i64::from(*part)).is_some_and(|e| e > epoch) {
                        continue;
                    }
                    let worker = self
                        .worker(&stream, &format!("p{part}"), format!("{base}.{part}"))
                        .await?;
                    let budget = if messages.is_empty() {
                        max_bytes
                    } else {
                        max_bytes - used
                    };
                    let got = self.take(&worker, max - messages.len(), budget).await?;
                    used += got.iter().map(|m| m.payload.len()).sum::<usize>();
                    messages.extend(got);
                }
            }
        }
        let mut leased = self.hold(queue, token, messages);
        leased.sort_by_key(|l| l.seq);
        Ok(leased)
    }

    async fn claim_parts(
        &self,
        queue: PullPlace,
        held: &[(u32, i64)],
    ) -> Result<Vec<u32>, StoreError> {
        let key = self.key_of(queue).await?;
        let ledger = self.ledger().await?;
        let mut refused = vec![];
        for (part, epoch) in held {
            if let Claim::Refused { .. } = ledger
                .claim(&self.name, &key, i64::from(*part), *epoch, -1)
                .await?
            {
                refused.push(*part);
            }
        }
        Ok(refused)
    }

    async fn open_reader(&self, queue: PullPlace, reader: &str) -> Result<i64, StoreError> {
        let key = self.key_of(queue).await?;
        let mut stream = self.pull_stream(&key).await?;
        let last = stream
            .info()
            .await
            .map_err(|e| unavailable(&self.name, e))?
            .state
            .last_sequence;
        self.ledger()
            .await?
            .open_reader(
                &self.name,
                &key,
                reader,
                i64::try_from(last).unwrap_or(i64::MAX),
            )
            .await
    }

    async fn read(
        &self,
        queue: PullPlace,
        after: i64,
        max: usize,
        max_bytes: usize,
    ) -> Result<Vec<Leased>, StoreError> {
        let key = self.key_of(queue).await?;
        let mut stream = self.pull_stream(&key).await?;
        stream
            .info()
            .await
            .map_err(|e| unavailable(&self.name, e))?;
        let rows = read_stream(&stream, &self.name, after.saturating_add(1), max, false).await?;
        let mut out = vec![];
        let mut used = 0usize;
        for r in rows {
            let size: usize = header(r.headers.as_ref(), SIZE).unwrap_or(r.payload.len());
            if !out.is_empty() && used + size > max_bytes {
                break;
            }
            used += size;
            out.push(Leased {
                seq: r.seq,
                size,
                part: header(r.headers.as_ref(), PART).unwrap_or(0),
                event: broker::event_of(&r.payload),
            });
        }
        Ok(out)
    }

    async fn confirm(&self, queue: PullPlace, reader: &str, seq: i64) -> Result<(), StoreError> {
        let key = self.key_of(queue).await?;
        self.ledger()
            .await?
            .confirm(&self.name, &key, reader, seq)
            .await
    }

    async fn trim(
        &self,
        queue: PullPlace,
        live: &[String],
        grace: Duration,
    ) -> Result<u64, StoreError> {
        let key = self.key_of(queue).await?;
        let ledger = self.ledger().await?;
        let mut readers = ledger.readers(&self.name, &key).await?;
        if !live.is_empty() {
            let gone: Vec<String> = readers
                .iter()
                .filter(|r| !live.contains(&r.reader) && Duration::from_millis(r.idle_ms) >= grace)
                .map(|r| r.reader.clone())
                .collect();
            if !gone.is_empty() {
                ledger.drop_readers(&self.name, &key, &gone).await?;
                readers.retain(|r| !gone.contains(&r.reader));
            }
        }
        let Some(min) = readers.iter().map(|r| r.place).min() else {
            return Ok(0);
        };
        let stream = self.pull_stream(&key).await?;
        let purged = stream
            .purge()
            .sequence(u64::try_from(min.saturating_add(1)).unwrap_or(0))
            .await
            .map_err(|e| unavailable(&self.name, e))?;
        Ok(purged.purged)
    }

    async fn extend(
        &self,
        queue: PullPlace,
        seqs: &[i64],
        token: &str,
        _visibility: Duration,
    ) -> Result<(), StoreError> {
        let messages: Vec<jetstream::Message> = {
            let held = self.pulls.held.lock();
            seqs.iter()
                .filter_map(|seq| {
                    held.get(&(queue.id, *seq))
                        .filter(|(t, _)| t == token)
                        .map(|(_, m)| m.clone())
                })
                .collect()
        };
        for m in messages {
            m.ack_with(AckKind::Progress)
                .await
                .map_err(|e| unavailable(&self.name, e))?;
        }
        Ok(())
    }

    async fn ack(&self, queue: PullPlace, seqs: &[i64], token: &str) -> Result<(), StoreError> {
        let messages = self.release_held(queue, seqs, token);
        if messages.is_empty() {
            return Ok(());
        }
        let key = self.key_of(queue).await?;
        let stream = self.pull_stream(&key).await?;
        for m in messages {
            let Ok(info) = m.info() else { continue };
            let seq = info.stream_sequence;
            // Refused when the lease ran out and someone else holds it now.
            if m.double_ack().await.is_err() {
                continue;
            }
            match stream.delete_message(seq).await {
                Ok(_) => {}
                Err(e) if super::store_nats::gone(&e) => {}
                Err(e) => return Err(unavailable(&self.name, e)),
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
        let seqs: Vec<i64> = rows.iter().map(|(seq, _)| *seq).collect();
        for m in self.release_held(queue, &seqs, token) {
            m.ack_with(AckKind::Nak(None))
                .await
                .map_err(|e| unavailable(&self.name, e))?;
        }
        Ok(())
    }

    async fn depth(&self, queue: PullPlace) -> Result<(u64, u64), StoreError> {
        let key = self.key_of(queue).await?;
        let mut stream = self.pull_stream(&key).await?;
        let state = &stream
            .info()
            .await
            .map_err(|e| unavailable(&self.name, e))?
            .state;
        Ok((state.messages, state.bytes))
    }

    async fn purge(&self, queue: PullPlace) -> Result<u64, StoreError> {
        let key = self.key_of(queue).await?;
        let stream = self.pull_stream(&key).await?;
        self.pulls.held.lock().retain(|(id, _), _| *id != queue.id);
        Ok(stream
            .purge()
            .await
            .map_err(|e| unavailable(&self.name, e))?
            .purged)
    }

    async fn pull_queues(&self) -> Result<Vec<PullQueue>, StoreError> {
        let queues: Vec<LedgerQueue> = self
            .ledger()
            .await?
            .queues(&self.name)
            .await?
            .into_iter()
            .filter(|q| q.kind == PULL_KIND)
            .collect();
        let mut keys = self.pulls.keys.lock();
        Ok(queues
            .into_iter()
            .map(|q| {
                let place = place_of(&q.key);
                keys.insert(place.id, q.key);
                PullQueue {
                    place,
                    scene: q.scene,
                    node: q.node,
                }
            })
            .collect())
    }

    async fn drop_pull(&self, queues: &[PullPlace]) -> Result<u64, StoreError> {
        let mut gone = 0;
        for place in queues {
            let Ok(key) = self.key_of(*place).await else {
                continue;
            };
            gone += self.destroy(&key).await?;
            self.pulls.keys.lock().remove(&place.id);
            self.pulls.held.lock().retain(|(id, _), _| id != &place.id);
        }
        Ok(gone)
    }
}
