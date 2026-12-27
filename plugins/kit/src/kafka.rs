//! (feature `kafka`) Kafka for the Kafka plugins: the connection settings
//! (a clap struct for the plugins' command lines, the same settings as the
//! launch args' JSON for configurators, and the launch-args schema
//! properties, [`schema_properties`]) → a krafka client (TLS through rustls
//! on aws-lc-rs, SASL PLAIN / SCRAM), and what the source and sink share:
//! which errors may pass ([`retryable`]), records' headers as payload
//! values, the pre-flight check of topics.

use crate::configurator::Problem;
use clap::{Args, ValueEnum};
use flwrs_types::value::Value;
use krafka::KrafkaError;
use krafka::error::ErrorCode;
use serde::Deserialize;
use serde_json::{Map, Value as Json, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use krafka;

/// The SASL password's environment variable (a secret: never on the
/// command line).
pub const PASSWORD_ENV: &str = "KAFKA_PASSWORD";
/// Set by the server (to its instance's id) when the node runs on several
/// instances at once.
pub const SPREAD_ENV: &str = "FLWRS_SPREAD";

/// The connection's launch args (and command-line flags).
pub const KEYS: &[&str] = &[
    "bootstrap",
    "tls",
    "tls_ca",
    "tls_cert",
    "tls_key",
    "insecure_skip_verify",
    "sasl_mechanism",
    "username",
    "client_id",
    "connect_timeout_ms",
    "request_timeout_ms",
];

/// The connection's flags, flattened into a plugin's `Args`.
#[derive(Args, Debug, Clone, Default)]
pub struct ConnectionArgs {
    /// The brokers to start from: host:port, comma-separated
    #[arg(long)]
    pub bootstrap: String,
    /// Connect over TLS
    #[arg(long)]
    pub tls: bool,
    /// PEM file: the CA(s) of the brokers' certificates (default: the bundled Mozilla roots)
    #[arg(long)]
    pub tls_ca: Option<PathBuf>,
    /// PEM file: a client certificate (mTLS)
    #[arg(long)]
    pub tls_cert: Option<PathBuf>,
    /// PEM file: the client certificate's key
    #[arg(long)]
    pub tls_key: Option<PathBuf>,
    /// Development only: accept any broker certificate
    #[arg(long)]
    pub insecure_skip_verify: bool,
    /// SASL: plain, scram_sha256 or scram_sha512 (the password comes from KAFKA_PASSWORD)
    #[arg(long, value_enum)]
    pub sasl_mechanism: Option<SaslMechanism>,
    /// SASL user name
    #[arg(long)]
    pub username: Option<String>,
    /// The client id the brokers see (default flwrs-<node id>)
    #[arg(long)]
    pub client_id: Option<String>,
    /// How long a connection may take, in milliseconds
    #[arg(long)]
    pub connect_timeout_ms: Option<u64>,
    /// How long a request may take, in milliseconds
    #[arg(long)]
    pub request_timeout_ms: Option<u64>,
}

impl ConnectionArgs {
    /// The settings as the launch args' JSON (files as their paths).
    pub fn form(&self) -> Map<String, Json> {
        let mut out = Map::new();
        out.insert("bootstrap".into(), json!(self.bootstrap));
        out.insert("tls".into(), json!(self.tls));
        out.insert(
            "insecure_skip_verify".into(),
            json!(self.insecure_skip_verify),
        );
        for (key, path) in [
            ("tls_ca", &self.tls_ca),
            ("tls_cert", &self.tls_cert),
            ("tls_key", &self.tls_key),
        ] {
            if let Some(p) = path {
                out.insert(key.into(), json!(p));
            }
        }
        if let Some(m) = self.sasl_mechanism {
            out.insert("sasl_mechanism".into(), json!(m.name()));
        }
        for (key, value) in [("username", &self.username), ("client_id", &self.client_id)] {
            if let Some(v) = value {
                out.insert(key.into(), json!(v));
            }
        }
        for (key, value) in [
            ("connect_timeout_ms", self.connect_timeout_ms),
            ("request_timeout_ms", self.request_timeout_ms),
        ] {
            if let Some(v) = value {
                out.insert(key.into(), json!(v));
            }
        }
        out
    }
}

#[derive(ValueEnum, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SaslMechanism {
    #[value(name = "plain")]
    Plain,
    #[value(name = "scram_sha256")]
    ScramSha256,
    #[value(name = "scram_sha512")]
    ScramSha512,
}

