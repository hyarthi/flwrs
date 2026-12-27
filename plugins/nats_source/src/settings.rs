//! The node's settings: the launch args as the configurator gets them (JSON)
//! and as the plugin gets them (flags and files, turned back into the same
//! JSON by [`Args::form`]), checked once by [`Form::check`].

use clap::Parser;
use flwrs_plugin::cli::{Bootstrap, read_json};
use flwrs_plugin::schema::payload::SchemaDefinition;
use flwrs_plugin::schema::rules;
use flwrs_plugin_kit::nats::codec::{CodecArgs, CodecUploads};
use flwrs_plugin_kit::nats::{ConnectionArgs, ConnectionForm, subject};
use flwrs_plugin_kit::state::node::{StateArgs, StateSettings};
use serde::Deserialize;
use serde_json::{Map, Value as Json, json};
use std::path::PathBuf;
use std::time::Duration;

/// flwrs source plugin that turns NATS messages into events
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct Args {
    #[command(flatten)]
    pub bootstrap: Bootstrap,
    #[command(flatten)]
    pub connection: ConnectionArgs,
    #[command(flatten)]
    pub codec_args: CodecArgs,

    /// core, jetstream, kv or object
    #[arg(long, default_value = "core")]
    pub mode: String,
    /// JSON file: core: the subjects subscribed to (wildcards allowed)
    #[arg(long)]
    pub subjects: Option<PathBuf>,
    /// core: a queue group (each message to one member)
    #[arg(long)]
    pub queue_group: Option<String>,
    /// jetstream: the stream
    #[arg(long)]
    pub stream: Option<String>,
    /// jetstream: the consumer's name (default flwrs-<node id>)
    #[arg(long)]
    pub consumer: Option<String>,
    /// jetstream: an ephemeral consumer (removed once idle) instead of a durable one
    #[arg(long)]
    pub ephemeral: bool,
    /// jetstream: use the consumer as it is on the server (made by someone else)
    #[arg(long)]
    pub bind: bool,
    /// JSON file: jetstream: the subjects the consumer takes (wildcards allowed)
    #[arg(long)]
    pub filter_subjects: Option<PathBuf>,
    /// jetstream: all, last, new, by_start_sequence, by_start_time or last_per_subject
    #[arg(long, default_value = "all")]
    pub deliver: String,
    /// jetstream: the first sequence (deliver by_start_sequence)
    #[arg(long)]
    pub start_sequence: Option<u64>,
    /// jetstream: the first time, RFC 3339 (deliver by_start_time)
    #[arg(long)]
    pub start_time: Option<String>,
    /// jetstream: how long the server waits for an acknowledgement before redelivering
    #[arg(long, default_value_t = 30_000)]
    pub ack_wait_ms: u64,
    /// jetstream: deliveries per message at most (none: no limit)
    #[arg(long)]
    pub max_deliver: Option<i64>,
    /// jetstream: messages delivered and not acknowledged yet, at most
    #[arg(long, default_value_t = 1000)]
    pub max_ack_pending: i64,
    /// jetstream: the wait before a message the hub refused (retryably) comes again
    #[arg(long, default_value_t = 1000)]
    pub nak_delay_ms: u64,
    /// kv, object: the bucket
    #[arg(long)]
    pub bucket: Option<String>,
    /// JSON file: kv: the keys watched (wildcards allowed; default all)
    #[arg(long)]
    pub keys: Option<PathBuf>,
    /// kv, object: current (the latest of each, then changes), history (everything kept) or new (changes only)
    #[arg(long, default_value = "current")]
    pub start: String,
    /// kv, object: leave deletes and purges out
    #[arg(long)]
    pub ignore_deletes: bool,
    /// object: metadata, or content (the object's bytes as data)
    #[arg(long, default_value = "metadata")]
    pub emit: String,
    /// object: content: larger objects come without their data
    #[arg(long, default_value_t = 16 * 1024 * 1024)]
    pub max_object_bytes: u64,
    /// Without a codec: the data as text (STRING) instead of bytes
    #[arg(long)]
    pub as_text: bool,
    /// Events sent and not confirmed yet, at most
    #[arg(long, default_value_t = 256)]
    pub max_in_flight: u32,
    /// JSON file: decode the data by a format (the codec plugin's settings)
    #[arg(long)]
    pub codec: Option<PathBuf>,
    /// JSON file: the node's out schema (configured)
    #[arg(long)]
    pub out_schema: Option<PathBuf>,
    /// JSON file: kv, object: where the watch's place is kept ({"backend":
    /// "local" | "server" | "database", "database": …})
    #[arg(long)]
    pub state: Option<PathBuf>,
    #[command(flatten)]
    pub state_db: StateArgs,
}

