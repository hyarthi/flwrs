//! The node's settings: the launch args as the configurator gets them (JSON)
//! and as the plugin gets them (flags and files, turned back into the same
//! JSON by [`Args::form`]), checked once by [`Form::check`].

use clap::Parser;
use flwrs_plugin::cli::Bootstrap;
use flwrs_plugin::schema::payload::SchemaDefinition;
use flwrs_plugin::schema::rules;
use serde::Deserialize;
use serde_json::{Map, Value as Json, json};
use std::path::PathBuf;

/// Errors listed per event, by default.
pub const DEFAULT_MAX_ERRORS: usize = 10;

/// flwrs transform plugin that checks events against a JSON Schema
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct Args {
    #[command(flatten)]
    pub bootstrap: Bootstrap,

    /// The JSON Schema events are checked against (a file: JSON or YAML)
    #[arg(long)]
    pub schema: PathBuf,
    /// JSON file: the node's payload ({"fields": […]}; default: from the
    /// JSON Schema)
    #[arg(long)]
    pub payload_schema: Option<PathBuf>,
    /// nack, drop or annotate
    #[arg(long, default_value = "nack")]
    pub on_invalid: String,
    /// The BOOL field annotate writes
    #[arg(long)]
    pub valid_field: Option<String>,
    /// The field annotate writes the errors to
    #[arg(long)]
    pub errors_field: Option<String>,
    /// Most errors reported per event
    #[arg(long)]
    pub max_errors: Option<u64>,
    /// Don't check `format` (date-time, email, …)
    #[arg(long)]
    pub ignore_formats: bool,
    /// JSON file: the node's payload schemas, {"in": …, "out": …} (configured)
    #[arg(long)]
    pub schemas: Option<PathBuf>,
}