impl SaslMechanism {
    pub fn name(self) -> &'static str {
        match self {
            SaslMechanism::Plain => "plain",
            SaslMechanism::ScramSha256 => "scram_sha256",
            SaslMechanism::ScramSha512 => "scram_sha512",
        }
    }
}

/// The connection's launch args as JSON.
#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct ConnectionForm {
    pub bootstrap: String,
    #[serde(default)]
    pub tls: bool,
    pub tls_ca: Option<String>,
    pub tls_cert: Option<String>,
    pub tls_key: Option<String>,
    #[serde(default)]
    pub insecure_skip_verify: bool,
    pub sasl_mechanism: Option<SaslMechanism>,
    pub username: Option<String>,
    pub client_id: Option<String>,
    pub connect_timeout_ms: Option<u64>,
    pub request_timeout_ms: Option<u64>,
}

impl ConnectionForm {
    /// Takes the connection's fields out of `launch_args` (the rest is the
    /// plugin's). The password never comes as a launch arg (it's in
    /// [`PASSWORD_ENV`]): dropped if given.
    pub fn take(launch_args: &mut Map<String, Json>) -> Result<ConnectionForm, Vec<String>> {
        let mut part = Map::new();
        for key in KEYS {
            if let Some(v) = launch_args.remove(*key) {
                part.insert((*key).into(), v);
            }
        }
        launch_args.remove("password");
        if !part.contains_key("bootstrap") {
            return Err(vec![
                "bootstrap: the brokers to start from are needed".into(),
            ]);
        }
        serde_json::from_value(Json::Object(part)).map_err(|e| vec![format!("connection: {e}")])
    }

    /// Every problem, or the connection; uploads in `dir`, the password
    /// given (from [`PASSWORD_ENV`]).
    pub fn check_in(self, dir: &Path, password: Option<String>) -> Result<Connection, Vec<String>> {
        let mut problems = vec![];
        let bootstrap: Vec<String> = self
            .bootstrap
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        if bootstrap.is_empty() {
            problems.push("bootstrap: at least one broker (host:port) is needed".into());
        }
        for b in &bootstrap {
            let port = b.rsplit_once(':').map(|(_, p)| p);
            if port
                .and_then(|p| p.parse::<u16>().ok())
                .is_none_or(|p| p == 0)
            {
                problems.push(format!("bootstrap: {b:?} isn't host:port"));
            }
        }
        let file =
            |name: &Option<String>| name.as_ref().filter(|n| !n.is_empty()).map(|n| dir.join(n));
        let (ca, cert, key) = (
            file(&self.tls_ca),
            file(&self.tls_cert),
            file(&self.tls_key),
        );
        if !self.tls
            && (ca.is_some() || cert.is_some() || key.is_some() || self.insecure_skip_verify)
        {
            problems.push("tls_ca, tls_cert, tls_key and insecure_skip_verify need tls".into());
        }
        if cert.is_some() != key.is_some() {
            problems.push("tls_cert and tls_key go together (mTLS)".into());
        }
        let password = password.filter(|p| !p.is_empty());
        let username = self.username.clone().filter(|u| !u.is_empty());
        let sasl = match (self.sasl_mechanism, username) {
            (Some(m), Some(user)) => match password {
                Some(p) => Some((m, user, p)),
                None => {
                    problems.push(format!(
                        "sasl_mechanism: the password ({PASSWORD_ENV}) is missing"
                    ));
                    None
                }
            },
            (Some(_), None) => {
                problems.push("sasl_mechanism needs a username".into());
                None
            }
            (None, Some(_)) => {
                problems.push("username needs a sasl_mechanism".into());
                None
            }
            (None, None) => {
                if password.is_some() {
                    problems.push(format!("{PASSWORD_ENV} is set but sasl_mechanism isn't"));
                }
                None
            }
        };
        let ms = |v: Option<u64>, default: u64, what: &str, problems: &mut Vec<String>| {
            let v = v.unwrap_or(default);
            if v == 0 {
                problems.push(format!("{what} must be at least 1"));
            }
            Duration::from_millis(v)
        };
        let connect_timeout = ms(
            self.connect_timeout_ms,
            10_000,
            "connect_timeout_ms",
            &mut problems,
        );
        let request_timeout = ms(
            self.request_timeout_ms,
            30_000,
            "request_timeout_ms",
            &mut problems,
        );
        if !problems.is_empty() {
            return Err(problems);
        }
        Ok(Connection {
            bootstrap,
            tls: self.tls.then_some(TlsFiles {
                ca,
                client: cert.zip(key),
                insecure: self.insecure_skip_verify,
            }),
            sasl,
            client_id: self.client_id.filter(|c| !c.is_empty()),
            connect_timeout,
            request_timeout,
        })
    }
}

