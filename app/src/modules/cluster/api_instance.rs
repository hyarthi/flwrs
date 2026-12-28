//! One instance, from any instance: `GET /api/cluster/instances/by-id/{id}`
//! and its live form (the web UI's instance page). Its row and load, its
//! overview (the director's: hub, memory, disk, its scenes' states and
//! counters, as it last wrote it to the cluster database), a page of its scenes
//! and the moves to and from it. An instance that doesn't answer is shown
//! as it last did (stale), or, once gone, by its last row in the cluster
//! database (stale).

use super::api::{
    ClusterState, Instance, ListParams, Placement, Snapshot, instances_page, json_event, names_of,
    placements_page, scenes_of, snapshot, unavailable,
};
use super::assign::{Move, RebalanceState};
use super::status::instance_overview;
use crate::modules::api_error::{ApiError, ErrorBody, api_error};
use crate::modules::director::handle::{InstanceOverview, Overview, SceneState};
use crate::modules::paging::PageOf;
use crate::modules::scene::api_overview::{RateTracker, Rates};
use crate::storage::PageQuery;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};

/// An instance and what it runs.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct InstanceView {
    /// When its figures were taken (Unix ms): its last report's time (the
    /// same until the next one), or now while it has none.
    pub time: i64,
    pub instance: Instance,
    /// As it last reported itself (absent: it hasn't, or has left).
    pub overview: Option<InstanceOverview>,
    pub counts: ReportedScenes,
    /// Events and bytes per second over its scenes, between its last two
    /// reports (absent until the stream has seen two).
    pub rates: Option<Rates>,
    /// A page of its scenes: those placed on it, and those it still runs.
    pub scenes: InstanceScenes,
    /// Moves to or from it: worked out but not made, and the latest made
    /// (newest first).
    pub planned: Vec<Move>,
    pub recent: Vec<Move>,
    /// The names of the scenes in those moves, by id.
    pub scene_names: BTreeMap<String, String>,
}

/// The scenes in an instance's report, by state (stopped ones left out).
#[derive(Serialize, utoipa::ToSchema, Debug, Default, PartialEq, Eq)]
pub(crate) struct ReportedScenes {
    pub running: usize,
    pub waiting: usize,
    pub failed: usize,
}

/// A page of an instance's scenes.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct InstanceScenes {
    pub rows: Vec<InstanceScene>,
    #[serde(flatten)]
    pub page: PageOf,
}

/// One of an instance's scenes.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct InstanceScene {
    #[serde(flatten)]
    pub placement: Placement,
    /// Its state in the instance's report (absent: not in it).
    pub state: Option<SceneState>,
    pub nodes: usize,
    /// Nodes whose plugin is connected.
    pub running_nodes: usize,
    /// Its nodes' counters there, added up (since they last started).
    pub emitted: u64,
    pub received: u64,
}

/// The rates of one instance's reports (per stream).
#[derive(Default)]
struct Reports {
    tracker: RateTracker,
    last_time: i64,
    rates: Option<Rates>,
}

impl Reports {
    /// The rates as of the report taken at `time`: worked out once per
    /// report, kept while it's read again.
    fn rates(&mut self, time: i64, overview: &Overview) -> Option<Rates> {
        if time > self.last_time {
            self.last_time = time;
            self.rates = self.tracker.update(time, &overview.scenes);
        }
        self.rates
    }
}

