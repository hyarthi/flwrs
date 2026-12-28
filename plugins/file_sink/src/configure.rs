//! The configurator: the node's in schema (`in_schema`) from its settings.
//! Write content: the content field (BYTES, a BLOB_REF with `binary_as:
//! blob`, or STRING with `as_text`) and
//! the fields the path reads (STRING, top level). Write record: the
//! records' fields, from `record_schema`, else the format's own schema
//! (Avro, Protobuf), else an uploaded `sample` file; every field the path
//! reads must be among them. Also the pre-flight check: the root folder is
//! there and can be written.

use crate::settings::{Form, Settings, Write};
use flwrs_codec::stream;
use flwrs_plugin::schema::payload::{
    FieldDefinition, SchemaDefinition, field_type::Enum as FieldType,
};
use flwrs_plugin_kit::configurator::{Problem, schema_value};
use flwrs_plugin_kit::storage::LocationConfig;
use flwrs_plugin_kit::storage::args;
use flwrs_types::path::Segment;
use serde_json::{Map, Value as Json};
use std::path::Path;

/// A configurator's answer: the configured values and warnings, or errors.
pub type Answer = Result<(Map<String, Json>, Vec<String>), Vec<String>>;

/// How many records of a sample are looked at.
const SAMPLE_RECORDS: usize = 1000;

fn field(key: &str, t: FieldType, description: &str) -> FieldDefinition {
    FieldDefinition {
        key: key.into(),
        r#type: t as i32,
        description: description.into(),
        ..Default::default()
    }
}

/// The configured values (`in_schema`) and warnings for the launch args,
/// with uploads in `config_dir`.
pub fn configure(launch_args: &Json, config_dir: &Path) -> Answer {
    let settings = Form::parse(launch_args)?.check_in(config_dir)?;
    let mut warnings = vec![];
    let schema = in_schema(&settings, config_dir, &mut warnings)?;
    let mut values = Map::new();
    values.insert("in_schema".into(), schema_value(&schema));
    values.insert(
        "reservations".into(),
        serde_json::json!(args::reservations(&settings.location)),
    );
    Ok((values, warnings))
}

/// The node's in schema.
pub fn in_schema(
    settings: &Settings,
    config_dir: &Path,
    warnings: &mut Vec<String>,
) -> Result<SchemaDefinition, Vec<String>> {
    let mut problems = vec![];
    let schema = match &settings.write {
        Write::Content {
            field: name,
            as_text,
            binary_as,
        } => {
            if settings.sample.is_some() {
                problems.push("sample: for write record".into());
            }
            let mut fields = vec![if *as_text {
                field(name, FieldType::String, "The text written")
            } else {
                field(name, binary_as.field_type(), "The bytes written")
            }];
            for (path, _) in settings.path.fields() {
                match path.0.as_slice() {
                    [Segment::Key(key)] if key == name => {
                        problems.push(format!("path: {{{key}}} is the content written"))
                    }
                    [Segment::Key(key)] if !fields.iter().any(|f| &f.key == key) => {
                        fields.push(field(key, FieldType::String, "Part of the file's path"))
                    }
                    [Segment::Key(_)] => {}
                    _ => problems.push(format!(
                        "path: {{{path}}}: only top-level fields with write content"
                    )),
                }
            }
            SchemaDefinition { fields }
        }
        Write::Record { format } => {
            let fields = record_fields(settings, format, config_dir, warnings)?;
            let schema = SchemaDefinition { fields };
            for (path, _) in settings.path.fields() {
                if let Err(e) = path.resolve(&schema) {
                    problems.push(format!(
                        "path: {{{path}}} isn't a field of the records: {e}"
                    ));
                }
            }
            schema
        }
    };
    if problems.is_empty() {
        Ok(schema)
    } else {
        Err(problems)
    }
}

fn record_fields(
    settings: &Settings,
    format: &stream::FileFormat,
    config_dir: &Path,
    warnings: &mut Vec<String>,
) -> Result<Vec<FieldDefinition>, Vec<String>> {
    if let Some(schema) = &settings.record_schema {
        if schema.fields.is_empty() {
            return Err(vec!["record_schema has no fields".into()]);
        }
        return Ok(schema.fields.clone());
    }
    if let Some(fields) = format.codec.record_fields() {
        let fields = fields.map_err(|e| vec![e.message])?;
        if fields.is_empty() {
            return Err(vec![
                "the format's schema gives the records no fields".into(),
            ]);
        }
        return Ok(fields);
    }
    if let Some(name) = &settings.sample {
        let (fields, found) =
            stream::infer_fields(format, None, &config_dir.join(name), SAMPLE_RECORDS)
                .map_err(|e| vec![format!("sample {name}: {e}")])?;
        warnings.extend(found.into_iter().map(|w| format!("sample: {w}")));
        if fields.is_empty() {
            return Err(vec![format!(
                "sample {name}: no fields found in its records"
            )]);
        }
        return Ok(fields);
    }
    Err(vec![
        "the records' fields aren't known: declare record_schema, give the format's schema (Avro, Protobuf), or upload a sample".into(),
    ])
}

