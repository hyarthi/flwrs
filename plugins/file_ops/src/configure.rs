//! The configurator: the node's payload schemas and its reserved location.
//! In: `in_schema`. Out: the same plus each step's output field (an output
//! may replace an input field), plus `error_field` with `on_error: emit`.
//! The pre-flight check: an absolute local root is a folder, an object store
//! answers.

use crate::settings::{Form, OnError, Settings, StepOp};
use flwrs_plugin::schema::payload::{
    FieldDefinition, SchemaDefinition, field_type::Enum as FieldType,
};
use flwrs_plugin_kit::binary::BinaryAs;
use flwrs_plugin_kit::configurator::{Problem, schema_value};
use flwrs_plugin_kit::storage::LocationConfig;
use flwrs_plugin_kit::storage::args;
use serde_json::{Map, Value as Json, json};
use std::path::Path;

pub type Answer = Result<(Map<String, Json>, Vec<String>), Vec<String>>;

pub fn field(key: &str, t: FieldType) -> FieldDefinition {
    FieldDefinition {
        key: key.into(),
        r#type: t as i32,
        ..Default::default()
    }
}

/// The configured fields' values (`schemas`, `reservations`) and warnings.
pub fn configure(launch_args: &Json) -> Answer {
    let settings = Form::parse(launch_args)?.check()?;
    let (input, output) = schemas(&settings)?;
    let mut values = Map::new();
    values.insert(
        "schemas".into(),
        json!({"in": schema_value(&input), "out": schema_value(&output)}),
    );
    values.insert(
        "reservations".into(),
        json!(args::reservations(&settings.location)),
    );
    Ok((values, vec![]))
}

/// What `stat` gives, and each item of `list`.
pub fn entry_fields() -> Vec<FieldDefinition> {
    vec![
        field("path", FieldType::String),
        field("name", FieldType::String),
        field("size", FieldType::U64),
        field("modify_time", FieldType::Datetime),
        field("etag", FieldType::String),
    ]
}

/// A step's output field (a read's contents as `binary_as` says).
pub fn output_field(op: &StepOp, key: &str, binary_as: BinaryAs) -> FieldDefinition {
    match op {
        StepOp::Read { as_text: true, .. } => field(key, FieldType::String),
        StepOp::Read { .. } => field(key, binary_as.field_type()),
        StepOp::Stat => FieldDefinition {
            object_fields: entry_fields(),
            ..field(key, FieldType::Object)
        },
        StepOp::List { .. } => FieldDefinition {
            nested_type_definition: Some(Box::new(FieldDefinition {
                object_fields: entry_fields(),
                ..field("item", FieldType::Object)
            })),
            ..field(key, FieldType::Array)
        },
        StepOp::Write { .. } | StepOp::Copy { .. } | StepOp::Move { .. } => {
            field(key, FieldType::String)
        }
        StepOp::Delete => field(key, FieldType::Bool),
    }
}

pub fn schemas(settings: &Settings) -> Result<(SchemaDefinition, SchemaDefinition), Vec<String>> {
    let input = settings.in_schema.clone();
    let mut problems = vec![];
    let mut output = input.clone();
    let mut outputs: Vec<&str> = vec![];
    for (i, step) in settings.steps.iter().enumerate() {
        let at = format!("steps[{i}]");
        for (name, template) in step.templates() {
            for (path, _) in template.fields() {
                match path.resolve(&input) {
                    Ok(def)
                        if matches!(
                            def.r#type(),
                            FieldType::Object
                                | FieldType::Array
                                | FieldType::Map
                                | FieldType::Bytes
                                | FieldType::BlobRef
                        ) =>
                    {
                        problems.push(format!(
                            "{at}.{name}: {path} is a {:?}, not text or a number",
                            def.r#type()
                        ))
                    }
                    Ok(_) => {}
                    Err(e) => problems.push(format!("{at}.{name}: {path}: {e}")),
                }
            }
        }
        if let StepOp::Write { from, .. } = &step.op {
            match from.resolve(&input) {
                Ok(def)
                    if matches!(
                        def.r#type(),
                        FieldType::Bytes | FieldType::String | FieldType::BlobRef
                    ) => {}
                Ok(def) => problems.push(format!(
                    "{at}.from: {from} is a {:?}, not BYTES, STRING or BLOB_REF",
                    def.r#type()
                )),
                Err(e) => problems.push(format!("{at}.from: {from}: {e}")),
            }
        }
        if let Some(name) = &step.output {
            if outputs.contains(&name.as_str()) {
                problems.push(format!(
                    "{at}.output: {name:?} is another step's output too"
                ));
            }
            outputs.push(name);
            let def = output_field(&step.op, name, settings.binary_as);
            match output.fields.iter_mut().find(|f| &f.key == name) {
                Some(f) => *f = def,
                None => output.fields.push(def),
            }
        }
    }
    if settings.on_error == OnError::Emit {
        let name = settings.error_field.as_str();
        if outputs.contains(&name) || input.fields.iter().any(|f| f.key == name) {
            problems.push(format!("error_field: {name:?} is already a field"));
        }
        output.fields.push(field(name, FieldType::String));
    }
    if problems.is_empty() {
        Ok((input, output))
    } else {
        Err(problems)
    }
}

