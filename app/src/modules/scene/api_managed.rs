//! REST for managed scenes (`service/managed.rs`): `/api/scenes/managed/{manager}`
//! for their manager, `POST …/by-id/{id}/release`, and the guard that refuses
//! everybody else's changes to them.

use super::api::{Scene, SceneRequest, Svc};
use super::api_uploads::{self, Upload};
use crate::modules::api_error::{ApiError, ErrorBody};
use crate::modules::scene::service::managed::{Managed, ManagedEdge, ManagedInput};
use crate::modules::scene::service::{NodeInput, Position, managed};
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, MatchedPath, Path, RawPathParams, Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use utoipa::{OpenApi, ToSchema};

/// A scene as its manager wants it: everything about it, each time.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ManagedRequest {
    /// Its settings: `name`, `max_hops`, `defaults`, `groups`.
    pub scene: SceneRequest,
    /// Whether it runs.
    #[serde(default = "yes")]
    pub enabled: bool,
    /// The nodes by keys of your own (letters, digits, `-`, `_`, `.`; at most
    /// 64). A node keeps its id, its queue and its state while it keeps its key.
    #[serde(default)]
    pub nodes: BTreeMap<String, ManagedNodeRequest>,
    #[serde(default)]
    pub edges: Vec<ManagedEdgeRequest>,
    /// The scene's id from an earlier answer: if people have released that
    /// scene since, this is refused (409) instead of making a second one.
    pub scene_id: Option<String>,
}

fn yes() -> bool {
    true
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ManagedNodeRequest {
    pub name: Option<String>,
    pub plugin_id: String,
    /// As a node's in the graph API, secrets included: one left out is unset.
    #[serde(default)]
    #[schema(value_type = Object)]
    pub config: serde_json::Value,
    /// Its place on the canvas; left out, it stays where people put it.
    pub position: Option<Position>,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ManagedEdgeRequest {
    pub name: Option<String>,
    /// The nodes' keys.
    pub from: String,
    pub to: String,
    #[serde(default)]
    #[schema(value_type = Option<Object>)]
    pub mapping: serde_json::Value,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct ManagedResponse {
    pub scene: Scene,
    /// Whether this request changed anything.
    pub changed: bool,
    /// Node keys → node ids.
    pub nodes: BTreeMap<String, String>,
    /// Why the scene couldn't be enabled, though it's to be. The rest is in
    /// place; ask again once it's mended.
    pub not_enabled: Vec<String>,
}

impl From<ManagedRequest> for ManagedInput {
    fn from(r: ManagedRequest) -> Self {
        Self {
            scene: r.scene.into(),
            enabled: r.enabled,
            nodes: r
                .nodes
                .into_iter()
                .map(|(key, n)| {
                    let input = NodeInput {
                        name: n.name,
                        plugin_id: n.plugin_id,
                        node_type: None,
                        config: n.config,
                        position: n.position,
                    };
                    (key, input)
                })
                .collect(),
            edges: r
                .edges
                .into_iter()
                .map(|e| ManagedEdge {
                    name: e.name,
                    from: e.from,
                    to: e.to,
                    mapping: e.mapping,
                })
                .collect(),
            known_id: r.scene_id,
        }
    }
}

impl From<Managed> for ManagedResponse {
    fn from(m: Managed) -> Self {
        Self {
            scene: m.scene.into(),
            changed: m.changed,
            nodes: m.nodes,
            not_enabled: m.not_enabled,
        }
    }
}

#[utoipa::path(
    put,
    path = "/managed/{manager}",
    operation_id = "put-managed-scene",
    summary = "Make a managed scene as given",
    description = "For what keeps scenes as data (GitOps). The scene goes by the manager's name for it, e.g. `kubernetes:apps/orders`; it's made if there's none, changed where it differs, and left alone if it's so already. Everybody else can only look at it, until it's released.",
    params(("manager" = String, Path, description = "The manager's name for the scene (percent-encoded), at most 400 bytes")),
    request_body = ManagedRequest,
    responses(
        (status = 200, description = "The scene is as given", body = ManagedResponse),
        (status = 409, description = "It was released, or changed meanwhile", body = ErrorBody),
        (status = 422, description = "Invalid (details name the node or edge); nothing was changed", body = ErrorBody),
    )
)]
async fn put_managed(
    State(service): State<Svc>,
    Path(manager): Path<String>,
    Json(request): Json<ManagedRequest>,
) -> Result<Json<ManagedResponse>, ApiError> {
    Ok(Json(
        service.put_managed(&manager, request.into()).await?.into(),
    ))
}

#[utoipa::path(
    get,
    path = "/managed/{manager}",
    operation_id = "get-managed-scene",
    summary = "The scene a manager keeps",
    params(("manager" = String, Path, description = "The manager's name for the scene (percent-encoded)")),
    responses(
        (status = 200, description = "The scene", body = Scene),
        (status = 404, description = "It keeps none", body = ErrorBody),
    )
)]
async fn get_managed(
    State(service): State<Svc>,
    Path(manager): Path<String>,
) -> Result<Json<Scene>, ApiError> {
    Ok(Json(service.get_managed(&manager).await?.into()))
}

#[utoipa::path(
    delete,
    path = "/managed/{manager}",
    operation_id = "delete-managed-scene",
    summary = "Delete the scene a manager keeps",
    params(("manager" = String, Path, description = "The manager's name for the scene (percent-encoded)")),
    responses(
        (status = 200, description = "Deleted"),
        (status = 404, description = "It keeps none", body = ErrorBody),
    )
)]
async fn delete_managed(
    State(service): State<Svc>,
    Path(manager): Path<String>,
) -> Result<StatusCode, ApiError> {
    service.delete_managed(&manager).await?;
    Ok(StatusCode::OK)
}

