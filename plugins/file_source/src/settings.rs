//! The node's settings: the launch args as the configurator gets them (JSON)
//! and as the plugin gets them (flags and files, turned back into the same
//! JSON by [`Args::form`]), checked once by [`Form::check`].

use clap::Parser;
use flwrs_codec::stream::{FileFormat, FormatForm, Limits};
use flwrs_plugin::cli::Bootstrap;
use flwrs_plugin::schema::payload::SchemaDefinition;
use flwrs_plugin::schema::rules;
use flwrs_plugin_kit::binary::BinaryAs;
use flwrs_plugin_kit::schedule::{Schedule, parse_cron, parse_duration};
use flwrs_plugin_kit::state::node::{StateArgs, StateSettings};
use flwrs_plugin_kit::storage::args::LocationArgs;
use flwrs_plugin_kit::storage::{Filter, LocationConfig, check_key};
use flwrs_types::path::Path as DotPath;
use jiff::tz::TimeZone;
use serde::Deserialize;
use serde_json::{Map, Value as Json, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// flwrs source plugin that reads files
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct Args {
    #[command(flatten)]
    pub bootstrap: Bootstrap,

    /// JSON file: where the files are ({"type": "local", "root": …}, s3, gcs, azure)
    #[arg(long)]
    pub location: PathBuf,
    #[command(flatten)]
    pub location_args: LocationArgs,
    /// Files in the root's subfolders too
    #[arg(long)]
    pub recursive: bool,
    /// JSON file: globs a file's path must match (one of)
    #[arg(long)]
    pub include: Option<PathBuf>,
    /// JSON file: globs of files left out
    #[arg(long)]
    pub exclude: Option<PathBuf>,
    /// watch, interval, cron or once
    #[arg(long)]
    pub trigger: Option<String>,
    /// How often to look (interval), or look again besides watching (watch)
    #[arg(long)]
    pub interval: Option<String>,
    /// The cron pattern (trigger cron)
    #[arg(long)]
    pub cron: Option<String>,
    /// The cron pattern's time zone (default UTC)
    #[arg(long)]
    pub timezone: Option<String>,
    /// new, changes or all
    #[arg(long)]
    pub emit: Option<String>,
    /// How long a file must be unchanged before it's read
    #[arg(long)]
    pub min_age: Option<String>,
    /// metadata, content, lines or records
    #[arg(long)]
    pub read: Option<String>,
    /// The content as text (a STRING field), not bytes
    #[arg(long)]
    pub as_text: bool,
    /// Largest file read as content
    #[arg(long)]
    pub max_content_bytes: Option<u64>,
    /// bytes or blob: how the content is declared and made
    #[arg(long)]
    pub binary_as: Option<String>,
    /// beginning or end: where reading lines starts in a file seen for the
    /// first time
    #[arg(long)]
    pub start_at: Option<String>,
    /// The records' format
    #[arg(long)]
    pub format: Option<String>,
    /// JSON file: CSV options
    #[arg(long)]
    pub csv: Option<PathBuf>,
    /// JSON file: XML options
    #[arg(long)]
    pub xml: Option<PathBuf>,
    /// JSON file: spreadsheet options
    #[arg(long)]
    pub spreadsheet: Option<PathBuf>,
    /// JSON file: Parquet options
    #[arg(long)]
    pub parquet: Option<PathBuf>,
    /// JSON file: Avro options
    #[arg(long)]
    pub avro: Option<PathBuf>,
    /// JSON file: Protobuf options
    #[arg(long)]
    pub protobuf: Option<PathBuf>,
    /// Uploaded .proto files and descriptor sets (once per file)
    #[arg(long)]
    pub proto_files: Vec<PathBuf>,
    /// Dot path inside a document to its records
    #[arg(long)]
    pub records_path: Option<String>,
    /// JSON file: the records' payload schema ({"fields": […]})
    #[arg(long)]
    pub record_schema: Option<PathBuf>,
    /// An uploaded sample file (read by the configurator only)
    #[arg(long)]
    pub sample: Option<PathBuf>,
    /// Largest document read whole (formats and paths that don't stream)
    #[arg(long)]
    pub max_document_bytes: Option<u64>,
    /// keep, delete or move: what happens to a file once read
    #[arg(long)]
    pub after: Option<String>,
    /// The folder (below the root) files are moved to (after move)
    #[arg(long)]
    pub move_to: Option<String>,
    /// An event when a run ends
    #[arg(long)]
    pub run_end: bool,
    /// skip or emit: a file that can't be read
    #[arg(long)]
    pub on_error: Option<String>,
    /// Events sent and not yet confirmed, at most
    #[arg(long)]
    pub max_in_flight: Option<u64>,
    /// JSON file: the node's out schema (configured)
    #[arg(long)]
    pub out_schema: Option<PathBuf>,
    /// JSON file: where the progress is kept ({"backend": "local" |
    /// "server" | "database", "database": …})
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
        for (key, on) in [
            ("recursive", self.recursive),
            ("as_text", self.as_text),
            ("run_end", self.run_end),
        ] {
            if on {
                out.insert(key.into(), json!(true));
            }
        }
        for (key, value) in [
            ("trigger", &self.trigger),
            ("interval", &self.interval),
            ("cron", &self.cron),
            ("timezone", &self.timezone),
            ("emit", &self.emit),
            ("min_age", &self.min_age),
            ("read", &self.read),
            ("binary_as", &self.binary_as),
            ("start_at", &self.start_at),
            ("format", &self.format),
            ("records_path", &self.records_path),
            ("after", &self.after),
            ("move_to", &self.move_to),
            ("on_error", &self.on_error),
        ] {
            if let Some(v) = value {
                out.insert(key.into(), json!(v));
            }
        }
        for (key, value) in [
            ("max_content_bytes", self.max_content_bytes),
            ("max_document_bytes", self.max_document_bytes),
            ("max_in_flight", self.max_in_flight),
        ] {
            if let Some(n) = value {
                out.insert(key.into(), json!(n));
            }
        }
        for (key, path) in [
            ("location", Some(&self.location)),
            ("include", self.include.as_ref()),
            ("exclude", self.exclude.as_ref()),
            ("csv", self.csv.as_ref()),
            ("xml", self.xml.as_ref()),
            ("spreadsheet", self.spreadsheet.as_ref()),
            ("parquet", self.parquet.as_ref()),
            ("avro", self.avro.as_ref()),
            ("protobuf", self.protobuf.as_ref()),
            ("record_schema", self.record_schema.as_ref()),
            ("out_schema", self.out_schema.as_ref()),
            ("state", self.state.as_ref()),
        ] {
            let Some(path) = path else { continue };
            match std::fs::read_to_string(path)
                .map_err(|e| e.to_string())
                .and_then(|t| serde_json::from_str::<Json>(&t).map_err(|e| e.to_string()))
            {
                Ok(v) => {
                    out.insert(key.into(), v);
                }
                Err(e) => problems.push(format!("--{key} {}: {e}", path.display())),
            }
        }
        // Uploads: their paths, as the configurator sees their names.
        if !self.proto_files.is_empty() {
            out.insert(
                "proto_files".into(),
                json!(
                    self.proto_files
                        .iter()
                        .map(|p| p.to_string_lossy())
                        .collect::<Vec<_>>()
                ),
            );
        }
        if let Some(p) = &self.sample {
            out.insert("sample".into(), json!(p.to_string_lossy()));
        }
        self.location_args.form_into(&mut out, &mut problems);
        if problems.is_empty() {
            Ok(Json::Object(out))
        } else {
            Err(problems)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TriggerName {
    /// The default for local files; others: `interval`.
    #[default]
    Watch,
    Interval,
    Cron,
    Once,
}

/// Which files a run takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Emit {
    /// Each file once.
    #[default]
    New,
    /// New files, and files changed since they were read.
    Changes,
    /// Every file, every run.
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ReadName {
    Metadata,
    #[default]
    Content,
    Lines,
    Records,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StartAt {
    #[default]
    Beginning,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AfterName {
    #[default]
    Keep,
    Delete,
    Move,
}

/// A file (or a record) that can't be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OnError {
    /// Logged (WARN) and passed over; the file is tried again once it
    /// changes.
    #[default]
    Skip,
    /// An `error` event names it.
    Emit,
}

pub const DEFAULT_MAX_CONTENT_BYTES: u64 = 8 << 20;
pub const DEFAULT_MAX_IN_FLIGHT: usize = 256;
const DEFAULT_INTERVAL: &str = "1m";
const DEFAULT_MIN_AGE: &str = "1s";

/// The launch args as JSON.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Form {
    pub location: LocationConfig,
    /// Never here but in a test's settings (it comes as an env var).
    pub location_secret: Option<String>,
    pub location_credentials: Option<String>,
    pub location_ca: Option<String>,
    /// Configured: a remote location's URL.
    pub reservations: Option<Vec<String>>,
    #[serde(default)]
    pub recursive: bool,
    #[serde(default)]
    pub include: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Default: watch for local files, else interval.
    pub trigger: Option<TriggerName>,
    pub interval: Option<String>,
    pub cron: Option<String>,
    pub timezone: Option<String>,
    #[serde(default)]
    pub emit: Emit,
    pub min_age: Option<String>,
    #[serde(default)]
    pub read: ReadName,
    #[serde(default)]
    pub as_text: bool,
    pub max_content_bytes: Option<u64>,
    pub binary_as: Option<BinaryAs>,
    #[serde(default)]
    pub start_at: StartAt,
    pub format: Option<Json>,
    pub csv: Option<Json>,
    pub xml: Option<Json>,
    pub spreadsheet: Option<Json>,
    pub parquet: Option<Json>,
    pub avro: Option<Json>,
    pub protobuf: Option<Json>,
    #[serde(default)]
    pub proto_files: Vec<String>,
    pub records_path: Option<String>,
    pub record_schema: Option<Json>,
    pub sample: Option<String>,
    pub max_document_bytes: Option<u64>,
    #[serde(default)]
    pub after: AfterName,
    pub move_to: Option<String>,
    #[serde(default)]
    pub run_end: bool,
    #[serde(default)]
    pub on_error: OnError,
    pub max_in_flight: Option<u64>,
    pub out_schema: Option<Json>,
    #[serde(default)]
    pub state: StateSettings,
    /// The state database's password and TLS files: the plugin's (secret,
    /// uploads), not the form's.
    pub state_password: Option<String>,
    pub state_tls_ca: Option<String>,
    pub state_tls_cert: Option<String>,
    pub state_tls_key: Option<String>,
}

#[derive(Debug, Clone)]
pub enum Trigger {
    /// Watched for changes (local files), and looked at again every
    /// `rescan`.
    Watch {
        rescan: Duration,
    },
    Every(Schedule),
    Once,
}

#[derive(Debug, Clone)]
pub enum Read {
    Metadata,
    Content {
        as_text: bool,
        max_bytes: u64,
        /// BYTES or a blob (not with `as_text`).
        binary_as: BinaryAs,
    },
    Lines {
        start_at: StartAt,
    },
    Records {
        format: FileFormat,
        path: Option<DotPath>,
        limits: Limits,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum After {
    Keep,
    Delete,
    /// Into this folder below the root (the file's path below it kept).
    Move(String),
}

/// Checked settings.
#[derive(Debug, Clone)]
pub struct Settings {
    pub location: LocationConfig,
    /// Uploaded files' names: a GCS key, a CA.
    pub location_credentials: Option<String>,
    pub location_ca: Option<String>,
    pub reservations: Option<Vec<String>>,
    pub recursive: bool,
    pub filter: Filter,
    pub trigger: Trigger,
    pub emit: Emit,
    pub min_age: Duration,
    pub read: Read,
    pub after: After,
    pub run_end: bool,
    pub on_error: OnError,
    pub max_in_flight: usize,
    /// The record's fields as declared (`record_schema`), if they are.
    pub record_schema: Option<SchemaDefinition>,
    pub sample: Option<String>,
    pub out_schema: Option<SchemaDefinition>,
    pub state: StateSettings,
}

impl Form {
    pub fn parse(json: &Json) -> Result<Form, Vec<String>> {
        serde_json::from_value(json.clone()).map_err(|e| vec![format!("the settings: {e}")])
    }

    /// Every problem with the settings, or the settings; uploads relative
    /// to the working directory.
    pub fn check(self) -> Result<Settings, Vec<String>> {
        self.check_in(Path::new("."))
    }

    /// [`Form::check`] with uploads in `dir`.
    pub fn check_in(self, dir: &Path) -> Result<Settings, Vec<String>> {
        let mut problems: Vec<String> = flwrs_plugin_kit::storage::args::check(
            &self.location,
            (
                self.location_credentials.is_some(),
                self.location_ca.is_some(),
            ),
        );
        let trigger_name = self.trigger.unwrap_or(if self.location.is_local() {
            TriggerName::Watch
        } else {
            TriggerName::Interval
        });
        let mut duration = |name: &str, text: &str| match parse_duration(text) {
            Ok(d) => Some(d),
            Err(e) => {
                problems.push(format!("{name}: {e}"));
                None
            }
        };
        let interval = duration(
            "interval",
            self.interval.as_deref().unwrap_or(DEFAULT_INTERVAL),
        )
        .unwrap_or(Duration::from_secs(60));
        let min_age = duration(
            "min_age",
            self.min_age.as_deref().unwrap_or(DEFAULT_MIN_AGE),
        )
        .unwrap_or_default();
        if interval < Duration::from_millis(100) {
            problems.push("interval must be at least 100ms".into());
        }
        let trigger = match trigger_name {
            TriggerName::Watch => Trigger::Watch { rescan: interval },
            TriggerName::Interval => Trigger::Every(Schedule::Every {
                period: interval,
                anchor: jiff::Timestamp::now(),
            }),
            TriggerName::Once => Trigger::Once,
            TriggerName::Cron => {
                let tz = match self.timezone.as_deref() {
                    None | Some("UTC") => Some(TimeZone::UTC),
                    Some(name) => TimeZone::get(name)
                        .map_err(|e| problems.push(format!("timezone {name:?}: {e}")))
                        .ok(),
                };
                let cron = match &self.cron {
                    Some(p) => parse_cron(p).map_err(|e| problems.push(e)).ok(),
                    None => {
                        problems.push("cron: the pattern is missing (trigger cron)".into());
                        None
                    }
                };
                match (cron, tz) {
                    (Some(cron), Some(tz)) => Trigger::Every(Schedule::Cron {
                        cron: Box::new(cron),
                        tz,
                    }),
                    _ => Trigger::Once,
                }
            }
        };
        if trigger_name != TriggerName::Cron {
            for (name, set) in [
                ("cron", self.cron.is_some()),
                ("timezone", self.timezone.is_some()),
            ] {
                if set {
                    problems.push(format!("{name}: for trigger cron"));
                }
            }
        }
        if trigger_name == TriggerName::Watch && !self.location.is_local() {
            problems.push("trigger watch: for local files (use interval or cron)".into());
        }
        let filter = Filter::new(&self.include, &self.exclude)
            .map_err(|e| problems.extend(e))
            .ok();

        let format_keys = [
            ("format", self.format.is_some()),
            ("csv", self.csv.is_some()),
            ("xml", self.xml.is_some()),
            ("spreadsheet", self.spreadsheet.is_some()),
            ("parquet", self.parquet.is_some()),
            ("avro", self.avro.is_some()),
            ("protobuf", self.protobuf.is_some()),
            ("proto_files", !self.proto_files.is_empty()),
            ("records_path", self.records_path.is_some()),
            ("record_schema", self.record_schema.is_some()),
            ("sample", self.sample.is_some()),
            ("max_document_bytes", self.max_document_bytes.is_some()),
        ];
        let read = match self.read {
            ReadName::Records => {
                let mut form = Map::new();
                for (key, value) in [
                    ("format", &self.format),
                    ("csv", &self.csv),
                    ("xml", &self.xml),
                    ("spreadsheet", &self.spreadsheet),
                    ("parquet", &self.parquet),
                    ("avro", &self.avro),
                    ("protobuf", &self.protobuf),
                ] {
                    if let Some(v) = value {
                        form.insert(key.into(), v.clone());
                    }
                }
                form.insert("proto_files".into(), json!(self.proto_files));
                let format = if self.format.is_none() {
                    problems.push("format: needed to read records".into());
                    None
                } else {
                    serde_json::from_value::<FormatForm>(Json::Object(form))
                        .map_err(|e| problems.push(format!("the format's settings: {e}")))
                        .ok()
                        .and_then(|f| f.build(dir).map_err(|e| problems.extend(e)).ok())
                };
                let path = self
                    .records_path
                    .as_deref()
                    .filter(|p| !p.is_empty())
                    .and_then(|p| {
                        DotPath::parse(p)
                            .map_err(|e| problems.push(format!("records_path: {e}")))
                            .ok()
                    });
                let mut limits = Limits::default();
                if let Some(n) = self.max_document_bytes {
                    limits.max_document_bytes = n;
                }
                format.map(|format| Read::Records {
                    format,
                    path,
                    limits,
                })
            }
            other => {
                for (key, set) in format_keys {
                    if set {
                        problems.push(format!("{key}: for read records"));
                    }
                }
                Some(match other {
                    ReadName::Metadata => Read::Metadata,
                    ReadName::Content => Read::Content {
                        as_text: self.as_text,
                        max_bytes: self.max_content_bytes.unwrap_or(DEFAULT_MAX_CONTENT_BYTES),
                        binary_as: self.binary_as.unwrap_or_default(),
                    },
                    _ => Read::Lines {
                        start_at: self.start_at,
                    },
                })
            }
        };
        if self.read != ReadName::Content {
            for (key, set) in [
                ("as_text", self.as_text),
                ("max_content_bytes", self.max_content_bytes.is_some()),
                ("binary_as", self.binary_as.is_some()),
            ] {
                if set {
                    problems.push(format!("{key}: for read content"));
                }
            }
        } else if self.as_text && self.binary_as.is_some() {
            problems.push("binary_as: the content is text (as_text)".into());
        }
        if self.read != ReadName::Lines && self.start_at != StartAt::Beginning {
            problems.push("start_at: for read lines".into());
        }
        let after = match (self.after, &self.move_to) {
            (AfterName::Move, Some(to)) => match check_key(to.trim_matches('/')) {
                Ok(()) if !to.trim_matches('/').is_empty() => {
                    After::Move(to.trim_matches('/').to_string())
                }
                Ok(()) => {
                    problems.push("move_to: a folder below the root, not the root".into());
                    After::Keep
                }
                Err(e) => {
                    problems.push(format!("move_to: {e}"));
                    After::Keep
                }
            },
            (AfterName::Move, None) => {
                problems.push("move_to: the folder to move files to (after move)".into());
                After::Keep
            }
            (_, Some(_)) => {
                problems.push("move_to: for after move".into());
                After::Keep
            }
            (AfterName::Keep, None) => After::Keep,
            (AfterName::Delete, None) => After::Delete,
        };
        if self.read == ReadName::Lines && after != After::Keep {
            problems
                .push("after: lines are read as files grow, so files are kept (after keep)".into());
        }
        if self.emit == Emit::All && after != After::Keep {
            problems.push("emit all reads every file every run: after must be keep".into());
        }
        let max_in_flight = match self.max_in_flight {
            None => DEFAULT_MAX_IN_FLIGHT,
            Some(n @ 1..=65_536) => n as usize,
            Some(_) => {
                problems.push("max_in_flight: 1 to 65536".into());
                1
            }
        };
        let schema = |key: &str, value: &Option<Json>, problems: &mut Vec<String>| {
            value.as_ref().and_then(|v| {
                rules::parse_json(&v.to_string())
                    .and_then(|s| match rules::check_well_formed(&s).as_slice() {
                        [] => Ok(s),
                        errors => Err(errors.join("; ")),
                    })
                    .map_err(|e| problems.push(format!("{key}: {e}")))
                    .ok()
            })
        };
        let record_schema = schema("record_schema", &self.record_schema, &mut problems);
        let out_schema = schema("out_schema", &self.out_schema, &mut problems);
        problems.extend(self.state.check());
        match (read, filter, problems.is_empty()) {
            (Some(read), Some(filter), true) => Ok(Settings {
                location: self.location,
                location_credentials: self.location_credentials,
                location_ca: self.location_ca,
                reservations: self.reservations,
                recursive: self.recursive,
                filter,
                trigger,
                emit: self.emit,
                min_age,
                read,
                after,
                run_end: self.run_end,
                on_error: self.on_error,
                max_in_flight,
                record_schema,
                sample: self.sample,
                out_schema,
                state: self.state,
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
    fn defaults_and_problems() {
        let s = check(json!({"location": {"type": "local", "root": "/data/in"}})).unwrap();
        assert!(
            matches!(s.trigger, Trigger::Watch { rescan } if rescan == Duration::from_secs(60))
        );
        assert!(matches!(
            s.read,
            Read::Content {
                as_text: false,
                binary_as: BinaryAs::Bytes,
                ..
            }
        ));
        assert_eq!((s.emit, s.after.clone()), (Emit::New, After::Keep));
        assert_eq!(s.min_age, Duration::from_secs(1));

        let e = check(
            json!({"location": {"type": "local"}, "read": "records", "after": "move",
                             "trigger": "cron", "as_text": true, "include": ["["], "binary_as": "blob"}),
        )
        .unwrap_err();
        for wanted in [
            "format: needed",
            "move_to: the folder",
            "cron: the pattern",
            "as_text: for read content",
            "binary_as: for read content",
            "include",
        ] {
            assert!(e.iter().any(|p| p.contains(wanted)), "{wanted}: {e:?}");
        }
        let e = check(json!({"location": {"type": "local"}, "format": "csv", "emit": "all", "after": "delete"}))
            .unwrap_err();
        assert!(
            e.iter().any(|p| p.contains("format: for read records")),
            "{e:?}"
        );
        assert!(e.iter().any(|p| p.contains("emit all")), "{e:?}");
    }

    #[test]
    fn records_and_schedules() {
        let s = check(json!({
            "location": {"type": "local", "root": "in"}, "trigger": "cron", "cron": "0 * * * *",
            "timezone": "Europe/Berlin", "read": "records", "format": "csv",
            "csv": {"delimiter": ";"}, "records_path": "", "after": "move", "move_to": "done/"
        }))
        .unwrap();
        assert!(matches!(s.trigger, Trigger::Every(Schedule::Cron { .. })));
        assert!(matches!(&s.read, Read::Records { path: None, .. }));
        assert_eq!(s.after, After::Move("done".into()));
        let e = check(json!({"location": {"type": "local"}, "read": "records", "format": "csv", "json_lines": true}))
            .unwrap_err();
        assert!(e[0].contains("json_lines"), "{e:?}"); // a writing setting: unknown here
    }
}