/// TLS settings: the CA file (else the public roots), a client certificate
/// and key.
#[derive(Debug, Clone)]
pub struct TlsFiles {
    pub ca: Option<PathBuf>,
    pub client: Option<(PathBuf, PathBuf)>,
    pub insecure: bool,
}

/// Checked connection settings.
#[derive(Clone)]
pub struct Connection {
    pub bootstrap: Vec<String>,
    pub tls: Option<TlsFiles>,
    sasl: Option<(SaslMechanism, String, String)>,
    pub client_id: Option<String>,
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("bootstrap", &self.bootstrap)
            .field("tls", &self.tls)
            .field("sasl", &self.sasl.as_ref().map(|(m, u, _)| (m, u)))
            .field("client_id", &self.client_id)
            .finish()
    }
}

impl Connection {
    /// The brokers, for messages.
    pub fn describe(&self) -> String {
        self.bootstrap.join(",")
    }

    /// The client id: the configured one, else `flwrs-<node>`.
    pub fn client_id_for(&self, node: &str) -> String {
        self.client_id
            .clone()
            .unwrap_or_else(|| format!("flwrs-{node}"))
    }

    /// A client handle on the cluster (`node`: the node's id, for the
    /// default client id). Fails when no broker answers.
    pub async fn connect(&self, node: &str) -> krafka::Result<krafka::Kafka> {
        use krafka::auth::{AuthConfig, TlsConfig};
        let tls = self.tls.as_ref().map(|t| {
            let mut tls = if t.insecure {
                TlsConfig::insecure()
            } else {
                TlsConfig::new()
            };
            if let Some(ca) = &t.ca {
                tls = tls.with_ca_cert(ca.to_string_lossy());
            }
            if let Some((cert, key)) = &t.client {
                tls = tls.with_client_cert(cert.to_string_lossy(), key.to_string_lossy());
            }
            tls
        });
        let mut security = match &self.sasl {
            Some((SaslMechanism::Plain, u, p)) => AuthConfig::sasl_plain(u, p),
            Some((SaslMechanism::ScramSha256, u, p)) => AuthConfig::sasl_scram_sha256(u, p),
            Some((SaslMechanism::ScramSha512, u, p)) => AuthConfig::sasl_scram_sha512(u, p),
            None => match &tls {
                Some(_) => AuthConfig::ssl(TlsConfig::new()),
                None => AuthConfig::plaintext(),
            },
        };
        if let Some(tls) = tls {
            security = security.with_tls(tls);
        }
        krafka::Kafka::builder(self.bootstrap.join(","))
            .client_id(self.client_id_for(node))
            .security(security)
            .connect_timeout(self.connect_timeout)
            .request_timeout(self.request_timeout)
            .allow_auto_create_topics(false)
            .connect()
            .await
    }
}

/// Whether trying again may succeed (a broker away, a timeout, a leader
/// moving, a transaction to abort, a fenced or closed client to build
/// again); else the request itself is wrong (too large, not allowed, an
/// invalid topic).
pub fn retryable(e: &KrafkaError) -> bool {
    e.is_retriable()
        || e.requires_abort()
        || matches!(
            e,
            KrafkaError::Network(_)
                | KrafkaError::Timeout { .. }
                | KrafkaError::DeliveryTimeout { .. }
                | KrafkaError::Fenced { .. }
                | KrafkaError::Closed { .. }
                | KrafkaError::OutOfOrderSequence { .. }
        )
}

