//! Forwarding a partitioned scene's events between its hosts (cluster
//! mode), on the internal channel's `events` purpose: one connection per
//! (scene, peer), batches of events sent in order with up to [`WINDOW`]
//! batches waiting for their answers, and answers coming back in the same
//! order. An event the peer doesn't run the slot of any more (the slot map
//! moved on), or that can't reach it, is sent again once the slot map is
//! read again: its producer waits meanwhile (its credit holds it back).
//!
//! The receiving side ([`serve`]) pushes each batch's events into its
//! queues in order ([`super::accept`]) and answers each batch once its
//! durable targets have committed.

use super::{Answer, Part, accept, decode_answers, decode_batch, encode_answers, encode_batch};
use crate::modules::cluster::proxy::{Keys, Opening, Purpose, Sealing, connect};
use crate::modules::rate_limit::RateLimit;
use parking_lot::Mutex;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

/// Batches waiting for their answers, per connection.
const WINDOW: usize = 8;
/// Most events in one batch.
const MAX_BATCH_EVENTS: usize = 256;
/// A batch is closed once it holds this many bytes of events.
const MAX_BATCH_BYTES: usize = 1024 * 1024;
/// Plaintext per record of a message (a record holds up to 2 MiB).
const CHUNK: usize = 1024 * 1024;
/// Largest message taken (a batch may hold one large event).
const MAX_MESSAGE: usize = 64 * 1024 * 1024;
/// Before sending an event again (the slot map moving on, a peer gone).
const RETRY: Duration = Duration::from_millis(500);
/// An idle connection is closed after this long.
const IDLE: Duration = Duration::from_secs(60);

/// A scene's forwarding to its other hosts.
pub(crate) struct Forwarder {
    scene_id: String,
    me: String,
    secret: Arc<Vec<u8>>,
    peers: Mutex<HashMap<String, mpsc::UnboundedSender<Item>>>,
    stop: CancellationToken,
    /// Events another host has queued.
    pub forwarded: AtomicU64,
    log: RateLimit,
}

/// One event on its way: its parts, and its producer's answer.
struct Item {
    slot: u32,
    parts: Vec<Part>,
    size: usize,
    reply: oneshot::Sender<Answer>,
}

impl Drop for Forwarder {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl Forwarder {
    /// `None` without cluster mode's identity.
    pub(crate) fn start(scene_id: &str) -> Option<Arc<Self>> {
        let (secret, me) = crate::modules::cluster::internal_identity()?;
        Some(Arc::new(Self {
            scene_id: scene_id.to_string(),
            me,
            secret,
            peers: Mutex::new(HashMap::new()),
            stop: CancellationToken::new(),
            forwarded: AtomicU64::new(0),
            log: RateLimit::new(Duration::from_secs(60)),
        }))
    }

    pub(crate) fn forward(
        self: &Arc<Self>,
        slot: u32,
        parts: Vec<Part>,
        reply: oneshot::Sender<Answer>,
    ) {
        let size = parts.iter().map(|p| p.size).sum();
        self.dispatch(Item {
            slot,
            parts,
            size,
            reply,
        });
    }

    /// To the slot's host as the slot map says now, or again later.
    fn dispatch(self: &Arc<Self>, item: Item) {
        if item.reply.is_closed() || self.stop.is_cancelled() {
            return; // nobody waits for it any more
        }
        let host = crate::modules::cluster::slot_host(&self.scene_id, item.slot);
        match host {
            Some(host) if host != self.me => {
                let item = match self.peer(&host).send(item) {
                    Ok(()) => return,
                    Err(mpsc::error::SendError(item)) => item,
                };
                self.later(item);
            }
            // Here (an event routed while its slot was being taken over
            // here): into this host's own queues once the slot runs here.
            Some(_) => self.here(item),
            // Nowhere now: the slot map moves on.
            None => self.later(item),
        }
    }

    /// Delivers `item` to this instance's own queues, as another host's
    /// event would be ([`super::accept`]: it waits for a slot being taken
    /// over); not running the slot (yet), it's dispatched again later.
    fn here(self: &Arc<Self>, item: Item) {
        let me = self.clone();
        tokio::spawn(async move {
            let pushing = tokio::select! {
                _ = me.stop.cancelled() => return,
                p = super::accept(&me.scene_id, item.slot, item.parts.clone()) => p,
            };
            match pushing.settle().await {
                super::Answer::NotHere => me.later(item),
                answer => {
                    let _ = item.reply.send(answer);
                }
            }
        });
    }

    fn later(self: &Arc<Self>, item: Item) {
        let me = self.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = me.stop.cancelled() => {}
                _ = tokio::time::sleep(RETRY) => me.dispatch(item),
            }
        });
    }

    fn peer(self: &Arc<Self>, host: &str) -> mpsc::UnboundedSender<Item> {
        let mut peers = self.peers.lock();
        if let Some(tx) = peers.get(host).filter(|tx| !tx.is_closed()) {
            return tx.clone();
        }
        let (tx, rx) = mpsc::unbounded_channel();
        peers.insert(host.to_string(), tx.clone());
        tokio::spawn(peer_loop(
            Arc::downgrade(self),
            host.to_string(),
            rx,
            self.stop.clone(),
        ));
        tx
    }
}

