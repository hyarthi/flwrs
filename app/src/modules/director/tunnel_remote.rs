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
//! here, else to the instance holding its scene's lease (a cool scene's: the
//! node's own), over the internal
//! channel (purpose `tunnel`: one connection per peer, shared by every
//! sender to it, opened when first needed and closed after [`LINK_IDLE`]
//! idle), which stores them in the source's subscription queue before it
//! answers. A sender keeps up to [`WINDOW`] batches waiting for their
//! answers, which come in order. Once the other side refuses a batch for a
//! source (it doesn't run there now), it refuses every later one for that
//! source on the connection until the sender starts over (`fresh`): the
//! sender puts every batch waiting back into its queue, in order, so its
//! events never overtake each other. A subscriber that runs nowhere now (moving, restarting) has
//! its events held, within its queue's limits; one that stops being a
//! subscriber (disabled, placed nowhere, removed) loses its queue.
//!
//! Outbound queues live under a scene id of their own,
//! `~<sink scene>/<sink node>`, with node ids `<source scene>/<source
//! node>`, written under the sink scene's lease epoch (a cool scene's: the
//! sink's own, and always durable); a durable one is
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
/// Before a sender tries again a subscriber that didn't take its events.
const RETRY_DELAY: Duration = Duration::from_secs(1);
/// At most this many events per delivery.
const BATCH: usize = 256;
/// At most this many bytes per delivery.
const BATCH_BYTES: usize = 4 * 1024 * 1024;
/// How long a batch sent to another instance may wait for its answer.
const DELIVER_TIMEOUT: Duration = Duration::from_secs(30);
/// Batches a sender keeps waiting for their answers.
const WINDOW: usize = 8;
/// While batches wait for answers, how often the sender checks that the
/// source still runs where they went (a stalled instance whose scene moved
/// would keep them until [`DELIVER_TIMEOUT`]).
const RECHECK_EVERY: Duration = Duration::from_secs(1);
/// A link to a peer is closed after this long with nothing to send or
/// wait for.
const LINK_IDLE: Duration = Duration::from_secs(60);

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
#[derive(Clone)]
pub(crate) struct Outbound {
    entries: Arc<Mutex<BTreeMap<SubscriberKey, Entry>>>,
    /// Whether its subscribers have been looked up.
    known: Arc<tokio::sync::watch::Sender<bool>>,
}

impl Default for Outbound {
    fn default() -> Self {
        Self {
            entries: Default::default(),
            known: Arc::new(tokio::sync::watch::channel(false).0),
        }
    }
}

impl Outbound {
    /// Waits until its subscribers have been looked up once: what's
    /// published before would reach none of those elsewhere (a sink that
    /// just moved here, or another host of a partitioned scene).
    pub(crate) async fn known(&self) {
        let mut known = self.known.subscribe();
        let _ = known.wait_for(|k| *k).await;
    }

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
    /// A sink on several hosts (a partitioned scene): each host keeps queues
    /// of its own for its slots' events, which move with the slots.
    pub partition: Option<Arc<super::partition::Partition>>,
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
/// as they go, read again on scene changes (this instance's, and others'
/// from the change log: the assigner tells this instance when a scene
/// sharing the tunnel gains or loses it, or moves) and placement changes; at the end every sender stops and every queue is finished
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
            m.outbound.known.send_replace(true);
        }
        tokio::select! {
            _ = m.stop.cancelled() => break,
            // Nothing is published before they're known.
            _ = tokio::time::sleep(RETRY_DELAY), if first => {}
            _ = changes.changed() => {}
            _ = async {
                match placement.as_mut() {
                    Some(p) => { let _ = p.changed().await; }
                    None => std::future::pending().await,
                }
            } => {}
        }
    }
    let entries = std::mem::take(&mut *m.outbound.entries.lock());
    for (_, entry) in entries {
        leave(&m, &entry);
        finish(entry, false).await;
    }
}

