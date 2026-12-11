//! Nodes' event logs (plugins with the `EVENT_LOG` capability, such as the
//! debug sink), read over the hub: pages of entries and streams of new
//! ones, per node or merged across a scene's nodes. The plugin keeps the
//! log; this server keeps nothing, so a log is readable while its node runs.

use super::api::Svc;
use super::api_scene_stream::scene_node;
use super::api_stream::json_event;
use crate::modules::api_error::{ApiError, ErrorBody, api_error};
use crate::modules::hub::event_log::{EventLogError, EventLogInfo, EventLogs};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::get;
use axum::{Json, Router};
use flwrs_plugin::schema::protocol::{EventLogEntry, EventLogFilter, EventLogQuery};
use futures_util::Stream;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::convert::Infallible;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use utoipa::{IntoParams, OpenApi, ToSchema};

/// Entries in a page unless the request says.
const DEFAULT_LIMIT: u32 = 100;
/// Payloads larger than this are left out unless the request says.
const DEFAULT_MAX_PAYLOAD_BYTES: u32 = 64 * 1024;
/// Entries a stream asks for when it resumes after a position.
const CATCH_UP_LIMIT: u32 = 1000;
/// Before trying a node's log again after a failure.
const RETRY_DELAY: Duration = Duration::from_secs(2);
/// Items waiting for a stream's reader.
const STREAM_BACKLOG: usize = 64;

#[derive(Clone)]
pub(crate) struct EventsState {
    pub scenes: Svc,
    pub logs: EventLogs,
    /// Ends the streams (the HTTP server is stopping).
    pub stopping: CancellationToken,
}

/// The order of a page.
#[derive(Deserialize, ToSchema, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Order {
    #[default]
    Newest,
    Oldest,
}

/// Which entries, for pages and streams. Lists are comma-separated; each
/// condition set must hold.
#[derive(Deserialize, IntoParams, Debug, Default, Clone)]
#[into_params(parameter_in = Query)]
pub(crate) struct EventsParams {
    /// Newest first (default) or oldest first. Pages only.
    order: Option<Order>,
    /// Entries in the page: 1 to 1000 (default 100). Pages only.
    limit: Option<u32>,
    /// Entries numbered above this (a node's page; a stream resumes after it).
    after_seq: Option<u64>,
    /// Entries numbered below this (a node's page).
    before_seq: Option<u64>,
    /// Entries received at or after this time (Unix milliseconds).
    from_time: Option<i64>,
    /// Entries received before this time (Unix milliseconds).
    to_time: Option<i64>,
    /// Event ids (any of).
    event_id: Option<String>,
    /// Trace ids (any of).
    trace_id: Option<String>,
    /// Origin node ids (any of).
    origin_node_id: Option<String>,
    /// Entries whose contents contain this text (logs with text search).
    text: Option<String>,
    /// Payloads larger than this (encoded) are left out (default 65536;
    /// 0 = no limit).
    max_payload_bytes: Option<u32>,
    /// Scene-wide: only these nodes' logs (default: all of them).
    node_id: Option<String>,
    /// Scene-wide pages: where the previous page ended (its `cursor`).
    cursor: Option<String>,
}

