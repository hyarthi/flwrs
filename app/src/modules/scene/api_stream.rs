//! `GET /api/scenes/stream`: the scenes list, live (Server-Sent Events).
//!
//! - `scenes`: one page of scenes (`?offset`, `limit`, `q`: words each in
//!   the name or the id) with their graphs' size and checks, and how many
//!   match in all; sent first and again after each change to scenes or
//!   plugins (bursts coalesced). Only the page's scenes are read and checked.
//! - `status`: the director's summary of the page's scenes it runs (state,
//!   nodes, event counters), every `[scenes] stream_interval_ms`.
//! - `stream_error`: the list couldn't be read (`{error, details}`); the
//!   stream goes on.
//!
//! The stream ends when the HTTP server starts shutting down.
//!
//! `GET /api/status/stream` (the overview page's) is the same feed: the
//! scenes are read and checked after each change but not sent, and every
//! interval an `overview` event (`api_overview.rs`) sums them up with the
//! director's figures: counts by state, event rates, and a page each of
//! what needs attention and (cluster mode) of the instances.

use crate::modules::api_error::ErrorBody;
use crate::modules::director::handle::{SceneState, SceneSummary, Usage};
use crate::modules::hub::HubConnections;
use crate::modules::paging::PageParams;
use crate::modules::scene::api::Svc;
use crate::modules::scene::api_overview::{self, OverviewEvent, Pages, RateTracker};
use crate::modules::scene::service::{ListFilters, SceneRow};
use axum::Router;
use axum::extract::{Query, State};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::get;
use futures_util::Stream;
use serde::Serialize;
use std::convert::Infallible;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::{Interval, MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use utoipa::{OpenApi, ToSchema};

/// Changes within this long after the first one go out as one `scenes` event.
pub(super) const COALESCE: Duration = Duration::from_millis(150);

#[derive(Clone)]
pub(crate) struct StreamState {
    pub scenes: Svc,
    /// Ends the streams (the HTTP server is stopping).
    pub stopping: CancellationToken,
    pub interval: Duration,
    /// `[director] spill_default` (the scene view's queue kinds).
    pub spill_default: bool,
}

/// A scene in the live list.
#[derive(Serialize, ToSchema, Debug)]
pub(crate) struct SceneListRow {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    /// Who keeps the scene from outside; only it can change the scene.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub managed_by: Option<String>,
    pub max_hops: Option<u32>,
    pub create_time: i64,
    pub update_time: i64,
    pub nodes: usize,
    pub edges: usize,
    /// Whether its check is stored yet (false: `problems` and `warnings`
    /// are empty until the checker gets to it).
    pub checked: bool,
    /// Why it can't be enabled (`…/check`), as last checked; empty = it
    /// can run.
    pub problems: Vec<String>,
    pub warnings: Vec<String>,
    /// How it runs in a cluster (`defaults.mode`; `hot` unless it says).
    pub mode: crate::modules::slots::SceneMode,
}

impl From<SceneRow> for SceneListRow {
    fn from(row: SceneRow) -> Self {
        Self {
            mode: row.scene.defaults.mode.unwrap_or_default(),
            id: row.scene.id,
            name: row.scene.name,
            enabled: row.scene.enabled,
            managed_by: row.scene.managed_by,
            max_hops: row.scene.max_hops,
            create_time: row.scene.create_time.timestamp_millis(),
            update_time: row.scene.update_time.timestamp_millis(),
            nodes: row.nodes,
            edges: row.edges,
            checked: row.check.is_some(),
            problems: row
                .check
                .as_ref()
                .map(|c| c.problems.clone())
                .unwrap_or_default(),
            warnings: row.check.map(|c| c.warnings).unwrap_or_default(),
        }
    }
}

/// The `scenes` event.
#[derive(Serialize, ToSchema)]
pub(crate) struct ScenesEvent {
    pub scenes: Vec<SceneListRow>,
    /// How many scenes match the search in all (the page is
    /// `offset`..`offset + limit` of them).
    pub total: u64,
    pub offset: i64,
    pub limit: i64,
}

/// The `status` event.
#[derive(Serialize, ToSchema)]
pub(crate) struct StatusEvent {
    /// When it was taken (Unix milliseconds), for rates.
    pub time: i64,
    /// The scenes the director has handled since it started; any other is
    /// stopped.
    pub scenes: Vec<SceneSummary>,
}

/// Which periodic event a feed sends.
enum Periodic {
    /// `scenes` and `status`: a page of the scenes list.
    Status(ListFilters),
    /// `overview`: the overview page's figures and pages.
    Overview(Pages),
}

/// `GET /api/status/stream`'s pages (their own fields: urlencoded queries
/// don't parse numbers in flattened ones).
#[derive(serde::Deserialize, utoipa::IntoParams, Debug, Default)]
#[into_params(parameter_in = Query)]
pub(crate) struct OverviewParams {
    /// What needs attention: rows to skip, rows (1–200, default 50), search
    /// (scene name, reason, `error` / `warning`).
    pub attention_offset: Option<i64>,
    pub attention_limit: Option<i64>,
    pub attention_q: Option<String>,
    /// Cluster mode's instances: the same (search: id, `stale`).
    pub instances_offset: Option<i64>,
    pub instances_limit: Option<i64>,
    pub instances_q: Option<String>,
}

#[utoipa::path(
    get,
    path = "/stream",
    operation_id = "status-stream",
    summary = "The server at a glance, live (Server-Sent Events)",
    description = "Events: `overview` (`OverviewEvent`, first, every `[scenes] stream_interval_ms` and after each change to scenes or plugins: the hub's connections, memory and disk use, the scenes counted by state, event rates over every scene since the previous event, a page of what needs attention (`attention_offset` / `_limit` / `_q`) and in cluster mode of the instances (`instances_…`)), `stream_error`. Another page or search: a new stream. Keep-alive comments every 15 s. No history: a client keeps its own samples.",
    params(OverviewParams),
    responses(
        (status = 200, description = "An event stream", content_type = "text/event-stream", body = String),
    )
)]
async fn status_stream(
    State(state): State<StreamState>,
    Query(params): Query<OverviewParams>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let page = |offset, limit, q| PageParams { offset, limit, q }.query();
    let pages = Pages {
        attention: page(
            params.attention_offset,
            params.attention_limit,
            params.attention_q,
        ),
        instances: page(
            params.instances_offset,
            params.instances_limit,
            params.instances_q,
        ),
    };
    Sse::new(feed(state, Periodic::Overview(pages))).keep_alive(KeepAlive::default())
}

