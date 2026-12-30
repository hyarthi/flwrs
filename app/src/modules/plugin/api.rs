use super::definition::{Definition, DefinitionFile, MAX_BODY_BYTES};
use super::service::{Plugin, Service, ServiceError};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Multipart, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::PathBuf;
use tokio::io::AsyncWriteExt;
use utoipa::{OpenApi, ToSchema};

type Svc = &'static Service;

#[derive(Serialize, ToSchema)]
pub(crate) struct PluginInfo {
    pub id: String,
    pub name: String,
    pub version: String,
    /// SOURCE, SINK or TRANSFORM.
    #[serde(rename = "type")]
    pub plugin_type: String,
    pub description: Option<String>,
    /// `<os>-<arch>` platforms (manifest versions 1 and 2), or absent if the
    /// package runs anywhere or names `targets`.
    pub platforms: Option<Vec<String>>,
    /// A build of the programs per kind of machine (manifest version 3), in
    /// order of preference; absent for packages without targets.
    pub targets: Option<Vec<TargetInfo>>,
    /// Whether this server runs the plugin's programs, and which target.
    pub runs_here: RunsHere,
    /// flags, positional or json.
    pub launch_args_style: String,
    pub has_launch_args_schema: bool,
    /// Payload schema the plugin accepts (SINK, TRANSFORM), as `SchemaDefinition` JSON.
    #[schema(value_type = Option<Object>)]
    pub in_schema: Option<serde_json::Value>,
    /// Payload schema the plugin emits (SOURCE, TRANSFORM), as `SchemaDefinition` JSON.
    #[schema(value_type = Option<Object>)]
    pub out_schema: Option<serde_json::Value>,
    /// How a UI presents it (the manifest's `ui`); absent if it says nothing.
    pub ui: Option<PluginUi>,
    /// The launch args the plugin's configurator sets (manifest
    /// `configurator.fields`): a local node's values for them come from it.
    pub configured_fields: Vec<String>,
    /// Whether the plugin takes a core count (manifest `threads`), so a
    /// node's `runtime.threads` reaches it.
    pub takes_threads: bool,
    /// Where a source's nodes run in a scene spread over instances when
    /// they don't say (manifest `partitioning`): `one_host` (the default),
    /// `every_host`, or `filtered` (each instance reads its slots' share,
    /// given a key).
    pub partitioning: &'static str,
    /// With `filtered`: the kinds of key it can filter by (manifest
    /// `filter_keys`: `fields`, `template`); a node keyed otherwise runs on
    /// one instance.
    pub filter_keys: Vec<&'static str>,
    /// What a node of this plugin gets for each run-time setting it leaves
    /// out, in the shape of a node's `runtime`: the manifest's
    /// `runtime_defaults`, else the built-in defaults, with the server's
    /// `[director] spill_default` and `plugin_threads`. Left out where there's
    /// no single value: `queue.when_full` (block; drop newest on a cycle),
    /// `queue.durable` (the scene's default, else off), `max_restarts` (5
    /// until a critical or just-updated node first runs, otherwise no limit;
    /// -1 = try forever), `threads` (the plugin decides).
    #[schema(value_type = Object)]
    pub node_defaults: serde_json::Value,
    /// The manifest's format version (1 to 3).
    pub manifest_version: u32,
    /// A remote plugin definition (manifest `"launch": "remote"`): nothing
    /// runs on this server, its nodes must be remote.
    pub remote_only: bool,
    /// Whether a node's `in` / `out` payload schema comes from its own
    /// launch args (manifest `payload_schemas.*.from_launch_args`); then
    /// `in_schema` / `out_schema` are the package's default, if any.
    pub node_schemas: NodeSchemaSources,
    /// Whether the package's files are present on disk.
    pub installed: bool,
    pub archive_sha256: String,
    pub create_time: i64,
    pub update_time: i64,
}

impl PluginInfo {
    fn new(plugin: Plugin, service: Svc) -> Self {
        let installed = service.is_installed(&plugin);
        let manifest = plugin.parsed_manifest();
        let json = |s: &Option<String>| s.as_deref().and_then(|s| serde_json::from_str(s).ok());
        let ui = manifest
            .as_ref()
            .and_then(|m| m.ui.as_ref())
            .map(|ui| PluginUi {
                icon: ui.icon.is_some(),
                categories: ui.categories.clone(),
                color: ui.color.clone(),
                docs: ui.docs.is_some(),
            });
        let caps = service.host_capabilities();
        let targets = manifest
            .as_ref()
            .and_then(|m| m.targets.as_ref())
            .map(|targets| {
                targets
                    .iter()
                    .map(|t| TargetInfo {
                        key: t.key.clone(),
                        dir: t.dir.clone(),
                        requires: serde_json::to_value(&t.requires).unwrap_or_default(),
                        executable: t.executable.clone(),
                        configurator: t.configurator.clone(),
                        unmet: t.requires.unmet(&caps),
                    })
                    .collect()
            });
        let runs_here = match &manifest {
            None => RunsHere {
                runs: false,
                target: None,
                problem: Some("its manifest can't be read".into()),
            },
            Some(m) if m.is_remote_only() => RunsHere {
                runs: false,
                target: None,
                problem: Some("a remote plugin definition: its nodes run elsewhere".into()),
            },
            Some(m) => match m.fit(&caps) {
                Ok(fit) => RunsHere {
                    runs: true,
                    target: match fit {
                        flwrs_plugin::package::Fit::Target(i) => {
                            m.targets.as_ref().map(|t| t[i].key.clone())
                        }
                        flwrs_plugin::package::Fit::Anywhere => None,
                    },
                    problem: None,
                },
                Err(no) => RunsHere {
                    runs: false,
                    target: None,
                    problem: Some(no.to_string()),
                },
            },
        };
        Self {
            ui,
            targets,
            runs_here,
            configured_fields: manifest
                .as_ref()
                .and_then(|m| m.configurator.as_ref())
                .map(|c| c.fields.clone())
                .unwrap_or_default(),
            takes_threads: manifest.as_ref().is_some_and(|m| m.threads.is_some()),
            partitioning: manifest
                .as_ref()
                .and_then(|m| m.partitioning)
                .unwrap_or_default()
                .as_str(),
            filter_keys: manifest
                .as_ref()
                .map(|m| m.filter_keys())
                .unwrap_or_else(|| vec![flwrs_plugin::package::FilterKey::Fields])
                .into_iter()
                .map(|k| match k {
                    flwrs_plugin::package::FilterKey::Fields => "fields",
                    flwrs_plugin::package::FilterKey::Template => "template",
                })
                .collect(),
            node_defaults: service.node_defaults(manifest.as_ref()),
            manifest_version: manifest.as_ref().map_or(0, |m| m.manifest_version),
            remote_only: manifest.as_ref().is_some_and(|m| m.is_remote_only()),
            node_schemas: {
                use flwrs_plugin::package::manifest::SchemaSource;
                let from_args =
                    |s: Option<&SchemaSource>| matches!(s, Some(SchemaSource::FromLaunchArgs(_)));
                NodeSchemaSources {
                    input: manifest
                        .as_ref()
                        .is_some_and(|m| from_args(m.payload_schemas.input.as_ref())),
                    output: manifest
                        .as_ref()
                        .is_some_and(|m| from_args(m.payload_schemas.output.as_ref())),
                }
            },
            installed,
            platforms: manifest.as_ref().and_then(|m| m.platforms.clone()),
            launch_args_style: manifest
                .as_ref()
                .map(|m| serde_json::to_value(m.launch_args_style).ok())
                .and_then(|v| v.and_then(|v| v.as_str().map(str::to_string)))
                .unwrap_or_else(|| "flags".into()),
            has_launch_args_schema: plugin.launch_args_schema.is_some(),
            in_schema: json(&plugin.in_schema),
            out_schema: json(&plugin.out_schema),
            id: plugin.id,
            name: plugin.name,
            version: plugin.version,
            plugin_type: plugin.plugin_type,
            description: plugin.description,
            archive_sha256: plugin.archive_sha256,
            create_time: plugin.create_time.timestamp_millis(),
            update_time: plugin.update_time.timestamp_millis(),
        }
    }
}

