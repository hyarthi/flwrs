//! Exports finished spans (`traces.rs`) over OTLP/HTTP (protobuf), in
//! batches: every [`FLUSH_EVERY`], or as soon as one is full. A collector
//! that says "later" (429, 502, 503, 504) or can't be reached gets the batch
//! again a few times; meanwhile spans wait in the bounded channel, and what
//! it can't hold is dropped, counted and logged.

use super::config::Traces;
use super::otlp::{attr, pb};
use super::traces::{Attr, Attrs, Span, SpanKind};
use crate::modules::rate_limit::RateLimit;
use pb::common::{AnyValue, InstrumentationScope, KeyValue, any_value};
use pb::trace::{ResourceSpans, ScopeSpans, Status, span, status};
use prost::Message;
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const FLUSH_EVERY: Duration = Duration::from_secs(5);
/// Spans per request, at most.
const BATCH: usize = 512;
/// Tries per batch, with waits doubling from [`RETRY_AFTER`].
const ATTEMPTS: u32 = 5;
const RETRY_AFTER: Duration = Duration::from_secs(1);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);
/// At shutdown: how long to wait for the last spans of stopping scenes.
const LAST_SPANS: Duration = Duration::from_secs(1);

fn attributes(attrs: &Attrs) -> Vec<KeyValue> {
    attrs
        .iter()
        .map(|(k, v)| {
            let value = match v {
                Attr::Text(text) => return attr(k, text),
                Attr::Int(n) => any_value::Value::IntValue(*n),
                Attr::Float(n) => any_value::Value::DoubleValue(*n),
                Attr::Bool(b) => any_value::Value::BoolValue(*b),
            };
            KeyValue {
                key: k.to_string(),
                value: Some(AnyValue { value: Some(value) }),
                ..Default::default()
            }
        })
        .collect()
}

fn encode_span(s: &Span) -> pb::trace::Span {
    pb::trace::Span {
        trace_id: s.trace.to_be_bytes().to_vec(),
        span_id: s.id.to_be_bytes().to_vec(),
        parent_span_id: match s.parent {
            0 => vec![],
            parent => parent.to_be_bytes().to_vec(),
        },
        flags: 1, // sampled
        name: s.name.clone(),
        kind: match s.kind {
            SpanKind::Producer => span::SpanKind::Producer,
            SpanKind::Consumer => span::SpanKind::Consumer,
            SpanKind::Internal => span::SpanKind::Internal,
            SpanKind::Client => span::SpanKind::Client,
            SpanKind::Server => span::SpanKind::Server,
        } as i32,
        start_time_unix_nano: s.start,
        end_time_unix_nano: s.end,
        attributes: attributes(&s.attrs),
        status: s.error.as_ref().map(|e| Status {
            message: e.clone(),
            code: status::StatusCode::Error as i32,
        }),
        ..Default::default()
    }
}

