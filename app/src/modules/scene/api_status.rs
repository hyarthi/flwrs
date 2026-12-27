//! REST for a scene's run-time status (from the director).

use crate::modules::api_error::{ApiError, ErrorBody};
use crate::modules::director::handle::SceneStatus;
use crate::modules::scene::api::Svc;
use axum::extract::{Path, Query, State};
use axum::routing::{delete, get};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Serialize, ToSchema)]
pub(crate) struct SceneStatusResponse {
    pub scene_id: String,
    /// Whether the scene should run (its setting). `state` is what it does.
    pub enabled: bool,
    #[serde(flatten)]
    pub status: SceneStatus,
    /// Cluster mode: where the scene runs. The request goes to the
    /// instance running it (or, while none does, the one it's assigned
    /// to), so the status above is that instance's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placement: Option<Placement>,
    /// Cluster mode: the instance that answered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answered_by: Option<String>,
}

#[derive(Deserialize, utoipa::IntoParams)]
pub(super) struct StatusParams {
    /// Cluster mode, a cool scene: only this instance's replicas (what an
    /// instance gathering the others' asks for).
    #[serde(default)]
    pub here: bool,
}

/// Where the cluster's assigner placed an enabled scene.
#[derive(Serialize, ToSchema)]
pub(crate) struct Placement {
    /// The instance running it; none: no live instance can, see `problem`.
    pub instance_id: Option<String>,
    pub problem: Option<String>,
    /// It runs on the instance that answered.
    pub here: bool,
}

#[utoipa::path(
    get,
    path = "/by-id/{id}/status",
    operation_id = "scene-status",
    summary = "What the scene is doing: its state, and each node's state, queue and counters",
    description = "In cluster mode any instance takes the request and passes it to the instance running the scene (or, while none does, the one it's assigned to): the status is that instance's (`answered_by`); a cool scene's nodes run as replicas on several instances, so the instance asked gathers theirs: one report per node, with its counters added up over the replicas and `replicas` listing each instance's (`here=true`: only the asked instance's). And `placement` says which instance runs the scene (or why none can). `state` is RUNNING, STOPPED (disabled, or not started since the server started), WAITING (a pre-flight check is running or waiting out retryable problems: `preflight`, `preflight_retry`; on a reload, the nodes keep running the old graph meanwhile) or FAILED (with `errors`). Per node: the plugin's state (LAUNCHING, WAITING, RUNNING, DISCONNECTED, UNHEALTHY, STOPPING, STOPPED, FAILED), launches and the last error; `counters` (emitted, received, dropped, mapping errors, restarts); and the inbound queue (depth, drops by reason, time blocked, spill).",
    params(("id" = String, Path, description = "Scene ID"), StatusParams),
    responses(
        (status = 200, description = "Status", body = SceneStatusResponse),
        (status = 404, description = "Not found", body = ErrorBody),
        (status = 503, description = "The director isn't answering", body = ErrorBody),
    )
)]
pub(super) async fn scene_status(
    State(service): State<Svc>,
    Path(id): Path<String>,
    Query(params): Query<StatusParams>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let (scene, status) = service.runtime_status(&id).await?;
    let placement =
        crate::modules::cluster::assignment(&scene.id).map(|(instance_id, problem)| Placement {
            here: instance_id.as_deref().is_some()
                && instance_id.as_deref() == crate::modules::cluster::instance_id(),
            instance_id,
            problem,
        });
    let response = SceneStatusResponse {
        scene_id: scene.id,
        enabled: scene.enabled,
        status,
        placement,
        answered_by: crate::modules::cluster::instance_id().map(str::to_string),
    };
    let value = serde_json::to_value(&response)
        .map_err(|e| crate::modules::api_error::internal("scene status", e))?;
    if params.here {
        return Ok(Json(value));
    }
    Ok(Json(
        crate::modules::cluster::cool_status(&response.scene_id, value).await,
    ))
}

#[derive(Serialize, ToSchema)]
pub(crate) struct PurgeResponse {
    /// Queued events that were dropped.
    pub purged_events: u64,
}

