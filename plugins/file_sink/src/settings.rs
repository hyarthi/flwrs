//! The node's settings: the launch args as the configurator gets them (JSON)
//! and as the plugin gets them (flags and files, turned back into the same
//! JSON by [`Args::form`]), checked once by [`Form::check`].

use clap::Parser;
use flwrs_codec::stream::{FileFormat, FormatForm, appends};
use flwrs_plugin::cli::Bootstrap;
use flwrs_plugin::schema::payload::SchemaDefinition;
use flwrs_plugin::schema::rules;
use flwrs_plugin_kit::binary::BinaryAs;
use flwrs_plugin_kit::schedule::parse_duration;
use flwrs_plugin_kit::storage::args::LocationArgs;
use flwrs_plugin_kit::storage::template::Template;
use flwrs_plugin_kit::storage::{IfExists, LocationConfig};
use jiff::tz::TimeZone;
use serde::Deserialize;
use serde_json::{Map, Value as Json, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// flwrs sink plugin that writes files
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct Args {
    #[command(flatten)]
    pub bootstrap: Bootstrap,

    /// JSON file: where the files go ({"type": "local", "root": …}, s3, gcs, azure)
    #[arg(long)]
    pub location: PathBuf,
    #[command(flatten)]
    pub location_args: LocationArgs,
    /// The file's path below the root, a template ({field}, {time:%Y/%m/%d}, …)
    #[arg(long)]
    pub path: String,
    /// per_event, append or batch
    #[arg(long)]
    pub mode: Option<String>,
    /// content (a field's bytes) or record (the event, in a format)
    #[arg(long)]
    pub write: Option<String>,
    /// The field written (write content)
    #[arg(long)]
    pub field: Option<String>,
    /// The field is text (STRING), not bytes
    #[arg(long)]
    pub as_text: bool,
    /// bytes or blob: how the content field is declared (write content)
    #[arg(long)]
    pub binary_as: Option<String>,
    /// Text written after each event's content (append)
    #[arg(long)]
    pub separator: Option<String>,
    /// The records' format (write record)
    #[arg(long)]
    pub format: Option<String>,
    /// JSON values one per line (JSON lines), not one document
    #[arg(long)]
    pub json_lines: bool,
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
    /// JSON file: the records' payload schema ({"fields": […]})
    #[arg(long)]
    pub record_schema: Option<PathBuf>,
    /// An uploaded sample file (read by the configurator only)
    #[arg(long)]
    pub sample: Option<PathBuf>,
    /// overwrite, skip, fail or unique: a file that's there already
    #[arg(long)]
    pub if_exists: Option<String>,
    /// A batch is written once it holds this many records
    #[arg(long)]
    pub max_records: Option<u64>,
    /// A batch is written once its records take this many bytes (as JSON)
    #[arg(long)]
    pub max_bytes: Option<u64>,
    /// A batch is written this long after its first record
    #[arg(long)]
    pub max_age: Option<String>,
    /// Files kept open for appending, at most
    #[arg(long)]
    pub max_open_files: Option<u64>,
    /// The time zone of {time} in paths (default UTC)
    #[arg(long)]
    pub timezone: Option<String>,
    /// JSON file: the node's in schema (configured)
    #[arg(long)]
    pub in_schema: Option<PathBuf>,
}

impl Args {
    /// The settings as the launch args' JSON (files read), for [`Form`].
    pub fn form(&self) -> Result<Json, Vec<String>> {
        let mut problems = vec![];
        let mut out = Map::new();
        out.insert("path".into(), json!(self.path));
        for (key, on) in [("as_text", self.as_text), ("json_lines", self.json_lines)] {
            if on {
                out.insert(key.into(), json!(true));
            }
        }
        for (key, value) in [
            ("mode", &self.mode),
            ("write", &self.write),
            ("field", &self.field),
            ("binary_as", &self.binary_as),
            ("separator", &self.separator),
            ("format", &self.format),
            ("if_exists", &self.if_exists),
            ("max_age", &self.max_age),
            ("timezone", &self.timezone),
        ] {
            if let Some(v) = value {
                out.insert(key.into(), json!(v));
            }
        }
        for (key, value) in [
            ("max_records", self.max_records),
            ("max_bytes", self.max_bytes),
            ("max_open_files", self.max_open_files),
        ] {
            if let Some(n) = value {
                out.insert(key.into(), json!(n));
            }
        }
        for (key, path) in [
            ("location", Some(&self.location)),
            ("csv", self.csv.as_ref()),
            ("xml", self.xml.as_ref()),
            ("spreadsheet", self.spreadsheet.as_ref()),
            ("parquet", self.parquet.as_ref()),
            ("avro", self.avro.as_ref()),
            ("protobuf", self.protobuf.as_ref()),
            ("record_schema", self.record_schema.as_ref()),
            ("in_schema", self.in_schema.as_ref()),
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
        if !self.proto_files.is_empty() {
            let files: Vec<_> = self
                .proto_files
                .iter()
                .map(|p| p.to_string_lossy())
                .collect();
            out.insert("proto_files".into(), json!(files));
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
pub enum Mode {
    /// One file per event, written whole (atomically).
    #[default]
    PerEvent,
    /// Each event appended to its file.
    Append,
    /// Records collected per file and written together.
    Batch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WriteName {
    #[default]
    Content,
    Record,
}

/// What an event becomes.
#[derive(Debug, Clone)]
pub enum Write {
    /// A field's bytes (or text), as they are; declared as text with
    /// `as_text`, else as `binary_as` says (BYTES or BLOB_REF).
    Content {
        field: String,
        as_text: bool,
        binary_as: BinaryAs,
    },
    /// The event as a record in a format.
    Record { format: FileFormat },
}

pub const DEFAULT_FIELD: &str = "content";
pub const DEFAULT_MAX_RECORDS: u64 = 10_000;
pub const DEFAULT_MAX_BYTES: u64 = 64 << 20;
pub const DEFAULT_MAX_AGE: &str = "1m";
pub const DEFAULT_MAX_OPEN_FILES: usize = 64;

/// When a batch is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Roll {
    pub max_records: u64,
    pub max_bytes: u64,
    pub max_age: Duration,
}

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
    pub path: String,
    #[serde(default)]
    pub mode: Mode,
    #[serde(default)]
    pub write: WriteName,
    pub field: Option<String>,
    #[serde(default)]
    pub as_text: bool,
    pub binary_as: Option<BinaryAs>,
    pub separator: Option<String>,
    pub format: Option<Json>,
    #[serde(default)]
    pub json_lines: bool,
    pub csv: Option<Json>,
    pub xml: Option<Json>,
    pub spreadsheet: Option<Json>,
    pub parquet: Option<Json>,
    pub avro: Option<Json>,
    pub protobuf: Option<Json>,
    #[serde(default)]
    pub proto_files: Vec<String>,
    pub record_schema: Option<Json>,
    pub sample: Option<String>,
    pub if_exists: Option<IfExists>,
    pub max_records: Option<u64>,
    pub max_bytes: Option<u64>,
    pub max_age: Option<String>,
    pub max_open_files: Option<u64>,
    pub timezone: Option<String>,
    pub in_schema: Option<Json>,
}

/// Checked settings.
#[derive(Debug, Clone)]
pub struct Settings {
    pub location: LocationConfig,
    /// Uploaded files' names: a GCS key, a CA.
    pub location_credentials: Option<String>,
    pub location_ca: Option<String>,
    pub reservations: Option<Vec<String>>,
    pub path: Template,
    pub mode: Mode,
    pub write: Write,
    pub separator: Vec<u8>,
    pub if_exists: IfExists,
    pub roll: Roll,
    pub max_open_files: usize,
    pub tz: TimeZone,
    /// The record's fields as declared (`record_schema`), if they are.
    pub record_schema: Option<SchemaDefinition>,
    pub sample: Option<String>,
    pub in_schema: Option<SchemaDefinition>,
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
        let path = Template::parse(&self.path)
            .map_err(|e| problems.push(format!("path: {e}")))
            .ok();
        let format_keys = [
            ("format", self.format.is_some()),
            ("json_lines", self.json_lines),
            ("csv", self.csv.is_some()),
            ("xml", self.xml.is_some()),
            ("spreadsheet", self.spreadsheet.is_some()),
            ("parquet", self.parquet.is_some()),
            ("avro", self.avro.is_some()),
            ("protobuf", self.protobuf.is_some()),
            ("proto_files", !self.proto_files.is_empty()),
            ("record_schema", self.record_schema.is_some()),
            ("sample", self.sample.is_some()),
        ];
        let write = match self.write {
            WriteName::Content => {
                for (key, set) in format_keys {
                    if set {
                        problems.push(format!("{key}: for write record"));
                    }
                }
                let field = self.field.clone().unwrap_or_else(|| DEFAULT_FIELD.into());
                if field.is_empty() || field.contains(['.', '[', ']']) {
                    problems.push(format!("field: {field:?} isn't a top-level field name"));
                }
                if self.as_text && self.binary_as.is_some() {
                    problems.push("binary_as: the content is text (as_text)".into());
                }
                Some(Write::Content {
                    field,
                    as_text: self.as_text,
                    binary_as: self.binary_as.unwrap_or_default(),
                })
            }
            WriteName::Record => {
                for (key, set) in [
                    ("field", self.field.is_some()),
                    ("as_text", self.as_text),
                    ("binary_as", self.binary_as.is_some()),
                ] {
                    if set {
                        problems.push(format!("{key}: for write content"));
                    }
                }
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
                form.insert("json_lines".into(), json!(self.json_lines));
                form.insert("proto_files".into(), json!(self.proto_files));
                if self.format.is_none() {
                    problems.push("format: needed to write records".into());
                    None
                } else {
                    serde_json::from_value::<FormatForm>(Json::Object(form))
                        .map_err(|e| problems.push(format!("the format's settings: {e}")))
                        .ok()
                        .and_then(|f| f.build(dir).map_err(|e| problems.extend(e)).ok())
                        .map(|format| Write::Record { format })
                }
            }
        };
        match (self.mode, &write) {
            (Mode::Append, Some(Write::Record { format })) if !appends(format) => problems.push(
                "mode append: this format can't be appended to record by record (use json_lines, CSV, MessagePack or YAML, or mode batch)".into(),
            ),
            (Mode::Batch, Some(Write::Content { .. })) => {
                problems.push("mode batch: for write record".into())
            }
            _ => {}
        }
        if self.mode == Mode::Append && !self.location.capabilities().append {
            problems.push(format!(
                "mode append: a {} location can't append (objects are written whole: use per_event or batch)",
                self.location.type_name()
            ));
        }
        if self.mode != Mode::Append && self.separator.is_some() {
            problems.push("separator: for mode append".into());
        }
        if self.mode == Mode::Append && self.if_exists.is_some() {
            problems.push("if_exists: appending adds to a file that's there".into());
        }
        if self.mode != Mode::Batch {
            for (key, set) in [
                ("max_records", self.max_records.is_some()),
                ("max_bytes", self.max_bytes.is_some()),
                ("max_age", self.max_age.is_some()),
            ] {
                if set {
                    problems.push(format!("{key}: for mode batch"));
                }
            }
        }
        if self.mode != Mode::Append && self.max_open_files.is_some() {
            problems.push("max_open_files: for mode append".into());
        }
        let max_age = match parse_duration(self.max_age.as_deref().unwrap_or(DEFAULT_MAX_AGE)) {
            Ok(d) if d >= Duration::from_secs(1) => d,
            Ok(_) => {
                problems.push("max_age: at least 1s".into());
                Duration::from_secs(1)
            }
            Err(e) => {
                problems.push(format!("max_age: {e}"));
                Duration::from_secs(60)
            }
        };
        let roll = Roll {
            max_records: self.max_records.unwrap_or(DEFAULT_MAX_RECORDS),
            max_bytes: self.max_bytes.unwrap_or(DEFAULT_MAX_BYTES),
            max_age,
        };
        if roll.max_records == 0 || roll.max_bytes == 0 {
            problems.push("max_records and max_bytes: at least 1".into());
        }
        let max_open_files = match self.max_open_files {
            None => DEFAULT_MAX_OPEN_FILES,
            Some(n @ 1..=4096) => n as usize,
            Some(_) => {
                problems.push("max_open_files: 1 to 4096".into());
                1
            }
        };
        let tz = match self.timezone.as_deref() {
            None | Some("UTC") => TimeZone::UTC,
            Some(name) => TimeZone::get(name).unwrap_or_else(|e| {
                problems.push(format!("timezone {name:?}: {e}"));
                TimeZone::UTC
            }),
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
        let in_schema = schema("in_schema", &self.in_schema, &mut problems);
        match (path, write, problems.is_empty()) {
            (Some(path), Some(write), true) => Ok(Settings {
                location: self.location,
                location_credentials: self.location_credentials,
                location_ca: self.location_ca,
                reservations: self.reservations,
                path,
                mode: self.mode,
                write,
                separator: self.separator.unwrap_or_default().into_bytes(),
                if_exists: self.if_exists.unwrap_or_default(),
                roll,
                max_open_files,
                tz,
                record_schema,
                sample: self.sample,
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
    fn object_stores_write_whole_objects() {
        let s3 = json!({"type": "s3", "bucket": "b"});
        assert!(check(json!({"location": s3, "path": "{event_id}.bin"})).is_ok());
        let e = check(json!({"location": s3, "path": "x.log", "mode": "append"})).unwrap_err();
        assert!(e[0].contains("can't append"), "{e:?}");
        let e = check(json!({"location": {"type": "local"}, "location_ca": "ca.pem", "path": "x"}))
            .unwrap_err();
        assert_eq!(e, ["location_ca: for an object store"]);
    }

    #[test]
    fn defaults_and_problems() {
        let s =
            check(json!({"location": {"type": "local", "root": "out"}, "path": "{event_id}.bin"}))
                .unwrap();
        assert_eq!((s.mode, s.if_exists), (Mode::PerEvent, IfExists::Overwrite));
        assert!(
            matches!(&s.write, Write::Content { field, as_text: false, binary_as: BinaryAs::Bytes } if field == "content")
        );
        assert_eq!(s.roll.max_age, Duration::from_secs(60));

        let e = check(
            json!({"location": {"type": "local"}, "path": "../x", "mode": "batch",
                             "csv": {}, "separator": "\n", "field": "a.b", "max_open_files": 3}),
        )
        .unwrap_err();
        for wanted in [
            "path:",
            "csv: for write record",
            "mode batch: for write record",
            "separator: for mode append",
            "field:",
            "max_open_files: for mode append",
        ] {
            assert!(e.iter().any(|p| p.contains(wanted)), "{wanted}: {e:?}");
        }
        let e = check(
            json!({"location": {"type": "local"}, "path": "x", "as_text": true,
                             "binary_as": "blob"}),
        )
        .unwrap_err();
        assert_eq!(e, ["binary_as: the content is text (as_text)"]);
        let e = check(
            json!({"location": {"type": "local"}, "path": "x", "write": "record",
                             "format": "json", "binary_as": "bytes"}),
        )
        .unwrap_err();
        assert_eq!(e, ["binary_as: for write content"]);
        let e = check(json!({"location": {"type": "local"}, "path": "a.parquet", "mode": "append",
                             "write": "record", "format": "parquet", "if_exists": "unique", "max_age": "5m"}))
        .unwrap_err();
        for wanted in [
            "can't be appended",
            "if_exists: appending",
            "max_age: for mode batch",
        ] {
            assert!(e.iter().any(|p| p.contains(wanted)), "{wanted}: {e:?}");
        }
    }

    #[test]
    fn batches() {
        let s = check(
            json!({"location": {"type": "local"}, "path": "{time:%Y%m%d%H}.csv", "mode": "batch",
                             "write": "record", "format": "csv", "max_records": 5, "max_age": "10s",
                             "if_exists": "unique", "timezone": "Europe/Berlin"}),
        )
        .unwrap();
        assert_eq!(
            s.roll,
            Roll {
                max_records: 5,
                max_bytes: DEFAULT_MAX_BYTES,
                max_age: Duration::from_secs(10)
            }
        );
        assert_eq!(s.if_exists, IfExists::Unique);
        let e = check(json!({"location": {"type": "local"}, "path": "x", "mode": "batch",
                             "write": "record", "format": "json", "max_age": "0s", "max_records": 0}))
        .unwrap_err();
        assert!(e.iter().any(|p| p.contains("max_age: at least")), "{e:?}");
        assert!(
            e.iter().any(|p| p.contains("max_records and max_bytes")),
            "{e:?}"
        );
    }
}
