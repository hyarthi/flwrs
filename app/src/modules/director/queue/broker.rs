//! What the broker backends (NATS, Kafka) share: how an event is put in a
//! message, how their streams and topics are named, and the collection ids
//! of their queues.

use super::codec::{decode, encode_header};
use super::ledger::{Claim, LedgerQueue, QueueLedger};
use super::store::{
    Fence, Fencing, LiveQueues, QueueId, Stored, StoredQueue, claimed, fenced, standing,
};
use crate::modules::hub::wire::DataEvent;
use flwrs_core::store::StoreError;

/// Message headers carrying a stored event's facts.
pub(crate) const SIZE: &str = "Flwrs-Size";
pub(crate) const SLOT: &str = "Flwrs-Slot";
pub(crate) const EPOCH: &str = "Flwrs-Epoch";
pub(crate) const PART: &str = "Flwrs-Part";

/// A message's payload: the event's `FrameHeader` (length-prefixed) and its
/// body.
pub(crate) fn payload(event: &DataEvent) -> Vec<u8> {
    let header = encode_header(event);
    let mut out = Vec::with_capacity(4 + header.len() + event.body.len());
    out.extend_from_slice(
        &u32::try_from(header.len())
            .unwrap_or(u32::MAX)
            .to_le_bytes(),
    );
    out.extend_from_slice(&header);
    out.extend_from_slice(&event.body);
    out
}

/// What a broker's message limit is checked against for `event`: its
/// stored payload ([`payload`]) and room for the message's own headers and
/// framing ([`MESSAGE_OVERHEAD`]).
pub(crate) fn stored_len(event: &DataEvent) -> usize {
    4 + encode_header(event).len() + event.body.len() + MESSAGE_OVERHEAD
}

/// Room for a broker message's headers (`Flwrs-*`, NATS' or a Kafka
/// record's) and framing beside its payload.
pub(crate) const MESSAGE_OVERHEAD: usize = 1024;

/// A broker's message limit, learnt once connected: `known` the smallest
/// seen; a WARN once when it's below `[hub] max_event_bytes`.
#[derive(Default)]
pub(crate) struct Limit(std::sync::atomic::AtomicUsize);

impl Limit {
    pub(crate) fn get(&self) -> Option<usize> {
        let n = self.0.load(std::sync::atomic::Ordering::Relaxed);
        (n > 0).then_some(n)
    }

    pub(crate) fn known(&self, store: &str, limit: usize) {
        use std::sync::atomic::Ordering::Relaxed;
        if limit == 0 {
            return;
        }
        let before = self.0.load(Relaxed);
        if before != 0 && before <= limit {
            return;
        }
        self.0.store(limit, Relaxed);
        let hub = crate::modules::hub::max_event_bytes();
        if let Some(hub) = hub
            && limit < hub + MESSAGE_OVERHEAD
        {
            log::warn!(
                "Queue store \"{store}\" takes messages up to {limit} bytes, below [hub] max_event_bytes ({hub}): larger events for its queues are dropped as oversized (raise the broker's limit, or lower [hub] max_event_bytes or the nodes' runtime.queue.max_event_bytes)"
            );
        }
    }
}

/// The event back from a payload (`None`: it can't be read).
pub(crate) fn event_of(payload: &[u8]) -> Option<DataEvent> {
    let len = usize::try_from(u32::from_le_bytes(payload.get(..4)?.try_into().ok()?)).ok()?;
    let header = payload.get(4..4 + len)?;
    let body = payload.get(4 + len..)?;
    decode(header, body.to_vec())
}

/// A new queue's name: the store's prefix and a ULID (lowercase), so names
/// sort by when they were made.
pub(crate) fn new_key(prefix: &str) -> String {
    format!(
        "{prefix}_{}",
        ulid::Ulid::generate().to_string().to_lowercase()
    )
}

/// A queue's id in collection lists ([`super::store::StoredQueue::id`]):
/// its key's hash, so the second step finds exactly what the first listed.
pub(crate) fn collect_id(key: &str) -> i64 {
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, key.as_bytes());
    i64::from_le_bytes(digest.as_ref()[..8].try_into().expect("8 bytes")) & i64::MAX
}

/// Scenes' fences per slot, kept in the ledger (as the database stores keep
/// theirs in `slot_fences`): each scene a ledger entry `fence:<scene>`
/// (kind `fence`) whose parts are its slots. Raised when a scene's queues
/// are prepared, opened or purged, checked before every write.
pub(crate) struct Fences<'a> {
    pub store: &'a str,
    pub ledger: &'a dyn QueueLedger,
}

