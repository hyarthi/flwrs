//! The node's settings: the launch args as the configurator gets them (JSON)
//! and as the plugin gets them (flags and files, turned back into the same
//! JSON by [`Args::form`]), checked once by [`Form::check`].

use clap::Parser;
use flwrs_plugin::cli::{Bootstrap, read_json};
use flwrs_plugin::schema::payload::SchemaDefinition;
use flwrs_plugin::schema::rules;
use flwrs_plugin_kit::binary::BinaryAs;
use flwrs_plugin_kit::nats::async_nats::HeaderMap;
use flwrs_plugin_kit::nats::codec::{CodecArgs, CodecUploads};
use flwrs_plugin_kit::nats::subject::{self, Allowed};
use flwrs_plugin_kit::nats::values::headers_setting;
use flwrs_plugin_kit::nats::{ConnectionArgs, ConnectionForm};
use serde::Deserialize;
use serde_json::{Map, Value as Json, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

/// flwrs sink plugin that sends each event to NATS
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct Args {
    #[command(flatten)]
    pub bootstrap: Bootstrap,
    #[command(flatten)]
    pub connection: ConnectionArgs,
    #[command(flatten)]
    pub codec_args: CodecArgs,

    /// publish, jetstream, kv, object, reply or request
    #[arg(long, default_value = "publish")]
    pub mode: String,
    /// The subject (publish, jetstream, request), unless the event names one
    #[arg(long)]
    pub subject: Option<String>,
    /// JSON file: the subjects events may name (wildcards allowed)
    #[arg(long)]
    pub allowed_subjects: Option<PathBuf>,
    /// JSON file: headers every message carries (name → value or values)
    #[arg(long)]
    pub headers: Option<PathBuf>,
    /// jetstream: no message id from the event id (the stream keeps redelivered events again)
    #[arg(long)]
    pub allow_duplicates: bool,
    /// jetstream: the stream the subject must belong to
    #[arg(long)]
    pub expected_stream: Option<String>,
    /// kv, object: the bucket
    #[arg(long)]
    pub bucket: Option<String>,
    /// kv: the key, unless the event names one
    #[arg(long)]
    pub key: Option<String>,
    /// object: the object's name, unless the event names one
    #[arg(long)]
    pub name: Option<String>,
    /// kv: put, create, update, delete or purge, unless the event names one
    #[arg(long, default_value = "put")]
    pub operation: String,
    /// request: how long to wait for the reply
    #[arg(long, default_value_t = 5000)]
    pub request_timeout_ms: u64,
    /// publish, reply: acknowledge once written to the connection, not waiting for the server
    #[arg(long)]
    pub fire_and_forget: bool,
    /// Without a codec: data is text (STRING) instead of bytes
    #[arg(long)]
    pub as_text: bool,
    /// bytes, or blob: data is declared a blob reference (without a codec)
    #[arg(long, default_value = "bytes")]
    pub binary_as: String,
    /// Events handled at once
    #[arg(long, default_value_t = 64)]
    pub max_in_flight: u32,
    /// JSON file: encode the data by a format (the codec plugin's settings)
    #[arg(long)]
    pub codec: Option<PathBuf>,
    /// JSON file: the node's in schema (configured)
    #[arg(long)]
    pub in_schema: Option<PathBuf>,
}

impl Args {
    /// The settings as the launch args' JSON (files read), for [`Form`].
    pub fn form(&self) -> Result<Json, Vec<String>> {
        let mut problems = vec![];
        let mut out = Map::new();
        self.connection.form_into(&mut out);
        self.codec_args.form_into(&mut out);
        out.insert("mode".into(), json!(self.mode));
        out.insert("allow_duplicates".into(), json!(self.allow_duplicates));
        out.insert("operation".into(), json!(self.operation));
        out.insert("request_timeout_ms".into(), json!(self.request_timeout_ms));
        out.insert("fire_and_forget".into(), json!(self.fire_and_forget));
        out.insert("as_text".into(), json!(self.as_text));
        out.insert("binary_as".into(), json!(self.binary_as));
        out.insert("max_in_flight".into(), json!(self.max_in_flight));
        for (key, value) in [
            ("subject", &self.subject),
            ("expected_stream", &self.expected_stream),
            ("bucket", &self.bucket),
            ("key", &self.key),
            ("name", &self.name),
        ] {
            if let Some(v) = value {
                out.insert(key.into(), json!(v));
            }
        }
        for (key, path) in [
            ("allowed_subjects", &self.allowed_subjects),
            ("headers", &self.headers),
            ("codec", &self.codec),
            ("in_schema", &self.in_schema),
        ] {
            if let Some(path) = path {
                match read_json::<Json>(path) {
                    Ok(v) => {
                        out.insert(key.into(), v);
                    }
                    Err(e) => problems.push(format!("--{} {e}", key.replace('_', "-"))),
                }
            }
        }
        if problems.is_empty() {
            Ok(Json::Object(out))
        } else {
            Err(problems)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Publish,
    Jetstream,
    Kv,
    Object,
    Reply,
    Request,
}

impl Mode {
    /// Whether messages go to a subject (fixed or the event's).
    pub fn has_subject(self) -> bool {
        matches!(self, Mode::Publish | Mode::Jetstream | Mode::Request)
    }
}

/// A KV write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    #[default]
    Put,
    /// Only if the key has no value.
    Create,
    /// Only if the key's revision is the event's `revision`.
    Update,
    Delete,
    Purge,
}

impl Operation {
    pub fn parse(text: &str) -> Result<Operation, String> {
        serde_json::from_value(json!(text))
            .map_err(|_| format!("operation {text:?}: put, create, update, delete or purge"))
    }
}

fn default_timeout() -> u64 {
    5000
}
fn default_in_flight() -> u32 {
    64
}

/// The plugin's part of the launch args.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Own {
    #[serde(default)]
    mode: Mode,
    subject: Option<String>,
    #[serde(default)]
    allowed_subjects: Vec<String>,
    #[serde(default)]
    headers: BTreeMap<String, Json>,
    #[serde(default)]
    allow_duplicates: bool,
    expected_stream: Option<String>,
    bucket: Option<String>,
    key: Option<String>,
    name: Option<String>,
    #[serde(default)]
    operation: Operation,
    #[serde(default = "default_timeout")]
    request_timeout_ms: u64,
    #[serde(default)]
    fire_and_forget: bool,
    #[serde(default)]
    as_text: bool,
    #[serde(default)]
    binary_as: BinaryAs,
    #[serde(default = "default_in_flight")]
    max_in_flight: u32,
    codec: Option<Json>,
    in_schema: Option<Json>,
}

/// The launch args, parsed (not checked yet).
#[derive(Debug)]
pub struct Form {
    connection: Result<ConnectionForm, Vec<String>>,
    uploads: CodecUploads,
    own: Own,
}

/// Checked settings.
#[derive(Debug, Clone)]
pub struct Settings {
    pub connection: ConnectionForm,
    pub mode: Mode,
    pub subject: Option<String>,
    pub allowed_subjects: Vec<String>,
    pub headers: HeaderMap,
    /// jetstream: the event id as the message id.
    pub deduplicate: bool,
    pub expected_stream: Option<String>,
    pub bucket: Option<String>,
    pub key: Option<String>,
    pub name: Option<String>,
    pub operation: Operation,
    pub request_timeout: Duration,
    /// publish, reply: wait for the server.
    pub flush: bool,
    pub as_text: bool,
    /// How data is declared without a codec (`blob`: a reference). Either
    /// is taken at run time.
    pub binary_as: BinaryAs,
    pub max_in_flight: usize,
    pub codec: Option<Json>,
    pub uploads: CodecUploads,
    pub in_schema: Option<SchemaDefinition>,
}

impl Form {
    pub fn parse(json: &Json) -> Result<Form, Vec<String>> {
        let Json::Object(map) = json else {
            return Err(vec!["the settings: an object".into()]);
        };
        let mut map = map.clone();
        let connection = ConnectionForm::take(&mut map);
        let uploads = CodecUploads::take(&mut map);
        let own: Own = serde_json::from_value(Json::Object(map))
            .map_err(|e| vec![format!("the settings: {e}")])?;
        Ok(Form {
            connection,
            uploads,
            own,
        })
    }

    /// Every problem with the settings, or the settings.
    pub fn check(self) -> Result<Settings, Vec<String>> {
        let mut problems = vec![];
        let connection = self.connection.map_err(|e| problems.extend(e)).ok();
        let o = self.own;
        let mode = o.mode;
        let only = |problems: &mut Vec<String>, key: &str, set: bool, ok: bool, modes: &str| {
            if set && !ok {
                problems.push(format!("{key}: for {modes}"));
            }
        };
        let store = matches!(mode, Mode::Kv | Mode::Object);
        only(
            &mut problems,
            "subject",
            o.subject.is_some(),
            mode.has_subject(),
            "publish, jetstream and request",
        );
        only(
            &mut problems,
            "allowed_subjects",
            !o.allowed_subjects.is_empty(),
            mode.has_subject(),
            "publish, jetstream and request",
        );
        only(
            &mut problems,
            "allow_duplicates",
            o.allow_duplicates,
            mode == Mode::Jetstream,
            "jetstream",
        );
        only(
            &mut problems,
            "expected_stream",
            o.expected_stream.is_some(),
            mode == Mode::Jetstream,
            "jetstream",
        );
        only(
            &mut problems,
            "bucket",
            o.bucket.is_some(),
            store,
            "kv and object",
        );
        only(
            &mut problems,
            "key",
            o.key.is_some(),
            mode == Mode::Kv,
            "kv",
        );
        only(
            &mut problems,
            "name",
            o.name.is_some(),
            mode == Mode::Object,
            "object",
        );
        only(
            &mut problems,
            "operation",
            o.operation != Operation::Put,
            mode == Mode::Kv,
            "kv",
        );
        only(
            &mut problems,
            "headers",
            !o.headers.is_empty(),
            mode != Mode::Kv,
            "every mode but kv",
        );
        if let Some(s) = &o.subject
            && let Err(e) = subject::check(s, false)
        {
            problems.push(format!("subject: {e}"));
        }
        if let Err(e) = Allowed::new(&o.allowed_subjects) {
            problems.extend(e.into_iter().map(|p| format!("allowed_subjects: {p}")));
        }
        if store && o.bucket.as_deref().is_none_or(str::is_empty) {
            problems.push("bucket: required (kv, object)".into());
        }
        if let Some(k) = &o.key
            && let Err(e) = subject::check(k, false)
        {
            problems.push(format!("key: {e}"));
        }
        let headers = headers_setting(&o.headers).unwrap_or_else(|e| {
            problems.push(format!("headers: {e}"));
            HeaderMap::new()
        });
        if o.request_timeout_ms == 0 {
            problems.push("request_timeout_ms must be at least 1".into());
        } else if o.request_timeout_ms != default_timeout() && mode != Mode::Request {
            problems.push("request_timeout_ms: for request".into());
        }
        if o.fire_and_forget && !matches!(mode, Mode::Publish | Mode::Reply) {
            problems.push("fire_and_forget: for publish and reply".into());
        }
        if o.max_in_flight == 0 {
            problems.push("max_in_flight must be at least 1".into());
        }
        if o.codec.is_some() && o.as_text {
            problems.push("as_text: without a codec (the codec has its own)".into());
        }
        if o.binary_as == BinaryAs::Blob {
            if o.codec.is_some() {
                problems.push(
                    "binary_as: blob is for data without a codec (the codec encodes a record)"
                        .into(),
                );
            } else if o.as_text {
                problems.push("as_text and binary_as blob: data is one or the other".into());
            }
        }
        if o.codec.is_none() {
            problems.extend(self.uploads.unused());
        }
        let in_schema = o.in_schema.as_ref().and_then(|j| {
            match rules::parse_json(&j.to_string()) {
                Ok(s) => {
                    let errors = rules::check_well_formed(&s);
                    if errors.is_empty() {
                        return Some(s);
                    }
                    problems.push(format!("in_schema: {}", errors.join("; ")));
                }
                Err(e) => problems.push(format!("in_schema: {e}")),
            }
            None
        });
        match (connection, problems.is_empty()) {
            (Some(connection), true) => Ok(Settings {
                connection,
                mode,
                subject: o.subject,
                allowed_subjects: o.allowed_subjects,
                headers,
                deduplicate: !o.allow_duplicates,
                expected_stream: o.expected_stream,
                bucket: o.bucket,
                key: o.key,
                name: o.name,
                operation: o.operation,
                request_timeout: Duration::from_millis(o.request_timeout_ms),
                flush: !o.fire_and_forget,
                as_text: o.as_text,
                binary_as: o.binary_as,
                max_in_flight: o.max_in_flight as usize,
                codec: o.codec,
                uploads: self.uploads,
                in_schema,
            }),
            _ => Err(problems),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(j: Json) -> Result<Settings, Vec<String>> {
        Form::parse(&j)?.check()
    }

    #[test]
    fn modes_take_their_settings() {
        let s = check(json!({"url": "nats://a", "subject": "a.b", "headers": {"x": "1"}})).unwrap();
        assert_eq!(s.mode, Mode::Publish);
        assert_eq!(s.headers.get("x").unwrap().as_str(), "1");
        let s =
            check(json!({"url": "nats://a", "mode": "kv", "bucket": "b", "operation": "update"}))
                .unwrap();
        assert_eq!(s.operation, Operation::Update);
        check(json!({"url": "nats://a", "mode": "request", "request_timeout_ms": 100})).unwrap();
        check(json!({"url": "nats://a", "mode": "reply", "fire_and_forget": true})).unwrap();
        let s =
            check(json!({"url": "nats://a", "mode": "object", "bucket": "b", "binary_as": "blob"}))
                .unwrap();
        assert_eq!(s.binary_as, BinaryAs::Blob);
        let e =
            check(json!({"url": "nats://a", "binary_as": "blob", "as_text": true})).unwrap_err();
        assert!(e.iter().any(|p| p.contains("one or the other")), "{e:?}");
        let e = check(json!({"url": "nats://a", "binary_as": "blob", "codec": {"format": "json"}}))
            .unwrap_err();
        assert!(e.iter().any(|p| p.contains("without a codec")), "{e:?}");
    }

    #[test]
    fn every_problem_is_reported() {
        let e = check(json!({
            "url": "nats://a", "mode": "kv", "subject": "a.*", "allowed_subjects": ["a..b"],
            "allow_duplicates": true, "name": "n", "headers": {"x": "1"}, "request_timeout_ms": 10,
            "fire_and_forget": true, "max_in_flight": 0, "codec_sample": "s.json"
        }))
        .unwrap_err();
        // subject (mode, wildcard), allowed_subjects (mode, bad), deduplicate,
        // bucket, name, headers, request_timeout_ms, fire_and_forget, max_in_flight, codec_sample
        assert_eq!(e.len(), 12, "{e:?}");
        assert!(check(json!({"url": "nats://a", "extra": 1})).is_err());
    }
}
