//! The node's settings: the launch args as the configurator gets them (JSON)
//! and as the plugin gets them (flags and files, turned back into the same
//! JSON by [`Args::form`]), checked once by [`Form::check`].

use clap::Parser;
use flwrs_plugin::cli::{Bootstrap, read_json};
use flwrs_plugin::schema::payload::{FieldDefinition, SchemaDefinition};
use flwrs_plugin::schema::rules;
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

/// The fields the plugin reads and writes (kept fields can't be named so).
pub const OWN_FIELDS: [&str; 4] = ["subject", "headers", "data", "receive_time"];

/// flwrs transform plugin that sends a NATS request per event and emits the reply
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct Args {
    #[command(flatten)]
    pub bootstrap: Bootstrap,
    #[command(flatten)]
    pub connection: ConnectionArgs,
    #[command(flatten)]
    pub codec_args: CodecArgs,

    /// The subject, unless the event names one
    #[arg(long)]
    pub subject: Option<String>,
    /// JSON file: the subjects events may name (wildcards allowed)
    #[arg(long)]
    pub allowed_subjects: Option<PathBuf>,
    /// JSON file: headers every request carries (name → value or values)
    #[arg(long)]
    pub headers: Option<PathBuf>,
    /// How long to wait for the reply
    #[arg(long, default_value_t = 5000)]
    pub request_timeout_ms: u64,
    /// JSON file: the event's fields copied to the output ({"fields": [...]})
    #[arg(long)]
    pub keep: Option<PathBuf>,
    /// Without codecs: data is text (STRING) instead of bytes, both ways
    #[arg(long)]
    pub as_text: bool,
    /// When a request fails for good or is answered with an error: nack, drop or emit
    #[arg(long, default_value = "nack")]
    pub on_error: String,
    /// on_error emit: the field holding the error
    #[arg(long, default_value = "nats_error")]
    pub error_field: String,
    /// JSON file: encode the event's data by a format (the codec plugin's settings)
    #[arg(long)]
    pub request_codec: Option<PathBuf>,
    /// JSON file: decode the reply's data by a format (the codec plugin's settings)
    #[arg(long)]
    pub codec: Option<PathBuf>,
    /// JSON file: the node's in and out schemas (configured)
    #[arg(long)]
    pub schemas: Option<PathBuf>,
}

