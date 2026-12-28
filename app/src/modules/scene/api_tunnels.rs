//! `GET /api/tunnels`: every broadcast id with a live tunnel node
//! (`modules/tunnel.rs`), with its sink and sources and their scenes: what
//! the editor links across scenes, and what a source's sink picker offers.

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
    Router::new().route("/tunnels", get(list))
}
