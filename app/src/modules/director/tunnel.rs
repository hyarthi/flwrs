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

use super::queue::{NodeQueue, Pushed};
use crate::modules::hub::wire::DataEvent;
use parking_lot::Mutex;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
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
    queue: Arc<NodeQueue>,
}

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
    /// Events published on `broadcast_id` go into `queue` from now on.
    pub(crate) fn subscribe(&self, broadcast_id: &str, queue: Arc<NodeQueue>) -> Subscription {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        self.inner
            .subscribers
            .lock()
            .entry(broadcast_id.to_string())
            .or_default()
            .push(Subscriber { id, queue });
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

    /// Running sources subscribed to `broadcast_id`.
    pub(crate) fn count(&self, broadcast_id: &str) -> usize {
        self.inner
            .subscribers
            .lock()
            .get(broadcast_id)
            .map_or(0, Vec::len)
    }
}

/// What a tunnel node reports, for status.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub(crate) struct TunnelReport {
    pub broadcast_id: String,
    /// Running tunnel sources subscribed now (a sink's).
    pub subscribers: usize,
    /// Events handed to at least one subscriber (a sink's).
    pub published: u64,
    /// Events dropped because no source was running (a sink's).
    pub unsubscribed: u64,
}

/// A running tunnel node's role and counters.
pub(crate) struct TunnelNode {
    pub broadcast_id: String,
    pub sink: bool,
    pub published: Arc<AtomicU64>,
    pub unsubscribed: Arc<AtomicU64>,
}

impl TunnelNode {
    pub(crate) fn new(broadcast_id: &str, sink: bool) -> Self {
        Self {
            broadcast_id: broadcast_id.to_string(),
            sink,
            published: Arc::default(),
            unsubscribed: Arc::default(),
        }
    }

    pub(crate) fn report(&self, tunnels: &Tunnels) -> TunnelReport {
        TunnelReport {
            broadcast_id: self.broadcast_id.clone(),
            subscribers: if self.sink {
                tunnels.count(&self.broadcast_id)
            } else {
                0
            },
            published: self.published.load(Ordering::Relaxed),
            unsubscribed: self.unsubscribed.load(Ordering::Relaxed),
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
    pub stop: CancellationToken,
}

pub(super) async fn publish(p: Publisher) {
    loop {
        let item = tokio::select! {
            _ = p.stop.cancelled() => return,
            item = p.queue.pop() => item,
        };
        let Some(item) = item else {
            return; // closed
        };
        p.queue.set_in_flight(1);
        let subscribers = p.tunnels.subscribers(&p.broadcast_id);
        if subscribers.is_empty() {
            p.unsubscribed.fetch_add(1, Ordering::Relaxed);
        } else {
            let mut tickets = vec![];
            for subscriber in subscribers {
                let (pushed, ticket) = subscriber
                    .queue
                    .push_tracked(item.event.clone(), item.size)
                    .await;
                if let Some(ticket) = ticket {
                    tickets.push((subscriber.queue, ticket));
                }
                if let Pushed::Dropped(reason) = pushed {
                    log::debug!("{} a subscriber dropped an event: {reason:?}", p.tag);
                }
            }
            // Durable subscribers have it stored before the sink lets it go.
            for (queue, ticket) in tickets {
                if !queue.committed(ticket).await {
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
/// node's subscription (`guard`) while it runs.
pub(super) struct Relay {
    pub guard: Box<dyn Send + Sync>,
    pub queue: Arc<NodeQueue>,
    pub router: mpsc::Sender<Relayed>,
    pub stop: CancellationToken,
}

pub(super) async fn relay(r: Relay) {
    let _guard = r.guard;
    loop {
        let item = tokio::select! {
            _ = r.stop.cancelled() => return,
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
