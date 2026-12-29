//! The node's state kept by the hub (capability `STATE`): a keyed store the
//! server provides, so the state follows the node wherever it runs.
//!
//! Create a [`State`], offer it with `InitializeRequest::with_state`, and use
//! it once the plugin runs: [`State::get`], [`State::scan`],
//! [`State::outbox`], [`State::commit`]. The hub enables the capability only
//! for a node set to keep its state there; [`State::ready`] says whether it
//! did, so a plugin that needs it can refuse to start without.
//!
//! Each call is a round trip to the hub and its store: cheaper per call than
//! nothing, but dearer under load than a store the plugin talks to itself.
//! Reads (`get`, `scan`, `outbox`) cut off by a reconnect are sent again; so
//! is a commit with an outbox id (a repeat of an applied one is answered
//! [`StateError::AlreadyApplied`]); a commit without one isn't
//! ([`StateError::Interrupted`]: it may or may not have been applied).
//!
//! With `SLOTS` (a partitioned scene's plugin), each slot's keys are its
//! own: [`State::in_slot`] gives the handle for one slot, and a request for
//! a slot that isn't the plugin's here fails [`StateError::NotHeld`].
//!
//! A plugin that waits for its state from synchronous code on the runner's
//! task (`block_in_place` in `process_event`) blocks the reconnect it would
//! wait for: [`State::no_wait`] makes a request fail with
//! [`StateError::Interrupted`] (retryable) when its connection ends or none
//! is ready, instead of waiting for the next one.

use crate::plugin::msg_client::{HubClient, Stage};
use crate::plugin::trace;
use crate::schema::protocol::{
    StateChange, StateCommit, StateEntry, StateGet, StateOptions, StateOutbox, StateResult,
    StateScan, state_status::Enum as Status,
};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use tokio::sync::{Semaphore, oneshot, watch};

/// Requests a plugin may have outstanding at once.
pub const MAX_OUTSTANDING: usize = 16;
/// The most entries one scan returns.
pub const MAX_SCAN: u32 = 10_000;
/// The longest key, in bytes.
pub const MAX_KEY_BYTES: usize = 1024;
/// The largest value, in bytes.
pub const MAX_VALUE_BYTES: usize = 4 * 1024 * 1024;
/// The hub's default outbox window.
pub const DEFAULT_OUTBOX_WINDOW: u64 = 10_000;
/// The largest outbox window a plugin may ask for.
pub const MAX_OUTBOX_WINDOW: u64 = 1_000_000;

/// Why a state call didn't succeed.
#[derive(Debug, Clone, PartialEq)]
pub enum StateError {
    /// The hub didn't enable `STATE` for this node (it isn't set to keep its
    /// state there, or the hub is older).
    NotOffered,
    /// A commit's outbox id was recorded before: nothing was applied; the
    /// recorded data.
    AlreadyApplied(Vec<u8>),
    /// The request is wrong or a limit refused it.
    Refused(String),
    /// The node's scene is owned elsewhere now: stop.
    Fenced(String),
    /// `SLOTS`: the request's slot isn't the plugin's here (released, or
    /// never claimed): drop what's being done for it.
    NotHeld(String),
    /// The store didn't answer; try again later.
    Unavailable(String),
    /// A commit without an outbox id was cut off by a reconnect: it may or
    /// may not have been applied.
    Interrupted,
    /// The plugin isn't running (no runner was given this handle, or it
    /// ended).
    Stopped,
}

impl StateError {
    /// Worth trying again later.
    pub fn retryable(&self) -> bool {
        matches!(self, Self::Unavailable(_) | Self::Interrupted)
    }
}

impl std::fmt::Display for StateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotOffered => f.write_str("the hub doesn't keep this node's state"),
            Self::AlreadyApplied(_) => f.write_str("the commit was applied before"),
            Self::Refused(m) => write!(f, "state request refused: {m}"),
            Self::Fenced(m) => write!(f, "the node runs elsewhere now: {m}"),
            Self::NotHeld(m) => write!(f, "the slot isn't this plugin's here: {m}"),
            Self::Unavailable(m) => write!(f, "the state store didn't answer: {m}"),
            Self::Interrupted => {
                f.write_str("cut off by the connection's end (a commit may have been applied)")
            }
            Self::Stopped => f.write_str("the plugin isn't running"),
        }
    }
}

