//! The node's settings: the launch args as the configurator gets them (JSON)
//! and as the plugin gets them (flags and files, turned back into the same
//! JSON by [`Args::form`]), checked once by [`Form::check_in`]: every
//! problem is reported, not just the first.

use crate::codec::{CodecFiles, decode_settings};
use crate::schema::metadata_fields;
use clap::Parser;
use flwrs_codec::settings::REGISTRY_SECRET_ENV;
use flwrs_plugin::cli::{Bootstrap, read_json};
use flwrs_plugin::schema::payload::SchemaDefinition;
use flwrs_plugin::schema::rules;
use flwrs_plugin_kit::kafka::{Connection, ConnectionArgs, ConnectionForm, PASSWORD_ENV};
use serde::Deserialize;
use serde_json::{Map, Value as Json, json};
use std::path::{Path, PathBuf};

/// Records the plugin holds (polled, not confirmed yet) unless
/// `max_in_flight` says otherwise.
pub const DEFAULT_MAX_IN_FLIGHT: u32 = 256;
/// Records one poll may return unless `max_poll_records` says otherwise.
pub const DEFAULT_MAX_POLL_RECORDS: u32 = 500;

/// flwrs source plugin that turns Kafka records into events
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct Args {
    #[command(flatten)]
    pub hub: Bootstrap,

    #[command(flatten)]
    pub connection: ConnectionArgs,

    /// group: a consumer group; share: a share group (Kafka 4.2+); assign: the partitions listed
    #[arg(long, default_value = "group")]
    pub mode: String,
    /// JSON file: the topics, ["a", "b"] (group, share)
    #[arg(long)]
    pub topics: Option<PathBuf>,
    /// A regular expression: every topic whose whole name matches (group)
    #[arg(long)]
    pub topic_pattern: Option<String>,
    /// JSON file: the partitions read, [{"topic", "partitions": [0, 1]}] (assign)
    #[arg(long)]
    pub partitions: Option<PathBuf>,
    /// The consumer or share group, or where assign commits (default flwrs-<node id>)
    #[arg(long)]
    pub group_id: Option<String>,
    /// Where a partition without a committed offset starts: earliest, latest or timestamp
    #[arg(long, default_value = "latest")]
    pub start: String,
    /// start timestamp: the first records at or after this time (RFC 3339)
    #[arg(long)]
    pub start_time: Option<String>,
    /// The consumer group protocol: auto, consumer (KIP-848) or classic
    #[arg(long, default_value = "auto")]
    pub group_protocol: String,
    /// The classic protocol's session timeout, in milliseconds
    #[arg(long)]
    pub session_timeout_ms: Option<u64>,
    /// read_committed (records of aborted transactions skipped) or read_uncommitted
    #[arg(long, default_value = "read_committed")]
    pub isolation: String,
    /// Records held at once (received, not confirmed by the hub yet)
    #[arg(long)]
    pub max_in_flight: Option<u32>,
    /// Records one poll may return
    #[arg(long)]
    pub max_poll_records: Option<u32>,
    /// The key as text (STRING), not bytes
    #[arg(long)]
    pub key_as_text: bool,
    /// The value as text (STRING), not bytes (without a codec)
    #[arg(long)]
    pub value_as_text: bool,
    /// JSON file: the codec decoding the values ({"format", …})
    #[arg(long)]
    pub codec: Option<PathBuf>,
    /// An uploaded sample value (read by the configurator only)
    #[arg(long)]
    pub codec_sample: Option<PathBuf>,
    /// Uploaded .proto files and descriptor sets (once per file)
    #[arg(long)]
    pub proto_files: Vec<PathBuf>,
    /// PEM file: the schema registry's CA(s) (its password or token comes from CODEC_REGISTRY_SECRET)
    #[arg(long)]
    pub registry_ca: Option<PathBuf>,
    /// JSON file: the node's out schema (configured)
    #[arg(long)]
    pub out_schema: Option<PathBuf>,
}