pub(crate) const FENCE_KIND: &str = "fence";

pub(crate) fn fence_key(scene: &str) -> String {
    format!("fence:{scene}")
}

impl Fences<'_> {
    /// The scene's fences now, by slot.
    pub async fn of(&self, scene: &str) -> Result<Vec<(i32, i64)>, StoreError> {
        Ok(self
            .ledger
            .parts(self.store, &fence_key(scene))
            .await?
            .into_iter()
            .map(|p| (i32::try_from(p.part).unwrap_or(i32::MAX), p.epoch))
            .collect())
    }

    /// Raises the fences `fencing` names ([`Fencing::Epoch`]: every slot
    /// the scene has one for, 0 at least), or refuses if one is higher.
    pub async fn raise(&self, scene: &str, fencing: &Fencing) -> Result<(), StoreError> {
        let wanted = match fencing {
            Fencing::Held(_) => fencing.held(),
            Fencing::Epoch(epoch) => {
                let mut slots: Vec<i32> =
                    self.of(scene).await?.into_iter().map(|(s, _)| s).collect();
                if !slots.contains(&0) {
                    slots.push(0);
                }
                slots.into_iter().map(|s| (s, *epoch)).collect()
            }
        };
        self.raise_slots(scene, &wanted).await
    }

    /// Raises the fences of `slots` to their epochs.
    pub async fn raise_slots(&self, scene: &str, slots: &[(i32, i64)]) -> Result<(), StoreError> {
        if slots.is_empty() {
            return Ok(());
        }
        if let Some((slot, epoch)) = slots.iter().find(|(_, e)| *e < 1) {
            return Err(fenced(scene, *slot, *epoch, None));
        }
        let key = fence_key(scene);
        self.ledger
            .register(&LedgerQueue {
                store: self.store.to_string(),
                key: key.clone(),
                scene: scene.to_string(),
                node: String::new(),
                kind: FENCE_KIND.into(),
                owner: None,
            })
            .await?;
        let mut now = vec![];
        for (slot, epoch) in slots {
            match self
                .ledger
                .claim(self.store, &key, i64::from(*slot), *epoch, -1)
                .await?
            {
                Claim::Taken(row) => now.push((*slot, row.epoch)),
                Claim::Refused { theirs } => now.push((*slot, theirs)),
            }
        }
        claimed(scene, slots, &now)
    }

    /// Before a write: the fences of `slots` still stand at their epochs.
    pub async fn check(&self, scene: &str, slots: &[(i32, i64)]) -> Result<(), StoreError> {
        if slots.is_empty() {
            return Ok(());
        }
        standing(scene, slots, &self.of(scene).await?)
    }

    /// Every fence, as `(scene, slot, epoch)` (collection's list).
    pub async fn listed(&self) -> Result<Vec<(String, i32, i64)>, StoreError> {
        let mut out = vec![];
        for q in self.ledger.queues(self.store).await? {
            if q.kind == FENCE_KIND {
                for (slot, epoch) in self.of(&q.scene).await? {
                    out.push((q.scene.clone(), slot, epoch));
                }
            }
        }
        out.sort();
        Ok(out)
    }

    /// Collection: drops the scenes' fences that still stand exactly as
    /// listed (one raised since stays).
    pub async fn collect(&self, listed: &[(String, i32, i64)]) -> Result<(), StoreError> {
        let mut scenes: Vec<&str> = listed.iter().map(|(s, _, _)| s.as_str()).collect();
        scenes.dedup();
        for scene in scenes {
            let mut was: Vec<(i32, i64)> = listed
                .iter()
                .filter(|(s, _, _)| s == scene)
                .map(|(_, slot, epoch)| (*slot, *epoch))
                .collect();
            was.sort();
            let mut now = self.of(scene).await?;
            now.sort();
            if now == was {
                self.forget(scene).await?;
            }
        }
        Ok(())
    }

    /// A scene's fences go (it's gone).
    pub async fn forget(&self, scene: &str) -> Result<(), StoreError> {
        self.ledger.forget(self.store, &[fence_key(scene)]).await
    }
}

/// The slots a queue checks before writes other than appends: those held
/// (or the scene's one epoch).
pub(crate) fn held_slots(fence: &Fence) -> Vec<(i32, i64)> {
    match fence {
        None => vec![],
        Some(Fencing::Epoch(epoch)) => vec![(0, *epoch)],
        Some(f) => f.held(),
    }
}