#[utoipa::path(
    post,
    path = "/by-id/{id}/release",
    operation_id = "release-scene",
    summary = "Take a scene from its manager",
    description = "It stays as it is and can be changed like any other; its manager can't change it any more. Does nothing to a scene nobody manages.",
    params(("id" = String, Path, description = "Scene ID")),
    responses(
        (status = 200, description = "The scene", body = Scene),
        (status = 404, description = "Not found", body = ErrorBody),
    )
)]
async fn release(
    State(service): State<Svc>,
    Path(id): Path<String>,
) -> Result<Json<Scene>, ApiError> {
    Ok(Json(service.release(&id).await?.into()))
}

#[utoipa::path(
    get,
    path = "/managed/{manager}/nodes/{key}/uploads",
    operation_id = "list-managed-uploads",
    summary = "List the files uploaded to a managed scene's node",
    params(
        ("manager" = String, Path, description = "The manager's name for the scene (percent-encoded)"),
        ("key" = String, Path, description = "The node's key"),
    ),
    responses(
        (status = 200, description = "Uploads", body = [Upload]),
        (status = 404, description = "Not found", body = ErrorBody),
    )
)]
async fn list_uploads(
    State(service): State<Svc>,
    Path((manager, key)): Path<(String, String)>,
) -> Result<Json<Vec<Upload>>, ApiError> {
    let scene = service.get_managed(&manager).await?;
    let node = managed::node_id(&scene.id, &key);
    api_uploads::list_uploads(State(service), Path((scene.id, node))).await
}

#[utoipa::path(
    put,
    path = "/managed/{manager}/nodes/{key}/uploads/{name}",
    operation_id = "put-managed-upload",
    summary = "Upload a file to a managed scene's node",
    description = "The file's bytes as the body, as for any node. The scene can't be enabled while a file its settings name is missing: put the scene, then its files, then the scene again.",
    params(
        ("manager" = String, Path, description = "The manager's name for the scene (percent-encoded)"),
        ("key" = String, Path, description = "The node's key"),
        ("name" = String, Path, description = "File name"),
    ),
    request_body(content = Vec<u8>, content_type = "application/octet-stream"),
    responses(
        (status = 200, description = "Replaced", body = Upload),
        (status = 201, description = "Uploaded", body = Upload),
        (status = 404, description = "Not found", body = ErrorBody),
        (status = 413, description = "Larger than `[scenes] max_upload_bytes`", body = ErrorBody),
        (status = 422, description = "Invalid name, or refused by the plugin's configurator", body = ErrorBody),
    )
)]
async fn put_upload(
    State(service): State<Svc>,
    Path((manager, key, name)): Path<(String, String, String)>,
    body: Body,
) -> Result<(StatusCode, Json<Upload>), ApiError> {
    let scene = service.get_managed(&manager).await?;
    let node = managed::node_id(&scene.id, &key);
    api_uploads::put_upload(State(service), Path((scene.id, node, name)), body).await
}

/// The largest scene taken, as JSON.
const MAX_SCENE_BYTES: usize = 16 * 1024 * 1024;

/// What may be done to a managed scene all the same: it changes nothing of
/// what the manager keeps.
const ALLOWED: [&str; 9] = [
    "/release",
    "/layout",
    "/mapping/test",
    "/preflight",
    "/spool",
    "/nodes/by-id/{node_id}/preflight",
    "/nodes/by-id/{node_id}/describe",
    "/nodes/by-id/{node_id}/inject",
    "/nodes/by-id/{node_id}/spool",
];

/// Refuses changes to managed scenes: whatever isn't a read of a scene's
/// routes and isn't in [`ALLOWED`].
pub(super) async fn guard(
    State(service): State<Svc>,
    params: RawPathParams,
    request: Request,
    next: Next,
) -> Response {
    let reads = matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    );
    let route = request.extensions().get::<MatchedPath>();
    let changes = route
        .and_then(|r| r.as_str().split_once("/scenes/by-id/{id}"))
        .is_some_and(|(_, rest)| !reads && !ALLOWED.contains(&rest));
    if changes
        && let Some((_, id)) = params.iter().find(|(name, _)| *name == "id")
        && let Err(e) = service.refuse_managed(id).await
    {
        return ApiError::from(e).into_response();
    }
    next.run(request).await
}

pub(super) fn routes() -> Router<Svc> {
    Router::new()
        .route(
            "/scenes/managed/{manager}",
            get(get_managed)
                .put(put_managed)
                .delete(delete_managed)
                .layer(DefaultBodyLimit::max(MAX_SCENE_BYTES)),
        )
        .route(
            "/scenes/managed/{manager}/nodes/{key}/uploads",
            get(list_uploads),
        )
        .route(
            "/scenes/managed/{manager}/nodes/{key}/uploads/{name}",
            // The service enforces its own limit while streaming.
            put(put_upload).layer(DefaultBodyLimit::disable()),
        )
        .route("/scenes/by-id/{id}/release", post(release))
}

#[derive(OpenApi)]
#[openapi(
    paths(
        put_managed,
        get_managed,
        delete_managed,
        list_uploads,
        put_upload,
        release
    ),
    components(schemas(
        ManagedRequest,
        ManagedNodeRequest,
        ManagedEdgeRequest,
        ManagedResponse,
        Upload,
        ErrorBody
    ))
)]
pub(crate) struct Api;
