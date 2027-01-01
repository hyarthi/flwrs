//! `[telemetry]` config: optional sinks for the server's own stats.

use crate::modules::duration::parse_duration;
use flwrs_core::config::{self, main_config};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Deserialize, Clone, Debug, Default, PartialEq, serde::Serialize, utoipa::ToSchema)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct TelemetryConfig {
    /// Export to an OpenTelemetry collector (OTLP/HTTP). Present = on.
    pub otlp: Option<OtlpConfig>,
    /// Distributed tracing (spans over OTLP/HTTP). Present = on.
    pub traces: Option<TracesConfig>,
    /// `GET /metrics` for Prometheus. Present = on.
    pub prometheus: Option<PrometheusConfig>,
    /// Local files (`[[telemetry.file]]`), one entry per output format.
    #[serde(rename = "file")]
    pub files: Vec<FileConfig>,
}

/// `[telemetry.prometheus]`: who may read `GET /metrics`, besides the API's
/// clients (the secret key, a session; loopback without a key).
#[derive(Deserialize, Clone, Debug, Default, PartialEq, serde::Serialize, utoipa::ToSchema)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct PrometheusConfig {
    /// A bearer token that opens /metrics and nothing else (16 bytes or more).
    pub token: Option<String>,
    /// A file holding the token (surrounding whitespace ignored).
    #[schema(value_type = Option<String>)]
    pub token_file: Option<PathBuf>,
    /// Anyone who reaches the server may read them: scene, node and plugin
    /// ids and figures, no names or payloads.
    pub public: bool,
}

/// Who may read the metrics.
#[derive(Debug, PartialEq)]
pub(crate) enum PrometheusAccess {
    Public,
    Token(String),
    /// Only whoever may use the API.
    Api,
}

impl PrometheusConfig {
    pub(crate) fn resolve(&self) -> Result<PrometheusAccess, String> {
        let token = match (&self.token, &self.token_file) {
            (Some(_), Some(_)) => return Err("set token or token_file, not both".into()),
            (Some(token), None) => token.clone(),
            (None, Some(file)) => std::fs::read_to_string(file)
                .map_err(|e| format!("token_file {}: {e}", file.display()))?,
            (None, None) if self.public => return Ok(PrometheusAccess::Public),
            (None, None) => return Ok(PrometheusAccess::Api),
        };
        if self.public {
            return Err("set a token or public = true, not both".into());
        }
        let token = token.trim();
        if token.len() < 16 {
            return Err(
                "the token is shorter than 16 bytes; `openssl rand -hex 32` makes a good one"
                    .into(),
            );
        }
        Ok(PrometheusAccess::Token(token.to_string()))
    }
}

/// The format of a file sink; each has its own file extension, so several
/// formats can share a folder.
#[derive(
    Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, utoipa::ToSchema,
)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum FileFormat {
    /// OTLP JSON Lines (`.jsonl`): one OTLP `MetricsData` per line, as the
    /// OpenTelemetry file exporter writes it. Needs the `otel` feature.
    OtlpJson,
    /// SQLite (`.db`), with the schema documented in docs/operations.md.
    Sqlite,
    /// InfluxDB line protocol (`.lp`).
    Influx,
    /// OpenMetrics text (`.om`), written when a partition closes.
    Openmetrics,
}

#[cfg_attr(not(feature = "telemetry-file"), allow(dead_code))]
impl FileFormat {
    pub(crate) fn name(self) -> &'static str {
        match self {
            FileFormat::OtlpJson => "otlp-json",
            FileFormat::Sqlite => "sqlite",
            FileFormat::Influx => "influx",
            FileFormat::Openmetrics => "openmetrics",
        }
    }
}