impl Args {
    /// The settings as the launch args' JSON (files read), for [`Form`].
    pub fn form(&self) -> Result<Json, Vec<String>> {
        let mut problems = vec![];
        let mut out = self.connection.form();
        out.insert("mode".into(), json!(self.mode));
        out.insert("start".into(), json!(self.start));
        out.insert("isolation".into(), json!(self.isolation));
        out.insert("group_protocol".into(), json!(self.group_protocol));
        out.insert("key_as_text".into(), json!(self.key_as_text));
        out.insert("value_as_text".into(), json!(self.value_as_text));
        for (key, value) in [
            ("topic_pattern", &self.topic_pattern),
            ("group_id", &self.group_id),
            ("start_time", &self.start_time),
        ] {
            if let Some(v) = value {
                out.insert(key.into(), json!(v));
            }
        }
        for (key, value) in [
            ("max_in_flight", self.max_in_flight),
            ("max_poll_records", self.max_poll_records),
        ] {
            if let Some(v) = value {
                out.insert(key.into(), json!(v));
            }
        }
        if let Some(v) = self.session_timeout_ms {
            out.insert("session_timeout_ms".into(), json!(v));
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
            ("topics", &self.topics),
            ("partitions", &self.partitions),
            ("codec", &self.codec),
            ("out_schema", &self.out_schema),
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
pub enum Mode {
    /// A consumer group: the group's members split the partitions.
    #[default]
    Group,
    /// A share group (KIP-932): records handed out one at a time, each
    /// acknowledged on its own.
    Share,
    /// The partitions listed, read by this node alone.
    Assign,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StartName {
    Earliest,
    #[default]
    Latest,
    Timestamp,
}

/// Where a partition without a committed offset starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    Earliest,
    Latest,
    /// At the first record at or after this time (Unix ms).
    Time(i64),
}

/// The consumer group protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum GroupProtocolName {
    /// The consumer protocol (KIP-848) where the brokers have it (Kafka
    /// 4.0+), else classic.
    #[default]
    Auto,
    Consumer,
    Classic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Isolation {
    #[default]
    ReadCommitted,
    ReadUncommitted,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assignment {
    pub topic: String,
    pub partitions: Vec<i32>,
}

/// What the node reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Topics {
    Names(Vec<String>),
    Pattern(String),
    Partitions(Vec<Assignment>),
}

impl Topics {
    /// The topics named (none for a pattern).
    pub fn named(&self) -> Vec<String> {
        match self {
            Topics::Names(n) => n.clone(),
            Topics::Pattern(_) => vec![],
            Topics::Partitions(a) => a.iter().map(|a| a.topic.clone()).collect(),
        }
    }
}

/// The launch args as JSON, less the connection's.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Form {
    #[serde(skip)]
    connection: Option<ConnectionForm>,
    #[serde(default)]
    mode: Mode,
    topics: Option<Vec<String>>,
    topic_pattern: Option<String>,
    partitions: Option<Vec<Assignment>>,
    group_id: Option<String>,
    #[serde(default)]
    start: StartName,
    start_time: Option<String>,
    #[serde(default)]
    isolation: Isolation,
    #[serde(default)]
    group_protocol: GroupProtocolName,
    session_timeout_ms: Option<u64>,
    max_in_flight: Option<u32>,
    max_poll_records: Option<u32>,
    #[serde(default)]
    key_as_text: bool,
    #[serde(default)]
    value_as_text: bool,
    codec: Option<Json>,
    codec_sample: Option<String>,
    #[serde(default)]
    proto_files: Vec<String>,
    registry_secret: Option<String>,
    registry_ca: Option<String>,
    out_schema: Option<Json>,
}

/// Checked settings.
#[derive(Debug, Clone)]
pub struct Settings {
    pub connection: Connection,
    pub mode: Mode,
    pub topics: Topics,
    /// The group (or where assign commits); `None`: flwrs-<node id>.
    pub group_id: Option<String>,
    pub start: Start,
    pub isolation: Isolation,
    pub group_protocol: GroupProtocolName,
    /// The classic protocol's session timeout.
    pub session_timeout: std::time::Duration,
    pub max_in_flight: usize,
    pub max_poll_records: usize,
    pub key_as_text: bool,
    pub value_as_text: bool,
    /// The codec decoding values, if set.
    pub codec: Option<flwrs_codec::settings::Settings>,
    /// The configured out schema, if set.
    pub out_schema: Option<SchemaDefinition>,
}

impl Settings {
    /// The group: the configured one, else `flwrs-<node>`.
    pub fn group_for(&self, node: &str) -> String {
        self.group_id
            .clone()
            .unwrap_or_else(|| format!("flwrs-{node}"))
    }
}

/// An RFC 3339 time as Unix milliseconds.
fn parse_time(text: &str) -> Result<i64, String> {
    let t: pbjson_types::Timestamp = serde_json::from_value(json!(text))
        .map_err(|_| format!("start_time {text:?}: not an RFC 3339 time"))?;
    Ok(t.seconds * 1000 + i64::from(t.nanos / 1_000_000))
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
        let topics = self.topics.filter(|t| !t.is_empty());
        let pattern = self.topic_pattern.filter(|p| !p.is_empty());
        let partitions = self.partitions.filter(|p| !p.is_empty());
        for t in topics.iter().flatten() {
            if t.is_empty() || t.len() > 249 {
                problems.push(format!("topics: {t:?} isn't a topic name"));
            }
        }
        let chosen = match self.mode {
            Mode::Group => {
                if partitions.is_some() {
                    problems.push("partitions: for mode assign".into());
                }
                match (topics, pattern) {
                    (Some(t), None) => Some(Topics::Names(t)),
                    (None, Some(p)) => {
                        if let Err(e) =
                            flwrs_plugin_kit::kafka::krafka::consumer::TopicPattern::new(&p)
                        {
                            problems.push(format!("topic_pattern: {e}"));
                        }
                        Some(Topics::Pattern(p))
                    }
                    (Some(_), Some(_)) => {
                        problems.push("topics and topic_pattern: one or the other".into());
                        None
                    }
                    (None, None) => {
                        problems.push("topics (or topic_pattern): what to read".into());
                        None
                    }
                }
            }
            Mode::Share => {
                if partitions.is_some() {
                    problems.push("partitions: for mode assign".into());
                }
                if pattern.is_some() {
                    problems.push("topic_pattern: for mode group (a share group subscribes to topics by name)".into());
                }
                match topics {
                    Some(t) => Some(Topics::Names(t)),
                    None => {
                        problems.push("topics: what the share group reads".into());
                        None
                    }
                }
            }
            Mode::Assign => {
                if topics.is_some() || pattern.is_some() {
                    problems.push(
                        "topics and topic_pattern: for modes group and share (assign reads partitions)"
                            .into(),
                    );
                }
                match partitions {
                    Some(p) => {
                        for (i, a) in p.iter().enumerate() {
                            if a.topic.is_empty() {
                                problems.push(format!("partitions[{i}].topic is empty"));
                            }
                            if a.partitions.is_empty() || a.partitions.iter().any(|p| *p < 0) {
                                problems.push(format!(
                                    "partitions[{i}].partitions: partition numbers (0 and up)"
                                ));
                            }
                        }
                        Some(Topics::Partitions(p))
                    }
                    None => {
                        problems.push("partitions: what mode assign reads".into());
                        None
                    }
                }
            }
        };
        if self.group_id.as_deref() == Some("") {
            problems.push("group_id is empty".into());
        }
        let start = match (self.start, self.start_time.as_deref()) {
            (StartName::Timestamp, Some(t)) => match parse_time(t) {
                Ok(ms) => Start::Time(ms),
                Err(e) => {
                    problems.push(e);
                    Start::Latest
                }
            },
            (StartName::Timestamp, None) => {
                problems.push("start timestamp needs start_time".into());
                Start::Latest
            }
            (_, Some(_)) => {
                problems.push("start_time: for start timestamp".into());
                Start::Latest
            }
            (StartName::Earliest, None) => Start::Earliest,
            (StartName::Latest, None) => Start::Latest,
        };
        if self.mode == Mode::Share && matches!(start, Start::Time(_)) {
            problems.push("start timestamp: share groups start at earliest or latest".into());
        }
        let positive = |v: Option<u32>, default: u32, what: &str, problems: &mut Vec<String>| {
            let v = v.unwrap_or(default);
            if v == 0 {
                problems.push(format!("{what} must be at least 1"));
            }
            v as usize
        };
        let max_in_flight = positive(
            self.max_in_flight,
            DEFAULT_MAX_IN_FLIGHT,
            "max_in_flight",
            &mut problems,
        );
        let max_poll_records = positive(
            self.max_poll_records,
            DEFAULT_MAX_POLL_RECORDS,
            "max_poll_records",
            &mut problems,
        );
        if self.mode != Mode::Group && self.group_protocol != GroupProtocolName::Auto {
            problems.push("group_protocol: for mode group".into());
        }
        let session_timeout_ms = self.session_timeout_ms.unwrap_or(45_000);
        if self.session_timeout_ms.is_some() && self.group_protocol != GroupProtocolName::Classic {
            problems.push(
                "session_timeout_ms: for group_protocol classic (the consumer protocol's is the brokers')"
                    .into(),
            );
        }
        if !(1_000..=3_600_000).contains(&session_timeout_ms) {
            problems.push("session_timeout_ms: 1000 to 3600000".into());
        }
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
                decode_settings(codec, &files, &metadata_fields(self.key_as_text), dir)
                    .map_err(|e| problems.extend(e))
                    .ok()
            }
            None => {
                if files.sample.is_some()
                    || !files.proto_files.is_empty()
                    || files.registry_ca.is_some()
                {
                    problems.push("codec_sample, proto_files and registry_ca: for a codec".into());
                }
                None
            }
        };
        let out_schema =
            self.out_schema
                .as_ref()
                .and_then(|j| match rules::parse_json(&j.to_string()) {
                    Ok(s) if rules::check_well_formed(&s).is_empty() => Some(s),
                    Ok(s) => {
                        problems.push(format!(
                            "out_schema: {}",
                            rules::check_well_formed(&s).join("; ")
                        ));
                        None
                    }
                    Err(e) => {
                        problems.push(format!("out_schema: {e}"));
                        None
                    }
                });
        match (connection, chosen) {
            (Some(connection), Some(topics)) if problems.is_empty() => Ok(Settings {
                connection,
                mode: self.mode,
                topics,
                group_id: self.group_id,
                start,
                isolation: self.isolation,
                group_protocol: self.group_protocol,
                session_timeout: std::time::Duration::from_millis(session_timeout_ms),
                max_in_flight,
                max_poll_records,
                key_as_text: self.key_as_text,
                value_as_text: self.value_as_text,
                codec,
                out_schema,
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
        let s = check(json!({"bootstrap": "k:9092", "topics": ["a", "b"]})).unwrap();
        assert_eq!(s.mode, Mode::Group);
        assert_eq!(s.topics, Topics::Names(vec!["a".into(), "b".into()]));
        assert_eq!(s.group_for("n1"), "flwrs-n1");
        assert_eq!(
            (s.start, s.isolation),
            (Start::Latest, Isolation::ReadCommitted)
        );
        assert_eq!(s.max_in_flight, DEFAULT_MAX_IN_FLIGHT as usize);
        let s = check(json!({"bootstrap": "k:9092", "mode": "assign",
            "partitions": [{"topic": "a", "partitions": [0, 2]}], "group_id": "g",
            "start": "timestamp", "start_time": "2026-01-02T03:04:05.250Z"}))
        .unwrap();
        assert_eq!(s.topics.named(), ["a"]);
        assert_eq!(s.start, Start::Time(1_767_323_045_250));
        let s = check(json!({"bootstrap": "k:9092", "topic_pattern": "orders-.*",
            "codec": {"format": "json", "record_schema": {"fields": [{"key": "n", "type": "I64"}]}}}))
        .unwrap();
        assert!(s.codec.is_some());
    }

    #[test]
    fn reports_every_problem() {
        let e = check(
            json!({"bootstrap": "k:9092", "mode": "share", "topic_pattern": "x",
            "partitions": [{"topic": "a", "partitions": []}], "start": "timestamp",
            "max_in_flight": 0, "value_as_text": true,
            "codec": {"format": "json", "mode": "encode", "on_error": "nack"}}),
        )
        .unwrap_err();
        for expected in [
            "partitions: for mode assign",
            "topic_pattern: for mode group",
            "topics: what the share group reads",
            "start timestamp needs start_time",
            "max_in_flight",
            "value_as_text",
            "codec.mode",
            "codec.on_error",
        ] {
            assert!(
                e.iter().any(|p| p.contains(expected)),
                "{expected:?} not in {e:?}"
            );
        }
        let e = check(json!({"bootstrap": "k:9092", "topics": ["a"], "topic_pattern": "("}))
            .unwrap_err();
        assert!(e[0].contains("one or the other"), "{e:?}");
        assert!(check(json!({"topics": ["a"]})).is_err());
        assert!(check(json!({"bootstrap": "k:1", "topics": ["a"], "bogus": 1})).is_err());
        let e = check(json!({"bootstrap": "k:1", "mode": "assign"})).unwrap_err();
        assert_eq!(e, ["partitions: what mode assign reads"]);
    }
}