/// Whether the error says a topic doesn't exist.
pub fn is_unknown_topic(e: &KrafkaError) -> bool {
    matches!(
        e,
        KrafkaError::UnknownTopic { .. }
            | KrafkaError::Broker {
                code: ErrorCode::UnknownTopicOrPartition | ErrorCode::UnknownTopicId,
                ..
            }
    )
}

/// Whether the brokers have share groups (`share.version` ≥ 1, Kafka 4.2+).
pub async fn has_share_groups(kafka: &krafka::Kafka) -> krafka::Result<bool> {
    let features = kafka
        .admin()
        .describe_features(krafka::admin::DescribeFeaturesOptions::default())
        .await?;
    Ok(features
        .finalized
        .iter()
        .any(|f| f.name == "share.version" && f.max_version_level >= 1))
}

/// The pre-flight check of a connection and its topics: no broker
/// answering is retryable (it may come up), a missing topic permanent
/// (topics aren't created).
pub async fn preflight(
    connection: &Connection,
    node: &str,
    topics: &[String],
    share_groups: bool,
) -> Vec<Problem> {
    let wait = connection.request_timeout + connection.connect_timeout;
    let check = async {
        let kafka = match connection.connect(node).await {
            Ok(k) => k,
            Err(e) => {
                let message = format!("Kafka {}: {e}", connection.describe());
                return vec![if e.is_authentication_error() {
                    Problem::permanent(message)
                } else {
                    Problem::retryable(message)
                }];
            }
        };
        let mut problems = vec![];
        if !topics.is_empty() {
            match kafka
                .admin()
                .describe_topics(topics, krafka::admin::DescribeTopicsOptions::default())
                .await
            {
                Ok(described) => {
                    for topic in topics {
                        match described.get(topic) {
                            Some(Ok(_)) => {}
                            Some(Err(e)) if is_unknown_topic(e) => problems
                                .push(Problem::permanent(format!("topic {topic:?} doesn't exist"))),
                            Some(Err(e)) if e.is_authorization_error() => {
                                problems.push(Problem::permanent(format!("topic {topic:?}: {e}")))
                            }
                            Some(Err(e)) => {
                                problems.push(Problem::retryable(format!("topic {topic:?}: {e}")))
                            }
                            None => problems
                                .push(Problem::permanent(format!("topic {topic:?} doesn't exist"))),
                        }
                    }
                }
                Err(e) => problems.push(Problem::retryable(format!("topics: {e}"))),
            }
        }
        if share_groups {
            match has_share_groups(&kafka).await {
                Ok(true) => {}
                Ok(false) => problems.push(Problem::permanent(
                    "mode share: the brokers have no share groups (share.version; Kafka 4.2+)",
                )),
                Err(e) => problems.push(Problem::retryable(format!("the brokers' features: {e}"))),
            }
        }
        problems
    };
    match tokio::time::timeout(wait, check).await {
        Ok(problems) => problems,
        Err(_) => vec![Problem::retryable(format!(
            "Kafka {}: no answer within {} s",
            connection.describe(),
            wait.as_secs()
        ))],
    }
}

/// Runs `f` on a runtime of its own (configurators are synchronous).
pub fn block_on<T>(f: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
        .block_on(f)
}

/// A record's headers as a payload value: a list of `{key, value}`
/// objects, in order (repeated keys kept; a null value as null).
pub fn headers_value(headers: &krafka::Headers) -> Value {
    Value::Array(
        headers
            .iter()
            .map(|(k, v)| {
                Value::Object(vec![
                    ("key".into(), Value::String(k.to_string())),
                    (
                        "value".into(),
                        v.map_or(Value::Null, |b| Value::Bytes(b.to_vec())),
                    ),
                ])
            })
            .collect(),
    )
}