/// A `[[telemetry.file]]` entry. Durations are strings like `30m`, `6h`, `1d`.
#[derive(Deserialize, Clone, Debug, PartialEq, serde::Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FileConfig {
    pub format: FileFormat,
    /// Folder for the files; created if missing.
    #[serde(default = "default_file_dir")]
    #[schema(value_type = String)]
    pub dir: PathBuf,
    /// How often stats are collected.
    #[serde(default = "default_file_interval_ms")]
    pub interval_ms: u64,
    /// How often collected stats are written (fewer, bigger writes wear
    /// flash storage less). A crash loses at most this much.
    #[serde(default = "default_flush_interval_ms")]
    pub flush_interval_ms: u64,
    /// Length of one file (partition), aligned to UTC.
    #[serde(default = "default_partition")]
    pub partition: String,
    /// Files (partitions) kept, the current one included; the oldest go
    /// first. 0 = no limit.
    #[serde(default = "default_max_files")]
    pub max_files: u32,
    /// The oldest closed files are deleted while this entry's files take
    /// more than this many bytes. 0 = no limit.
    #[serde(default = "default_max_bytes")]
    pub max_bytes: u64,
    /// Files whose partition ended longer ago than this are deleted.
    #[serde(default)]
    pub max_age: Option<String>,
    /// gzip closed partitions of the text formats (not SQLite).
    #[serde(default = "default_compress")]
    pub compress: bool,
}

fn default_file_dir() -> PathBuf {
    PathBuf::from("./telemetry")
}
fn default_file_interval_ms() -> u64 {
    10_000
}
fn default_flush_interval_ms() -> u64 {
    60_000
}
fn default_partition() -> String {
    "1d".into()
}
/// Daily files for a month.
fn default_max_files() -> u32 {
    30
}
/// 1 GiB.
fn default_max_bytes() -> u64 {
    1 << 30
}
fn default_compress() -> bool {
    true
}

/// A file sink's settings, checked.
#[cfg_attr(not(feature = "telemetry-file"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FileSink {
    pub format: FileFormat,
    pub dir: PathBuf,
    pub interval: Duration,
    pub flush_interval: Duration,
    pub partition: Duration,
    /// `None` = no limit (configured as 0).
    pub max_files: Option<u32>,
    pub max_bytes: Option<u64>,
    pub max_age: Option<Duration>,
    pub compress: bool,
}

/// The shortest partition (and the unit partitions are aligned on).
#[cfg_attr(not(feature = "telemetry-file"), allow(dead_code))]
pub(crate) const MIN_PARTITION: Duration = Duration::from_secs(60);

#[cfg_attr(not(feature = "telemetry-file"), allow(dead_code))]
impl FileConfig {
    pub(crate) fn resolve(&self) -> Result<FileSink, String> {
        let partition = parse_duration(&self.partition).map_err(|e| format!("partition: {e}"))?;
        if partition < MIN_PARTITION || partition.as_secs() % 60 != 0 {
            return Err(format!(
                "partition: {:?} must be whole minutes, at least 1m",
                self.partition
            ));
        }
        let max_age = self
            .max_age
            .as_deref()
            .map(parse_duration)
            .transpose()
            .map_err(|e| format!("max_age: {e}"))?;
        let interval = Duration::from_millis(self.interval_ms.max(1_000));
        Ok(FileSink {
            format: self.format,
            dir: self.dir.clone(),
            interval,
            flush_interval: Duration::from_millis(self.flush_interval_ms).max(interval),
            partition,
            max_files: (self.max_files > 0).then_some(self.max_files),
            max_age,
            max_bytes: (self.max_bytes > 0).then_some(self.max_bytes),
            compress: self.compress,
        })
    }
}

impl TelemetryConfig {
    pub(crate) fn read() -> Self {
        // A missing or invalid section falls back to the defaults (no sinks;
        // errors are printed by the config reader).
        config::read_struct(main_config(), &["telemetry".to_string()]).unwrap_or_default()
    }
}

#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Temporality {
    /// Totals since the start (OTLP default; Prometheus-style backends).
    Cumulative,
    /// Change since the last export (Datadog / Dynatrace-style backends).
    Delta,
}

