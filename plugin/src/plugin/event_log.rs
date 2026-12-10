//! The event log (capability `EVENT_LOG`): a plugin that keeps a log of the
//! events it received (a debug sink) lets the hub read it.
//!
//! The plugin implements [`EventLogStore`] (pages of entries, read on a
//! blocking thread), wraps it in an [`EventLog`], offers it with
//! `InitializeRequest::with_event_log`, and calls [`EventLog::appended`] after
//! each entry is logged, so following queries see it. The SDK answers the
//! hub's queries: it checks them, runs the page, trims results to
//! [`MAX_RESULT_BYTES`], matches follows against new entries (the common
//! fields here, text through the store) and drops what a slow link can't
//! take, counting it as `missed`.

use crate::plugin::frame::encode_message;
use crate::plugin::msg_client::HubClient;
use crate::schema::protocol::{
    EventLogCancel, EventLogEntry, EventLogFeatures, EventLogFilter, EventLogQuery, EventLogResult,
};
use parking_lot::Mutex;
use prost::Message;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// Most entries in a page.
pub const MAX_LIMIT: u32 = 1000;
/// Most queries open at once on one connection.
pub const MAX_OPEN_QUERIES: usize = 16;
/// A result's largest encoded size: entries beyond it go to the next result
/// (a page says `more`).
pub const MAX_RESULT_BYTES: usize = 4 * 1024 * 1024;
/// New entries a follow keeps while it's sending; beyond that they're missed.
pub const MAX_FOLLOW_BACKLOG: usize = 1000;
/// Entries in one follow update.
const FOLLOW_BATCH: usize = 256;

/// A page of the log.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Page {
    /// In the query's order.
    pub entries: Vec<EventLogEntry>,
    /// More entries match beyond these, in the query's order.
    pub more: bool,
}

/// Where a plugin's log lives. Calls are blocking: the SDK makes them on a
/// blocking thread.
pub trait EventLogStore: Send + Sync + 'static {
    /// Names the log; changes when the log starts over (its `log_seq` starts
    /// again).
    fn log_id(&self) -> String;

    /// The entries matching `query.filter`, in its order, at most
    /// `query.limit` of them (already checked to be 1 to [`MAX_LIMIT`]). A
    /// `text` filter comes only when the log offers text search. Payloads may
    /// be left in: the SDK leaves out those over `max_payload_bytes`.
    fn page(&self, query: &EventLogQuery) -> Result<Page, String>;

    /// Whether `entry` matches a `text` filter (new entries for follows).
    fn matches_text(&self, entry: &EventLogEntry, text: &str) -> bool;
}

/// A plugin's event log: what the SDK serves the hub from. Cheap to clone.
#[derive(Clone)]
pub struct EventLog {
    inner: Arc<Inner>,
}

struct Inner {
    store: Arc<dyn EventLogStore>,
    features: EventLogFeatures,
    /// Queries open on the current connection.
    open: Mutex<Open>,
}

#[derive(Default)]
struct Open {
    conn: u64,
    /// Ends every query of the connection.
    ended: CancellationToken,
    queries: HashMap<u64, Arc<Query>>,
}

struct Query {
    filter: EventLogFilter,
    max_payload_bytes: u32,
    cancel: CancellationToken,
    follow: Option<Follow>,
}

struct Follow {
    state: Mutex<FollowState>,
    wake: Notify,
}

#[derive(Default)]
struct FollowState {
    /// The page's newest entry, once it's known (entries up to it were in it).
    after: Option<u64>,
    pending: VecDeque<EventLogEntry>,
    missed: u64,
}

impl EventLog {
    pub fn new(store: Arc<dyn EventLogStore>, features: EventLogFeatures) -> Self {
        Self {
            inner: Arc::new(Inner {
                store,
                features,
                open: Mutex::new(Open::default()),
            }),
        }
    }

    pub fn features(&self) -> EventLogFeatures {
        self.inner.features
    }

    /// Entries just logged, oldest first: following queries that match get
    /// them. Never waits.
    pub fn appended(&self, entries: &[EventLogEntry]) {
        let follows: Vec<Arc<Query>> = {
            let open = self.inner.open.lock();
            open.queries
                .values()
                .filter(|q| q.follow.is_some())
                .cloned()
                .collect()
        };
        for query in follows {
            let Some(follow) = &query.follow else {
                continue;
            };
            let matching: Vec<&EventLogEntry> = entries
                .iter()
                .filter(|e| matches(&query.filter, e, self.inner.store.as_ref()))
                .collect();
            if matching.is_empty() {
                continue;
            }
            let mut state = follow.state.lock();
            for entry in matching {
                if state.pending.len() >= MAX_FOLLOW_BACKLOG {
                    state.missed += 1;
                } else {
                    state.pending.push_back(entry.clone());
                }
            }
            drop(state);
            follow.wake.notify_one();
        }
    }