/// Headers from a payload value as [`headers_value`] makes it (values as
/// bytes or text).
pub fn headers_of(value: &Value) -> Result<krafka::Headers, String> {
    let mut headers = krafka::Headers::new();
    let items = match value {
        Value::Null => return Ok(headers),
        Value::Array(items) => items,
        other => return Err(format!("headers: a list, not a {}", other.type_name())),
    };
    for (i, item) in items.iter().enumerate() {
        let Value::Object(fields) = item else {
            return Err(format!("headers[{i}]: an object with key and value"));
        };
        let get = |name: &str| fields.iter().find(|(k, _)| k == name).map(|(_, v)| v);
        let key = match get("key") {
            Some(Value::String(k)) if !k.is_empty() => k.clone(),
            _ => return Err(format!("headers[{i}].key: a non-empty string")),
        };
        let value = match get("value") {
            None | Some(Value::Null) => None,
            Some(Value::Bytes(b)) => Some(bytes::Bytes::from(b.clone())),
            Some(Value::String(s)) => Some(bytes::Bytes::from(s.clone().into_bytes())),
            Some(other) => {
                return Err(format!(
                    "headers[{i}].value: bytes or text, not a {}",
                    other.type_name()
                ));
            }
        };
        headers.append(key, value);
    }
    Ok(headers)
}

/// The launch-args schema properties of the connection (group
/// Connection, Authentication, TLS), which the plugins' schemas include.
pub fn schema_properties() -> Json {
    let group = |group: &str, order: u32, advanced: bool, mut v: Json| {
        let o = v.as_object_mut().expect("an object");
        o.insert("x-flwrs-group".into(), group.into());
        o.insert("x-flwrs-order".into(), order.into());
        if advanced {
            o.insert("x-flwrs-advanced".into(), true.into());
        }
        v
    };
    let upload = |title: &str, description: &str| {
        json!({ "title": title, "description": description, "type": "string",
                "x-flwrs-launch": { "via": "file", "source": "upload" } })
    };
    let mut key = upload(
        "Client key",
        "Uploaded PEM file: the client certificate's private key.",
    );
    key["writeOnly"] = true.into();
    json!({
        "bootstrap": group("Connection", 100, false, json!({
            "title": "Brokers", "description": "The brokers to start from: host:port, comma-separated (e.g. kafka-0:9092,kafka-1:9092).",
            "type": "string", "minLength": 1 })),
        "client_id": group("Connection", 101, true, json!({
            "title": "Client id", "description": "The client id the brokers see (quotas, logs). Default: flwrs-<node id>.",
            "type": "string" })),
        "connect_timeout_ms": group("Connection", 102, true, json!({
            "title": "Connect timeout (ms)", "type": "integer", "minimum": 1, "default": 10000 })),
        "request_timeout_ms": group("Connection", 103, true, json!({
            "title": "Request timeout (ms)", "type": "integer", "minimum": 1, "default": 30000 })),
        "sasl_mechanism": group("Authentication", 110, false, json!({
            "title": "SASL mechanism", "description": "SASL authentication (over TLS or not): plain, scram_sha256 or scram_sha512. Left out: none.",
            "enum": ["plain", "scram_sha256", "scram_sha512"] })),
        "username": group("Authentication", 111, false, json!({
            "title": "User name", "type": "string" })),
        "password": group("Authentication", 112, false, json!({
            "title": "Password", "type": "string", "writeOnly": true,
            "x-flwrs-launch": { "via": "env", "alias": PASSWORD_ENV } })),
        "tls": group("TLS", 120, false, json!({
            "title": "TLS", "description": "Connect to the brokers over TLS.", "type": "boolean", "default": false })),
        "tls_ca": group("TLS", 121, false, upload("CA certificate", "Uploaded PEM file with the CA(s) of the brokers' certificates. Default: the bundled Mozilla roots.")),
        "tls_cert": group("TLS", 122, false, upload("Client certificate", "Uploaded PEM file: a client certificate (mTLS), with tls_key.")),
        "tls_key": group("TLS", 123, false, key),
        "insecure_skip_verify": group("TLS", 124, true, json!({
            "title": "Skip certificate checks", "description": "Development only: accept any broker certificate.",
            "type": "boolean", "default": false })),
    })
}