fn list(value: &Option<String>) -> Vec<String> {
    value
        .as_deref()
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn ms_timestamp(ms: i64) -> pbjson_types::Timestamp {
    pbjson_types::Timestamp {
        seconds: ms.div_euclid(1000),
        nanos: (ms.rem_euclid(1000) * 1_000_000) as i32,
    }
}

fn timestamp_ms(t: &pbjson_types::Timestamp) -> i64 {
    t.seconds * 1000 + i64::from(t.nanos) / 1_000_000
}

impl EventsParams {
    fn filter(&self) -> EventLogFilter {
        EventLogFilter {
            after_seq: self.after_seq.unwrap_or(0),
            before_seq: self.before_seq.unwrap_or(0),
            from_time: self.from_time.map(ms_timestamp),
            to_time: self.to_time.map(ms_timestamp),
            event_ids: list(&self.event_id),
            trace_ids: list(&self.trace_id),
            origin_node_ids: list(&self.origin_node_id),
            text: self.text.clone().unwrap_or_default(),
        }
    }

    fn limit(&self) -> Result<u32, ApiError> {
        let limit = self.limit.unwrap_or(DEFAULT_LIMIT);
        if (1..=1000).contains(&limit) {
            Ok(limit)
        } else {
            Err(api_error(
                StatusCode::BAD_REQUEST,
                "invalid request",
                vec![format!("limit {limit} isn't within 1 to 1000")],
            ))
        }
    }

    fn max_payload_bytes(&self) -> u32 {
        self.max_payload_bytes.unwrap_or(DEFAULT_MAX_PAYLOAD_BYTES)
    }

    fn wants_text(&self) -> bool {
        self.text.as_deref().is_some_and(|t| !t.is_empty())
    }
}

/// One logged event.
#[derive(Serialize, ToSchema, Debug, Clone, PartialEq)]
pub(crate) struct EventEntry {
    /// The node whose log it's in.
    pub node_id: String,
    /// Its number in the node's log (in the order it arrived).
    pub log_seq: u64,
    /// When the node received it (Unix milliseconds).
    pub receive_time: Option<i64>,
    pub event_id: String,
    pub trace_id: String,
    /// The node that made the event.
    pub origin_node_id: String,
    pub hops: u32,
    /// When the event was made (Unix milliseconds).
    pub create_time: Option<i64>,
    /// The delivery attempt it arrived with.
    pub attempt: u32,
    /// Its encoded size, in bytes.
    pub size: u32,
    /// The payload as JSON; null when it's left out.
    #[schema(value_type = Object)]
    pub payload: Option<serde_json::Value>,
    /// The payload is left out (too large, or not kept).
    pub payload_omitted: bool,
}

fn entry_view(node_id: &str, entry: EventLogEntry) -> EventEntry {
    let meta = entry.metadata.unwrap_or_default();
    let payload = entry.payload.map(|p| {
        let value = flwrs_types::value::Value::from_payload(&p);
        flwrs_types::json::to_json(&value)
            .unwrap_or_else(|e| serde_json::json!({ "(not shown)": e }))
    });
    EventEntry {
        node_id: node_id.to_string(),
        log_seq: entry.log_seq,
        receive_time: entry.receive_time.as_ref().map(timestamp_ms),
        event_id: meta.event_id,
        trace_id: meta.trace_id,
        origin_node_id: meta.origin_node_id,
        hops: meta.hops,
        create_time: meta.create_time.as_ref().map(timestamp_ms),
        attempt: entry.attempt,
        size: entry.size,
        payload_omitted: entry.payload_omitted || payload.is_none(),
        payload,
    }
}

/// A page of a node's log.
#[derive(Serialize, ToSchema, Debug)]
pub(crate) struct EventsPage {
    /// Names the log; another value means it started over (its numbers too).
    pub log_id: String,
    /// In the page's order.
    pub entries: Vec<EventEntry>,
    /// More entries match beyond these.
    pub more: bool,
}

/// A node with an event log.
#[derive(Serialize, ToSchema, Debug, Clone, PartialEq)]
pub(crate) struct EventLogNode {
    pub node_id: String,
    pub name: Option<String>,
    pub text_search: bool,
}

/// A page merged from a scene's event logs.
#[derive(Serialize, ToSchema, Debug)]
pub(crate) struct SceneEventsPage {
    /// The nodes read (running with an event log, and asked for).
    pub nodes: Vec<EventLogNode>,
    /// In the page's order, by the time they arrived.
    pub entries: Vec<EventEntry>,
    /// More entries match beyond these.
    pub more: bool,
    /// For the next page (`cursor`), when there's more.
    pub cursor: Option<String>,
    /// Logs that couldn't be read, or were left out (no text search).
    pub problems: Vec<String>,
}

fn log_error(err: EventLogError) -> ApiError {
    let status = match err {
        EventLogError::NoLog => StatusCode::CONFLICT,
        EventLogError::Busy => StatusCode::TOO_MANY_REQUESTS,
        EventLogError::TimedOut | EventLogError::Ended => StatusCode::SERVICE_UNAVAILABLE,
        EventLogError::Failed(_) => StatusCode::BAD_GATEWAY,
    };
    api_error(status, err.to_string(), vec![])
}

/// One node's page.
async fn node_page(
    logs: &EventLogs,
    node_id: &str,
    query: EventLogQuery,
) -> Result<(String, Vec<EventEntry>, bool), EventLogError> {
    let mut open = logs.query(node_id, query)?;
    let page = open.page().await?;
    let entries = page
        .entries
        .into_iter()
        .map(|e| entry_view(node_id, e))
        .collect();
    Ok((page.log_id, entries, page.more))
}

#[utoipa::path(
    get,
    path = "/by-id/{id}/nodes/by-id/{node_id}/events",
    operation_id = "node-events",
    summary = "A page of a node's event log",
    description = "The events the node's plugin logged (e.g. a debug sink), read from the plugin while it runs. Ordered by their number in the log (the order they arrived), filtered on the common fields and, where the log offers it, by text. Page with `before_seq` (newest first) or `after_seq` (oldest first).",
    params(
        ("id" = String, Path, description = "Scene ID"),
        ("node_id" = String, Path, description = "Node ID"),
        EventsParams,
    ),
    responses(
        (status = 200, description = "The page", body = EventsPage),
        (status = 400, description = "Invalid parameters, or text search the log doesn't offer", body = ErrorBody),
        (status = 404, description = "No such scene or node", body = ErrorBody),
        (status = 409, description = "The node isn't running with an event log", body = ErrorBody),
        (status = 502, description = "The log refused the query", body = ErrorBody),
        (status = 503, description = "The log didn't answer", body = ErrorBody),
    )
)]
async fn node_events(
    State(state): State<EventsState>,
    Path((id, node_id)): Path<(String, String)>,
    Query(params): Query<EventsParams>,
) -> Result<Json<EventsPage>, ApiError> {
    scene_node(state.scenes, &id, &node_id).await?;
    let limit = params.limit()?;
    let info = state
        .logs
        .info(&node_id)
        .ok_or_else(|| log_error(EventLogError::NoLog))?;
    check_text(&params, info)?;
    let query = EventLogQuery {
        query_id: 0,
        filter: Some(params.filter()),
        newest_first: params.order.unwrap_or_default() == Order::Newest,
        limit,
        follow: false,
        max_payload_bytes: params.max_payload_bytes(),
    };
    let (log_id, entries, more) = node_page(&state.logs, &node_id, query)
        .await
        .map_err(log_error)?;
    Ok(Json(EventsPage {
        log_id,
        entries,
        more,
    }))
}

