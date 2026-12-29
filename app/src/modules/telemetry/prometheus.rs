//! `GET /metrics` for Prometheus and what reads its format
//! (`[telemetry.prometheus]`): this server's own stats, collected as they're
//! asked for. In a cluster every instance answers for itself, so each is
//! scraped.
//!
//! OpenMetrics 1.0 for clients that accept it (Prometheus does), else the
//! Prometheus text format 0.0.4. Names follow the OpenTelemetry → Prometheus
//! rules: dots become underscores, the unit is a suffix (`By` → `_bytes`,
//! `ms` → `_milliseconds`; `{event}`-style and `1` units add none), counters'
//! samples end in `_total`. The file sink's OpenMetrics format has the same.
//!
//! Who may read: whoever may use the API, holders of the section's token
//! (which opens nothing else), or anyone with `public = true`.

use super::config::{PrometheusAccess, PrometheusConfig};
use super::samples::{ALL, Kind, Metric, Sample, Samples, from_snapshot};
use crate::modules::api_error::api_error;
use crate::modules::auth::{Auth, BearerToken};
use crate::modules::director::handle::DirectorHandle;
use axum::Router;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::future::BoxFuture;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

/// Longest wait for the director's stats: scrapers give up after 10 s by
/// default.
const TIMEOUT: Duration = Duration::from_secs(8);

const OPENMETRICS: &str = "application/openmetrics-text; version=1.0.0; charset=utf-8";
const TEXT: &str = "text/plain; version=0.0.4; charset=utf-8";

type Source = Arc<dyn Fn() -> BoxFuture<'static, Result<Samples, String>> + Send + Sync>;

#[derive(Clone)]
struct Metrics {
    auth: &'static Auth,
    /// `None`: the section isn't there.
    access: Option<Arc<Access>>,
    source: Source,
}

enum Access {
    Public,
    /// The API's clients, and the token's holders if there's one.
    Api(Option<BearerToken>),
}

/// The route: always there, so that a scrape of a server without the section
/// gets a 404 rather than the web UI's page.
pub(crate) fn router(
    config: Option<PrometheusConfig>,
    auth: &'static Auth,
    director: &'static DirectorHandle,
) -> Router {
    let access = config.map(|config| match config.resolve() {
        Ok(PrometheusAccess::Public) => {
            log::info!("Telemetry (Prometheus): /metrics answers anyone");
            Access::Public
        }
        Ok(PrometheusAccess::Token(token)) => {
            log::info!("Telemetry (Prometheus): /metrics answers its token and the API's clients");
            Access::Api(Some(BearerToken::new(&token)))
        }
        Ok(PrometheusAccess::Api) => {
            log::info!("Telemetry (Prometheus): /metrics answers the API's clients");
            Access::Api(None)
        }
        // Never more open than asked for.
        Err(problem) => {
            log::error!(
                "Telemetry: [telemetry.prometheus]: {problem}; /metrics answers the API's clients only"
            );
            Access::Api(None)
        }
    });
    build(
        access,
        auth,
        Arc::new(move || {
            Box::pin(async move {
                let snapshot = director.snapshot().await.map_err(|e| e.to_string())?;
                Ok(from_snapshot(&snapshot, SystemTime::now()))
            })
        }),
    )
}

fn build(access: Option<Access>, auth: &'static Auth, source: Source) -> Router {
    Router::new()
        .route("/metrics", get(metrics))
        .with_state(Metrics {
            auth,
            access: access.map(Arc::new),
            source,
        })
}

async fn metrics(
    State(state): State<Metrics>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let Some(access) = &state.access else {
        return api_error(
            StatusCode::NOT_FOUND,
            "metrics are off",
            vec!["add [telemetry.prometheus] to the server's config".into()],
        )
        .into_response();
    };
    if let Access::Api(token) = &**access
        && !token.as_ref().is_some_and(|t| t.is_in(&headers))
        && let Err(denied) = state.auth.authenticate(&uri, &headers, peer)
    {
        return denied.into_response();
    }
    let samples = match tokio::time::timeout(TIMEOUT, (state.source)()).await {
        Ok(Ok(samples)) => samples,
        Ok(Err(problem)) => return unavailable(problem),
        Err(_) => return unavailable("the director didn't answer in time".into()),
    };
    let openmetrics = headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.contains("application/openmetrics-text"));
    (
        [
            (
                header::CONTENT_TYPE,
                if openmetrics { OPENMETRICS } else { TEXT },
            ),
            (header::CACHE_CONTROL, "no-store"),
        ],
        render(&samples, openmetrics),
    )
        .into_response()
}

