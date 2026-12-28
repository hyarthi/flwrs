//! The configurator: the node's payload schemas (`schemas`) from its
//! settings. The record's fields come from `record_schema`, else from the
//! format's own schema (Avro, Protobuf, a schema registry's), else from an
//! uploaded `sample` (inferred), else from the `validate` JSON Schema; the
//! in and out schemas are built around them with the `keep` fields, the
//! document field and (`on_error: emit`) the error field.

use crate::engine::records_of;
use crate::settings::{Form, Mode, OnError, Place, Settings};
use flwrs_plugin::schema::payload::{
    FieldDefinition, SchemaDefinition, field_type::Enum as FieldType,
};
use flwrs_plugin_kit::configurator::schema_value;
use flwrs_types::codec::infer::infer_fields;
use flwrs_types::value::Value;
use serde_json::{Map, Value as Json, json};
use std::path::Path;

/// A configurator's answer: the configured values and warnings, or errors.
pub type Answer = Result<(Map<String, Json>, Vec<String>), Vec<String>>;

/// The configured values (`schemas`) and warnings for the launch args, with
/// uploads in `config_dir`.
pub fn configure(launch_args: &Json, config_dir: &Path) -> Answer {
    let settings = Form::parse(launch_args)?.check_in(config_dir)?;
    let mut warnings = vec![];
    let (input, output) = schemas(&settings, config_dir, &mut warnings)?;
    let mut values = Map::new();
    values.insert(
        "schemas".into(),
        json!({"in": schema_value(&input), "out": schema_value(&output)}),
    );
    Ok((values, warnings))
}

fn typed(key: &str, t: FieldType) -> FieldDefinition {
    FieldDefinition {
        key: key.into(),
        r#type: t as i32,
        ..Default::default()
    }
}

fn object(key: &str, fields: Vec<FieldDefinition>) -> FieldDefinition {
    FieldDefinition {
        object_fields: fields,
        ..typed(key, FieldType::Object)
    }
}

fn list_of(key: &str, element: FieldDefinition) -> FieldDefinition {
    FieldDefinition {
        nested_type_definition: Some(Box::new(FieldDefinition {
            key: String::new(),
            ..element
        })),
        ..typed(key, FieldType::Array)
    }
}

/// The node's in and out schemas.
pub fn schemas(
    settings: &Settings,
    config_dir: &Path,
    warnings: &mut Vec<String>,
) -> Result<(SchemaDefinition, SchemaDefinition), Vec<String>> {
    let record = record_fields(settings, config_dir, warnings)?;
    let mut problems = vec![];
    let keep = settings.keep.clone();
    let document_type = if settings.as_text {
        FieldType::String
    } else {
        settings.binary_as.field_type()
    };
    // The record as one field's value: an object, or a list of row objects.
    let record_as = |key: &str| {
        let row = object(key, record.clone());
        if settings.rows_as_list() {
            list_of(key, row)
        } else {
            row
        }
    };
    let (input, output) = match settings.mode {
        Mode::Decode => {
            let mut input = keep.clone();
            let name = settings.input.field().unwrap_or("data");
            add(
                &mut problems,
                &mut input,
                typed(name, document_type),
                "input",
            );
            let mut output = keep.clone();
            match &settings.output {
                Place::Whole if settings.rows_as_list() => problems.push(
                    "output: CSV gives its rows as a list (records: one); name an output field, or split records".into(),
                ),
                Place::Whole => {
                    for f in &record {
                        add(&mut problems, &mut output, f.clone(), "output");
                    }
                }
                Place::Field(f) => add(&mut problems, &mut output, record_as(f), "output"),
            }
            if settings.on_error == OnError::Emit {
                add(
                    &mut problems,
                    &mut output,
                    typed(&settings.error_field, FieldType::String),
                    "error_field",
                );
            }
            (input, output)
        }
        Mode::Encode => {
            let mut input = vec![];
            match &settings.input {
                Place::Whole => {
                    input.extend(record.clone());
                    for f in &keep {
                        add(&mut problems, &mut input, f.clone(), "keep");
                    }
                }
                Place::Field(f) => {
                    input.extend(keep.clone());
                    add(&mut problems, &mut input, record_as(f), "input");
                }
            }
            let mut output = keep.clone();
            let name = settings.output.field().unwrap_or("data");
            add(
                &mut problems,
                &mut output,
                typed(name, document_type),
                "output",
            );
            if settings.on_error == OnError::Emit {
                add(
                    &mut problems,
                    &mut output,
                    typed(&settings.error_field, FieldType::String),
                    "error_field",
                );
            }
            (input, output)
        }
    };
    if !problems.is_empty() {
        return Err(problems);
    }
    Ok((
        SchemaDefinition { fields: input },
        SchemaDefinition { fields: output },
    ))
}

/// Adds a field unless one with its key is there; the same key with another
/// type is a problem.
fn add(
    problems: &mut Vec<String>,
    fields: &mut Vec<FieldDefinition>,
    def: FieldDefinition,
    what: &str,
) {
    match fields.iter().find(|f| f.key == def.key) {
        Some(existing) if *existing == def => {}
        Some(_) => problems.push(format!(
            "{what}: the field {:?} is also a kept field or a record field, with another type",
            def.key
        )),
        None => fields.push(def),
    }
}