/// Before the first queues open: what an earlier run left of subscribers
/// that aren't any more goes (durable ones that are adopt theirs).
async fn prepare(m: &Manager, wanted: &HashSet<SubscriberKey>) {
    if m.partition.is_some() {
        return; // other hosts may have queues there now
    }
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
        leave(m, &entry);
        finish(entry, true).await;
    }
    for key in new {
        let queue = (m.make_queue)(&key, true);
        if let Some(p) = &m.partition {
            p.add_fed(queue_scene(&m.sink_scene, &m.sink_node), queue.clone())
                .await;
        }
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

fn leave(m: &Manager, entry: &Entry) {
    if let Some(p) = &m.partition {
        p.remove_fed(&entry.queue);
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
    // Batches sent to a peer and waiting for their answers, oldest first.
    let mut waiting: std::collections::VecDeque<(Vec<Queued>, Answering)> = Default::default();
    // The peer they went to, and whether the next starts over there.
    let mut sending_to: Option<crate::modules::cluster::forward::Peer> = None;
    let mut fresh = true;
    let mut recheck = tokio::time::interval(RECHECK_EVERY);
    recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        // A batch to send: waited for only while nothing waits for an
        // answer (then the oldest answer is waited for at the same time).
        let room = waiting.len() < WINDOW;
        let next = tokio::select! {
            biased;
            _ = s.stop.cancelled() => {
                give_back(&s, &mut waiting);
                return;
            }
            answer = async {
                match waiting.front_mut() {
                    Some((_, answering)) => answering.answer().await,
                    None => std::future::pending().await,
                }
            } => Next::Answer(answer),
            _ = recheck.tick(), if !waiting.is_empty() => {
                let moved = match &sending_to {
                    Some(to) => crate::modules::cluster::tunnel_peer(&s.key.0, &s.key.1)
                        .await
                        .is_none_or(|now| now.instance_id != to.instance_id),
                    None => false,
                };
                if moved {
                    Next::Answer(Err(None))
                } else {
                    continue;
                }
            }
            item = s.queue.pop(), if room => match item {
                Some(item) => Next::Send(Box::new(item)),
                None => {
                    give_back(&s, &mut waiting);
                    return; // closed
                }
            },
        };
        match next {
            Next::Answer(Ok(())) => {
                let (batch, _) = waiting.pop_front().expect("answered");
                s.sent.fetch_add(batch.len() as u64, Ordering::Relaxed);
                for item in batch {
                    s.queue.delivered(item);
                }
                s.queue
                    .set_in_flight(waiting.iter().map(|(b, _)| b.len()).sum());
            }
            Next::Answer(Err(why)) => {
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
                give_back(&s, &mut waiting);
                sending_to = None;
                fresh = true;
                tokio::select! {
                    _ = s.stop.cancelled() => return,
                    _ = tokio::time::sleep(RETRY_DELAY) => {}
                }
            }
            Next::Send(first) => {
                let mut batch: Vec<Queued> = vec![*first];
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
                // Where to: decided while nothing waits for an answer (the
                // batches waiting went to one peer, in order).
                let target = match &sending_to {
                    Some(peer) => Target::There(peer.clone()),
                    None => match s.tunnels.local(&s.broadcast_id, &s.key) {
                        Some(queue) => Target::Here(queue),
                        None => {
                            match crate::modules::cluster::tunnel_peer(&s.key.0, &s.key.1).await {
                                Some(peer) => Target::There(peer),
                                None => Target::Nowhere,
                            }
                        }
                    },
                };
                match target {
                    Target::Here(queue) => {
                        s.queue.set_in_flight(batch.len());
                        *s.instance.lock() =
                            crate::modules::cluster::instance_id().map(str::to_string);
                        let events: Vec<(DataEvent, usize)> =
                            batch.iter().map(|q| (q.event.clone(), q.size)).collect();
                        store_in(&queue, events).await;
                        s.sent.fetch_add(batch.len() as u64, Ordering::Relaxed);
                        for item in batch {
                            s.queue.delivered(item);
                        }
                        s.queue.set_in_flight(0);
                    }
                    Target::There(peer) => {
                        *s.instance.lock() = Some(peer.instance_id.clone());
                        let answering = links::send(
                            &peer,
                            Request {
                                fresh,
                                broadcast_id: s.broadcast_id.clone(),
                                key: s.key.clone(),
                                events: encode_batch(batch.iter().map(|q| (&q.event, q.size))),
                            },
                        );
                        fresh = false;
                        sending_to = Some(peer);
                        waiting.push_back((batch, answering));
                        s.queue
                            .set_in_flight(waiting.iter().map(|(b, _)| b.len()).sum());
                    }
                    Target::Nowhere => {
                        waiting.push_back((batch, Answering::now(Err(None))));
                    }
                }
            }
        }
        if waiting.is_empty() {
            sending_to = None;
        }
    }
}

/// What a sender does next.
enum Next {
    /// The oldest batch waiting was answered: taken, or not (why, `None`:
    /// it doesn't run there now, held quietly).
    Answer(Result<(), Option<String>>),
    /// An event to send, with what follows it in its queue.
    Send(Box<Queued>),
}

/// Every batch waiting for an answer back into the queue, in their order
/// (each requeued in front: the newest first).
fn give_back(s: &Sender, waiting: &mut std::collections::VecDeque<(Vec<Queued>, Answering)>) {
    while let Some((batch, _)) = waiting.pop_back() {
        for item in batch.into_iter().rev() {
            s.queue.requeue(item);
        }
    }
    s.queue.set_in_flight(0);
}

/// Puts events into a subscription queue (a full one drops them, by its
/// policy), returning once a durable one has stored them.
pub(crate) async fn store_in(queue: &Arc<NodeQueue>, events: Vec<(DataEvent, usize)>) -> usize {
    let mut tickets = vec![];
    let mut dropped = 0;
    for (event, size) in events {
        let (pushed, stored) = queue.push_stored(event, size).await;
        tickets.extend(stored);
        if let Pushed::Dropped(_) = pushed {
            dropped += 1;
        }
    }
    for ticket in tickets {
        ticket.wait().await;
    }
    dropped
}

/// A batch for one tunnel source on another instance.
pub(crate) struct Request {
    /// The sender starts over: refusals of this source before it no longer
    /// hold on the connection.
    pub fresh: bool,
    pub broadcast_id: String,
    pub key: SubscriberKey,
    /// [`encode_batch`]'s.
    pub events: Vec<u8>,
}

/// A batch's answer, once it comes: `Ok` stored, `Err(None)` the source
/// doesn't run there now, `Err(Some(why))` it didn't get there.
pub(crate) struct Answering(tokio::sync::oneshot::Receiver<Result<(), Option<String>>>);

impl Answering {
    fn now(answer: Result<(), Option<String>>) -> Self {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = tx.send(answer);
        Self(rx)
    }

    async fn answer(&mut self) -> Result<(), Option<String>> {
        match tokio::time::timeout(DELIVER_TIMEOUT, &mut self.0).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => Err(Some("the connection ended".into())),
            Err(_) => Err(Some("no answer in time".into())),
        }
    }
}

