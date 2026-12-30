use crate::modules::api_error::{ApiError, api_error};
use crate::modules::auth::api::SecuritySchemes;
use crate::modules::{
    auth, director, health, hub, lua_api, plugin, scene, server_config, status_api, telemetry,
};
use axum::Router;
use axum::http::StatusCode;
use flwrs_core::http::{HttpServer, ServerConfig};
use std::sync::LazyLock;
use tokio_util::sync::CancellationToken;
use utoipa::OpenApi;

static HTTP_SERVER: LazyLock<HttpServer> = LazyLock::new(|| {
    let ui = ServerConfig::read().swagger_ui();
    let mut server = HttpServer::new(vec![], Some(root(ui)));
    let stopping = server.stopping();
    server.merge_api(api(auth::get(), stopping));
    server
});

/// The management API (under `/api`): everything behind the auth guard, but
/// for the public auth routes (login, logout, providers) and the health
/// probes.
fn api(auth: &'static auth::Auth, stopping: CancellationToken) -> Router {
    let live = scene::api_live::LiveState {
        scenes: scene::service(),
        feeds: hub::get().live(),
        stopping: stopping.clone(),
    };
    let events = scene::api_events::EventsState {
        scenes: scene::service(),
        logs: hub::get().event_logs(),
        stopping: stopping.clone(),
    };
    #[cfg(feature = "cluster")]
    let (cluster_stopping, cluster_interval) = (
        stopping.clone(),
        scene::config::ScenesConfig::read().stream_interval(),
    );
    let stream = scene::api_stream::StreamState {
        scenes: scene::service(),
        stopping,
        interval: scene::config::ScenesConfig::read().stream_interval(),
        spill_default: director::config::DirectorConfig::read().spill_default,
    };
    let protected = Router::new()
        .merge(scene::api::Api::build_router(scene::service()))
        .merge(scene::api_stream::router(stream.clone()))
        .merge(scene::api_scene_stream::router(stream))
        .merge(scene::api_live::router(live))
        .merge(scene::api_events::router(events))
        .merge(plugin::api::Api::build_router(plugin::service()))
        .merge(status_api::Api::build_router(director::handle()))
        .merge(lua_api::router())
        .merge(server_config::api::router())
        .merge(crate::modules::capabilities::api::router(
            crate::modules::capabilities::api::ProbesState::of_server(),
        ))
        .merge(auth::api::Api::protected_router());
    #[cfg(feature = "cluster")]
    let protected = protected.merge(crate::modules::cluster::api::router(
        crate::modules::cluster::api::ClusterState::of_server(cluster_stopping, cluster_interval),
    ));
    let protected = protected.fallback(api_not_found);
    // Cluster mode: requests about a scene another instance runs go there,
    // which serves them with these routes, without the auth guard (the
    // asking instance checked the caller).
    #[cfg(feature = "cluster")]
    let protected = {
        let protected = protected.layer(axum::middleware::from_fn(
            crate::modules::cluster::forward::route,
        ));
        crate::modules::cluster::forward::set_router(Router::new().nest("/api", protected.clone()));
        protected
    };
    auth.protect(protected)
        .merge(auth::api::Api::public_router(auth))
        .merge(health::router(&health::Server))
}

/// Unknown API paths answer with the API's error shape (not the web UI).
async fn api_not_found() -> ApiError {
    api_error(StatusCode::NOT_FOUND, "no such API endpoint", vec![])
}

/// What's served outside `/api`: the API docs, the metrics, and the web UI (feature
/// `web-ui`) for every other path.
fn root(swagger_ui: bool) -> Router {
    let router = docs(swagger_ui).merge(telemetry::prometheus::router(
        telemetry::config::TelemetryConfig::read().prometheus,
        auth::get(),
        director::handle(),
    ));
    #[cfg(feature = "web-ui")]
    let router = router.merge(crate::modules::web_ui::router());
    router
}

/// The OpenAPI document at `/api-docs/openapi.json`, and Swagger UI at
/// `/swagger-ui` when `[http] swagger_ui` is on and the build has it
/// (feature `swagger-ui`).
fn docs(ui: bool) -> Router {
    #[cfg(feature = "swagger-ui")]
    if ui {
        return Router::new().merge(
            utoipa_swagger_ui::SwaggerUi::new("/swagger-ui").url("/api-docs/openapi.json", spec()),
        );
    }
    #[cfg(not(feature = "swagger-ui"))]
    if ui {
        log::info!(
            "[http] swagger_ui: this build has no Swagger UI (feature swagger-ui); the OpenAPI document is still served"
        );
    }
    let spec = spec();
    Router::new().route(
        "/api-docs/openapi.json",
        axum::routing::get(move || {
            let spec = spec.clone();
            async move { axum::Json(spec) }
        }),
    )
}

/// The OpenAPI document: the sections every build has, and the cluster's in
/// builds with it.
fn spec() -> utoipa::openapi::OpenApi {
    let spec = OpenApiSpec::openapi();
    #[cfg(feature = "cluster")]
    let spec = spec.nest("/api/cluster", crate::modules::cluster::api::Api::openapi());
    spec
}

pub fn server() -> &'static HttpServer {
    &HTTP_SERVER
}

#[derive(OpenApi)]
#[openapi(
    modifiers(&SecuritySchemes),
    nest(
        (path = "/api/auth", api = auth::api::Api),
        (path = "/api/health", api = health::Api),
        (path = "/api/scenes", api = scene::api::Api),
        (path = "/api/scenes", api = scene::api_stream::Api),
        (path = "/api/scenes", api = scene::api_scene_stream::Api),
        (path = "/api/scenes", api = scene::api_draft::Api),
        (path = "/api/scenes", api = scene::api_mapping::Api),
        (path = "/api/scenes", api = scene::api_managed::Api),
        (path = "/api/scenes", api = scene::api_live::Api),
        (path = "/api/scenes", api = scene::api_events::Api),
        (path = "/api/plugins", api = plugin::api::Api),
        (path = "/api/plugins", api = scene::api_usage::Api),
        (path = "/api/tunnels", api = scene::api_tunnels::Api),
        (path = "/api/status", api = status_api::Api),
        (path = "/api/status", api = scene::api_stream::StatusApi),
        (path = "/api/lua", api = lua_api::Api),
        (path = "/api/server", api = server_config::api::Api),
        (path = "/api/server", api = crate::modules::capabilities::api::CapabilitiesApi),
        (path = "/api/probes", api = crate::modules::capabilities::api::ProbesApi),
    )
)]
struct OpenApiSpec;
