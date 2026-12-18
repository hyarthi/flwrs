//! REST for this server's capabilities (`/api/server/capabilities`) and the
//! probes uploaded through the API (`/api/probes`).

use super::{Report, settings};
use crate::db::main_db;
use crate::modules::api_error::{ApiError, ErrorBody, api_error, internal};
use crate::storage::{MainStore, NewProbe, ProbeRow, Topic};
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use flwrs_core::store::StoreError;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use utoipa::{IntoParams, OpenApi, ToSchema};

/// What the routes need: the main database and the plugin settings (the
/// admin token). Tests pass their own.
#[derive(Clone, Copy)]
pub(crate) struct ProbesState {
    /// None: the server's main database.
    pub db: Option<&'static dyn MainStore>,
    pub plugins: &'static crate::modules::plugin::config::PluginsConfig,
    pub allow_upload: bool,
    pub max_bytes: u64,
}

impl ProbesState {
    async fn conn(&self) -> Result<Box<dyn crate::storage::Ops>, ApiError> {
        let db = match self.db {
            Some(db) => db,
            None => main_db().await,
        };
        db.conn_on(Topic::Probes)
            .await
            .map_err(|e| internal("probes", e))
    }

    pub(crate) fn of_server() -> Self {
        let s = settings();
        Self {
            db: None,
            plugins: crate::modules::plugin::service().config(),
            allow_upload: s.allow_probe_upload,
            max_bytes: s.max_probe_bytes,
        }
    }
}

/// A probe uploaded through the API.
#[derive(Serialize, ToSchema, Debug)]
pub(crate) struct Probe {
    pub name: String,
    /// Runs only on this OS (`linux`, `macos`, `windows`, …); none = every one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    /// Runs only on this architecture (`x86_64`, `aarch64`, …).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
    /// Hex SHA-256 of the content.
    pub sha256: String,
    pub size: i64,
    pub create_time: i64,
    pub update_time: i64,
}

impl From<ProbeRow> for Probe {
    fn from(r: ProbeRow) -> Self {
        Self {
            name: r.name,
            os: r.os,
            arch: r.arch,
            sha256: r.sha256,
            size: r.size,
            create_time: r.create_time.timestamp_millis(),
            update_time: r.update_time.timestamp_millis(),
        }
    }
}

/// Where an uploaded probe runs.
#[derive(Deserialize, IntoParams, Debug)]
#[into_params(parameter_in = Query)]
pub(crate) struct Placement {
    /// Only on this OS (`linux`, `macos`, `windows`, …).
    os: Option<String>,
    /// Only on this architecture (`x86_64`, `aarch64`, …).
    arch: Option<String>,
}

#[utoipa::path(
    get,
    path = "/capabilities",
    operation_id = "get-capabilities",
    summary = "This server's capabilities",
    description = "What this server's machine offers (OS, architecture, libc, CPU features, libraries, accelerators, devices, labels), where each part came from, and every probe's last run. Packages with targets (manifest version 3) run the first target this meets.",
    responses((status = 200, description = "The capabilities", body = Report))
)]
async fn get_capabilities() -> Json<Report> {
    Json(super::report().as_ref().clone())
}

#[utoipa::path(
    post,
    path = "/capabilities/probe",
    operation_id = "run-probes",
    summary = "Run the probes again",
    description = "Runs every probe now (the operator's, installed plugins' and uploaded ones) and answers the new capabilities.",
    responses((status = 200, description = "The capabilities", body = Report))
)]
async fn run_probes() -> Json<Report> {
    Json(super::probe_now().await.as_ref().clone())
}

/// Requirements to check: each a list of `requires` objects (as a target's,
/// or an `x-flwrs-requires` value's), any one of which will do.
#[derive(Deserialize, ToSchema, Debug)]
pub(crate) struct MeetsRequest {
    #[schema(value_type = Vec<Vec<Object>>)]
    pub requires: Vec<Vec<flwrs_plugin::package::targets::Requires>>,
}

