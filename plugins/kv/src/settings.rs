//! The node's settings: the launch args as the configurator gets them (JSON)
//! and as the plugin gets them (flags and files, turned back into the same
//! JSON by [`Args::form`]), checked once by [`Form::check`].

use crate::key::KeyTemplate;
use clap::Parser;
use flwrs_plugin::cli::Bootstrap;
use flwrs_plugin::schema::payload::{FieldDefinition, SchemaDefinition};
use flwrs_plugin::schema::rules;
use flwrs_plugin_kit::kv::{BackendConfig, RedisAuth, When, check_namespace};
use flwrs_plugin_kit::schedule::parse_duration;
use flwrs_types::path::Path as DotPath;
use serde::Deserialize;
use serde_json::{Map, Value as Json, json};
use std::path::PathBuf;
use std::time::Duration;

/// The Redis password's environment variable (a secret: never on the
/// command line).
pub const PASSWORD_ENV: &str = "KV_REDIS_PASSWORD";
/// The database password's (backend database).
pub const DATABASE_PASSWORD_ENV: &str = "KV_DATABASE_PASSWORD";
/// Steps per event, at most.
pub const MAX_STEPS: usize = 32;

/// flwrs transform plugin that reads and writes a key-value store per event
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct Args {
    #[command(flatten)]
    pub bootstrap: Bootstrap,

    /// JSON file: the store ({"type": "sqlite", …}, {"type": "redis", …},
    /// {"type": "server"} or {"type": "database", …})
    #[arg(long)]
    pub backend: PathBuf,
    /// The keys' namespace (default kv)
    #[arg(long)]
    pub namespace: Option<String>,
    /// JSON file: the steps, in order
    #[arg(long)]
    pub steps: PathBuf,
    /// How long an event's results are kept for its redelivery (0s: not)
    #[arg(long)]
    pub applied_window: Option<String>,
    /// nack, drop or emit: what a batch that stopped does
    #[arg(long)]
    pub on_stopped: Option<String>,
    /// The field emit writes why the batch stopped to
    #[arg(long)]
    pub error_field: Option<String>,
    /// JSON file: the events' payload schema ({"fields": […]})
    #[arg(long)]
    pub in_schema: PathBuf,
    /// Uploaded PEM file: the CA(s) of the server's certificate
    #[arg(long)]
    pub tls_ca: Option<PathBuf>,
    /// Uploaded PEM file: a client certificate (mTLS)
    #[arg(long)]
    pub tls_cert: Option<PathBuf>,
    /// Uploaded PEM file: the client certificate's key
    #[arg(long)]
    pub tls_key: Option<PathBuf>,
    /// JSON file: the node's payload schemas, {"in": …, "out": …} (configured)
    #[arg(long)]
    pub schemas: Option<PathBuf>,
}

impl Args {
    /// The settings as the launch args' JSON (files read), for [`Form`].
    pub fn form(&self) -> Result<Json, Vec<String>> {
        let mut problems = vec![];
        let mut out = Map::new();
        for (key, value) in [
            ("namespace", &self.namespace),
            ("applied_window", &self.applied_window),
            ("on_stopped", &self.on_stopped),
            ("error_field", &self.error_field),
        ] {
            if let Some(v) = value {
                out.insert(key.into(), json!(v));
            }
        }
        for (key, path) in [
            ("backend", Some(&self.backend)),
            ("steps", Some(&self.steps)),
            ("in_schema", Some(&self.in_schema)),
            ("schemas", self.schemas.as_ref()),
        ] {
            if let Some(path) = path {
                match flwrs_plugin::cli::read_json(path) {
                    Ok(v) => {
                        out.insert(key.into(), v);
                    }
                    Err(e) => problems.push(format!("--{}: {e}", key.replace('_', "-"))),
                }
            }
        }
        for (key, path) in [
            ("tls_ca", &self.tls_ca),
            ("tls_cert", &self.tls_cert),
            ("tls_key", &self.tls_key),
        ] {
            if let Some(path) = path {
                out.insert(key.into(), json!(path.to_string_lossy()));
            }
        }
        if problems.is_empty() {
            Ok(Json::Object(out))
        } else {
            Err(problems)
        }
    }
}

