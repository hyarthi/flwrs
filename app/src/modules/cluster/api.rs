//! REST for the cluster: its instances (with their open issues), where each
//! scene is placed and runs, the issues instances reported, the locations
//! held cluster-wide, draining an instance and closing issues. Every list
//! a page at a time (`offset`, `limit`, `q`; `modules/paging.rs`): the
//! cluster database's tables are read whole (they're small: instances, a
//! row per enabled scene, issues pruned after a day) and cut here. In builds with the
//! `cluster` feature; 409 while cluster mode is off.

use super::backbone::{Assignment, Backbone, Holder, IssueRow, MemberRow};
use super::runtime::{ASSIGNER, SCENE_PREFIX, Status};
use crate::modules::api_error::{ApiError, ErrorBody, api_error};
use crate::modules::paging::{PageOf, PageParams, cut, matches};
use crate::storage::PageQuery;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use utoipa::OpenApi;

/// The cluster's backbone and this instance's status, or nothing (off).
#[derive(Clone)]
pub(crate) struct ClusterState {
    pub backbone: Option<Arc<dyn Backbone>>,
    pub status: fn() -> Option<Status>,
    pub lease_ttl: std::time::Duration,
    /// Called after a change here, so the others hear of it at once.
    pub changed: fn(),
    /// Cancelled when the server stops: streams end.
    pub stopping: tokio_util::sync::CancellationToken,
    /// How often the stream sends the instances.
    pub interval: std::time::Duration,
    /// Scene names by id (the scene service's), for the placements.
    pub names: fn(Vec<String>) -> BoxFuture<'static, HashMap<String, String>>,
}

/// The scene service's names (none where it can't say).
fn scene_names(ids: Vec<String>) -> BoxFuture<'static, HashMap<String, String>> {
    Box::pin(async move {
        crate::modules::scene::service()
            .scene_names(&ids)
            .await
            .unwrap_or_default()
    })
}

/// No names (tests).
#[cfg(test)]
pub(crate) fn no_names(_: Vec<String>) -> BoxFuture<'static, HashMap<String, String>> {
    Box::pin(async { HashMap::new() })
}

impl ClusterState {
    /// The running server's; its streams end with `stopping`, sending every
    /// `interval`.
    pub(crate) fn of_server(
        stopping: tokio_util::sync::CancellationToken,
        interval: std::time::Duration,
    ) -> Self {
        match super::runtime() {
            Some(rt) => Self {
                backbone: Some(rt.backbone().clone()),
                status: || super::runtime().map(|rt| rt.status()),
                lease_ttl: rt.settings().lease_ttl,
                changed: || {
                    if let Some(rt) = super::runtime() {
                        rt.committed();
                    }
                },
                stopping,
                interval,
                names: scene_names,
            },
            None => Self {
                backbone: None,
                status: || None,
                lease_ttl: std::time::Duration::ZERO,
                changed: || {},
                stopping,
                interval,
                names: scene_names,
            },
        }
    }

    fn backbone(&self) -> Result<&Arc<dyn Backbone>, ApiError> {
        self.backbone.as_ref().ok_or_else(|| {
            api_error(
                StatusCode::CONFLICT,
                "cluster mode is off ([cluster] enabled)",
                vec![],
            )
        })
    }
}

/// An instance with its open issues and its scenes.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct Instance {
    #[serde(flatten)]
    pub member: MemberRow,
    /// It holds the assigner lease.
    pub assigner: bool,
    pub issues: Vec<IssueRow>,
    /// Scenes the assigner placed on it.
    pub scenes_assigned: usize,
    /// Scenes whose lease it holds (it runs them).
    pub scenes_running: usize,
}

/// A page of the instances, and the cluster as this instance sees it.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct Instances {
    /// This instance as it sees itself.
    #[serde(rename = "self")]
    pub this: Status,
    /// The cluster's change counter.
    pub version: i64,
    /// Who holds the assigner lease, if anyone.
    pub assigner: Option<Holder>,
    /// The page: live ones first, then by id (left ones and dead ones too,
    /// until pruned a day after their last heartbeat).
    pub instances: Vec<Instance>,
    #[serde(flatten)]
    pub page: PageOf,
}

/// Where a scene is placed and where it runs.
#[derive(Serialize, utoipa::ToSchema, Debug, Clone)]
pub(crate) struct Placement {
    pub scene_id: String,
    /// Its name (absent when the scene service doesn't know it).
    pub scene_name: Option<String>,
    /// The assigner has a row for it (it's enabled); false: only a lease
    /// is left, held while its owner stops it.
    pub assigned: bool,
    /// Where the assigner placed it (none: nowhere, `problem` says why).
    pub instance_id: Option<String>,
    pub problem: Option<String>,
    pub assign_time: Option<String>,
    /// Who holds its lease: runs it now (during a move, the previous owner
    /// until it has stopped it).
    pub running_on: Option<String>,
}