#[utoipa::path(
    get,
    path = "/stream",
    operation_id = "scenes-stream",
    summary = "The scenes list, live (Server-Sent Events)",
    description = "One page of the scenes list (`offset`, `limit` ≤ 200, `q`; newest first). Events: `scenes` (`ScenesEvent`: the page's scenes with their node and edge counts and checks, and `total`: how many match; first, and after each change to scenes or plugins), `status` (`StatusEvent`: the director's state and event counters for the page's scenes, every `[scenes] stream_interval_ms`), `stream_error` (`ErrorBody`: the list couldn't be read). Another page or search: a new stream. Keep-alive comments every 15 s.",
    params(PageParams),
    responses(
        (status = 200, description = "An event stream", content_type = "text/event-stream", body = String),
    )
)]
async fn stream(
    State(state): State<StreamState>,
    Query(params): Query<PageParams>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    Sse::new(feed(state, Periodic::Status(params.query()))).keep_alive(KeepAlive::default())
}

struct Feed {
    periodic: Periodic,
    /// The scenes on the page last sent: the ones `status` is about.
    page_ids: std::collections::HashSet<String>,
    rates: RateTracker,
    state: StreamState,
    scene_changes: watch::Receiver<u64>,
    plugin_changes: watch::Receiver<u64>,
    ticker: Interval,
    first: bool,
}

fn feed(state: StreamState, periodic: Periodic) -> impl Stream<Item = Result<Event, Infallible>> {
    let mut ticker = tokio::time::interval(state.interval);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let feed = Feed {
        periodic,
        page_ids: Default::default(),
        rates: RateTracker::default(),
        scene_changes: state.scenes.changes(),
        plugin_changes: state.scenes.plugin_changes(),
        state,
        ticker,
        first: true,
    };
    futures_util::stream::unfold(feed, |mut feed| async move {
        let event = feed.next().await?;
        Some((Ok(event), feed))
    })
}

