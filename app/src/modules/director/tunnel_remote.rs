//! Push tunnels across instances (cluster mode).
//!
//! A tunnel sink's subscribers are the tunnel sources with its broadcast id
//! in enabled scenes that are placed somewhere (`cluster::assignment`). The
//! sink's instance keeps an **outbound queue** per subscriber, configured
//! like the sink's own queue (kind, limits, store), and its publisher puts
//! each event into the outbound queue of every subscriber that doesn't run
//! here right now (those that do get it in their subscription queue as on a
//! single server). A **sender** per outbound queue takes its events to the
//! subscriber wherever it runs: into its subscription queue when it runs
//! here, else to the instance holding its scene's lease, over the internal
//! channel (`POST /api/tunnels/by-id/{id}/deliver`, answered only to another
//! instance), which stores them in the source's subscription queue before
//! it answers. A subscriber that runs nowhere now (moving, restarting) has
//! its events held, within its queue's limits; one that stops being a
//! subscriber (disabled, placed nowhere, removed) loses its queue.
//!
//! Outbound queues live under a scene id of their own,
//! `~<sink scene>/<sink node>`, with node ids `<source scene>/<source
//! node>`, written under the sink scene's lease epoch; a durable one is
//! adopted by the sink's next start, wherever that is.

use super::queue::store::{Fence, QueueBackend};
use super::queue::{NodeQueue, Pushed, Queued};
use super::tunnel::{HeldSubscriber, SubscriberKey, Tunnels};
use crate::modules::hub::wire::DataEvent;
use crate::modules::rate_limit::RateLimit;
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Outbound queues' scene ids start with this.
pub(crate) const SCENE_PREFIX: &str = "~";

/// How often the subscribers are read again (scene changes and placement
/// changes wake it sooner).
const REFRESH_EVERY: Duration = Duration::from_secs(2);
/// Before a sender tries again a subscriber that didn't take its events.
const RETRY_DELAY: Duration = Duration::from_secs(1);
/// At most this many events per delivery.
const BATCH: usize = 256;
/// At most this many bytes per delivery.
const BATCH_BYTES: usize = 4 * 1024 * 1024;
/// How long a delivery to another instance may take.
const DELIVER_TIMEOUT: Duration = Duration::from_secs(30);

/// The scene id of a sink node's outbound queues.
pub(crate) fn queue_scene(sink_scene: &str, sink_node: &str) -> String {
    format!("{SCENE_PREFIX}{sink_scene}/{sink_node}")
}

/// The node id of a subscriber's outbound queue.
pub(crate) fn queue_node(key: &SubscriberKey) -> String {
    format!("{}/{}", key.0, key.1)
}

/// An outbound queue's ids back: (sink scene, sink node) and the
/// subscriber; `None` for other queues.
pub(crate) fn parse(scene: &str, node: &str) -> Option<((String, String), SubscriberKey)> {
    let (sink_scene, sink_node) = scene.strip_prefix(SCENE_PREFIX)?.split_once('/')?;
    let (scene_id, node_id) = node.split_once('/')?;
    Some((
        (sink_scene.to_string(), sink_node.to_string()),
        (scene_id.to_string(), node_id.to_string()),
    ))
}

/// One subscriber's outbound queue and its figures.
struct Entry {
    queue: Arc<NodeQueue>,
    /// Where it was delivered last (an instance id).
    instance: Arc<Mutex<Option<String>>>,
    sent: Arc<AtomicU64>,
    stop: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

/// A push sink's outbound queues (cluster mode). Cheap to clone.
#[derive(Clone, Default)]
pub(crate) struct Outbound {
    entries: Arc<Mutex<BTreeMap<SubscriberKey, Entry>>>,
}

impl Outbound {
    /// Every subscriber's queue.
    pub(crate) fn queues(&self) -> Vec<(SubscriberKey, Arc<NodeQueue>)> {
        self.entries
            .lock()
            .iter()
            .map(|(k, e)| (k.clone(), e.queue.clone()))
            .collect()
    }

    /// Events waiting in every outbound queue.
    pub(crate) fn pending(&self) -> u64 {
        self.entries
            .lock()
            .values()
            .map(|e| waiting(&e.queue))
            .sum()
    }