/// `schema` (a plugin's launch-args schema) with the connection's
/// properties, and `bootstrap` required.
pub fn with_connection_parts(schema: &Json) -> Json {
    let mut schema = schema.clone();
    let properties = schema["properties"].as_object_mut().expect("properties");
    if let Json::Object(parts) = schema_properties() {
        for (k, v) in parts {
            properties.insert(k, v);
        }
    }
    let required = schema
        .as_object_mut()
        .expect("an object")
        .entry("required")
        .or_insert_with(|| json!([]));
    if let Some(list) = required.as_array_mut()
        && !list.iter().any(|v| v == "bootstrap")
    {
        list.insert(0, json!("bootstrap"));
    }
    schema
}

/// The package test's check: `path` (a launch-args schema) has the kit's
/// connection parts; `FLWRS_UPDATE=1` writes them in.
pub fn check_schema_file(path: &Path) {
    let text = std::fs::read_to_string(path).expect("the schema");
    let schema: Json = serde_json::from_str(&text).expect("JSON");
    let expected = with_connection_parts(&schema);
    if expected != schema {
        if std::env::var_os("FLWRS_UPDATE").is_some() {
            let text = serde_json::to_string_pretty(&expected).expect("JSON") + "\n";
            std::fs::write(path, text).expect("written");
        } else {
            panic!(
                "{}: the connection parts differ from the kit's (FLWRS_UPDATE=1 rewrites)",
                path.display()
            );
        }
    }
}

/// Tests: the brokers `FLWRS_TEST_KAFKA` names (`host:port`, plain TCP), if
/// set.
pub fn test_bootstrap() -> Option<String> {
    std::env::var("FLWRS_TEST_KAFKA")
        .ok()
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(args: Json, password: Option<&str>) -> Result<Connection, Vec<String>> {
        let Json::Object(mut map) = args else {
            panic!()
        };
        let form = ConnectionForm::take(&mut map)?;
        assert!(map.is_empty(), "{map:?}");
        form.check_in(Path::new("cfg"), password.map(str::to_string))
    }

    #[test]
    fn reads_the_connection() {
        let c = check(
            json!({"bootstrap": "a:9092, b:9093", "tls": true, "tls_ca": "ca.pem",
                   "sasl_mechanism": "scram_sha512", "username": "u"}),
            Some("p"),
        )
        .unwrap();
        assert_eq!(c.bootstrap, ["a:9092", "b:9093"]);
        assert_eq!(
            c.tls.as_ref().unwrap().ca,
            Some(Path::new("cfg").join("ca.pem"))
        );
        assert_eq!(c.client_id_for("n1"), "flwrs-n1");
        assert_eq!(c.request_timeout, Duration::from_secs(30));
    }

    #[test]
    fn reports_every_problem() {
        let e = check(
            json!({"bootstrap": "a, b:x", "tls_cert": "c.pem", "username": "u",
                   "connect_timeout_ms": 0}),
            None,
        )
        .unwrap_err();
        for expected in [
            "\"a\" isn't host:port",
            "\"b:x\" isn't host:port",
            "need tls",
            "go together",
            "username needs",
            "connect_timeout_ms",
        ] {
            assert!(
                e.iter().any(|p| p.contains(expected)),
                "{expected:?} not in {e:?}"
            );
        }
        let e = check(
            json!({"bootstrap": "a:1", "sasl_mechanism": "plain", "username": "u"}),
            None,
        )
        .unwrap_err();
        assert!(e[0].contains(PASSWORD_ENV), "{e:?}");
        assert!(check(json!({"tls": true}), None).is_err());
    }

    #[test]
    fn the_flags_give_the_same_form() {
        use clap::Parser;
        #[derive(Parser)]
        struct A {
            #[command(flatten)]
            c: ConnectionArgs,
        }
        let a = A::try_parse_from([
            "x",
            "--bootstrap",
            "a:1",
            "--tls",
            "--tls-ca",
            "ca.pem",
            "--sasl-mechanism",
            "plain",
            "--username",
            "u",
            "--request-timeout-ms",
            "5",
        ])
        .unwrap();
        let mut form = a.c.form();
        let parsed = ConnectionForm::take(&mut form).unwrap();
        assert_eq!(parsed.sasl_mechanism, Some(SaslMechanism::Plain));
        assert_eq!(parsed.tls_ca.as_deref(), Some("ca.pem"));
        assert_eq!(parsed.request_timeout_ms, Some(5));
    }

    #[test]
    fn headers_round_trip() {
        let mut h = krafka::Headers::new();
        h.append("a", Some(bytes::Bytes::from_static(b"1")));
        h.append("a", None);
        let v = headers_value(&h);
        let back = headers_of(&v).unwrap();
        assert_eq!(headers_value(&back), v);
        let text = Value::Array(vec![Value::Object(vec![
            ("key".into(), Value::String("k".into())),
            ("value".into(), Value::String("v".into())),
        ])]);
        assert_eq!(headers_of(&text).unwrap().get_str("k"), Some("v"));
        assert!(headers_of(&Value::I32(1)).is_err());
    }

    #[test]
    fn the_schema_properties_match_the_keys() {
        let props = schema_properties();
        let mut names: Vec<&str> = props
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .filter(|k| *k != "password")
            .collect();
        names.sort_unstable();
        let mut keys = KEYS.to_vec();
        keys.sort_unstable();
        assert_eq!(names, keys);
    }
}

