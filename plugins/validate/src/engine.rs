//! Checks each event against the JSON Schema.

use crate::settings::{OnInvalid, Settings};
use flwrs_plugin::schema::payload::{PluginPayload, SchemaDefinition};
use flwrs_types::value::{self, Value};
use serde_json::Value as Json;

/// What became of an event.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    Out(PluginPayload),
    /// Left out (a WARN with the reason).
    Dropped(String),
    /// Refused: a final NACK with the reason.
    Refused(String),
}

/// One way an event fails the schema.
#[derive(Debug, Clone, PartialEq)]
pub struct Problem {
    /// A JSON pointer into the event (`/readings/0/temp`; empty: the whole
    /// event).
    pub path: String,
    pub message: String,
}

pub struct Engine {
    validator: jsonschema::Validator,
    on_invalid: OnInvalid,
    valid_field: String,
    errors_field: String,
    max_errors: usize,
    output: SchemaDefinition,
}

impl Engine {
    pub fn new(settings: &Settings, output: SchemaDefinition) -> Result<Self, String> {
        Ok(Self {
            validator: settings.validator()?,
            on_invalid: settings.on_invalid,
            valid_field: settings.valid_field.clone(),
            errors_field: settings.errors_field.clone(),
            max_errors: settings.max_errors,
            output,
        })
    }

    /// The event's problems (at most `max_errors`); none when it passes.
    pub fn problems(&self, event: &Value) -> Vec<Problem> {
        let json = match flwrs_types::json::to_json(event) {
            Ok(mut json) => {
                without_nulls(&mut json);
                json
            }
            Err(e) => {
                return vec![Problem {
                    path: String::new(),
                    message: format!("no JSON form: {e}"),
                }];
            }
        };
        self.validator
            .iter_errors(&json)
            .take(self.max_errors)
            .map(|e| Problem {
                path: e.instance_path().to_string(),
                message: e.to_string(),
            })
            .collect()
    }

    pub fn process(&self, payload: &PluginPayload) -> Outcome {
        let event = Value::from_payload(payload);
        let problems = self.problems(&event);
        if problems.is_empty() {
            return match self.on_invalid {
                OnInvalid::Annotate => self.annotated(event, true, vec![]),
                _ => Outcome::Out(payload.clone()),
            };
        }
        let summary = || {
            let list: Vec<String> = problems
                .iter()
                .map(|p| match p.path.as_str() {
                    "" => p.message.clone(),
                    at => format!("{at}: {}", p.message),
                })
                .collect();
            format!("invalid: {}", list.join("; "))
        };
        match self.on_invalid {
            OnInvalid::Nack => Outcome::Refused(summary()),
            OnInvalid::Drop => Outcome::Dropped(summary()),
            OnInvalid::Annotate => self.annotated(event, false, problems),
        }
    }

    fn annotated(&self, event: Value, valid: bool, problems: Vec<Problem>) -> Outcome {
        let Value::Object(mut fields) = event else {
            unreachable!("payloads are objects")
        };
        fields.retain(|(k, _)| *k != self.valid_field && *k != self.errors_field);
        fields.push((self.valid_field.clone(), Value::Bool(valid)));
        let errors = problems
            .into_iter()
            .map(|p| {
                Value::Object(vec![
                    ("path".into(), Value::String(p.path)),
                    ("message".into(), Value::String(p.message)),
                ])
            })
            .collect();
        fields.push((self.errors_field.clone(), Value::Array(errors)));
        match value::coerce_payload(Value::Object(fields), &self.output)
            .and_then(Value::into_payload)
        {
            Ok(p) => Outcome::Out(p),
            Err(e) => Outcome::Refused(format!("the output doesn't fit the out schema: {e}")),
        }
    }
}