/// A page of the placements.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct Placements {
    /// The page: scenes placed nowhere first, then by id.
    pub placements: Vec<Placement>,
    #[serde(flatten)]
    pub page: PageOf,
}

/// A page of issues.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct Issues {
    pub issues: Vec<IssueRow>,
    #[serde(flatten)]
    pub page: PageOf,
}

/// A page of the locations held cluster-wide.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct Locations {
    pub locations: Vec<super::backbone::LocationRow>,
    #[serde(flatten)]
    pub page: PageOf,
}

/// A list's paging (its own fields: urlencoded queries don't parse numbers
/// in flattened ones).
#[derive(Deserialize, utoipa::IntoParams, Debug, Default)]
#[into_params(parameter_in = Query)]
pub(crate) struct ListParams {
    /// Rows to skip; default 0.
    pub offset: Option<i64>,
    /// Rows in the page: 1–200; default 50.
    pub limit: Option<i64>,
    /// Words that must each be in one of the list's searched fields.
    pub q: Option<String>,
}

impl ListParams {
    fn query(&self) -> PageQuery {
        PageParams {
            offset: self.offset,
            limit: self.limit,
            q: self.q.clone(),
        }
        .query()
    }
}

/// `GET /instances`' parameters.
#[derive(Deserialize, utoipa::IntoParams, Debug, Default)]
#[into_params(parameter_in = Query)]
pub(crate) struct InstancesParams {
    pub offset: Option<i64>,
    pub limit: Option<i64>,
    /// Searched: id, state, `alive` / `dead`, `assigner`, `issue`, labels as
    /// `key=value`.
    pub q: Option<String>,
    /// Only live instances (the server page's picker).
    pub alive: Option<bool>,
}

fn unavailable(e: flwrs_core::store::StoreError) -> ApiError {
    api_error(
        StatusCode::SERVICE_UNAVAILABLE,
        format!("the cluster database: {e}"),
        vec![],
    )
}

/// How many open issues are read for the instances list.
const OPEN_ISSUES: u32 = 1000;

/// What the cluster database says, read at once.
struct Snapshot {
    this: Status,
    version: i64,
    members: Vec<MemberRow>,
    assigner: Option<Holder>,
    issues: Vec<IssueRow>,
    assignments: Vec<Assignment>,
    /// Scene id → its lease's holder.
    leases: HashMap<String, Holder>,
}

async fn snapshot(state: &ClusterState) -> Result<Snapshot, ApiError> {
    let b = state.backbone()?;
    let (version, members, assigner, issues, assignments, leases) = tokio::try_join!(
        b.version(),
        b.members(state.lease_ttl),
        b.holder(ASSIGNER),
        b.issues(true, OPEN_ISSUES),
        b.assignments(),
        b.holders(SCENE_PREFIX),
    )
    .map_err(unavailable)?;
    let this = (state.status)()
        .ok_or_else(|| api_error(StatusCode::CONFLICT, "cluster mode is off", vec![]))?;
    Ok(Snapshot {
        this,
        version,
        members,
        assigner,
        issues,
        assignments,
        leases: leases
            .into_iter()
            .filter_map(|(resource, holder)| {
                Some((resource.strip_prefix(SCENE_PREFIX)?.to_string(), holder))
            })
            .collect(),
    })
}

/// A page of `snap`'s instances: live first, then by id.
fn instances_page(snap: &Snapshot, query: &PageQuery, alive_only: bool) -> Instances {
    let mut assigned: HashMap<&str, usize> = HashMap::new();
    for a in &snap.assignments {
        if let Some(i) = &a.instance_id {
            *assigned.entry(i.as_str()).or_default() += 1;
        }
    }
    let mut running: HashMap<&str, usize> = HashMap::new();
    for h in snap.leases.values() {
        *running.entry(h.owner.as_str()).or_default() += 1;
    }
    let mut rows: Vec<Instance> = snap
        .members
        .iter()
        .filter(|m| !alive_only || m.alive)
        .map(|member| Instance {
            assigner: snap
                .assigner
                .as_ref()
                .is_some_and(|h| h.owner == member.id && h.incarnation == member.incarnation),
            issues: snap
                .issues
                .iter()
                .filter(|i| i.instance_id == member.id)
                .cloned()
                .collect(),
            scenes_assigned: assigned.get(member.id.as_str()).copied().unwrap_or(0),
            scenes_running: running.get(member.id.as_str()).copied().unwrap_or(0),
            member: member.clone(),
        })
        .filter(|i| {
            let labels: Vec<String> = i
                .member
                .labels
                .as_object()
                .into_iter()
                .flatten()
                .map(|(k, v)| {
                    format!(
                        "{k}={}",
                        v.as_str().map_or_else(|| v.to_string(), String::from)
                    )
                })
                .collect();
            let mut fields = vec![
                i.member.id.as_str(),
                i.member.state.as_str(),
                if i.member.alive { "alive" } else { "dead" },
            ];
            if i.assigner {
                fields.push("assigner");
            }
            if !i.issues.is_empty() {
                fields.push("issue");
            }
            matches(
                query,
                fields.into_iter().chain(labels.iter().map(String::as_str)),
            )
        })
        .collect();
    rows.sort_by(|a, b| {
        b.member
            .alive
            .cmp(&a.member.alive)
            .then_with(|| a.member.id.cmp(&b.member.id))
    });
    let (instances, page) = cut(rows, query);
    Instances {
        this: snap.this.clone(),
        version: snap.version,
        assigner: snap.assigner.clone(),
        instances,
        page,
    }
}

