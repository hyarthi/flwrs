//! Reservations (capability `RESERVATIONS`): resources a node holds while it
//! runs (files, folders, remote locations, devices), so the server keeps
//! other nodes off them.
//!
//! What a node's settings declare (`x-flwrs-resource` in the launch-args
//! schema) the server reserves before it starts the plugin. What the plugin
//! only finds out while running (a folder a path template resolves to) it
//! reserves itself: create one [`Reservations`], offer it with
//! `InitializeRequest::with_reservations`, and call [`Reservations::reserve`]
//! before using the resource. A grant lasts until the node stops (it survives
//! reconnects) or [`Reservations::release`].
//!
//! The hub only compares what it can: a remote node's devices and local paths
//! are on its own machine, so only its locations take part.

use crate::plugin::msg_client::{HubClient, Stage};
use crate::schema::protocol::{
    Release, Reserve, ReserveResult, resource_type::Enum as ResourceType,
};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use tokio::sync::oneshot;

pub use crate::schema::protocol::{ReservationConflict, Resource};

/// A device of `class` (`camera`, `serial`), by name.
pub fn device(class: impl Into<String>, name: impl Into<String>) -> Resource {
    Resource {
        r#type: ResourceType::Device as i32,
        class: class.into(),
        key: name.into(),
    }
}

/// A file or folder on this machine (relative: to the working directory).
pub fn path(path: impl Into<String>) -> Resource {
    Resource {
        r#type: ResourceType::Path as i32,
        class: String::new(),
        key: path.into(),
    }
}

/// A remote place, as a URL (`s3://bucket/prefix`).
pub fn location(url: impl Into<String>) -> Resource {
    Resource {
        r#type: ResourceType::Location as i32,
        class: String::new(),
        key: url.into(),
    }
}

/// Why a reservation didn't happen.
#[derive(Debug, Clone, PartialEq)]
pub enum ReserveError {
    /// The hub didn't enable `RESERVATIONS` (an older hub): only what the
    /// node's settings declare is reserved.
    NotOffered,
    /// Other nodes hold overlapping resources; nothing was reserved.
    Conflicts(Vec<ReservationConflict>),
    /// The hub can't take a resource (a malformed path or URL).
    Refused(String),
    /// The plugin isn't running (no runner was given this handle, or it
    /// ended).
    Stopped,
}

impl std::fmt::Display for ReserveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotOffered => f.write_str("the hub doesn't take reservations"),
            Self::Conflicts(conflicts) => {
                let held: Vec<String> = conflicts
                    .iter()
                    .map(|c| {
                        let key = |r: &Option<Resource>| {
                            r.as_ref().map_or("", |r| r.key.as_str()).to_string()
                        };
                        format!(
                            "{} (node {} of scene {} holds {})",
                            key(&c.resource),
                            c.node_id,
                            c.scene_id,
                            key(&c.held)
                        )
                    })
                    .collect();
                write!(f, "reserved by other nodes: {}", held.join("; "))
            }
            Self::Refused(reason) => write!(f, "refused: {reason}"),
            Self::Stopped => f.write_str("the plugin isn't running"),
        }
    }
}

impl std::error::Error for ReserveError {}

/// The plugin's handle to its reservations; cheap to clone.
#[derive(Clone, Default)]
pub struct Reservations {
    inner: Arc<Inner>,
}

#[derive(Default)]
struct Inner {
    client: OnceLock<Weak<HubClient>>,
    /// Requests sent on the current connection, by id.
    pending: Mutex<HashMap<u64, oneshot::Sender<ReserveResult>>>,
    next_id: AtomicU64,
}

impl Reservations {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reserves every one of `resources` for this node, or none. Waits for
    /// the connection to the hub; a request cut off by a reconnect is sent
    /// again (reserving what the node holds is granted).
    pub async fn reserve(
        &self,
        resources: impl IntoIterator<Item = Resource>,
    ) -> Result<(), ReserveError> {
        let resources: Vec<Resource> = resources.into_iter().collect();
        if resources.is_empty() {
            return Ok(());
        }
        loop {
            let client = self.client()?;
            client.wait_for(Stage::Ready).await;
            let request_id = self.inner.next_id.fetch_add(1, Ordering::Relaxed) + 1;
            let (tx, rx) = oneshot::channel();
            self.inner.pending.lock().insert(request_id, tx);
            let request = Reserve {
                request_id,
                resources: resources.clone(),
            };
            match client.send_reservation(&request).await {
                Ok(true) => {}
                Ok(false) => {
                    self.inner.pending.lock().remove(&request_id);
                    return Err(ReserveError::NotOffered);
                }
                Err(_) => {
                    self.inner.pending.lock().remove(&request_id);
                    continue;
                }
            }
            drop(client);
            match rx.await {
                Ok(result) if result.granted => return Ok(()),
                Ok(result) if !result.error.is_empty() => {
                    return Err(ReserveError::Refused(result.error));
                }
                Ok(result) => return Err(ReserveError::Conflicts(result.conflicts)),
                Err(_) => continue, // the connection ended first: again
            }
        }
    }

    /// Releases what this plugin reserved with [`Reservations::reserve`]
    /// (`resources`; empty: every one). What the node's settings declare
    /// stays reserved. Waits for the connection to the hub.
    pub async fn release(
        &self,
        resources: impl IntoIterator<Item = Resource>,
    ) -> Result<(), ReserveError> {
        let release = Release {
            resources: resources.into_iter().collect(),
        };
        loop {
            let client = self.client()?;
            client.wait_for(Stage::Ready).await;
            match client.send_reservation(&release).await {
                Ok(true) => return Ok(()),
                Ok(false) => return Err(ReserveError::NotOffered),
                Err(_) => continue,
            }
        }
    }

    fn client(&self) -> Result<Arc<HubClient>, ReserveError> {
        self.inner
            .client
            .get()
            .and_then(Weak::upgrade)
            .ok_or(ReserveError::Stopped)
    }

    /// The runner's client: requests go through it.
    pub(crate) fn attach(&self, client: &Arc<HubClient>) {
        let _ = self.inner.client.set(Arc::downgrade(client));
    }

    /// The hub's answer to request `result.request_id`.
    pub(crate) fn answered(&self, result: ReserveResult) {
        if let Some(tx) = self.inner.pending.lock().remove(&result.request_id) {
            let _ = tx.send(result);
        }
    }

    /// The connection ended: requests waiting on it are sent again.
    pub(crate) fn connection_ended(&self) {
        self.inner.pending.lock().clear();
    }
}