/// The pre-flight check: an object store is opened with its secrets and
/// listed (the kit's check); an absolute local root must be a folder (a
/// missing one may be a mount not there yet: retryable).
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
    if let LocationConfig::Local { root, .. } = &form.location
        && Path::new(root).is_absolute()
    {
        match std::fs::metadata(root) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => problems.push(
                Problem::retryable(format!("the folder {root} doesn't exist")),
            ),
            Err(e) => problems.push(Problem::permanent(format!("{root}: {e}"))),
            Ok(m) if !m.is_dir() => {
                problems.push(Problem::permanent(format!("{root} isn't a folder")))
            }
            Ok(_) => {}
        }
    }
    (problems, vec![])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args() -> Json {
        json!({
            "location": {"type": "local", "root": "files"},
            "in_schema": {"fields": [
                {"key": "name", "type": "STRING"},
                {"key": "data", "type": "BYTES"},
                {"key": "meta", "type": "OBJECT", "object_fields": [{"key": "day", "type": "STRING"}]}
            ]},
            "steps": [
                {"op": "write", "path": "in/{meta.day}/{name}", "from": "data", "output": "written"},
                {"op": "stat", "path": "in/{meta.day}/{name}", "output": "info"},
                {"op": "list", "path": "in/{meta.day}", "output": "files"},
                {"op": "read", "path": "in/{meta.day}/{name}", "output": "data", "as_text": true},
                {"op": "move", "path": "in/{meta.day}/{name}", "to": "done/{name}"},
                {"op": "delete", "path": "done/{name}", "output": "deleted"}
            ],
            "on_error": "emit"
        })
    }

    #[test]
    fn out_schema() {
        let (values, _) = configure(&args()).unwrap();
        let out: Vec<(String, String)> = values["schemas"]["out"]["fields"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| {
                (
                    f["key"].as_str().unwrap().into(),
                    f["type"].as_str().unwrap().into(),
                )
            })
            .collect();
        let want = [
            ("name", "STRING"),
            ("data", "STRING"),
            ("meta", "OBJECT"),
            ("written", "STRING"),
            ("info", "OBJECT"),
            ("files", "ARRAY"),
            ("deleted", "BOOL"),
            ("file_error", "STRING"),
        ];
        assert_eq!(out, want.map(|(a, b)| (a.to_string(), b.to_string())));
        assert_eq!(values["reservations"], json!([]));
    }

    #[test]
    fn reads_as_blobs() {
        let mut a = args();
        a["binary_as"] = json!("blob");
        a["in_schema"]["fields"][1]["type"] = json!("BLOB_REF");
        a["steps"] = json!([
            {"op": "write", "path": "{name}", "from": "data"},
            {"op": "read", "path": "{name}", "output": "blob"},
            {"op": "read", "path": "{name}", "output": "text", "as_text": true}
        ]);
        let (values, _) = configure(&a).unwrap();
        let types: Vec<&str> = values["schemas"]["out"]["fields"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["type"].as_str().unwrap())
            .collect();
        assert_eq!(
            types,
            [
                "STRING", "BLOB_REF", "OBJECT", "BLOB_REF", "STRING", "STRING"
            ]
        );
    }

    #[test]
    fn problems_against_the_input() {
        let mut a = args();
        a["steps"] = json!([
            {"op": "read", "path": "{nope}", "output": "x"},
            {"op": "write", "path": "{data}", "from": "meta"},
            {"op": "copy", "path": "a", "to": "{meta}", "output": "x"},
            {"op": "stat", "path": "a", "output": "file_error"}
        ]);
        let all = configure(&a).unwrap_err().join("\n");
        for needle in [
            "steps[0].path: nope",
            "steps[1].path: data",
            "steps[1].from: meta",
            "steps[2].to: meta",
            "steps[2].output",
            "error_field",
        ] {
            assert!(all.contains(needle), "{needle} missing in:\n{all}");
        }
    }

    #[test]
    fn preflight_checks_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        let mut a = args();
        a["location"] = json!({"type": "local", "root": dir.path()});
        assert!(preflight(&a, &config).0.is_empty());
        a["location"] = json!({"type": "local", "root": dir.path().join("missing")});
        assert!(preflight(&a, &config).0[0].retryable);
    }
}