    /// A new connection: the old one's queries end.
    pub(crate) fn connected(&self, conn: u64) {
        let mut open = self.inner.open.lock();
        open.ended.cancel();
        *open = Open {
            conn,
            ..Open::default()
        };
    }

    /// The connection ended: its queries end.
    pub(crate) fn ended(&self) {
        let mut open = self.inner.open.lock();
        open.ended.cancel();
        open.queries.clear();
    }

    pub(crate) fn cancel(&self, conn: u64, cancel: &EventLogCancel) {
        let open = self.inner.open.lock();
        if open.conn == conn
            && let Some(query) = open.queries.get(&cancel.query_id)
        {
            query.cancel.cancel();
        }
    }

    /// Starts answering `query` from the hub on connection `conn`. A query
    /// that breaks the rules is answered with an error (and ends there).
    pub(crate) fn start(&self, client: Arc<HubClient>, conn: u64, query: EventLogQuery) {
        let id = query.query_id;
        let refused = |error: String| {
            let client = client.clone();
            let log_id = self.inner.store.log_id();
            tokio::spawn(async move {
                let result = EventLogResult {
                    query_id: id,
                    log_id,
                    error,
                    done: true,
                    ..Default::default()
                };
                let _ = client.send_event_log(conn, &encode_message(&result)).await;
            });
        };
        if let Some(problem) = self.check(&query) {
            return refused(problem);
        }
        let filter = query.filter.clone().unwrap_or_default();
        let (state, ended) = {
            let mut open = self.inner.open.lock();
            if open.conn != conn {
                return; // an old connection
            }
            if open.queries.contains_key(&id) {
                drop(open);
                return refused(format!("query {id} is already open"));
            }
            if open.queries.len() >= MAX_OPEN_QUERIES {
                drop(open);
                return refused(format!(
                    "too many open queries (at most {MAX_OPEN_QUERIES})"
                ));
            }
            let state = Arc::new(Query {
                filter,
                max_payload_bytes: query.max_payload_bytes,
                cancel: CancellationToken::new(),
                follow: query.follow.then(|| Follow {
                    state: Mutex::new(FollowState::default()),
                    wake: Notify::new(),
                }),
            });
            open.queries.insert(id, state.clone());
            (state, open.ended.clone())
        };
        let log = self.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = ended.cancelled() => {}
                () = log.serve(&client, conn, &query, &state) => {}
            }
            let mut open = log.inner.open.lock();
            if open.conn == conn {
                open.queries.remove(&id);
            }
        });
    }

    fn check(&self, query: &EventLogQuery) -> Option<String> {
        if query.query_id == 0 {
            return Some("query_id 0 isn't allowed".into());
        }
        if !(1..=MAX_LIMIT).contains(&query.limit) {
            return Some(format!(
                "limit {} isn't within 1 to {MAX_LIMIT}",
                query.limit
            ));
        }
        let text = query.filter.as_ref().is_some_and(|f| !f.text.is_empty());
        if text && !self.inner.features.text_search {
            return Some("this event log has no text search".into());
        }
        None
    }

    async fn serve(&self, client: &HubClient, conn: u64, query: &EventLogQuery, state: &Query) {
        let id = query.query_id;
        let store = self.inner.store.clone();
        let log_id = store.log_id();
        let read = {
            let query = query.clone();
            tokio::task::spawn_blocking(move || store.page(&query))
        };
        let page = tokio::select! {
            _ = state.cancel.cancelled() => {
                let _ = send(client, conn, done(id, log_id)).await;
                return;
            }
            page = read => page,
        };
        let page = match page {
            Ok(Ok(page)) => page,
            Ok(Err(error)) => {
                let result = EventLogResult {
                    error,
                    ..done(id, log_id)
                };
                let _ = send(client, conn, result).await;
                return;
            }
            Err(err) => {
                let result = EventLogResult {
                    error: format!("reading the log failed: {err}"),
                    ..done(id, log_id)
                };
                let _ = send(client, conn, result).await;
                return;
            }
        };
        let newest = page.entries.iter().map(|e| e.log_seq).max();
        let (entries, rest) = fit(page.entries, state.max_payload_bytes);
        let result = EventLogResult {
            query_id: id,
            log_id: log_id.clone(),
            entries,
            more: page.more || !rest.is_empty(),
            done: state.follow.is_none(),
            ..Default::default()
        };
        if send(client, conn, result).await.is_err() {
            return;
        }
        let Some(follow) = &state.follow else {
            return;
        };
        follow.state.lock().after = Some(newest.unwrap_or(0));
        loop {
            let (entries, missed) = {
                let mut s = follow.state.lock();
                let after = s.after.unwrap_or(0);
                s.pending.retain(|e| e.log_seq > after);
                let n = s.pending.len().min(FOLLOW_BATCH);
                let entries: Vec<EventLogEntry> = s.pending.drain(..n).collect();
                if let Some(last) = entries.last() {
                    s.after = Some(last.log_seq);
                }
                (entries, std::mem::take(&mut s.missed))
            };
            if entries.is_empty() && missed == 0 {
                tokio::select! {
                    _ = state.cancel.cancelled() => break,
                    _ = follow.wake.notified() => continue,
                }
            }
            let (entries, rest) = fit(entries, state.max_payload_bytes);
            if !rest.is_empty() {
                // What didn't fit goes back to the front, for the next result.
                let mut s = follow.state.lock();
                if let Some(first) = rest.first() {
                    s.after = Some(first.log_seq.saturating_sub(1));
                }
                for entry in rest.into_iter().rev() {
                    s.pending.push_front(entry);
                }
            }
            let result = EventLogResult {
                query_id: id,
                log_id: log_id.clone(),
                entries,
                missed,
                ..Default::default()
            };
            if send(client, conn, result).await.is_err() {
                return;
            }
        }
        let _ = send(client, conn, done(id, log_id)).await;
    }
}