async fn view(
    state: &ClusterState,
    id: &str,
    scenes: &PageQuery,
    reports: &mut Reports,
) -> Result<InstanceView, ApiError> {
    let b = state.backbone()?;
    let (snap, stored, rebalance, live) = tokio::try_join!(
        snapshot(state),
        async { b.status_reports().await.map_err(unavailable) },
        async { b.rebalance_state().await.map_err(unavailable) },
        async { Ok((state.reports)().await) },
    )?;
    let Some(instance) = find(&snap, id) else {
        return Err(api_error(
            StatusCode::NOT_FOUND,
            format!("no instance \"{id}\""),
            vec![],
        ));
    };
    // One of its previous incarnation's isn't about this one.
    let ours = |r: &super::backbone::StatusReport| {
        r.instance_id == id && r.incarnation == instance.member.incarnation
    };
    // Live, else (gone) its last row.
    let report = live
        .into_iter()
        .find(ours)
        .or_else(|| stored.into_iter().find(ours))
        .and_then(|r| {
            let overview: Overview = serde_json::from_value(r.report).ok()?;
            Some((r.age_ms.max(0), r.time_ms, overview))
        });
    let alive = instance.member.alive;
    let mut counts = ReportedScenes::default();
    let mut states = HashMap::new();
    let mut rates = None;
    if let Some((_, time, overview)) = &report {
        rates = reports.rates(*time, overview);
        for s in &overview.scenes {
            match s.state {
                SceneState::Running => counts.running += 1,
                SceneState::Waiting => counts.waiting += 1,
                SceneState::Failed => counts.failed += 1,
                SceneState::Stopped => {}
            }
            states.insert(s.scene_id.as_str(), s);
        }
    }
    let page = placements_page(state, &snap, scenes, Some(id)).await;
    let rows = page
        .placements
        .into_iter()
        .map(|placement| {
            let reported = states.get(placement.scene_id.as_str());
            InstanceScene {
                state: reported.map(|s| s.state),
                nodes: reported.map_or(0, |s| s.nodes),
                running_nodes: reported.map_or(0, |s| s.running_nodes),
                emitted: reported.map_or(0, |s| s.emitted),
                received: reported.map_or(0, |s| s.received),
                placement,
            }
        })
        .collect();
    let rebalance: Option<RebalanceState> =
        rebalance.and_then(|(json, _)| serde_json::from_value(json).ok());
    let (mut planned, mut recent) = rebalance.map_or_else(Default::default, |r| {
        (r.planned, r.recent.into_iter().rev().collect::<Vec<_>>())
    });
    planned.retain(|m| m.from == id || m.to == id);
    recent.retain(|m| m.from == id || m.to == id);
    Ok(InstanceView {
        time: report
            .as_ref()
            .map(|r| r.1)
            .unwrap_or_else(|| chrono::Utc::now().timestamp_millis()),
        overview: report.as_ref().map(|(age_ms, _, overview)| {
            let mut shown = instance_overview(id, *age_ms, overview);
            // Gone: whatever its age, it won't be updated.
            shown.stale |= !alive;
            shown
        }),
        counts,
        rates,
        scenes: InstanceScenes {
            rows,
            page: page.page,
        },
        scene_names: names_of(state, scenes_of(planned.iter().chain(&recent))).await,
        planned,
        recent,
        instance,
    })
}

/// The instance `id` as the instances list shows it.
fn find(snap: &Snapshot, id: &str) -> Option<Instance> {
    let all = PageQuery::new(0, i64::MAX);
    instances_page(snap, &all, false)
        .instances
        .into_iter()
        .find(|i| i.member.id == id)
}