/// Null members of objects removed, everywhere: a field without a value is
/// missing, as JSON Schema's optional properties expect (`required` still
/// refuses it).
fn without_nulls(json: &mut Json) {
    match json {
        Json::Object(map) => {
            map.retain(|_, v| !v.is_null());
            map.values_mut().for_each(without_nulls);
        }
        Json::Array(items) => items.iter_mut().for_each(without_nulls),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::configure;
    use crate::settings::Form;
    use serde_json::json;

    fn engine(args: Json) -> Engine {
        let (values, _) = configure::configure(&args).unwrap();
        let mut args = args;
        args["schemas"] = values["schemas"].clone();
        let settings = Form::parse(&args).unwrap().check().unwrap();
        let output = settings.schemas.clone().unwrap().1;
        Engine::new(&settings, output).unwrap()
    }

    fn reading() -> Json {
        json!({"type": "object", "required": ["id", "temp"], "properties": {
            "id": {"type": "string", "pattern": "^d-"},
            "temp": {"type": "number", "minimum": -50, "maximum": 150},
            "seen": {"type": "string", "format": "date-time"},
            "contact": {"type": "string", "format": "email"}
        }})
    }

    /// An event of the node's input schema, from its JSON form.
    fn event(json: Json, schema: &SchemaDefinition) -> PluginPayload {
        let def = flwrs_plugin::schema::payload::FieldDefinition {
            r#type: flwrs_plugin::schema::payload::field_type::Enum::Object as i32,
            object_fields: schema.fields.clone(),
            ..Default::default()
        };
        value::from_json(&json, Some(&def))
            .unwrap()
            .into_payload()
            .unwrap()
    }

    fn input_schema(args: &Json) -> SchemaDefinition {
        let (values, _) = configure::configure(args).unwrap();
        flwrs_plugin::schema::rules::parse_json(&values["schemas"]["in"].to_string()).unwrap()
    }

    #[test]
    fn passes_refuses_and_drops() {
        let args = json!({"schema": reading()});
        let schema = input_schema(&args);
        let e = engine(args);
        let good = event(
            json!({"id": "d-1", "temp": 21.5, "seen": "2026-12-10T08:00:00Z"}),
            &schema,
        );
        assert_eq!(e.process(&good), Outcome::Out(good.clone()));
        // A null optional field is missing, not a wrong type.
        let sparse = event(json!({"id": "d-1", "temp": 3}), &schema);
        assert!(matches!(e.process(&sparse), Outcome::Out(_)));
        let bad = event(json!({"id": "x-1", "temp": 200}), &schema);
        assert_eq!(
            e.process(&bad),
            Outcome::Refused(
                "invalid: /id: \"x-1\" does not match \"^d-\"; /temp: 200.0 is greater than the maximum of 150"
                    .into()
            )
        );
        let missing = event(json!({"id": "d-1"}), &schema);
        assert_eq!(
            e.process(&missing),
            Outcome::Refused("invalid: \"temp\" is a required property".into())
        );
        let drop = engine(json!({"schema": reading(), "on_invalid": "drop", "max_errors": 1}));
        assert_eq!(
            drop.process(&bad),
            Outcome::Dropped("invalid: /id: \"x-1\" does not match \"^d-\"".into())
        );
    }

    #[test]
    fn formats_are_checked_unless_ignored() {
        let args = json!({"schema": reading()});
        let schema = input_schema(&args);
        let odd = event(
            json!({"id": "d-1", "temp": 1, "contact": "nobody"}),
            &schema,
        );
        let refused = engine(args).process(&odd);
        assert!(
            matches!(&refused, Outcome::Refused(m) if m.contains("email")),
            "{refused:?}"
        );
        let lax = engine(json!({"schema": reading(), "ignore_formats": true}));
        assert!(matches!(lax.process(&odd), Outcome::Out(_)));
    }

    #[test]
    fn annotates() {
        let args = json!({"schema": reading(), "on_invalid": "annotate"});
        let schema = input_schema(&args);
        let e = engine(args);
        let out = |p: &PluginPayload| match e.process(p) {
            Outcome::Out(p) => flwrs_types::json::to_json(&Value::from_payload(&p)).unwrap(),
            other => panic!("{other:?}"),
        };
        let good = out(&event(json!({"id": "d-1", "temp": 2}), &schema));
        assert_eq!(good["valid"], true);
        assert_eq!(good["errors"], json!([]));
        let bad = out(&event(json!({"id": "d-1", "temp": -51}), &schema));
        assert_eq!(bad["valid"], false);
        assert_eq!(bad["temp"], -51.0);
        assert_eq!(
            bad["errors"],
            json!([{"path": "/temp", "message": "-51.0 is less than the minimum of -50"}])
        );
    }

    /// A BLOB_REF field is checked as its reference's JSON form, never its
    /// bytes (they stay in the blob store).
    #[test]
    fn blob_references_are_checked_as_references() {
        let e = engine(json!({
            "schema": {"type": "object", "properties": {"file": {
                "type": "object", "required": ["blob"],
                "properties": {"blob": {"type": "object", "required": ["id", "size"], "properties": {
                    "size": {"type": "integer", "maximum": 1024},
                    "content_type": {"const": "image/png"}
                }}}
            }}},
            "payload_schema": {"fields": [{"key": "file", "type": "BLOB_REF"}]}
        }));
        let file = |size: u64, content_type: &str| {
            Value::Object(vec![(
                "file".into(),
                Value::Blob(flwrs_plugin::schema::payload::BlobRef {
                    id: "b-1".into(),
                    size,
                    content_type: content_type.into(),
                    ..Default::default()
                }),
            )])
            .into_payload()
            .unwrap()
        };
        let small = file(100, "image/png");
        assert_eq!(e.process(&small), Outcome::Out(small.clone()));
        assert_eq!(
            e.process(&file(2048, "image/png")),
            Outcome::Refused(
                "invalid: /file/blob/size: 2048 is greater than the maximum of 1024".into()
            )
        );
        assert!(
            matches!(e.process(&file(10, "image/jpeg")), Outcome::Refused(m) if m.contains("/file/blob/content_type")),
        );
    }
}