/// (tests; hidden) Topics a test makes on the `FLWRS_TEST_KAFKA` brokers:
/// `test_<ulid>` names, deleted when the test ends (with any `test_` topic
/// over 30 minutes old: a killed test's).
#[doc(hidden)]
pub mod testing {
    use super::*;
    use krafka::admin::{CreateTopicsOptions, DeleteTopicsOptions, ListTopicsOptions, NewTopic};

    /// A connection to the test brokers (plain TCP).
    pub fn connection(bootstrap: &str) -> Connection {
        ConnectionForm {
            bootstrap: bootstrap.into(),
            tls: false,
            tls_ca: None,
            tls_cert: None,
            tls_key: None,
            insecure_skip_verify: false,
            sasl_mechanism: None,
            username: None,
            client_id: Some("flwrs-test".into()),
            connect_timeout_ms: None,
            request_timeout_ms: None,
        }
        .check_in(Path::new("."), None)
        .expect("a test connection")
    }

    /// A fresh `test_<ulid>` name.
    pub fn test_name() -> String {
        format!("test_{}", ulid::Ulid::generate().to_string().to_lowercase())
    }

    fn stale(name: &str) -> bool {
        let Some(id) = name.strip_prefix("test_") else {
            return false;
        };
        let id = id.get(..26).unwrap_or(id);
        ulid::Ulid::from_string(&id.to_uppercase()).is_ok_and(|id| {
            id.datetime()
                .elapsed()
                .is_ok_and(|age| age > Duration::from_secs(30 * 60))
        })
    }

    /// A topic made for a test, deleted when dropped, with the group named
    /// after it (the tests' `group_id`).
    pub struct Topic {
        pub name: String,
        bootstrap: String,
    }

    impl Topic {
        /// Makes `test_<ulid>` with `partitions` partitions.
        pub async fn new(bootstrap: &str, partitions: i32) -> Topic {
            let kafka = connection(bootstrap).connect("test").await.expect("Kafka");
            let name = test_name();
            let topic = NewTopic::new(name.clone(), partitions, 1).expect("a topic");
            let created = kafka
                .admin()
                .create_topics([topic], CreateTopicsOptions::default())
                .await
                .expect("created");
            for (_, r) in created {
                r.expect("created");
            }
            Topic {
                name,
                bootstrap: bootstrap.into(),
            }
        }
    }

