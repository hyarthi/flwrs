//! Health endpoints for load balancers and orchestrators (Kubernetes
//! probes): `GET /api/health/live` (the process answers) and
//! `GET /api/health/ready` (it can do its work: the main database and the
//! director answer; in cluster mode, the cluster database too). Public: no
//! auth, and nothing in the answer beyond each check's name and outcome.

use async_trait::async_trait;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;
use std::collections::BTreeMap;
use std::time::Duration;
use utoipa::{OpenApi, ToSchema};

/// How long one readiness check may take before it counts as failed.
const CHECK_TIMEOUT: Duration = Duration::from_secs(2);

/// What readiness checks.
#[async_trait]
pub(crate) trait Probe: Send + Sync {
    /// Each check's name and whether it passed.
    async fn checks(&self) -> Vec<(&'static str, bool)>;
}

/// The server's own checks.
pub(crate) struct Server;

#[async_trait]
impl Probe for Server {
    async fn checks(&self) -> Vec<(&'static str, bool)> {
        let main_db = async { crate::db::main_db().await.ping().await.is_ok() };
        let director = async { crate::modules::director::handle().ping().await.is_ok() };
        let cluster_db = async { crate::modules::cluster::ping().await.map(|r| r.is_ok()) };
        let (main_db, director, cluster_db) =
            tokio::join!(within(main_db), within(director), async {
                tokio::time::timeout(CHECK_TIMEOUT, cluster_db)
                    .await
                    .unwrap_or(Some(false))
            },);
        let mut out = vec![("main_db", main_db), ("director", director)];
        if let Some(ok) = cluster_db {
            out.push(("cluster_db", ok));
        }
        // Joined (not waiting for its id) and in touch with the cluster DB.
        if let Some(ok) = crate::modules::cluster::member_ready() {
            out.push(("cluster", ok));
        }
        out
    }
}

/// `check`'s outcome, failed if it takes longer than [`CHECK_TIMEOUT`].
async fn within(check: impl Future<Output = bool>) -> bool {
    tokio::time::timeout(CHECK_TIMEOUT, check)
        .await
        .unwrap_or(false)
}

/// The answer.
#[derive(Serialize, ToSchema)]
pub(crate) struct Health {
    pub status: HealthStatus,
    /// Readiness: each check and its outcome.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub checks: BTreeMap<&'static str, CheckOutcome>,
}

#[derive(Serialize, ToSchema, Clone, Copy, PartialEq, Debug)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HealthStatus {
    Live,
    Ready,
    NotReady,
}

#[derive(Serialize, ToSchema, Clone, Copy, PartialEq, Debug)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CheckOutcome {
    Ok,
    Failed,
}

/// Never cached: a probe must see the server as it is now.
fn answer(status: StatusCode, body: Health) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

#[utoipa::path(
    get,
    path = "/live",
    operation_id = "health-live",
    summary = "Liveness: the server process answers",
    security(()),
    responses((status = 200, description = "Live", body = Health))
)]
async fn live() -> Response {
    answer(
        StatusCode::OK,
        Health {
            status: HealthStatus::Live,
            checks: BTreeMap::new(),
        },
    )
}

#[utoipa::path(
    get,
    path = "/ready",
    operation_id = "health-ready",
    summary = "Readiness: the server can do its work",
    description = "The main database and the director answer (in cluster mode, the cluster database too), each within 2 s. 503 lists the checks that failed.",
    security(()),
    responses(
        (status = 200, description = "Ready", body = Health),
        (status = 503, description = "Not ready", body = Health),
    )
)]
async fn ready(State(probe): State<&'static dyn Probe>) -> Response {
    let checks: BTreeMap<_, _> = probe
        .checks()
        .await
        .into_iter()
        .map(|(name, ok)| {
            (
                name,
                if ok {
                    CheckOutcome::Ok
                } else {
                    CheckOutcome::Failed
                },
            )
        })
        .collect();
    let ok = checks.values().all(|c| *c == CheckOutcome::Ok);
    let (code, status) = if ok {
        (StatusCode::OK, HealthStatus::Ready)
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, HealthStatus::NotReady)
    };
    answer(code, Health { status, checks })
}

#[derive(OpenApi)]
#[openapi(
    info(title = "Health", description = "Liveness and readiness probes"),
    paths(live, ready),
    components(schemas(Health, HealthStatus, CheckOutcome))
)]
pub(crate) struct Api;

/// The routes (public: merged outside the auth guard).
pub(crate) fn router(probe: &'static dyn Probe) -> Router {
    Router::new()
        .route("/health/live", get(live))
        .route("/health/ready", get(ready))
        .with_state(probe)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    struct Fake(Vec<(&'static str, bool)>);

    #[async_trait]
    impl Probe for Fake {
        async fn checks(&self) -> Vec<(&'static str, bool)> {
            self.0.clone()
        }
    }

    async fn get(probe: Fake, path: &str) -> (StatusCode, Value, Option<String>) {
        let probe: &'static Fake = Box::leak(Box::new(probe));
        let res = router(probe)
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let cache = res
            .headers()
            .get(header::CACHE_CONTROL)
            .map(|v| v.to_str().unwrap().to_string());
        let body = res.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&body).unwrap(), cache)
    }

    #[tokio::test]
    async fn live_asks_nothing() {
        let (status, body, cache) = get(Fake(vec![("main_db", false)]), "/health/live").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({"status": "live"}));
        assert_eq!(cache.as_deref(), Some("no-store"));
    }

    #[tokio::test]
    async fn ready_when_every_check_passes() {
        let fake = Fake(vec![("main_db", true), ("director", true)]);
        let (status, body, _) = get(fake, "/health/ready").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({"status": "ready", "checks": {"main_db": "ok", "director": "ok"}})
        );
    }

    #[tokio::test]
    async fn not_ready_names_the_failed_check() {
        let fake = Fake(vec![
            ("main_db", true),
            ("director", true),
            ("cluster_db", false),
        ]);
        let (status, body, _) = get(fake, "/health/ready").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["status"], "not_ready");
        assert_eq!(body["checks"]["cluster_db"], "failed");
    }
}