/// The headers, with those whose values are in files; and why one isn't
/// sent (never its value).
pub(crate) fn with_files(
    headers: &BTreeMap<String, String>,
    files: &BTreeMap<String, String>,
) -> (BTreeMap<String, String>, Vec<String>) {
    let (mut all, mut problems) = (headers.clone(), vec![]);
    for (name, file) in files {
        if headers.keys().any(|h| h.eq_ignore_ascii_case(name)) {
            problems.push(format!(
                "header {name}: in headers and in header_files; header_files' is ignored"
            ));
            continue;
        }
        match std::fs::read_to_string(file) {
            Ok(value) if value.trim().is_empty() => {
                problems.push(format!("header {name} isn't sent: {file} is empty"));
            }
            Ok(value) => {
                all.insert(name.clone(), value.trim().to_string());
            }
            Err(e) => problems.push(format!("header {name} isn't sent: {file}: {e}")),
        }
    }
    (all, problems)
}

/// Every key is optional; unset keys fall back to the standard
/// `OTEL_*` environment variables, then to the defaults.
#[derive(Deserialize, Clone, Debug, Default, PartialEq, serde::Serialize, utoipa::ToSchema)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct OtlpConfig {
    /// Full URL of the metrics endpoint, e.g. `http://collector:4318/v1/metrics`.
    pub endpoint: Option<String>,
    /// Extra HTTP headers, e.g. `Authorization`. Values aren't logged.
    pub headers: BTreeMap<String, String>,
    /// Extra HTTP headers whose values are in files (header → file; read at
    /// start, surrounding whitespace ignored): for secrets.
    pub header_files: BTreeMap<String, String>,
    pub interval_ms: Option<u64>,
    pub timeout_ms: Option<u64>,
    pub temporality: Option<Temporality>,
    pub service_name: Option<String>,
    /// Identifies this server; default: a new id per start.
    pub service_instance_id: Option<String>,
    /// Extra resource attributes, e.g. `deployment.environment = "edge"`.
    pub resource: BTreeMap<String, String>,
}

pub(crate) const DEFAULT_ENDPOINT: &str = "http://localhost:4318/v1/metrics";
pub(crate) const DEFAULT_INTERVAL_MS: u64 = 60_000;
pub(crate) const DEFAULT_TIMEOUT_MS: u64 = 10_000;

/// The OTLP settings with config, environment and defaults applied.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Otlp {
    pub endpoint: String,
    pub headers: BTreeMap<String, String>,
    pub interval_ms: u64,
    pub timeout_ms: u64,
    pub temporality: Temporality,
    /// Resource attributes, including `service.*`.
    pub resource: BTreeMap<String, String>,
    /// Problems worth a WARN (e.g. an unsupported protocol in the environment).
    pub warnings: Vec<String>,
}

// Without the otel feature, `[telemetry.otlp]` is still parsed (to warn
// that it's ignored), but never resolved.
#[cfg_attr(not(feature = "otel"), allow(dead_code))]
impl OtlpConfig {
    /// Its headers, those in files too.
    fn headers_sent(&self, warnings: &mut Vec<String>) -> BTreeMap<String, String> {
        let (headers, problems) = with_files(&self.headers, &self.header_files);
        warnings.extend(problems);
        headers
    }