    impl Drop for Topic {
        fn drop(&mut self) {
            let (name, bootstrap) = (self.name.clone(), self.bootstrap.clone());
            // On a thread and runtime of its own: drops run inside tests'
            // runtimes too.
            let done = std::thread::spawn(move || {
                block_on(async {
                    let Ok(kafka) = connection(&bootstrap).connect("test").await else {
                        return;
                    };
                    let admin = kafka.admin();
                    // The group first: its members have left with the plugin.
                    let mut groups = vec![name.clone()];
                    if let Ok(by_broker) = admin.list_consumer_groups(Default::default()).await {
                        groups.extend(
                            by_broker
                                .into_values()
                                .flatten()
                                .flatten()
                                .map(|g| g.group_id)
                                .filter(|g| stale(g)),
                        );
                    }
                    // A member that's leaving still counts for a moment, one
                    // whose plugin was killed until its session times out
                    // (the tests' classic groups: 6 s); one that outlasts
                    // the wait goes with the stale ones later.
                    let until = std::time::Instant::now() + Duration::from_secs(10);
                    while !groups.is_empty() && std::time::Instant::now() < until {
                        let Ok(Ok(results)) = tokio::time::timeout(
                            Duration::from_secs(15),
                            admin.delete_consumer_groups(&groups, Default::default()),
                        )
                        .await
                        else {
                            break;
                        };
                        groups.retain(|g| {
                            matches!(
                                results.get(g),
                                Some(Err(krafka::error::KrafkaError::Broker {
                                    code: krafka::error::ErrorCode::NonEmptyGroup,
                                    ..
                                }))
                            )
                        });
                        if !groups.is_empty() {
                            tokio::time::sleep(Duration::from_millis(250)).await;
                        }
                    }
                    let mut names = vec![name];
                    if let Ok(all) = admin.list_topics(ListTopicsOptions::default()).await {
                        names.extend(all.into_iter().filter(|t| stale(t)));
                    }
                    let _ = tokio::time::timeout(
                        Duration::from_secs(15),
                        admin.delete_topics(names, DeleteTopicsOptions::default()),
                    )
                    .await;
                });
            });
            let _ = done.join();
        }
    }

    /// A record to write: key, value, headers.
    pub type TestRecord<'a> = (Option<&'a str>, Option<Vec<u8>>, Vec<(&'a str, &'a str)>);

    /// Writes records to partition 0 of `topic`.
    pub async fn produce(
        bootstrap: &str,
        topic: &str,
        records: Vec<TestRecord<'_>>,
    ) -> Result<(), String> {
        let kafka = connection(bootstrap)
            .connect("test")
            .await
            .map_err(|e| e.to_string())?;
        let producer = kafka.producer().build().await.map_err(|e| e.to_string())?;
        for (key, value, headers) in records {
            let mut record = krafka::Record::new(topic, bytes::Bytes::new()).partition(0);
            record.value = value.map(bytes::Bytes::from);
            if let Some(k) = key {
                record = record.key(bytes::Bytes::from(k.to_string()));
            }
            for (k, v) in headers {
                record = record.header(k.to_string(), bytes::Bytes::from(v.to_string()));
            }
            let _ = producer.send(record).await.map_err(|e| e.to_string())?;
        }
        let _ = producer.close().await;
        Ok(())
    }

    /// Reads `topic` from the start (committed records only) until `n`
    /// records came or `wait` passed.
    pub async fn read(
        bootstrap: &str,
        topic: &str,
        n: usize,
        wait: Duration,
    ) -> Vec<krafka::ConsumerRecord> {
        let kafka = connection(bootstrap).connect("test").await.expect("Kafka");
        let consumer = kafka
            .consumer_without_group()
            .isolation_level(krafka::consumer::IsolationLevel::ReadCommitted)
            .build()
            .await
            .expect("a consumer");
        let partitions = kafka
            .admin()
            .describe_topics([topic], krafka::admin::DescribeTopicsOptions::default())
            .await
            .ok()
            .and_then(|mut d| d.remove(topic))
            .and_then(Result::ok)
            .map(|t| t.partitions.iter().map(|p| p.partition).collect())
            .unwrap_or_else(|| vec![0]);
        consumer.assign(topic, partitions).await.expect("assigned");
        for (t, parts) in consumer.assignment().await {
            for p in parts {
                let _ = consumer.seek_to_beginning(&t, p).await;
            }
        }
        let mut out = vec![];
        let deadline = tokio::time::Instant::now() + wait;
        while out.len() < n && tokio::time::Instant::now() < deadline {
            if let Ok(records) = consumer.poll(Duration::from_millis(200)).await {
                out.extend(records);
            }
        }
        let _ = consumer.close().await;
        out
    }
}
