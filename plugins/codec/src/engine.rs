//! One event in, its outputs out: decoding a document into records shaped to
//! the node's out schema, or encoding a value into a document.

use crate::blobs::{BlobStore, NoStore};
use crate::formats::Failure;
use crate::settings::{Mode, OnError, Place, Records, Settings};
use flwrs_plugin::plugin::trace;
use flwrs_plugin::schema::payload::FieldDefinition;
use flwrs_plugin::schema::payload::field_type::Enum as FieldType;
use flwrs_plugin::schema::payload::{PluginPayload, SchemaDefinition};
use flwrs_plugin_kit::binary::{BinaryAs, BinaryError};
use flwrs_types::codec::{Shaping, shape::shape_payload};
use flwrs_types::value::Value;
use std::borrow::Cow;

/// What an event led to.
#[derive(Debug, Default)]
pub struct Outcome {
    pub outputs: Vec<PluginPayload>,
    /// Records (or the event) dropped by `on_error: drop`, with why.
    pub dropped: Vec<String>,
}

pub struct Engine {
    settings: Settings,
    output: SchemaDefinition,
    shaping: Shaping,
    validator: Option<jsonschema::Validator>,
    /// Encoding: a record's declared fields (spreadsheet and Parquet columns).
    record: Vec<FieldDefinition>,
    /// Where BLOB_REF documents are read and (`binary_as: blob`) made.
    blobs: Box<dyn BlobStore>,
}

/// A blob that couldn't be read or made: retried when the hub may manage
/// later, else for `on_error`.
fn blob_failure(e: BinaryError) -> Failure {
    Failure {
        message: e.message,
        retry: e.retryable,
    }
}

impl Engine {
    /// The engine for checked settings and the node's payload schemas.
    pub fn new(
        settings: Settings,
        input: &SchemaDefinition,
        output: SchemaDefinition,
    ) -> Result<Engine, String> {
        let record = match &settings.input {
            Place::Whole => input.fields.clone(),
            Place::Field(f) => match input.fields.iter().find(|d| d.key == *f) {
                Some(d) if d.r#type() == FieldType::Array => d
                    .nested_type_definition
                    .as_ref()
                    .map(|n| n.object_fields.clone())
                    .unwrap_or_default(),
                Some(d) => d.object_fields.clone(),
                None => vec![],
            },
        };
        let validator = match &settings.validate {
            Some(schema) => Some(
                jsonschema::validator_for(schema)
                    .map_err(|e| format!("validate: not a valid JSON Schema: {e}"))?,
            ),
            None => None,
        };
        let shaping = match settings.mode {
            Mode::Decode => settings.format.shaping(),
            Mode::Encode => Shaping::STRICT,
        };
        Ok(Engine {
            settings,
            output,
            shaping,
            validator,
            record,
            blobs: Box::new(NoStore),
        })
    }

    /// Where blob references are read and made (the plugin's: the hub's).
    pub fn set_blobs(&mut self, blobs: Box<dyn BlobStore>) {
        self.blobs = blobs;
    }

    /// An event's outputs, or (`on_error: nack`, or a failure worth a
    /// retry) why it's refused.
    pub fn process(&self, payload: &PluginPayload) -> Result<Outcome, Failure> {
        trace::span(match self.settings.mode {
            Mode::Decode => "decode",
            Mode::Encode => "encode",
        })
        .run_sync(|| self.convert(payload))
    }

    fn convert(&self, payload: &PluginPayload) -> Result<Outcome, Failure> {
        let input = Value::from_payload(payload);
        let Value::Object(fields) = input else {
            return Err("the payload isn't an object".into());
        };
        let kept: Vec<(String, Value)> = self
            .settings
            .keep
            .iter()
            .filter_map(|d| fields.iter().find(|(k, _)| *k == d.key).cloned())
            .collect();
        let results = match self.settings.mode {
            Mode::Decode => match self.decode(&fields) {
                Ok(records) => records
                    .into_iter()
                    .map(|record| self.decoded_output(&kept, record).map_err(Failure::from))
                    .collect(),
                Err(e) => vec![Err(e)],
            },
            Mode::Encode => vec![self.encode(&fields, &kept)],
        };
        let mut outcome = Outcome::default();
        for result in results {
            match result {
                Ok(payload) => outcome.outputs.push(payload),
                Err(e) if e.retry => return Err(e),
                Err(e) => match self.settings.on_error {
                    OnError::Nack => return Err(e),
                    OnError::Drop => outcome.dropped.push(e.message),
                    OnError::Emit => outcome.outputs.push(self.error_output(&kept, e.message)?),
                },
            }
        }
        Ok(outcome)
    }