/// Whether a requirement can be met where nodes run.
#[derive(Serialize, ToSchema, Debug, PartialEq)]
pub(crate) struct Meets {
    /// A machine scenes run on meets it: this server, or in a cluster a
    /// live instance.
    pub available: bool,
    /// Why not, when it isn't.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Cluster mode: the live instances meeting it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instances: Option<Vec<String>>,
}

/// Each requirement against this machine, or the cluster's live instances.
pub(crate) fn meets(
    requires: &[Vec<flwrs_plugin::package::targets::Requires>],
    here: &flwrs_plugin::package::Capabilities,
    members: Option<&[(String, flwrs_plugin::package::Capabilities)]>,
) -> Vec<Meets> {
    use flwrs_plugin::package::unmet_any;
    requires
        .iter()
        .map(|any_of| match members {
            None => {
                let reason = unmet_any(any_of, here);
                Meets {
                    available: reason.is_none(),
                    reason: reason.map(|why| format!("this server lacks {why}")),
                    instances: None,
                }
            }
            Some(members) => {
                let instances: Vec<String> = members
                    .iter()
                    .filter(|(_, caps)| unmet_any(any_of, caps).is_none())
                    .map(|(id, _)| id.clone())
                    .collect();
                let reason = instances.is_empty().then(|| {
                    let why = members
                        .first()
                        .and_then(|(_, caps)| unmet_any(any_of, caps))
                        .unwrap_or_default();
                    format!("no live instance of the cluster has {why}")
                });
                Meets {
                    available: reason.is_none(),
                    reason,
                    instances: Some(instances),
                }
            }
        })
        .collect()
}

#[utoipa::path(
    post,
    path = "/capabilities/meets",
    operation_id = "capabilities-meet",
    summary = "Whether requirements can be met",
    description = "For each requirement (a list of `requires` objects, any one of which will do), whether a machine scenes run on meets it: this server, or in cluster mode a live instance (which are named). Editors use it to show settings whose values need what no machine has (`x-flwrs-requires`).",
    request_body = MeetsRequest,
    responses((status = 200, description = "One answer per requirement, in order", body = Vec<Meets>))
)]
async fn check_meets(Json(request): Json<MeetsRequest>) -> Json<Vec<Meets>> {
    let members = crate::modules::cluster::placement()
        .map(|p| p.members)
        .filter(|m| !m.is_empty());
    Json(meets(&request.requires, &super::host(), members.as_deref()))
}

/// What the probe API allows, for editors.
#[derive(Serialize, utoipa::ToSchema, Debug)]
pub(crate) struct ProbeSettings {
    /// `[capabilities] allow_probe_upload`.
    pub allow_upload: bool,
    /// `[capabilities] max_probe_bytes`.
    pub max_bytes: u64,
    /// Changes need `X-Flwrs-Admin-Token` (`[plugins] admin_token` is set);
    /// otherwise only loopback clients may make them.
    pub admin_token_required: bool,
}

#[utoipa::path(
    get,
    path = "/capabilities/settings",
    operation_id = "get-probe-settings",
    summary = "What the probe API allows",
    responses((status = 200, description = "Upload settings", body = ProbeSettings))
)]
async fn probe_settings(State(s): State<ProbesState>) -> Json<ProbeSettings> {
    Json(ProbeSettings {
        allow_upload: s.allow_upload,
        max_bytes: s.max_bytes,
        admin_token_required: s.plugins.admin_token.is_some(),
    })
}

#[utoipa::path(
    get,
    path = "",
    operation_id = "list-probes",
    summary = "List uploaded probes",
    responses((status = 200, description = "The probes, by name", body = [Probe]))
)]
async fn list(State(s): State<ProbesState>) -> Result<Json<Vec<Probe>>, ApiError> {
    let mut conn = s.conn().await?;
    let rows = conn
        .list_probes()
        .await
        .map_err(|e| internal("probes", e))?;
    Ok(Json(rows.into_iter().map(Probe::from).collect()))
}

