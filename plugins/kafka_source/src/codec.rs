//! The optional `codec` setting: records' values decoded by the codec
//! plugin's formats (JSON, YAML, MessagePack, CSV, XML, Avro, Protobuf, with
//! a schema registry's framings) into the event's `value` field. The
//! setting is the codec's own, less what this plugin fills in: the codec
//! decodes `value` into `value`, and keeps the record's other fields.

use flwrs_codec::settings::{Form, OnError, Settings};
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

/// The codec's checked settings for decoding a record's value into
/// `value`, the record's other fields (`kept`) copied; uploads in `dir`.
pub fn decode_settings(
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
                "codec.{key}: set by the plugin (the value is decoded into the value field)"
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
    if given.get("on_error").and_then(Json::as_str) == Some("nack") {
        problems.push(
            "codec.on_error: drop or emit (a record that doesn't decode can't be refused)".into(),
        );
    }
    if !problems.is_empty() {
        return Err(problems);
    }
    let mut form: Map<String, Json> = given.clone();
    form.insert("mode".into(), json!("decode"));
    form.insert("input".into(), json!("value"));
    form.insert("output".into(), json!("value"));
    form.entry("on_error").or_insert(json!("drop"));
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
    debug_assert_ne!(settings.on_error, OnError::Nack);
    Ok(settings)
}

fn prefixed(problems: Vec<String>) -> Vec<String> {
    problems
        .into_iter()
        .map(|p| format!("codec: {p}"))
        .collect()
}

/// The out schema with the codec: the kept fields, `value` as the decoded
/// record, and (`on_error: emit`) the error field.
pub fn out_schema(
    settings: &Settings,
    dir: &Path,
    warnings: &mut Vec<String>,
) -> Result<SchemaDefinition, Vec<String>> {
    flwrs_codec::configure::schemas(settings, dir, warnings)
        .map(|(_, out)| out)
        .map_err(prefixed)
}