/// A request on the wire: a flags byte (1: fresh), the broadcast id, scene
/// and node ids (each a u16 BE length and its bytes), then the events.
fn encode_request(r: &Request) -> Vec<u8> {
    let mut out = Vec::with_capacity(r.events.len() + 64);
    out.push(u8::from(r.fresh));
    for part in [&r.broadcast_id, &r.key.0, &r.key.1] {
        let bytes = part.as_bytes();
        out.extend_from_slice(&u16::try_from(bytes.len()).unwrap_or(u16::MAX).to_be_bytes());
        out.extend_from_slice(&bytes[..bytes.len().min(usize::from(u16::MAX))]);
    }
    out.extend_from_slice(&r.events);
    out
}

fn decode_request(bytes: &[u8]) -> Option<(bool, String, SubscriberKey, &[u8])> {
    let (&flags, mut rest) = bytes.split_first()?;
    let mut parts = Vec::with_capacity(3);
    for _ in 0..3 {
        let (len, tail) = rest.split_at_checked(2)?;
        let len = usize::from(u16::from_be_bytes([len[0], len[1]]));
        let (part, tail) = tail.split_at_checked(len)?;
        parts.push(String::from_utf8(part.to_vec()).ok()?);
        rest = tail;
    }
    let node = parts.pop()?;
    let scene = parts.pop()?;
    Some((flags & 1 == 1, parts.pop()?, (scene, node), rest))
}