#[utoipa::path(
    put,
    path = "/{name}",
    operation_id = "put-probe",
    summary = "Upload a probe (or replace it)",
    description = "The raw body is the probe: a program (or a `.sh` / `.ps1` script) that prints its findings as JSON (see the probe format in the docs). It runs on every server sharing this database whose OS and architecture match `os` / `arch`. Needs `[capabilities] allow_probe_upload`, and `X-Flwrs-Admin-Token` (or a loopback client without `[plugins] admin_token`). Names: letters, digits, '.', '_' and '-', 1 to 100 characters, not starting with '.'.",
    params(("name" = String, Path, description = "Probe name"), Placement),
    request_body(content = Vec<u8>, content_type = "application/octet-stream"),
    responses(
        (status = 201, description = "Uploaded", body = Probe),
        (status = 200, description = "Replaced", body = Probe),
        (status = 401, description = "Missing or wrong admin token", body = ErrorBody),
        (status = 403, description = "Probe uploads are off", body = ErrorBody),
        (status = 413, description = "Too large", body = ErrorBody),
        (status = 422, description = "Invalid name or placement", body = ErrorBody),
    )
)]
async fn put(
    State(s): State<ProbesState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(placement): Query<Placement>,
    body: Bytes,
) -> Result<Response, ApiError> {
    authorize(&s, &headers, peer)?;
    let mut problems = vec![];
    if !valid_name(&name) {
        problems.push(format!(
            "name {name:?}: letters, digits, '.', '_' and '-', 1 to 100 characters, not starting with '.'"
        ));
    }
    for (key, value) in [("os", &placement.os), ("arch", &placement.arch)] {
        if value.as_deref().is_some_and(|v| !valid_token(v)) {
            problems.push(format!("{key}: lowercase letters, digits and '_'"));
        }
    }
    if body.is_empty() {
        problems.push("the probe is empty".into());
    }
    if !problems.is_empty() {
        return Err(api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid probe",
            problems,
        ));
    }
    if body.len() as u64 > s.max_bytes {
        return Err(too_large(s.max_bytes));
    }
    let sha256 = sha256::digest(body.as_ref());
    let mut conn = s.conn().await?;
    let mut tx = conn.begin().await.map_err(|e| internal("probe", e))?;
    let existed = match tx.get_probe(&name).await {
        Ok(_) => true,
        Err(StoreError::NotFound) => false,
        Err(e) => return Err(internal("probe", e)),
    };
    let row = tx
        .put_probe(&NewProbe {
            name: &name,
            os: placement.os.as_deref(),
            arch: placement.arch.as_deref(),
            content: &body,
            sha256: &sha256,
        })
        .await
        .map_err(|e| internal("probe", e))?;
    tx.commit().await.map_err(|e| internal("probe", e))?;
    drop(conn);
    log::info!(
        "Probe \"{name}\" {}",
        if existed { "replaced" } else { "uploaded" }
    );
    changed();
    let status = if existed {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    Ok((status, Json(Probe::from(row))).into_response())
}

#[utoipa::path(
    get,
    path = "/{name}/content",
    operation_id = "get-probe-content",
    summary = "Download an uploaded probe",
    params(("name" = String, Path, description = "Probe name")),
    responses(
        (status = 200, description = "The probe", content_type = "application/octet-stream"),
        (status = 404, description = "No such probe", body = ErrorBody),
    )
)]
async fn content(
    State(s): State<ProbesState>,
    Path(name): Path<String>,
) -> Result<Response, ApiError> {
    let mut conn = s.conn().await?;
    match conn.get_probe(&name).await {
        Ok((row, content)) => Ok((
            [
                (header::CONTENT_TYPE, "application/octet-stream".to_string()),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
                (
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{}\"", row.name),
                ),
            ],
            Body::from(content),
        )
            .into_response()),
        Err(StoreError::NotFound) => Err(not_found(&name)),
        Err(e) => Err(internal("probe", e)),
    }
}