    /// Precedence like the OpenTelemetry SDKs: this config, then the
    /// metrics-specific variable, then the generic one, then the default.
    pub(crate) fn resolve(&self, env: impl Fn(&str) -> Option<String>) -> Otlp {
        let mut warnings = vec![];
        let endpoint = self
            .endpoint
            .clone()
            .or_else(|| env("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT"))
            .or_else(|| {
                env("OTEL_EXPORTER_OTLP_ENDPOINT")
                    .map(|base| format!("{}/v1/metrics", base.trim_end_matches('/')))
            })
            .unwrap_or_else(|| DEFAULT_ENDPOINT.to_string());
        if let Some(protocol) = env("OTEL_EXPORTER_OTLP_METRICS_PROTOCOL")
            .or_else(|| env("OTEL_EXPORTER_OTLP_PROTOCOL"))
            && protocol != "http/protobuf"
        {
            warnings.push(format!(
                "OTLP protocol {protocol:?} isn't supported; using http/protobuf"
            ));
        }
        let mut headers = BTreeMap::new();
        for var in [
            "OTEL_EXPORTER_OTLP_HEADERS",
            "OTEL_EXPORTER_OTLP_METRICS_HEADERS",
        ] {
            if let Some(list) = env(var) {
                headers.extend(parse_list(&list));
            }
        }
        headers.extend(self.headers_sent(&mut warnings));
        let millis = |own: Option<u64>, vars: &[&str], default: u64| {
            own.or_else(|| vars.iter().find_map(|v| env(v)?.trim().parse().ok()))
                .unwrap_or(default)
        };
        let interval_ms = millis(
            self.interval_ms,
            &["OTEL_METRIC_EXPORT_INTERVAL"],
            DEFAULT_INTERVAL_MS,
        )
        .max(1_000);
        let timeout_ms = millis(
            self.timeout_ms,
            &[
                "OTEL_EXPORTER_OTLP_METRICS_TIMEOUT",
                "OTEL_EXPORTER_OTLP_TIMEOUT",
            ],
            DEFAULT_TIMEOUT_MS,
        )
        .max(100);
        let temporality = self.temporality.unwrap_or_else(|| {
            match env("OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE")
                .map(|v| v.to_ascii_lowercase())
                .as_deref()
            {
                // `lowmemory` means delta for counters, which is all we send as sums.
                Some("delta") | Some("lowmemory") => Temporality::Delta,
                _ => Temporality::Cumulative,
            }
        });
        let resource = self.resource_of(&env);
        Otlp {
            endpoint,
            headers,
            interval_ms,
            timeout_ms,
            temporality,
            resource,
            warnings,
        }
    }

    /// Resource attributes, including `service.*`: what identifies this
    /// server, the same in metrics and traces.
    fn resource_of(&self, env: &impl Fn(&str) -> Option<String>) -> BTreeMap<String, String> {
        let mut resource = BTreeMap::new();
        if let Some(list) = env("OTEL_RESOURCE_ATTRIBUTES") {
            resource.extend(parse_list(&list));
        }
        resource.extend(self.resource.clone());
        let service_name = self
            .service_name
            .clone()
            .or_else(|| env("OTEL_SERVICE_NAME"))
            .or_else(|| resource.get("service.name").cloned())
            .unwrap_or_else(|| "flwrs".into());
        resource.insert("service.name".into(), service_name);
        resource.insert("service.version".into(), env!("CARGO_PKG_VERSION").into());
        // In cluster mode: the cluster's instance id (unless configured), and
        // the instance's labels, as `flwrs.label.<key>`.
        let cluster = crate::modules::cluster::identity();
        let instance = self
            .service_instance_id
            .clone()
            .or_else(|| resource.get("service.instance.id").cloned())
            .or_else(|| cluster.as_ref().map(|(id, _)| id.clone()))
            .unwrap_or_else(|| {
                // One per start, the same for metrics and traces.
                static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
                ID.get_or_init(|| ulid::Ulid::generate().to_string())
                    .clone()
            });
        resource.insert("service.instance.id".into(), instance);
        if let Some((id, labels)) = cluster {
            resource.insert("flwrs.cluster.instance.id".into(), id);
            for (key, value) in labels {
                resource
                    .entry(format!("flwrs.label.{key}"))
                    .or_insert(value);
            }
        }
        resource
    }
}

/// `[telemetry.traces]`: distributed tracing. Unset keys fall back to
/// `[telemetry.otlp]`'s, the standard `OTEL_*` environment variables, then
/// the defaults.
#[derive(Deserialize, Clone, Debug, Default, PartialEq, serde::Serialize, utoipa::ToSchema)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct TracesConfig {
    /// Full URL of the traces endpoint, e.g. `http://collector:4318/v1/traces`.
    /// Default: `[telemetry.otlp] endpoint`'s, with `/v1/traces`.
    pub endpoint: Option<String>,
    /// Extra HTTP headers, e.g. `Authorization`. Values aren't logged.
    /// `[telemetry.otlp]`'s are sent too when the endpoint is its.
    pub headers: BTreeMap<String, String>,
    /// Extra HTTP headers whose values are in files, as `[telemetry.otlp]`'s.
    pub header_files: BTreeMap<String, String>,
    pub timeout_ms: Option<u64>,
    /// The share of traces recorded (0 to 1; 0.01 = one in a hundred), decided
    /// where a trace starts. A scene can set its own.
    pub sample_rate: Option<f64>,
    /// Whether an event whose source got a W3C `traceparent` with it goes on
    /// with that trace (recorded if the caller records it). Default: true.
    pub continue_traces: Option<bool>,
}