/// What the shared queue-backend logic needs of a broker store: its name,
/// its ledger, and its streams (NATS) or topics (Kafka) by key.
#[async_trait::async_trait]
pub(crate) trait Streams: Send + Sync {
    fn store(&self) -> &str;
    async fn ledger(&self) -> Result<std::sync::Arc<dyn QueueLedger>, StoreError>;
    /// Deletes a queue's stream or topic and forgets it; how many rows went.
    async fn destroy(&self, key: &str) -> Result<u64, StoreError>;
    /// Whether a queue holds nothing (one gone counts as empty).
    async fn is_empty(&self, key: &str) -> bool;
}

/// Raises the scene's fences `fence` names (nothing without one).
pub(crate) async fn raise(s: &dyn Streams, scene: &str, fence: &Fence) -> Result<(), StoreError> {
    let Some(fencing) = fence else {
        return Ok(());
    };
    let ledger = s.ledger().await?;
    Fences {
        store: s.store(),
        ledger: ledger.as_ref(),
    }
    .raise(scene, fencing)
    .await
}

/// [`QueueBackend::claim_slots`](super::store::QueueBackend::claim_slots).
pub(crate) async fn claim_slots(
    s: &dyn Streams,
    scene: &str,
    slots: &[(i32, i64)],
) -> Result<(), StoreError> {
    let ledger = s.ledger().await?;
    Fences {
        store: s.store(),
        ledger: ledger.as_ref(),
    }
    .raise_slots(scene, slots)
    .await
}

/// The ledger's durable queues of a node (or a scene), oldest first.
pub(crate) async fn durable_of(
    s: &dyn Streams,
    scene: &str,
    node: Option<&str>,
) -> Result<Vec<LedgerQueue>, StoreError> {
    let mut queues: Vec<_> = s
        .ledger()
        .await?
        .queues(s.store())
        .await?
        .into_iter()
        .filter(|q| q.kind == DURABLE_KIND && q.scene == scene)
        .filter(|q| node.is_none_or(|n| q.node == n))
        .collect();
    queues.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(queues)
}

pub(crate) const DURABLE_KIND: &str = "durable";

/// At director start: what no live queue owns goes (durable queues of gone
/// nodes, fences of gone scenes; pull queues have a collection of their
/// own).
pub(crate) async fn collect_garbage(s: &dyn Streams, live: &LiveQueues) {
    let Ok(ledger) = s.ledger().await else {
        return;
    };
    let Ok(queues) = ledger.queues(s.store()).await else {
        return;
    };
    for q in queues {
        let gone = match q.kind.as_str() {
            FENCE_KIND if !live.contains_key(&q.scene) => {
                ledger.forget(s.store(), std::slice::from_ref(&q.key)).await
            }
            DURABLE_KIND if !live.get(&q.scene).is_some_and(|n| n.contains(&q.node)) => {
                s.destroy(&q.key).await.map(drop)
            }
            _ => Ok(()),
        };
        if let Err(e) = gone {
            log::warn!("store \"{}\": {}: {e}", s.store(), q.key);
        }
    }
}

/// Cluster mode's collection, first step: durable queues and fences.
pub(crate) async fn stored(s: &dyn Streams) -> Result<Stored, StoreError> {
    let ledger = s.ledger().await?;
    let mut queues = vec![];
    for q in ledger.queues(s.store()).await? {
        if q.kind != DURABLE_KIND {
            continue;
        }
        queues.push(StoredQueue {
            id: collect_id(&q.key),
            empty: s.is_empty(&q.key).await,
            scene: q.scene,
            node: q.node,
            durable: true,
            owner: q.owner,
        });
    }
    let fences = Fences {
        store: s.store(),
        ledger: ledger.as_ref(),
    }
    .listed()
    .await?;
    Ok(Stored { queues, fences })
}

/// Cluster mode's collection, second step.
pub(crate) async fn collect(
    s: &dyn Streams,
    queues: &[StoredQueue],
    fences: &[(String, i32, i64)],
) -> Result<u64, StoreError> {
    let ids: std::collections::HashSet<i64> = queues.iter().map(|q| q.id).collect();
    let ledger = s.ledger().await?;
    let mut gone = 0;
    for q in ledger.queues(s.store()).await? {
        if q.kind == DURABLE_KIND && ids.contains(&collect_id(&q.key)) {
            gone += s.destroy(&q.key).await?;
        }
    }
    Fences {
        store: s.store(),
        ledger: ledger.as_ref(),
    }
    .collect(fences)
    .await?;
    Ok(gone)
}