#[utoipa::path(
    delete,
    path = "/{name}",
    operation_id = "delete-probe",
    summary = "Delete an uploaded probe",
    description = "Needs `X-Flwrs-Admin-Token` (or a loopback client without `[plugins] admin_token`); allowed while uploads are off, so a probe can always be taken away.",
    params(("name" = String, Path, description = "Probe name")),
    responses(
        (status = 204, description = "Deleted"),
        (status = 401, description = "Missing or wrong admin token", body = ErrorBody),
        (status = 404, description = "No such probe", body = ErrorBody),
    )
)]
async fn delete(
    State(s): State<ProbesState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<StatusCode, ApiError> {
    check_admin(s.plugins, &headers, peer)?;
    let mut conn = s.conn().await?;
    let mut tx = conn.begin().await.map_err(|e| internal("probe", e))?;
    match tx.delete_probe(&name).await {
        Ok(0) => Err(not_found(&name)),
        Ok(_) => {
            tx.commit().await.map_err(|e| internal("probe", e))?;
            drop(conn);
            log::info!("Probe \"{name}\" deleted");
            changed();
            Ok(StatusCode::NO_CONTENT)
        }
        Err(e) => Err(internal("probe", e)),
    }
}

fn authorize(s: &ProbesState, headers: &HeaderMap, peer: SocketAddr) -> Result<(), ApiError> {
    if !s.allow_upload {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "probe uploads are disabled",
            vec!["set [capabilities] allow_probe_upload = true in the server config".into()],
        ));
    }
    check_admin(s.plugins, headers, peer)
}

/// Runs what's new here; the other instances of a cluster are woken by the
/// change feed (servers sharing the database otherwise pick it up at their
/// next probe run).
fn changed() {
    super::uploads_changed();
}

/// The plugin API's admin gate, in this API's error shape.
fn check_admin(
    plugins: &crate::modules::plugin::config::PluginsConfig,
    headers: &HeaderMap,
    peer: SocketAddr,
) -> Result<(), ApiError> {
    crate::modules::plugin::api::check_admin(plugins, headers, peer)
        .map_err(|(status, Json(e))| api_error(status, e.error, e.details))
}

fn not_found(name: &str) -> ApiError {
    api_error(
        StatusCode::NOT_FOUND,
        "probe not found",
        vec![format!("no uploaded probe {name:?}")],
    )
}

fn too_large(max: u64) -> ApiError {
    api_error(
        StatusCode::PAYLOAD_TOO_LARGE,
        "probe too large",
        vec![format!(
            "at most {max} bytes ([capabilities] max_probe_bytes)"
        )],
    )
}

fn valid_name(name: &str) -> bool {
    (1..=100).contains(&name.len())
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn valid_token(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 32
        && v.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// `/server/capabilities…` (no state) and `/probes…`.
pub(crate) fn router(state: ProbesState) -> Router {
    let limit = usize::try_from(state.max_bytes)
        .unwrap_or(usize::MAX)
        .saturating_add(1);
    Router::new()
        .route("/server/capabilities", get(get_capabilities))
        .route("/server/capabilities/probe", post(run_probes))
        .route("/server/capabilities/settings", get(probe_settings))
        .route("/server/capabilities/meets", post(check_meets))
        .route("/probes", get(list))
        .route("/probes/{name}", axum::routing::put(put).delete(delete))
        .route("/probes/{name}/content", get(content))
        .layer(DefaultBodyLimit::max(limit))
        .with_state(state)
}

#[derive(OpenApi)]
#[openapi(
    paths(get_capabilities, run_probes, probe_settings, check_meets),
    components(schemas(Report, super::ProbeRun, ProbeSettings, MeetsRequest, Meets))
)]
pub(crate) struct CapabilitiesApi;