fn check_text(params: &EventsParams, info: EventLogInfo) -> Result<(), ApiError> {
    if params.wants_text() && !info.text_search {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid request",
            vec!["the node's event log has no text search".into()],
        ));
    }
    Ok(())
}

/// The scene's live nodes that run with an event log (of those asked for).
async fn log_nodes(
    state: &EventsState,
    scene_id: &str,
    wanted: &[String],
) -> Result<Vec<EventLogNode>, ApiError> {
    let nodes = state.scenes.list_nodes(scene_id).await?;
    Ok(nodes
        .into_iter()
        .filter(|n| wanted.is_empty() || wanted.contains(&n.id))
        .filter_map(|n| {
            state.logs.info(&n.id).map(|info| EventLogNode {
                node_id: n.id,
                name: n.name,
                text_search: info.text_search,
            })
        })
        .collect())
}

/// A scene-wide cursor: each node's position, `node:seq,…`.
fn parse_cursor(cursor: &Option<String>) -> Result<BTreeMap<String, u64>, ApiError> {
    let mut positions = BTreeMap::new();
    for part in list(cursor) {
        let parsed = part
            .split_once(':')
            .and_then(|(node, seq)| Some((node.to_string(), seq.parse::<u64>().ok()?)));
        let Some((node, seq)) = parsed else {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "invalid request",
                vec![format!("cursor: {part:?} isn't node:seq")],
            ));
        };
        positions.insert(node, seq);
    }
    Ok(positions)
}