fn unavailable(problem: String) -> Response {
    api_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "no stats right now",
        vec![problem],
    )
    .into_response()
}

/// The whole exposition: a family per metric that has samples, in the
/// metrics' own order.
fn render(samples: &Samples, openmetrics: bool) -> String {
    let mut by_name: HashMap<&str, Vec<&Sample>> = HashMap::new();
    for sample in &samples.samples {
        by_name.entry(sample.metric.name).or_default().push(sample);
    }
    let mut out = String::new();
    for metric in ALL {
        let Some(samples) = by_name.get(metric.name) else {
            continue;
        };
        write_head(metric, openmetrics, &mut out);
        for sample in samples {
            write_sample(sample, &mut out);
            out.push('\n');
        }
    }
    if openmetrics {
        out.push_str("# EOF\n");
    }
    out
}

/// The OpenMetrics unit for one of ours, if it has one.
fn unit(metric: &Metric) -> Option<&'static str> {
    match metric.unit {
        "By" => Some("bytes"),
        "ms" => Some("milliseconds"),
        "s" => Some("seconds"),
        _ => None,
    }
}

/// The family name, e.g. `flwrs_node_queue_size_bytes`.
pub(super) fn family(metric: &Metric) -> String {
    let mut name = metric.name.replace('.', "_");
    if let Some(unit) = unit(metric) {
        name.push('_');
        name.push_str(unit);
    }
    name
}

/// The family's `# TYPE`, `# UNIT` and `# HELP`. The older text format names
/// a counter as its samples are, and has no units.
pub(super) fn write_head(metric: &Metric, openmetrics: bool, out: &mut String) {
    let mut name = family(metric);
    let kind = match metric.kind {
        Kind::Counter => "counter",
        Kind::Gauge => "gauge",
    };
    if !openmetrics && metric.kind == Kind::Counter {
        name.push_str("_total");
    }
    let _ = writeln!(out, "# TYPE {name} {kind}");
    if let Some(unit) = unit(metric).filter(|_| openmetrics) {
        let _ = writeln!(out, "# UNIT {name} {unit}");
    }
    let _ = writeln!(out, "# HELP {name} {}", metric.description);
}

/// A sample's name, labels and value, without a time or the line's end.
pub(super) fn write_sample(sample: &Sample, out: &mut String) {
    out.push_str(&family(&sample.metric));
    if sample.metric.kind == Kind::Counter {
        out.push_str("_total");
    }
    if !sample.labels.is_empty() {
        out.push('{');
        for (i, (name, value)) in sample.labels.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&name.replace('.', "_"));
            out.push_str("=\"");
            escape(value, out);
            out.push('"');
        }
        out.push('}');
    }
    let v = sample.value;
    if v.fract() == 0.0 && v.abs() < 1e15 {
        let _ = write!(out, " {v:.0}");
    } else {
        let _ = write!(out, " {v}");
    }
}