    /// The document's records, as the format has them (not shaped yet).
    fn decode(&self, fields: &[(String, Value)]) -> Result<Vec<Value>, Failure> {
        let name = self.settings.input.field().unwrap_or_default();
        let document: Cow<[u8]> = match fields.iter().find(|(k, _)| k == name).map(|(_, v)| v) {
            Some(Value::Bytes(b)) => Cow::Borrowed(b),
            Some(Value::String(s)) => Cow::Borrowed(s.as_bytes()),
            Some(Value::Blob(r)) => Cow::Owned(self.blobs.read(r).map_err(blob_failure)?),
            Some(Value::Null) | None => {
                return Err(format!("the input field {name:?} is empty").into());
            }
            Some(other) => {
                return Err(format!(
                    "the input field {name:?} holds a {}, not a document",
                    other.type_name()
                )
                .into());
            }
        };
        records_of(&self.settings, &document)
    }

    fn decoded_output(
        &self,
        kept: &[(String, Value)],
        record: Value,
    ) -> Result<PluginPayload, String> {
        let mut out = kept.to_vec();
        match &self.settings.output {
            Place::Whole => match record {
                Value::Object(fields) => out.extend(fields),
                Value::Map(m) => out.extend(m),
                other => {
                    return Err(format!(
                        "the record is a {}, not an object with fields (name an output field, or split records)",
                        other.type_name()
                    ));
                }
            },
            Place::Field(f) => out.push((f.clone(), record)),
        }
        let shaped = shape_payload(Value::Object(out), &self.output, &self.shaping)?;
        if self.validator.is_some() {
            let Value::Object(fields) = &shaped else {
                unreachable!("shape_payload gives objects")
            };
            let record = match &self.settings.output {
                Place::Whole => Value::Object(
                    fields
                        .iter()
                        .filter(|(k, _)| !self.settings.keep.iter().any(|d| d.key == *k))
                        .cloned()
                        .collect(),
                ),
                Place::Field(f) => fields
                    .iter()
                    .find(|(k, _)| k == f)
                    .map(|(_, v)| v.clone())
                    .unwrap_or(Value::Null),
            };
            self.check(&record)?;
        }
        shaped.into_payload()
    }

    fn encode(
        &self,
        fields: &[(String, Value)],
        kept: &[(String, Value)],
    ) -> Result<PluginPayload, Failure> {
        let value = match &self.settings.input {
            Place::Whole => Value::Object(fields.to_vec()),
            Place::Field(f) => match fields.iter().find(|(k, _)| k == f) {
                Some((_, v)) if *v != Value::Null => v.clone(),
                _ => return Err(format!("the input field {f:?} is empty").into()),
            },
        };
        self.check(&value)?;
        let bytes = self.settings.format.encode(&value, &self.record)?;
        let document = if self.settings.as_text {
            Value::String(String::from_utf8(bytes).map_err(|_| "the document isn't UTF-8 text")?)
        } else if self.settings.binary_as == BinaryAs::Blob {
            let media = self.settings.format.media_type();
            Value::Blob(self.blobs.create(bytes, media).map_err(blob_failure)?)
        } else {
            Value::Bytes(bytes)
        };
        let mut out = kept.to_vec();
        out.push((
            self.settings.output.field().unwrap_or("data").to_string(),
            document,
        ));
        Ok(shape_payload(Value::Object(out), &self.output, &self.shaping)?.into_payload()?)
    }