/// A target of a multi-target package (manifest `targets[]`).
#[derive(Serialize, ToSchema)]
pub(crate) struct TargetInfo {
    pub key: String,
    /// Its folder in the package.
    pub dir: String,
    /// What a machine needs to run it (the manifest's `requires`).
    #[schema(value_type = Object)]
    pub requires: serde_json::Value,
    /// Its own executable and configurator, relative to `dir`, where they
    /// differ from the manifest's.
    pub executable: Option<String>,
    pub configurator: Option<String>,
    /// What this server lacks for it; empty: it could run it.
    pub unmet: Vec<String>,
}

/// Whether this server runs a plugin's programs.
#[derive(Serialize, ToSchema)]
pub(crate) struct RunsHere {
    /// Its nodes can run here as local nodes.
    pub runs: bool,
    /// The target it runs (the first whose requirements this server meets);
    /// absent for packages without targets.
    pub target: Option<String>,
    /// Why it doesn't run here.
    pub problem: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct NodeSchemaSources {
    #[serde(rename = "in")]
    pub input: bool,
    #[serde(rename = "out")]
    pub output: bool,
}

/// Whether this server takes plugin changes, and what they need.
#[derive(Serialize, ToSchema)]
pub(crate) struct PluginSettings {
    /// `[plugins] allow_upload`: uploads, upgrades and deletes are on.
    pub allow_upload: bool,
    /// `[plugins] admin_token` is set: changes need `X-Flwrs-Admin-Token`.
    /// Without one, only loopback clients may change plugins.
    pub admin_token_required: bool,
    /// The largest package upload (bytes).
    pub max_upload_bytes: u64,
    /// This server's platform in manifest notation (`macos-aarch64`), for
    /// editors honouring `x-flwrs-platforms`.
    pub platform: String,
}

#[utoipa::path(
    get,
    path = "/settings",
    operation_id = "plugin-settings",
    summary = "Whether this server takes plugin uploads, and what they need",
    responses((status = 200, description = "The settings", body = PluginSettings))
)]
async fn plugin_settings(State(service): State<Svc>) -> Json<PluginSettings> {
    let c = service.config();
    Json(PluginSettings {
        allow_upload: c.allow_upload,
        admin_token_required: c.admin_token.is_some(),
        max_upload_bytes: c.max_upload_bytes,
        platform: super::manifest::current_platform(),
    })
}

/// The manifest's `ui` block. The icon and the docs are served by
/// `GET …/by-id/{id}/ui/icon` and `…/ui/docs`.
#[derive(Serialize, ToSchema)]
pub(crate) struct PluginUi {
    /// Whether the package has an icon (SVG or PNG).
    pub icon: bool,
    /// Tags for grouping and filtering.
    pub categories: Vec<String>,
    /// `#RRGGBB`.
    pub color: Option<String>,
    /// Whether the package has docs (Markdown).
    pub docs: bool,
}

/// Which of the manifest's `ui` files.
#[derive(Clone, Copy, Debug, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UiFile {
    Icon,
    Docs,
}

/// Largest `ui` file served (they're read whole).
const MAX_UI_FILE_BYTES: u64 = 4 * 1024 * 1024;

#[utoipa::path(
    get,
    path = "/by-id/{id}/ui/{file}",
    operation_id = "get-plugin-ui-file",
    summary = "Get a plugin's icon or docs",
    description = "Only the files the manifest's `ui` names: `icon` (image/svg+xml or image/png) and `docs` (text/markdown). They come from the uploaded package, so they're served sandboxed (a `Content-Security-Policy` that runs nothing): show the icon with an `<img>`, and sanitize the docs before rendering them. `ETag` = the package's hash.",
    params(
        ("id" = String, Path, description = "Plugin id"),
        ("file" = UiFile, Path, description = "icon or docs"),
    ),
    responses(
        (status = 200, description = "The file", content_type = "application/octet-stream", body = Vec<u8>),
        (status = 304, description = "Not modified (If-None-Match)"),
        (status = 404, description = "Plugin not found, or it has no such file", body = ErrorBody),
    )
)]
async fn get_ui_file(
    State(service): State<Svc>,
    Path((id, file)): Path<(String, UiFile)>,
    headers: HeaderMap,
) -> Result<axum::response::Response, ApiError> {
    use axum::http::header;
    use axum::response::IntoResponse;

    let plugin = service.get(&id).await?;
    let not_found = || api_error(StatusCode::NOT_FOUND, "plugin has no such file", vec![]);
    let ui = plugin
        .parsed_manifest()
        .and_then(|m| m.ui)
        .ok_or_else(not_found)?;
    let relative = match file {
        UiFile::Icon => ui.icon,
        UiFile::Docs => ui.docs,
    }
    .ok_or_else(not_found)?;
    let content_type = match file {
        UiFile::Docs => "text/markdown; charset=utf-8",
        UiFile::Icon if relative.to_ascii_lowercase().ends_with(".png") => "image/png",
        UiFile::Icon => "image/svg+xml",
    };
    let etag = format!("\"{}\"", plugin.archive_sha256);
    let common = [
        (header::CACHE_CONTROL, "no-cache"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        // Package content: nothing in it may run, even opened directly.
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; style-src 'unsafe-inline'; sandbox",
        ),
    ];
    let matches = headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.split(',').any(|t| t.trim() == etag || t.trim() == "*"));
    if matches {
        return Ok((StatusCode::NOT_MODIFIED, [(header::ETAG, etag)], common).into_response());
    }
    let _pin = fetch_package(&plugin).await?;
    // The manifest's paths were checked at install (relative, no `..`).
    let path = plugin.dir().join(&relative);
    let size = tokio::fs::metadata(&path)
        .await
        .map_err(|_| not_found())?
        .len();
    if size > MAX_UI_FILE_BYTES {
        return Err(api_error(
            StatusCode::NOT_FOUND,
            "plugin's file is too large to serve",
            vec![format!(
                "{relative}: {size} bytes, at most {MAX_UI_FILE_BYTES}"
            )],
        ));
    }
    let bytes = tokio::fs::read(&path).await.map_err(|_| not_found())?;
    Ok((
        [
            (header::CONTENT_TYPE, content_type.to_string()),
            (header::ETAG, etag),
        ],
        common,
        bytes,
    )
        .into_response())
}

/// The package files the launch-args schema names with `pick` (given each
/// schema object): `x-flwrs-code` `definitions`, or `x-flwrs-template`.
fn files_named(
    schema: &serde_json::Value,
    pick: fn(&serde_json::Map<String, serde_json::Value>) -> Option<&str>,
    out: &mut Vec<String>,
) {
    match schema {
        serde_json::Value::Object(map) => {
            if let Some(path) = pick(map) {
                out.push(path.to_string());
            }
            map.values().for_each(|v| files_named(v, pick, out));
        }
        serde_json::Value::Array(list) => list.iter().for_each(|v| files_named(v, pick, out)),
        _ => {}
    }
}

/// `x-flwrs-code` `definitions` (LuaCATS files for code editors).
fn definitions_of(map: &serde_json::Map<String, serde_json::Value>) -> Option<&str> {
    map.get("x-flwrs-code")?.get("definitions")?.as_str()
}

/// `x-flwrs-template` (text an editor fills an empty field with).
fn template_of(map: &serde_json::Map<String, serde_json::Value>) -> Option<&str> {
    map.get("x-flwrs-template")?.as_str()
}

