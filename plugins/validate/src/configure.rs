//! The configurator: the node's payload schemas. The input is
//! `payload_schema` if given, else the JSON Schema converted (an object with
//! properties); the output is the same, plus `valid_field` and
//! `errors_field` with `on_invalid: annotate`.

use crate::settings::{Form, OnInvalid, Settings};
use flwrs_plugin::schema::payload::{
    FieldDefinition, SchemaDefinition, field_type::Enum as FieldType,
};
use flwrs_plugin_kit::configurator::schema_value;
use flwrs_plugin_kit::schema::field;
use serde_json::{Map, Value as Json, json};

pub type Answer = Result<(Map<String, Json>, Vec<String>), Vec<String>>;

/// The configured fields' values (`schemas`) and warnings.
pub fn configure(launch_args: &Json) -> Answer {
    let settings = Form::parse(launch_args)?.check()?;
    let mut warnings = vec![];
    let (input, output) = schemas(&settings, &mut warnings)?;
    let mut values = Map::new();
    values.insert(
        "schemas".into(),
        json!({"in": schema_value(&input), "out": schema_value(&output)}),
    );
    Ok((values, warnings))
}

/// An annotated event's errors: `[{path, message}]`.
pub fn errors_field(key: &str) -> FieldDefinition {
    FieldDefinition {
        nested_type_definition: Some(Box::new(FieldDefinition {
            object_fields: vec![
                field("path", FieldType::String),
                field("message", FieldType::String),
            ],
            ..field("", FieldType::Object)
        })),
        ..field(key, FieldType::Array)
    }
}

pub fn schemas(
    settings: &Settings,
    warnings: &mut Vec<String>,
) -> Result<(SchemaDefinition, SchemaDefinition), Vec<String>> {
    let input = match &settings.payload_schema {
        Some(declared) => {
            // Properties the payload can't have are never there.
            if let Some(props) = settings.schema.get("properties").and_then(Json::as_object) {
                for key in props.keys() {
                    if !declared.fields.iter().any(|f| &f.key == key) {
                        warnings.push(format!(
                            "schema: property {key:?} isn't a payload field: it's always missing"
                        ));
                    }
                }
            }
            declared.clone()
        }
        None => {
            let def = flwrs_plugin_kit::schema::convert(&settings.schema, "", 0, &mut vec![])
                .map_err(|errors| {
                    let mut out: Vec<String> =
                        errors.into_iter().map(|e| format!("schema: {e}")).collect();
                    out.push(
                        "the JSON Schema can't type the payload: declare payload_schema".into(),
                    );
                    out
                })?;
            if def.r#type() != FieldType::Object || def.object_fields.is_empty() {
                return Err(vec![
                    "schema: to type the payload, the JSON Schema describes an object with properties (or declare payload_schema)".into(),
                ]);
            }
            SchemaDefinition {
                fields: def.object_fields,
            }
        }
    };
    let mut output = input.clone();
    if settings.on_invalid == OnInvalid::Annotate {
        for def in [
            field(&settings.valid_field, FieldType::Bool),
            errors_field(&settings.errors_field),
        ] {
            match output.fields.iter_mut().find(|f| f.key == def.key) {
                Some(f) => {
                    warnings.push(format!(
                        "{:?} is a payload field: annotate replaces it",
                        def.key
                    ));
                    *f = def;
                }
                None => output.fields.push(def),
            }
        }
    }
    Ok((input, output))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(answer: &Map<String, Json>, side: &str) -> Vec<String> {
        answer["schemas"][side]["fields"]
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
    fn typed_from_the_json_schema() {
        let (values, warnings) = configure(&json!({
            "schema": {"type": "object", "required": ["id"], "properties": {
                "id": {"type": "string", "pattern": "^d-"},
                "temp": {"type": "number", "minimum": -50, "maximum": 150},
                "tags": {"type": "array", "items": {"type": "string"}}
            }},
            "on_invalid": "annotate"
        }))
        .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        // Properties in name order (the JSON Schema's object isn't ordered).
        assert_eq!(keys(&values, "in"), ["id:STRING", "tags:ARRAY", "temp:F64"]);
        assert_eq!(
            keys(&values, "out"),
            [
                "id:STRING",
                "tags:ARRAY",
                "temp:F64",
                "valid:BOOL",
                "errors:ARRAY"
            ]
        );
    }

    #[test]
    fn a_declared_payload_and_what_it_lacks() {
        let (values, warnings) = configure(&json!({
            "schema": {"oneOf": [{"required": ["a"]}, {"required": ["b"]}], "properties": {"c": {}}},
            "payload_schema": {"fields": [{"key": "a", "type": "I64"}, {"key": "b", "type": "STRING"}]}
        }))
        .unwrap();
        assert_eq!(keys(&values, "out"), ["a:I64", "b:STRING"]);
        assert_eq!(
            warnings,
            ["schema: property \"c\" isn't a payload field: it's always missing"]
        );
        let e =
            configure(&json!({"schema": {"oneOf": [{"required": ["a"]}, {"required": ["b"]}]}}))
                .unwrap_err();
        assert_eq!(
            e.last().unwrap(),
            "the JSON Schema can't type the payload: declare payload_schema"
        );
    }
}
