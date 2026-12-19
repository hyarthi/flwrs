//! The configurator: the node's out schema (`out_schema`) from its
//! settings. For records, their fields come from `record_schema`, else from
//! the format's own schema (Avro), else from an uploaded `sample` file
//! (inferred from its first records). Also the pre-flight check: the root
//! folder is there and can be read.

use crate::schema::out_schema;
use crate::settings::{Form, Read, Settings};
use flwrs_codec::stream;
use flwrs_plugin::schema::payload::FieldDefinition;
use flwrs_plugin_kit::configurator::{Problem, schema_value};
use flwrs_plugin_kit::storage::LocationConfig;
use flwrs_plugin_kit::storage::args;
use serde_json::{Map, Value as Json};
use std::path::Path;

/// A configurator's answer: the configured values and warnings, or errors.
pub type Answer = Result<(Map<String, Json>, Vec<String>), Vec<String>>;

/// How many records of a sample are looked at.
const SAMPLE_RECORDS: usize = 1000;

/// The configured values (`out_schema`) and warnings for the launch args,
/// with uploads in `config_dir`.
pub fn configure(launch_args: &Json, config_dir: &Path) -> Answer {
    let settings = Form::parse(launch_args)?.check_in(config_dir)?;
    let mut warnings = vec![];
    let record = record_fields(&settings, config_dir, &mut warnings)?;
    let mut values = Map::new();
    values.insert(
        "out_schema".into(),
        schema_value(&out_schema(&settings, record)),
    );
    values.insert(
        "reservations".into(),
        serde_json::json!(args::reservations(&settings.location)),
    );
    Ok((values, warnings))
}

/// The records' fields (read records), else `None`.
pub fn record_fields(
    settings: &Settings,
    config_dir: &Path,
    warnings: &mut Vec<String>,
) -> Result<Option<Vec<FieldDefinition>>, Vec<String>> {
    let Read::Records { format, path, .. } = &settings.read else {
        if settings.sample.is_some() {
            return Err(vec!["sample: for read records".into()]);
        }
        return Ok(None);
    };
    if let Some(schema) = &settings.record_schema {
        if schema.fields.is_empty() {
            return Err(vec!["record_schema has no fields".into()]);
        }
        return Ok(Some(schema.fields.clone()));
    }
    if let Some(fields) = format.codec.record_fields() {
        let fields = fields.map_err(|e| vec![e.message])?;
        if fields.is_empty() {
            return Err(vec![
                "the format's schema gives the records no fields".into(),
            ]);
        }
        return Ok(Some(fields));
    }
    if let Some(name) = &settings.sample {
        let (fields, found) = stream::infer_fields(
            format,
            path.as_ref(),
            &config_dir.join(name),
            SAMPLE_RECORDS,
        )
        .map_err(|e| vec![format!("sample {name}: {e}")])?;
        warnings.extend(found.into_iter().map(|w| format!("sample: {w}")));
        if fields.is_empty() {
            return Err(vec![format!(
                "sample {name}: no fields found in its records"
            )]);
        }
        return Ok(Some(fields));
    }
    Err(vec![
        "the records' fields aren't known: declare record_schema, give the format's schema (Avro), or upload a sample".into(),
    ])
}

/// The pre-flight check: a local root that is absolute must be a folder
/// this machine can read (a relative one is in the node's folder, made at
/// launch). A missing folder may yet appear (a mount): retryable. An
/// object store must answer a listing with the node's credentials
/// (uploads in `config_dir`).
pub fn preflight(launch_args: &Json, config_dir: &Path) -> (Vec<Problem>, Vec<String>) {
    let (mut problems, warnings) = location_preflight(launch_args, config_dir);
    // Where the progress is kept: a database answers, its schema is there
    // or may be made.
    problems.extend(flwrs_plugin_kit::state::node::preflight_args(launch_args));
    (problems, warnings)
}

fn location_preflight(launch_args: &Json, config_dir: &Path) -> (Vec<Problem>, Vec<String>) {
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
                    if let Err(e) = std::fs::read_dir(root) {
                        problems.push(Problem::permanent(format!("{root} can't be read: {e}")));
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
    fn out_schemas() {
        let dir = tempfile::tempdir().unwrap();
        let (v, _) = configure(
            &json!({"location": {"type": "local"}, "read": "lines", "on_error": "emit"}),
            dir.path(),
        )
        .unwrap();
        let k = keys(&v["out_schema"]);
        assert_eq!(&k[..2], ["event_type:STRING", "path:STRING"]);
        assert!(k.ends_with(&[
            "line:STRING".into(),
            "line_number:U64".into(),
            "error:STRING".into()
        ]));

        std::fs::write(dir.path().join("s.csv"), "id,temp\n1,20.5\n2,21\n").unwrap();
        let (v, w) = configure(
            &json!({"location": {"type": "local"}, "read": "records", "format": "csv", "sample": "s.csv"}),
            dir.path(),
        )
        .unwrap();
        assert!(w.is_empty(), "{w:?}");
        let record = v["out_schema"]["fields"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["key"] == "record")
            .unwrap();
        assert_eq!(
            keys(
                record
                    .get("objectFields")
                    .map(|f| json!({"fields": f}))
                    .as_ref()
                    .unwrap()
            ),
            ["id:I64", "temp:F64"]
        );
        let e = configure(
            &json!({"location": {"type": "local"}, "read": "records", "format": "json"}),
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
            &json!({"location": {"type": "local", "root": root}}),
            Path::new("config"),
        );
        assert!(p.is_empty(), "{p:?}");
        let (p, _) = preflight(
            &json!({"location": {"type": "local", "root": format!("{root}/missing")}}),
            Path::new("config"),
        );
        assert!(p[0].retryable);
        let (p, _) = preflight(
            &json!({"location": {"type": "local", "root": "relative"}}),
            Path::new("config"),
        );
        assert!(p.is_empty());
    }
}