impl std::error::Error for StateError {}

/// One key's change in a commit.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    /// Set the value; `ttl_ms` 0 = kept until changed or deleted.
    Put {
        value: Vec<u8>,
        ttl_ms: u64,
    },
    Delete,
}

/// A page of a scan.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Scanned {
    pub entries: Vec<(String, Vec<u8>)>,
    /// More entries in the range past the last one.
    pub more: bool,
}

/// The node's totals after a commit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub keys: u64,
    pub bytes: u64,
}

/// Whether the hub keeps this node's state, once the first connection is
/// accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Offered {
    Unknown,
    Yes,
    No,
}

/// The plugin's handle to its state; cheap to clone.
#[derive(Clone)]
pub struct State {
    inner: Arc<Inner>,
    /// The slot its requests are about (`None`: slot 0, unnamed).
    slot: Option<u32>,
}

struct Inner {
    options: StateOptions,
    client: OnceLock<Weak<HubClient>>,
    /// Requests sent on the current connection, by id.
    pending: Mutex<HashMap<u64, oneshot::Sender<StateResult>>>,
    next_id: AtomicU64,
    permits: Semaphore,
    offered: watch::Sender<Offered>,
    /// Requests fail instead of waiting for a connection ([`State::no_wait`]).
    no_wait: AtomicBool,
}

impl Default for State {
    fn default() -> Self {
        Self::new(0, 0)
    }
}

impl State {
    /// `outbox_window`: the recent outbox records the hub keeps (0 = its
    /// default, [`DEFAULT_OUTBOX_WINDOW`]; at most [`MAX_OUTBOX_WINDOW`]);
    /// `outbox_ttl_ms`: older records go too (0 = no age limit).
    pub fn new(outbox_window: u64, outbox_ttl_ms: u64) -> Self {
        Self {
            inner: Arc::new(Inner {
                options: StateOptions {
                    outbox_window: outbox_window.min(MAX_OUTBOX_WINDOW),
                    outbox_ttl_ms,
                },
                client: OnceLock::new(),
                pending: Mutex::new(HashMap::new()),
                next_id: AtomicU64::new(0),
                permits: Semaphore::new(MAX_OUTSTANDING),
                offered: watch::Sender::new(Offered::Unknown),
                no_wait: AtomicBool::new(false),
            }),
            slot: None,
        }
    }

    /// The same state, for `slot`'s keys (capability `SLOTS`): every
    /// request names the slot.
    pub fn in_slot(&self, slot: u32) -> Self {
        Self {
            inner: self.inner.clone(),
            slot: Some(slot),
        }
    }

    /// The slot this handle's requests are about (`None`: unnamed, slot 0).
    pub fn slot(&self) -> Option<u32> {
        self.slot
    }

    /// Requests never wait for a connection: one made while none is ready,
    /// or cut off by its end, fails with [`StateError::Interrupted`]
    /// (retryable), reads and commits with an outbox id too. For plugins
    /// calling from synchronous code on the runner's task, which can't
    /// reconnect while they wait.
    pub fn no_wait(self) -> Self {
        self.inner.no_wait.store(true, Ordering::Relaxed);
        self
    }

    fn waits(&self) -> bool {
        !self.inner.no_wait.load(Ordering::Relaxed)
    }

    /// What `Initialize.state` carries.
    pub(crate) fn options(&self) -> StateOptions {
        self.inner.options
    }

    /// Waits for the hub to accept the plugin, then says whether it keeps
    /// this node's state (`Err(NotOffered)`: it doesn't).
    pub async fn ready(&self) -> Result<(), StateError> {
        self.client()?;
        let mut rx = self.inner.offered.subscribe();
        // Looked at once: between a look and a wait, the connection may end.
        let offered = if self.waits() {
            *rx.wait_for(|o| *o != Offered::Unknown)
                .await
                .map_err(|_| StateError::Stopped)?
        } else {
            *rx.borrow()
        };
        match offered {
            Offered::Yes => Ok(()),
            Offered::Unknown => Err(StateError::Interrupted),
            Offered::No => Err(StateError::NotOffered),
        }
    }