#[utoipa::path(
    get,
    path = "/by-id/{id}/definitions/{path}",
    operation_id = "get-plugin-code-definitions",
    summary = "Get a code field's definitions file",
    description = "A LuaCATS (`---@meta`) file the launch-args schema names in an `x-flwrs-code` `definitions`: the globals and types a code field's editor completes. Only such files; served as `text/plain`, sandboxed, `ETag` = the package's hash.",
    params(
        ("id" = String, Path, description = "Plugin id"),
        ("path" = String, Path, description = "The file's path in the package, as the schema names it"),
    ),
    responses(
        (status = 200, description = "The file", content_type = "text/plain", body = String),
        (status = 404, description = "No such plugin, or the schema names no such file", body = ErrorBody),
    )
)]
async fn get_definitions(
    State(service): State<Svc>,
    Path((id, path)): Path<(String, String)>,
) -> Result<axum::response::Response, ApiError> {
    schema_file(service, &id, &path, definitions_of).await
}

/// `x-flwrs-graph` `catalog` (the node types of a graph setting's editor).
fn graph_catalog_of(map: &serde_json::Map<String, serde_json::Value>) -> Option<&str> {
    map.get("x-flwrs-graph")?.get("catalog")?.as_str()
}

#[utoipa::path(
    get,
    path = "/by-id/{id}/graph-catalogs/{path}",
    operation_id = "get-plugin-graph-catalog",
    summary = "Get a graph setting's catalog",
    description = "A JSON file the launch-args schema names in an `x-flwrs-graph`: the node types, ports and connection rules of a graph editor. Only such files; served as `text/plain`, sandboxed, `ETag` = the package's hash.",
    params(
        ("id" = String, Path, description = "Plugin id"),
        ("path" = String, Path, description = "The file's path in the package"),
    ),
    responses(
        (status = 200, description = "The catalog", content_type = "text/plain", body = String),
        (status = 304, description = "Not modified (If-None-Match)"),
        (status = 404, description = "Plugin not found, or the schema names no such file", body = ErrorBody),
    )
)]
async fn get_graph_catalog(
    State(service): State<Svc>,
    Path((id, path)): Path<(String, String)>,
) -> Result<axum::response::Response, ApiError> {
    schema_file(service, &id, &path, graph_catalog_of).await
}

#[utoipa::path(
    get,
    path = "/by-id/{id}/templates/{path}",
    operation_id = "get-plugin-template",
    summary = "Get a field's template",
    description = "A text file the launch-args schema names in an `x-flwrs-template`: what an editor fills the field with while it's empty. Only such files; served as `text/plain`, sandboxed, `ETag` = the package's hash.",
    params(
        ("id" = String, Path, description = "Plugin id"),
        ("path" = String, Path, description = "The file's path in the package, as the schema names it"),
    ),
    responses(
        (status = 200, description = "The file", content_type = "text/plain", body = String),
        (status = 404, description = "No such plugin, or the schema names no such file", body = ErrorBody),
    )
)]
async fn get_template(
    State(service): State<Svc>,
    Path((id, path)): Path<(String, String)>,
) -> Result<axum::response::Response, ApiError> {
    schema_file(service, &id, &path, template_of).await
}

/// A package file the plugin's launch-args schema names (`pick`), as text.
async fn schema_file(
    service: Svc,
    id: &str,
    path: &str,
    pick: fn(&serde_json::Map<String, serde_json::Value>) -> Option<&str>,
) -> Result<axum::response::Response, ApiError> {
    use axum::http::header;
    use axum::response::IntoResponse;

    let plugin = service.get(id).await?;
    let not_found = || {
        api_error(
            StatusCode::NOT_FOUND,
            "the plugin names no such file",
            vec![],
        )
    };
    let schema: serde_json::Value = plugin
        .launch_args_schema
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .ok_or_else(not_found)?;
    let mut named = vec![];
    files_named(&schema, pick, &mut named);
    if !named.iter().any(|n| n == path) {
        return Err(not_found());
    }
    let _pin = fetch_package(&plugin).await?;
    // The schema's paths were checked at install (relative, no `..`).
    let file = plugin.dir().join(path);
    let size = tokio::fs::metadata(&file)
        .await
        .map_err(|_| not_found())?
        .len();
    if size > MAX_UI_FILE_BYTES {
        return Err(not_found());
    }
    let bytes = tokio::fs::read(&file).await.map_err(|_| not_found())?;
    Ok((
        [
            (
                header::CONTENT_TYPE,
                "text/plain; charset=utf-8".to_string(),
            ),
            (header::ETAG, format!("\"{}\"", plugin.archive_sha256)),
            (header::CACHE_CONTROL, "no-cache".to_string()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; sandbox".to_string(),
            ),
        ],
        bytes,
    )
        .into_response())
}

#[derive(serde::Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct NodeSchemasRequest {
    /// A node's launch args (as being edited; secrets may be left out).
    #[serde(default)]
    #[schema(value_type = Option<Object>)]
    pub launch_args: serde_json::Value,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct NodeSchemasResponse {
    /// The `in` payload schema a node with these launch args has; `null` =
    /// none (a source) or not given yet.
    #[serde(rename = "in")]
    pub input: Option<Vec<crate::modules::scene::service::mapping_test::SchemaField>>,
    #[serde(rename = "out")]
    pub output: Option<Vec<crate::modules::scene::service::mapping_test::SchemaField>>,
}

#[utoipa::path(
    post,
    path = "/by-id/{id}/node-schemas",
    operation_id = "get-plugin-node-schemas",
    summary = "The payload schemas a node of this plugin would have",
    description = "For launch args as a node's settings form holds them: the plugin's schemas, or the node's own (`payload_schemas.from_launch_args`). For editors (e.g. typing `payload` in a code field). A schema that's missing or malformed in the args is `null`.",
    params(("id" = String, Path, description = "Plugin id")),
    request_body(content = NodeSchemasRequest, content_type = "application/json"),
    responses(
        (status = 200, description = "The schemas", body = NodeSchemasResponse),
        (status = 404, description = "No such plugin", body = ErrorBody),
    )
)]
async fn node_schemas(
    State(service): State<Svc>,
    Path(id): Path<String>,
    Json(req): Json<NodeSchemasRequest>,
) -> Result<Json<NodeSchemasResponse>, ApiError> {
    use super::node_rules::{NodeRules, Side};
    use crate::modules::scene::service::mapping_test::SchemaField;
    let plugin = service.get(&id).await?;
    let rules = NodeRules::of(&plugin)
        .map_err(|e| api_error(StatusCode::INTERNAL_SERVER_ERROR, e, vec![]))?;
    let args = if req.launch_args.is_null() {
        serde_json::json!({})
    } else {
        req.launch_args
    };
    let side = |side| {
        rules
            .node_schema(side, &args)
            .ok()
            .flatten()
            .map(|s| SchemaField::list(&s))
    };
    Ok(Json(NodeSchemasResponse {
        input: side(Side::In),
        output: side(Side::Out),
    }))
}

/// Error response with a list of details (e.g. every problem in a package).
#[derive(Serialize, ToSchema)]
pub(crate) struct ErrorBody {
    pub error: String,
    pub details: Vec<String>,
}

type ApiError = (StatusCode, Json<ErrorBody>);

fn api_error(status: StatusCode, error: impl Into<String>, details: Vec<String>) -> ApiError {
    (
        status,
        Json(ErrorBody {
            error: error.into(),
            details,
        }),
    )
}