pub(crate) fn request(
    resource: &BTreeMap<String, String>,
    spans: &[Span],
) -> pb::trace_collector::ExportTraceServiceRequest {
    pb::trace_collector::ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            resource: Some(pb::resource::Resource {
                attributes: resource.iter().map(|(k, v)| attr(k, v)).collect(),
                ..Default::default()
            }),
            scope_spans: vec![ScopeSpans {
                scope: Some(InstrumentationScope {
                    name: "flwrs".into(),
                    version: env!("CARGO_PKG_VERSION").into(),
                    ..Default::default()
                }),
                spans: spans.iter().map(encode_span).collect(),
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
}

/// Why a batch didn't go: worth another try (and when), or not.
struct Failure {
    message: String,
    retry: Option<Duration>,
}

struct Exporter {
    config: Traces,
    client: reqwest::Client,
}

impl Exporter {
    async fn post(&self, body: bytes::Bytes) -> Result<(), Failure> {
        let mut request = self
            .client
            .post(&self.config.endpoint)
            .header("Content-Type", "application/x-protobuf")
            .body(body);
        for (name, value) in &self.config.headers {
            request = request.header(name.as_str(), value.as_str());
        }
        let response = request.send().await.map_err(|e| Failure {
            message: e.to_string(),
            retry: Some(Duration::ZERO),
        })?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        let after = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse().ok())
            .map_or(Duration::ZERO, Duration::from_secs);
        Err(Failure {
            message: format!("the collector answered {status}"),
            retry: matches!(status.as_u16(), 429 | 502 | 503 | 504).then_some(after),
        })
    }

    /// Sends one batch, again if it may help; at shutdown just once.
    async fn send(&self, spans: &[Span], stop: &CancellationToken) -> Result<(), String> {
        let body: bytes::Bytes = request(&self.config.resource, spans).encode_to_vec().into();
        let mut wait = RETRY_AFTER;
        for attempt in 1.. {
            let failure = match self.post(body.clone()).await {
                Ok(()) => return Ok(()),
                Err(f) => f,
            };
            let Some(after) = failure.retry else {
                return Err(failure.message);
            };
            if attempt >= ATTEMPTS || stop.is_cancelled() {
                return Err(failure.message);
            }
            tokio::select! {
                _ = stop.cancelled() => {} // one last try
                _ = tokio::time::sleep(after.max(wait).min(MAX_RETRY_AFTER)) => {}
            }
            wait *= 2;
        }
        unreachable!("the loop ends by returning")
    }
}

/// Exports `finished` spans until `shutdown`, then what's left.
pub(crate) async fn run(
    config: Traces,
    mut finished: mpsc::Receiver<Span>,
    shutdown: CancellationToken,
) {
    for warning in &config.warnings {
        log::warn!("Telemetry (traces): {warning}");
    }
    log::info!(
        "Telemetry (traces): exporting to {}, {} of the traces unless a scene says otherwise",
        config.endpoint,
        config.sample_rate
    );
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_millis(config.timeout_ms))
        .build()
    {
        Ok(client) => client,
        Err(e) => return log::error!("Telemetry (traces): couldn't create the HTTP client: {e}"),
    };
    let exporter = Exporter { config, client };
    let failures = RateLimit::new(Duration::from_secs(60));
    let mut lost = 0;
    let mut batch: Vec<Span> = vec![];
    loop {
        let deadline = tokio::time::sleep(FLUSH_EVERY);
        tokio::pin!(deadline);
        let mut stopping = shutdown.is_cancelled();
        while batch.len() < BATCH && !stopping {
            tokio::select! {
                n = finished.recv_many(&mut batch, BATCH) => if n == 0 { stopping = true },
                _ = &mut deadline => break,
                _ = shutdown.cancelled() => stopping = true,
            }
        }
        if stopping {
            // Scenes stop at the same time: a moment for their last spans.
            let last = tokio::time::sleep(LAST_SPANS);
            tokio::pin!(last);
            loop {
                tokio::select! {
                    n = finished.recv_many(&mut batch, BATCH) => if n == 0 { break },
                    _ = &mut last => break,
                }
            }
        }
        for spans in batch.chunks(BATCH) {
            match exporter.send(spans, &shutdown).await {
                Ok(()) => log::debug!("Telemetry (traces): exported {} spans", spans.len()),
                Err(err) => {
                    lost += spans.len() as u64;
                    if failures.allow() {
                        log::warn!(
                            "Telemetry (traces): export failed, {lost} spans lost so far: {err}"
                        );
                    }
                }
            }
        }
        batch.clear();
        let dropped = super::traces::tracer().map_or(0, |t| t.take_dropped());
        if dropped > 0 {
            lost += dropped;
            if failures.allow() {
                log::warn!(
                    "Telemetry (traces): the collector doesn't keep up, {lost} spans lost so far (lower the sample rate)"
                );
            }
        }
        if stopping {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn span(id: u64) -> Span {
        Span {
            trace: 0x0af7651916cd43dd8448eb211c80319c,
            id,
            parent: 0,
            kind: SpanKind::Consumer,
            name: "n process".into(),
            start: 1,
            end: 2,
            attrs: vec![("event.size".into(), Attr::Int(3))],
            error: Some("no".into()),
        }
    }

    #[test]
    fn spans_are_encoded() {
        let r = request(
            &[("service.name".to_string(), "flwrs".to_string())].into(),
            &[span(7)],
        );
        let s = &r.resource_spans[0].scope_spans[0].spans[0];
        assert_eq!(s.trace_id[..2], [0x0a, 0xf7]);
        assert_eq!(s.trace_id.len(), 16);
        assert_eq!(s.span_id, [0, 0, 0, 0, 0, 0, 0, 7]);
        assert!(s.parent_span_id.is_empty());
        assert_eq!(s.kind, span::SpanKind::Consumer as i32);
        assert_eq!(s.attributes[0].key, "event.size");
        assert_eq!(s.status.as_ref().unwrap().message, "no");
    }

    /// A collector that's busy at first gets the batch again; what's
    /// finished before a shutdown is exported.
    #[tokio::test]
    async fn exports_with_retries_and_at_shutdown() {
        use axum::http::StatusCode;
        let got: Arc<parking_lot::Mutex<Vec<u64>>> = Arc::default();
        let calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let app = axum::Router::new().route(
            "/v1/traces",
            axum::routing::post({
                let (got, calls) = (got.clone(), calls.clone());
                move |headers: axum::http::HeaderMap, body: bytes::Bytes| async move {
                    if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                        return StatusCode::SERVICE_UNAVAILABLE;
                    }
                    assert_eq!(headers["authorization"], "Bearer t");
                    let r = pb::trace_collector::ExportTraceServiceRequest::decode(body).unwrap();
                    for s in &r.resource_spans[0].scope_spans[0].spans {
                        got.lock()
                            .push(u64::from_be_bytes(s.span_id.clone().try_into().unwrap()));
                    }
                    StatusCode::OK
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/v1/traces", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config = Traces {
            endpoint,
            headers: [("authorization".to_string(), "Bearer t".to_string())].into(),
            timeout_ms: 5_000,
            sample_rate: 1.0,
            continue_traces: true,
            resource: BTreeMap::new(),
            warnings: vec![],
        };
        let (tx, rx) = mpsc::channel(2_000);
        for id in 1..=BATCH as u64 {
            tx.try_send(span(id)).unwrap();
        }
        let stop = CancellationToken::new();
        let task = tokio::spawn(run(config, rx, stop.clone()));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while got.lock().len() < BATCH {
            assert!(tokio::time::Instant::now() < deadline, "nothing exported");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tx.try_send(span(9_999)).unwrap();
        stop.cancel();
        tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.lock().last(), Some(&9_999));
        assert_eq!(got.lock().len(), BATCH + 1);
    }
}