fn escape(value: &str, out: &mut String) {
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            _ => out.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::samples::{HUB_QUEUED_MEMORY, NODE_CPU, NODE_EMITTED, QUEUE_BLOCKED};
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    const KEY: &str = "0123456789abcdef-key";
    const TOKEN: &str = "0123456789abcdef-token";

    fn samples() -> Samples {
        let sample = |metric, node: &str, value| Sample {
            metric,
            labels: vec![("scene.id", "s1".into()), ("node.id", node.into())],
            value,
        };
        Samples {
            time: SystemTime::now(),
            samples: vec![
                sample(NODE_EMITTED, "n1", 3.0),
                sample(NODE_CPU, "n1", 0.25),
                sample(QUEUE_BLOCKED, "n1", 7.0),
                Sample {
                    metric: HUB_QUEUED_MEMORY,
                    labels: vec![],
                    value: 2048.0,
                },
                sample(NODE_EMITTED, "n\"2", 4.0),
            ],
        }
    }

    fn app(access: Option<Access>) -> Router {
        build(
            access,
            Auth::with_key(KEY),
            Arc::new(|| Box::pin(async { Ok(samples()) })),
        )
    }

    async fn ask(app: Router, headers: &[(&str, &str)]) -> (StatusCode, String, String) {
        let mut request = Request::get("/metrics")
            .header("host", "flwrs.example.com")
            .extension(ConnectInfo(SocketAddr::from(([10, 0, 0, 9], 4000))));
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let answer = app
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let kind = answer.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .to_string();
        let status = answer.status();
        let body = axum::body::to_bytes(answer.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, kind, String::from_utf8(body.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn both_formats() {
        let (status, kind, text) = ask(app(Some(Access::Public)), &[]).await;
        assert_eq!((status, kind.as_str()), (StatusCode::OK, TEXT));
        assert_eq!(
            text,
            r#"# TYPE flwrs_node_events_emitted_total counter
# HELP flwrs_node_events_emitted_total Events the node's plugin produced
flwrs_node_events_emitted_total{scene_id="s1",node_id="n1"} 3
flwrs_node_events_emitted_total{scene_id="s1",node_id="n\"2"} 4
# TYPE flwrs_node_process_cpu gauge
# HELP flwrs_node_process_cpu CPU of the node's plugin process tree, in cores' worth (local nodes)
flwrs_node_process_cpu{scene_id="s1",node_id="n1"} 0.25
# TYPE flwrs_node_queue_blocked_time_milliseconds_total counter
# HELP flwrs_node_queue_blocked_time_milliseconds_total Time producers waited for room in the node's queue
flwrs_node_queue_blocked_time_milliseconds_total{scene_id="s1",node_id="n1"} 7
# TYPE flwrs_hub_queued_memory_usage_bytes gauge
# HELP flwrs_hub_queued_memory_usage_bytes Bytes of the hub-wide queue budget in use
flwrs_hub_queued_memory_usage_bytes 2048
"#
        );

        let accept = "application/openmetrics-text;version=1.0.0;q=0.6,text/plain;q=0.5";
        let (_, kind, text) = ask(app(Some(Access::Public)), &[("accept", accept)]).await;
        assert_eq!(kind, OPENMETRICS);
        assert!(text.contains(
            "# TYPE flwrs_node_queue_blocked_time_milliseconds counter\n# UNIT flwrs_node_queue_blocked_time_milliseconds milliseconds\n"
        ));
        assert!(text.contains("\nflwrs_node_queue_blocked_time_milliseconds_total{"));
        assert!(text.ends_with("# EOF\n"));
    }

    #[tokio::test]
    async fn who_may_read() {
        let bearer = |t: &str| format!("Bearer {t}");
        let token = || Some(Access::Api(Some(BearerToken::new(TOKEN))));
        for (access, sent, expected) in [
            (None, Some(KEY), StatusCode::NOT_FOUND),
            (Some(Access::Public), None, StatusCode::OK),
            (Some(Access::Api(None)), None, StatusCode::UNAUTHORIZED),
            (Some(Access::Api(None)), Some(KEY), StatusCode::OK),
            (
                Some(Access::Api(None)),
                Some(TOKEN),
                StatusCode::UNAUTHORIZED,
            ),
            (token(), None, StatusCode::UNAUTHORIZED),
            (token(), Some("wrong"), StatusCode::UNAUTHORIZED),
            (token(), Some(TOKEN), StatusCode::OK),
            (token(), Some(KEY), StatusCode::OK),
        ] {
            let sent = sent.map(bearer);
            let headers: Vec<_> = sent.iter().map(|t| ("authorization", t.as_str())).collect();
            assert_eq!(ask(app(access), &headers).await.0, expected, "{sent:?}");
        }
    }

    #[tokio::test]
    async fn no_stats_is_a_503() {
        let app = build(
            Some(Access::Public),
            Auth::with_key(KEY),
            Arc::new(|| Box::pin(async { Err("stopping".to_string()) })),
        );
        assert_eq!(ask(app, &[]).await.0, StatusCode::SERVICE_UNAVAILABLE);
    }
}
