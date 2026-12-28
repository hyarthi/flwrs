//! The node's settings: the launch args as the configurator gets them (JSON)
//! and as the plugin gets them (flags and files, turned back into the same
//! JSON by [`Args::form`]), checked once by [`Form::check_in`]: every
//! problem is reported, not just the first.

use crate::codec::{CodecFiles, encode_settings};
use crate::schema::metadata_fields;
use clap::Parser;
use flwrs_codec::settings::REGISTRY_SECRET_ENV;
use flwrs_plugin::cli::{Bootstrap, read_json};
use flwrs_plugin::schema::payload::SchemaDefinition;
use flwrs_plugin::schema::rules;
use flwrs_plugin_kit::binary::BinaryAs;
use flwrs_plugin_kit::kafka::{Connection, ConnectionArgs, ConnectionForm, PASSWORD_ENV};
use serde::Deserialize;
use serde_json::{Map, Value as Json, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Events produced at once unless `max_in_flight` says otherwise.
pub const DEFAULT_MAX_IN_FLIGHT: u32 = 64;
/// A transaction's events unless `transaction_events` says otherwise.
pub const DEFAULT_TRANSACTION_EVENTS: u32 = 100;
/// How long a transaction waits for more events unless
/// `transaction_wait_ms` says otherwise.
pub const DEFAULT_TRANSACTION_WAIT_MS: u64 = 20;

/// flwrs sink plugin that produces each event to Kafka
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct Args {
    #[command(flatten)]
    pub hub: Bootstrap,

    #[command(flatten)]
    pub connection: ConnectionArgs,

    /// The topic every event goes to (else each event's topic field)
    #[arg(long)]
    pub topic: Option<String>,
    /// JSON file: the topics events may name, ["orders", "audit-*"]
    #[arg(long)]
    pub allowed_topics: Option<PathBuf>,
    /// The key as text (STRING), not bytes
    #[arg(long)]
    pub key_as_text: bool,
    /// The value as text (STRING), not bytes (without a codec)
    #[arg(long)]
    pub value_as_text: bool,
    /// bytes, or blob: the value is declared a blob reference (without a codec)
    #[arg(long, default_value = "bytes")]
    pub binary_as: String,
    /// all (every in-sync replica), leader or none
    #[arg(long, default_value = "all")]
    pub acks: String,
    /// on: the idempotent producer (no duplicates from its own retries; needs acks all); off
    #[arg(long, default_value = "on")]
    pub idempotence: String,
    /// none, gzip, snappy, lz4 or zstd
    #[arg(long, default_value = "none")]
    pub compression: String,
    /// How long a batch waits for more records, in milliseconds
    #[arg(long)]
    pub linger_ms: Option<u64>,
    /// A batch's size limit per partition, in bytes
    #[arg(long)]
    pub batch_bytes: Option<u64>,
    /// How long a record may take to be written, retries included, in milliseconds
    #[arg(long)]
    pub delivery_timeout_ms: Option<u64>,
    /// Events produced at once (1: one at a time, in order)
    #[arg(long)]
    pub max_in_flight: Option<u32>,
    /// Events written in transactions (acknowledged once committed)
    #[arg(long)]
    pub transactional: bool,
    /// The most events in one transaction
    #[arg(long)]
    pub transaction_events: Option<u32>,
    /// How long a transaction waits for more events, in milliseconds
    #[arg(long)]
    pub transaction_wait_ms: Option<u64>,
    /// JSON file: the codec encoding the values ({"format", …})
    #[arg(long)]
    pub codec: Option<PathBuf>,
    /// An uploaded sample record (read by the configurator only)
    #[arg(long)]
    pub codec_sample: Option<PathBuf>,
    /// Uploaded .proto files and descriptor sets (once per file)
    #[arg(long)]
    pub proto_files: Vec<PathBuf>,
    /// PEM file: the schema registry's CA(s) (its password or token comes from CODEC_REGISTRY_SECRET)
    #[arg(long)]
    pub registry_ca: Option<PathBuf>,
    /// JSON file: the node's in schema (configured)
    #[arg(long)]
    pub in_schema: Option<PathBuf>,
}

impl Args {
    /// The settings as the launch args' JSON (files read), for [`Form`].
    pub fn form(&self) -> Result<Json, Vec<String>> {
        let mut problems = vec![];
        let mut out = self.connection.form();
        out.insert("key_as_text".into(), json!(self.key_as_text));
        out.insert("value_as_text".into(), json!(self.value_as_text));
        out.insert("binary_as".into(), json!(self.binary_as));
        out.insert("acks".into(), json!(self.acks));
        out.insert("idempotence".into(), json!(self.idempotence));
        out.insert("compression".into(), json!(self.compression));
        out.insert("transactional".into(), json!(self.transactional));
        if let Some(t) = &self.topic {
            out.insert("topic".into(), json!(t));
        }
        for (key, value) in [
            ("linger_ms", self.linger_ms),
            ("batch_bytes", self.batch_bytes),
            ("delivery_timeout_ms", self.delivery_timeout_ms),
            ("transaction_wait_ms", self.transaction_wait_ms),
            ("max_in_flight", self.max_in_flight.map(u64::from)),
            ("transaction_events", self.transaction_events.map(u64::from)),
        ] {
            if let Some(v) = value {
                out.insert(key.into(), json!(v));
            }
        }
        for (key, value) in [
            ("codec_sample", &self.codec_sample),
            ("registry_ca", &self.registry_ca),
        ] {
            if let Some(v) = value {
                out.insert(key.into(), json!(v));
            }
        }
        if !self.proto_files.is_empty() {
            out.insert("proto_files".into(), json!(self.proto_files));
        }
        if let Ok(secret) = std::env::var(REGISTRY_SECRET_ENV) {
            out.insert("registry_secret".into(), json!(secret));
        }
        for (key, path) in [
            ("allowed_topics", &self.allowed_topics),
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

    /// The checked settings (files relative to the working directory; the
    /// SASL password from its environment variable).
    pub fn settings(&self) -> Result<Settings, Vec<String>> {
        self.settings_with(std::env::var(PASSWORD_ENV).ok())
    }

    /// The checked settings with this SASL password.
    pub fn settings_with(&self, password: Option<String>) -> Result<Settings, Vec<String>> {
        Form::parse(&self.form()?)?.check_in(Path::new("."), password)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Acks {
    #[default]
    All,
    Leader,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OnOff {
    #[default]
    On,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Compression {
    #[default]
    None,
    Gzip,
    Snappy,
    Lz4,
    Zstd,
}

/// Topics events may name: names, or prefixes (`audit-*`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AllowedTopics(Vec<String>);

impl AllowedTopics {
    /// No list: every topic.
    pub fn allows(&self, topic: &str) -> bool {
        self.0.is_empty()
            || self.0.iter().any(|a| match a.strip_suffix('*') {
                Some(prefix) => topic.starts_with(prefix),
                None => a == topic,
            })
    }
}

/// The launch args as JSON, less the connection's.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Form {
    #[serde(skip)]
    connection: Option<ConnectionForm>,
    topic: Option<String>,
    #[serde(default)]
    allowed_topics: Vec<String>,
    #[serde(default)]
    key_as_text: bool,
    #[serde(default)]
    value_as_text: bool,
    #[serde(default)]
    binary_as: BinaryAs,
    #[serde(default)]
    acks: Acks,
    #[serde(default)]
    idempotence: OnOff,
    #[serde(default)]
    compression: Compression,
    linger_ms: Option<u64>,
    batch_bytes: Option<u64>,
    delivery_timeout_ms: Option<u64>,
    max_in_flight: Option<u32>,
    #[serde(default)]
    transactional: bool,
    transaction_events: Option<u32>,
    transaction_wait_ms: Option<u64>,
    codec: Option<Json>,
    codec_sample: Option<String>,
    #[serde(default)]
    proto_files: Vec<String>,
    registry_secret: Option<String>,
    registry_ca: Option<String>,
    in_schema: Option<Json>,
}

/// Transactions' settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transactions {
    pub events: usize,
    pub wait: Duration,
}

/// Checked settings.
#[derive(Debug, Clone)]
pub struct Settings {
    pub connection: Connection,
    /// The topic every event goes to; `None`: the event's `topic` field.
    pub topic: Option<String>,
    pub allowed_topics: AllowedTopics,
    pub key_as_text: bool,
    pub value_as_text: bool,
    /// How the value is declared without a codec (`blob`: a reference).
    /// Either is taken at run time.
    pub binary_as: BinaryAs,
    pub acks: Acks,
    pub idempotent: bool,
    pub compression: Compression,
    pub linger: Option<Duration>,
    pub batch_bytes: Option<usize>,
    pub delivery_timeout: Option<Duration>,
    pub max_in_flight: usize,
    pub transactions: Option<Transactions>,
    /// The codec encoding values, if set.
    pub codec: Option<flwrs_codec::settings::Settings>,
    /// The configured in schema, if set.
    pub in_schema: Option<SchemaDefinition>,
}

fn check_topic(t: &str) -> bool {
    !t.is_empty()
        && t.len() <= 249
        && t != "."
        && t != ".."
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

impl Form {
    pub fn parse(json: &Json) -> Result<Form, Vec<String>> {
        let Json::Object(map) = json else {
            return Err(vec!["the settings: an object".into()]);
        };
        let mut map: Map<String, Json> = map.clone();
        let connection = ConnectionForm::take(&mut map);
        let form: Result<Form, _> = serde_json::from_value(Json::Object(map));
        match (connection, form) {
            (Ok(c), Ok(mut f)) => {
                f.connection = Some(c);
                Ok(f)
            }
            (c, f) => {
                let mut problems = c.err().unwrap_or_default();
                if let Err(e) = f {
                    problems.push(format!("the settings: {e}"));
                }
                Err(problems)
            }
        }
    }

    /// Every problem with the settings, or the settings; uploads in `dir`,
    /// the SASL password given.
    pub fn check_in(self, dir: &Path, password: Option<String>) -> Result<Settings, Vec<String>> {
        let mut problems = vec![];
        let connection = self
            .connection
            .expect("set by parse")
            .check_in(dir, password)
            .map_err(|e| problems.extend(e))
            .ok();
        let topic = self.topic.filter(|t| !t.is_empty());
        if let Some(t) = &topic
            && !check_topic(t)
        {
            problems.push(format!("topic {t:?} isn't a topic name"));
        }
        for a in &self.allowed_topics {
            if !check_topic(a.strip_suffix('*').unwrap_or(a)) && a != "*" {
                problems.push(format!(
                    "allowed_topics: {a:?} is neither a topic name nor a prefix ending in *"
                ));
            }
        }
        let allowed_topics = AllowedTopics(self.allowed_topics);
        if let Some(t) = &topic
            && !allowed_topics.allows(t)
        {
            problems.push(format!("topic {t:?} isn't in allowed_topics"));
        }
        let idempotent = self.idempotence == OnOff::On;
        if idempotent && self.acks != Acks::All {
            problems.push("idempotence on needs acks all (or set idempotence off)".into());
        }
        if self.transactional && !idempotent {
            problems.push("transactional needs idempotence on".into());
        }
        let positive = |v: Option<u64>, what: &str, problems: &mut Vec<String>| {
            if v == Some(0) {
                problems.push(format!("{what} must be at least 1"));
            }
            v
        };
        let linger = self.linger_ms.map(Duration::from_millis);
        let batch_bytes = positive(self.batch_bytes, "batch_bytes", &mut problems)
            .map(|b| usize::try_from(b).unwrap_or(usize::MAX));
        let delivery_timeout = positive(
            self.delivery_timeout_ms,
            "delivery_timeout_ms",
            &mut problems,
        )
        .map(Duration::from_millis);
        let max_in_flight = positive(
            self.max_in_flight.map(u64::from),
            "max_in_flight",
            &mut problems,
        )
        .unwrap_or(u64::from(DEFAULT_MAX_IN_FLIGHT)) as usize;
        let transaction_events = positive(
            self.transaction_events.map(u64::from),
            "transaction_events",
            &mut problems,
        );
        let transactions = if self.transactional {
            Some(Transactions {
                events: transaction_events.unwrap_or(u64::from(DEFAULT_TRANSACTION_EVENTS))
                    as usize,
                wait: Duration::from_millis(
                    self.transaction_wait_ms
                        .unwrap_or(DEFAULT_TRANSACTION_WAIT_MS),
                ),
            })
        } else {
            if transaction_events.is_some() || self.transaction_wait_ms.is_some() {
                problems
                    .push("transaction_events and transaction_wait_ms: for transactional".into());
            }
            None
        };
        let files = CodecFiles {
            sample: self.codec_sample.filter(|s| !s.is_empty()),
            proto_files: self.proto_files,
            registry_secret: self.registry_secret.filter(|s| !s.is_empty()),
            registry_ca: self.registry_ca.filter(|s| !s.is_empty()),
        };
        let codec = match &self.codec {
            Some(codec) => {
                if self.value_as_text {
                    problems.push("value_as_text: for values without a codec".into());
                }
                if self.binary_as == BinaryAs::Blob {
                    problems.push(
                        "binary_as: blob is for values without a codec (the codec encodes a record)"
                            .into(),
                    );
                }
                encode_settings(
                    codec,
                    &files,
                    &metadata_fields(topic.is_none(), self.key_as_text),
                    dir,
                )
                .map_err(|e| problems.extend(e))
                .ok()
            }
            None => {
                if self.binary_as == BinaryAs::Blob && self.value_as_text {
                    problems.push(
                        "value_as_text and binary_as blob: the value is one or the other".into(),
                    );
                }
                if files.sample.is_some()
                    || !files.proto_files.is_empty()
                    || files.registry_ca.is_some()
                {
                    problems.push("codec_sample, proto_files and registry_ca: for a codec".into());
                }
                None
            }
        };
        let in_schema =
            self.in_schema
                .as_ref()
                .and_then(|j| match rules::parse_json(&j.to_string()) {
                    Ok(s) if rules::check_well_formed(&s).is_empty() => Some(s),
                    Ok(s) => {
                        problems.push(format!(
                            "in_schema: {}",
                            rules::check_well_formed(&s).join("; ")
                        ));
                        None
                    }
                    Err(e) => {
                        problems.push(format!("in_schema: {e}"));
                        None
                    }
                });
        match connection {
            Some(connection) if problems.is_empty() => Ok(Settings {
                connection,
                topic,
                allowed_topics,
                key_as_text: self.key_as_text,
                value_as_text: self.value_as_text,
                binary_as: self.binary_as,
                acks: self.acks,
                idempotent,
                compression: self.compression,
                linger,
                batch_bytes,
                delivery_timeout,
                max_in_flight,
                transactions,
                codec,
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
        Form::parse(&j)?.check_in(Path::new("."), None)
    }

    #[test]
    fn reads_the_settings() {
        let s =
            check(json!({"bootstrap": "k:9092", "allowed_topics": ["orders", "audit-*"]})).unwrap();
        assert_eq!(
            (s.acks, s.idempotent, s.topic.as_deref()),
            (Acks::All, true, None)
        );
        assert!(s.allowed_topics.allows("audit-eu") && s.allowed_topics.allows("orders"));
        assert!(!s.allowed_topics.allows("ordersx"));
        assert_eq!(s.max_in_flight, DEFAULT_MAX_IN_FLIGHT as usize);
        let s = check(json!({"bootstrap": "k:9092", "topic": "t", "transactional": true,
            "transaction_events": 10, "compression": "zstd",
            "codec": {"format": "json", "record_schema": {"fields": [{"key": "n", "type": "I64"}]}}}))
        .unwrap();
        assert_eq!(
            s.transactions,
            Some(Transactions {
                events: 10,
                wait: Duration::from_millis(DEFAULT_TRANSACTION_WAIT_MS)
            })
        );
        assert!(s.codec.is_some());
        let s =
            check(json!({"bootstrap": "k:9092", "acks": "leader", "idempotence": "off"})).unwrap();
        assert!(!s.idempotent);
        let s = check(json!({"bootstrap": "k:9092", "binary_as": "blob"})).unwrap();
        assert_eq!(s.binary_as, BinaryAs::Blob);
        let e = check(json!({"bootstrap": "k:9092", "binary_as": "blob", "value_as_text": true}))
            .unwrap_err();
        assert!(e.iter().any(|p| p.contains("one or the other")), "{e:?}");
    }

    #[test]
    fn reports_every_problem() {
        let e = check(
            json!({"bootstrap": "k:9092", "topic": "a b", "acks": "none",
            "allowed_topics": ["x"], "transaction_events": 3, "max_in_flight": 0,
            "value_as_text": true, "binary_as": "blob",
            "codec": {"format": "json", "mode": "decode", "on_error": "emit"}}),
        )
        .unwrap_err();
        for expected in [
            "isn't a topic name",
            "isn't in allowed_topics",
            "needs acks all",
            "for transactional",
            "max_in_flight",
            "value_as_text",
            "binary_as",
            "codec.mode",
            "codec.on_error",
        ] {
            assert!(
                e.iter().any(|p| p.contains(expected)),
                "{expected:?} not in {e:?}"
            );
        }
        assert!(check(json!({"bootstrap": "k:1", "bogus": 1})).is_err());
    }
}
