//! `GET /api/plugins/usage`: which scenes' nodes use which plugins (the
//! plugins pages: "used by", and why a delete is refused). Served by the
//! scene service, which knows the nodes.

use super::api::Svc;
use crate::modules::api_error::{ApiError, ErrorBody};
use crate::modules::scene::service::PluginUse;
use axum::extract::{Query, State};
use axum::routing::get;
use axum::{Json, Router};
use utoipa::OpenApi;

#[utoipa::path(
    get,
    path = "/usage",
    operation_id = "plugin-usage",
    summary = "Which nodes use which plugins",
    description = "The nodes, live or only in a scene's draft, of the plugins named (`plugin_ids`, at most 200; none: every plugin), with their scenes. A plugin that live nodes use can't be deleted (nodes only in drafts don't count).",
    params(UsageParams),
    responses((status = 200, description = "Nodes by plugin", body = [PluginUse]))
)]
pub(crate) async fn usage(
    State(service): State<Svc>,
    Query(params): Query<UsageParams>,
) -> Result<Json<Vec<PluginUse>>, ApiError> {
    let ids: Vec<String> = params
        .plugin_ids
        .as_deref()
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .take(crate::modules::paging::MAX_LIMIT as usize)
        .map(String::from)
        .collect();
    Ok(Json(service.plugin_usage(&ids).await?))
}

#[derive(serde::Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct UsageParams {
    /// Comma-separated plugin ids: only their nodes (the plugins page asks
    /// for its page's).
    pub plugin_ids: Option<String>,
}

#[derive(OpenApi)]
#[openapi(paths(usage), components(schemas(PluginUse, ErrorBody)))]
pub(crate) struct Api;

pub(super) fn routes() -> Router<Svc> {
    Router::new().route("/plugins/usage", get(usage))
}
