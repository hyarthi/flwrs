//! The split preset: one event per element of an array in each event, with
//! its position (`index`, `count`), so a join can put them back. Runs the
//! accumulator; [`generate`] turns the node's form into its settings.

use flwrs_accumulator::preset::{Form, Generated, lua_get, lua_string};
use flwrs_plugin::schema::payload::field_type::Enum as FieldType;
use flwrs_plugin::schema::payload::{FieldDefinition, SchemaDefinition};
use flwrs_types::path::{Path, Segment};
use serde_json::Value;

/// The element type of an ARRAY or packed array field.
fn element(def: &FieldDefinition) -> Option<FieldDefinition> {
    let packed = match FieldType::try_from(def.r#type).ok()? {
        FieldType::Array => return def.nested_type_definition.as_deref().cloned(),
        FieldType::PackedF32 => FieldType::F32,
        FieldType::PackedF64 => FieldType::F64,
        FieldType::PackedI32 => FieldType::I32,
        FieldType::PackedI64 => FieldType::I64,
        FieldType::PackedU32 => FieldType::U32,
        FieldType::PackedU64 => FieldType::U64,
        _ => return None,
    };
    Some(FieldDefinition {
        r#type: packed as i32,
        ..Default::default()
    })
}

fn scalar(key: &str, t: FieldType, description: &str) -> FieldDefinition {
    FieldDefinition {
        key: key.into(),
        r#type: t as i32,
        description: description.into(),
        ..Default::default()
    }
}

/// The accumulator's settings for the form `args`.
pub fn generate(args: &Value) -> Result<Generated, Vec<String>> {
    let mut form = Form::new(args);
    let schema = form.schema("schema");
    if schema.fields.is_empty() {
        form.problems
            .push("schema: required (it gives the elements' type)".into());
    }
    let item = form.field_name("item", "item");
    let position = form.flag("position", true);
    let keep = form.flag("keep", true);
    let field = if schema.fields.is_empty() {
        None
    } else if form.text("field").is_none() {
        form.problems.push("field: required".into());
        None
    } else {
        form.path("field", &schema)
    };
    let element = match &field {
        Some((path, Some(def))) => match element(def) {
            Some(e) => Some((path.clone(), e)),
            None => {
                form.problems.push(format!("field: {path} isn't an array"));
                None
            }
        },
        _ => None,
    };
    let mut output = SchemaDefinition::default();
    let mut kept = vec![];
    if let Some((path, element)) = &element {
        if keep {
            // the array's own field isn't copied when it's at the top
            let top = match Path::parse(path).map(|p| p.0) {
                Ok(segments) if segments.len() == 1 => match &segments[0] {
                    Segment::Key(k) => Some(k.clone()),
                    Segment::Index(_) => None,
                },
                _ => None,
            };
            for f in &schema.fields {
                if top.as_deref() != Some(f.key.as_str()) {
                    kept.push(f.key.clone());
                    output.fields.push(f.clone());
                }
            }
        }
        let mut added = vec![FieldDefinition {
            key: item.clone(),
            description: "The element.".into(),
            ..element.clone()
        }];
        if position {
            added.push(scalar(
                "index",
                FieldType::U32,
                "The element's position, from 0.",
            ));
            added.push(scalar(
                "count",
                FieldType::U32,
                "How many elements the array had.",
            ));
        }
        for f in added {
            if output.fields.iter().any(|o| o.key == f.key) {
                form.problems.push(format!(
                    "the output field {:?} is also one of the event's fields: rename it, or don't keep the other fields",
                    f.key
                ));
            }
            output.fields.push(f);
        }
    }
    let step = match &element {
        Some((path, _)) => {
            let copy: String = kept
                .iter()
                .map(|k| format!("    o[{0}] = payload[{0}]\n", lua_string(k)))
                .collect();
            let position = if position {
                "    o.index = i - 1\n    o.count = n\n"
            } else {
                ""
            };
            format!(
                "local list = {get}
if list == nil then return nil end
local n = #list
local out = {{}}
for i = 1, n do
    local o = {{}}
{copy}    o[{item}] = list[i]
{position}    out[i] = o
end
return nil, emit_all(out)
",
                get = lua_get("payload", path).unwrap_or_default(),
                item = lua_string(&item),
            )
        }
        None => String::new(),
    };
    form.finish(Generated {
        input: schema,
        output,
        step,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use flwrs_plugin::schema::payload::PluginPayload;
    use flwrs_types::value::Value as V;
    use serde_json::json;

    const SCHEMA: &str = r#"{"fields": [
        {"key": "order", "type": "STRING"},
        {"key": "lines", "type": "ARRAY", "nested_type_definition":
            {"type": "OBJECT", "object_fields": [{"key": "sku", "type": "STRING"}, {"key": "qty", "type": "U32"}]}},
        {"key": "weights", "type": "PACKED_F32"}
    ]}"#;

    fn order() -> PluginPayload {
        let line = |sku: &str, qty: u32| {
            V::Object(vec![
                ("sku".into(), V::String(sku.into())),
                ("qty".into(), V::U32(qty)),
            ])
        };
        V::Object(vec![
            ("order".into(), V::String("o1".into())),
            ("lines".into(), V::Array(vec![line("a", 1), line("b", 2)])),
            (
                "weights".into(),
                V::Array(vec![V::F32(0.5), V::F32(1.5), V::F32(2.5)]),
            ),
        ])
        .into_payload()
        .unwrap()
    }

    fn run(form: Value) -> Vec<V> {
        let values = generate(&form).unwrap().values("split").unwrap();
        let mut a = flwrs_accumulator::preset::engine_for(&values).unwrap();
        a.process_at(&order(), None, 0)
            .unwrap()
            .iter()
            .map(V::from_payload)
            .collect()
    }

    fn schema() -> Value {
        serde_json::from_str(SCHEMA).unwrap()
    }

    #[test]
    fn splits_objects_keeping_the_other_fields() {
        let out = run(json!({"schema": schema(), "field": "lines"}));
        assert_eq!(out.len(), 2);
        let text = format!("{:?}", out[1]);
        for part in [
            "\"order\", String(\"o1\")",
            "\"sku\", String(\"b\")",
            "\"index\", U32(1)",
            "\"count\", U32(2)",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert!(!text.contains("\"lines\""), "{text}");
        assert!(text.contains("\"weights\""), "{text}");
    }

    #[test]
    fn splits_packed_arrays_into_scalars() {
        let out = run(
            json!({"schema": schema(), "field": "weights", "keep": false, "item": "w", "position": false}),
        );
        assert_eq!(out.len(), 3);
        assert_eq!(out[2], V::Object(vec![("w".into(), V::F32(2.5))]));
    }

    #[test]
    fn forms_are_checked() {
        assert!(generate(&json!({"field": "lines"})).unwrap_err()[0].starts_with("schema"));
        let e = generate(&json!({"schema": schema(), "field": "order"})).unwrap_err();
        assert!(e[0].contains("isn't an array"), "{e:?}");
        let e =
            generate(&json!({"schema": schema(), "field": "lines", "item": "order"})).unwrap_err();
        assert!(e[0].contains("\"order\""), "{e:?}");
        let e = generate(&json!({"schema": schema()})).unwrap_err();
        assert!(e[0].starts_with("field"), "{e:?}");
    }
}