    pub(crate) fn report(&self) -> Vec<HeldSubscriber> {
        self.entries
            .lock()
            .iter()
            .map(|((scene_id, node_id), e)| HeldSubscriber {
                scene_id: scene_id.clone(),
                node_id: node_id.clone(),
                instance_id: e.instance.lock().clone(),
                queued: waiting(&e.queue),
                sent: e.sent.load(Ordering::Relaxed),
            })
            .collect()
    }
}

/// Events a queue holds, in memory, on disk or on their way.
fn waiting(queue: &NodeQueue) -> u64 {
    let s = queue.stats();
    if s.durable {
        s.disk_len.max(s.len as u64)
    } else {
        s.len as u64 + s.disk_len + s.in_flight
    }
}

/// Makes a subscriber's outbound queue (`adopt`: a durable one takes over
/// what's stored for it).
pub(super) type MakeQueue = Box<dyn Fn(&SubscriberKey, bool) -> Arc<NodeQueue> + Send + Sync>;

/// A push sink's outbound side, kept up to date with its subscribers.
pub(super) struct Manager {
    pub tag: String,
    pub broadcast_id: String,
    pub sink_scene: String,
    pub sink_node: String,
    pub outbound: Outbound,
    pub tunnels: Tunnels,
    pub make_queue: MakeQueue,
    /// The sink queue's store and whether its queues are durable (`None`:
    /// memory queues).
    pub store: Option<(Arc<dyn QueueBackend>, bool)>,
    pub fence: Fence,
    pub stop: CancellationToken,
}

/// The subscribers placed somewhere, by the scene service and the
/// assignments; `None` when they can't be read now.
async fn subscribers(broadcast_id: &str) -> Option<HashSet<SubscriberKey>> {
    let all = match crate::modules::scene::service()
        .push_subscribers(broadcast_id)
        .await
    {
        Ok(all) => all,
        Err(err) => {
            log::debug!("Tunnel {broadcast_id}: can't read its subscribers: {err}");
            return None;
        }
    };
    Some(
        all.into_iter()
            .filter(|(scene, _)| {
                matches!(
                    crate::modules::cluster::assignment(scene),
                    Some((Some(_), _))
                )
            })
            .collect(),
    )
}

/// Runs until `stop`: subscribers' queues opened as they come and dropped
/// as they go; at the end every sender stops and every queue is finished
/// (kept, for a durable one).
pub(super) async fn manage(m: Manager) {
    let mut changes = crate::modules::scene::service().changes();
    let mut placement = crate::modules::cluster::assignments_changed();
    let mut first = true;
    loop {
        if let Some(wanted) = subscribers(&m.broadcast_id).await {
            if first {
                first = false;
                prepare(&m, &wanted).await;
            }
            update(&m, &wanted).await;
        }
        tokio::select! {
            _ = m.stop.cancelled() => break,
            _ = changes.changed() => {}
            _ = async {
                match placement.as_mut() {
                    Some(p) => { let _ = p.changed().await; }
                    None => std::future::pending().await,
                }
            } => {}
            _ = tokio::time::sleep(REFRESH_EVERY) => {}
        }
    }
    let entries = std::mem::take(&mut *m.outbound.entries.lock());
    for (_, entry) in entries {
        finish(entry, false).await;
    }
}

/// Before the first queues open: what an earlier run left of subscribers
/// that aren't any more goes (durable ones that are adopt theirs).
async fn prepare(m: &Manager, wanted: &HashSet<SubscriberKey>) {
    let Some((store, durable)) = &m.store else {
        return;
    };
    let keep: HashSet<String> = if *durable {
        wanted.iter().map(queue_node).collect()
    } else {
        HashSet::new()
    };
    let scene = queue_scene(&m.sink_scene, &m.sink_node);
    if let Err(err) = store.prepare_scene(&scene, &keep, m.fence.clone()).await {
        log::warn!("{} couldn't prepare its subscribers' queues: {err}", m.tag);
    }
}

async fn update(m: &Manager, wanted: &HashSet<SubscriberKey>) {
    let (gone, new): (Vec<Entry>, Vec<SubscriberKey>) = {
        let mut entries = m.outbound.entries.lock();
        let gone_keys: Vec<SubscriberKey> = entries
            .keys()
            .filter(|k| !wanted.contains(*k))
            .cloned()
            .collect();
        let gone = gone_keys.iter().filter_map(|k| entries.remove(k)).collect();
        let new = wanted
            .iter()
            .filter(|k| !entries.contains_key(*k))
            .cloned()
            .collect();
        (gone, new)
    };
    for entry in gone {
        let dropped = waiting(&entry.queue);
        if dropped > 0 {
            log::info!(
                "{} a subscriber went (disabled, removed or placed nowhere): {dropped} event(s) held for it dropped",
                m.tag
            );
        }
        finish(entry, true).await;
    }
    for key in new {
        let queue = (m.make_queue)(&key, true);
        let (stop, sent, instance) = (
            CancellationToken::new(),
            Arc::new(AtomicU64::new(0)),
            Arc::new(Mutex::new(None)),
        );
        let task = tokio::spawn(send(Sender {
            tag: m.tag.clone(),
            broadcast_id: m.broadcast_id.clone(),
            key: key.clone(),
            queue: queue.clone(),
            tunnels: m.tunnels.clone(),
            sent: sent.clone(),
            instance: instance.clone(),
            stop: stop.clone(),
        }));
        m.outbound.entries.lock().insert(
            key,
            Entry {
                queue,
                instance,
                sent,
                stop,
                task,
            },
        );
    }
}

async fn finish(entry: Entry, remove: bool) {
    entry.stop.cancel();
    let _ = entry.task.await;
    entry.queue.close();
    entry.queue.finish(remove).await;
}

/// Takes one subscriber's held events to it.
struct Sender {
    tag: String,
    broadcast_id: String,
    key: SubscriberKey,
    queue: Arc<NodeQueue>,
    tunnels: Tunnels,
    sent: Arc<AtomicU64>,
    instance: Arc<Mutex<Option<String>>>,
    stop: CancellationToken,
}

/// Where a subscriber's events go now.
enum Target {
    Here(Arc<NodeQueue>),
    There(crate::modules::cluster::forward::Peer),
    Nowhere,
}

async fn send(s: Sender) {
    let warned = RateLimit::new(Duration::from_secs(60));
    loop {
        let first = tokio::select! {
            _ = s.stop.cancelled() => return,
            item = s.queue.pop() => item,
        };
        let Some(first) = first else {
            return; // closed
        };
        let mut batch: Vec<Queued> = vec![first];
        let mut bytes = batch[0].size;
        while batch.len() < BATCH && bytes < BATCH_BYTES {
            match tokio::time::timeout(Duration::ZERO, s.queue.pop()).await {
                Ok(Some(item)) => {
                    bytes += item.size;
                    batch.push(item);
                }
                _ => break,
            }
        }
        s.queue.set_in_flight(batch.len());
        let target = match s.tunnels.local(&s.broadcast_id, &s.key) {
            Some(queue) => Target::Here(queue),
            None => match crate::modules::cluster::scene_peer(&s.key.0).await {
                Some(peer) => Target::There(peer),
                None => Target::Nowhere,
            },
        };
        let outcome = match target {
            Target::Here(queue) => {
                *s.instance.lock() = crate::modules::cluster::instance_id().map(str::to_string);
                let events: Vec<(DataEvent, usize)> =
                    batch.iter().map(|q| (q.event.clone(), q.size)).collect();
                store_in(&queue, events).await;
                Ok(())
            }
            Target::There(peer) => {
                *s.instance.lock() = Some(peer.instance_id.clone());
                deliver(&peer, &s.broadcast_id, &s.key, &batch).await
            }
            Target::Nowhere => Err(None),
        };
        match outcome {
            Ok(()) => {
                s.sent.fetch_add(batch.len() as u64, Ordering::Relaxed);
                for item in batch {
                    s.queue.delivered(item);
                }
            }
            Err(why) => {
                if let Some(why) = why
                    && warned.allow()
                {
                    log::warn!(
                        "{} couldn't deliver to {}/{} (held, tried again): {why}",
                        s.tag,
                        s.key.0,
                        s.key.1
                    );
                }
                for item in batch.into_iter().rev() {
                    s.queue.requeue(item);
                }
                s.queue.set_in_flight(0);
                tokio::select! {
                    _ = s.stop.cancelled() => return,
                    _ = tokio::time::sleep(RETRY_DELAY) => {}
                }
            }
        }
        s.queue.set_in_flight(0);
    }
}

/// Puts events into a subscription queue (a full one drops them, by its
/// policy), returning once a durable one has stored them.
pub(crate) async fn store_in(queue: &NodeQueue, events: Vec<(DataEvent, usize)>) -> usize {
    let mut tickets = vec![];
    let mut dropped = 0;
    for (event, size) in events {
        let (pushed, ticket) = queue.push_tracked(event, size).await;
        if let Some(ticket) = ticket {
            tickets.push(ticket);
        }
        if let Pushed::Dropped(_) = pushed {
            dropped += 1;
        }
    }
    for ticket in tickets {
        queue.committed(ticket).await;
    }
    dropped
}

/// Sends a batch to the instance running the subscriber. `Err(None)`: it
/// doesn't run it there now (held quietly).
async fn deliver(
    peer: &crate::modules::cluster::forward::Peer,
    broadcast_id: &str,
    key: &SubscriberKey,
    batch: &[Queued],
) -> Result<(), Option<String>> {
    let body = encode_batch(batch.iter().map(|q| (&q.event, q.size)));
    let query: String = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("scene_id", &key.0)
        .append_pair("node_id", &key.1)
        .finish();
    let id: String = url::form_urlencoded::byte_serialize(broadcast_id.as_bytes()).collect();
    let path = format!("/api/tunnels/by-id/{id}/deliver?{query}");
    let uri: axum::http::Uri = path.parse().map_err(|e| Some(format!("{e}")))?;
    let request = axum::http::Request::builder()
        .method(axum::http::Method::POST)
        .uri(uri.clone())
        .header(axum::http::header::CONTENT_TYPE, "application/octet-stream")
        .body(axum::body::Body::from(body))
        .map_err(|e| Some(e.to_string()))?;
    let call = crate::modules::cluster::forward::call(peer, uri, request);
    let response = tokio::time::timeout(DELIVER_TIMEOUT, call)
        .await
        .map_err(|_| Some(format!("{} didn't answer in time", peer.instance_id)))?
        .map_err(|e| Some(format!("{}: {e}", peer.instance_id)))?;
    let status = response.status();
    let _ = axum::body::to_bytes(response.into_body(), 64 * 1024).await;
    if status.is_success() {
        Ok(())
    } else if status == axum::http::StatusCode::CONFLICT {
        Err(None) // not running there now
    } else {
        Err(Some(format!("{} answered {status}", peer.instance_id)))
    }
}

/// Events as a delivery's body: per event `size` (u64 BE), the stored
/// header's length (u32 BE) and the header, the body's length (u32 BE) and
/// the body.
pub(crate) fn encode_batch<'a>(events: impl Iterator<Item = (&'a DataEvent, usize)>) -> Vec<u8> {
    let mut out = vec![];
    for (event, size) in events {
        let header = super::queue::codec::encode_header(event);
        out.extend_from_slice(&(size as u64).to_be_bytes());
        out.extend_from_slice(&(header.len() as u32).to_be_bytes());
        out.extend_from_slice(&header);
        out.extend_from_slice(&(event.body.len() as u32).to_be_bytes());
        out.extend_from_slice(&event.body);
    }
    out
}