    /// The validate step on a record (each row of a list of rows).
    fn check(&self, record: &Value) -> Result<(), String> {
        let Some(validator) = &self.validator else {
            return Ok(());
        };
        let items: Vec<&Value> = match record {
            Value::Array(items) if self.settings.rows_as_list() => items.iter().collect(),
            other => vec![other],
        };
        for (i, item) in items.iter().enumerate() {
            let json = flwrs_types::json::to_json(item)?;
            let errors: Vec<String> = validator
                .iter_errors(&json)
                .take(3)
                .map(|e| {
                    let at = e.instance_path().to_string();
                    if at.is_empty() {
                        e.to_string()
                    } else {
                        format!("{at}: {e}")
                    }
                })
                .collect();
            if !errors.is_empty() {
                let row = if items.len() > 1 || self.settings.rows_as_list() {
                    format!("row {}: ", i + 1)
                } else {
                    String::new()
                };
                return Err(format!("{row}invalid: {}", errors.join("; ")));
            }
        }
        Ok(())
    }

    fn error_output(
        &self,
        kept: &[(String, Value)],
        error: String,
    ) -> Result<PluginPayload, String> {
        let mut out = kept.to_vec();
        out.push((self.settings.error_field.clone(), Value::String(error)));
        shape_payload(Value::Object(out), &self.output, &Shaping::STRICT)?.into_payload()
    }
}