/// The `done` result of a query.
fn done(query_id: u64, log_id: String) -> EventLogResult {
    EventLogResult {
        query_id,
        log_id,
        done: true,
        ..Default::default()
    }
}

async fn send(client: &HubClient, conn: u64, result: EventLogResult) -> std::io::Result<()> {
    client.send_event_log(conn, &encode_message(&result)).await
}

/// Leaves out payloads over `max_payload_bytes` and keeps the entries that
/// fit in one result (at least one). Returns them and the rest.
fn fit(
    entries: Vec<EventLogEntry>,
    max_payload_bytes: u32,
) -> (Vec<EventLogEntry>, Vec<EventLogEntry>) {
    let mut kept = Vec::with_capacity(entries.len());
    let mut size = 64; // the result's own fields
    let mut entries = entries.into_iter();
    for mut entry in entries.by_ref() {
        if max_payload_bytes > 0
            && entry
                .payload
                .as_ref()
                .is_some_and(|p| p.encoded_len() > max_payload_bytes as usize)
        {
            entry.payload = None;
            entry.payload_omitted = true;
        }
        let len = entry.encoded_len() + 8;
        if !kept.is_empty() && size + len > MAX_RESULT_BYTES {
            let mut rest = vec![entry];
            rest.extend(entries);
            return (kept, rest);
        }
        size += len;
        kept.push(entry);
    }
    (kept, Vec::new())
}

/// Whether `entry` matches `filter` (follows: new entries).
pub fn matches(filter: &EventLogFilter, entry: &EventLogEntry, store: &dyn EventLogStore) -> bool {
    if filter.after_seq > 0 && entry.log_seq <= filter.after_seq {
        return false;
    }
    if filter.before_seq > 0 && entry.log_seq >= filter.before_seq {
        return false;
    }
    let time = entry.receive_time.as_ref().map(|t| (t.seconds, t.nanos));
    if let Some(from) = &filter.from_time
        && time.is_none_or(|t| t < (from.seconds, from.nanos))
    {
        return false;
    }
    if let Some(to) = &filter.to_time
        && time.is_none_or(|t| t >= (to.seconds, to.nanos))
    {
        return false;
    }
    let meta = entry.metadata.clone().unwrap_or_default();
    let any = |list: &[String], value: &str| list.is_empty() || list.iter().any(|v| v == value);
    if !any(&filter.event_ids, &meta.event_id)
        || !any(&filter.trace_ids, &meta.trace_id)
        || !any(&filter.origin_node_ids, &meta.origin_node_id)
    {
        return false;
    }
    filter.text.is_empty() || store.matches_text(entry, &filter.text)
}