/// The record's fields: declared, inferred from the sample, or converted
/// from the JSON Schema.
fn record_fields(
    settings: &Settings,
    config_dir: &Path,
    warnings: &mut Vec<String>,
) -> Result<Vec<FieldDefinition>, Vec<String>> {
    if let Some(fields) = &settings.record_fields {
        if fields.is_empty() {
            return Err(vec!["record_schema has no fields".into()]);
        }
        return Ok(fields.clone());
    }
    // The format's own schema (Avro, Protobuf, the registry's).
    if let Some(fields) = settings.format.record_fields() {
        let fields = fields.map_err(|e| vec![e.message])?;
        if fields.is_empty() {
            return Err(vec![
                "the format's schema gives the record no fields".into(),
            ]);
        }
        return Ok(fields);
    }
    if let Some(name) = &settings.sample {
        let path = config_dir.join(name);
        let bytes = std::fs::read(&path).map_err(|e| vec![format!("sample {name}: {e}")])?;
        let samples: Vec<Value> = match settings.mode {
            Mode::Decode => records_of(settings, &bytes),
            // Encoding: the sample shows a value to encode, as the format writes it.
            Mode::Encode => settings.format.decode_all(&bytes),
        }
        .map_err(|e| vec![format!("sample {name}: {e}")])?
        .into_iter()
        // A list of rows (CSV, records: one): the rows are the samples.
        .flat_map(|v| match v {
            Value::Array(items) => items,
            other => vec![other],
        })
        .collect();
        let (fields, found) = infer_fields(&samples, settings.format.guesses_text());
        warnings.extend(found.iter().map(|w| format!("sample: {w}")));
        if fields.is_empty() {
            return Err(vec![format!(
                "sample {name}: no fields found in its records"
            )]);
        }
        return Ok(fields);
    }
    if let Some(schema) = &settings.validate {
        let def = flwrs_plugin_kit::schema::convert(schema, "", 0, &mut vec![]).map_err(|e| {
            e.into_iter()
                .map(|e| format!("validate: {e}"))
                .collect::<Vec<_>>()
        })?;
        if def.r#type() != FieldType::Object || def.object_fields.is_empty() {
            return Err(vec![
                "validate: the JSON Schema must describe an object with properties to type the record (or declare record_schema)".into(),
            ]);
        }
        return Ok(def.object_fields);
    }
    Err(vec![
        "the record's fields aren't known: declare record_schema, give the format's schema, upload a sample, or give a validate JSON Schema".into(),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(args: Json, files: &[(&str, &str)]) -> Result<(Json, Vec<String>), Vec<String>> {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in files {
            std::fs::write(dir.path().join(name), text).unwrap();
        }
        configure(&args, dir.path()).map(|(v, w)| (v["schemas"].clone(), w))
    }

    fn keys(schema: &Json) -> Vec<String> {
        schema["fields"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| {
                format!(
                    "{}:{}",
                    f["key"].as_str().unwrap(),
                    f["type"].as_str().unwrap()
                )
            })
            .collect()
    }

    #[test]
    fn csv_sample_split_into_rows() {
        let (s, w) = run(
            json!({"format": "csv", "records": "split", "sample": "s.csv",
                   "keep": {"fields": [{"key": "topic", "type": "STRING"}]}, "on_error": "emit"}),
            &[("s.csv", "id,temp,ok\n1,20.5,true\n2,21,false\n")],
        )
        .unwrap();
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(keys(&s["in"]), ["topic:STRING", "data:BYTES"]);
        assert_eq!(
            keys(&s["out"]),
            [
                "topic:STRING",
                "id:I64",
                "temp:F64",
                "ok:BOOL",
                "error:STRING"
            ]
        );
    }

    #[test]
    fn csv_rows_as_a_list_need_an_output_field() {
        let args =
            json!({"format": "csv", "record_schema": {"fields": [{"key": "a", "type": "I32"}]}});
        assert!(run(args.clone(), &[]).unwrap_err()[0].contains("name an output field"));
        let mut args = args;
        args["output"] = json!("rows");
        let (s, _) = run(args, &[]).unwrap();
        assert_eq!(keys(&s["out"]), ["rows:ARRAY"]);
        assert_eq!(
            s["out"]["fields"][0]["nestedTypeDefinition"]["type"],
            "OBJECT"
        );
    }

    #[test]
    fn encode_from_a_json_schema() {
        let (s, _) = run(
            json!({"format": "xml", "mode": "encode", "as_text": true,
                   "validate": {"type": "object", "properties": {"n": {"type": "integer"}, "name": {"type": "string"}}}}),
            &[],
        )
        .unwrap();
        assert_eq!(keys(&s["in"]), ["n:I64", "name:STRING"]);
        assert_eq!(keys(&s["out"]), ["data:STRING"]);
    }

    #[test]
    fn the_document_field_follows_binary_as() {
        let record = json!({"fields": [{"key": "n", "type": "I64"}]});
        let (s, _) = run(
            json!({"format": "json", "binary_as": "blob", "record_schema": record}),
            &[],
        )
        .unwrap();
        assert_eq!(keys(&s["in"]), ["data:BLOB_REF"]);
        assert_eq!(keys(&s["out"]), ["n:I64"]);
        let (s, _) = run(
            json!({"format": "parquet", "mode": "encode", "binary_as": "blob", "record_schema": record}),
            &[],
        )
        .unwrap();
        assert_eq!(keys(&s["out"]), ["data:BLOB_REF"]);
        let e = run(
            json!({"format": "json", "binary_as": "blob", "as_text": true, "record_schema": record}),
            &[],
        )
        .unwrap_err();
        assert_eq!(
            e,
            ["as_text and binary_as blob: a text document is a STRING field (pick one)"]
        );
    }

    #[test]
    fn clashes_and_missing_records_are_errors() {
        let e = run(json!({"format": "json"}), &[]).unwrap_err();
        assert!(e[0].contains("aren't known"), "{e:?}");
        let e = run(
            json!({"format": "json", "on_error": "emit",
                   "record_schema": {"fields": [{"key": "error", "type": "I32"}]}}),
            &[],
        )
        .unwrap_err();
        assert!(e[0].starts_with("error_field"), "{e:?}");
    }
}
