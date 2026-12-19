//! The configurator: the node's payload schemas. In: `in_schema`. Out: the
//! same, plus each step's output field (an output may replace an input
//! field), plus `error_field` with `on_stopped: emit`. The pre-flight check:
//! the store can be reached.

use crate::settings::{By, Encoding, Form, OnStopped, PASSWORD_ENV, Settings, Source, StepOp};
use flwrs_plugin::schema::payload::{
    FieldDefinition, SchemaDefinition, field_type::Enum as FieldType,
};
use flwrs_plugin_kit::configurator::{Problem, schema_value};
use flwrs_plugin_kit::kv::{BackendConfig, KvError};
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

/// The configured fields' values (`schemas`) and warnings.
pub fn configure(launch_args: &Json) -> Answer {
    let settings = Form::parse(launch_args)?.check()?;
    let (input, output) = schemas(&settings)?;
    let mut values = Map::new();
    values.insert(
        "schemas".into(),
        json!({"in": schema_value(&input), "out": schema_value(&output)}),
    );
    Ok((values, vec![]))
}

/// A step's output field.
fn output_field(op: &StepOp, key: &str) -> FieldDefinition {
    match op {
        StepOp::Get {
            encoding, schema, ..
        } => match encoding {
            Encoding::Json => FieldDefinition {
                key: key.into(),
                ..schema.clone().expect("checked: json gets have a schema")
            },
            Encoding::String => field(key, FieldType::String),
            Encoding::Bytes => field(key, FieldType::Bytes),
            Encoding::Integer => field(key, FieldType::I64),
            Encoding::Number => field(key, FieldType::F64),
        },
        StepOp::Incr { float: true, .. } => field(key, FieldType::F64),
        StepOp::Incr { .. } => field(key, FieldType::I64),
        StepOp::Set { .. } | StepOp::Delete | StepOp::Exists => field(key, FieldType::Bool),
    }
}