#[derive(OpenApi)]
#[openapi(paths(list, put, content, delete), components(schemas(Probe)))]
pub(crate) struct ProbesApi;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    async fn state(allow_upload: bool) -> (ProbesState, flwrs_core::testing::Cleanup) {
        let dir = Box::leak(Box::new(tempfile::tempdir().unwrap()));
        let (db, cleanup) = crate::db::test_db(&dir.path().join("main.db")).await;
        let plugins = Box::leak(Box::new(
            crate::modules::plugin::config::PluginsConfig::default(),
        ));
        (
            ProbesState {
                db: Some(db),
                plugins,
                allow_upload,
                max_bytes: 64,
            },
            cleanup,
        )
    }

    async fn call(
        state: ProbesState,
        method: &str,
        uri: &str,
        body: &[u8],
        peer: &str,
    ) -> (StatusCode, Vec<u8>) {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::from(body.to_vec()))
            .unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo::<SocketAddr>(peer.parse().unwrap()));
        let response = router(state).oneshot(request).await.unwrap();
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, body.to_vec())
    }

    const LOCAL: &str = "127.0.0.1:5000";

    #[tokio::test]
    async fn uploads_are_gated() {
        let (off, _db) = state(false).await;
        let (status, body) = call(off, "GET", "/server/capabilities/settings", b"", LOCAL).await;
        assert_eq!(status, StatusCode::OK);
        let settings: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            settings,
            serde_json::json!({"allow_upload": false, "max_bytes": 64, "admin_token_required": false})
        );
        let (status, _) = call(off, "PUT", "/probes/gst.sh", b"echo", LOCAL).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (on, _db) = state(true).await;
        let (status, _) = call(on, "PUT", "/probes/gst.sh", b"echo", "10.0.0.2:5000").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "remote without a token");
        let (status, _) = call(on, "PUT", "/probes/.x", b"echo", LOCAL).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, _) = call(on, "PUT", "/probes/x?os=Linux", b"echo", LOCAL).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, _) = call(on, "PUT", "/probes/x", &[b'a'; 65], LOCAL).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn probes_are_kept_replaced_and_deleted() {
        let (s, _db) = state(true).await;
        let (status, body) = call(s, "PUT", "/probes/gst.sh?os=linux", b"echo one", LOCAL).await;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "{}",
            String::from_utf8_lossy(&body)
        );
        let (status, _) = call(s, "PUT", "/probes/gst.sh?os=linux", b"echo two", LOCAL).await;
        assert_eq!(status, StatusCode::OK);

        let (_, body) = call(s, "GET", "/probes", b"", LOCAL).await;
        let list: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(list[0]["name"], "gst.sh");
        assert_eq!(list[0]["os"], "linux");
        assert_eq!(list[0]["size"], 8);
        assert_eq!(list[0]["sha256"], sha256::digest(&b"echo two"[..]));

        let (status, body) = call(s, "GET", "/probes/gst.sh/content", b"", LOCAL).await;
        assert_eq!(
            (status, body.as_slice()),
            (StatusCode::OK, &b"echo two"[..])
        );

        let (status, _) = call(s, "DELETE", "/probes/gst.sh", b"", LOCAL).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = call(s, "DELETE", "/probes/gst.sh", b"", LOCAL).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[test]
    fn requirements_are_met_here_or_by_an_instance() {
        use flwrs_plugin::package::Capabilities;
        use serde_json::json;
        let req = |v: serde_json::Value| serde_json::from_value(v).unwrap();
        let gpu = vec![req(json!({"accelerators": {"ort-gpu": "*"}}))];
        let either = vec![
            req(json!({"accelerators": {"ort-npu": "*"}})),
            req(json!({"labels": {"npu": "yes"}})),
        ];
        let mut here = Capabilities::of_platform("linux", "x86_64");
        here.labels.insert("npu".into(), "yes".into());
        let found = meets(&[gpu.clone(), either.clone()], &here, None);
        assert_eq!(
            found[0],
            Meets {
                available: false,
                reason: Some("this server lacks accelerator ort-gpu".into()),
                instances: None
            }
        );
        assert!(found[1].available);
        let mut b = Capabilities::of_platform("linux", "x86_64");
        b.accelerators.insert("ort-gpu".into(), "1".into());
        let members = [
            (
                "a".to_string(),
                Capabilities::of_platform("linux", "x86_64"),
            ),
            ("b".to_string(), b),
        ];
        let found = meets(&[gpu, either], &here, Some(&members));
        assert_eq!(found[0].instances.as_deref(), Some(&["b".to_string()][..]));
        assert!(found[0].available);
        assert_eq!(
            found[1].reason.as_deref(),
            Some("no live instance of the cluster has accelerator ort-npu or label npu=yes")
        );
    }
}
