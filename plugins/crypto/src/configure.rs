//! The configurator: the input schema and the steps → the node's payload
//! schemas. Each step's input is checked against the payload as the steps
//! before it left it, and its output field is added (or retyped in place).

use crate::ops::{Compression, Encoding};
use crate::settings::{Action, Form, Input, OnError, Part, Settings, Step};
use flwrs_plugin::schema::payload::{
    FieldDefinition, SchemaDefinition, field_type::Enum as FieldType,
};
use flwrs_plugin_kit::binary::BinaryAs;
use flwrs_plugin_kit::configurator::schema_value;
use serde_json::{Map, Value as Json, json};

pub type Answer = Result<(Map<String, Json>, Vec<String>), Vec<String>>;

/// The configured fields' values (`schemas`) and warnings.
pub fn configure(launch_args: &Json) -> Answer {
    let settings = Form::parse(launch_args)?.check()?;
    let mut warnings = vec![];
    let output = out_schema(&settings, &mut warnings)?;
    let mut values = Map::new();
    values.insert(
        "schemas".into(),
        json!({"in": schema_value(&settings.in_schema), "out": schema_value(&output)}),
    );
    Ok((values, warnings))
}

/// The type a step writes: its bytes as `binary_as` says (BYTES, or a
/// BLOB_REF), text encodings as STRING.
pub fn output_type(step: &Step, binary_as: BinaryAs) -> FieldType {
    match (&step.action, step.encoding) {
        (Action::Verify { .. }, _) => FieldType::Bool,
        (Action::Hash { algorithm }, Encoding::Number) => match algorithm.number_bits() {
            Some(32) => FieldType::U32,
            _ => FieldType::U64,
        },
        // Reading ops: their input's encoding; their output is the bytes.
        (Action::Decrypt { .. } | Action::Decompress { .. } | Action::Decode, _) => {
            if step.as_text {
                FieldType::String
            } else {
                binary_as.field_type()
            }
        }
        (_, e) if e.is_text() => FieldType::String,
        _ => binary_as.field_type(),
    }
}

/// The media type of the bytes a step writes, for the blob holding them.
pub fn content_type(step: &Step) -> &'static str {
    match &step.action {
        Action::Compress { algorithm, .. } => match algorithm {
            Compression::Gzip => "application/gzip",
            Compression::Zlib => "application/zlib",
            Compression::Zstd => "application/zstd",
            Compression::Brotli => "application/x-brotli",
            Compression::Lz4 => "application/x-lz4",
            Compression::Snappy => "application/x-snappy",
            Compression::Deflate => "application/octet-stream",
        },
        Action::Decrypt { .. } | Action::Decompress { .. } | Action::Decode if step.as_text => {
            "text/plain; charset=utf-8"
        }
        _ => "application/octet-stream",
    }
}

pub fn out_schema(
    settings: &Settings,
    warnings: &mut Vec<String>,
) -> Result<SchemaDefinition, Vec<String>> {
    let mut problems = vec![];
    let mut current = settings.in_schema.clone();
    for (i, step) in settings.steps.iter().enumerate() {
        let label = step.label(i);
        let mut check = |input: &Input, what: &str, document: bool| {
            let Input::Path(path) = input else {
                return;
            };
            match path.resolve(&current) {
                Err(e) => problems.push(format!("{label}: {what}: {e}")),
                Ok(def) => {
                    let t = def.r#type();
                    if document
                        && !matches!(t, FieldType::Bytes | FieldType::String | FieldType::BlobRef)
                    {
                        problems.push(format!(
                            "{label}: {what}: {path} is a {}; {} reads BYTES, STRING or BLOB_REF",
                            t.as_str_name(),
                            step.op.name()
                        ));
                    }
                }
            }
        };
        for part in &step.input {
            if let Part::Value(input) = part {
                check(input, "input", step.op.reads_document());
            }
        }
        match &step.action {
            Action::Verify { signature, .. } => {
                check(&Input::Path(signature.clone()), "signature", true)
            }
            Action::Encrypt { aad, .. } | Action::Decrypt { aad, .. } => {
                for part in aad {
                    if let Part::Value(input) = part {
                        check(input, "aad", false);
                    }
                }
            }
            _ => {}
        }
        if let Some(output) = &step.output {
            set_field(&mut current, output, output_type(step, settings.binary_as));
        }
    }
    if settings.on_error == OnError::Emit {
        if current.fields.iter().any(|f| f.key == settings.error_field) {
            warnings.push(format!(
                "error_field {:?} is also a payload field: an error replaces it",
                settings.error_field
            ));
        }
        set_field(&mut current, &settings.error_field, FieldType::String);
    }
    if problems.is_empty() {
        Ok(current)
    } else {
        Err(problems)
    }
}

