//! Event logs (capability `EVENT_LOG`): per node, the connection whose
//! plugin keeps a log of the events it received, and the hub's queries open
//! on it. A query goes down the connection's output queue; its results come
//! back through the connection's reader ([`EventLogs::receive`]) to the
//! [`EventLogQuery`] handle that asked. Queries end with the connection.

use flwrs_plugin::plugin::frame::encode_message;
use flwrs_plugin::schema::protocol::{EventLogCancel, EventLogQuery, EventLogResult};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use thiserror::Error;
use tokio::sync::{mpsc, watch};

/// Results of one query waiting for its reader; beyond that, a follow's
/// updates are dropped (and counted as missed).
const RESULT_BACKLOG: usize = 64;
/// How long the hub waits for a page.
pub(crate) const PAGE_TIMEOUT: Duration = Duration::from_secs(10);
/// Queries open at once on one node (the protocol's limit per connection).
pub(crate) const MAX_OPEN: usize = flwrs_plugin::plugin::event_log::MAX_OPEN_QUERIES;

/// A node's event log: its plugin keeps the events it received, and they
/// can be read (`…/nodes/by-id/{node_id}/events`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, utoipa::ToSchema)]
pub(crate) struct EventLogInfo {
    /// Its entries can be searched by their contents.
    pub text_search: bool,
}

#[derive(Error, Debug, Clone, PartialEq)]
pub(crate) enum EventLogError {
    #[error("the node isn't connected with an event log")]
    NoLog,
    #[error("too many queries open on the node's event log (at most {MAX_OPEN})")]
    Busy,
    #[error("the node's event log didn't answer in time")]
    TimedOut,
    #[error("the connection to the node ended")]
    Ended,
    #[error("{0}")]
    Failed(String),
}

/// Every node's event log. Cheap to clone.
#[derive(Clone, Default)]
pub(crate) struct EventLogs {
    inner: Arc<Inner>,
}

#[derive(Default)]
struct Inner {
    nodes: Mutex<HashMap<String, NodeLog>>,
    next_id: AtomicU64,
    /// Bumped whenever a node's event log comes or goes.
    changes: watch::Sender<u64>,
}

struct NodeLog {
    conn: u64,
    out: mpsc::Sender<Vec<u8>>,
    info: EventLogInfo,
    open: HashMap<u64, Pending>,
}

struct Pending {
    tx: mpsc::Sender<EventLogResult>,
    /// Follow updates dropped since the last one delivered.
    missed: u64,
}

impl EventLogs {
    /// A connection with `EVENT_LOG` is the node's now.
    pub(crate) fn connected(
        &self,
        node_id: &str,
        conn: u64,
        out: mpsc::Sender<Vec<u8>>,
        info: EventLogInfo,
    ) {
        self.inner.nodes.lock().insert(
            node_id.to_string(),
            NodeLog {
                conn,
                out,
                info,
                open: HashMap::new(),
            },
        );
        self.inner.changes.send_modify(|n| *n += 1);
    }

    /// Connection `conn` ended: its queries end (their readers see the end).
    pub(crate) fn disconnected(&self, node_id: &str, conn: u64) {
        let mut nodes = self.inner.nodes.lock();
        if nodes.get(node_id).is_some_and(|n| n.conn == conn) {
            nodes.remove(node_id);
            drop(nodes);
            self.inner.changes.send_modify(|n| *n += 1);
        }
    }

    /// The node's event log, if it's connected with one.
    pub(crate) fn info(&self, node_id: &str) -> Option<EventLogInfo> {
        self.inner.nodes.lock().get(node_id).map(|n| n.info)
    }

    /// Changes whenever an event log comes or goes.
    pub(crate) fn changes(&self) -> watch::Receiver<u64> {
        self.inner.changes.subscribe()
    }