/// One trace in a hundred.
pub(crate) const DEFAULT_SAMPLE_RATE: f64 = 0.01;

/// The tracing settings with config, environment and defaults applied.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(not(feature = "otel"), allow(dead_code))]
pub(crate) struct Traces {
    pub endpoint: String,
    pub headers: BTreeMap<String, String>,
    pub timeout_ms: u64,
    pub sample_rate: f64,
    pub continue_traces: bool,
    pub resource: BTreeMap<String, String>,
    pub warnings: Vec<String>,
}

impl TelemetryConfig {
    /// `[telemetry.traces]` resolved; `None`: tracing is off.
    pub(crate) fn traces(&self, env: impl Fn(&str) -> Option<String>) -> Option<Traces> {
        let config = self.traces.as_ref()?;
        let otlp = self.otlp.clone().unwrap_or_default();
        let mut warnings = vec![];
        // The metrics endpoint's sibling: the same collector, so the same
        // headers. Anywhere else gets only its own.
        let sibling = otlp
            .endpoint
            .as_deref()
            .and_then(|e| e.strip_suffix("/v1/metrics"))
            .map(|base| format!("{base}/v1/traces"));
        let mut headers = BTreeMap::new();
        for var in [
            "OTEL_EXPORTER_OTLP_HEADERS",
            "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
        ] {
            if let Some(list) = env(var) {
                headers.extend(parse_list(&list));
            }
        }
        let endpoint = match (&config.endpoint, sibling) {
            (Some(own), _) => own.clone(),
            (None, Some(sibling)) => {
                headers.extend(otlp.headers_sent(&mut warnings));
                sibling
            }
            (None, None) => env("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")
                .or_else(|| {
                    env("OTEL_EXPORTER_OTLP_ENDPOINT")
                        .map(|base| format!("{}/v1/traces", base.trim_end_matches('/')))
                })
                .unwrap_or_else(|| "http://localhost:4318/v1/traces".into()),
        };
        let own = with_files(&config.headers, &config.header_files);
        headers.extend(own.0);
        warnings.extend(own.1);
        if let Some(protocol) =
            env("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL").or_else(|| env("OTEL_EXPORTER_OTLP_PROTOCOL"))
            && protocol != "http/protobuf"
        {
            warnings.push(format!(
                "OTLP protocol {protocol:?} isn't supported; using http/protobuf"
            ));
        }
        let timeout_ms = config
            .timeout_ms
            .or_else(|| {
                [
                    "OTEL_EXPORTER_OTLP_TRACES_TIMEOUT",
                    "OTEL_EXPORTER_OTLP_TIMEOUT",
                ]
                .iter()
                .find_map(|v| env(v)?.trim().parse().ok())
            })
            .unwrap_or(DEFAULT_TIMEOUT_MS)
            .max(100);
        let from_env = || {
            let sampler = env("OTEL_TRACES_SAMPLER")?;
            match sampler.trim().trim_start_matches("parentbased_") {
                "always_on" => Some(1.0),
                "always_off" => Some(0.0),
                "traceidratio" => env("OTEL_TRACES_SAMPLER_ARG")?.trim().parse().ok(),
                _ => None,
            }
        };
        let mut sample_rate = config
            .sample_rate
            .or_else(from_env)
            .unwrap_or(DEFAULT_SAMPLE_RATE);
        if !(0.0..=1.0).contains(&sample_rate) {
            warnings.push(format!(
                "sample_rate {sample_rate} isn't between 0 and 1; using {DEFAULT_SAMPLE_RATE}"
            ));
            sample_rate = DEFAULT_SAMPLE_RATE;
        }
        Some(Traces {
            endpoint,
            headers,
            timeout_ms,
            sample_rate,
            continue_traces: config.continue_traces.unwrap_or(true),
            resource: otlp.resource_of(&env),
            warnings,
        })
    }
}