impl Args {
    /// The settings as the launch args' JSON (files read), for [`Form`].
    pub fn form(&self) -> Result<Json, Vec<String>> {
        let mut problems = vec![];
        let mut out = Map::new();
        self.connection.form_into(&mut out);
        self.codec_args.form_into(&mut out);
        out.insert("mode".into(), json!(self.mode));
        out.insert("deliver".into(), json!(self.deliver));
        out.insert("ack_wait_ms".into(), json!(self.ack_wait_ms));
        out.insert("max_ack_pending".into(), json!(self.max_ack_pending));
        out.insert("nak_delay_ms".into(), json!(self.nak_delay_ms));
        out.insert("start".into(), json!(self.start));
        out.insert("emit".into(), json!(self.emit));
        out.insert("max_object_bytes".into(), json!(self.max_object_bytes));
        out.insert("max_in_flight".into(), json!(self.max_in_flight));
        for (key, on) in [
            ("ephemeral", self.ephemeral),
            ("bind", self.bind),
            ("ignore_deletes", self.ignore_deletes),
            ("as_text", self.as_text),
        ] {
            out.insert(key.into(), json!(on));
        }
        for (key, value) in [
            ("queue_group", &self.queue_group),
            ("stream", &self.stream),
            ("consumer", &self.consumer),
            ("start_time", &self.start_time),
            ("bucket", &self.bucket),
        ] {
            if let Some(v) = value {
                out.insert(key.into(), json!(v));
            }
        }
        if let Some(n) = self.start_sequence {
            out.insert("start_sequence".into(), json!(n));
        }
        if let Some(n) = self.max_deliver {
            out.insert("max_deliver".into(), json!(n));
        }
        for (key, path) in [
            ("subjects", &self.subjects),
            ("filter_subjects", &self.filter_subjects),
            ("keys", &self.keys),
            ("codec", &self.codec),
            ("out_schema", &self.out_schema),
            ("state", &self.state),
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
pub enum ModeName {
    #[default]
    Core,
    Jetstream,
    Kv,
    Object,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Deliver {
    #[default]
    All,
    Last,
    New,
    ByStartSequence,
    ByStartTime,
    LastPerSubject,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Start {
    /// The latest value of each key (object), then changes.
    #[default]
    Current,
    /// Everything the bucket keeps, then changes.
    History,
    /// Changes from now on.
    New,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Emit {
    #[default]
    Metadata,
    Content,
}

fn default_ack_wait() -> u64 {
    30_000
}
fn default_max_ack_pending() -> i64 {
    1000
}
fn default_nak_delay() -> u64 {
    1000
}
fn default_max_object() -> u64 {
    16 * 1024 * 1024
}
fn default_in_flight() -> u32 {
    256
}

/// The plugin's part of the launch args (the connection's and the codec's
/// uploads taken out first).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Own {
    #[serde(default)]
    mode: ModeName,
    #[serde(default)]
    subjects: Vec<String>,
    queue_group: Option<String>,
    stream: Option<String>,
    consumer: Option<String>,
    #[serde(default)]
    ephemeral: bool,
    #[serde(default)]
    bind: bool,
    #[serde(default)]
    filter_subjects: Vec<String>,
    #[serde(default)]
    deliver: Deliver,
    start_sequence: Option<u64>,
    start_time: Option<String>,
    #[serde(default = "default_ack_wait")]
    ack_wait_ms: u64,
    max_deliver: Option<i64>,
    #[serde(default = "default_max_ack_pending")]
    max_ack_pending: i64,
    #[serde(default = "default_nak_delay")]
    nak_delay_ms: u64,
    bucket: Option<String>,
    #[serde(default)]
    keys: Vec<String>,
    #[serde(default)]
    start: Start,
    #[serde(default)]
    ignore_deletes: bool,
    #[serde(default)]
    emit: Emit,
    #[serde(default = "default_max_object")]
    max_object_bytes: u64,
    #[serde(default)]
    as_text: bool,
    #[serde(default = "default_in_flight")]
    max_in_flight: u32,
    codec: Option<Json>,
    out_schema: Option<Json>,
    #[serde(default)]
    state: StateSettings,
    /// The state database's password and TLS files: the plugin's (secret,
    /// uploads), not the form's.
    #[allow(dead_code)]
    state_password: Option<String>,
    #[allow(dead_code)]
    state_tls_ca: Option<String>,
    #[allow(dead_code)]
    state_tls_cert: Option<String>,
    #[allow(dead_code)]
    state_tls_key: Option<String>,
}

/// The launch args, parsed (not checked yet).
#[derive(Debug)]
pub struct Form {
    connection: Result<ConnectionForm, Vec<String>>,
    uploads: CodecUploads,
    own: Own,
}

/// A JetStream consumer's settings.
#[derive(Debug, Clone)]
pub struct JetStream {
    pub stream: String,
    /// The consumer's name; `None`: an ephemeral one named by the server.
    pub consumer: Option<String>,
    pub bind: bool,
    pub filter_subjects: Vec<String>,
    pub deliver: Deliver,
    pub start_sequence: Option<u64>,
    pub start_time: Option<String>,
    pub ack_wait: Duration,
    pub max_deliver: Option<i64>,
    pub max_ack_pending: i64,
    pub nak_delay: Duration,
}

/// What the node reads.
#[derive(Debug, Clone)]
pub enum Mode {
    Core {
        subjects: Vec<String>,
        queue_group: Option<String>,
    },
    JetStream(JetStream),
    Kv {
        bucket: String,
        keys: Vec<String>,
        start: Start,
        ignore_deletes: bool,
    },
    Object {
        bucket: String,
        start: Start,
        ignore_deletes: bool,
        emit: Emit,
        max_object_bytes: u64,
    },
}

impl Mode {
    pub fn name(&self) -> ModeName {
        match self {
            Mode::Core { .. } => ModeName::Core,
            Mode::JetStream(_) => ModeName::Jetstream,
            Mode::Kv { .. } => ModeName::Kv,
            Mode::Object { .. } => ModeName::Object,
        }
    }

    /// Whether events carry a `data` field.
    pub fn has_data(&self) -> bool {
        !matches!(
            self,
            Mode::Object {
                emit: Emit::Metadata,
                ..
            }
        )
    }
}

/// Checked settings.
#[derive(Debug, Clone)]
pub struct Settings {
    pub connection: ConnectionForm,
    pub mode: Mode,
    pub as_text: bool,
    pub max_in_flight: usize,
    /// The `codec` setting, as given.
    pub codec: Option<Json>,
    pub uploads: CodecUploads,
    pub out_schema: Option<SchemaDefinition>,
    /// kv, object: where the watch's place is kept.
    pub state: StateSettings,
}

/// A name the server takes for a consumer: no dots, wildcards or spaces.
pub fn consumer_name(node_id: &str) -> String {
    let id: String = node_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("flwrs-{id}")
}

fn check_name(what: &str, name: &str, problems: &mut Vec<String>) {
    if name.is_empty()
        || name.chars().any(|c| {
            c.is_whitespace() || c.is_control() || matches!(c, '.' | '*' | '>' | '/' | '\\')
        })
    {
        problems.push(format!(
            "{what}: {name:?}: no dots, wildcards, slashes or spaces"
        ));
    }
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

    /// Every problem with the settings, or the settings; `node_id` names a
    /// durable consumer by default.
    pub fn check(self, node_id: &str) -> Result<Settings, Vec<String>> {
        let mut problems = vec![];
        let connection = self.connection.map_err(|e| problems.extend(e)).ok();
        let o = self.own;
        let refuse = |problems: &mut Vec<String>, key: &str, set: bool, modes: &str| {
            if set {
                problems.push(format!("{key}: for {modes}"));
            }
        };
        let core = o.mode == ModeName::Core;
        let js = o.mode == ModeName::Jetstream;
        let kv = o.mode == ModeName::Kv;
        let object = o.mode == ModeName::Object;
        refuse(
            &mut problems,
            "subjects",
            !core && !o.subjects.is_empty(),
            "core",
        );
        refuse(
            &mut problems,
            "queue_group",
            !core && o.queue_group.is_some(),
            "core",
        );
        for (key, set) in [
            ("stream", o.stream.is_some()),
            ("consumer", o.consumer.is_some()),
            ("ephemeral", o.ephemeral),
            ("bind", o.bind),
            ("filter_subjects", !o.filter_subjects.is_empty()),
            ("start_sequence", o.start_sequence.is_some()),
            ("start_time", o.start_time.is_some()),
            ("max_deliver", o.max_deliver.is_some()),
            ("deliver", o.deliver != Deliver::All),
        ] {
            refuse(&mut problems, key, !js && set, "jetstream");
        }
        refuse(
            &mut problems,
            "bucket",
            !(kv || object) && o.bucket.is_some(),
            "kv and object",
        );
        refuse(&mut problems, "keys", !kv && !o.keys.is_empty(), "kv");
        refuse(
            &mut problems,
            "ignore_deletes",
            !(kv || object) && o.ignore_deletes,
            "kv and object",
        );
        refuse(
            &mut problems,
            "start",
            !(kv || object) && o.start != Start::Current,
            "kv and object",
        );
        refuse(
            &mut problems,
            "emit",
            !object && o.emit != Emit::Metadata,
            "object",
        );
        // Core keeps no place, JetStream's is the consumer's (on the server).
        refuse(
            &mut problems,
            "state",
            !(kv || object) && o.state != StateSettings::default(),
            "kv and object",
        );
        problems.extend(o.state.check());
        let mode = match o.mode {
            ModeName::Core => {
                if o.subjects.is_empty() {
                    problems.push("subjects: at least one (core)".into());
                }
                for s in &o.subjects {
                    if let Err(e) = subject::check(s, true) {
                        problems.push(format!("subjects: {e}"));
                    }
                }
                if let Some(q) = &o.queue_group {
                    check_name("queue_group", q, &mut problems);
                }
                Mode::Core {
                    subjects: o.subjects,
                    queue_group: o.queue_group,
                }
            }
            ModeName::Jetstream => {
                let stream = o.stream.unwrap_or_default();
                if stream.is_empty() {
                    problems.push("stream: required (jetstream)".into());
                } else {
                    check_name("stream", &stream, &mut problems);
                }
                for s in &o.filter_subjects {
                    if let Err(e) = subject::check(s, true) {
                        problems.push(format!("filter_subjects: {e}"));
                    }
                }
                match (o.ephemeral, &o.consumer) {
                    (true, Some(_)) => {
                        problems.push("consumer: an ephemeral consumer has no name".into())
                    }
                    (_, Some(c)) => check_name("consumer", c, &mut problems),
                    _ => {}
                }
                if o.bind && o.ephemeral {
                    problems.push("bind: to a named consumer, not an ephemeral one".into());
                }
                match o.deliver {
                    Deliver::ByStartSequence if o.start_sequence.is_none() => problems
                        .push("start_sequence: required with deliver by_start_sequence".into()),
                    Deliver::ByStartTime => match &o.start_time {
                        None => {
                            problems.push("start_time: required with deliver by_start_time".into())
                        }
                        Some(t) => {
                            if let Err(e) =
                                flwrs_plugin_kit::nats::async_nats::datetime::parse_rfc3339(t)
                            {
                                problems.push(format!("start_time: {t:?}: {e}"));
                            }
                        }
                    },
                    _ => {}
                }
                if o.start_sequence.is_some() && o.deliver != Deliver::ByStartSequence {
                    problems.push("start_sequence: with deliver by_start_sequence".into());
                }
                if o.start_time.is_some() && o.deliver != Deliver::ByStartTime {
                    problems.push("start_time: with deliver by_start_time".into());
                }
                if o.ack_wait_ms == 0 {
                    problems.push("ack_wait_ms must be at least 1".into());
                }
                if o.max_ack_pending < 1 {
                    problems.push("max_ack_pending must be at least 1".into());
                }
                if matches!(o.max_deliver, Some(n) if n < 1) {
                    problems.push("max_deliver must be at least 1".into());
                }
                let consumer = match o.ephemeral {
                    true => None,
                    false => Some(o.consumer.unwrap_or_else(|| consumer_name(node_id))),
                };
                Mode::JetStream(JetStream {
                    stream,
                    consumer,
                    bind: o.bind,
                    filter_subjects: o.filter_subjects,
                    deliver: o.deliver,
                    start_sequence: o.start_sequence,
                    start_time: o.start_time,
                    ack_wait: Duration::from_millis(o.ack_wait_ms),
                    max_deliver: o.max_deliver,
                    max_ack_pending: o.max_ack_pending,
                    nak_delay: Duration::from_millis(o.nak_delay_ms),
                })
            }
            ModeName::Kv | ModeName::Object => {
                let bucket = o.bucket.unwrap_or_default();
                if bucket.is_empty() {
                    problems.push("bucket: required (kv, object)".into());
                } else {
                    check_name("bucket", &bucket, &mut problems);
                }
                if kv {
                    for k in &o.keys {
                        if let Err(e) = subject::check(k, true) {
                            problems.push(format!("keys: {e}"));
                        }
                    }
                    let keys = match o.keys.is_empty() {
                        true => vec![">".to_string()],
                        false => o.keys,
                    };
                    Mode::Kv {
                        bucket,
                        keys,
                        start: o.start,
                        ignore_deletes: o.ignore_deletes,
                    }
                } else {
                    if o.max_object_bytes == 0 {
                        problems.push("max_object_bytes must be at least 1".into());
                    }
                    Mode::Object {
                        bucket,
                        start: o.start,
                        ignore_deletes: o.ignore_deletes,
                        emit: o.emit,
                        max_object_bytes: o.max_object_bytes,
                    }
                }
            }
        };
        if o.max_in_flight == 0 {
            problems.push("max_in_flight must be at least 1".into());
        }
        if o.codec.is_some() && o.as_text {
            problems.push("as_text: without a codec (the codec has its own)".into());
        }
        if o.codec.is_none() {
            problems.extend(self.uploads.unused());
        }
        if o.codec.is_some() && !mode.has_data() {
            problems.push("codec: object metadata has no data to decode (emit content)".into());
        }
        let out_schema = o.out_schema.as_ref().and_then(|j| {
            match rules::parse_json(&j.to_string()) {
                Ok(s) => {
                    let errors = rules::check_well_formed(&s);
                    if errors.is_empty() {
                        return Some(s);
                    }
                    problems.push(format!("out_schema: {}", errors.join("; ")));
                }
                Err(e) => problems.push(format!("out_schema: {e}")),
            }
            None
        });
        match (connection, problems.is_empty()) {
            (Some(connection), true) => Ok(Settings {
                connection,
                mode,
                as_text: o.as_text,
                max_in_flight: o.max_in_flight as usize,
                codec: o.codec,
                uploads: self.uploads,
                out_schema,
                state: o.state,
            }),
            _ => Err(problems),
        }
    }
}

impl Settings {
    /// On several instances at once (a spread scene): a core subscription
    /// joins a queue group (`flwrs-<node id>` unless one is set), so each
    /// message goes to one instance; JetStream needs a durable consumer
    /// (shared by the instances); a KV or object watch can't be shared.
    pub fn spread_over(&mut self, node_id: &str) -> Result<(), String> {
        match &mut self.mode {
            Mode::Core { queue_group, .. } => {
                queue_group.get_or_insert_with(|| consumer_name(node_id));
                Ok(())
            }
            Mode::JetStream(js) if js.consumer.is_none() => Err(
                "on several instances a JetStream consumer must be durable (ephemeral is off)"
                    .into(),
            ),
            Mode::JetStream(_) => Ok(()),
            Mode::Kv { .. } | Mode::Object { .. } => Err(
                "a KV or object store watch runs on one instance: set the node to run on one host"
                    .into(),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(j: Json) -> Result<Settings, Vec<String>> {
        Form::parse(&j)?.check("node1")
    }

    #[test]
    fn modes_take_their_settings() {
        let s = check(json!({"url": "nats://a", "subjects": ["a.>"], "queue_group": "q"})).unwrap();
        assert!(
            matches!(s.mode, Mode::Core { ref queue_group, .. } if queue_group.as_deref() == Some("q"))
        );
        let s = check(json!({"url": "nats://a", "mode": "jetstream", "stream": "S"})).unwrap();
        let Mode::JetStream(js) = &s.mode else {
            panic!()
        };
        assert_eq!(js.consumer.as_deref(), Some("flwrs-node1"));
        let s = check(
            json!({"url": "nats://a", "mode": "jetstream", "stream": "S", "ephemeral": true}),
        )
        .unwrap();
        let Mode::JetStream(js) = &s.mode else {
            panic!()
        };
        assert!(js.consumer.is_none());
        let s = check(json!({"url": "nats://a", "mode": "kv", "bucket": "b"})).unwrap();
        assert!(matches!(s.mode, Mode::Kv { ref keys, .. } if keys == &[">"]));
        let s =
            check(json!({"url": "nats://a", "mode": "object", "bucket": "b", "emit": "content"}))
                .unwrap();
        assert!(s.mode.has_data());
    }

    #[test]
    fn every_problem_is_reported() {
        let e = check(json!({
            "url": "nats://a", "mode": "jetstream", "subjects": ["a"], "deliver": "by_start_time",
            "ack_wait_ms": 0, "max_in_flight": 0, "codec_sample": "s.json", "consumer": "a.b",
            "bucket": "x"
        }))
        .unwrap_err();
        assert_eq!(e.len(), 8, "{e:?}");
        let e = check(json!({"url": "nats://a", "subjects": ["a..b"]})).unwrap_err();
        assert_eq!(e.len(), 1, "{e:?}");
        assert!(check(json!({"url": "nats://a", "subjects": ["a"], "extra": 1})).is_err());
        assert!(check(json!({"subjects": ["a"]})).is_err());
    }

    #[test]
    fn state_is_for_watches() {
        let s = check(
            json!({"url": "nats://a", "mode": "kv", "bucket": "b", "state": {"backend": "server"}}),
        )
        .unwrap();
        assert!(s.state.blocks());
        let s = check(json!({"url": "nats://a", "subjects": ["a"], "state": {"backend": "local"}}))
            .unwrap();
        assert!(!s.state.blocks());
        let e = check(json!({
            "url": "nats://a", "mode": "jetstream", "stream": "S",
            "state": {"backend": "database"}
        }))
        .unwrap_err();
        assert_eq!(e.len(), 2, "{e:?}");
        let e = check(json!({
            "url": "nats://a", "mode": "object", "bucket": "b", "state": {"backend": "server", "database": {
                "connection": {"type": "postgres", "url": "postgres://h/db"}, "schema": "s"}}
        }))
        .unwrap_err();
        assert_eq!(e, ["state.database: only for backend database"]);
    }

    #[test]
    fn spreading_shares_or_refuses() {
        let mut s = check(json!({"url": "nats://a", "subjects": ["a"]})).unwrap();
        s.spread_over("n.1").unwrap();
        assert!(
            matches!(s.mode, Mode::Core { ref queue_group, .. } if queue_group.as_deref() == Some("flwrs-n_1"))
        );
        let mut s = check(
            json!({"url": "nats://a", "mode": "jetstream", "stream": "S", "ephemeral": true}),
        )
        .unwrap();
        assert!(s.spread_over("n").is_err());
        let mut s = check(json!({"url": "nats://a", "mode": "kv", "bucket": "b"})).unwrap();
        assert!(s.spread_over("n").is_err());
    }
}