    /// Sends `query` (its id is assigned here) to the node's plugin.
    pub(crate) fn query(
        &self,
        node_id: &str,
        mut query: EventLogQuery,
    ) -> Result<OpenQuery, EventLogError> {
        let mut nodes = self.inner.nodes.lock();
        let node = nodes.get_mut(node_id).ok_or(EventLogError::NoLog)?;
        if node.open.len() >= MAX_OPEN {
            return Err(EventLogError::Busy);
        }
        query.query_id = self.inner.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = mpsc::channel(RESULT_BACKLOG);
        node.out
            .try_send(encode_message(&query))
            .map_err(|_| EventLogError::Failed("the node's connection is busy".into()))?;
        node.open.insert(query.query_id, Pending { tx, missed: 0 });
        Ok(OpenQuery {
            logs: self.clone(),
            node_id: node_id.to_string(),
            conn: node.conn,
            id: query.query_id,
            rx,
            done: false,
        })
    }

    /// A result from the node's plugin on connection `conn`. Results for
    /// queries the hub no longer has open are dropped.
    pub(crate) fn receive(&self, node_id: &str, conn: u64, mut result: EventLogResult) {
        let mut nodes = self.inner.nodes.lock();
        let Some(node) = nodes.get_mut(node_id).filter(|n| n.conn == conn) else {
            return;
        };
        let id = result.query_id;
        let Some(pending) = node.open.get_mut(&id) else {
            return;
        };
        result.missed += std::mem::take(&mut pending.missed);
        let done = result.done;
        match pending.tx.try_send(result) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(result)) => {
                // A reader that can't keep up: it reads the gap with a query.
                pending.missed += result.missed + result.entries.len() as u64;
                if done {
                    node.open.remove(&id); // its reader sees the channel end
                }
                return;
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {}
        }
        if done {
            node.open.remove(&id);
        }
    }

    /// The query is no longer wanted: tells the plugin (if it's still open
    /// there) and forgets it.
    fn close(&self, node_id: &str, conn: u64, id: u64, cancel: bool) {
        let mut nodes = self.inner.nodes.lock();
        let Some(node) = nodes.get_mut(node_id).filter(|n| n.conn == conn) else {
            return;
        };
        if node.open.remove(&id).is_some() && cancel {
            // Best effort: a full queue means the plugin is busy; it ends
            // the query with the connection at the latest.
            let _ = node
                .out
                .try_send(encode_message(&EventLogCancel { query_id: id }));
        }
    }
}

/// A query open on a node's event log. Dropping it cancels the query.
pub(crate) struct OpenQuery {
    logs: EventLogs,
    node_id: String,
    conn: u64,
    id: u64,
    rx: mpsc::Receiver<EventLogResult>,
    done: bool,
}

impl OpenQuery {
    /// The next result: `Err(Ended)` once the connection ends, `Ok(None)`
    /// after the last one.
    pub(crate) async fn next(&mut self) -> Result<Option<EventLogResult>, EventLogError> {
        if self.done {
            return Ok(None);
        }
        match self.rx.recv().await {
            Some(result) => {
                self.done = result.done;
                if !result.error.is_empty() {
                    self.done = true;
                    return Err(EventLogError::Failed(result.error));
                }
                Ok(Some(result))
            }
            None => {
                self.done = true;
                Err(EventLogError::Ended)
            }
        }
    }

    /// The first result (the page), within [`PAGE_TIMEOUT`].
    pub(crate) async fn page(&mut self) -> Result<EventLogResult, EventLogError> {
        match tokio::time::timeout(PAGE_TIMEOUT, self.next()).await {
            Err(_) => Err(EventLogError::TimedOut),
            Ok(Ok(Some(result))) => Ok(result),
            Ok(Ok(None)) => Err(EventLogError::Ended),
            Ok(Err(err)) => Err(err),
        }
    }
}

impl Drop for OpenQuery {
    fn drop(&mut self) {
        self.logs
            .close(&self.node_id, self.conn, self.id, !self.done);
    }
}