/// A document's records by the settings: `records_path` picks a part of it;
/// `split` makes a list (a CSV document's rows, a YAML or MessagePack
/// stream's documents, a top-level array's items) one record per item.
pub fn records_of(settings: &Settings, document: &[u8]) -> Result<Vec<Value>, Failure> {
    let format = &settings.format;
    let at_path = |value: Value| -> Result<Value, String> {
        match &settings.records_path {
            None => Ok(value),
            Some(path) => Ok(path.get(&value).cloned().unwrap_or(Value::Null)),
        }
    };
    let records = match settings.records {
        Records::One => vec![at_path(format.decode(document)?)?],
        Records::Split => {
            let items = if settings.records_path.is_some() || format.is_xml() {
                vec![at_path(format.decode(document)?)?]
            } else {
                format.decode_all(document)?
            };
            match <[Value; 1]>::try_from(items) {
                Ok([Value::Array(items)]) => items,
                Ok([Value::Packed(p)]) => p.to_values(),
                Ok([Value::Null]) => vec![],
                Ok([one]) => vec![one],
                Err(items) => items,
            }
        }
    };
    if records.len() > settings.max_records {
        return Err(format!(
            "the document holds {} records, more than max_records ({})",
            records.len(),
            settings.max_records
        )
        .into());
    }
    if settings.records == Records::One
        && let [Value::Array(rows)] = records.as_slice()
        && rows.len() > settings.max_records
    {
        return Err(format!(
            "the document holds {} rows, more than max_records ({})",
            rows.len(),
            settings.max_records
        )
        .into());
    }
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::configure;
    use crate::settings::Form;
    use serde_json::{Value as Json, json};

    /// The engine as the plugin would run it: settings configured first.
    fn engine(args: Json) -> Engine {
        let settings = Form::parse(&args).unwrap().check().unwrap();
        let (input, output) =
            configure::schemas(&settings, std::path::Path::new("."), &mut vec![]).unwrap();
        Engine::new(settings, &input, output).unwrap()
    }

    fn event(fields: Vec<(&str, Value)>) -> PluginPayload {
        Value::Object(
            fields
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
        )
        .into_payload()
        .unwrap()
    }

    fn plain(outcome: &Outcome) -> Vec<Json> {
        outcome
            .outputs
            .iter()
            .map(|p| flwrs_types::json::to_json(&Value::from_payload(p)).unwrap())
            .collect()
    }

    fn bytes(text: &str) -> Value {
        Value::Bytes(text.as_bytes().to_vec())
    }

    #[test]
    fn csv_rows_split_with_kept_fields_and_errors() {
        let e = engine(json!({
            "format": "csv", "records": "split", "on_error": "emit",
            "record_schema": {"fields": [{"key": "id", "type": "U32"}, {"key": "t", "type": "F64"}]},
            "keep": {"fields": [{"key": "topic", "type": "STRING"}]}
        }));
        let out = e
            .process(&event(vec![
                ("topic", Value::String("a/b".into())),
                ("data", bytes("id,t\n1,20.5\nx,3\n2,\n")),
            ]))
            .unwrap();
        assert_eq!(
            plain(&out),
            [
                json!({"topic": "a/b", "id": 1, "t": 20.5}),
                json!({"topic": "a/b", "error": "id: \"x\" isn't a number"}),
                json!({"topic": "a/b", "id": 2, "t": null}),
            ]
        );
        // A document that doesn't parse: one error output.
        let out = e
            .process(&event(vec![("data", bytes("id\n\"open"))]))
            .unwrap();
        assert_eq!(plain(&out).len(), 1);
        assert!(plain(&out)[0]["error"].is_string());
    }

    #[test]
    fn xml_items_become_a_list_even_when_single() {
        let e = engine(json!({
            "format": "xml", "as_text": true, "input": "body", "output": "feed",
            "record_schema": {"fields": [
                {"key": "@version", "type": "U32"},
                {"key": "item", "type": "ARRAY", "nestedTypeDefinition": {"type": "OBJECT", "objectFields": [
                    {"key": "@id", "type": "U64"}, {"key": "price", "type": "F64"}]}}
            ]}
        }));
        let out = e
            .process(&event(vec![(
                "body",
                Value::String(
                    "<feed version=\"2\"><item id=\"7\"><price>3.5</price></item></feed>".into(),
                ),
            )]))
            .unwrap();
        assert_eq!(
            plain(&out),
            [json!({"feed": {"@version": 2, "item": [{"@id": 7, "price": 3.5}]}})]
        );
    }

    #[test]
    fn yaml_streams_msgpack_and_records_path() {
        let e = engine(json!({
            "format": "yaml", "records": "split",
            "record_schema": {"fields": [{"key": "n", "type": "I32"}]}
        }));
        let out = e
            .process(&event(vec![("data", bytes("n: 1\n---\nn: '2'\n"))]))
            .unwrap();
        assert_eq!(plain(&out), [json!({"n": 1}), json!({"n": 2})]);

        let e = engine(json!({
            "format": "json", "records": "split", "records_path": "page.items",
            "record_schema": {"fields": [{"key": "n", "type": "I32"}]}
        }));
        let out = e
            .process(&event(vec![(
                "data",
                bytes(r#"{"page": {"items": [{"n": 1}, {"n": 2}, {"n": 3}]}}"#),
            )]))
            .unwrap();
        assert_eq!(plain(&out).len(), 3);

        let encode = engine(json!({
            "format": "msgpack", "mode": "encode",
            "record_schema": {"fields": [{"key": "n", "type": "I32"}, {"key": "s", "type": "STRING"}]}
        }));
        let doc = encode
            .process(&event(vec![
                ("n", Value::I32(5)),
                ("s", Value::String("x".into())),
            ]))
            .unwrap();
        let data = Value::from_payload(&doc.outputs[0]);
        let decode = engine(json!({
            "format": "msgpack",
            "record_schema": {"fields": [{"key": "n", "type": "I32"}, {"key": "s", "type": "STRING"}]}
        }));
        let Value::Object(fields) = data else {
            panic!()
        };
        let back = decode
            .process(&event(vec![("data", fields[0].1.clone())]))
            .unwrap();
        assert_eq!(plain(&back), [json!({"n": 5, "s": "x"})]);
    }

    #[test]
    fn validate_nack_drop_and_limits() {
        let args = json!({
            "format": "json",
            "validate": {"type": "object", "properties": {"n": {"type": "integer", "maximum": 10}}, "required": ["n"]}
        });
        let e = engine(args.clone());
        assert_eq!(
            plain(
                &e.process(&event(vec![("data", bytes(r#"{"n": 3}"#))]))
                    .unwrap()
            ),
            [json!({"n": 3})]
        );
        let err = e
            .process(&event(vec![("data", bytes(r#"{"n": 30}"#))]))
            .unwrap_err();
        assert!(err.message.starts_with("invalid: /n:"), "{err}");
        assert!(
            e.process(&event(vec![]))
                .unwrap_err()
                .message
                .contains("is empty")
        );

        let mut dropping = args.clone();
        dropping["on_error"] = json!("drop");
        let out = engine(dropping)
            .process(&event(vec![("data", bytes("{"))]))
            .unwrap();
        assert!(out.outputs.is_empty() && out.dropped.len() == 1);

        let e = engine(json!({
            "format": "csv", "records": "split", "max_records": 2,
            "record_schema": {"fields": [{"key": "a", "type": "STRING"}]}
        }));
        let err = e
            .process(&event(vec![("data", bytes("a\n1\n2\n3\n"))]))
            .unwrap_err();
        assert!(err.message.contains("more than max_records"), "{err}");
    }

    #[test]
    fn encodes_csv_rows_and_xml() {
        let e = engine(json!({
            "format": "csv", "mode": "encode", "input": "rows", "as_text": true,
            "record_schema": {"fields": [{"key": "a", "type": "I32"}, {"key": "b", "type": "STRING"}]}
        }));
        let rows = Value::Array(vec![
            Value::Object(vec![
                ("a".into(), Value::I32(1)),
                ("b".into(), Value::String("x,y".into())),
            ]),
            Value::Object(vec![("a".into(), Value::I32(2))]),
        ]);
        let out = e.process(&event(vec![("rows", rows)])).unwrap();
        assert_eq!(plain(&out), [json!({"data": "a,b\n1,\"x,y\"\n2,\n"})]);

        let e = engine(json!({
            "format": "xml", "mode": "encode", "as_text": true, "xml": {"root": "r", "declaration": false},
            "record_schema": {"fields": [{"key": "@id", "type": "I32"}, {"key": "name", "type": "STRING"}]}
        }));
        let out = e
            .process(&event(vec![
                ("@id", Value::I32(4)),
                ("name", Value::String("<n>".into())),
            ]))
            .unwrap();
        assert_eq!(
            plain(&out),
            [json!({"data": "<r id=\"4\"><name>&lt;n&gt;</name></r>"})]
        );
    }

    #[test]
    fn documents_as_blobs() {
        let record = json!({"fields": [{"key": "n", "type": "I64"}]});
        let store = crate::blobs::Memory::default();
        let mut encode = engine(
            json!({"format": "json", "mode": "encode", "binary_as": "blob",
                                       "record_schema": record}),
        );
        encode.set_blobs(Box::new(store.share()));
        let out = encode.process(&event(vec![("n", Value::I64(7))])).unwrap();
        let Value::Object(fields) = Value::from_payload(&out.outputs[0]) else {
            panic!()
        };
        let [(_, Value::Blob(doc))] = fields.as_slice() else {
            panic!("{fields:?}")
        };
        assert_eq!(
            store.get(&doc.id),
            (br#"{"n":7}"#.to_vec(), "application/json".into())
        );
        // Decoded from the blob, or from bytes where a blob is declared.
        let mut decode =
            engine(json!({"format": "json", "binary_as": "blob", "record_schema": record}));
        decode.set_blobs(Box::new(store.share()));
        for document in [Value::Blob(doc.clone()), bytes(r#"{"n": 7}"#)] {
            let out = decode.process(&event(vec![("data", document)])).unwrap();
            assert_eq!(plain(&out), [json!({"n": 7})]);
        }
        // A blob the hub can't read now is retried, whatever on_error says;
        // one it can't read at all goes by on_error.
        let mut dropping = engine(json!({"format": "json", "binary_as": "blob",
                                         "record_schema": record, "on_error": "drop"}));
        for retryable in [true, false] {
            dropping.set_blobs(Box::new(crate::blobs::Memory {
                fail: Some(BinaryError {
                    message: "blob: no".into(),
                    retryable,
                }),
                ..Default::default()
            }));
            let result = dropping.process(&event(vec![("data", Value::Blob(doc.clone()))]));
            match retryable {
                true => assert_eq!(result.unwrap_err(), Failure::retryable("blob: no")),
                false => assert_eq!(result.unwrap().dropped, ["blob: no"]),
            }
        }
    }
}

/// Spreadsheets and Parquet end to end: settings configured from a sample
/// file, events decoded and encoded.
#[cfg(all(test, feature = "spreadsheet", feature = "parquet"))]
mod row_formats {
    use super::*;
    use crate::configure;
    use crate::settings::Form;
    use serde_json::{Value as Json, json};

    fn configured(args: Json, files: &[(&str, Vec<u8>)]) -> (Engine, Json) {
        let dir = tempfile::tempdir().unwrap();
        for (name, bytes) in files {
            std::fs::write(dir.path().join(name), bytes).unwrap();
        }
        let (values, warnings) = configure::configure(&args, dir.path()).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let settings = Form::parse(&args).unwrap().check().unwrap();
        let (input, output) = configure::schemas(&settings, dir.path(), &mut vec![]).unwrap();
        (
            Engine::new(settings, &input, output).unwrap(),
            values["schemas"].clone(),
        )
    }

    fn event(fields: Vec<(&str, Value)>) -> PluginPayload {
        Value::Object(
            fields
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
        )
        .into_payload()
        .unwrap()
    }

    fn plain(outcome: &Outcome) -> Vec<Json> {
        outcome
            .outputs
            .iter()
            .map(|p| flwrs_types::json::to_json(&Value::from_payload(p)).unwrap())
            .collect()
    }

    fn document(outcome: &Outcome) -> Vec<u8> {
        match Value::from_payload(&outcome.outputs[0]) {
            Value::Object(f) => match &f[0].1 {
                Value::Bytes(b) => b.clone(),
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn rows_through_xlsx_and_parquet() {
        let record = json!({"fields": [
            {"key": "id", "type": "U32"}, {"key": "name", "type": "STRING"},
            {"key": "price", "type": "F64"}, {"key": "seen", "type": "DATETIME"}
        ]});
        let rows = Value::Array(vec![
            Value::Object(vec![
                ("id".into(), Value::U32(1)),
                ("name".into(), Value::String("Tea".into())),
                ("price".into(), Value::F64(3.5)),
                (
                    "seen".into(),
                    Value::DateTime(pbjson_types::Timestamp {
                        seconds: 1_765_000_000,
                        nanos: 0,
                    }),
                ),
            ]),
            Value::Object(vec![
                ("id".into(), Value::U32(2)),
                ("name".into(), Value::String("Cake".into())),
            ]),
        ]);
        let expected = [
            json!({"id": 1, "name": "Tea", "price": 3.5, "seen": "2025-12-06T05:46:40Z"}),
            json!({"id": 2, "name": "Cake", "price": null, "seen": null}),
        ];
        for format in ["spreadsheet", "parquet"] {
            let (encode, schemas) = configured(
                json!({"format": format, "mode": "encode", "input": "rows", "record_schema": record}),
                &[],
            );
            assert_eq!(schemas["in"]["fields"][0]["type"], "ARRAY", "{format}");
            let file = document(
                &encode
                    .process(&event(vec![("rows", rows.clone())]))
                    .unwrap(),
            );

            // The written file as a sample: the decoder's fields are inferred.
            let (decode, schemas) = configured(
                json!({"format": format, "records": "split", "sample": "s.bin"}),
                &[("s.bin", file.clone())],
            );
            let types: Vec<&str> = schemas["out"]["fields"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| f["type"].as_str().unwrap())
                .collect();
            assert_eq!(types, ["I64", "STRING", "F64", "DATETIME"], "{format}");
            let out = decode
                .process(&event(vec![("data", Value::Bytes(file.clone()))]))
                .unwrap();
            assert_eq!(plain(&out), expected, "{format}");

            // And into declared types.
            let (decode, _) = configured(
                json!({"format": format, "output": "rows", "record_schema": record}),
                &[],
            );
            let out = decode
                .process(&event(vec![("data", Value::Bytes(file))]))
                .unwrap();
            assert_eq!(plain(&out), [json!({"rows": expected})], "{format}");
        }
    }

    #[test]
    fn binary_formats_refuse_text() {
        for format in ["spreadsheet", "parquet"] {
            let e = Form::parse(&json!({"format": format, "as_text": true}))
                .unwrap()
                .check()
                .unwrap_err();
            assert!(e[0].contains("binary"), "{e:?}");
        }
        let e = Form::parse(&json!({"format": "parquet", "parquet": {"row_group_rows": 0}}))
            .unwrap()
            .check()
            .unwrap_err();
        assert_eq!(e, ["parquet.row_group_rows must be at least 1"]);
    }
}