/// `key` typed `t`: in its place if the schema has it, else at the end.
fn set_field(schema: &mut SchemaDefinition, key: &str, t: FieldType) {
    let def = FieldDefinition {
        key: key.into(),
        r#type: t as i32,
        ..Default::default()
    };
    match schema.fields.iter_mut().find(|f| f.key == key) {
        Some(f) => *f = def,
        None => schema.fields.push(def),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn types(answer: &Map<String, Json>, side: &str) -> Vec<(String, String)> {
        answer["schemas"][side]["fields"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| {
                (
                    f["key"].as_str().unwrap().to_string(),
                    f["type"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }

    #[test]
    fn outputs_are_typed_step_by_step() {
        let (values, warnings) = configure(&json!({
            "in_schema": {"fields": [
                {"key": "body", "type": "BYTES"},
                {"key": "headers", "type": "MAP", "nested_type_definition": {"type": "STRING"}},
                {"key": "ts", "type": "I64"}
            ]},
            "steps": [
                {"op": "verify", "message": [{"text": "v0:"}, {"field": "ts"}, {"text": ":"}, {"field": "body"}],
                 "signature": "headers[\"x-slack-signature\"]", "prefix": "v0=", "on_invalid": "flag", "output": "ok"},
                {"op": "hash", "input": "body", "output": "crc", "algorithm": "crc32", "encoding": "number"},
                {"op": "hash", "input": ".", "output": "digest"},
                {"op": "compress", "input": "body", "algorithm": "zstd", "encoding": "base64"},
                {"op": "decompress", "input": "body", "output": "text", "algorithm": "zstd", "encoding": "base64", "as_text": true}
            ],
            "on_error": "emit"
        }))
        .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            types(&values, "out"),
            [
                ("body", "STRING"),
                ("headers", "MAP"),
                ("ts", "I64"),
                ("ok", "BOOL"),
                ("crc", "U32"),
                ("digest", "STRING"),
                ("text", "STRING"),
                ("error", "STRING")
            ]
            .map(|(a, b)| (a.to_string(), b.to_string()))
        );
        assert_eq!(types(&values, "in").len(), 3);
    }

    #[test]
    fn byte_outputs_follow_binary_as() {
        let (values, _) = configure(&json!({
            "steps": [
                {"op": "compress", "input": "data", "output": "packed", "algorithm": "zstd"},
                {"op": "hash", "input": "packed", "output": "sha", "encoding": "bytes"},
                {"op": "hash", "input": "packed", "output": "hex"},
                {"op": "decompress", "input": "packed", "output": "text", "algorithm": "zstd", "as_text": true},
                {"op": "decompress", "input": "packed", "output": "raw", "algorithm": "zstd"}
            ],
            "binary_as": "blob"
        }))
        .unwrap();
        assert_eq!(
            types(&values, "in"),
            [("data".to_string(), "BLOB_REF".to_string())]
        );
        assert_eq!(
            types(&values, "out"),
            [
                ("data", "BLOB_REF"),
                ("packed", "BLOB_REF"),
                ("sha", "BLOB_REF"),
                ("hex", "STRING"),
                ("text", "STRING"),
                ("raw", "BLOB_REF")
            ]
            .map(|(a, b)| (a.to_string(), b.to_string()))
        );
    }

    #[test]
    fn inputs_are_checked_against_the_payload_so_far() {
        let e = configure(&json!({
            "steps": [
                {"op": "hash", "input": "body"},
                {"op": "hash", "input": "data", "output": "n", "algorithm": "xxh64", "encoding": "number"},
                {"op": "decode", "input": "n"},
                {"op": "verify", "input": "data", "signature": "sig"}
            ]
        }))
        .unwrap_err();
        assert_eq!(
            e,
            [
                "steps[0] (hash): input: body: no field \"body\" in the schema",
                "steps[2] (decode): input: n is a U64; decode reads BYTES, STRING or BLOB_REF",
                "steps[3] (verify): signature: sig: no field \"sig\" in the schema",
            ]
        );
    }
}