impl From<ServiceError> for ApiError {
    fn from(e: ServiceError) -> Self {
        let message = e.to_string();
        match e {
            ServiceError::NotFound => api_error(StatusCode::NOT_FOUND, message, vec![]),
            ServiceError::AlreadyExists(id) => api_error(
                StatusCode::CONFLICT,
                message,
                vec![format!("use PUT /api/plugins/by-id/{id} to upgrade it")],
            ),
            ServiceError::InvalidPackage(details) => {
                api_error(StatusCode::UNPROCESSABLE_ENTITY, message, details)
            }
            ServiceError::InUse(nodes) => api_error(StatusCode::CONFLICT, message, nodes),
            ServiceError::Changed(_) => api_error(StatusCode::CONFLICT, message, vec![]),
            ServiceError::BuiltIn(_) => api_error(
                StatusCode::CONFLICT,
                message,
                vec!["built-in node types can't be upgraded or deleted".into()],
            ),
            ServiceError::IncompatibleNodes(problems) => {
                api_error(StatusCode::CONFLICT, message, problems)
            }
            ServiceError::Io(_) | ServiceError::Store(_) | ServiceError::Internal(_) => {
                log::error!("Plugins API: {message}");
                api_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal server error",
                    vec![],
                )
            }
        }
    }
}

/// The header carrying `[plugins] admin_token`. Not `Authorization`: that
/// one carries the API's own credentials (`[http.auth]`), and plugin changes
/// need both.
pub(crate) const ADMIN_TOKEN_HEADER: &str = "x-flwrs-admin-token";

/// Mutating endpoints run uploaded code eventually, so they're gated on top
/// of the API's auth: `[plugins] allow_upload` must be on, and the caller must
/// present the admin token (`X-Flwrs-Admin-Token`, if one is configured) or
/// connect from a loopback address.
fn authorize(service: Svc, headers: &HeaderMap, peer: SocketAddr) -> Result<(), ApiError> {
    if !service.config().allow_upload {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "plugin changes are disabled",
            vec!["set [plugins] allow_upload = true in the server config".into()],
        ));
    }
    authorize_admin(service, headers, peer)
}

/// Remote plugin definitions run nothing on this server, so they don't need
/// `allow_upload`: only the admin token (or a loopback client).
fn authorize_admin(service: Svc, headers: &HeaderMap, peer: SocketAddr) -> Result<(), ApiError> {
    check_admin(service.config(), headers, peer)
}

/// The admin token (`[plugins] admin_token`), or a loopback client without
/// one: the gate of everything that makes this server run new code.
pub(crate) fn check_admin(
    config: &crate::modules::plugin::config::PluginsConfig,
    headers: &HeaderMap,
    peer: SocketAddr,
) -> Result<(), ApiError> {
    match &config.admin_token {
        Some(token) => {
            let presented = headers
                .get(ADMIN_TOKEN_HEADER)
                .and_then(|v| v.to_str().ok())
                .map(str::trim);
            if presented.is_some_and(|p| constant_time_eq(p.as_bytes(), token.as_bytes())) {
                Ok(())
            } else {
                Err(api_error(
                    StatusCode::UNAUTHORIZED,
                    "missing or wrong admin token",
                    vec!["send `X-Flwrs-Admin-Token: <[plugins] admin_token>`".into()],
                ))
            }
        }
        None if peer.ip().is_loopback() => Ok(()),
        None => Err(api_error(
            StatusCode::FORBIDDEN,
            "plugin changes are only allowed from loopback without an admin token",
            vec!["set [plugins] admin_token (or FLWRS_ADMIN_TOKEN) to allow remote clients".into()],
        )),
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Removes a saved upload if the handler returns early.
struct SavedUpload(PathBuf);

impl Drop for SavedUpload {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Streams the `file` field of a multipart upload to a staging file.
async fn save_upload(service: Svc, mut multipart: Multipart) -> Result<SavedUpload, ApiError> {
    let bad =
        |e: axum::extract::multipart::MultipartError| api_error(e.status(), e.body_text(), vec![]);
    while let Some(mut field) = multipart.next_field().await.map_err(bad)? {
        if field.name() != Some("file") {
            continue;
        }
        let saved = SavedUpload(service.new_upload_path());
        let mut out = tokio::fs::File::create(&saved.0)
            .await
            .map_err(|e| ApiError::from(ServiceError::Io(e)))?;
        while let Some(chunk) = field.chunk().await.map_err(bad)? {
            out.write_all(&chunk)
                .await
                .map_err(|e| ApiError::from(ServiceError::Io(e)))?;
        }
        out.flush()
            .await
            .map_err(|e| ApiError::from(ServiceError::Io(e)))?;
        return Ok(saved);
    }
    Err(api_error(
        StatusCode::BAD_REQUEST,
        "missing multipart field 'file' with the plugin ZIP",
        vec![],
    ))
}

/// Multipart form for uploads.
#[derive(ToSchema)]
#[allow(dead_code)] // documentation only
pub(crate) struct PluginUpload {
    /// The plugin package (ZIP with manifest.json at its root).
    #[schema(value_type = String, format = Binary)]
    file: Vec<u8>,
}

/// A page of the plugins.
#[derive(Serialize, ToSchema)]
pub(crate) struct PluginPage {
    pub plugins: Vec<PluginInfo>,
    #[serde(flatten)]
    pub page: crate::modules::paging::PageOf,
}

/// `GET /api/plugins`'s parameters: a page, or the plugins named. (Its
/// own fields: urlencoded queries don't parse numbers in flattened ones.)
#[derive(Deserialize, Debug, Default)]
pub(crate) struct ListParams {
    pub offset: Option<i64>,
    pub limit: Option<i64>,
    pub q: Option<String>,
    /// Comma-separated plugin ids (at most 200): those plugins (the ones
    /// there are), in that order, instead of a page.
    pub ids: Option<String>,
}

#[utoipa::path(
    get,
    path = "",
    operation_id = "list-plugins",
    summary = "List registered plugins, a page at a time",
    description = "By id, the built-in node types first; `q` searches the id, the name and the type. With `ids`: the plugins named (a canvas' node types), `total` = how many were found.",
    params(crate::modules::paging::PageParams, ("ids" = Option<String>, Query, description = "Comma-separated plugin ids: those plugins instead of a page")),
    responses((status = 200, description = "A page of the registered plugins", body = PluginPage))
)]
async fn list_plugins(
    State(service): State<Svc>,
    axum::extract::Query(params): axum::extract::Query<ListParams>,
) -> Result<Json<PluginPage>, ApiError> {
    let query = crate::modules::paging::PageParams {
        offset: params.offset,
        limit: params.limit,
        q: params.q.clone(),
    }
    .query();
    let (plugins, total) = match &params.ids {
        Some(ids) => {
            let mut found = vec![];
            for id in ids
                .split(',')
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .take(crate::modules::paging::MAX_LIMIT as usize)
            {
                match service.get(id).await {
                    Ok(plugin) => found.push(plugin),
                    Err(ServiceError::NotFound) => {}
                    Err(e) => return Err(e.into()),
                }
            }
            let total = found.len() as u64;
            (found, total)
        }
        None => service.page(&query).await?,
    };
    let page = match &params.ids {
        Some(_) => crate::modules::paging::PageOf {
            total,
            offset: 0,
            limit: total as i64,
        },
        None => crate::modules::paging::PageOf::new(&query, total),
    };
    Ok(Json(PluginPage {
        plugins: plugins
            .into_iter()
            .map(|p| PluginInfo::new(p, service))
            .collect(),
        page,
    }))
}

#[utoipa::path(
    get,
    path = "/by-id/{id}",
    operation_id = "get-plugin",
    summary = "Get a registered plugin",
    params(("id" = String, Path, description = "Plugin id")),
    responses(
        (status = 200, description = "Plugin", body = PluginInfo),
        (status = 404, description = "Not found", body = ErrorBody),
    )
)]
async fn get_plugin(
    State(service): State<Svc>,
    Path(id): Path<String>,
) -> Result<Json<PluginInfo>, ApiError> {
    Ok(Json(PluginInfo::new(service.get(&id).await?, service)))
}