/// A page of `snap`'s placements: every assigned scene and every scene
/// still leased; nowhere first, then by id. Names come for the page (and
/// for every scene when searching: the search reads them).
async fn placements_page(state: &ClusterState, snap: &Snapshot, query: &PageQuery) -> Placements {
    let mut rows: Vec<Placement> = snap
        .assignments
        .iter()
        .map(|a| Placement {
            scene_id: a.scene_id.clone(),
            scene_name: None,
            assigned: true,
            instance_id: a.instance_id.clone(),
            problem: a.problem.clone(),
            assign_time: a.assign_time.clone(),
            running_on: snap.leases.get(&a.scene_id).map(|h| h.owner.clone()),
        })
        .collect();
    let assigned: std::collections::HashSet<&str> = snap
        .assignments
        .iter()
        .map(|a| a.scene_id.as_str())
        .collect();
    for (scene, holder) in &snap.leases {
        if !assigned.contains(scene.as_str()) {
            rows.push(Placement {
                scene_id: scene.clone(),
                scene_name: None,
                assigned: false,
                instance_id: None,
                problem: None,
                assign_time: None,
                running_on: Some(holder.owner.clone()),
            });
        }
    }
    let name = |rows: &mut [Placement], names: &HashMap<String, String>| {
        for r in rows {
            r.scene_name = names.get(&r.scene_id).cloned();
        }
    };
    if !query.search.is_empty() {
        let names = (state.names)(rows.iter().map(|r| r.scene_id.clone()).collect()).await;
        name(&mut rows, &names);
        rows.retain(|r| {
            let mut fields = vec![r.scene_id.as_str()];
            fields.extend(r.scene_name.as_deref());
            fields.extend(r.instance_id.as_deref());
            fields.extend(r.running_on.as_deref());
            fields.extend(r.problem.as_deref());
            if r.assigned && r.instance_id.is_none() {
                fields.push("nowhere");
            }
            if !r.assigned {
                fields.push("stopping");
            }
            if r.running_on.is_some() && r.instance_id.is_some() && r.running_on != r.instance_id {
                fields.push("moving");
            }
            matches(query, fields)
        });
    }
    let nowhere = |r: &Placement| r.assigned && r.instance_id.is_none();
    rows.sort_by(|a, b| {
        nowhere(b)
            .cmp(&nowhere(a))
            .then_with(|| a.scene_id.cmp(&b.scene_id))
    });
    let (mut placements, page) = cut(rows, query);
    if query.search.is_empty() {
        let names = (state.names)(placements.iter().map(|r| r.scene_id.clone()).collect()).await;
        name(&mut placements, &names);
    }
    Placements { placements, page }
}

/// A page of issues (newest first; searched: instance, kind, message).
fn issues_page(issues: Vec<IssueRow>, query: &PageQuery) -> Issues {
    let rows = issues
        .into_iter()
        .filter(|i| {
            matches(
                query,
                [i.instance_id.as_str(), i.kind.as_str(), i.message.as_str()],
            )
        })
        .collect();
    let (issues, page) = cut(rows, query);
    Issues { issues, page }
}

#[utoipa::path(
    get,
    path = "/instances",
    operation_id = "cluster-instances",
    summary = "The cluster's instances, a page at a time",
    description = "A page of the instances the cluster database knows (live ones first, then by id; dead and left ones too, until pruned a day after their last heartbeat), each with its open issues and how many scenes it's assigned and runs; who holds the assigner lease; this instance's own view of itself. `q` searches the id, the state, `alive` / `dead`, `assigner`, `issue` and labels as `key=value`; `alive=true`: live ones only.",
    params(InstancesParams),
    responses(
        (status = 200, description = "Instances", body = Instances),
        (status = 409, description = "Cluster mode is off", body = ErrorBody),
        (status = 503, description = "The cluster database doesn't answer", body = ErrorBody),
    )
)]
async fn instances(
    State(state): State<ClusterState>,
    Query(params): Query<InstancesParams>,
) -> Result<Json<Instances>, ApiError> {
    let query = ListParams {
        offset: params.offset,
        limit: params.limit,
        q: params.q,
    }
    .query();
    let snap = snapshot(&state).await?;
    Ok(Json(instances_page(
        &snap,
        &query,
        params.alive.unwrap_or(false),
    )))
}

