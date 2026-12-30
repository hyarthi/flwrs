//! Telemetry: optional sinks for the server's own stats (`[telemetry]`).
//! Every sink reads the director's stats on its own schedule, as the
//! neutral [`samples`] list, and writes them in its format:
//!
//! - `[telemetry.otlp]`: an OpenTelemetry collector, over OTLP/HTTP
//!   (protobuf); needs the `otel` feature (on by default).
//! - `[[telemetry.file]]`: local time-partitioned files, one entry per
//!   format; needs the `telemetry-file` feature (on by default).
//! - `[telemetry.traces]`: the hub's spans of events' ways ([`traces`]), to
//!   an OpenTelemetry collector; needs the `otel` feature.
//! - `[telemetry.prometheus]`: `GET /metrics` on the HTTP server, to be
//!   scraped ([`prometheus`]).
//!
//! Nothing configured: nothing runs.

pub(crate) mod config;
#[cfg(feature = "telemetry-file")]
pub(crate) mod file;
#[cfg(feature = "otel")]
pub(crate) mod otlp;
#[cfg(feature = "otel")]
pub(crate) mod otlp_traces;
pub(crate) mod prometheus;
pub(crate) mod samples;
pub(crate) mod traces;

use async_trait::async_trait;
use config::TelemetryConfig;
use flwrs_core::registry::{self, RegistryError};
use std::sync::OnceLock;
use tokio_util::sync::CancellationToken;

pub(crate) struct Service {
    config: TelemetryConfig,
}

static SERVICE: OnceLock<Service> = OnceLock::new();

/// Whether any sink is configured (what's only measured for them needn't be
/// otherwise).
#[cfg_attr(not(feature = "cluster"), allow(dead_code, reason = "cluster mode"))]
pub(crate) fn configured() -> bool {
    TelemetryConfig::read() != TelemetryConfig::default()
}

/// Turns tracing on if `[telemetry.traces]` is there (before any scene runs).
pub(crate) fn init() {
    let config = TelemetryConfig::read();
    let Some(traces) = config.traces(|var| std::env::var(var).ok()) else {
        return;
    };
    if cfg!(feature = "otel") {
        self::traces::init(traces.sample_rate, traces.continue_traces);
    } else {
        log::warn!(
            "Telemetry: [telemetry.traces] is set, but this server was built without the otel feature; not tracing"
        );
    }
}

/// The telemetry service, if any sink is configured.
pub(crate) fn service() -> Option<&'static dyn registry::Service> {
    let config = TelemetryConfig::read();
    if config == TelemetryConfig::default() {
        return None;
    }
    Some(SERVICE.get_or_init(|| Service { config }))
}

#[async_trait]
impl registry::Service for Service {
    fn id(&self) -> String {
        "telemetry".to_string()
    }

    async fn start(&self, shutdown: CancellationToken) -> Result<(), RegistryError> {
        #[cfg_attr(
            not(any(feature = "otel", feature = "telemetry-file")),
            allow(unused_mut)
        )]
        let mut sinks: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();
        if self.config.prometheus.is_some() && !flwrs_core::http::ServerConfig::read().enabled() {
            log::warn!(
                "Telemetry: [telemetry.prometheus] is set, but [http] enabled = false: nothing serves /metrics"
            );
        }
        #[cfg(feature = "telemetry-file")]
        {
            let mut seen = std::collections::HashSet::new();
            for (i, file) in self.config.files.iter().enumerate() {
                let sink = match file.resolve() {
                    Ok(sink) => sink,
                    Err(err) => {
                        log::error!(
                            "Telemetry: [[telemetry.file]] #{}: {err}; not writing",
                            i + 1
                        );
                        continue;
                    }
                };
                if !seen.insert((sink.dir.clone(), sink.format)) {
                    log::error!(
                        "Telemetry: [[telemetry.file]] #{}: another entry already writes {} to {}; not writing",
                        i + 1,
                        sink.format.name(),
                        sink.dir.display()
                    );
                    continue;
                }
                sinks.spawn(file::run(
                    crate::modules::director::handle(),
                    sink,
                    shutdown.clone(),
                ));
            }
        }
        #[cfg(not(feature = "telemetry-file"))]
        if !self.config.files.is_empty() {
            log::warn!(
                "Telemetry: [[telemetry.file]] is set, but this server was built without the telemetry-file feature; not writing"
            );
        }
        if let Some(otlp) = &self.config.otlp {
            #[cfg(feature = "otel")]
            {
                let resolved = otlp.resolve(|var| std::env::var(var).ok());
                sinks.spawn(otlp::run(
                    crate::modules::director::handle(),
                    resolved,
                    shutdown.clone(),
                ));
            }
            #[cfg(not(feature = "otel"))]
            {
                let _ = otlp;
                log::warn!(
                    "Telemetry: [telemetry.otlp] is set, but this server was built without the otel feature; not exporting"
                );
            }
        }
        #[cfg(feature = "otel")]
        if let (Some(config), Some(finished)) = (
            self.config.traces(|var| std::env::var(var).ok()),
            traces::finished(),
        ) {
            sinks.spawn(otlp_traces::run(config, finished, shutdown.clone()));
        }
        sinks.join_all().await;
        shutdown.cancelled().await;
        Ok(())
    }
}