/// Before a scene starts: its fences raised, durable queues of nodes no
/// longer durable dropped.
pub(crate) async fn prepare_scene(
    s: &dyn Streams,
    scene: &str,
    durable: &std::collections::HashSet<String>,
    fence: &Fence,
) -> Result<(), StoreError> {
    raise(s, scene, fence).await?;
    for q in durable_of(s, scene, None).await? {
        if !durable.contains(&q.node) {
            s.destroy(&q.key).await?;
        }
    }
    Ok(())
}

/// A purge: the fences raised first, then a node's (or the scene's)
/// durable queues dropped.
pub(crate) async fn drop_stored(
    s: &dyn Streams,
    scene: &str,
    node: Option<&str>,
    fence: &Fence,
) -> Result<u64, StoreError> {
    raise(s, scene, fence).await?;
    let mut gone = 0;
    for q in durable_of(s, scene, node).await? {
        gone += s.destroy(&q.key).await?;
    }
    Ok(gone)
}

/// A scene is gone: its queues and fences go.
pub(crate) async fn remove_scene(s: &dyn Streams, scene: &str) {
    let Ok(ledger) = s.ledger().await else {
        return;
    };
    let Ok(queues) = ledger.queues(s.store()).await else {
        return;
    };
    for q in queues.into_iter().filter(|q| q.scene == scene) {
        let gone = if q.kind == FENCE_KIND {
            ledger.forget(s.store(), std::slice::from_ref(&q.key)).await
        } else {
            s.destroy(&q.key).await.map(drop)
        };
        if let Err(e) = gone {
            log::warn!("store \"{}\": {}: {e}", s.store(), q.key);
        }
    }
}

/// The node's queue to open: with `adopt`, its earliest stored one (and
/// the newer ones, to merge in); else, or with none, a new one registered.
pub(crate) async fn queue_to_open(
    s: &dyn Streams,
    prefix: &str,
    queue: &QueueId,
    adopt: bool,
) -> Result<(String, Vec<LedgerQueue>), StoreError> {
    let earlier: Vec<LedgerQueue> = if adopt {
        durable_of(s, &queue.scene, Some(&queue.node))
            .await?
            .into_iter()
            .filter(|q| !queue.spread || q.owner == queue.owner)
            .collect()
    } else {
        vec![]
    };
    Ok(match earlier.split_first() {
        Some((first, rest)) => (first.key.clone(), rest.to_vec()),
        None => {
            let key = new_key(prefix);
            s.ledger()
                .await?
                .register(&LedgerQueue {
                    store: s.store().to_string(),
                    key: key.clone(),
                    scene: queue.scene.clone(),
                    node: queue.node.clone(),
                    kind: DURABLE_KIND.into(),
                    owner: queue.owner.clone(),
                })
                .await?;
            (key, vec![])
        }
    })
}

/// The node's other durable queues whose slots a queue adopts (other
/// owners').
pub(crate) async fn others_of(
    s: &dyn Streams,
    scene: &str,
    node: &str,
    key: &str,
    owner: &Option<String>,
) -> Result<Vec<LedgerQueue>, StoreError> {
    Ok(durable_of(s, scene, Some(node))
        .await?
        .into_iter()
        .filter(|q| q.key != key && &q.owner != owner)
        .collect())
}

/// A refused open of a spill queue: brokers hold durable queues only.
pub(crate) fn no_spill(store: &str) -> StoreError {
    StoreError::Refused(format!(
        "store \"{store}\" is a message broker: spill queues need a database or file store"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payloads_round_trip() {
        let event = DataEvent {
            body: b"hello".to_vec().into(),
            attempt: 3,
            ..Default::default()
        };
        let back = event_of(&payload(&event)).unwrap();
        assert_eq!(&back.body[..], b"hello");
        assert_eq!(back.attempt, 3);
        assert!(event_of(b"\xff\xff\xff\xff").is_none());
        assert!(event_of(b"").is_none());
    }

    #[test]
    fn keys_sort_and_ids_are_stable() {
        let a = new_key("flwrs");
        std::thread::sleep(std::time::Duration::from_millis(2));
        let b = new_key("flwrs");
        assert!(a < b && a.starts_with("flwrs_"));
        assert_eq!(collect_id(&a), collect_id(&a));
        assert!(collect_id(&a) >= 0);
    }
}