    /// The committed, unexpired values of `keys` (absent keys left out).
    pub async fn get(
        &self,
        keys: impl IntoIterator<Item = impl Into<String>>,
    ) -> Result<Vec<(String, Vec<u8>)>, StateError> {
        let keys: Vec<String> = keys.into_iter().map(Into::into).collect();
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        check_keys(keys.iter())?;
        let result = self
            .request(true, |request_id| StateGet {
                request_id,
                keys: keys.clone(),
                slot: self.slot,
            })
            .await?;
        Ok(entries(result.entries))
    }

    /// The committed, unexpired entries with `from <= key < to` (by bytes;
    /// `to` empty = no upper bound), in key order, at most `limit`
    /// (1..[`MAX_SCAN`]).
    pub async fn scan(&self, from: &str, to: &str, limit: u32) -> Result<Scanned, StateError> {
        let limit = limit.clamp(1, MAX_SCAN);
        let result = self
            .request(true, |request_id| StateScan {
                request_id,
                from: from.to_string(),
                to: to.to_string(),
                limit,
                slot: self.slot,
            })
            .await?;
        Ok(Scanned {
            entries: entries(result.entries),
            more: result.more,
        })
    }

    /// The data recorded with outbox id `id`, if it's still kept.
    pub async fn outbox(&self, id: &str) -> Result<Option<Vec<u8>>, StateError> {
        let result = self
            .request(true, |request_id| StateOutbox {
                request_id,
                id: id.to_string(),
            })
            .await?;
        Ok(result.found.then_some(result.outbox_data))
    }

    /// Applies every change and records `outbox` (id, data) at once, or
    /// nothing. [`StateError::AlreadyApplied`] when the outbox id is recorded
    /// already.
    pub async fn commit(
        &self,
        changes: impl IntoIterator<Item = (String, Change)>,
        outbox: Option<(&str, &[u8])>,
    ) -> Result<Usage, StateError> {
        let changes: Vec<StateChange> = changes
            .into_iter()
            .map(|(key, change)| match change {
                Change::Put { value, ttl_ms } => StateChange {
                    key,
                    value,
                    delete: false,
                    ttl_ms,
                },
                Change::Delete => StateChange {
                    key,
                    value: Vec::new(),
                    delete: true,
                    ttl_ms: 0,
                },
            })
            .collect();
        check_keys(changes.iter().map(|c| &c.key))?;
        if let Some(c) = changes.iter().find(|c| c.value.len() > MAX_VALUE_BYTES) {
            return Err(StateError::Refused(format!(
                "the value of {:?} has {} bytes; at most {MAX_VALUE_BYTES}",
                c.key,
                c.value.len()
            )));
        }
        let (outbox_id, outbox_data) = outbox
            .map(|(id, data)| (id.to_string(), data.to_vec()))
            .unwrap_or_default();
        let resend = !outbox_id.is_empty();
        let result = self
            .request(resend, |request_id| StateCommit {
                request_id,
                changes: changes.clone(),
                outbox_id: outbox_id.clone(),
                outbox_data: outbox_data.clone(),
                slot: self.slot,
            })
            .await?;
        Ok(Usage {
            keys: result.usage_keys,
            bytes: result.usage_bytes,
        })
    }

    /// Sends a request once the connection is ready and waits for its
    /// result; a request cut off by a reconnect is sent again if `resend`.
    async fn request<M: crate::plugin::frame::WireMessage>(
        &self,
        resend: bool,
        make: impl Fn(u64) -> M,
    ) -> Result<StateResult, StateError> {
        use crate::schema::protocol::msg_code::Enum as MsgCode;
        let mut span = trace::client(match M::CODE {
            MsgCode::StateGet => "state get",
            MsgCode::StateScan => "state scan",
            MsgCode::StateCommit => "state commit",
            _ => "state outbox",
        });
        let result = self.exchange(resend, make).await;
        match &result {
            // An answer, not a failure: the input was handled before.
            Err(StateError::AlreadyApplied(_)) => span.set("already_applied", true),
            Err(e) => span.fail(e),
            Ok(_) => {}
        }
        result
    }

