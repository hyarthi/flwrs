//! The node's settings: the launch args as the configurator gets them (JSON)
//! and as the plugin gets them (flags and files, turned back into the same
//! JSON by [`Args::form`]), checked once by [`Form::check`].

use crate::formats::avro::Avro;
use crate::formats::protobuf::Protobuf;
use crate::formats::{AvroOptions, Codec, ParquetOptions, ProtobufOptions, SheetOptions};
use crate::registry::{Registry, RegistryOptions};
use clap::Parser;
use flwrs_plugin::cli::{Bootstrap, read_json};
use flwrs_plugin::schema::payload::{FieldDefinition, SchemaDefinition};
use flwrs_plugin::schema::rules;
use flwrs_plugin_kit::binary::BinaryAs;
use flwrs_types::codec::{CsvOptions, Format, XmlOptions};
use flwrs_types::path::Path as DotPath;
use serde::Deserialize;
use serde_json::{Map, Value as Json, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The schema registry's password or token (a secret: never on the command
/// line).
pub const REGISTRY_SECRET_ENV: &str = "CODEC_REGISTRY_SECRET";

/// Records beyond this per event are an error unless `max_records` says
/// otherwise.
pub const DEFAULT_MAX_RECORDS: usize = 100_000;

/// flwrs transform plugin that decodes and encodes data formats (JSON, YAML,
/// MessagePack, CSV, XML, spreadsheets, Parquet, Avro, Protobuf)
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct Args {
    #[command(flatten)]
    pub bootstrap: Bootstrap,

    /// decode: a document in the input → typed records; encode: the reverse
    #[arg(long, default_value = "decode")]
    pub mode: String,
    /// json, yaml, msgpack, csv, xml, spreadsheet, parquet, avro or protobuf
    #[arg(long)]
    pub format: String,
    /// The field holding the document (decode) or the value to encode (`.`:
    /// the whole payload)
    #[arg(long)]
    pub input: Option<String>,
    /// The field the record (decode; `.`: the whole output) or the document
    /// (encode) goes to
    #[arg(long)]
    pub output: Option<String>,
    /// one: one output per event; split: one output per record
    #[arg(long, default_value = "one")]
    pub records: String,
    /// Dot path inside the decoded document to the record (or the list of
    /// records)
    #[arg(long)]
    pub records_path: Option<String>,
    /// The document is text (a STRING field), not bytes
    #[arg(long)]
    pub as_text: bool,
    /// bytes or blob: how the document field is declared (and, encoding,
    /// made)
    #[arg(long)]
    pub binary_as: Option<String>,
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
    /// JSON file: the schema registry (its password or token comes from
    /// CODEC_REGISTRY_SECRET)
    #[arg(long)]
    pub registry: Option<PathBuf>,
    /// PEM file: the registry's CA(s) (default: the bundled Mozilla roots)
    #[arg(long)]
    pub registry_ca: Option<PathBuf>,
    /// JSON file: the record's payload schema ({"fields": […]})
    #[arg(long)]
    pub record_schema: Option<PathBuf>,
    /// An uploaded sample document (read by the configurator only)
    #[arg(long)]
    pub sample: Option<PathBuf>,
    /// JSON file: a JSON Schema every record must pass
    #[arg(long)]
    pub validate: Option<PathBuf>,
    /// JSON file: input fields copied to every output ({"fields": […]})
    #[arg(long)]
    pub keep: Option<PathBuf>,
    /// nack, drop or emit
    #[arg(long, default_value = "nack")]
    pub on_error: String,
    /// The output field an error's message goes to (on_error emit)
    #[arg(long)]
    pub error_field: Option<String>,
    /// Most records one event may hold
    #[arg(long)]
    pub max_records: Option<u64>,
    /// JSON file: the node's payload schemas, {"in": …, "out": …} (configured)
    #[arg(long)]
    pub schemas: Option<PathBuf>,
}

impl Args {
    /// The settings as the launch args' JSON (files read), for [`Form`].
    pub fn form(&self) -> Result<Json, Vec<String>> {
        let mut problems = vec![];
        let mut out = Map::new();
        out.insert("mode".into(), json!(self.mode));
        out.insert("format".into(), json!(self.format));
        out.insert("records".into(), json!(self.records));
        out.insert("as_text".into(), json!(self.as_text));
        out.insert("on_error".into(), json!(self.on_error));
        for (key, value) in [
            ("input", &self.input),
            ("output", &self.output),
            ("records_path", &self.records_path),
            ("error_field", &self.error_field),
            ("binary_as", &self.binary_as),
        ] {
            if let Some(v) = value {
                out.insert(key.into(), json!(v));
            }
        }
        if let Some(n) = self.max_records {
            out.insert("max_records".into(), json!(n));
        }
        if !self.proto_files.is_empty() {
            out.insert("proto_files".into(), json!(self.proto_files));
        }
        if let Some(ca) = &self.registry_ca {
            out.insert("registry_ca".into(), json!(ca));
        }
        if let Ok(secret) = std::env::var(REGISTRY_SECRET_ENV) {
            out.insert("registry_secret".into(), json!(secret));
        }
        for (key, path) in [
            ("csv", &self.csv),
            ("xml", &self.xml),
            ("spreadsheet", &self.spreadsheet),
            ("parquet", &self.parquet),
            ("avro", &self.avro),
            ("protobuf", &self.protobuf),
            ("registry", &self.registry),
            ("record_schema", &self.record_schema),
            ("validate", &self.validate),
            ("keep", &self.keep),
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Decode,
    Encode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Records {
    #[default]
    One,
    Split,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OnError {
    /// The event is rejected (dead-lettered).
    #[default]
    Nack,
    /// The event (or the record) is acknowledged without an output.
    Drop,
    /// An output with the error's message in `error_field`.
    Emit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum FormatName {
    Json,
    Yaml,
    Msgpack,
    Csv,
    Xml,
    Spreadsheet,
    Parquet,
    Avro,
    Protobuf,
}

/// The launch args as JSON (the configured `schemas` may be missing: the
/// configurator is what sets them).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Form {
    #[serde(default)]
    mode: Mode,
    format: FormatName,
    input: Option<String>,
    output: Option<String>,
    #[serde(default)]
    records: Records,
    records_path: Option<String>,
    #[serde(default)]
    as_text: bool,
    binary_as: Option<BinaryAs>,
    #[serde(default)]
    csv: CsvOptions,
    #[serde(default)]
    xml: XmlOptions,
    #[serde(default)]
    spreadsheet: SheetOptions,
    #[serde(default)]
    parquet: ParquetOptions,
    #[serde(default)]
    avro: AvroOptions,
    #[serde(default)]
    protobuf: ProtobufOptions,
    #[serde(default)]
    proto_files: Vec<String>,
    registry: Option<RegistryOptions>,
    registry_secret: Option<String>,
    registry_ca: Option<String>,
    record_schema: Option<Json>,
    sample: Option<String>,
    validate: Option<Json>,
    keep: Option<Json>,
    #[serde(default)]
    on_error: OnError,
    error_field: Option<String>,
    max_records: Option<u64>,
    schemas: Option<Json>,
}

/// Where a value is: a top-level field, or the whole payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    Whole,
    Field(String),
}

impl Place {
    fn parse(text: &str) -> Place {
        if text == "." {
            Place::Whole
        } else {
            Place::Field(text.to_string())
        }
    }

    pub fn field(&self) -> Option<&str> {
        match self {
            Place::Whole => None,
            Place::Field(f) => Some(f),
        }
    }
}

/// Checked settings.
#[derive(Debug, Clone)]
pub struct Settings {
    pub mode: Mode,
    pub format: Codec,
    pub input: Place,
    pub output: Place,
    pub records: Records,
    pub records_path: Option<DotPath>,
    pub as_text: bool,
    /// How the document field (not `as_text`) is declared and made.
    pub binary_as: BinaryAs,
    /// The record's fields as declared (`record_schema`), if they are.
    pub record_fields: Option<Vec<FieldDefinition>>,
    pub sample: Option<String>,
    pub validate: Option<Json>,
    pub keep: Vec<FieldDefinition>,
    pub on_error: OnError,
    pub error_field: String,
    pub max_records: usize,
    /// The configured payload schemas, if set.
    pub schemas: Option<(SchemaDefinition, SchemaDefinition)>,
}

impl Settings {
    /// CSV gives a document's rows as a list: with `records: one` the
    /// decoded record (or encoded value) is an array of row objects.
    pub fn rows_as_list(&self) -> bool {
        self.format.has_rows() && self.records == Records::One
    }
}

fn schema_of(name: &str, json: &Json, problems: &mut Vec<String>) -> Option<SchemaDefinition> {
    match rules::parse_json(&json.to_string()) {
        Ok(s) => {
            let errors = rules::check_well_formed(&s);
            if errors.is_empty() {
                Some(s)
            } else {
                problems.push(format!("{name}: {}", errors.join("; ")));
                None
            }
        }
        Err(e) => {
            problems.push(format!("{name}: {e}"));
            None
        }
    }
}

impl Form {
    fn format_label(&self) -> &'static str {
        match self.format {
            FormatName::Json => "JSON",
            FormatName::Yaml => "YAML",
            FormatName::Msgpack => "MessagePack",
            FormatName::Csv => "CSV",
            FormatName::Xml => "XML",
            FormatName::Spreadsheet => "spreadsheet",
            FormatName::Parquet => "Parquet",
            FormatName::Avro => "Avro",
            FormatName::Protobuf => "Protobuf",
        }
    }

    pub fn parse(json: &Json) -> Result<Form, Vec<String>> {
        serde_json::from_value(json.clone()).map_err(|e| vec![format!("the settings: {e}")])
    }

    /// Every problem with the settings, or the settings; uploads relative
    /// to the working directory.
    pub fn check(self) -> Result<Settings, Vec<String>> {
        self.check_in(Path::new("."))
    }

    /// The schema registry, if the settings name one.
    fn registry(&self, dir: &Path, problems: &mut Vec<String>) -> Option<Arc<Registry>> {
        let options = self.registry.as_ref()?;
        if !matches!(self.format, FormatName::Avro | FormatName::Protobuf) {
            problems.push("registry: for the avro and protobuf formats".into());
            return None;
        }
        let ca = self
            .registry_ca
            .as_ref()
            .filter(|c| !c.is_empty())
            .map(|c| dir.join(c));
        let secret = self.registry_secret.clone().filter(|s| !s.is_empty());
        Registry::new(options, secret, ca)
            .map_err(|e| problems.push(e))
            .ok()
            .map(Arc::new)
    }

    /// [`Form::check`] with uploads in `dir`.
    pub fn check_in(self, dir: &Path) -> Result<Settings, Vec<String>> {
        let mut problems = vec![];
        let mode = self.mode;
        let registry = self.registry(dir, &mut problems);
        if !self.proto_files.is_empty() && self.format != FormatName::Protobuf {
            problems.push("proto_files: for the protobuf format".into());
        }
        let proto_files: Vec<PathBuf> = self.proto_files.iter().map(|f| dir.join(f)).collect();
        let format = match self.format {
            FormatName::Avro => match Avro::new(&self.avro, registry) {
                Ok(a) => Codec::Avro(Arc::new(a), self.avro.framing),
                Err(e) => {
                    problems.push(e);
                    Codec::Text(Format::Json)
                }
            },
            FormatName::Protobuf => match Protobuf::new(&self.protobuf, &proto_files, registry) {
                Ok(p) => Codec::Protobuf(Arc::new(p), self.protobuf.framing),
                Err(e) => {
                    problems.push(e);
                    Codec::Text(Format::Json)
                }
            },
            FormatName::Json => Codec::Text(Format::Json),
            FormatName::Yaml => Codec::Text(Format::Yaml),
            FormatName::Msgpack => Codec::Text(Format::Msgpack),
            FormatName::Csv => Codec::Text(Format::Csv(self.csv.clone())),
            FormatName::Xml => Codec::Text(Format::Xml(self.xml.clone())),
            FormatName::Spreadsheet => Codec::Sheet(self.spreadsheet.clone()),
            FormatName::Parquet => Codec::Parquet(self.parquet.clone()),
        };
        if let Codec::Parquet(o) = &format
            && o.row_group_rows == 0
        {
            problems.push("parquet.row_group_rows must be at least 1".into());
        }
        if let Codec::Text(Format::Csv(o)) = &format {
            for (what, c) in [("delimiter", o.delimiter), ("quote", o.quote)]
                .into_iter()
                .chain(o.comment.map(|c| ("comment", c)))
            {
                if !c.is_ascii() {
                    problems.push(format!("csv.{what} must be one ASCII character"));
                }
            }
        }
        let (default_in, default_out) = match mode {
            Mode::Decode => ("data", "."),
            Mode::Encode => (".", "data"),
        };
        let input = Place::parse(self.input.as_deref().unwrap_or(default_in));
        let output = Place::parse(self.output.as_deref().unwrap_or(default_out));
        for (name, place) in [("input", &input), ("output", &output)] {
            if place.field() == Some("") {
                problems.push(format!("{name} is empty (a field name, or `.`)"));
            }
        }
        match mode {
            Mode::Decode if input == Place::Whole => {
                problems.push("input: decoding reads the document from a field, not `.`".into())
            }
            Mode::Encode if output == Place::Whole => {
                problems.push("output: encoding writes the document to a field, not `.`".into())
            }
            _ => {}
        }
        if mode == Mode::Encode {
            if self.records == Records::Split {
                problems
                    .push("records: split is for decoding (one event makes one document)".into());
            }
            if self.records_path.is_some() {
                problems.push("records_path is for decoding".into());
            }
        }
        let binary_as = self.binary_as.unwrap_or_default();
        if self.as_text && binary_as == BinaryAs::Blob {
            problems.push(
                "as_text and binary_as blob: a text document is a STRING field (pick one)".into(),
            );
        }
        if self.as_text && format.is_binary() {
            problems.push(format!(
                "as_text: {} documents are binary",
                self.format_label()
            ));
        }
        let records_path = match self.records_path.as_deref() {
            None | Some("") | Some(".") => None,
            Some(p) => DotPath::parse(p)
                .map_err(|e| problems.push(format!("records_path: {e}")))
                .ok(),
        };
        let record_fields = self
            .record_schema
            .as_ref()
            .and_then(|j| schema_of("record_schema", j, &mut problems).map(|s| s.fields));
        let keep = self
            .keep
            .as_ref()
            .and_then(|j| schema_of("keep", j, &mut problems).map(|s| s.fields))
            .unwrap_or_default();
        let error_field = self.error_field.clone().unwrap_or_else(|| "error".into());
        if error_field.is_empty() {
            problems.push("error_field is empty".into());
        }
        if let Some(v) = &self.validate
            && let Err(e) = jsonschema::validator_for(v)
        {
            problems.push(format!("validate: not a valid JSON Schema: {e}"));
        }
        let max_records = match self.max_records {
            Some(0) => {
                problems.push("max_records must be at least 1".into());
                0
            }
            Some(n) => usize::try_from(n).unwrap_or(usize::MAX),
            None => DEFAULT_MAX_RECORDS,
        };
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
        if !problems.is_empty() {
            return Err(problems);
        }
        Ok(Settings {
            mode,
            format,
            input,
            output,
            records: self.records,
            records_path,
            as_text: self.as_text,
            binary_as,
            record_fields,
            sample: self.sample.filter(|s| !s.is_empty()),
            validate: self.validate,
            keep,
            on_error: self.on_error,
            error_field,
            max_records,
            schemas,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(j: Json) -> Result<Settings, Vec<String>> {
        Form::parse(&j)?.check()
    }

    #[test]
    fn defaults_follow_the_mode() {
        let s = check(json!({"format": "csv"})).unwrap();
        assert_eq!(
            (s.input.clone(), s.output.clone()),
            (Place::Field("data".into()), Place::Whole)
        );
        assert!(s.rows_as_list());
        let s = check(json!({"format": "yaml", "mode": "encode"})).unwrap();
        assert_eq!(
            (s.input, s.output),
            (Place::Whole, Place::Field("data".into()))
        );
    }

    #[test]
    fn every_problem_is_reported() {
        let e = check(json!({
            "format": "msgpack", "mode": "encode", "output": ".", "records": "split",
            "as_text": true, "max_records": 0, "validate": {"type": 7},
            "record_schema": {"fields": [{"key": "a"}]}
        }))
        .unwrap_err();
        assert_eq!(e.len(), 6, "{e:?}");
        assert!(check(json!({"format": "toml"})).is_err());
        assert!(check(json!({"format": "json", "extra": 1})).is_err());
        let e = check(json!({"format": "csv", "csv": {"delimiter": "§"}})).unwrap_err();
        assert_eq!(e, ["csv.delimiter must be one ASCII character"]);
    }
}