#[utoipa::path(
    get,
    path = "/by-id/{id}/events",
    operation_id = "scene-events",
    summary = "A page merged from a scene's event logs",
    description = "Entries from every node of the scene that runs with an event log (or those in `node_id`), merged by the time they arrived. Page with the returned `cursor`. A log that can't be read, or has no text search for `text`, is left out and named in `problems`.",
    params(("id" = String, Path, description = "Scene ID"), EventsParams),
    responses(
        (status = 200, description = "The page", body = SceneEventsPage),
        (status = 400, description = "Invalid parameters", body = ErrorBody),
        (status = 404, description = "No such scene", body = ErrorBody),
    )
)]
async fn scene_events(
    State(state): State<EventsState>,
    Path(id): Path<String>,
    Query(params): Query<EventsParams>,
) -> Result<Json<SceneEventsPage>, ApiError> {
    state.scenes.get_scene(&id).await?;
    let limit = params.limit()?;
    let positions = parse_cursor(&params.cursor)?;
    let newest = params.order.unwrap_or_default() == Order::Newest;
    let nodes = log_nodes(&state, &id, &list(&params.node_id)).await?;
    let mut problems = vec![];
    let mut asks = vec![];
    for node in &nodes {
        if params.wants_text() && !node.text_search {
            problems.push(format!(
                "{}: no text search",
                node.name.as_deref().unwrap_or(&node.node_id)
            ));
            continue;
        }
        let mut filter = params.filter();
        if let Some(seq) = positions.get(&node.node_id) {
            if newest {
                filter.before_seq = *seq;
            } else {
                filter.after_seq = *seq;
            }
        }
        let query = EventLogQuery {
            query_id: 0,
            filter: Some(filter),
            newest_first: newest,
            limit,
            follow: false,
            max_payload_bytes: params.max_payload_bytes(),
        };
        let (logs, node_id) = (state.logs.clone(), node.node_id.clone());
        asks.push(async move { (node_id.clone(), node_page(&logs, &node_id, query).await) });
    }
    let mut all = vec![];
    let mut more = false;
    for (node_id, answer) in futures_util::future::join_all(asks).await {
        match answer {
            Ok((_, entries, node_more)) => {
                more |= node_more;
                all.extend(entries);
            }
            Err(e) => problems.push(format!("{node_id}: {e}")),
        }
    }
    // By arrival time (then node and number, so the order is stable).
    all.sort_by(|a, b| {
        let key = |e: &EventEntry| (e.receive_time, e.node_id.clone(), e.log_seq);
        if newest {
            key(b).cmp(&key(a))
        } else {
            key(a).cmp(&key(b))
        }
    });
    more |= all.len() > limit as usize;
    all.truncate(limit as usize);
    let cursor = more.then(|| {
        let mut next = positions.clone();
        for entry in &all {
            next.insert(entry.node_id.clone(), entry.log_seq);
        }
        next.iter()
            .map(|(node, seq)| format!("{node}:{seq}"))
            .collect::<Vec<_>>()
            .join(",")
    });
    Ok(Json(SceneEventsPage {
        nodes,
        entries: all,
        more,
        cursor,
        problems,
    }))
}

/// An `entries` event of a stream: new entries of one node's log.
#[derive(Serialize, ToSchema, Debug, Clone)]
pub(crate) struct StreamEntries {
    pub node_id: String,
    pub log_id: String,
    /// Oldest first.
    pub entries: Vec<EventEntry>,
    /// Entries left out since the last event, because the reader or the
    /// plugin couldn't keep up (read them with a page).
    pub missed: u64,
}

/// A `gap` event: catching up after a position found more than a stream
/// sends at once; the entries after `after_seq` are read with pages.
#[derive(Serialize, ToSchema, Debug, Clone)]
pub(crate) struct StreamGap {
    pub node_id: String,
    pub after_seq: u64,
}

/// A `node` event: a node's log came or went (its plugin connected or
/// disconnected), or started over (`log_id`).
#[derive(Serialize, ToSchema, Debug, Clone)]
pub(crate) struct StreamNode {
    pub node_id: String,
    pub connected: bool,
    pub log_id: Option<String>,
    pub text_search: bool,
}

enum Item {
    Entries(StreamEntries),
    Gap(StreamGap),
    Node(StreamNode),
    Problem(String),
}