    async fn exchange<M: crate::plugin::frame::WireMessage>(
        &self,
        resend: bool,
        make: impl Fn(u64) -> M,
    ) -> Result<StateResult, StateError> {
        let _permit = self
            .inner
            .permits
            .acquire()
            .await
            .map_err(|_| StateError::Stopped)?;
        loop {
            let client = self.client()?;
            if self.waits() {
                client.wait_for(Stage::Ready).await;
            } else if client.stage() != Stage::Ready {
                // No waiting after this look, even for a moment: the
                // connection may end right now, and the caller blocks the
                // task that would make the next. (Sending fails then.)
                return Err(StateError::Interrupted);
            }
            let request_id = self.inner.next_id.fetch_add(1, Ordering::Relaxed) + 1;
            let (tx, rx) = oneshot::channel();
            self.inner.pending.lock().insert(request_id, tx);
            match client.send_state(&make(request_id)).await {
                Ok(true) => {}
                Ok(false) => {
                    self.inner.pending.lock().remove(&request_id);
                    return Err(StateError::NotOffered);
                }
                Err(_) => {
                    self.inner.pending.lock().remove(&request_id);
                    if !self.waits() {
                        return Err(StateError::Interrupted);
                    }
                    continue;
                }
            }
            drop(client);
            match rx.await {
                Ok(result) => return outcome(result),
                Err(_) if resend && self.waits() => continue,
                Err(_) => return Err(StateError::Interrupted),
            }
        }
    }

    fn client(&self) -> Result<Arc<HubClient>, StateError> {
        self.inner
            .client
            .get()
            .and_then(Weak::upgrade)
            .ok_or(StateError::Stopped)
    }

    /// The runner's client: requests go through it.
    pub(crate) fn attach(&self, client: &Arc<HubClient>) {
        let _ = self.inner.client.set(Arc::downgrade(client));
    }

    /// A connection was accepted, with `STATE` or without.
    pub(crate) fn accepted(&self, enabled: bool) {
        self.inner
            .offered
            .send_replace(if enabled { Offered::Yes } else { Offered::No });
    }

    /// The hub's answer to request `result.request_id`.
    pub(crate) fn answered(&self, result: StateResult) {
        if let Some(tx) = self.inner.pending.lock().remove(&result.request_id) {
            let _ = tx.send(result);
        }
    }

    /// The connection ended: requests waiting on it are sent again (or
    /// reported interrupted).
    pub(crate) fn connection_ended(&self) {
        self.inner.pending.lock().clear();
        self.inner.offered.send_replace(Offered::Unknown);
    }
}

fn outcome(result: StateResult) -> Result<StateResult, StateError> {
    match Status::try_from(result.status).unwrap_or(Status::Undefined) {
        Status::Ok => Ok(result),
        Status::AlreadyApplied => Err(StateError::AlreadyApplied(result.outbox_data)),
        Status::Refused => Err(StateError::Refused(result.message)),
        Status::Fenced => Err(StateError::Fenced(result.message)),
        Status::Unavailable => Err(StateError::Unavailable(result.message)),
        Status::NotHeld => Err(StateError::NotHeld(result.message)),
        Status::Undefined => Err(StateError::Refused(format!(
            "the hub answered without a status: {}",
            result.message
        ))),
    }
}

fn entries(entries: Vec<StateEntry>) -> Vec<(String, Vec<u8>)> {
    entries.into_iter().map(|e| (e.key, e.value)).collect()
}

fn check_keys<'a>(keys: impl Iterator<Item = &'a String>) -> Result<(), StateError> {
    for key in keys {
        if key.is_empty() || key.len() > MAX_KEY_BYTES {
            return Err(StateError::Refused(format!(
                "a key must have 1..{MAX_KEY_BYTES} bytes ({} has {})",
                truncate(key),
                key.len()
            )));
        }
    }
    Ok(())
}

fn truncate(key: &str) -> String {
    let mut end = key.len().min(40);
    while !key.is_char_boundary(end) {
        end -= 1;
    }
    format!("{:?}", &key[..end])
}