#[utoipa::path(
    get,
    path = "/placements",
    operation_id = "cluster-placements",
    summary = "Where each scene is placed and runs, a page at a time",
    description = "Every enabled scene (where the assigner placed it, or why it can't run anywhere) and every scene whose lease is still held (`assigned: false`: being stopped), with who runs it now; placed nowhere first, then by id. `q` searches the scene's id and name, the instances, the problem, and `nowhere`, `moving`, `stopping`.",
    params(ListParams),
    responses(
        (status = 200, description = "Placements", body = Placements),
        (status = 409, description = "Cluster mode is off", body = ErrorBody),
        (status = 503, description = "The cluster database doesn't answer", body = ErrorBody),
    )
)]
async fn placements(
    State(state): State<ClusterState>,
    Query(params): Query<ListParams>,
) -> Result<Json<Placements>, ApiError> {
    let snap = snapshot(&state).await?;
    Ok(Json(placements_page(&state, &snap, &params.query()).await))
}

#[utoipa::path(
    get,
    path = "/locations",
    operation_id = "cluster-locations",
    summary = "Locations held cluster-wide, a page at a time",
    description = "The remote locations nodes hold while their scenes run (reservations), by scene. `q` searches the scene, the node, the location and the instance.",
    params(ListParams),
    responses(
        (status = 200, description = "Locations", body = Locations),
        (status = 409, description = "Cluster mode is off", body = ErrorBody),
        (status = 503, description = "The cluster database doesn't answer", body = ErrorBody),
    )
)]
async fn locations(
    State(state): State<ClusterState>,
    Query(params): Query<ListParams>,
) -> Result<Json<Locations>, ApiError> {
    let query = params.query();
    let mut rows = state.backbone()?.locations().await.map_err(unavailable)?;
    rows.retain(|l| {
        matches(
            &query,
            [
                l.scene_id.as_str(),
                l.node_id.as_str(),
                l.location.as_str(),
                l.instance_id.as_str(),
            ],
        )
    });
    rows.sort_by(|a, b| {
        (&a.scene_id, &a.node_id, &a.location).cmp(&(&b.scene_id, &b.node_id, &b.location))
    });
    let (locations, page) = cut(rows, &query);
    Ok(Json(Locations { locations, page }))
}

/// The stream's pages: one per list, each with its own paging.
#[derive(Deserialize, utoipa::IntoParams, Debug, Default)]
#[into_params(parameter_in = Query)]
pub(crate) struct StreamParams {
    pub instances_offset: Option<i64>,
    pub instances_limit: Option<i64>,
    pub instances_q: Option<String>,
    pub placements_offset: Option<i64>,
    pub placements_limit: Option<i64>,
    pub placements_q: Option<String>,
    pub issues_offset: Option<i64>,
    pub issues_limit: Option<i64>,
    pub issues_q: Option<String>,
}