/// One peer's connection: opened when there's something to send, batches
/// written in order, answers read in order; on a failure, whatever wasn't
/// answered is sent again.
async fn peer_loop(
    forwarder: std::sync::Weak<Forwarder>,
    host: String,
    mut rx: mpsc::UnboundedReceiver<Item>,
    stop: CancellationToken,
) {
    loop {
        let first = tokio::select! {
            _ = stop.cancelled() => return,
            item = rx.recv() => match item {
                Some(item) => item,
                None => return,
            },
        };
        let Some(f) = forwarder.upgrade() else { return };
        let opened = open(&f, &host).await;
        let (stream, keys) = match opened {
            Ok(opened) => opened,
            Err(err) => {
                if f.log.allow() {
                    log::warn!(
                        "[{}] couldn't forward events to instance {host}: {err}",
                        f.scene_id
                    );
                }
                f.later(first);
                while let Ok(item) = rx.try_recv() {
                    f.later(item);
                }
                drop(f);
                tokio::select! {
                    _ = stop.cancelled() => return,
                    _ = tokio::time::sleep(RETRY) => continue,
                }
            }
        };
        drop(f);
        let lost = run_connection(&forwarder, stream, keys, first, &mut rx, &stop).await;
        let Some(f) = forwarder.upgrade() else { return };
        for item in lost {
            f.later(item);
        }
    }
}

async fn open(f: &Forwarder, host: &str) -> io::Result<(TcpStream, Keys)> {
    let peer = crate::modules::cluster::instance_peer(host)
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::other("it's this instance"))?;
    let address = (peer.address.0.as_str(), peer.address.1);
    let purpose = Purpose::Events {
        scene_id: f.scene_id.clone(),
    };
    tokio::time::timeout(
        Duration::from_secs(5),
        connect(address, host, &f.secret, &f.me, &purpose),
    )
    .await
    .map_err(|_| io::Error::other("no answer in time"))?
}

/// Sends batches until the connection fails or sits idle; returns the
/// events it didn't get answers for.
async fn run_connection(
    forwarder: &std::sync::Weak<Forwarder>,
    stream: TcpStream,
    keys: Keys,
    first: Item,
    rx: &mut mpsc::UnboundedReceiver<Item>,
    stop: &CancellationToken,
) -> Vec<Item> {
    let (mut read, mut write) = stream.into_split();
    let Keys {
        mut seal, mut open, ..
    } = keys;
    let waiting: Arc<Mutex<VecDeque<Vec<Item>>>> = Arc::default();
    let window = Arc::new(Semaphore::new(WINDOW));
    let failed = CancellationToken::new();
    let reader = {
        let (waiting, window, failed, forwarder) = (
            waiting.clone(),
            window.clone(),
            failed.clone(),
            forwarder.clone(),
        );
        tokio::spawn(async move {
            loop {
                let message = tokio::select! {
                    _ = failed.cancelled() => return,
                    m = receive_message(&mut open, &mut read) => m,
                };
                let answers = match message.and_then(|m| {
                    m.ok_or_else(|| io::Error::other("closed"))
                        .and_then(|m| decode_answers(&m).map_err(io::Error::other))
                }) {
                    Ok(answers) => answers,
                    Err(_) => {
                        failed.cancel();
                        return;
                    }
                };
                let Some(batch) = waiting.lock().pop_front() else {
                    failed.cancel();
                    return;
                };
                window.add_permits(1);
                if answers.len() != batch.len() {
                    waiting.lock().push_front(batch);
                    failed.cancel();
                    return;
                }
                let Some(f) = forwarder.upgrade() else { return };
                for (item, answer) in batch.into_iter().zip(answers) {
                    match answer {
                        Answer::NotHere => f.later(item),
                        answer => {
                            if answer == Answer::Accepted {
                                f.forwarded.fetch_add(1, Ordering::Relaxed);
                            }
                            let _ = item.reply.send(answer);
                        }
                    }
                }
            }
        })
    };
    let mut next = Some(first);
    loop {
        let item = match next.take() {
            Some(item) => item,
            None => tokio::select! {
                _ = stop.cancelled() => break,
                _ = failed.cancelled() => break,
                _ = tokio::time::sleep(IDLE) => {
                    if waiting.lock().is_empty() { break } else { continue }
                }
                item = rx.recv() => match item {
                    Some(item) => item,
                    None => break,
                },
            },
        };
        let mut batch = vec![item];
        let mut bytes = batch[0].size;
        while batch.len() < MAX_BATCH_EVENTS && bytes < MAX_BATCH_BYTES {
            match rx.try_recv() {
                Ok(item) => {
                    bytes += item.size;
                    batch.push(item);
                }
                Err(_) => break,
            }
        }
        // The producers' waits are their credit: a full window holds the
        // next batch back.
        let permit = tokio::select! {
            _ = failed.cancelled() => { waiting.lock().push_back(batch); break }
            p = window.clone().acquire_owned() => p,
        };
        let Ok(permit) = permit else { break };
        permit.forget(); // given back as its answer arrives
        let message = encode_batch(batch.iter().map(|i| (i.slot, i.parts.as_slice())));
        waiting.lock().push_back(batch);
        if send_message(&mut seal, &mut write, &message).await.is_err() {
            break;
        }
    }
    failed.cancel();
    let _ = reader.await;
    let mut lost: Vec<Item> = waiting.lock().drain(..).flatten().collect();
    // What was queued for this peer goes through the slot map again.
    while let Ok(item) = rx.try_recv() {
        lost.push(item);
    }
    lost
}