impl Args {
    /// The settings as the launch args' JSON (files read), for [`Form`].
    pub fn form(&self) -> Result<Json, Vec<String>> {
        let mut problems = vec![];
        let mut out = Map::new();
        out.insert("on_invalid".into(), json!(self.on_invalid));
        out.insert("ignore_formats".into(), json!(self.ignore_formats));
        for (key, value) in [
            ("valid_field", &self.valid_field),
            ("errors_field", &self.errors_field),
        ] {
            if let Some(v) = value {
                out.insert(key.into(), json!(v));
            }
        }
        if let Some(n) = self.max_errors {
            out.insert("max_errors".into(), json!(n));
        }
        // The schema's file is the setting's text (YAML or JSON) or an
        // object as JSON: either way, read as YAML.
        match std::fs::read_to_string(&self.schema) {
            Ok(text) => {
                out.insert("schema".into(), Json::String(text));
            }
            Err(e) => problems.push(format!("--schema {}: {e}", self.schema.display())),
        }
        for (key, path) in [
            ("payload_schema", &self.payload_schema),
            ("schemas", &self.schemas),
        ] {
            if let Some(path) = path {
                match flwrs_plugin::cli::read_json(path) {
                    Ok(v) => {
                        out.insert(key.into(), v);
                    }
                    Err(e) => problems.push(format!("--{}: {e}", key.replace('_', "-"))),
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

#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OnInvalid {
    /// Refused: the error catch reports it.
    Nack,
    /// Left out, with a WARN.
    Drop,
    /// Sent on, with `valid_field` and `errors_field` (route it with an
    /// edge's `when`).
    Annotate,
}

#[derive(Debug, Clone)]
pub struct Settings {
    /// The JSON Schema, as JSON.
    pub schema: Json,
    /// The payload the user declared (else the configurator takes it from
    /// the JSON Schema).
    pub payload_schema: Option<SchemaDefinition>,
    pub on_invalid: OnInvalid,
    pub valid_field: String,
    pub errors_field: String,
    pub max_errors: usize,
    pub check_formats: bool,
    /// The configured payload schemas, if set.
    pub schemas: Option<(SchemaDefinition, SchemaDefinition)>,
}

impl Settings {
    /// The JSON Schema compiled.
    pub fn validator(&self) -> Result<jsonschema::Validator, String> {
        jsonschema::options()
            .should_validate_formats(self.check_formats)
            .build(&self.schema)
            .map_err(|e| format!("schema: not a valid JSON Schema: {e}"))
    }
}

/// The launch args as JSON (the configured `schemas` may be missing).
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Form {
    schema: Json,
    payload_schema: Option<Json>,
    on_invalid: Option<OnInvalid>,
    valid_field: Option<String>,
    errors_field: Option<String>,
    max_errors: Option<u64>,
    #[serde(default)]
    ignore_formats: bool,
    schemas: Option<Json>,
}

impl Form {
    pub fn parse(launch_args: &Json) -> Result<Self, Vec<String>> {
        serde_json::from_value(launch_args.clone()).map_err(|e| vec![e.to_string()])
    }

    pub fn check(self) -> Result<Settings, Vec<String>> {
        let mut problems = vec![];
        let schema = match self.schema {
            Json::String(text) => match yaml_serde::from_str::<Json>(&text) {
                Ok(v) => v,
                Err(e) => {
                    problems.push(format!("schema: neither JSON nor YAML: {e}"));
                    Json::Null
                }
            },
            other => other,
        };
        if !schema.is_null() && !matches!(schema, Json::Object(_) | Json::Bool(_)) {
            problems.push("schema: a JSON Schema is an object".into());
        }
        let mut external = vec![];
        flwrs_plugin_kit::schema::external_refs(&schema, "", &mut external);
        for at in external {
            problems.push(format!(
                "schema: {at}: only references inside the schema (\"#/…\") are supported"
            ));
        }
        let payload_schema = self
            .payload_schema
            .as_ref()
            .and_then(|j| schema_of("payload_schema", j, &mut problems));
        let valid_field = self.valid_field.unwrap_or_else(|| "valid".into());
        let errors_field = self.errors_field.unwrap_or_else(|| "errors".into());
        for (name, value) in [
            ("valid_field", &valid_field),
            ("errors_field", &errors_field),
        ] {
            if value.is_empty() {
                problems.push(format!("{name}: empty"));
            }
        }
        if valid_field == errors_field {
            problems.push("valid_field and errors_field are the same field".into());
        }
        let max_errors = match self.max_errors {
            Some(0) => {
                problems.push("max_errors must be at least 1".into());
                0
            }
            Some(n) => usize::try_from(n).unwrap_or(usize::MAX),
            None => DEFAULT_MAX_ERRORS,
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
        let settings = Settings {
            schema,
            payload_schema,
            on_invalid: self.on_invalid.unwrap_or(OnInvalid::Nack),
            valid_field,
            errors_field,
            max_errors,
            check_formats: !self.ignore_formats,
            schemas,
        };
        if problems.is_empty()
            && let Err(e) = settings.validator()
        {
            problems.push(e);
        }
        if problems.is_empty() {
            Ok(settings)
        } else {
            Err(problems)
        }
    }
}

fn schema_of(name: &str, json: &Json, problems: &mut Vec<String>) -> Option<SchemaDefinition> {
    match rules::parse_json(&json.to_string()) {
        Ok(schema) => {
            let errors = rules::check_well_formed(&schema);
            if errors.is_empty() {
                Some(schema)
            } else {
                problems.extend(errors.into_iter().map(|e| format!("{name}: {e}")));
                None
            }
        }
        Err(e) => {
            problems.push(format!("{name}: {e}"));
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(args: Json) -> Result<Settings, Vec<String>> {
        Form::parse(&args)?.check()
    }

    #[test]
    fn a_schema_as_an_object_or_text() {
        let as_object = check(json!({"schema": {"type": "object", "required": ["a"]}})).unwrap();
        let as_yaml = check(json!({"schema": "type: object\nrequired: [a]\n"})).unwrap();
        let as_json = check(json!({"schema": r#"{"type": "object", "required": ["a"]}"#})).unwrap();
        assert_eq!(as_object.schema, as_yaml.schema);
        assert_eq!(as_object.schema, as_json.schema);
        assert_eq!(as_object.on_invalid, OnInvalid::Nack);
        assert!(as_object.check_formats);
    }

    #[test]
    fn every_problem_is_reported() {
        let e = check(json!({
            "schema": {"type": "object", "properties": {"a": {"$ref": "https://example.com/a.json"}}},
            "valid_field": "x", "errors_field": "x", "max_errors": 0,
            "payload_schema": {"fields": [{"key": "a", "type": "NOPE"}]}
        }))
        .unwrap_err();
        assert_eq!(e.len(), 4, "{e:#?}");
        assert!(e[0].contains("only references inside the schema"), "{e:#?}");
        assert!(e[1].starts_with("payload_schema: "), "{e:#?}");
        assert_eq!(e[2], "valid_field and errors_field are the same field");
        assert_eq!(e[3], "max_errors must be at least 1");
        let e = check(json!({"schema": {"type": "objekt"}})).unwrap_err();
        assert!(
            e[0].starts_with("schema: not a valid JSON Schema"),
            "{e:#?}"
        );
        let e = check(json!({"schema": "[1, 2"})).unwrap_err();
        assert!(e[0].starts_with("schema: neither JSON nor YAML"), "{e:#?}");
        let e = check(json!({"schema": 5})).unwrap_err();
        assert_eq!(e, ["schema: a JSON Schema is an object"]);
    }
}