/// The pre-flight check: a local root that is absolute must be a folder
/// this machine can write in (a relative one is in the node's folder, made
/// at launch). A missing folder may yet appear (a mount): retryable. An
/// object store must answer a listing with the node's credentials
/// (uploads in `config_dir`).
pub fn preflight(launch_args: &Json, config_dir: &Path) -> (Vec<Problem>, Vec<String>) {
    let form = match Form::parse(launch_args) {
        Ok(f) => f,
        Err(e) => return (e.into_iter().map(Problem::permanent).collect(), vec![]),
    };
    let secrets = args::secrets(
        form.location_credentials
            .as_ref()
            .map(|n| config_dir.join(n))
            .as_deref(),
        form.location_ca
            .as_ref()
            .map(|n| config_dir.join(n))
            .as_deref(),
    );
    match secrets.map(|s| args::preflight(&form.location, &s)) {
        Err(e) => return (e.into_iter().map(Problem::permanent).collect(), vec![]),
        Ok(Some(problems)) => return (problems, vec![]),
        Ok(None) => {}
    }
    let mut problems = vec![];
    match &form.location {
        LocationConfig::Local { root, .. } if Path::new(root).is_absolute() => {
            match std::fs::metadata(root) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => problems.push(
                    Problem::retryable(format!("the folder {root} doesn't exist")),
                ),
                Err(e) => problems.push(Problem::permanent(format!("{root}: {e}"))),
                Ok(m) if !m.is_dir() => {
                    problems.push(Problem::permanent(format!("{root} isn't a folder")))
                }
                Ok(_) => {
                    // Written to and removed: the only check every OS answers alike.
                    let probe =
                        Path::new(root).join(format!(".flwrs-preflight-{}", std::process::id()));
                    match std::fs::write(&probe, b"") {
                        Ok(()) => {
                            let _ = std::fs::remove_file(&probe);
                        }
                        Err(e) => problems.push(Problem::permanent(format!(
                            "{root} can't be written in: {e}"
                        ))),
                    }
                }
            }
        }
        _ => {}
    }
    (problems, vec![])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
    fn in_schemas() {
        let dir = tempfile::tempdir().unwrap();
        let (v, _) = configure(
            &json!({"location": {"type": "local"}, "path": "{device}/{time:%Y}/{name|x}.txt", "as_text": true}),
            dir.path(),
        )
        .unwrap();
        assert_eq!(
            keys(&v["in_schema"]),
            ["content:STRING", "device:STRING", "name:STRING"]
        );
        let (v, _) = configure(
            &json!({"location": {"type": "local"}, "path": "{name}", "binary_as": "blob"}),
            dir.path(),
        )
        .unwrap();
        assert_eq!(keys(&v["in_schema"]), ["content:BLOB_REF", "name:STRING"]);
        let e = configure(
            &json!({"location": {"type": "local"}, "path": "{a.b}/{content}"}),
            dir.path(),
        )
        .unwrap_err();
        assert_eq!(e.len(), 2, "{e:?}");

        std::fs::write(dir.path().join("s.csv"), "id,temp\n1,20.5\n").unwrap();
        let (v, _) = configure(
            &json!({"location": {"type": "local"}, "path": "{id}.csv", "write": "record",
                    "format": "csv", "sample": "s.csv"}),
            dir.path(),
        )
        .unwrap();
        assert_eq!(keys(&v["in_schema"]), ["id:I64", "temp:F64"]);
        let e = configure(
            &json!({"location": {"type": "local"}, "path": "{device}.csv", "write": "record",
                    "format": "csv", "sample": "s.csv"}),
            dir.path(),
        )
        .unwrap_err();
        assert!(e[0].contains("isn't a field"), "{e:?}");
        let e = configure(
            &json!({"location": {"type": "local"}, "path": "x.json", "write": "record", "format": "json"}),
            dir.path(),
        )
        .unwrap_err();
        assert!(e[0].contains("aren't known"), "{e:?}");
    }

    #[test]
    fn preflight_checks_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_string_lossy().to_string();
        let (p, _) = preflight(
            &json!({"location": {"type": "local", "root": root}, "path": "x"}),
            Path::new("config"),
        );
        assert!(p.is_empty(), "{p:?}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        let (p, _) = preflight(
            &json!({"location": {"type": "local", "root": format!("{root}/missing")}, "path": "x"}),
            Path::new("config"),
        );
        assert!(p[0].retryable);
    }
}