impl Args {
    /// The settings as the launch args' JSON (files read), for [`Form`].
    pub fn form(&self) -> Result<Json, Vec<String>> {
        let mut problems = vec![];
        let mut out = Map::new();
        self.connection.form_into(&mut out);
        self.codec_args.form_into(&mut out);
        out.insert("request_timeout_ms".into(), json!(self.request_timeout_ms));
        out.insert("as_text".into(), json!(self.as_text));
        out.insert("on_error".into(), json!(self.on_error));
        out.insert("error_field".into(), json!(self.error_field));
        if let Some(s) = &self.subject {
            out.insert("subject".into(), json!(s));
        }
        for (key, path) in [
            ("allowed_subjects", &self.allowed_subjects),
            ("headers", &self.headers),
            ("keep", &self.keep),
            ("request_codec", &self.request_codec),
            ("codec", &self.codec),
            ("schemas", &self.schemas),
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

/// What a failed request becomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OnError {
    /// NACKed (retryably for a service's error).
    #[default]
    Nack,
    Drop,
    /// An output with the error in `error_field`.
    Emit,
}

fn default_timeout() -> u64 {
    5000
}
fn default_error_field() -> String {
    "nats_error".into()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Own {
    subject: Option<String>,
    #[serde(default)]
    allowed_subjects: Vec<String>,
    #[serde(default)]
    headers: BTreeMap<String, Json>,
    #[serde(default = "default_timeout")]
    request_timeout_ms: u64,
    keep: Option<Json>,
    #[serde(default)]
    as_text: bool,
    #[serde(default)]
    on_error: OnError,
    #[serde(default = "default_error_field")]
    error_field: String,
    request_codec: Option<Json>,
    codec: Option<Json>,
    schemas: Option<Schemas>,
}

/// The configured schemas.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Schemas {
    #[serde(rename = "in")]
    input: Json,
    out: Json,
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
    pub subject: Option<String>,
    pub allowed_subjects: Vec<String>,
    pub headers: HeaderMap,
    pub request_timeout: Duration,
    pub keep: Vec<FieldDefinition>,
    pub as_text: bool,
    pub on_error: OnError,
    pub error_field: String,
    pub request_codec: Option<Json>,
    pub codec: Option<Json>,
    pub uploads: CodecUploads,
    /// The configured (in, out) schemas.
    pub schemas: Option<(SchemaDefinition, SchemaDefinition)>,
}

fn schema_of(what: &str, j: &Json, problems: &mut Vec<String>) -> Option<SchemaDefinition> {
    match rules::parse_json(&j.to_string()) {
        Ok(s) => {
            let errors = rules::check_well_formed(&s);
            if errors.is_empty() {
                return Some(s);
            }
            problems.push(format!("{what}: {}", errors.join("; ")));
        }
        Err(e) => problems.push(format!("{what}: {e}")),
    }
    None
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
        if let Some(s) = &o.subject
            && let Err(e) = subject::check(s, false)
        {
            problems.push(format!("subject: {e}"));
        }
        if let Err(e) = Allowed::new(&o.allowed_subjects) {
            problems.extend(e.into_iter().map(|p| format!("allowed_subjects: {p}")));
        }
        let headers = headers_setting(&o.headers).unwrap_or_else(|e| {
            problems.push(format!("headers: {e}"));
            HeaderMap::new()
        });
        if o.request_timeout_ms == 0 {
            problems.push("request_timeout_ms must be at least 1".into());
        }
        let keep = match &o.keep {
            None => vec![],
            Some(j) => schema_of("keep", j, &mut problems)
                .map(|s| s.fields)
                .unwrap_or_default(),
        };
        for f in &keep {
            if OWN_FIELDS.contains(&f.key.as_str()) || f.key == o.error_field {
                problems.push(format!("keep: {} is the plugin's own field", f.key));
            }
        }
        if o.error_field.is_empty() {
            problems.push("error_field: a name".into());
        } else if OWN_FIELDS.contains(&o.error_field.as_str()) {
            problems.push(format!(
                "error_field: {} is the plugin's own field",
                o.error_field
            ));
        }
        if o.error_field != default_error_field() && o.on_error != OnError::Emit {
            problems.push("error_field: with on_error emit".into());
        }
        if (o.codec.is_some() || o.request_codec.is_some()) && o.as_text {
            problems.push("as_text: without codecs (they have their own)".into());
        }
        if o.codec.is_none() && o.request_codec.is_none() {
            problems.extend(self.uploads.unused());
        }
        let schemas = o.schemas.as_ref().and_then(|s| {
            let input = schema_of("schemas.in", &s.input, &mut problems)?;
            let out = schema_of("schemas.out", &s.out, &mut problems)?;
            Some((input, out))
        });
        match (connection, problems.is_empty()) {
            (Some(connection), true) => Ok(Settings {
                connection,
                subject: o.subject,
                allowed_subjects: o.allowed_subjects,
                headers,
                request_timeout: Duration::from_millis(o.request_timeout_ms),
                keep,
                as_text: o.as_text,
                on_error: o.on_error,
                error_field: o.error_field,
                request_codec: o.request_codec,
                codec: o.codec,
                uploads: self.uploads,
                schemas,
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
    fn settings_are_read() {
        let s = check(json!({
            "url": "nats://a", "subject": "svc.echo", "keep": {"fields": [{"key": "id", "type": "U64"}]},
            "on_error": "emit", "error_field": "err"
        }))
        .unwrap();
        assert_eq!(s.keep.len(), 1);
        assert_eq!(s.on_error, OnError::Emit);
    }

    #[test]
    fn every_problem_is_reported() {
        let e = check(json!({
            "url": "nats://a", "subject": "a.*", "allowed_subjects": ["a..b"],
            "request_timeout_ms": 0, "keep": {"fields": [{"key": "data", "type": "STRING"}]},
            "error_field": "x", "codec": {"format": "json"}, "as_text": true
        }))
        .unwrap_err();
        assert_eq!(e.len(), 6, "{e:?}");
        assert!(check(json!({"url": "nats://a", "codec_sample": "s"})).is_err());
    }
}