/// How a value is stored.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Encoding {
    /// JSON text (bytes as base64, datetimes as RFC 3339).
    #[default]
    Json,
    /// Text as it is.
    String,
    /// Bytes as they are.
    Bytes,
    /// A decimal integer.
    Integer,
    /// A decimal number.
    Number,
}

/// What a batch that stopped does.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum OnStopped {
    /// Refused for good: the error catch reports it.
    #[default]
    Nack,
    /// Left out, with a WARN (rate-limited).
    Drop,
    /// Sent on with `error_field` set (route it with an edge's `when`).
    Emit,
}

/// A step as written in the settings.
#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct StepForm {
    op: String,
    key: String,
    output: Option<String>,
    encoding: Option<Encoding>,
    /// get (json): the output field's type, a field definition.
    schema: Option<Json>,
    /// get: a missing key stops the batch.
    #[serde(default)]
    required: bool,
    /// get: the output when the key is missing.
    default: Option<Json>,
    /// set: a constant.
    value: Option<Json>,
    /// set: a dot path into the payload, or `.` (the whole payload).
    from: Option<String>,
    ttl: Option<String>,
    when: Option<When>,
    /// incr: a constant (default 1).
    by: Option<Json>,
    /// incr: a dot path to the amount.
    by_field: Option<String>,
    /// incr: a float counter.
    #[serde(default)]
    float: bool,
}

/// Where a `set` takes its value.
#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    Value(Json),
    Field(DotPath),
    Payload,
}

/// What an `incr` adds.
#[derive(Debug, Clone, PartialEq)]
pub enum By {
    Int(i64),
    Float(f64),
    Field(DotPath),
}

#[derive(Debug, Clone, PartialEq)]
pub enum StepOp {
    Get {
        encoding: Encoding,
        /// The output's type (json).
        schema: Option<FieldDefinition>,
        required: bool,
        default: Option<Json>,
    },
    Set {
        source: Source,
        encoding: Encoding,
        ttl: Option<Duration>,
        when: When,
    },
    Delete,
    Exists,
    Incr {
        by: By,
        float: bool,
        ttl: Option<Duration>,
    },
}

#[derive(Debug, Clone)]
pub struct StepSpec {
    pub key: KeyTemplate,
    /// The top-level field its result goes to.
    pub output: Option<String>,
    pub op: StepOp,
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub backend: BackendConfig,
    pub namespace: String,
    pub steps: Vec<StepSpec>,
    pub applied_window: Duration,
    pub on_stopped: OnStopped,
    pub error_field: String,
    pub in_schema: SchemaDefinition,
    pub tls_ca: Option<PathBuf>,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    /// The configured payload schemas, if set.
    pub schemas: Option<(SchemaDefinition, SchemaDefinition)>,
}

impl Settings {
    /// The database's password and TLS files (read here; backend database).
    pub fn database_credentials(
        &self,
        password: Option<String>,
    ) -> Result<flwrs_plugin_kit::sql::Credentials, Vec<String>> {
        let auth = self.redis_auth(password)?;
        Ok(flwrs_plugin_kit::sql::Credentials {
            password: auth.password,
            ca: auth.ca,
            cert: auth.cert,
            key: auth.key,
        })
    }

    /// Whether the keys are the node's own state (kept by the hub, or in
    /// its own tables).
    pub fn node_state(&self) -> bool {
        matches!(
            self.backend,
            BackendConfig::Server {} | BackendConfig::Database(_)
        )
    }

    /// The Redis password and TLS files (read here).
    pub fn redis_auth(&self, password: Option<String>) -> Result<RedisAuth, Vec<String>> {
        let mut problems = vec![];
        let mut read = |name: &str, path: &Option<PathBuf>| {
            path.as_ref().and_then(|p| match std::fs::read(p) {
                Ok(b) => Some(b),
                Err(e) => {
                    problems.push(format!("{name}: {}: {e}", p.display()));
                    None
                }
            })
        };
        let auth = RedisAuth {
            password: password.filter(|p| !p.is_empty()),
            ca: read("tls_ca", &self.tls_ca),
            cert: read("tls_cert", &self.tls_cert),
            key: read("tls_key", &self.tls_key),
        };
        if problems.is_empty() {
            Ok(auth)
        } else {
            Err(problems)
        }
    }
}