/// `k1=v1,k2=v2` with percent-encoded values (the W3C Baggage style the
/// OTEL variables use).
fn parse_list(list: &str) -> Vec<(String, String)> {
    list.split(',')
        .filter_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            let k = k.trim();
            (!k.is_empty()).then(|| (k.to_string(), percent_decode(v.trim())))
        })
        .collect()
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = s.get(i + 1..i + 3)
            && let Ok(b) = u8::from_str_radix(hex, 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let vars: BTreeMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| vars.get(k).cloned()
    }

    #[test]
    fn file_sinks() {
        let config: TelemetryConfig = toml::from_str(
            r#"
            [[file]]
            format = "sqlite"
            dir = "x"
            partition = "6h"
            max_age = "2w"

            [[file]]
            format = "otlp-json"
            "#,
        )
        .unwrap();
        let sqlite = config.files[0].resolve().unwrap();
        assert_eq!(sqlite.format, FileFormat::Sqlite);
        assert_eq!(sqlite.partition, Duration::from_secs(6 * 3_600));
        assert_eq!(sqlite.max_age, Some(Duration::from_secs(14 * 86_400)));
        assert_eq!(sqlite.interval, Duration::from_secs(10));
        assert_eq!(sqlite.flush_interval, Duration::from_secs(60));
        let otlp = config.files[1].resolve().unwrap();
        assert_eq!(
            (otlp.max_files, otlp.max_bytes, otlp.compress),
            (Some(30), Some(1 << 30), true),
            "defaults: a month of daily files, 1 GiB"
        );
        assert_eq!(otlp.partition, Duration::from_secs(86_400));

        let mut bad = config.files[0].clone();
        bad.partition = "30s".into();
        assert!(bad.resolve().unwrap_err().contains("at least 1m"));
        bad.partition = "1y".into();
        assert!(bad.resolve().unwrap_err().contains("unknown unit"));
        let mut unlimited = config.files[0].clone();
        (unlimited.max_files, unlimited.max_bytes) = (0, 0);
        let unlimited = unlimited.resolve().unwrap();
        assert_eq!(
            (unlimited.max_files, unlimited.max_bytes),
            (None, None),
            "0 = no limit"
        );
        assert!(
            toml::from_str::<TelemetryConfig>("[[file]]\nformat = \"csv\"").is_err(),
            "unknown format"
        );
        assert!(
            toml::from_str::<TelemetryConfig>("[[file]]\nformat = \"influx\"\nrotate = 1").is_err()
        );
    }

    #[test]
    fn defaults() {
        let o = OtlpConfig::default().resolve(env(&[]));
        assert_eq!(o.endpoint, DEFAULT_ENDPOINT);
        assert_eq!((o.interval_ms, o.timeout_ms), (60_000, 10_000));
        assert_eq!(o.temporality, Temporality::Cumulative);
        assert_eq!(o.resource["service.name"], "flwrs");
        assert_eq!(o.resource["service.instance.id"].len(), 26, "a ULID");
        assert!(o.warnings.is_empty());
    }

    #[test]
    fn environment_then_config_wins() {
        let vars = env(&[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "https://otel.example:4318/"),
            ("OTEL_EXPORTER_OTLP_HEADERS", "api-key=abc%3D,x-team=edge"),
            ("OTEL_METRIC_EXPORT_INTERVAL", "15000"),
            ("OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE", "Delta"),
            (
                "OTEL_RESOURCE_ATTRIBUTES",
                "deployment.environment=prod,service.instance.id=gw-1",
            ),
            ("OTEL_SERVICE_NAME", "plant-7"),
            ("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc"),
        ]);
        let o = OtlpConfig::default().resolve(&vars);
        assert_eq!(o.endpoint, "https://otel.example:4318/v1/metrics");
        assert_eq!(o.headers["api-key"], "abc=");
        assert_eq!(o.interval_ms, 15_000);
        assert_eq!(o.temporality, Temporality::Delta);
        assert_eq!(o.resource["deployment.environment"], "prod");
        assert_eq!(o.resource["service.instance.id"], "gw-1");
        assert_eq!(o.resource["service.name"], "plant-7");
        assert!(o.warnings[0].contains("grpc"));

        let config = OtlpConfig {
            endpoint: Some("http://local:4318/v1/metrics".into()),
            headers: BTreeMap::from([("x-team".into(), "core".into())]),
            temporality: Some(Temporality::Cumulative),
            service_name: Some("from-config".into()),
            ..Default::default()
        };
        let o = config.resolve(&vars);
        assert_eq!(o.endpoint, "http://local:4318/v1/metrics");
        assert_eq!(
            o.headers["x-team"], "core",
            "config overrides the environment"
        );
        assert_eq!(o.headers["api-key"], "abc=");
        assert_eq!(o.temporality, Temporality::Cumulative);
        assert_eq!(o.resource["service.name"], "from-config");
        // The metrics-specific endpoint is used as is.
        let o = OtlpConfig::default().resolve(env(&[(
            "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
            "http://m:9/custom",
        )]));
        assert_eq!(o.endpoint, "http://m:9/custom");
    }

    #[test]
    fn who_may_read_the_metrics() {
        let resolve = |toml: &str| toml::from_str::<PrometheusConfig>(toml).unwrap().resolve();
        assert_eq!(resolve(""), Ok(PrometheusAccess::Api));
        assert_eq!(resolve("public = true"), Ok(PrometheusAccess::Public));
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), "0123456789abcdef\n").unwrap();
        let named = format!("token_file = {:?}", file.path());
        assert_eq!(
            resolve(&named),
            Ok(PrometheusAccess::Token("0123456789abcdef".into()))
        );
        for bad in [
            "token = \"short\"".to_string(),
            "token_file = \"/nowhere/token\"".into(),
            "public = true\ntoken = \"0123456789abcdef\"".into(),
            format!("{named}\ntoken = \"0123456789abcdef\""),
        ] {
            assert!(resolve(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn headers_come_from_files_too() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), "Bearer t\n").unwrap();
        let path = file.path().display().to_string();
        let config: TelemetryConfig = toml::from_str(&format!(
            "[otlp]\nendpoint = \"http://c:4318/v1/metrics\"\nheaders = {{ x-team = \"core\" }}\n\
             header_files = {{ authorization = {path:?}, api-key = \"/nowhere/key\", X-Team = {path:?} }}\n\
             [traces]\nheader_files = {{ x-own = {path:?} }}\n"
        ))
        .unwrap();
        let o = config.otlp.as_ref().unwrap().resolve(|_| None);
        assert_eq!(o.headers["authorization"], "Bearer t");
        assert_eq!(o.headers["x-team"], "core", "a plain value wins");
        assert_eq!(o.headers.len(), 2);
        assert_eq!(o.warnings.len(), 2, "{:?}", o.warnings);
        assert!(o.warnings.iter().any(|w| w.contains("api-key isn't sent")));
        assert!(!o.warnings.iter().any(|w| w.contains("Bearer")));
        // The same collector: its headers go with the traces, and their own.
        let traces = config.traces(|_| None).unwrap();
        assert_eq!(traces.headers["authorization"], "Bearer t");
        assert_eq!(traces.headers["x-own"], "Bearer t");
        // Another collector never gets them.
        let mut elsewhere = config.clone();
        elsewhere.traces.as_mut().unwrap().endpoint = Some("http://other/v1/traces".into());
        let traces = elsewhere.traces(|_| None).unwrap();
        assert_eq!(traces.headers.keys().collect::<Vec<_>>(), ["x-own"]);
    }
}