#[utoipa::path(
    get,
    path = "/by-id/{id}/launch-args-schema",
    operation_id = "get-plugin-launch-args-schema",
    summary = "Get the JSON Schema of a plugin's launch_args",
    params(("id" = String, Path, description = "Plugin id")),
    responses(
        (status = 200, description = "JSON Schema", body = Object),
        (status = 404, description = "Plugin not found, or it has no launch_args schema", body = ErrorBody),
    )
)]
async fn get_launch_args_schema(
    State(service): State<Svc>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let plugin = service.get(&id).await?;
    let schema = plugin
        .launch_args_schema
        .and_then(|s| serde_json::from_str(&s).ok())
        .ok_or_else(|| {
            api_error(
                StatusCode::NOT_FOUND,
                "plugin has no launch_args schema",
                vec![],
            )
        })?;
    Ok(Json(schema))
}

#[utoipa::path(
    post,
    path = "",
    operation_id = "upload-plugin",
    summary = "Upload and register a plugin package",
    description = "Requires `[plugins] allow_upload = true` (also for a remote plugin definition's ZIP; `POST /api/plugins/remote` takes one as JSON without it), and the admin token (`X-Flwrs-Admin-Token`, if configured) or a loopback client, on top of the API's own auth.",
    request_body(content = PluginUpload, content_type = "multipart/form-data"),
    responses(
        (status = 201, description = "Registered", body = PluginInfo),
        (status = 400, description = "Bad request", body = ErrorBody),
        (status = 401, description = "Missing or wrong admin token", body = ErrorBody),
        (status = 403, description = "Uploads disabled, or non-loopback client without a token", body = ErrorBody),
        (status = 409, description = "Plugin id already registered", body = ErrorBody),
        (status = 413, description = "Upload too large"),
        (status = 422, description = "Invalid package; details list every problem", body = ErrorBody),
    )
)]
async fn upload_plugin(
    State(service): State<Svc>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    multipart: Multipart,
) -> Result<(StatusCode, Json<PluginInfo>), ApiError> {
    authorize(service, &headers, peer)?;
    let upload = save_upload(service, multipart).await?;
    let plugin = service.install(&upload.0).await?;
    Ok((StatusCode::CREATED, Json(PluginInfo::new(plugin, service))))
}

#[utoipa::path(
    put,
    path = "/by-id/{id}",
    operation_id = "upgrade-plugin",
    summary = "Upgrade a plugin with a new package",
    description = "The package must have the same id and type. Rejected if any scene node's launch_args would become invalid.",
    params(("id" = String, Path, description = "Plugin id")),
    request_body(content = PluginUpload, content_type = "multipart/form-data"),
    responses(
        (status = 200, description = "Upgraded", body = PluginInfo),
        (status = 401, description = "Missing or wrong admin token", body = ErrorBody),
        (status = 403, description = "Changes disabled, or non-loopback client without a token", body = ErrorBody),
        (status = 404, description = "Not found", body = ErrorBody),
        (status = 409, description = "Scene nodes would become invalid; details list them", body = ErrorBody),
        (status = 413, description = "Upload too large"),
        (status = 422, description = "Invalid package", body = ErrorBody),
    )
)]
async fn upgrade_plugin(
    State(service): State<Svc>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(id): Path<String>,
    headers: HeaderMap,
    multipart: Multipart,
) -> Result<Json<PluginInfo>, ApiError> {
    authorize(service, &headers, peer)?;
    let upload = save_upload(service, multipart).await?;
    let plugin = service.upgrade(&id, &upload.0).await?;
    Ok(Json(PluginInfo::new(plugin, service)))
}

#[utoipa::path(
    delete,
    path = "/by-id/{id}",
    operation_id = "delete-plugin",
    summary = "Deregister a plugin and remove its files",
    params(("id" = String, Path, description = "Plugin id")),
    responses(
        (status = 204, description = "Removed"),
        (status = 401, description = "Missing or wrong admin token", body = ErrorBody),
        (status = 403, description = "Changes disabled, or non-loopback client without a token", body = ErrorBody),
        (status = 404, description = "Not found", body = ErrorBody),
        (status = 409, description = "Used by scene nodes; details list them", body = ErrorBody),
    )
)]
async fn delete_plugin(
    State(service): State<Svc>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    // A remote plugin definition goes without `allow_upload`, as it came.
    let definition = service
        .get(&id)
        .await?
        .parsed_manifest()
        .is_some_and(|m| m.is_remote_only());
    if definition {
        authorize_admin(service, &headers, peer)?;
    } else {
        authorize(service, &headers, peer)?;
    }
    service.delete(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    post,
    path = "/remote",
    operation_id = "register-remote-plugin",
    summary = "Register a remote plugin definition from JSON",
    description = "A plugin that runs elsewhere, described by a manifest with `\"launch\": \"remote\"` and the files it references (no ZIP; see `docs/plugin-spec.md` §4.2). Checked and stored like a package. Nothing in it runs here, so it needs the admin token (`X-Flwrs-Admin-Token`, if configured) or a loopback client, but not `[plugins] allow_upload`.",
    request_body = Definition,
    responses(
        (status = 201, description = "Registered", body = PluginInfo),
        (status = 401, description = "Missing or wrong admin token", body = ErrorBody),
        (status = 403, description = "Non-loopback client without a token", body = ErrorBody),
        (status = 409, description = "Plugin id already registered", body = ErrorBody),
        (status = 413, description = "Too large"),
        (status = 422, description = "Invalid definition; details list every problem", body = ErrorBody),
    )
)]
async fn register_definition(
    State(service): State<Svc>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(definition): Json<Definition>,
) -> Result<(StatusCode, Json<PluginInfo>), ApiError> {
    authorize_admin(service, &headers, peer)?;
    let plugin = service.register_definition(&definition).await?;
    Ok((StatusCode::CREATED, Json(PluginInfo::new(plugin, service))))
}

#[utoipa::path(
    get,
    path = "/by-id/{id}/definition",
    operation_id = "get-remote-plugin-definition",
    summary = "A remote plugin definition's manifest and files",
    params(("id" = String, Path, description = "Plugin id")),
    responses(
        (status = 200, description = "The definition", body = Definition),
        (status = 404, description = "No such plugin, or a package that runs here", body = ErrorBody),
    )
)]
async fn get_definition(
    State(service): State<Svc>,
    Path(id): Path<String>,
) -> Result<Json<Definition>, ApiError> {
    Ok(Json(service.definition(&id).await?))
}

#[utoipa::path(
    get,
    path = "/by-id/{id}/export",
    operation_id = "export-remote-plugin",
    summary = "A remote plugin definition as a package ZIP",
    description = "The definition packed as a package (`<id>-<version>.zip`), to pass along: any server takes it as an upload (`POST /api/plugins`). Packages that run here aren't exported: their file is the one that was uploaded.",
    params(("id" = String, Path, description = "Plugin id")),
    responses(
        (status = 200, description = "The package", content_type = "application/zip"),
        (status = 404, description = "No such plugin, or a package that runs here", body = ErrorBody),
    )
)]
async fn export_definition(
    State(service): State<Svc>,
    Path(id): Path<String>,
) -> Result<axum::response::Response, ApiError> {
    use axum::http::header;
    use axum::response::IntoResponse;
    let (name, bytes) = service.export_definition(&id).await?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/zip".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
            (header::CACHE_CONTROL, "no-store".to_string()),
        ],
        bytes,
    )
        .into_response())
}

