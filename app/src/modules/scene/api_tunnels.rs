//! `GET /api/tunnels`: every broadcast id with a live tunnel node
//! (`modules/tunnel.rs`), with its sink and sources and their scenes: what
//! the editor links across scenes, and what a source's sink picker offers.
//!
//! Cluster mode adds `POST /api/tunnels/by-id/{id}/deliver`, answered only
//! to another instance (a forwarded call, `cluster/forward.rs`): a push
//! sink's events for a tunnel source running here (`director/tunnel_remote.rs`).

use super::api::Svc;
use crate::modules::api_error::{ApiError, ErrorBody};
use crate::modules::scene::service::tunnels::{TunnelEnd, TunnelInfo};
use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use utoipa::OpenApi;

#[utoipa::path(
    get,
    path = "",
    operation_id = "list-tunnels",
    summary = "Scene tunnels",
    description = "Every broadcast id that a live tunnel sink or source names, in any scene (enabled or not), with the sink (more than one only when an import left a clash, a check problem) and the sources.",
    responses((status = 200, description = "Tunnels by broadcast id", body = [TunnelInfo]))
)]
pub(crate) async fn list(State(service): State<Svc>) -> Result<Json<Vec<TunnelInfo>>, ApiError> {
    Ok(Json(service.tunnels().await?))
}

#[derive(OpenApi)]
#[openapi(paths(list), components(schemas(TunnelInfo, TunnelEnd, ErrorBody)))]
pub(crate) struct Api;

pub(super) fn routes() -> Router<Svc> {
    let router = Router::new().route("/tunnels", get(list));
    #[cfg(feature = "cluster")]
    let router = router.route(
        "/tunnels/by-id/{id}/deliver",
        axum::routing::post(deliver).layer(axum::extract::DefaultBodyLimit::max(MAX_DELIVERY)),
    );
    router
}

/// The largest delivery body taken (a batch of events, each at most the
/// hub's `max_event_bytes`).
#[cfg(feature = "cluster")]
const MAX_DELIVERY: usize = 256 * 1024 * 1024;

#[cfg(feature = "cluster")]
#[derive(serde::Deserialize)]
struct DeliverParams {
    scene_id: String,
    node_id: String,
}

#[cfg(feature = "cluster")]
#[derive(serde::Serialize)]
struct Delivered {
    stored: usize,
    dropped: usize,
}

/// A push sink's events (`tunnel_remote::encode_batch`) for tunnel source
/// `node_id` of `scene_id`: stored in its subscription queue (a full one
/// drops them, by its policy), answered once stored; 409 when the source
/// doesn't run here (the sender holds them and looks again).
#[cfg(feature = "cluster")]
async fn deliver(
    State(service): State<Svc>,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(params): axum::extract::Query<DeliverParams>,
    forwarded: Option<axum::Extension<crate::modules::cluster::forward::Forwarded>>,
    body: axum::body::Bytes,
) -> Result<Json<Delivered>, ApiError> {
    use crate::modules::api_error::api_error;
    use axum::http::StatusCode;
    if forwarded.is_none() {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "only another instance of the cluster may deliver tunnel events",
            vec![],
        ));
    }
    let Some(events) = crate::modules::director::tunnel_remote::decode_batch(&body) else {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "the events don't read",
            vec![],
        ));
    };
    let queue = service.director_context().and_then(|ctx| {
        ctx.tunnels
            .local(&id, &(params.scene_id.clone(), params.node_id.clone()))
    });
    let Some(queue) = queue else {
        return Err(api_error(
            StatusCode::CONFLICT,
            "the tunnel source doesn't run here",
            vec![],
        ));
    };
    let stored = events.len();
    let dropped = crate::modules::director::tunnel_remote::store_in(&queue, events).await;
    Ok(Json(Delivered { stored, dropped }))
}