/// Follows one node's log for a stream, across the plugin's reconnects:
/// waits for the log, resumes after the last entry sent (or starts with what
/// arrives from now on), and says when the log comes, goes or starts over.
async fn follow_node(
    logs: EventLogs,
    node_id: String,
    params: EventsParams,
    tx: mpsc::Sender<Item>,
    stop: CancellationToken,
) {
    let mut after = params.after_seq;
    let mut log_id: Option<String> = None;
    let mut changes = logs.changes();
    loop {
        let info = loop {
            if let Some(info) = logs.info(&node_id) {
                break info;
            }
            tokio::select! {
                _ = stop.cancelled() => return,
                changed = changes.changed() => if changed.is_err() { return },
            }
        };
        if params.wants_text() && !info.text_search {
            let _ = tx
                .send(Item::Problem(format!("{node_id}: no text search")))
                .await;
            return;
        }
        let resume = after.is_some();
        let mut filter = params.filter();
        filter.after_seq = after.unwrap_or(0);
        filter.before_seq = 0;
        let query = EventLogQuery {
            query_id: 0,
            filter: Some(filter),
            newest_first: !resume,
            limit: if resume { CATCH_UP_LIMIT } else { 1 },
            follow: true,
            max_payload_bytes: params.max_payload_bytes(),
        };
        let opened = logs.query(&node_id, query);
        let page = match opened {
            Ok(mut open) => match open.page().await {
                Ok(page) => Some((open, page)),
                Err(e) => {
                    let _ = tx.send(Item::Problem(format!("{node_id}: {e}"))).await;
                    None
                }
            },
            Err(e) => {
                let _ = tx.send(Item::Problem(format!("{node_id}: {e}"))).await;
                None
            }
        };
        let Some((mut open, page)) = page else {
            tokio::select! {
                _ = stop.cancelled() => return,
                _ = tokio::time::sleep(RETRY_DELAY) => continue,
            }
        };
        if log_id.as_ref().is_some_and(|id| *id != page.log_id) {
            // The log started over: positions in it are void.
            log_id = Some(page.log_id.clone());
            after = None;
            let _ = tx
                .send(Item::Node(StreamNode {
                    node_id: node_id.clone(),
                    connected: true,
                    log_id: log_id.clone(),
                    text_search: info.text_search,
                }))
                .await;
            continue;
        }
        log_id = Some(page.log_id.clone());
        if tx
            .send(Item::Node(StreamNode {
                node_id: node_id.clone(),
                connected: true,
                log_id: log_id.clone(),
                text_search: info.text_search,
            }))
            .await
            .is_err()
        {
            return;
        }
        let newest = page.entries.iter().map(|e| e.log_seq).max();
        if resume {
            let last = newest.or(after);
            let entries: Vec<EventEntry> = page
                .entries
                .into_iter()
                .map(|e| entry_view(&node_id, e))
                .collect();
            if !entries.is_empty() {
                let _ = tx
                    .send(Item::Entries(StreamEntries {
                        node_id: node_id.clone(),
                        log_id: page.log_id.clone(),
                        entries,
                        missed: 0,
                    }))
                    .await;
            }
            if page.more {
                let _ = tx
                    .send(Item::Gap(StreamGap {
                        node_id: node_id.clone(),
                        after_seq: last.unwrap_or(0),
                    }))
                    .await;
            }
        }
        after = newest.or(after).or(Some(0));
        loop {
            let next = tokio::select! {
                _ = stop.cancelled() => return,
                next = open.next() => next,
            };
            match next {
                Ok(Some(result)) => {
                    if let Some(last) = result.entries.iter().map(|e| e.log_seq).max() {
                        after = Some(last);
                    }
                    if result.entries.is_empty() && result.missed == 0 {
                        continue;
                    }
                    let item = Item::Entries(StreamEntries {
                        node_id: node_id.clone(),
                        log_id: result.log_id.clone(),
                        entries: result
                            .entries
                            .into_iter()
                            .map(|e| entry_view(&node_id, e))
                            .collect(),
                        missed: result.missed,
                    });
                    // A reader that can't keep up misses entries; it's told.
                    if let Err(mpsc::error::TrySendError::Closed(_)) = tx.try_send(item) {
                        return;
                    }
                }
                Ok(None) | Err(_) => break,
            }
        }
        let _ = tx
            .send(Item::Node(StreamNode {
                node_id: node_id.clone(),
                connected: false,
                log_id: log_id.clone(),
                text_search: info.text_search,
            }))
            .await;
    }
}

fn sse(
    rx: mpsc::Receiver<Item>,
    stopping: CancellationToken,
    stop: CancellationToken,
) -> impl Stream<Item = Result<Event, Infallible>> {
    // Dropping the stream (the client went away) stops its followers.
    let guard = stop.drop_guard();
    futures_util::stream::unfold(
        (rx, stopping, guard),
        |(mut rx, stopping, guard)| async move {
            let item = rx_next(&mut rx, &stopping).await?;
            let event = match item {
                Item::Entries(e) => json_event("entries", &e),
                Item::Gap(g) => json_event("gap", &g),
                Item::Node(n) => json_event("node", &n),
                Item::Problem(p) => json_event("problem", &serde_json::json!({ "message": p })),
            };
            Some((Ok(event), (rx, stopping, guard)))
        },
    )
}

async fn rx_next(rx: &mut mpsc::Receiver<Item>, stopping: &CancellationToken) -> Option<Item> {
    tokio::select! {
        () = stopping.cancelled() => None,
        item = rx.recv() => item,
    }
}