/// An answer on the wire: one byte.
const STORED: u8 = 0;
const NOT_HERE: u8 = 1;
const UNREADABLE: u8 = 2;

/// The links to peers: one connection each, shared by every sender.
mod links {
    use super::{Answering, LINK_IDLE, NOT_HERE, Request, STORED, encode_request};
    use crate::modules::cluster::forward::Peer;
    use crate::modules::cluster::proxy::{Keys, Purpose, connect};
    use crate::modules::director::partition::forward::{receive_message, send_message};
    use parking_lot::Mutex;
    use std::collections::{HashMap, VecDeque};
    use std::sync::{Arc, LazyLock};
    use std::time::Duration;
    use tokio::sync::{mpsc, oneshot};

    type Reply = oneshot::Sender<Result<(), Option<String>>>;
    type Key = (String, String, u16);
    type Link = mpsc::UnboundedSender<(Request, Reply)>;

    static LINKS: LazyLock<Mutex<HashMap<Key, Link>>> = LazyLock::new(Default::default);

    /// Sends `request` to `peer` on its link (made when there's none).
    pub(super) fn send(peer: &Peer, request: Request) -> Answering {
        let (tx, rx) = oneshot::channel();
        let key: Key = (
            peer.instance_id.clone(),
            peer.address.0.clone(),
            peer.address.1,
        );
        let mut item = (request, tx);
        let mut links = LINKS.lock();
        if let Some(link) = links.get(&key) {
            match link.send(item) {
                Ok(()) => return Answering(rx),
                Err(mpsc::error::SendError(back)) => item = back,
            }
        }
        let (link, queue) = mpsc::unbounded_channel();
        let _ = link.send(item);
        links.insert(key.clone(), link.clone());
        drop(links);
        tokio::spawn(run(key, peer.clone(), queue, link));
        Answering(rx)
    }

    /// One link: a connection made for the first request, closed after
    /// [`LINK_IDLE`] with nothing to do or when it fails (what waits for an
    /// answer then fails with it).
    async fn run(
        key: Key,
        peer: Peer,
        mut queue: mpsc::UnboundedReceiver<(Request, Reply)>,
        me_link: Link,
    ) {
        let ended = match open(&peer).await {
            Ok((stream, keys)) => serve_link(stream, keys, &mut queue).await,
            Err(e) => format!("{}: {e}", peer.instance_id),
        };
        // Gone from the map first, so new requests make a new link; what
        // was queued here fails (its senders try again).
        {
            let mut links = LINKS.lock();
            if links.get(&key).is_some_and(|l| l.same_channel(&me_link)) {
                links.remove(&key);
            }
        }
        queue.close();
        while let Some((_, reply)) = queue.recv().await {
            let _ = reply.send(Err(Some(ended.clone())));
        }
    }

    async fn open(peer: &Peer) -> std::io::Result<(tokio::net::TcpStream, Keys)> {
        let (secret, me) = crate::modules::cluster::internal_identity()
            .ok_or_else(|| std::io::Error::other("cluster mode isn't running"))?;
        tokio::time::timeout(
            Duration::from_secs(5),
            connect(
                (peer.address.0.as_str(), peer.address.1),
                &peer.instance_id,
                &secret,
                &me,
                &Purpose::Tunnel,
            ),
        )
        .await
        .map_err(|_| std::io::Error::other("no answer in time"))?
    }