#[utoipa::path(
    get,
    path = "/stream",
    operation_id = "cluster-stream",
    summary = "The cluster, live (Server-Sent Events)",
    description = "Every `[scenes] stream_interval_ms`, from one read of the cluster database: `instances` (`Instances`, the page `instances_offset` / `_limit` / `_q` asks for, as `GET /api/cluster/instances`), `placements` (`Placements`: `placements_…`), `issues` (`Issues`: open ones, `issues_…`); `stream_error` (`ErrorBody`: the cluster database didn't answer; the stream goes on). Another page or search: a new stream. Ends when the server stops. Keep-alive comments every 15 s.",
    params(StreamParams),
    responses(
        (status = 200, description = "An event stream", content_type = "text/event-stream", body = String),
        (status = 409, description = "Cluster mode is off", body = ErrorBody),
    )
)]
async fn stream(
    State(state): State<ClusterState>,
    Query(params): Query<StreamParams>,
) -> Result<Sse<impl futures_util::Stream<Item = Result<Event, std::convert::Infallible>>>, ApiError>
{
    state.backbone()?;
    let page = |offset, limit, q| ListParams { offset, limit, q }.query();
    let queries = Arc::new((
        page(
            params.instances_offset,
            params.instances_limit,
            params.instances_q,
        ),
        page(
            params.placements_offset,
            params.placements_limit,
            params.placements_q,
        ),
        page(params.issues_offset, params.issues_limit, params.issues_q),
    ));
    let mut ticker = tokio::time::interval(state.interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let events = futures_util::stream::unfold(
        (state, ticker, queries, Vec::<Event>::new()),
        |(state, mut ticker, queries, mut pending)| async move {
            if pending.is_empty() {
                tokio::select! {
                    biased;
                    () = state.stopping.cancelled() => return None,
                    _ = ticker.tick() => {}
                }
                pending = match snapshot(&state).await {
                    Ok(snap) => {
                        let (instances, placements, issues) = &*queries;
                        vec![
                            json_event("instances", &instances_page(&snap, instances, false)),
                            json_event(
                                "placements",
                                &placements_page(&state, &snap, placements).await,
                            ),
                            json_event("issues", &issues_page(snap.issues.clone(), issues)),
                        ]
                    }
                    Err((_, Json(body))) => vec![json_event("stream_error", &body)],
                };
                pending.reverse();
            }
            let event = pending.pop()?;
            Some((Ok(event), (state, ticker, queries, pending)))
        },
    );
    Ok(Sse::new(events).keep_alive(KeepAlive::default()))
}

fn json_event(name: &str, data: &impl Serialize) -> Event {
    let data = serde_json::to_string(data).unwrap_or_else(|_| "{}".into());
    Event::default().event(name).data(data)
}

/// `GET /issues`' parameters.
#[derive(Deserialize, utoipa::IntoParams, Debug, Default)]
#[into_params(parameter_in = Query)]
pub(crate) struct IssuesParams {
    /// Only issues still open (default), or resolved ones too.
    pub open: Option<bool>,
    pub offset: Option<i64>,
    /// Rows in the page: 1–200; default 50.
    pub limit: Option<i64>,
    /// Searched: the instance, the kind, the message.
    pub q: Option<String>,
}

/// How many issues are read to be paged (resolved ones are pruned a day
/// after their last report; open ones are one per instance and kind).
const ISSUES_READ: u32 = 10_000;

#[utoipa::path(
    get,
    path = "/issues",
    operation_id = "cluster-issues",
    summary = "Issues instances reported, a page at a time",
    description = "What instances ran into: `duplicate_id` (waiting while another live incarnation holds its id), `replaced` (its id was taken while it ran), `database_unreachable` (recorded once the database answered again), `lease_lost`, `gossip_refused` (datagrams not signed with the cluster's secret). One row per instance and kind while open, counted; newest first. `q` searches the instance, the kind and the message.",
    params(IssuesParams),
    responses(
        (status = 200, description = "Issues", body = Issues),
        (status = 409, description = "Cluster mode is off", body = ErrorBody),
        (status = 503, description = "The cluster database doesn't answer", body = ErrorBody),
    )
)]
async fn issues(
    State(state): State<ClusterState>,
    Query(params): Query<IssuesParams>,
) -> Result<Json<Issues>, ApiError> {
    let query = ListParams {
        offset: params.offset,
        limit: params.limit,
        q: params.q,
    }
    .query();
    let rows = state
        .backbone()?
        .issues(params.open.unwrap_or(true), ISSUES_READ)
        .await
        .map_err(unavailable)?;
    Ok(Json(issues_page(rows, &query)))
}

/// An issue closed by hand.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct ClosedIssue {
    pub id: i64,
}

#[utoipa::path(
    post,
    path = "/issues/by-id/{id}/close",
    operation_id = "cluster-close-issue",
    summary = "Close an issue",
    description = "Marks an open issue resolved, from any instance: someone dealt with it, or it's over (e.g. leases lost while the machine slept). It stays listed with `open=false` until pruned. The next occurrence of its kind on its instance opens a new issue; a condition that still holds (`plugin_unrunnable`) is reported again when it changes or its instance restarts.",
    params(("id" = i64, Path, description = "The issue's id")),
    responses(
        (status = 200, description = "Closed", body = ClosedIssue),
        (status = 404, description = "No open issue has that id", body = ErrorBody),
        (status = 409, description = "Cluster mode is off", body = ErrorBody),
        (status = 503, description = "The cluster database doesn't answer", body = ErrorBody),
    )
)]
async fn close_issue(
    State(state): State<ClusterState>,
    Path(id): Path<i64>,
) -> Result<Json<ClosedIssue>, ApiError> {
    if state
        .backbone()?
        .close_issue(id)
        .await
        .map_err(unavailable)?
    {
        Ok(Json(ClosedIssue { id }))
    } else {
        Err(api_error(
            StatusCode::NOT_FOUND,
            format!("no open issue {id}"),
            vec![],
        ))
    }
}

/// An instance drained or undrained.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct Drained {
    pub instance_id: String,
    /// `draining` or `active`.
    pub state: String,
    /// Scenes whose lease it still holds: they move as they stop there.
    pub scenes: usize,
}

async fn set_draining(
    state: ClusterState,
    id: String,
    draining: bool,
) -> Result<Json<Drained>, ApiError> {
    let b = state.backbone()?;
    match b.set_draining(&id, draining).await.map_err(unavailable)? {
        Some(_) => (state.changed)(),
        None => {
            return Err(api_error(
                StatusCode::NOT_FOUND,
                format!("no joined instance \"{id}\""),
                vec![],
            ));
        }
    }
    let scenes = b
        .holders(SCENE_PREFIX)
        .await
        .map_err(unavailable)?
        .iter()
        .filter(|(_, h)| h.owner == id)
        .count();
    Ok(Json(Drained {
        instance_id: id,
        state: if draining { "draining" } else { "active" }.into(),
        scenes,
    }))
}