/// A delivery's body back; `None` if it doesn't read.
pub(crate) fn decode_batch(mut bytes: &[u8]) -> Option<Vec<(DataEvent, usize)>> {
    fn take<'a>(bytes: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
        if bytes.len() < n {
            return None;
        }
        let (head, rest) = bytes.split_at(n);
        *bytes = rest;
        Some(head)
    }
    let mut out = vec![];
    while !bytes.is_empty() {
        let size = u64::from_be_bytes(take(&mut bytes, 8)?.try_into().ok()?);
        let len = u32::from_be_bytes(take(&mut bytes, 4)?.try_into().ok()?) as usize;
        let header = take(&mut bytes, len)?;
        let len = u32::from_be_bytes(take(&mut bytes, 4)?.try_into().ok()?) as usize;
        let body = take(&mut bytes, len)?.to_vec();
        let event = super::queue::codec::decode(header, body)?;
        out.push((event, usize::try_from(size).ok()?));
    }
    Some(out)
}

/// Garbage collection's view: whether an outbound queue still has its sink
/// and its subscriber, given every scene's live nodes.
pub(crate) fn outbound_is_live(
    scene: &str,
    node: &str,
    live: &HashMap<String, HashSet<String>>,
) -> Option<bool> {
    let ((sink_scene, sink_node), (scene_id, node_id)) = parse(scene, node)?;
    let has = |s: &str, n: &str| live.get(s).is_some_and(|nodes| nodes.contains(n));
    Some(has(&sink_scene, &sink_node) && has(&scene_id, &node_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::hub::wire::DataEvent;

    #[test]
    fn ids_round_trip() {
        let key = ("s2".to_string(), "n2".to_string());
        let scene = queue_scene("s1", "n1");
        assert_eq!(
            parse(&scene, &queue_node(&key)),
            Some((("s1".into(), "n1".into()), key))
        );
        assert_eq!(parse("s1", "n1"), None);
        let live: HashMap<String, HashSet<String>> = [
            ("s1".to_string(), ["n1".to_string()].into()),
            ("s2".to_string(), ["n2".to_string()].into()),
        ]
        .into();
        assert_eq!(outbound_is_live(&scene, "s2/n2", &live), Some(true));
        assert_eq!(outbound_is_live(&scene, "s2/gone", &live), Some(false));
        assert_eq!(outbound_is_live("s1", "n1", &live), None);
    }

    #[test]
    fn batches_round_trip() {
        let event = |n: u8| DataEvent {
            body: vec![n; usize::from(n)].into(),
            ..Default::default()
        };
        let events = [(event(1), 10), (event(0), 0), (event(200), 300)];
        let body = encode_batch(events.iter().map(|(e, s)| (e, *s)));
        let back = decode_batch(&body).unwrap();
        assert_eq!(back.len(), 3);
        for ((a, sa), (b, sb)) in events.iter().zip(&back) {
            assert_eq!((&a.body, sa), (&b.body, sb));
        }
        assert!(decode_batch(&body[..body.len() - 1]).is_none());
    }
}