    /// Requests sent as they come, answers matched in order; why it ended.
    async fn serve_link(
        stream: tokio::net::TcpStream,
        keys: Keys,
        queue: &mut mpsc::UnboundedReceiver<(Request, Reply)>,
    ) -> String {
        let (mut read, mut write) = stream.into_split();
        let Keys {
            mut seal, mut open, ..
        } = keys;
        let waiting: Arc<Mutex<VecDeque<Reply>>> = Arc::default();
        let reader = {
            let waiting = waiting.clone();
            tokio::spawn(async move {
                loop {
                    let answer = match receive_message(&mut open, &mut read).await {
                        Ok(Some(m)) => m,
                        Ok(None) => return "the peer closed the connection".to_string(),
                        Err(e) => return e.to_string(),
                    };
                    let Some(reply) = waiting.lock().pop_front() else {
                        return "an answer nothing asked for".to_string();
                    };
                    let _ = reply.send(match answer.first() {
                        Some(&STORED) => Ok(()),
                        Some(&NOT_HERE) => Err(None),
                        _ => Err(Some("the peer couldn't read the events".into())),
                    });
                }
            })
        };
        let ended = loop {
            let next = tokio::select! {
                next = queue.recv() => next,
                _ = tokio::time::sleep(LINK_IDLE) => {
                    if waiting.lock().is_empty() { break "idle".to_string() } else { continue }
                }
            };
            let Some((request, reply)) = next else {
                break "closed".to_string();
            };
            if reader.is_finished() {
                let _ = reply.send(Err(Some("the connection ended".into())));
                break "the connection ended".to_string();
            }
            waiting.lock().push_back(reply);
            if let Err(e) = send_message(&mut seal, &mut write, &encode_request(&request)).await {
                break e.to_string();
            }
        };
        reader.abort();
        let why = reader.await.unwrap_or(ended);
        for reply in waiting.lock().drain(..) {
            let _ = reply.send(Err(Some(why.clone())));
        }
        why
    }
}

/// The receiving side of a link: each request's events stored in its
/// source's subscription queue here, in order, and answered in order. A
/// source refused once stays refused on the connection until its sender
/// starts over (`fresh`), so a later batch never gets in before an earlier
/// one sent again.
pub(crate) async fn serve(
    stream: tokio::net::TcpStream,
    keys: crate::modules::cluster::proxy::Keys,
) -> std::io::Result<()> {
    use crate::modules::director::partition::forward::{receive_message, send_message};
    let (mut read, mut write) = stream.into_split();
    let crate::modules::cluster::proxy::Keys {
        mut seal, mut open, ..
    } = keys;
    let mut refused: HashSet<(String, SubscriberKey)> = HashSet::new();
    while let Some(message) = receive_message(&mut open, &mut read).await? {
        let answer = match decode_request(&message) {
            None => UNREADABLE,
            Some((fresh, broadcast_id, key, events)) => {
                let id = (broadcast_id, key);
                if fresh {
                    refused.remove(&id);
                }
                let queue = if refused.contains(&id) {
                    None
                } else {
                    crate::modules::scene::try_service()
                        .and_then(|s| s.director_context())
                        .and_then(|ctx| ctx.tunnels.local(&id.0, &id.1))
                };
                match (queue, decode_batch(events)) {
                    (_, None) => UNREADABLE,
                    (None, _) => {
                        refused.insert(id);
                        NOT_HERE
                    }
                    (Some(queue), Some(events)) => {
                        store_in(&queue, events).await;
                        STORED
                    }
                }
            }
        };
        send_message(&mut seal, &mut write, &[answer]).await?;
    }
    Ok(())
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
    fn requests_round_trip() {
        let request = Request {
            fresh: true,
            broadcast_id: "readings".into(),
            key: ("scene-1".into(), "node-2".into()),
            events: vec![1, 2, 3],
        };
        let bytes = encode_request(&request);
        let (fresh, id, key, events) = decode_request(&bytes).unwrap();
        assert!(fresh);
        assert_eq!(id, "readings");
        assert_eq!(key, ("scene-1".to_string(), "node-2".to_string()));
        assert_eq!(events, [1, 2, 3]);
        assert!(decode_request(&bytes[..5]).is_none(), "cut short");
        let later = Request {
            fresh: false,
            ..request
        };
        assert!(!decode_request(&encode_request(&later)).unwrap().0);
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