/// The launch args as JSON (the configured `schemas` may be missing).
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Form {
    pub backend: BackendConfig,
    namespace: Option<String>,
    steps: Vec<StepForm>,
    applied_window: Option<String>,
    on_stopped: Option<OnStopped>,
    error_field: Option<String>,
    in_schema: Json,
    tls_ca: Option<String>,
    tls_cert: Option<String>,
    tls_key: Option<String>,
    /// A secret: the plugin takes it from the environment; the configurator
    /// is never given it.
    #[serde(default)]
    pub redis_password: Option<String>,
    /// The same, for a database backend.
    #[serde(default)]
    pub database_password: Option<String>,
    schemas: Option<Json>,
}

fn duration(name: &str, text: &str, problems: &mut Vec<String>) -> Option<Duration> {
    match parse_duration(text) {
        Ok(d) => Some(d),
        Err(e) => {
            problems.push(format!("{name}: {e}"));
            None
        }
    }
}

fn path(name: &str, text: &str, problems: &mut Vec<String>) -> Option<DotPath> {
    match DotPath::parse(text) {
        Ok(p) => Some(p),
        Err(e) => {
            problems.push(format!("{name}: {e}"));
            None
        }
    }
}

fn field_definition(
    name: &str,
    json: &Json,
    problems: &mut Vec<String>,
) -> Option<FieldDefinition> {
    // Checked as the one field of a schema.
    let mut json = json.clone();
    if let Json::Object(m) = &mut json {
        m.entry("key").or_insert_with(|| json!("value"));
    }
    match rules::parse_json(&json!({"fields": [json]}).to_string()) {
        Ok(schema) => {
            let errors = rules::check_well_formed(&schema);
            if errors.is_empty() {
                schema.fields.into_iter().next()
            } else {
                problems.extend(errors.into_iter().map(|e| format!("{name}: {e}")));
                None
            }
        }
        Err(e) => {
            problems.push(format!("{name}: {e}"));
            None
        }
    }
}