#[utoipa::path(
    post,
    path = "/instances/by-id/{id}/drain",
    operation_id = "cluster-drain",
    summary = "Drain an instance",
    description = "Marks the instance draining, from any instance: no scenes are placed on it, and those it runs move to the others (each stopped there first, then started by its next owner). It stays in the cluster and serves the API until it's undrained or stops; a restart makes it active again. Draining an instance that's draining changes nothing.",
    params(("id" = String, Path, description = "The instance's id")),
    responses(
        (status = 200, description = "Draining", body = Drained),
        (status = 404, description = "No joined instance has that id", body = ErrorBody),
        (status = 409, description = "Cluster mode is off", body = ErrorBody),
        (status = 503, description = "The cluster database doesn't answer", body = ErrorBody),
    )
)]
async fn drain(
    State(state): State<ClusterState>,
    Path(id): Path<String>,
) -> Result<Json<Drained>, ApiError> {
    set_draining(state, id, true).await
}

#[utoipa::path(
    delete,
    path = "/instances/by-id/{id}/drain",
    operation_id = "cluster-undrain",
    summary = "Undrain an instance",
    description = "Marks a draining instance active again: scenes may be placed on it. Scenes that moved away stay where they are (placement is sticky); new and moving ones may come.",
    params(("id" = String, Path, description = "The instance's id")),
    responses(
        (status = 200, description = "Active", body = Drained),
        (status = 404, description = "No joined instance has that id", body = ErrorBody),
        (status = 409, description = "Cluster mode is off", body = ErrorBody),
        (status = 503, description = "The cluster database doesn't answer", body = ErrorBody),
    )
)]
async fn undrain(
    State(state): State<ClusterState>,
    Path(id): Path<String>,
) -> Result<Json<Drained>, ApiError> {
    set_draining(state, id, false).await
}

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Cluster",
        description = "The cluster's instances, placements, issues and locations (cluster mode)"
    ),
    paths(
        instances,
        placements,
        locations,
        stream,
        issues,
        close_issue,
        drain,
        undrain
    ),
    components(schemas(
        Instances,
        Instance,
        MemberRow,
        IssueRow,
        Holder,
        Status,
        Drained,
        ErrorBody,
        Placements,
        Placement,
        Issues,
        ClosedIssue,
        Locations,
        PageOf,
        super::backbone::LocationRow
    ))
)]
pub(crate) struct Api;