#[utoipa::path(
    put,
    path = "/by-id/{id}/definition",
    operation_id = "replace-remote-plugin-definition",
    summary = "Replace a remote plugin definition",
    description = "Same id and type; a new version or the same one again. Refused if a node would no longer fit (details list them).",
    params(("id" = String, Path, description = "Plugin id")),
    request_body = Definition,
    responses(
        (status = 200, description = "Replaced", body = PluginInfo),
        (status = 401, description = "Missing or wrong admin token", body = ErrorBody),
        (status = 403, description = "Non-loopback client without a token", body = ErrorBody),
        (status = 404, description = "Not found", body = ErrorBody),
        (status = 409, description = "Scene nodes would become invalid; details list them", body = ErrorBody),
        (status = 413, description = "Too large"),
        (status = 422, description = "Invalid definition, or a package that runs here", body = ErrorBody),
    )
)]
async fn replace_definition(
    State(service): State<Svc>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(definition): Json<Definition>,
) -> Result<Json<PluginInfo>, ApiError> {
    authorize_admin(service, &headers, peer)?;
    let plugin = service.replace_definition(&id, &definition).await?;
    Ok(Json(PluginInfo::new(plugin, service)))
}

#[derive(OpenApi)]
#[openapi(
    info(title = "Plugins", description = "Plugin registry API"),
    paths(
        list_plugins,
        get_plugin,
        get_launch_args_schema,
        plugin_settings,
        get_ui_file,
        get_definitions,
        get_template,
        get_graph_catalog,
        node_schemas,
        upload_plugin,
        upgrade_plugin,
        delete_plugin,
        register_definition,
        get_definition,
        replace_definition,
        export_definition
    ),
    components(schemas(
        PluginInfo,
        PluginPage,
        crate::modules::paging::PageOf,
        PluginUi,
        NodeSchemaSources,
        TargetInfo,
        RunsHere,
        PluginSettings,
        UiFile,
        NodeSchemasRequest,
        NodeSchemasResponse,
        ErrorBody,
        PluginUpload,
        Definition,
        DefinitionFile
    ))
)]
pub(crate) struct Api;

impl Api {
    pub(crate) fn build_router(service: Svc) -> Router {
        let limit = usize::try_from(service.config().max_upload_bytes).unwrap_or(usize::MAX);
        Router::new()
            .route("/plugins", get(list_plugins).post(upload_plugin))
            .route(
                "/plugins/by-id/{id}",
                get(get_plugin).put(upgrade_plugin).delete(delete_plugin),
            )
            .route(
                "/plugins/by-id/{id}/launch-args-schema",
                get(get_launch_args_schema),
            )
            .route("/plugins/settings", get(plugin_settings))
            .route("/plugins/by-id/{id}/ui/{file}", get(get_ui_file))
            .route(
                "/plugins/by-id/{id}/definitions/{*path}",
                get(get_definitions),
            )
            .route("/plugins/by-id/{id}/templates/{*path}", get(get_template))
            .route(
                "/plugins/by-id/{id}/graph-catalogs/{*path}",
                get(get_graph_catalog),
            )
            .route(
                "/plugins/by-id/{id}/node-schemas",
                axum::routing::post(node_schemas),
            )
            .layer(DefaultBodyLimit::max(limit))
            .merge(
                Router::new()
                    .route("/plugins/remote", axum::routing::post(register_definition))
                    .route(
                        "/plugins/by-id/{id}/definition",
                        get(get_definition).put(replace_definition),
                    )
                    .route("/plugins/by-id/{id}/export", get(export_definition))
                    .layer(DefaultBodyLimit::max(MAX_BODY_BYTES)),
            )
            .with_state(service)
    }
}