impl Feed {
    async fn next(&mut self) -> Option<Event> {
        if self.first {
            self.first = false;
            self.scene_changes.mark_unchanged();
            self.plugin_changes.mark_unchanged();
            if let Some(event) = self.scenes().await {
                return Some(event);
            }
        }
        loop {
            let stopping = self.state.stopping.clone();
            tokio::select! {
                biased;
                () = stopping.cancelled() => return None,
                changed = self.scene_changes.changed() => {
                    if changed.is_err() {
                        return None;
                    }
                    if let Some(event) = self.after_change().await? {
                        return Some(event);
                    }
                }
                changed = self.plugin_changes.changed() => {
                    if changed.is_err() {
                        return None;
                    }
                    if let Some(event) = self.after_change().await? {
                        return Some(event);
                    }
                }
                _ = self.ticker.tick() => {
                    if let Some(event) = self.status().await {
                        return Some(event);
                    }
                }
            }
        }
    }

    /// Waits for the rest of a burst, then reads the scenes once: `None`
    /// when the stream ends, `Some(None)` when there's nothing to send.
    async fn after_change(&mut self) -> Option<Option<Event>> {
        let stopping = self.state.stopping.clone();
        tokio::select! {
            () = stopping.cancelled() => return None,
            () = tokio::time::sleep(COALESCE) => {}
        }
        self.scene_changes.mark_unchanged();
        self.plugin_changes.mark_unchanged();
        Some(self.scenes().await)
    }

    /// Reads the scenes: the list's page as a `scenes` event, or for the
    /// overview kept, then an `overview` event (none if the director
    /// doesn't answer in time).
    async fn scenes(&mut self) -> Option<Event> {
        let read = match &self.periodic {
            Periodic::Status(filters) => {
                self.state
                    .scenes
                    .overview_page(filters)
                    .await
                    .map(|(rows, total)| {
                        self.page_ids = rows.iter().map(|r| r.scene.id.clone()).collect();
                        json_event(
                            "scenes",
                            &ScenesEvent {
                                scenes: rows.into_iter().map(SceneListRow::from).collect(),
                                total,
                                offset: filters.offset,
                                limit: filters.limit,
                            },
                        )
                    })
            }
            Periodic::Overview(_) => {
                // The next one an interval after this one (rates need it).
                self.ticker.reset();
                return self.status().await;
            }
        };
        Some(match read {
            Ok(event) => event,
            Err(e) => {
                log::warn!("Scenes stream: couldn't read the scenes: {e}");
                json_event(
                    "stream_error",
                    &ErrorBody {
                        error: "couldn't read the scenes".into(),
                        details: vec![],
                    },
                )
            }
        })
    }

    /// `None` if the director doesn't answer within an interval (skipped).
    /// In cluster mode, the cluster's (every live instance's scenes).
    async fn status(&mut self) -> Option<Event> {
        let overview =
            tokio::time::timeout(self.state.interval, self.state.scenes.director().overview())
                .await
                .ok()?
                .ok()?;
        let overview = crate::modules::cluster::overview(overview).await;
        let time = chrono::Utc::now().timestamp_millis();
        Some(match &self.periodic {
            Periodic::Status(_) => json_event(
                "status",
                &StatusEvent {
                    time,
                    // The page's only: the list shows nothing else.
                    scenes: overview
                        .scenes
                        .into_iter()
                        .filter(|s| self.page_ids.contains(&s.scene_id))
                        .collect(),
                },
            ),
            Periodic::Overview(pages) => {
                let service = self.state.scenes;
                let stored = async {
                    Ok::<_, super::service::ServiceError>((
                        service.state_counts().await?,
                        service.attention_page(&pages.attention).await?,
                    ))
                };
                match stored.await {
                    Ok((counts, attention)) => json_event(
                        "overview",
                        &api_overview::build(
                            time,
                            overview,
                            counts,
                            attention,
                            pages,
                            &mut self.rates,
                        ),
                    ),
                    Err(e) => {
                        log::warn!("Status stream: couldn't read the scenes' states: {e}");
                        json_event(
                            "stream_error",
                            &ErrorBody {
                                error: "couldn't read the scenes' states".into(),
                                details: vec![],
                            },
                        )
                    }
                }
            }
        })
    }
}