pub(crate) fn router(state: ClusterState) -> Router {
    Router::new()
        .route("/cluster/instances", get(instances))
        .route("/cluster/stream", get(stream))
        .route("/cluster/issues", get(issues))
        .route("/cluster/issues/by-id/{id}/close", post(close_issue))
        .route("/cluster/placements", get(placements))
        .route("/cluster/locations", get(locations))
        .route(
            "/cluster/instances/by-id/{id}/drain",
            post(drain).delete(undrain),
        )
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::cluster::backbone::tests::{TTL, backbones, member};
    use crate::modules::cluster::runtime::MemberState;
    use axum::body::Body;
    use axum::http::{Method, Request};
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    async fn get(state: ClusterState, path: &str) -> (StatusCode, Value) {
        let res = router(state)
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let body = res.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&body).unwrap())
    }

    async fn send(state: ClusterState, method: Method, path: &str) -> (StatusCode, Value) {
        let res = router(state)
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = res.status();
        let body = res.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&body).unwrap())
    }

    #[tokio::test]
    async fn instances_are_drained_and_undrained() {
        for (label, b) in backbones().await {
            b.join(&member("a", "a1"), TTL * 50).await.unwrap();
            b.acquire(&format!("{SCENE_PREFIX}s1"), "a", "a1", TTL * 50)
                .await
                .unwrap()
                .unwrap();
            let state = ClusterState {
                backbone: Some(b.clone()),
                status: me,
                lease_ttl: TTL * 50,
                changed: || {},
                stopping: Default::default(),
                interval: std::time::Duration::from_millis(50),
                names: no_names,
            };
            let path = "/cluster/instances/by-id/a/drain";
            let (status, body) = send(state.clone(), Method::POST, path).await;
            assert_eq!(status, StatusCode::OK, "{label}: {body}");
            assert_eq!(body["state"], "draining", "{label}");
            assert_eq!(body["scenes"], 1, "{label}");
            assert_eq!(
                b.members(TTL * 50).await.unwrap()[0].state,
                "draining",
                "{label}"
            );
            let (status, body) = send(state.clone(), Method::DELETE, path).await;
            assert_eq!(status, StatusCode::OK, "{label}: {body}");
            assert_eq!(body["state"], "active", "{label}");
            let (status, _) =
                send(state, Method::POST, "/cluster/instances/by-id/nobody/drain").await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{label}");
        }
    }

    /// The stream sends the instances, again and again, and ends when the
    /// server stops; off, it's refused.
    #[tokio::test]
    async fn the_stream_sends_the_instances() {
        for (label, b) in backbones().await {
            b.join(&member("a", "a1"), TTL * 50).await.unwrap();
            let stopping = tokio_util::sync::CancellationToken::new();
            let state = ClusterState {
                backbone: Some(b.clone()),
                status: me,
                lease_ttl: TTL * 50,
                changed: || {},
                stopping: stopping.clone(),
                interval: std::time::Duration::from_millis(50),
                names: no_names,
            };
            let res = router(state)
                .oneshot(Request::get("/cluster/stream").body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK, "{label}");
            let mut body = res.into_body().into_data_stream();
            let mut seen = String::new();
            while seen.matches("event: instances").count() < 2 || !seen.contains("event: issues") {
                use futures_util::StreamExt;
                let chunk = tokio::time::timeout(std::time::Duration::from_secs(10), body.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                seen.push_str(&String::from_utf8_lossy(&chunk));
            }
            assert!(seen.contains("\"id\":\"a\""), "{label}: {seen}");
            assert!(seen.contains("event: placements"), "{label}: {seen}");
            stopping.cancel();
            use futures_util::StreamExt;
            let end = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while body.next().await.is_some() {}
            })
            .await;
            assert!(end.is_ok(), "{label}: ended with the server");
        }
        let off = ClusterState {
            backbone: None,
            status: || None,
            lease_ttl: TTL,
            changed: || {},
            stopping: Default::default(),
            interval: std::time::Duration::from_millis(50),
            names: no_names,
        };
        let (status, _) = get(off, "/cluster/stream").await;
        assert_eq!(status, StatusCode::CONFLICT);
    }

    fn me() -> Option<Status> {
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
    }

    #[tokio::test]
    async fn off_is_a_conflict() {
        let state = ClusterState {
            backbone: None,
            status: || None,
            lease_ttl: TTL,
            changed: || {},
            stopping: Default::default(),
            interval: std::time::Duration::from_millis(50),
            names: no_names,
        };
        assert_eq!(
            get(state.clone(), "/cluster/instances").await.0,
            StatusCode::CONFLICT
        );
        assert_eq!(
            get(state.clone(), "/cluster/issues").await.0,
            StatusCode::CONFLICT
        );
        assert_eq!(
            send(state, Method::POST, "/cluster/instances/by-id/a/drain")
                .await
                .0,
            StatusCode::CONFLICT
        );
    }

    #[tokio::test]
    async fn instances_carry_their_issues() {
        for (label, b) in backbones().await {
            b.join(&member("a", "a1"), TTL * 50).await.unwrap();
            b.join(&member("b", "b1"), TTL * 50).await.unwrap();
            b.acquire(ASSIGNER, "a", "a1", TTL * 50)
                .await
                .unwrap()
                .unwrap();
            b.report("b", "b1", "lease_lost", "lost x").await.unwrap();
            b.report("c", "c1", "duplicate_id", "waiting")
                .await
                .unwrap();
            let state = ClusterState {
                backbone: Some(b),
                status: me,
                lease_ttl: TTL * 50,
                changed: || {},
                stopping: Default::default(),
                interval: std::time::Duration::from_millis(50),
                names: no_names,
            };
            let (status, body) = get(state.clone(), "/cluster/instances").await;
            assert_eq!(status, StatusCode::OK, "{label}: {body}");
            assert_eq!(body["self"]["instance_id"], "a", "{label}");
            assert_eq!(body["assigner"]["owner"], "a", "{label}");
            let list = body["instances"].as_array().unwrap();
            assert_eq!(list.len(), 2, "{label}");
            assert_eq!(list[0]["id"], "a", "{label}");
            assert_eq!(list[0]["assigner"], true, "{label}");
            assert_eq!(list[0]["alive"], true, "{label}");
            assert_eq!(list[0]["issues"], serde_json::json!([]), "{label}");
            assert_eq!(list[1]["issues"][0]["kind"], "lease_lost", "{label}");
            assert_eq!(body["total"], 2, "{label}");
            // A page, and a search.
            let (_, body) = get(state.clone(), "/cluster/instances?offset=1&limit=1").await;
            assert_eq!(body["instances"][0]["id"], "b", "{label}: {body}");
            assert_eq!(
                (body["total"].clone(), body["offset"].clone()),
                (json!(2), json!(1))
            );
            let (_, body) = get(state.clone(), "/cluster/instances?q=ASSIGNER").await;
            assert_eq!(body["instances"].as_array().unwrap().len(), 1, "{label}");
            assert_eq!(body["instances"][0]["id"], "a", "{label}");
            // Issues of every instance (one never joined, too), paged.
            let (status, body) = get(state.clone(), "/cluster/issues?open=false&limit=1").await;
            assert_eq!(status, StatusCode::OK, "{label}");
            assert_eq!(body["issues"].as_array().unwrap().len(), 1, "{label}");
            assert_eq!(body["total"], 2, "{label}");
            let (_, body) = get(state.clone(), "/cluster/issues?q=waiting").await;
            assert_eq!(body["issues"][0]["instance_id"], "c", "{label}: {body}");
            assert_eq!(body["total"], 1, "{label}");
            // Closed by hand: gone from the open ones; a second close is a 404.
            let id = body["issues"][0]["id"].as_i64().unwrap();
            let path = format!("/cluster/issues/by-id/{id}/close");
            let (status, body) = send(state.clone(), Method::POST, &path).await;
            assert_eq!(
                (status, body["id"].as_i64()),
                (StatusCode::OK, Some(id)),
                "{label}"
            );
            let (_, body) = get(state.clone(), "/cluster/issues").await;
            assert_eq!(body["total"], 1, "{label}: {body}");
            assert_eq!(body["issues"][0]["kind"], "lease_lost", "{label}");
            let (status, _) = send(state, Method::POST, &path).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{label}");
        }
    }

    /// Placements: assigned scenes (nowhere first) and scenes only still
    /// leased, with who runs them; their names; paged and searched; each
    /// instance's counts.
    #[tokio::test]
    async fn placements_are_paged_with_their_runners() {
        fn names(ids: Vec<String>) -> BoxFuture<'static, HashMap<String, String>> {
            Box::pin(async move {
                ids.into_iter()
                    .map(|id| (id.clone(), format!("Scene {id}")))
                    .collect()
            })
        }
        for (label, b) in backbones().await {
            b.join(&member("a", "a1"), TTL * 50).await.unwrap();
            let lease = b
                .acquire(ASSIGNER, "a", "a1", TTL * 50)
                .await
                .unwrap()
                .unwrap();
            let row = |scene: &str, on: Option<&str>| Assignment {
                scene_id: scene.into(),
                instance_id: on.map(String::from),
                problem: on.is_none().then(|| "no instance has a camera".into()),
                assign_time: None,
            };
            b.assign(
                ASSIGNER,
                "a",
                "a1",
                lease.epoch,
                &[row("s1", Some("a")), row("s2", None), row("s3", Some("a"))],
                &[],
            )
            .await
            .unwrap()
            .unwrap();
            for scene in ["s1", "s4"] {
                b.acquire(&format!("{SCENE_PREFIX}{scene}"), "a", "a1", TTL * 50)
                    .await
                    .unwrap()
                    .unwrap();
            }
            let state = ClusterState {
                backbone: Some(b),
                status: me,
                lease_ttl: TTL * 50,
                changed: || {},
                stopping: Default::default(),
                interval: std::time::Duration::from_millis(50),
                names,
            };
            let (status, body) = get(state.clone(), "/cluster/placements").await;
            assert_eq!(status, StatusCode::OK, "{label}: {body}");
            let rows: Vec<_> = body["placements"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| {
                    (
                        p["scene_id"].as_str().unwrap().to_string(),
                        p["assigned"].as_bool().unwrap(),
                        p["instance_id"].as_str().map(String::from),
                        p["running_on"].as_str().map(String::from),
                    )
                })
                .collect();
            let s = |v: &str| Some(v.to_string());
            assert_eq!(
                rows,
                [
                    ("s2".into(), true, None, None),
                    ("s1".into(), true, s("a"), s("a")),
                    ("s3".into(), true, s("a"), None),
                    ("s4".into(), false, None, s("a")),
                ],
                "{label}"
            );
            assert_eq!(body["placements"][0]["scene_name"], "Scene s2", "{label}");
            assert_eq!(
                body["placements"][0]["problem"], "no instance has a camera",
                "{label}"
            );
            let (_, body) = get(state.clone(), "/cluster/placements?offset=1&limit=2").await;
            assert_eq!(body["placements"][0]["scene_id"], "s1", "{label}");
            assert_eq!(
                (body["total"].clone(), body["limit"].clone()),
                (json!(4), json!(2))
            );
            // Searched by name, by what's going on.
            let (_, body) = get(state.clone(), "/cluster/placements?q=scene%20S3").await;
            assert_eq!(body["placements"][0]["scene_id"], "s3", "{label}: {body}");
            assert_eq!(body["total"], 1, "{label}");
            let (_, body) = get(state.clone(), "/cluster/placements?q=stopping").await;
            assert_eq!(body["placements"][0]["scene_id"], "s4", "{label}");
            let (_, body) = get(state.clone(), "/cluster/placements?q=camera").await;
            assert_eq!(body["placements"][0]["scene_id"], "s2", "{label}");
            // The instance's counts.
            let (_, body) = get(state, "/cluster/instances").await;
            assert_eq!(
                (
                    body["instances"][0]["scenes_assigned"].clone(),
                    body["instances"][0]["scenes_running"].clone()
                ),
                (json!(2), json!(2)),
                "{label}"
            );
        }
    }
}