impl StepForm {
    fn check(self, at: &str, problems: &mut Vec<String>) -> Option<StepSpec> {
        let before = problems.len();
        let key = KeyTemplate::parse(&self.key)
            .map_err(|e| problems.push(format!("{at}.key: {e}")))
            .ok();
        let ttl = self
            .ttl
            .as_deref()
            .and_then(|t| duration(&format!("{at}.ttl"), t, problems));
        if ttl.is_some_and(|t| t.is_zero()) {
            problems.push(format!("{at}.ttl: at least 1ms"));
        }
        // Which settings each operation takes.
        let allowed: &[&str] = match self.op.as_str() {
            "get" => &["output", "encoding", "schema", "required", "default"],
            "set" => &["output", "encoding", "value", "from", "ttl", "when"],
            "delete" | "exists" => &["output"],
            "incr" => &["output", "by", "by_field", "float", "ttl"],
            other => {
                problems.push(format!(
                    "{at}.op: {other:?}: get, set, delete, exists or incr"
                ));
                return None;
            }
        };
        let given = [
            ("output", self.output.is_some()),
            ("encoding", self.encoding.is_some()),
            ("schema", self.schema.is_some()),
            ("required", self.required),
            ("default", self.default.is_some()),
            ("value", self.value.is_some()),
            ("from", self.from.is_some()),
            ("ttl", self.ttl.is_some()),
            ("when", self.when.is_some()),
            ("by", self.by.is_some()),
            ("by_field", self.by_field.is_some()),
            ("float", self.float),
        ];
        for (name, set) in given {
            if set && !allowed.contains(&name) {
                problems.push(format!("{at}.{name}: not a setting of {}", self.op));
            }
        }
        if let Some(output) = &self.output
            && (output.is_empty() || output.contains('.'))
        {
            problems.push(format!("{at}.output: a top-level field's name"));
        }
        if matches!(self.op.as_str(), "get" | "exists" | "incr") && self.output.is_none() {
            problems.push(format!(
                "{at}.output: where the result goes (a field's name)"
            ));
        }
        let encoding = self.encoding.unwrap_or_default();
        let op = match self.op.as_str() {
            "get" => {
                let schema = match (&self.schema, encoding) {
                    (Some(s), Encoding::Json) => {
                        field_definition(&format!("{at}.schema"), s, problems)
                    }
                    (None, Encoding::Json) => {
                        problems.push(format!(
                            "{at}.schema: the value's type (a field definition, e.g. {{\"type\": \"OBJECT\", \"object_fields\": […]}})"
                        ));
                        None
                    }
                    (Some(_), _) => {
                        problems.push(format!("{at}.schema: only with encoding json"));
                        None
                    }
                    (None, _) => None,
                };
                if self.required && self.default.is_some() {
                    problems.push(format!("{at}: required or a default, not both"));
                }
                StepOp::Get {
                    encoding,
                    schema,
                    required: self.required,
                    default: self.default,
                }
            }
            "set" => {
                let source = match (self.value, self.from.as_deref()) {
                    (Some(v), None) => {
                        let fits = match encoding {
                            Encoding::Json => true,
                            Encoding::String => v.is_string(),
                            Encoding::Bytes => false,
                            Encoding::Integer => v.as_i64().is_some(),
                            Encoding::Number => v.is_number(),
                        };
                        if !fits {
                            problems.push(format!(
                                "{at}.value: not a value encoding {encoding:?} stores (bytes come from a field)"
                            ));
                        }
                        Some(Source::Value(v))
                    }
                    (None, Some(".")) => Some(Source::Payload),
                    (None, Some(f)) => path(&format!("{at}.from"), f, problems).map(Source::Field),
                    _ => {
                        problems.push(format!("{at}: value or from (one of them)"));
                        None
                    }
                };
                if matches!(source, Some(Source::Payload)) && encoding != Encoding::Json {
                    problems.push(format!(
                        "{at}.from: the whole payload (.) is stored as json"
                    ));
                }
                StepOp::Set {
                    source: source.unwrap_or(Source::Payload),
                    encoding,
                    ttl,
                    when: self.when.unwrap_or_default(),
                }
            }
            "delete" => StepOp::Delete,
            "exists" => StepOp::Exists,
            _ => {
                let by = match (&self.by, &self.by_field) {
                    (None, None) => Some(if self.float {
                        By::Float(1.0)
                    } else {
                        By::Int(1)
                    }),
                    (Some(n), None) if self.float => n.as_f64().map(By::Float),
                    (Some(n), None) => n.as_i64().map(By::Int),
                    (None, Some(f)) => path(&format!("{at}.by_field"), f, problems).map(By::Field),
                    (Some(_), Some(_)) => {
                        problems.push(format!("{at}: by or by_field, not both"));
                        None
                    }
                };
                if by.is_none() && self.by.is_some() {
                    problems.push(format!(
                        "{at}.by: {}",
                        if self.float {
                            "a number"
                        } else {
                            "an integer (or float: true)"
                        }
                    ));
                }
                StepOp::Incr {
                    by: by.unwrap_or(By::Int(1)),
                    float: self.float,
                    ttl,
                }
            }
        };
        (problems.len() == before).then(|| StepSpec {
            key: key.expect("checked"),
            output: self.output,
            op,
        })
    }
}

impl Form {
    pub fn parse(launch_args: &Json) -> Result<Self, Vec<String>> {
        serde_json::from_value(launch_args.clone()).map_err(|e| vec![e.to_string()])
    }