pub fn schemas(settings: &Settings) -> Result<(SchemaDefinition, SchemaDefinition), Vec<String>> {
    let input = settings.in_schema.clone();
    let mut problems = vec![];
    let numeric = |t: FieldType| {
        use FieldType::*;
        matches!(t, I32 | I64 | U32 | U64 | F32 | F64)
    };
    let mut output = input.clone();
    let mut outputs: Vec<&str> = vec![];
    for (i, step) in settings.steps.iter().enumerate() {
        let at = format!("steps[{i}]");
        for path in step.key.fields() {
            match path.resolve(&input) {
                Ok(def)
                    if matches!(
                        def.r#type(),
                        FieldType::Object | FieldType::Array | FieldType::Map | FieldType::Bytes
                    ) =>
                {
                    problems.push(format!(
                        "{at}.key: {path} is a {:?}, not text or a number",
                        def.r#type()
                    ))
                }
                Ok(_) => {}
                Err(e) => problems.push(format!("{at}.key: {path}: {e}")),
            }
        }
        match &step.op {
            StepOp::Set {
                source: Source::Field(path),
                encoding,
                ..
            } => match path.resolve(&input) {
                Ok(def) => {
                    let t = def.r#type();
                    let fits = match encoding {
                        Encoding::Json => true,
                        Encoding::String => t == FieldType::String,
                        Encoding::Bytes => t == FieldType::Bytes,
                        Encoding::Integer => {
                            numeric(t) && !matches!(t, FieldType::F32 | FieldType::F64)
                        }
                        Encoding::Number => numeric(t),
                    };
                    if !fits {
                        problems.push(format!(
                            "{at}.from: {path} is a {t:?}: encoding {encoding:?} can't store it"
                        ));
                    }
                }
                Err(e) => problems.push(format!("{at}.from: {path}: {e}")),
            },
            StepOp::Incr {
                by: By::Field(path),
                ..
            } => match path.resolve(&input) {
                Ok(def) if numeric(def.r#type()) => {}
                Ok(def) => problems.push(format!(
                    "{at}.by_field: {path} is a {:?}, not a number",
                    def.r#type()
                )),
                Err(e) => problems.push(format!("{at}.by_field: {path}: {e}")),
            },
            StepOp::Get {
                default: Some(d), ..
            } => {
                let def = output_field(&step.op, "default");
                if let Err(e) = flwrs_types::value::from_json(d, Some(&def)) {
                    problems.push(format!("{at}.default: {e}"));
                }
            }
            _ => {}
        }
        if let Some(name) = &step.output {
            if outputs.contains(&name.as_str()) {
                problems.push(format!(
                    "{at}.output: {name:?} is another step's output too"
                ));
            }
            outputs.push(name);
            let def = output_field(&step.op, name);
            match output.fields.iter_mut().find(|f| &f.key == name) {
                Some(f) => *f = def,
                None => output.fields.push(def),
            }
        }
    }
    if settings.on_stopped == OnStopped::Emit {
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

/// The pre-flight check: a SQLite file's folder can be written in (an
/// absolute one; a relative one is in the node's folder), a Redis server
/// answers. The check doesn't get secrets (the password comes from the
/// environment when the server gives it; a client key never), so a refusal
/// of the credentials is a warning.
pub fn preflight(launch_args: &Json) -> (Vec<Problem>, Vec<String>) {
    let (settings, password, db_password) = match Form::parse(launch_args).and_then(|f| {
        let password = f.redis_password.clone();
        let db_password = f.database_password.clone();
        f.check().map(|s| (s, password, db_password))
    }) {
        Ok(s) => s,
        Err(e) => return (e.into_iter().map(Problem::permanent).collect(), vec![]),
    };
    let mut problems = vec![];
    let mut warnings = vec![];
    match &settings.backend {
        BackendConfig::Sqlite { path, .. } => {
            let path = Path::new(path);
            if path.is_absolute()
                && let Some(dir) = path.parent()
            {
                match std::fs::metadata(dir) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => problems.push(
                        Problem::retryable(format!("the folder {} doesn't exist", dir.display())),
                    ),
                    Err(e) => problems.push(Problem::permanent(format!("{}: {e}", dir.display()))),
                    Ok(m) if !m.is_dir() => problems.push(Problem::permanent(format!(
                        "{} isn't a folder",
                        dir.display()
                    ))),
                    Ok(m) if m.permissions().readonly() => problems.push(Problem::permanent(
                        format!("{} can't be written in", dir.display()),
                    )),
                    Ok(_) => {}
                }
            }
        }
        BackendConfig::Server {} => {}
        BackendConfig::Database(db) => {
            match settings.database_credentials(
                db_password.or_else(|| std::env::var(crate::settings::DATABASE_PASSWORD_ENV).ok()),
            ) {
                Ok(credentials) => problems.extend(flwrs_plugin_kit::sql::args::block_on(
                    flwrs_plugin_kit::state::node::preflight(db, &credentials),
                )),
                Err(e) => problems.extend(e.into_iter().map(Problem::permanent)),
            }
        }
        BackendConfig::Redis(_) if settings.tls_cert.is_some() => warnings.push(
            "the Redis server wasn't checked: its client key (a secret) isn't given to the check"
                .into(),
        ),
        BackendConfig::Redis(_) => {
            let auth = settings
                .redis_auth(password.or_else(|| std::env::var(PASSWORD_ENV).ok()))
                .unwrap_or_default();
            match settings
                .backend
                .open(Path::new("."), auth)
                .and_then(|mut kv| kv.health())
            {
                Ok(()) => {}
                Err(KvError {
                    message,
                    retryable: true,
                }) => problems.push(Problem::retryable(message)),
                Err(KvError { message, .. }) => warnings.push(message),
            }
        }
    }
    (problems, warnings)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args() -> Json {
        json!({
            "backend": {"type": "sqlite"},
            "in_schema": {"fields": [
                {"key": "device", "type": "STRING"},
                {"key": "reading", "type": "OBJECT", "object_fields": [{"key": "temp", "type": "F64"}]},
                {"key": "last", "type": "STRING"}
            ]},
            "steps": [
                {"op": "incr", "key": "count:{device}", "output": "count"},
                {"op": "get", "key": "last:{device}", "output": "last",
                 "schema": {"type": "OBJECT", "object_fields": [{"key": "temp", "type": "F64"}]}},
                {"op": "set", "key": "last:{device}", "from": "reading", "output": "stored"},
                {"op": "exists", "key": "alarm:{device}", "output": "alarm"}
            ],
            "on_stopped": "emit"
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
            ("device", "STRING"),
            ("reading", "OBJECT"),
            ("last", "OBJECT"),
            ("count", "I64"),
            ("stored", "BOOL"),
            ("alarm", "BOOL"),
            ("kv_error", "STRING"),
        ];
        assert_eq!(out, want.map(|(a, b)| (a.to_string(), b.to_string())));
    }

    #[test]
    fn problems_against_the_input() {
        let mut a = args();
        a["steps"] = json!([
            {"op": "incr", "key": "{nope}", "output": "n", "by_field": "device"},
            {"op": "set", "key": "{reading}", "from": "device", "encoding": "bytes"},
            {"op": "exists", "key": "x", "output": "n"},
            {"op": "get", "key": "x", "output": "kv_error", "encoding": "integer", "default": "x"}
        ]);
        let all = configure(&a).unwrap_err().join("\n");
        for needle in [
            "steps[0].key: nope",
            "steps[0].by_field: device",
            "steps[1].key: reading",
            "steps[1].from: device",
            "steps[2].output",
            "steps[3].default",
            "error_field",
        ] {
            assert!(all.contains(needle), "{needle} missing in:\n{all}");
        }
    }

    #[test]
    fn preflight_checks_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = args();
        a["backend"] = json!({"type": "sqlite", "path": dir.path().join("kv.db")});
        assert!(preflight(&a).0.is_empty());
        a["backend"] = json!({"type": "sqlite", "path": dir.path().join("missing/kv.db")});
        assert!(preflight(&a).0[0].retryable);
        a["backend"] = json!({"type": "redis", "urls": ["redis://127.0.0.1:1"], "timeout_ms": 300});
        let (p, _) = preflight(&a);
        assert!(p[0].retryable, "{p:?}");
    }
}