#[utoipa::path(
    delete,
    path = "/by-id/{id}/spool",
    operation_id = "scene-purge-spool",
    summary = "Drop every event queued for the scene's nodes",
    description = "Starts the inbound queues of all the scene's nodes over, for when they're corrupted, filling the disk or not keeping up: every queued event goes, including those already handed to a plugin and not acknowledged yet (they aren't delivered again), and spool files are deleted (a running scene's queues start fresh ones). For a disabled scene, that's the events its durable queues kept for when it runs again. Also how a durable queue whose file couldn't be opened gets going again. In cluster mode, ask the instance that runs the scene (any instance while none does).",
    params(("id" = String, Path, description = "Scene ID")),
    responses(
        (status = 200, description = "Purged", body = PurgeResponse),
        (status = 404, description = "Not found", body = ErrorBody),
        (status = 409, description = "Cluster mode: another instance runs the scene", body = ErrorBody),
        (status = 503, description = "The director isn't answering", body = ErrorBody),
    )
)]
pub(super) async fn purge_scene_spool(
    State(service): State<Svc>,
    Path(id): Path<String>,
) -> Result<Json<PurgeResponse>, ApiError> {
    let purged_events = service.purge_spool(&id, None).await?;
    Ok(Json(PurgeResponse { purged_events }))
}

#[utoipa::path(
    delete,
    path = "/by-id/{id}/nodes/by-id/{node_id}/spool",
    operation_id = "node-purge-spool",
    summary = "Drop every event queued for one node",
    description = "Like the scene's purge, for one node's inbound queue.",
    params(
        ("id" = String, Path, description = "Scene ID"),
        ("node_id" = String, Path, description = "Node ID"),
    ),
    responses(
        (status = 200, description = "Purged", body = PurgeResponse),
        (status = 404, description = "Not found", body = ErrorBody),
        (status = 409, description = "Cluster mode: another instance runs the scene", body = ErrorBody),
        (status = 503, description = "The director isn't answering", body = ErrorBody),
    )
)]
pub(super) async fn purge_node_spool(
    State(service): State<Svc>,
    Path((id, node_id)): Path<(String, String)>,
) -> Result<Json<PurgeResponse>, ApiError> {
    let purged_events = service.purge_spool(&id, Some(&node_id)).await?;
    Ok(Json(PurgeResponse { purged_events }))
}

pub(super) fn routes() -> Router<Svc> {
    Router::new()
        .route("/scenes/by-id/{id}/status", get(scene_status))
        .route("/scenes/by-id/{id}/spool", delete(purge_scene_spool))
        .route(
            "/scenes/by-id/{id}/nodes/by-id/{node_id}/spool",
            delete(purge_node_spool),
        )
}

#[cfg(test)]
mod tests {
    use crate::modules::director::handle::{DirectorCommand, SceneState, SceneStatus};
    use crate::modules::scene::api::Api;
    use crate::modules::scene::service::tests::fixture;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use serde_json::Value;
    use tower::ServiceExt;

    async fn get(service: super::Svc, uri: &str) -> (StatusCode, Value) {
        let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
        let response = Api::build_router(service).oneshot(req).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn scene_status_over_http() {
        let f = fixture().await;
        let scene = f.scene().await;
        let uri = format!("/scenes/by-id/{}/status", scene.id);

        // The director answers (here: a stand-in).
        let answer = |status: Option<SceneStatus>| async {
            let mut rx = f.director.lock().await;
            match rx.recv().await {
                Some(DirectorCommand::Status { reply, .. }) => {
                    let _ = reply.send(status);
                }
                other => panic!("expected Status, got {other:?}"),
            }
        };
        let failed = SceneStatus {
            state: SceneState::Failed,
            errors: vec!["edge e: a sink can't send events".into()],
            max_hops: None,
            nodes: vec![],
            preflight: vec![],
            preflight_retry: None,
            failed_update: None,
            drain: None,
            partition: None,
        };
        let ((code, body), ()) = tokio::join!(get(f.service, &uri), answer(Some(failed)));
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["scene_id"], scene.id.as_str());
        assert_eq!(body["enabled"], false);
        assert_eq!(body["state"], "FAILED");
        assert_eq!(body["errors"][0], "edge e: a sink can't send events");

        // Never run since the server started: STOPPED.
        let ((code, body), ()) = tokio::join!(get(f.service, &uri), answer(None));
        assert_eq!(
            (code, &body["state"]),
            (StatusCode::OK, &Value::from("STOPPED"))
        );
        assert_eq!(body["nodes"], Value::Array(vec![]));

        let (code, _) = get(f.service, "/scenes/by-id/nope/status").await;
        assert_eq!(code, StatusCode::NOT_FOUND);
    }
}