/// The plugin's package here, from a cluster's shared store if need be.
async fn fetch_package(
    plugin: &super::service::Plugin,
) -> Result<crate::modules::shared_packages::Pin, ApiError> {
    crate::modules::shared_packages::ensure_plugin(
        plugin,
        crate::modules::shared_packages::Scope::Run,
    )
    .await
    .map_err(|e| {
        api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "couldn't fetch the plugin's package from the shared store",
            vec![e],
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::plugin::package::tests::valid_package;
    use crate::modules::plugin::service::tests::{Fixture, fixture};
    use axum::body::Body;
    use axum::extract::connect_info::MockConnectInfo;
    use axum::http::{Request, header};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    const BOUNDARY: &str = "flwrs-test-boundary";

    fn multipart_body(zip: &[u8]) -> Vec<u8> {
        let mut body = format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"p.zip\"\r\n\
             Content-Type: application/zip\r\n\r\n"
        )
        .into_bytes();
        body.extend_from_slice(zip);
        body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
        body
    }

    fn package_bytes(f: &Fixture, id: &str, version: &str) -> Vec<u8> {
        let path = f.dir.path().join(format!("{id}-{version}.zip"));
        valid_package(&path, id, version);
        std::fs::read(path).unwrap()
    }

    async fn call(
        f: &Fixture,
        peer: &str,
        request: Request<Body>,
    ) -> (StatusCode, serde_json::Value) {
        let addr: SocketAddr = peer.parse().unwrap();
        let app = Api::build_router(f.service).layer(MockConnectInfo(addr));
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    fn upload_request(
        method: &str,
        uri: &str,
        body: Vec<u8>,
        token: Option<&str>,
    ) -> Request<Body> {
        let mut builder = Request::builder().method(method).uri(uri).header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={BOUNDARY}"),
        );
        if let Some(t) = token {
            builder = builder.header(ADMIN_TOKEN_HEADER, t);
        }
        builder.body(Body::from(body)).unwrap()
    }

    const LOCAL: &str = "127.0.0.1:5000";
    const REMOTE: &str = "203.0.113.7:5000";

    #[tokio::test]
    async fn serves_the_manifests_ui_files_sandboxed() {
        use crate::modules::plugin::package::tests::{IN_SCHEMA, Item, PLATFORM, build_zip};
        let f = fixture(|_| {}).await;
        let path = f.service.new_upload_path();
        let manifest = format!(
            r##"{{"manifest_version": 2, "id": "with-ui", "name": "UI", "version": "1.0.0",
                "type": "SINK", "executable": "bin/run", "platforms": ["{PLATFORM}"],
                "payload_schemas": {{"in": "schema/in.json"}},
                "ui": {{"icon": "ui/icon.svg", "categories": ["Web"], "color": "#336699", "docs": "README.md"}}}}"##
        );
        build_zip(
            &path,
            &[
                Item::File("manifest.json", manifest.as_bytes()),
                Item::File("bin/run", b"#!/bin/sh\n"),
                Item::File("schema/in.json", IN_SCHEMA.as_bytes()),
                Item::File("ui/icon.svg", b"<svg xmlns='http://www.w3.org/2000/svg'/>"),
                Item::File("README.md", b"# Hello"),
            ],
        );
        f.service.install(&path).await.unwrap();

        let get = |uri: &str| Request::get(uri).body(Body::empty()).unwrap();
        let (status, info) = call(&f, LOCAL, get("/plugins/by-id/with-ui")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            info["ui"],
            serde_json::json!({"icon": true, "categories": ["Web"], "color": "#336699", "docs": true})
        );

        let app = Api::build_router(f.service);
        let icon = app
            .clone()
            .oneshot(get("/plugins/by-id/with-ui/ui/icon"))
            .await
            .unwrap();
        assert_eq!(icon.status(), StatusCode::OK);
        assert_eq!(icon.headers()[header::CONTENT_TYPE], "image/svg+xml");
        assert!(
            icon.headers()[header::CONTENT_SECURITY_POLICY]
                .to_str()
                .unwrap()
                .contains("sandbox")
        );
        assert_eq!(icon.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        let etag = icon.headers()[header::ETAG].clone();
        let docs = app
            .clone()
            .oneshot(get("/plugins/by-id/with-ui/ui/docs"))
            .await
            .unwrap();
        assert!(
            docs.headers()[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with("text/markdown")
        );
        assert_eq!(
            &docs.into_body().collect().await.unwrap().to_bytes()[..],
            b"# Hello"
        );
        let cached = app
            .clone()
            .oneshot(
                Request::get("/plugins/by-id/with-ui/ui/icon")
                    .header(header::IF_NONE_MATCH, etag)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);

        // Nothing but the two names; a plugin without a ui has none.
        let other = app
            .clone()
            .oneshot(get("/plugins/by-id/with-ui/ui/manifest"))
            .await
            .unwrap();
        assert_eq!(other.status(), StatusCode::BAD_REQUEST);
        f.service
            .install(&f.upload("plain", "1.0.0"))
            .await
            .unwrap();
        let none = app
            .oneshot(get("/plugins/by-id/plain/ui/icon"))
            .await
            .unwrap();
        assert_eq!(none.status(), StatusCode::NOT_FOUND);
        let (_, plain) = call(&f, LOCAL, get("/plugins/by-id/plain")).await;
        assert!(plain["ui"].is_null());
        assert_eq!(plain["configured_fields"], serde_json::json!([]));
        assert_eq!(info["manifest_version"], 2);
        assert_eq!(
            info["node_schemas"],
            serde_json::json!({"in": false, "out": false})
        );
        let (status, settings) = call(&f, LOCAL, get("/plugins/settings")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(settings["allow_upload"], false);
        assert_eq!(settings["admin_token_required"], false);
        assert_eq!(plain["takes_threads"], false);
    }

    #[tokio::test]
    async fn serves_code_definitions_and_node_schemas() {
        use crate::modules::plugin::package::tests::{IN_SCHEMA, Item, PLATFORM, build_zip};
        let f = fixture(|_| {}).await;
        let path = f.service.new_upload_path();
        let manifest = format!(
            r#"{{"manifest_version": 2, "id": "coder", "name": "Coder", "version": "1.0.0",
                "type": "SINK", "executable": "bin/run", "platforms": ["{PLATFORM}"],
                "launch_args_schema": "schema/launch.json", "payload_schemas": {{"in": "schema/in.json"}}}}"#
        );
        let launch = r#"{"type": "object", "properties": {"script": {"type": "string",
            "x-flwrs-launch": {"via": "file"},
            "x-flwrs-code": {"language": "lua", "params": ["payload"], "definitions": "types/api.d.lua"},
            "x-flwrs-template": "templates/script.lua"}}}"#;
        build_zip(
            &path,
            &[
                Item::File("manifest.json", manifest.as_bytes()),
                Item::File("bin/run", b"#!/bin/sh\n"),
                Item::File("schema/in.json", IN_SCHEMA.as_bytes()),
                Item::File("schema/launch.json", launch.as_bytes()),
                Item::File("types/api.d.lua", b"---@meta\nfunction hello() end\n"),
                Item::File("types/other.lua", b"secret"),
                Item::File("templates/script.lua", b"return payload\n"),
            ],
        );
        f.service.install(&path).await.unwrap();

        let app = Api::build_router(f.service);
        let get = |uri: &str| Request::get(uri).body(Body::empty()).unwrap();
        let defs = app
            .clone()
            .oneshot(get("/plugins/by-id/coder/definitions/types/api.d.lua"))
            .await
            .unwrap();
        assert_eq!(defs.status(), StatusCode::OK);
        assert!(
            defs.headers()[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with("text/plain")
        );
        assert!(
            std::str::from_utf8(&defs.into_body().collect().await.unwrap().to_bytes())
                .unwrap()
                .contains("hello")
        );
        // Only the files the schema names.
        let other = app
            .clone()
            .oneshot(get("/plugins/by-id/coder/definitions/types/other.lua"))
            .await
            .unwrap();
        assert_eq!(other.status(), StatusCode::NOT_FOUND);
        // Templates: the same, for the files `x-flwrs-template` names.
        let template = app
            .clone()
            .oneshot(get("/plugins/by-id/coder/templates/templates/script.lua"))
            .await
            .unwrap();
        assert_eq!(template.status(), StatusCode::OK);
        assert_eq!(
            &template.into_body().collect().await.unwrap().to_bytes()[..],
            b"return payload\n"
        );
        for uri in [
            "/plugins/by-id/coder/templates/types/api.d.lua",
            "/plugins/by-id/coder/definitions/templates/script.lua",
        ] {
            let crossed = app.clone().oneshot(get(uri)).await.unwrap();
            assert_eq!(crossed.status(), StatusCode::NOT_FOUND, "{uri}");
        }

        let schemas = app
            .oneshot(
                Request::post("/plugins/by-id/coder/node-schemas")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"launch_args": {}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(schemas.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&schemas.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(body["in"][0]["key"], "url");
        assert!(body["out"].is_null());
    }

    fn json_request(method: &str, uri: &str, body: &serde_json::Value) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    fn definition(version: &str) -> serde_json::Value {
        serde_json::json!({
            "manifest": {"manifest_version": 2, "id": "far-sensor", "name": "Far sensor",
                         "version": version, "type": "SOURCE", "launch": "remote",
                         "payload_schemas": {"out": "schema/out.json"},
                         "ui": {"docs": "README.md", "categories": ["Remote"]}},
            "files": {
                "schema/out.json": {"json": {"fields": [{"key": "t", "type": "F64"}]}},
                "README.md": {"text": "# Far sensor"}
            }
        })
    }

    #[tokio::test]
    async fn remote_definitions_register_from_json_without_uploads() {
        let f = fixture(|_| {}).await; // allow_upload off
        let (status, _) = call(
            &f,
            REMOTE,
            json_request("POST", "/plugins/remote", &definition("1.0.0")),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "no token: loopback only");
        let (status, json) = call(
            &f,
            LOCAL,
            json_request("POST", "/plugins/remote", &definition("1.0.0")),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{json}");
        assert_eq!(json["remote_only"], true);
        assert_eq!(json["installed"], true);
        assert_eq!(json["platforms"], serde_json::Value::Null);
        assert_eq!(json["out_schema"]["fields"][0]["key"], "t");
        assert_eq!(json["ui"]["docs"], true);

        let get = |uri: &str| Request::get(uri).body(Body::empty()).unwrap();
        let (status, json) = call(&f, LOCAL, get("/plugins/by-id/far-sensor/definition")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json, definition("1.0.0"));

        let (status, json) = call(
            &f,
            LOCAL,
            json_request(
                "PUT",
                "/plugins/by-id/far-sensor/definition",
                &definition("1.1.0"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["version"], "1.1.0");

        // Not a definition: refused with the reason.
        let mut package = definition("1.0.0");
        package["manifest"]["id"] = "other".into();
        package["manifest"]
            .as_object_mut()
            .unwrap()
            .remove("launch");
        let (status, json) =
            call(&f, LOCAL, json_request("POST", "/plugins/remote", &package)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            json["details"][0].as_str().unwrap().contains("launch"),
            "{json}"
        );
        // The package checks apply: a missing file.
        let mut missing = definition("1.0.0");
        missing["manifest"]["id"] = "other".into();
        missing["files"]
            .as_object_mut()
            .unwrap()
            .remove("README.md");
        let (status, json) =
            call(&f, LOCAL, json_request("POST", "/plugins/remote", &missing)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(json["details"].to_string().contains("README.md"), "{json}");

        let response = Api::build_router(f.service)
            .layer(MockConnectInfo(LOCAL.parse::<SocketAddr>().unwrap()))
            .oneshot(get("/plugins/by-id/far-sensor/export"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_DISPOSITION],
            "attachment; filename=\"far-sensor-1.1.0.zip\""
        );
        let zip = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&zip[..2], b"PK");
        // As a ZIP it's a package upload like any other: allow_upload.
        let (status, _) = call(
            &f,
            LOCAL,
            upload_request("POST", "/plugins", multipart_body(&zip), None),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "uploads are off");
        let other = fixture(|c| c.allow_upload = true).await;
        let (status, json) = call(
            &other,
            LOCAL,
            upload_request("POST", "/plugins", multipart_body(&zip), None),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{json}");
        assert_eq!(json["remote_only"], true);

        let delete = Request::delete("/plugins/by-id/far-sensor")
            .body(Body::empty())
            .unwrap();
        let (status, _) = call(&f, LOCAL, delete).await;
        assert_eq!(
            status,
            StatusCode::NO_CONTENT,
            "deleted without allow_upload"
        );
    }

    #[tokio::test]
    async fn uploads_are_disabled_by_default() {
        let f = fixture(|_| {}).await;
        let body = multipart_body(&package_bytes(&f, "test-sink", "1.0.0"));
        let (status, json) = call(&f, LOCAL, upload_request("POST", "/plugins", body, None)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(
            json["details"][0]
                .as_str()
                .unwrap()
                .contains("allow_upload")
        );
    }

    #[tokio::test]
    async fn loopback_only_without_token() {
        let f = fixture(|c| c.allow_upload = true).await;
        let bytes = package_bytes(&f, "test-sink", "1.0.0");
        let (status, _) = call(
            &f,
            REMOTE,
            upload_request("POST", "/plugins", multipart_body(&bytes), None),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, json) = call(
            &f,
            LOCAL,
            upload_request("POST", "/plugins", multipart_body(&bytes), None),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{json}");
        assert_eq!(json["id"], "test-sink");
        assert_eq!(json["installed"], true);
        assert_eq!(json["in_schema"]["fields"][0]["key"], "url");
    }

    #[tokio::test]
    async fn admin_token_is_required_when_configured() {
        let f = fixture(|c| {
            c.allow_upload = true;
            c.admin_token = Some("s3cret".into());
        })
        .await;
        let bytes = package_bytes(&f, "test-sink", "1.0.0");
        for token in [None, Some("wrong")] {
            let (status, _) = call(
                &f,
                LOCAL,
                upload_request("POST", "/plugins", multipart_body(&bytes), token),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }
        let (status, _) = call(
            &f,
            REMOTE,
            upload_request("POST", "/plugins", multipart_body(&bytes), Some("s3cret")),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
    }

    #[tokio::test]
    async fn full_lifecycle_over_http() {
        let f = fixture(|c| c.allow_upload = true).await;
        let v1 = package_bytes(&f, "test-sink", "1.0.0");
        let (status, _) = call(
            &f,
            LOCAL,
            upload_request("POST", "/plugins", multipart_body(&v1), None),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, json) = call(
            &f,
            LOCAL,
            upload_request("POST", "/plugins", multipart_body(&v1), None),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{json}");

        let get = |uri: &str| Request::builder().uri(uri).body(Body::empty()).unwrap();
        let (status, json) = call(&f, REMOTE, get("/plugins")).await;
        let builtins = crate::modules::builtin::builtins().len();
        assert_eq!(
            (status, json["plugins"].as_array().unwrap().len()),
            (StatusCode::OK, 1 + builtins)
        );
        assert_eq!(json["total"], 1 + builtins);
        // A page: the built-ins first, then the stored ones by id.
        let (_, json) = call(
            &f,
            REMOTE,
            get(&format!("/plugins?offset={builtins}&limit=1")),
        )
        .await;
        assert_eq!(json["plugins"][0]["id"], "test-sink");
        assert_eq!(
            (json["total"].clone(), json["offset"].clone()),
            (serde_json::json!(1 + builtins), serde_json::json!(builtins))
        );
        let (_, json) = call(&f, REMOTE, get("/plugins?offset=1&limit=1")).await;
        assert_eq!(json["plugins"].as_array().unwrap().len(), 1);
        assert_ne!(json["plugins"][0]["id"], "test-sink");
        // Search: id, name, type.
        let (_, json) = call(&f, REMOTE, get("/plugins?q=TEST%20sink")).await;
        assert_eq!(
            (json["total"].clone(), json["plugins"][0]["id"].clone()),
            (serde_json::json!(1), serde_json::json!("test-sink"))
        );
        let (_, json) = call(&f, REMOTE, get("/plugins?q=tunnel")).await;
        assert_eq!(json["total"], 2);
        // By id: the ones there are, in order.
        let (_, json) = call(
            &f,
            REMOTE,
            get("/plugins?ids=test-sink,nope,flwrs.error-catch"),
        )
        .await;
        let ids: Vec<_> = json["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["id"].clone())
            .collect();
        assert_eq!(
            ids,
            [
                serde_json::json!("test-sink"),
                serde_json::json!("flwrs.error-catch")
            ]
        );
        assert_eq!(json["total"], 2);
        let (status, json) = call(
            &f,
            REMOTE,
            get("/plugins/by-id/test-sink/launch-args-schema"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["properties"]["timeout"]["type"], "integer");
        let (status, _) = call(&f, REMOTE, get("/plugins/by-id/nope")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let v2 = package_bytes(&f, "test-sink", "1.1.0");
        let (status, json) = call(
            &f,
            LOCAL,
            upload_request("PUT", "/plugins/by-id/test-sink", multipart_body(&v2), None),
        )
        .await;
        assert_eq!(
            (status, json["version"].as_str()),
            (StatusCode::OK, Some("1.1.0"))
        );

        let delete = Request::builder()
            .method("DELETE")
            .uri("/plugins/by-id/test-sink")
            .body(Body::empty())
            .unwrap();
        let (status, _) = call(&f, LOCAL, delete).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn plugins_show_their_targets_and_the_one_that_runs_here() {
        let f = fixture(|c| c.allow_upload = true).await;
        let get = |uri: &str| Request::builder().uri(uri).body(Body::empty()).unwrap();
        let path = f.service.new_upload_path();
        crate::modules::plugin::service::tests::targets_package(
            &path,
            &[
                ("away", "otheros", "#!/bin/sh\n"),
                ("here", "testos", "#!/bin/sh\n"),
            ],
            "docs",
        );
        f.service.install(&path).await.unwrap();
        let (status, json) = call(&f, REMOTE, get("/plugins/by-id/v3")).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["manifest_version"], 3);
        assert_eq!(json["targets"][0]["key"], "away");
        assert_eq!(json["targets"][0]["requires"]["os"], "otheros");
        assert!(
            json["targets"][0]["unmet"][0]
                .as_str()
                .unwrap()
                .contains("os otheros"),
            "{json}"
        );
        assert_eq!(json["targets"][1]["unmet"], serde_json::json!([]));
        assert_eq!(
            json["runs_here"],
            serde_json::json!({"runs": true, "target": "here", "problem": null})
        );

        // Without targets: it runs, no target named.
        f.service
            .install(&f.upload("plain", "1.0.0"))
            .await
            .unwrap();
        let (_, json) = call(&f, REMOTE, get("/plugins/by-id/plain")).await;
        assert_eq!(json["targets"], serde_json::Value::Null);
        assert_eq!(json["runs_here"]["runs"], true);
        assert_eq!(json["runs_here"]["target"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn invalid_package_lists_problems() {
        let f = fixture(|c| c.allow_upload = true).await;
        let (status, json) = call(
            &f,
            LOCAL,
            upload_request("POST", "/plugins", multipart_body(b"not a zip"), None),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            json["details"][0]
                .as_str()
                .unwrap()
                .contains("not a valid ZIP")
        );

        let empty = format!("--{BOUNDARY}--\r\n").into_bytes();
        let (status, json) = call(&f, LOCAL, upload_request("POST", "/plugins", empty, None)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    }

    #[tokio::test]
    async fn oversized_upload_is_rejected() {
        let f = fixture(|c| {
            c.allow_upload = true;
            c.max_upload_bytes = 1024;
        })
        .await;
        let body = multipart_body(&vec![7u8; 4096]);
        let (status, _) = call(&f, LOCAL, upload_request("POST", "/plugins", body, None)).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            std::fs::read_dir(f.dir.path().join("plugins/.staging"))
                .unwrap()
                .count(),
            0
        );
    }
}