    pub fn check(self) -> Result<Settings, Vec<String>> {
        let mut problems = self.backend.check();
        let namespace = self.namespace.unwrap_or_else(|| "kv".into());
        if let Err(e) = check_namespace(&namespace) {
            problems.push(e);
        }
        if self.steps.is_empty() {
            problems.push("steps: at least one".into());
        }
        if self.steps.len() > MAX_STEPS {
            problems.push(format!("steps: at most {MAX_STEPS}"));
        }
        let steps: Vec<StepSpec> = self
            .steps
            .into_iter()
            .enumerate()
            .filter_map(|(i, s)| s.check(&format!("steps[{i}]"), &mut problems))
            .collect();
        let applied_window = duration(
            "applied_window",
            self.applied_window.as_deref().unwrap_or("1h"),
            &mut problems,
        )
        .unwrap_or_default();
        let error_field = self.error_field.unwrap_or_else(|| "kv_error".into());
        if error_field.is_empty() || error_field.contains('.') {
            problems.push("error_field: a top-level field's name".into());
        }
        let in_schema = schema_of("in_schema", &self.in_schema, &mut problems);
        let schemas = self.schemas.as_ref().and_then(|j| {
            let input = schema_of(
                "schemas.in",
                j.get("in").unwrap_or(&Json::Null),
                &mut problems,
            );
            let output = schema_of(
                "schemas.out",
                j.get("out").unwrap_or(&Json::Null),
                &mut problems,
            );
            input.zip(output)
        });
        let server = matches!(
            self.backend,
            BackendConfig::Redis(_) | BackendConfig::Database(_)
        );
        for (name, set) in [
            ("tls_ca", self.tls_ca.is_some()),
            ("tls_cert", self.tls_cert.is_some()),
            ("tls_key", self.tls_key.is_some()),
        ] {
            if set && !server {
                problems.push(format!("{name}: for a redis or database backend"));
            }
        }
        if self.tls_cert.is_some() != self.tls_key.is_some() {
            problems.push("tls_cert and tls_key go together (mTLS)".into());
        }
        if !problems.is_empty() {
            return Err(problems);
        }
        Ok(Settings {
            backend: self.backend,
            namespace,
            steps,
            applied_window,
            on_stopped: self.on_stopped.unwrap_or_default(),
            error_field,
            in_schema: in_schema.expect("checked"),
            tls_ca: self.tls_ca.map(PathBuf::from),
            tls_cert: self.tls_cert.map(PathBuf::from),
            tls_key: self.tls_key.map(PathBuf::from),
            schemas,
        })
    }
}

fn schema_of(name: &str, json: &Json, problems: &mut Vec<String>) -> Option<SchemaDefinition> {
    match rules::parse_json(&json.to_string()) {
        Ok(schema) => {
            let errors = rules::check_well_formed(&schema);
            if errors.is_empty() {
                Some(schema)
            } else {
                problems.extend(errors.into_iter().map(|e| format!("{name}: {e}")));
                None
            }
        }
        Err(e) => {
            problems.push(format!("{name}: {e}"));
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Json {
        json!({
            "backend": {"type": "sqlite"},
            "in_schema": {"fields": [{"key": "device", "type": "STRING"}]},
            "steps": [{"op": "incr", "key": "count:{device}", "output": "count"}]
        })
    }

    #[test]
    fn defaults() {
        let s = Form::parse(&base()).unwrap().check().unwrap();
        assert_eq!(s.namespace, "kv");
        assert_eq!(s.applied_window, Duration::from_secs(3600));
        assert_eq!(s.on_stopped, OnStopped::Nack);
        assert_eq!(
            s.steps[0].op,
            StepOp::Incr {
                by: By::Int(1),
                float: false,
                ttl: None
            }
        );
        assert_eq!(
            s.backend,
            BackendConfig::Sqlite {
                path: "kv.db".into(),
                sync: Default::default()
            }
        );
    }

    #[test]
    fn every_problem() {
        let mut args = base();
        args["namespace"] = json!("a b");
        args["backend"] = json!({"type": "redis", "urls": [], "mode": "sentinel"});
        args["tls_cert"] = json!("c.pem");
        args["steps"] = json!([
            {"op": "get", "key": "a"},
            {"op": "set", "key": "{", "value": 1, "from": "x"},
            {"op": "incr", "key": "n", "output": "n", "by": 1.5, "when": "always"},
            {"op": "touch", "key": "x"},
            {"op": "get", "key": "x", "output": "x", "encoding": "string", "schema": {"type": "STRING"}}
        ]);
        let problems = Form::parse(&args).unwrap().check().unwrap_err();
        let all = problems.join("\n");
        for needle in [
            "namespace",
            "backend.urls",
            "backend.master",
            "tls_cert and tls_key",
            "steps[0].output",
            "steps[0].schema",
            "steps[1].key",
            "steps[1]: value or from",
            "steps[2].when",
            "steps[2].by",
            "steps[3].op",
            "steps[4].schema: only with",
        ] {
            assert!(all.contains(needle), "{needle} missing in:\n{all}");
        }
    }
}