pub(super) fn json_event(name: &str, data: &impl Serialize) -> Event {
    let data = serde_json::to_string(data).unwrap_or_else(|_| "{}".into());
    Event::default().event(name).data(data)
}

#[derive(OpenApi)]
#[openapi(
    paths(status_stream),
    components(schemas(
        OverviewEvent,
        api_overview::SceneCounts,
        api_overview::Rates,
        api_overview::Attention,
        api_overview::Level,
        api_overview::AttentionPage,
        api_overview::InstancesPage,
        crate::modules::director::handle::InstanceOverview,
        Usage,
        HubConnections,
        ScenesEvent,
        SceneListRow,
        ErrorBody
    ))
)]
pub(crate) struct StatusApi;

#[derive(OpenApi)]
#[openapi(
    paths(stream),
    components(schemas(
        ScenesEvent,
        SceneListRow,
        StatusEvent,
        SceneSummary,
        SceneState,
        ErrorBody
    ))
)]
pub(crate) struct Api;

/// `/scenes/stream`, with its own state (merged into the API next to the
/// scenes router).
pub(crate) fn router(state: StreamState) -> Router {
    Router::new()
        .route("/scenes/stream", get(stream))
        .route("/status/stream", get(status_stream))
        .with_state(state)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::modules::director::handle::{DirectorCommand, Overview, Usage};
    use crate::modules::scene::service::SceneInput;
    use crate::modules::scene::service::tests::fixture;
    use axum::body::{Body, BodyDataStream};
    use axum::http::{Request, StatusCode, header};
    use futures_util::StreamExt;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    /// Reads an event stream's named events.
    pub(crate) struct Reader {
        body: BodyDataStream,
        buffer: String,
    }

    impl Reader {
        pub(crate) fn new(response: axum::response::Response) -> Self {
            Self {
                body: response.into_body().into_data_stream(),
                buffer: String::new(),
            }
        }

        /// Reads to the end of the stream; what was left as text.
        pub(crate) async fn rest(&mut self) -> String {
            use futures_util::StreamExt;
            while let Some(Ok(chunk)) = self.body.next().await {
                self.buffer.push_str(&String::from_utf8_lossy(&chunk));
            }
            std::mem::take(&mut self.buffer)
        }

        /// The next event (keep-alive comments skipped): its name and data.
        pub(crate) async fn next_any(&mut self) -> (String, Value) {
            let wait = async {
                loop {
                    while let Some(end) = self.buffer.find("\n\n") {
                        let block: String = self.buffer.drain(..end + 2).collect();
                        let mut event = None;
                        let mut data = String::new();
                        for line in block.lines() {
                            if let Some(v) = line.strip_prefix("event:") {
                                event = Some(v.trim().to_string());
                            } else if let Some(v) = line.strip_prefix("data:") {
                                data.push_str(v.trim_start());
                            }
                        }
                        if let Some(event) = event {
                            return (event, serde_json::from_str(&data).unwrap());
                        }
                    }
                    let chunk = self.body.next().await.expect("stream ended").unwrap();
                    self.buffer.push_str(std::str::from_utf8(&chunk).unwrap());
                }
            };
            tokio::time::timeout(Duration::from_secs(5), wait)
                .await
                .expect("no event")
        }

        /// Reads until the next event named `name` (others skipped).
        pub(crate) async fn next(&mut self, name: &str) -> Value {
            let wait = async {
                loop {
                    let (event, data) = self.next_any().await;
                    if event == name {
                        return data;
                    }
                }
            };
            tokio::time::timeout(Duration::from_secs(5), wait)
                .await
                .unwrap_or_else(|_| panic!("no {name} event"))
        }

        pub(crate) async fn ended(&mut self) -> bool {
            tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(chunk) = self.body.next().await {
                    chunk.unwrap();
                }
            })
            .await
            .is_ok()
        }
    }

    /// The list a page at a time: `offset`, `limit`, `q` (each word in the
    /// name or the id), with the total matching; limits clamped.
    #[tokio::test]
    async fn sends_one_page_with_the_total() {
        let f = fixture().await;
        for name in ["Alpha one", "Beta two", "alpha 50%", "Gamma"] {
            f.service
                .create_scene(&SceneInput::named(name))
                .await
                .unwrap();
        }
        let app = router(StreamState {
            scenes: f.service,
            stopping: CancellationToken::new(),
            interval: Duration::from_secs(60),
            spill_default: false,
        });
        let page = |query: &str| {
            let app = app.clone();
            let uri = format!("/scenes/stream?{query}");
            async move {
                let response = app
                    .oneshot(Request::get(uri).body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                let event = Reader::new(response).next("scenes").await;
                let names: Vec<String> = event["scenes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|r| r["name"].as_str().unwrap().to_string())
                    .collect();
                (names, event["total"].clone(), event["limit"].clone())
            }
        };
        // Pages of the one order (newest first; scenes made within one
        // instant in any order, the same every time).
        let (all, total, _) = page("limit=4").await;
        assert_eq!((all.len(), total), (4, json!(4)));
        assert_eq!(
            page("limit=2").await,
            (all[..2].to_vec(), json!(4), json!(2))
        );
        assert_eq!(
            page("offset=2&limit=2").await,
            (all[2..].to_vec(), json!(4), json!(2))
        );
        // Past the end: nothing, but the total.
        assert_eq!(page("offset=10&limit=2").await.1, json!(4));
        assert!(page("offset=10&limit=2").await.0.is_empty());
        // Search: case aside, every word; `%` and `_` are plain characters.
        let mut alphas = page("q=ALPHA").await.0;
        alphas.sort();
        assert_eq!(alphas, ["Alpha one", "alpha 50%"]);
        assert_eq!(page("q=alpha%20one").await.0, vec!["Alpha one".to_string()]);
        assert_eq!(
            page("q=50%25").await,
            (vec!["alpha 50%".into()], json!(1), json!(50))
        );
        assert_eq!(page("q=%25").await.0, vec!["alpha 50%".to_string()]);
        assert_eq!(page("q=_").await.1, json!(0));
        // Limits clamped to 1–200.
        assert_eq!(page("limit=0").await.2, json!(1));
        assert_eq!(page("limit=100000").await.2, json!(200));
    }

    #[tokio::test]
    async fn sends_the_list_then_changes_and_status_and_ends_on_stopping() {
        let f = fixture().await;
        let s = f.scene().await;
        f.node(&s.id, "test-sink", Value::Null).await;
        // A node whose plugin isn't here (as after an import).
        let other = f.node(&s.id, "test-sink", Value::Null).await;
        let db = f.plugins.service.db().raw();
        db.execute(
            "UPDATE scene_nodes SET plugin_id = 'missing-plugin' WHERE id = ?1",
            flwrs_core::sqlite::args![&other.id],
        )
        .await
        .unwrap();

        let stopping = CancellationToken::new();
        let app = router(StreamState {
            scenes: f.service,
            stopping: stopping.clone(),
            interval: Duration::from_millis(100),
            spill_default: false,
        });
        let response = app
            .oneshot(Request::get("/scenes/stream").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/event-stream"
        );
        let mut reader = Reader::new(response);

        // First: the list, with sizes; not checked yet.
        let first = reader.next("scenes").await;
        let row = &first["scenes"][0];
        assert_eq!(row["id"], s.id.as_str());
        assert_eq!(row["nodes"], 2);
        assert_eq!(row["edges"], 0);
        assert_eq!(row["enabled"], false);
        assert_eq!(row["checked"], false);
        // The checker stores its check: the list again, with it.
        assert_eq!(f.service.recheck_round(false, &[]).await.unwrap(), 1);
        let first = reader.next("scenes").await;
        let row = &first["scenes"][0];
        assert_eq!(row["checked"], true);
        assert!(
            row["problems"][0]
                .as_str()
                .unwrap()
                .contains("missing-plugin"),
            "{row}"
        );

        // A change: the list again (newest first).
        f.service
            .create_scene(&SceneInput::named("second"))
            .await
            .unwrap();
        let second = reader.next("scenes").await;
        assert_eq!(second["scenes"].as_array().unwrap().len(), 2);
        assert_eq!(second["scenes"][0]["name"], "second");

        // A plugin change counts too (checks depend on the plugins).
        f.plugins
            .service
            .install(&f.plugins.upload("another-sink", "1.0.0"))
            .await
            .unwrap();
        assert_eq!(
            reader.next("scenes").await["scenes"]
                .as_array()
                .unwrap()
                .len(),
            2
        );

        // Status, from the director.
        let mut commands = f.director.lock().await;
        let answer = async {
            while let Some(command) = commands.recv().await {
                if let DirectorCommand::Overview { reply } = command {
                    let usage = Usage {
                        used_bytes: 0,
                        limit_bytes: 1,
                    };
                    let _ = reply.send(Overview {
                        process: None,
                        hub_address: "127.0.0.1:1".into(),
                        hub_connections: Default::default(),
                        queued_memory: usage.clone(),
                        spill_memory: usage.clone(),
                        spill_disk: usage,
                        scenes: vec![SceneSummary {
                            scene_id: s.id.clone(),
                            state: SceneState::Running,
                            nodes: 2,
                            running_nodes: 2,
                            errors: 0,
                            emitted: 10,
                            received: 9,
                            dropped: 1,
                            ..Default::default()
                        }],
                        instances: None,
                    });
                }
            }
        };
        let status = tokio::select! {
            status = reader.next("status") => status,
            () = answer => panic!("the director's channel closed"),
        };
        assert!(status["time"].as_i64().unwrap() > 0);
        assert_eq!(
            status["scenes"][0],
            json!({"scene_id": s.id, "state": "RUNNING", "nodes": 2, "running_nodes": 2, "errors": 0, "emitted": 10, "received": 9, "dropped": 1, "emitted_bytes": 0, "received_bytes": 0, "cpu_cores": 0.0, "memory_bytes": 0})
        );

        stopping.cancel();
        assert!(
            reader.ended().await,
            "the stream ends when the server stops"
        );
    }

    #[tokio::test]
    async fn the_status_stream_sends_figures_and_pages() {
        let f = fixture().await;
        f.scene().await;
        let app = router(StreamState {
            scenes: f.service,
            stopping: CancellationToken::new(),
            interval: Duration::from_millis(100),
            spill_default: false,
        });
        let response = app
            .oneshot(
                Request::get("/status/stream?attention_limit=5")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut reader = Reader::new(response);
        let mut commands = f.director.lock().await;
        let answer = async {
            while let Some(command) = commands.recv().await {
                if let DirectorCommand::Overview { reply } = command {
                    let _ = reply.send(Overview {
                        process: None,
                        hub_address: "127.0.0.1:7400".into(),
                        hub_connections: Default::default(),
                        queued_memory: Usage {
                            used_bytes: 5,
                            limit_bytes: 10,
                        },
                        spill_memory: Usage {
                            used_bytes: 0,
                            limit_bytes: 1,
                        },
                        spill_disk: Usage {
                            used_bytes: 0,
                            limit_bytes: 1,
                        },
                        scenes: vec![],
                        instances: None,
                    });
                }
            }
        };
        let (first, second) = tokio::select! {
            o = async { (reader.next("overview").await, reader.next("overview").await) } => o,
            () = answer => panic!("the director's channel closed"),
        };
        assert!(first["time"].as_i64().unwrap() > 0);
        assert_eq!(first["hub_address"], "127.0.0.1:7400");
        assert_eq!(
            first["queued_memory"],
            json!({"used_bytes": 5, "limit_bytes": 10})
        );
        assert_eq!(first["hub_connections"]["connected"], 0);
        // Counted (the scene is disabled), nothing needs attention; no
        // scenes sent; rates from the second event on.
        assert_eq!(
            first["counts"],
            json!({"total": 1, "running": 0, "waiting": 0, "failed": 0, "not_running": 0, "disabled": 1})
        );
        assert_eq!(
            first["attention"],
            json!({"rows": [], "total": 0, "offset": 0, "limit": 5})
        );
        assert!(first.get("scenes").is_none() && first.get("instances").is_none());
        assert!(first["rates"].is_null());
        assert_eq!(second["rates"]["produced"], 0.0);
    }
}