#[utoipa::path(
    get,
    path = "/by-id/{id}/nodes/by-id/{node_id}/events/stream",
    operation_id = "node-events-stream",
    summary = "A node's new log entries, as they arrive",
    description = "Server-Sent Events: `entries` (`StreamEntries`, oldest first), `node` (`StreamNode`: the log came, went or started over), `gap` (`StreamGap`: read the entries after it with pages), `problem`. Starts with what arrives from now on, or with `after_seq` resumes after an entry (up to 1000 at once, then a `gap`). Stays open while the node restarts; ends when the server stops. Filters as for pages.",
    params(
        ("id" = String, Path, description = "Scene ID"),
        ("node_id" = String, Path, description = "Node ID"),
        EventsParams,
    ),
    responses(
        (status = 200, description = "The stream", content_type = "text/event-stream", body = String),
        (status = 404, description = "No such scene or node", body = ErrorBody),
    )
)]
async fn node_stream(
    State(state): State<EventsState>,
    Path((id, node_id)): Path<(String, String)>,
    Query(params): Query<EventsParams>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, ApiError> {
    scene_node(state.scenes, &id, &node_id).await?;
    let (tx, rx) = mpsc::channel(STREAM_BACKLOG);
    let stop = CancellationToken::new();
    tokio::spawn(follow_node(
        state.logs.clone(),
        node_id,
        params,
        tx,
        stop.clone(),
    ));
    Ok(Sse::new(sse(rx, state.stopping, stop)).keep_alive(KeepAlive::default()))
}

#[utoipa::path(
    get,
    path = "/by-id/{id}/events/stream",
    operation_id = "scene-events-stream",
    summary = "New entries of a scene's event logs, as they arrive",
    description = "As a node's stream, for every node of the scene that runs with an event log (or those in `node_id`); nodes that start or stop running with one are picked up or announced (`node`). Starts with what arrives from now on.",
    params(("id" = String, Path, description = "Scene ID"), EventsParams),
    responses(
        (status = 200, description = "The stream", content_type = "text/event-stream", body = String),
        (status = 404, description = "No such scene", body = ErrorBody),
    )
)]
async fn scene_stream(
    State(state): State<EventsState>,
    Path(id): Path<String>,
    Query(params): Query<EventsParams>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, ApiError> {
    state.scenes.get_scene(&id).await?;
    let (tx, rx) = mpsc::channel(STREAM_BACKLOG);
    let stop = CancellationToken::new();
    tokio::spawn(follow_scene(state.clone(), id, params, tx, stop.clone()));
    Ok(Sse::new(sse(rx, state.stopping, stop)).keep_alive(KeepAlive::default()))
}

/// Follows every node of the scene with an event log, picking up new ones.
async fn follow_scene(
    state: EventsState,
    scene_id: String,
    params: EventsParams,
    tx: mpsc::Sender<Item>,
    stop: CancellationToken,
) {
    let wanted = list(&params.node_id);
    let mut changes = state.logs.changes();
    let mut following: HashMap<String, CancellationToken> = HashMap::new();
    let mut params = params;
    params.after_seq = None; // positions are per node: start from now
    loop {
        let nodes: BTreeSet<String> = match log_nodes(&state, &scene_id, &wanted).await {
            Ok(nodes) => nodes.into_iter().map(|n| n.node_id).collect(),
            Err(_) => return, // the scene is gone
        };
        for node_id in &nodes {
            if !following.contains_key(node_id) {
                let token = stop.child_token();
                tokio::spawn(follow_node(
                    state.logs.clone(),
                    node_id.clone(),
                    params.clone(),
                    tx.clone(),
                    token.clone(),
                ));
                following.insert(node_id.clone(), token);
            }
        }
        tokio::select! {
            _ = stop.cancelled() => return,
            _ = tx.closed() => return,
            changed = changes.changed() => if changed.is_err() { return },
        }
    }
}

#[derive(OpenApi)]
#[openapi(
    paths(node_events, scene_events, node_stream, scene_stream),
    components(schemas(
        EventsPage,
        SceneEventsPage,
        EventEntry,
        EventLogNode,
        StreamEntries,
        StreamGap,
        StreamNode,
        EventLogInfo,
        ErrorBody
    ))
)]
pub(crate) struct Api;

pub(crate) fn router(state: EventsState) -> Router {
    Router::new()
        .route(
            "/scenes/by-id/{id}/nodes/by-id/{node_id}/events",
            get(node_events),
        )
        .route(
            "/scenes/by-id/{id}/nodes/by-id/{node_id}/events/stream",
            get(node_stream),
        )
        .route("/scenes/by-id/{id}/events", get(scene_events))
        .route("/scenes/by-id/{id}/events/stream", get(scene_stream))
        .with_state(state)
}
