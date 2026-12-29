//! The error catch at run time (`modules/catch.rs`): a running scene's catch
//! nodes, and the failures its routers, deliverers and node watchers report
//! to them.
//!
//! Each scene has one `Catchers` (cheap to clone). Reporting never waits: a
//! failure goes into a bounded channel (`try_send`; when full, it's counted
//! and dropped), and one task per scene builds each catch node's event and
//! pushes it into the node's queue, which never blocks (`block` is turned
//! into `drop_newest`). The catch node's relay hands its queue's events to
//! its router, as a tunnel source's does. Failures at catch nodes
//! themselves aren't caught, so a catch branch can't feed on its own errors.

use super::queue::NodeQueue;
use crate::modules::catch::{Failure, Kind, Settings};
use parking_lot::RwLock;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::mpsc;

/// Failures waiting for the scene's catch task.
const BACKLOG: usize = 1024;

#[derive(Clone)]
pub(crate) struct Catchers {
    inner: Arc<Inner>,
}

struct Inner {
    scene_id: String,
    subscribers: RwLock<Vec<Subscriber>>,
    /// Every catch node of the scene (their failures aren't caught).
    catch_nodes: RwLock<HashSet<String>>,
    tx: mpsc::Sender<Failure>,
    /// Failures dropped because the backlog was full (a WARN a minute).
    overflow: AtomicU64,
    overflow_log: crate::modules::rate_limit::RateLimit,
    next_id: AtomicU64,
}

#[derive(Clone)]
struct Subscriber {
    id: u64,
    node_id: String,
    settings: Arc<Settings>,
    kinds: Arc<HashSet<Kind>>,
    /// The nodes it watches; `None`: every node.
    watched: Arc<RwLock<Option<HashSet<String>>>>,
    queue: Arc<NodeQueue>,
}

impl Subscriber {
    fn wants(&self, kind: Kind, node_id: &str) -> bool {
        self.kinds.contains(&kind)
            && self
                .watched
                .read()
                .as_ref()
                .is_none_or(|w| w.contains(node_id))
    }
}

/// A catch node's subscription: it ends when this is dropped.
pub(crate) struct Subscription {
    catchers: Catchers,
    id: u64,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.catchers
            .inner
            .subscribers
            .write()
            .retain(|s| s.id != self.id);
    }
}

impl Catchers {
    /// A scene's: starts its catch task (it ends once every clone is gone).
    pub(crate) fn new(scene_id: &str) -> Self {
        let (tx, rx) = mpsc::channel(BACKLOG);
        let catchers = Self {
            inner: Arc::new(Inner {
                scene_id: scene_id.to_string(),
                subscribers: RwLock::default(),
                catch_nodes: RwLock::default(),
                tx,
                overflow: AtomicU64::new(0),
                overflow_log: crate::modules::rate_limit::RateLimit::new(
                    std::time::Duration::from_secs(60),
                ),
                next_id: AtomicU64::new(0),
            }),
        };
        tokio::spawn(dispatch(Arc::downgrade(&catchers.inner), rx));
        catchers
    }

    /// Whether any catch node would take a `kind` failure at `node_id`:
    /// asked before building one (it may copy an event).
    pub(crate) fn wants(&self, kind: Kind, node_id: &str) -> bool {
        if self.inner.catch_nodes.read().contains(node_id) {
            return false;
        }
        self.inner
            .subscribers
            .read()
            .iter()
            .any(|s| s.wants(kind, node_id))
    }

    /// Reports a failure; never waits.
    pub(crate) fn report(&self, failure: Failure) {
        if !self.wants(failure.kind, &failure.node_id) {
            return;
        }
        if self.inner.tx.try_send(failure).is_err() {
            let total = self.inner.overflow.fetch_add(1, Ordering::Relaxed) + 1;
            if self.inner.overflow_log.allow() {
                log::warn!(
                    "[{}] error catch: failures come faster than they can be caught; {total} dropped so far",
                    self.inner.scene_id
                );
            }
        }
    }

    /// The scene's catch nodes and what each watches (after a start or a
    /// reload, so group changes apply without a restart).
    pub(crate) fn configure(&self, watched: HashMap<String, Option<HashSet<String>>>) {
        *self.inner.catch_nodes.write() = watched.keys().cloned().collect();
        for s in self.inner.subscribers.read().iter() {
            if let Some(w) = watched.get(&s.node_id) {
                *s.watched.write() = w.clone();
            }
        }
    }

    /// The catch node `node_id`'s events go into `queue` from now on.
    pub(crate) fn subscribe(
        &self,
        node_id: &str,
        settings: Settings,
        watched: Option<HashSet<String>>,
        queue: Arc<NodeQueue>,
    ) -> Subscription {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        self.inner.catch_nodes.write().insert(node_id.to_string());
        self.inner.subscribers.write().push(Subscriber {
            id,
            node_id: node_id.to_string(),
            kinds: Arc::new(settings.kinds().into_iter().collect()),
            settings: Arc::new(settings),
            watched: Arc::new(RwLock::new(watched)),
            queue,
        });
        Subscription {
            catchers: self.clone(),
            id,
        }
    }
}

/// The scene's catch task: each failure to every catch node that wants it.
async fn dispatch(inner: std::sync::Weak<Inner>, mut rx: mpsc::Receiver<Failure>) {
    while let Some(failure) = rx.recv().await {
        let Some(inner) = inner.upgrade() else {
            return;
        };
        let subscribers: Vec<Subscriber> = inner
            .subscribers
            .read()
            .iter()
            .filter(|s| s.wants(failure.kind, &failure.node_id))
            .cloned()
            .collect();
        for s in subscribers {
            let mut event = failure.to_event(&inner.scene_id, &s.settings);
            if let Some(meta) = &mut event.metadata {
                // An event that never got as far as a queue has no id yet.
                if meta.event_id.is_empty() {
                    meta.event_id = ulid::Ulid::generate().to_string();
                }
                if meta.sampled {
                    meta.enqueue_time = Some(super::running::now());
                }
            }
            let size = event.size();
            // Never `block`: a full queue drops it by its policy (counted).
            let _ = s.queue.push(event, size).await;
        }
    }
}