#[utoipa::path(
    get,
    path = "/instances/by-id/{id}",
    operation_id = "cluster-instance",
    summary = "One instance: its load, figures, scenes and moves",
    description = "The instance as the list shows it, its figures (as it last wrote them to the cluster database, every 10 s: hub connections, memory and disk use, its scenes by state), a page of its scenes (those placed on it and those it still runs; `offset`, `limit`, `q` as `GET /api/cluster/placements`) with their state and load, and the rebalancer's and operators' moves to and from it. One that stopped writing, or is gone, is shown as it last wrote (`overview.stale`). No rates: those need two reports (the stream has them).",
    params(("id" = String, Path, description = "The instance's id"), ListParams),
    responses(
        (status = 200, description = "The instance", body = InstanceView),
        (status = 404, description = "No such instance (or pruned: gone for a day)", body = ErrorBody),
        (status = 409, description = "Cluster mode is off", body = ErrorBody),
        (status = 503, description = "The cluster database doesn't answer", body = ErrorBody),
    )
)]
pub(super) async fn instance(
    State(state): State<ClusterState>,
    Path(id): Path<String>,
    Query(params): Query<ListParams>,
) -> Result<Json<InstanceView>, ApiError> {
    view(&state, &id, &params.query(), &mut Reports::default())
        .await
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/instances/by-id/{id}/stream",
    operation_id = "cluster-instance-stream",
    summary = "One instance, live (Server-Sent Events)",
    description = "Every `[scenes] stream_interval_ms`: `instance` (`InstanceView`, as `GET /api/cluster/instances/by-id/{id}`, with `rates` from the second report on; `time` stays the same until the instance reports again), `gone` (it was pruned; then the stream ends), `stream_error` (`ErrorBody`: the cluster database didn't answer; the stream goes on). Another page or search of its scenes: a new stream. Ends when the server stops. Keep-alive comments every 15 s.",
    params(("id" = String, Path, description = "The instance's id"), ListParams),
    responses(
        (status = 200, description = "An event stream", content_type = "text/event-stream", body = String),
        (status = 404, description = "No such instance", body = ErrorBody),
        (status = 409, description = "Cluster mode is off", body = ErrorBody),
    )
)]
pub(super) async fn stream(
    State(state): State<ClusterState>,
    Path(id): Path<String>,
    Query(params): Query<ListParams>,
) -> Result<Sse<impl futures_util::Stream<Item = Result<Event, std::convert::Infallible>>>, ApiError>
{
    let query = params.query();
    let mut reports = Reports::default();
    // The first one decides whether there's a stream at all.
    let first = match view(&state, &id, &query, &mut reports).await {
        Err(e) if e.0 != StatusCode::SERVICE_UNAVAILABLE => return Err(e),
        first => first,
    };
    let mut ticker = tokio::time::interval(state.interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.reset();
    struct Live {
        state: ClusterState,
        id: String,
        query: PageQuery,
        reports: Reports,
        ticker: tokio::time::Interval,
        next: Option<Result<InstanceView, ApiError>>,
        ended: bool,
    }
    let live = Live {
        state,
        id,
        query,
        reports,
        ticker,
        next: Some(first),
        ended: false,
    };
    let events = futures_util::stream::unfold(live, |mut live| async move {
        if live.ended {
            return None;
        }
        let answer = match live.next.take() {
            Some(first) => first,
            None => {
                tokio::select! {
                    biased;
                    () = live.state.stopping.cancelled() => return None,
                    _ = live.ticker.tick() => {}
                }
                view(&live.state, &live.id, &live.query, &mut live.reports).await
            }
        };
        let event = match answer {
            Ok(view) => json_event("instance", &view),
            Err((StatusCode::NOT_FOUND, Json(body))) => {
                live.ended = true;
                json_event("gone", &body)
            }
            Err((_, Json(body))) => json_event("stream_error", &body),
        };
        Some((Ok(event), live))
    });
    Ok(Sse::new(events).keep_alive(KeepAlive::default()))
}

#[cfg(test)]
mod tests {
    use super::super::api::{no_names, no_needs, router};
    use super::super::backbone::StatusReport;

    /// What `reports` answers in these tests.
    static REPORTS: parking_lot::Mutex<Vec<StatusReport>> = parking_lot::Mutex::new(vec![]);

    fn test_reports() -> futures_util::future::BoxFuture<'static, Vec<StatusReport>> {
        let reports = REPORTS.lock().clone();
        Box::pin(async move { reports })
    }

    /// `b` answers `report` (taken `time_ms`).
    fn answers(report: Value, time_ms: i64) {
        *REPORTS.lock() = vec![StatusReport {
            instance_id: "b".into(),
            incarnation: "b1".into(),
            report,
            age_ms: 0,
            time_ms,
        }];
    }
    use super::super::assign::{Imbalance, MANUAL, REBALANCE};
    use super::super::backbone::tests::{TTL, backbones, member};
    use super::super::backbone::{Assignment, Backbone, Member};
    use super::super::runtime::{ASSIGNER, MemberState, SCENE_PREFIX, Status};
    use super::*;
    use crate::modules::director::handle::SceneSummary;
    use axum::body::Body;
    use axum::http::Request;
    use futures_util::StreamExt;
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use std::sync::Arc;
    use std::time::Duration;
    use tower::ServiceExt;

    fn state(b: &Arc<dyn Backbone>) -> ClusterState {
        ClusterState {
            backbone: Some(b.clone()),
            status: || {
                Some(Status {
                    instance_id: "a".into(),
                    incarnation: "a1".into(),
                    state: MemberState::Active,
                    backbone_ok: true,
                    assigner: true,
                    assigner_epoch: Some(1),
                    scenes: 0,
                    members_alive: 2,
                    waiting_on: None,
                })
            },
            lease_ttl: TTL * 50,
            changed: || {},
            stopping: Default::default(),
            interval: Duration::from_millis(50),
            names: no_names,
            needs: no_needs,
            reports: test_reports,
            threshold: 0.2,
            sustain: Duration::ZERO,
        }
    }

    fn overview(emitted: u64) -> Value {
        let scene = |id: &str, state| SceneSummary {
            scene_id: id.into(),
            state,
            nodes: 3,
            running_nodes: 2,
            emitted,
            emitted_bytes: emitted * 10,
            ..Default::default()
        };
        serde_json::to_value(Overview {
            hub_address: "b:7400".into(),
            scenes: vec![
                scene("s1", SceneState::Running),
                scene("s2", SceneState::Failed),
                scene("gone", SceneState::Stopped),
            ],
            ..Default::default()
        })
        .unwrap()
    }

    /// A report read twice is one sample: its rates stay, they don't drop
    /// to zero.
    #[test]
    fn a_report_read_again_keeps_its_rates() {
        let read = |n| serde_json::from_value::<Overview>(overview(n)).unwrap();
        let mut reports = Reports::default();
        assert_eq!(reports.rates(1_000, &read(0)), None);
        assert_eq!(reports.rates(1_000, &read(0)), None);
        // Three scenes, 20 events each in 2 s.
        let rates = reports.rates(3_000, &read(20)).unwrap();
        assert_eq!((rates.produced, rates.produced_bytes), (30.0, 300.0));
        assert_eq!(reports.rates(3_000, &read(20)), Some(rates));
    }

    #[tokio::test]
    async fn an_instance_is_shown_as_it_last_reported() {
        for (label, b) in backbones().await {
            REPORTS.lock().clear();
            b.join(&member("a", "a1"), TTL * 50).await.unwrap();
            let with_capacity = Member {
                capabilities: json!({"capacity": {"cores": 4.0, "memory_bytes": 1000}}),
                ..member("b", "b1")
            };
            b.join(&with_capacity, TTL * 50).await.unwrap();
            let lease = b
                .acquire(ASSIGNER, "a", "a1", TTL * 50)
                .await
                .unwrap()
                .unwrap();
            let on = |scene: &str, instance: &str| Assignment {
                scene_id: scene.into(),
                instance_id: Some(instance.into()),
                ..Default::default()
            };
            let rows = [on("s1", "b"), on("s2", "b"), on("s3", "a"), on("s4", "a")];
            b.assign(ASSIGNER, "a", "a1", lease.epoch, &rows, &[])
                .await
                .unwrap()
                .unwrap();
            // s4 is leaving b.
            for scene in ["s1", "s4"] {
                b.acquire(&format!("{SCENE_PREFIX}{scene}/0-1"), "b", "b1", TTL * 50)
                    .await
                    .unwrap()
                    .unwrap();
            }
            b.put_loads(&[("s1".into(), json!({"nodes": 3, "cpu_cores": 1.0}))])
                .await
                .unwrap();
            let moved = |scene: &str, from: &str, to: &str, cause: &str| Move {
                scenes: vec![scene.into()],
                cause: cause.into(),
                from: from.into(),
                to: to.into(),
                from_before: 0.5,
                from_after: 0.4,
                to_before: 0.1,
                to_after: 0.2,
                drains: false,
                abandonable: false,
                time: Some(1),
                slots: vec![],
            };
            let rebalance = RebalanceState {
                orchestration: None,
                mode: super::super::config::RebalanceMode::Suggest,
                threshold: 0.2,
                sustain_ms: 0,
                cooldown_ms: 0,
                max_moves: 1,
                imbalance: None::<Imbalance>,
                over_since: None,
                sustained: false,
                planned: vec![moved("s3", "a", "c", REBALANCE)],
                recent: vec![
                    moved("s1", "a", "b", MANUAL),
                    moved("s9", "a", "c", MANUAL),
                    moved("s4", "b", "a", REBALANCE),
                ],
            };
            b.put_rebalance(&serde_json::to_value(&rebalance).unwrap())
                .await
                .unwrap();

            let get = |path: &'static str| {
                let router = router(state(&b));
                async move {
                    let request = Request::get(path).body(Body::empty()).unwrap();
                    let res = router.oneshot(request).await.unwrap();
                    let status = res.status();
                    let body = res.into_body().collect().await.unwrap().to_bytes();
                    let body: Value = serde_json::from_slice(&body).unwrap_or_default();
                    (status, body)
                }
            };
            // Nothing reported yet.
            let (status, body) = get("/cluster/instances/by-id/b").await;
            assert_eq!(status, StatusCode::OK, "{label}: {body}");
            assert_eq!(body["overview"], Value::Null, "{label}");
            assert_eq!(body["scenes"]["total"], 3, "{label}: {body}");

            // Only its row (as the live reports leave out a gone one).
            REPORTS.lock().clear();
            let read: Overview = serde_json::from_value(overview(0)).unwrap();
            let (rest, scenes) = super::super::status::split(&read, None);
            assert!(b.report_status("b", "b1", &rest, &scenes).await.unwrap());
            let (_, body) = get("/cluster/instances/by-id/b").await;
            assert_eq!(
                body["counts"],
                json!({"running": 1, "waiting": 0, "failed": 1}),
                "{label}"
            );
            assert_eq!(body["overview"]["scenes"], 2, "{label}");

            answers(overview(0), 1_000);
            let (_, body) = get("/cluster/instances/by-id/b").await;
            assert_eq!(body["overview"]["hub_address"], "b:7400", "{label}");
            assert_eq!(
                body["counts"],
                json!({"running": 1, "waiting": 0, "failed": 1}),
                "{label}"
            );
            assert_eq!(body["instance"]["load"]["dimension"], "cpu", "{label}");
            let scenes = body["scenes"]["rows"].as_array().unwrap();
            let ids: Vec<&str> = scenes
                .iter()
                .map(|s| s["scene_id"].as_str().unwrap())
                .collect();
            assert_eq!(ids, ["s1", "s2", "s4"], "{label}: placed there or leaving");
            assert_eq!(scenes[0]["load"]["shares"]["cpu"], 0.25, "{label}");
            assert_eq!(scenes[0]["state"], "RUNNING", "{label}");
            assert_eq!(scenes[1]["load"], Value::Null, "{label}: not measured");
            assert_eq!(scenes[2]["instance_id"], "a", "{label}");
            let recent: Vec<&str> = body["recent"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["scenes"][0].as_str().unwrap())
                .collect();
            assert_eq!(recent, ["s4", "s1"], "{label}: its own, newest first");
            assert_eq!(body["planned"], json!([]), "{label}");
            for path in [
                "/cluster/instances/by-id/z",
                "/cluster/instances/by-id/z/stream",
            ] {
                let (status, _) = get(path).await;
                assert_eq!(status, StatusCode::NOT_FOUND, "{label}: {path}");
            }

            // Live: rates come with the next report.
            let request = Request::get("/cluster/instances/by-id/b/stream?limit=1")
                .body(Body::empty())
                .unwrap();
            let res = router(state(&b)).oneshot(request).await.unwrap();
            let mut body = res.into_body().into_data_stream();
            let mut reported = false;
            let rates = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let chunk = body.next().await.unwrap().unwrap();
                    let text = String::from_utf8_lossy(&chunk).into_owned();
                    let Some((_, data)) = text.split_once("data: ") else {
                        continue;
                    };
                    let event: Value = serde_json::from_str(data.trim()).unwrap();
                    assert_eq!(event["scenes"]["rows"].as_array().unwrap().len(), 1);
                    if event["rates"] != Value::Null {
                        break event["rates"].clone();
                    }
                    if !reported {
                        reported = true;
                        answers(overview(100), 3_000);
                    }
                }
            })
            .await
            .unwrap();
            assert!(rates["produced"].as_f64().unwrap() > 0.0, "{label}");
        }
    }
}