/// One message as records of up to [`CHUNK`] bytes, each led by a byte
/// saying whether more follow.
pub(crate) async fn send_message(
    seal: &mut Sealing,
    to: &mut (impl AsyncWrite + Unpin),
    message: &[u8],
) -> io::Result<()> {
    let mut chunks = message.chunks(CHUNK).peekable();
    if chunks.peek().is_none() {
        return seal.send(to, &[0]).await;
    }
    while let Some(chunk) = chunks.next() {
        let mut record = Vec::with_capacity(chunk.len() + 1);
        record.push(u8::from(chunks.peek().is_some()));
        record.extend_from_slice(chunk);
        seal.send(to, &record).await?;
    }
    Ok(())
}

/// The next message; `None` at a clean end.
pub(crate) async fn receive_message(
    open: &mut Opening,
    from: &mut (impl AsyncRead + Unpin),
) -> io::Result<Option<Vec<u8>>> {
    let mut message = vec![];
    loop {
        let Some(record) = open.receive(from).await? else {
            return if message.is_empty() {
                Ok(None)
            } else {
                Err(io::Error::other("closed inside a message"))
            };
        };
        let (&more, chunk) = record
            .split_first()
            .ok_or_else(|| io::Error::other("an empty record"))?;
        if message.len() + chunk.len() > MAX_MESSAGE {
            return Err(io::Error::other("a message too large"));
        }
        message.extend_from_slice(chunk);
        if more == 0 {
            return Ok(Some(message));
        }
    }
}

/// The receiving side of one connection: each batch's events pushed into
/// this instance's queues of `scene_id` in order, each batch answered once
/// its durable targets have committed, in order.
pub(crate) async fn serve(stream: TcpStream, keys: Keys, scene_id: &str) -> io::Result<()> {
    let (mut read, mut write) = stream.into_split();
    let Keys {
        mut seal, mut open, ..
    } = keys;
    let (tx, mut answers) = mpsc::channel::<tokio::task::JoinHandle<Vec<Answer>>>(WINDOW * 2);
    let writer = tokio::spawn(async move {
        while let Some(batch) = answers.recv().await {
            let answers = batch.await.unwrap_or_default();
            send_message(&mut seal, &mut write, &encode_answers(&answers)).await?;
        }
        io::Result::Ok(())
    });
    let read_all = async {
        while let Some(message) = receive_message(&mut open, &mut read).await? {
            let events = decode_batch(&message).map_err(io::Error::other)?;
            let mut pushing = Vec::with_capacity(events.len());
            for (slot, parts) in events {
                pushing.push(accept(scene_id, slot, parts).await);
            }
            let settled = tokio::spawn(async move {
                let mut out = Vec::with_capacity(pushing.len());
                for p in pushing {
                    out.push(p.settle().await);
                }
                out
            });
            if tx.send(settled).await.is_err() {
                break;
            }
        }
        io::Result::Ok(())
    };
    let read = read_all.await;
    drop(tx);
    let written = writer.await.map_err(io::Error::other)?;
    read.and(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn messages_span_records() {
        use crate::modules::cluster::proxy::{answer_handshake, open_handshake};
        let secret = b"a cluster secret, long enough".to_vec();
        let (mut a, mut b) = tokio::io::duplex(8 * 1024 * 1024);
        let s = secret.clone();
        let big = vec![7u8; CHUNK * 2 + 5];
        let sent = big.clone();
        let opener = tokio::spawn(async move {
            let (mut keys, _) = open_handshake(&mut a, &s, "node-0").await.unwrap();
            send_message(&mut keys.seal, &mut a, &sent).await.unwrap();
            send_message(&mut keys.seal, &mut a, b"").await.unwrap();
            a
        });
        let (mut keys, _) = answer_handshake(&mut b, &secret, "node-1").await.unwrap();
        assert_eq!(
            receive_message(&mut keys.open, &mut b).await.unwrap(),
            Some(big)
        );
        assert_eq!(
            receive_message(&mut keys.open, &mut b).await.unwrap(),
            Some(vec![])
        );
        drop(opener.await.unwrap());
        assert_eq!(receive_message(&mut keys.open, &mut b).await.unwrap(), None);
    }
}
