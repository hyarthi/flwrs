//! The optional `codec` setting: events' `value` records encoded by the
//! codec plugin's formats (JSON, YAML, MessagePack, CSV, XML, Avro,
//! Protobuf, with a schema registry's framings) into the record's value.
//! The setting is the codec's own, less what this plugin fills in: the
//! codec encodes `value` into `value`, and keeps the event's other fields.

use flwrs_codec::settings::{Form, Settings};
use flwrs_plugin::schema::payload::{FieldDefinition, SchemaDefinition};
use flwrs_plugin_kit::configurator::schema_value;
use serde_json::{Map, Value as Json, json};
use std::path::Path;

/// The codec's settings this plugin fills in itself (or that don't apply
/// to one record).
const FILLED: &[&str] = &[
    "binary_as",
    "mode",
    "input",
    "output",
    "keep",
    "schemas",
    "records",
    "as_text",
    "sample",
    "proto_files",
    "registry_secret",
    "registry_ca",
    "max_records",
];

/// The formats a record's value may have.
pub const FORMATS: &[&str] = &["json", "yaml", "msgpack", "csv", "xml", "avro", "protobuf"];

/// The uploads and secrets the codec reads, top-level launch args.
#[derive(Debug, Default, Clone)]
pub struct CodecFiles {
    pub sample: Option<String>,
    pub proto_files: Vec<String>,
    pub registry_secret: Option<String>,
    pub registry_ca: Option<String>,
}

/// The codec's checked settings for encoding an event's `value` into
/// `value`, the event's other fields (`kept`) copied; uploads in `dir`.
pub fn encode_settings(
    codec: &Json,
    files: &CodecFiles,
    kept: &[FieldDefinition],
    dir: &Path,
) -> Result<Settings, Vec<String>> {
    let Json::Object(given) = codec else {
        return Err(vec!["codec: an object (its format and options)".into()]);
    };
    let mut problems = vec![];
    for key in FILLED {
        if given.contains_key(*key) {
            problems.push(format!(
                "codec.{key}: set by the plugin (the value field is encoded)"
            ));
        }
    }
    if let Some(format) = given.get("format").and_then(Json::as_str)
        && !FORMATS.contains(&format)
    {
        problems.push(format!(
            "codec.format: one of {}, not {format:?}",
            FORMATS.join(", ")
        ));
    }
    if given.get("on_error").and_then(Json::as_str) == Some("emit") {
        problems.push("codec.on_error: nack or drop (a sink has no output for the error)".into());
    }
    if !problems.is_empty() {
        return Err(problems);
    }
    let mut form: Map<String, Json> = given.clone();
    form.insert("mode".into(), json!("encode"));
    form.insert("input".into(), json!("value"));
    form.insert("output".into(), json!("value"));
    form.insert(
        "keep".into(),
        schema_value(&SchemaDefinition {
            fields: kept.to_vec(),
        }),
    );
    if let Some(s) = &files.sample {
        form.insert("sample".into(), json!(s));
    }
    if !files.proto_files.is_empty() {
        form.insert("proto_files".into(), json!(files.proto_files));
    }
    if let Some(s) = &files.registry_secret {
        form.insert("registry_secret".into(), json!(s));
    }
    if let Some(s) = &files.registry_ca {
        form.insert("registry_ca".into(), json!(s));
    }
    let settings = Form::parse(&Json::Object(form))
        .map_err(prefixed)?
        .check_in(dir)
        .map_err(prefixed)?;
    Ok(settings)
}

fn prefixed(problems: Vec<String>) -> Vec<String> {
    problems
        .into_iter()
        .map(|p| format!("codec: {p}"))
        .collect()
}

/// The in and out schemas of the codec: the kept fields with `value` as the
/// record (in), and with `value` as the encoded bytes (out).
pub fn schemas(
    settings: &Settings,
    dir: &Path,
    warnings: &mut Vec<String>,
) -> Result<(SchemaDefinition, SchemaDefinition), Vec<String>> {
    flwrs_codec::configure::schemas(settings, dir, warnings).map_err(prefixed)
}
