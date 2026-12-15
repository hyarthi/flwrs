//! REST for the cluster, read-only: its instances (with their open issues)
//! and the issues instances reported. In builds with the `cluster` feature;
//! 409 while cluster mode is off.

use super::backbone::{Assignment, Backbone, Holder, IssueRow, MemberRow};
use super::runtime::{ASSIGNER, SCENE_PREFIX, Status};
use crate::modules::api_error::{ApiError, ErrorBody, api_error};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use utoipa::OpenApi;

/// The cluster's backbone and this instance's status, or nothing (off).
#[derive(Clone)]
pub(crate) struct ClusterState {
    pub backbone: Option<Arc<dyn Backbone>>,
    pub status: fn() -> Option<Status>,
    pub lease_ttl: std::time::Duration,
}

impl ClusterState {
    /// The running server's.
    pub(crate) fn of_server() -> Self {
        match super::runtime() {
            Some(rt) => Self {
                backbone: Some(rt.backbone().clone()),
                status: || super::runtime().map(|rt| rt.status()),
                lease_ttl: rt.settings().lease_ttl,
            },
            None => Self {
                backbone: None,
                status: || None,
                lease_ttl: std::time::Duration::ZERO,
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

/// An instance with its open issues.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct Instance {
    #[serde(flatten)]
    pub member: MemberRow,
    /// It holds the assigner lease.
    pub assigner: bool,
    pub issues: Vec<IssueRow>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct Instances {
    /// This instance as it sees itself.
    #[serde(rename = "self")]
    pub this: Status,
    /// The cluster's change counter.
    pub version: i64,
    /// Who holds the assigner lease, if anyone.
    pub assigner: Option<Holder>,
    /// Every instance not pruned yet (left ones and dead ones too, for a
    /// day), by id.
    pub instances: Vec<Instance>,
    /// Open issues of instances no longer listed (or never joined, e.g.
    /// one waiting for its id under another incarnation's row).
    pub other_issues: Vec<IssueRow>,
    /// Where the assigner placed each enabled scene (no instance: it can't
    /// run anywhere, and the problem says why).
    pub assignments: Vec<Assignment>,
    /// The scenes' leases: who runs each scene now (during a move, the
    /// previous owner until it has stopped it).
    pub scene_leases: Vec<SceneLease>,
}

/// A scene's lease.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct SceneLease {
    pub scene_id: String,
    #[serde(flatten)]
    pub holder: Holder,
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

#[utoipa::path(
    get,
    path = "/instances",
    operation_id = "cluster-instances",
    summary = "The cluster's instances",
    description = "Every instance the cluster database knows (live, dead and left ones, until pruned a day after their last heartbeat), each with its open issues; who holds the assigner lease; this instance's own view of itself.",
    responses(
        (status = 200, description = "Instances", body = Instances),
        (status = 409, description = "Cluster mode is off", body = ErrorBody),
        (status = 503, description = "The cluster database doesn't answer", body = ErrorBody),
    )
)]
async fn instances(State(state): State<ClusterState>) -> Result<Json<Instances>, ApiError> {
    let b = state.backbone()?;
    let (version, members, holder, mut issues, assignments, leases) = tokio::try_join!(
        b.version(),
        b.members(state.lease_ttl),
        b.holder(ASSIGNER),
        b.issues(true, OPEN_ISSUES),
        b.assignments(),
        b.holders(SCENE_PREFIX),
    )
    .map_err(unavailable)?;
    let instances = members
        .into_iter()
        .map(|member| {
            let (mine, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut issues)
                .into_iter()
                .partition(|i| i.instance_id == member.id);
            issues = rest;
            Instance {
                assigner: holder
                    .as_ref()
                    .is_some_and(|h| h.owner == member.id && h.incarnation == member.incarnation),
                member,
                issues: mine,
            }
        })
        .collect();
    let this = (state.status)()
        .ok_or_else(|| api_error(StatusCode::CONFLICT, "cluster mode is off", vec![]))?;
    Ok(Json(Instances {
        this,
        version,
        assigner: holder,
        instances,
        other_issues: issues,
        assignments,
        scene_leases: leases
            .into_iter()
            .filter_map(|(resource, holder)| {
                Some(SceneLease {
                    scene_id: resource.strip_prefix(SCENE_PREFIX)?.to_string(),
                    holder,
                })
            })
            .collect(),
    }))
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct IssuesParams {
    /// Only issues still open (default), or resolved ones too.
    pub open: Option<bool>,
    /// At most this many, newest first (default 100, at most 1000).
    pub limit: Option<u32>,
}

#[utoipa::path(
    get,
    path = "/issues",
    operation_id = "cluster-issues",
    summary = "Issues instances reported",
    description = "What instances ran into: `duplicate_id` (waiting while another live incarnation holds its id), `replaced` (its id was taken while it ran), `database_unreachable` (recorded once the database answered again), `lease_lost`, `gossip_refused` (datagrams not signed with the cluster's secret). One row per instance and kind while open, counted; newest first.",
    params(IssuesParams),
    responses(
        (status = 200, description = "Issues", body = Vec<IssueRow>),
        (status = 409, description = "Cluster mode is off", body = ErrorBody),
        (status = 503, description = "The cluster database doesn't answer", body = ErrorBody),
    )
)]
async fn issues(
    State(state): State<ClusterState>,
    Query(params): Query<IssuesParams>,
) -> Result<Json<Vec<IssueRow>>, ApiError> {
    let b = state.backbone()?;
    let limit = params.limit.unwrap_or(100).clamp(1, 1000);
    b.issues(params.open.unwrap_or(true), limit)
        .await
        .map(Json)
        .map_err(unavailable)
}

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Cluster",
        description = "The cluster's instances and issues (cluster mode)"
    ),
    paths(instances, issues),
    components(schemas(Instances, Instance, MemberRow, IssueRow, Holder, Status, ErrorBody))
)]
pub(crate) struct Api;

pub(crate) fn router(state: ClusterState) -> Router {
    Router::new()
        .route("/cluster/instances", get(instances))
        .route("/cluster/issues", get(issues))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::cluster::backbone::tests::{TTL, backbones, member};
    use crate::modules::cluster::runtime::MemberState;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use serde_json::Value;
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
        };
        assert_eq!(
            get(state.clone(), "/cluster/instances").await.0,
            StatusCode::CONFLICT
        );
        assert_eq!(get(state, "/cluster/issues").await.0, StatusCode::CONFLICT);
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
            assert_eq!(body["other_issues"][0]["instance_id"], "c", "{label}");
            let (status, body) = get(state, "/cluster/issues?open=false&limit=1").await;
            assert_eq!(status, StatusCode::OK, "{label}");
            assert_eq!(body.as_array().unwrap().len(), 1, "{label}");
        }
    }
}
