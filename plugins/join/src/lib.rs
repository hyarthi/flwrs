//! The join preset: collects events (or a value from each) per group into one
//! event with a list, sent when it has a count (fixed, or from a field such
//! as a split's `count`), its maximum, or on a timeout from its first event.
//! Runs the accumulator; [`generate`] turns the node's form into its settings.

use flwrs_accumulator::preset::{Form, Generated, lua_get, lua_string};
use flwrs_plugin::schema::payload::field_type::Enum as FieldType;
use flwrs_plugin::schema::payload::{FieldDefinition, SchemaDefinition};
use serde_json::Value;

fn field(key: &str, t: FieldType, description: &str) -> FieldDefinition {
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
            .push("schema: required (it gives the list's type)".into());
    }
    let group_by = form.path("group_by", &schema).map(|(p, _)| p);
    let collect = form.path("field", &schema);
    let count = form.number("count", 0, 0, 1_000_000);
    let count_field = form.path("count_field", &schema).map(|(p, _)| p);
    let timeout = form
        .text("timeout")
        .and_then(|_| form.duration("timeout", None));
    let on_timeout = form.choice("on_timeout", &["emit", "drop"]);
    let max = form.number("max_items", 1_000, 1, 100_000);
    let items = form.field_name("items", "items");
    if count == 0 && count_field.is_none() && timeout.is_none() {
        form.problems
            .push("say when a list is complete: a count, a count field or a timeout".into());
    }
    // the list's element type
    let element = match &collect {
        Some((_, Some(def))) => FieldDefinition {
            key: String::new(),
            description: String::new(),
            ..def.clone()
        },
        _ => FieldDefinition {
            r#type: FieldType::Object as i32,
            object_fields: schema.fields.clone(),
            ..Default::default()
        },
    };
    let mut output = SchemaDefinition::default();
    if group_by.is_some() {
        output
            .fields
            .push(field("key", FieldType::String, "The group's key."));
    }
    output.fields.push(FieldDefinition {
        key: items.clone(),
        r#type: FieldType::Array as i32,
        description: "What was collected, in arrival order.".into(),
        nested_type_definition: Some(Box::new(element)),
        ..Default::default()
    });
    output
        .fields
        .push(field("count", FieldType::U32, "How many the list has."));
    output.fields.push(field(
        "complete",
        FieldType::Bool,
        "Whether it reached the count (false: the timeout or the maximum sent it).",
    ));
    if output.fields.iter().filter(|f| f.key == items).count() > 1 {
        form.problems
            .push(format!("items: {items:?} is taken by another output field"));
    }

    let item = match &collect {
        Some((path, _)) => lua_get("payload", path).unwrap_or_default(),
        None => "payload".into(),
    };
    let expected = match (count, &count_field) {
        (0, Some(path)) => format!(
            "if s.expected == nil then
    local e = {}
    if type(e) == \"number\" then s.expected = e end
end
local expected = s.expected
",
            lua_get("payload", path).unwrap_or_default()
        ),
        (0, None) => "local expected = nil\n".into(),
        (n, _) => format!("local expected = {n}\n"),
    };
    let key = if group_by.is_some() {
        "key = key, "
    } else {
        ""
    };
    let output_of = |done: &str| {
        format!(
            "{{ {key}[{}] = s.items, count = s.n, complete = {done} }}",
            lua_string(&items)
        )
    };
    let (start_timer, stop_timer) = match timeout {
        Some(t) => (
            format!("if s.n == 1 then set_timer(\"timeout\", time.now() + {t}) end\n"),
            "    clear_timer(\"timeout\")\n",
        ),
        None => (String::new(), ""),
    };
    let step = format!(
        "local item = {item}
if item == nil then return state end
local s = state or {{ items = {{}}, n = 0 }}
s.n = s.n + 1
s.items[s.n] = item
{expected}{start_timer}local done = expected ~= nil and s.n >= expected
if done or s.n >= {max} then
{stop_timer}    return nil, {out}
end
return s
",
        out = output_of("done"),
    );
    let on_timer = timeout.map(|_| match on_timeout {
        "emit" => format!(
            "local s = state
if not s then return nil end
return nil, {}
",
            output_of("false")
        ),
        _ => "return nil\n".to_string(),
    });
    form.finish(Generated {
        input: schema,
        output,
        key: group_by,
        step,
        on_timer,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use flwrs_accumulator::engine::Accumulator;
    use flwrs_plugin::schema::payload::PluginPayload;
    use flwrs_types::value::Value as V;
    use serde_json::json;

    fn schema() -> Value {
        json!({"fields": [
            {"key": "order", "type": "STRING"},
            {"key": "sku", "type": "STRING"},
            {"key": "count", "type": "U32"}
        ]})
    }

    fn line(order: &str, sku: &str, count: u32) -> PluginPayload {
        V::Object(vec![
            ("order".into(), V::String(order.into())),
            ("sku".into(), V::String(sku.into())),
            ("count".into(), V::U32(count)),
        ])
        .into_payload()
        .unwrap()
    }

    fn engine(form: Value) -> Accumulator {
        let values = generate(&form).unwrap().values("join").unwrap();
        flwrs_accumulator::preset::engine_for(&values).unwrap()
    }

    fn text(p: &PluginPayload) -> String {
        format!("{:?}", V::from_payload(p))
    }

    #[test]
    fn joins_by_a_count_field_per_group() {
        let mut a = engine(
            json!({"schema": schema(), "group_by": "order", "field": "sku", "count_field": "count"}),
        );
        assert!(
            a.process_at(&line("o1", "a", 2), None, 0)
                .unwrap()
                .is_empty()
        );
        assert!(
            a.process_at(&line("o2", "x", 3), None, 0)
                .unwrap()
                .is_empty()
        );
        let out = a.process_at(&line("o1", "b", 2), None, 0).unwrap();
        let t = text(&out[0]);
        assert!(
            t.contains(r#"("items", Array([String("a"), String("b")]))"#),
            "{t}"
        );
        assert!(
            t.contains(r#"("key", String("o1"))"#) && t.contains("Bool(true)"),
            "{t}"
        );
        // the group starts over
        assert!(
            a.process_at(&line("o1", "c", 2), None, 0)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn joins_whole_events_up_to_the_maximum() {
        let mut a =
            engine(json!({"schema": schema(), "count": 5, "max_items": 2, "items": "lines"}));
        a.process_at(&line("o1", "a", 1), None, 0).unwrap();
        let out = a.process_at(&line("o1", "b", 1), None, 0).unwrap();
        let t = text(&out[0]);
        assert!(
            t.contains("\"lines\"") && t.contains(r#"("sku", String("b"))"#),
            "{t}"
        );
        assert!(t.contains("Bool(false)"), "the maximum, not the count: {t}");
    }

    #[test]
    fn a_timeout_sends_or_drops_what_there_is() {
        let now = flwrs_script_transform::store::now_ms();
        let mut a =
            engine(json!({"schema": schema(), "field": "sku", "count": 10, "timeout": "1m"}));
        a.process_at(&line("o1", "a", 1), Some(&meta("1")), 0)
            .unwrap();
        a.process_at(&line("o1", "b", 1), Some(&meta("2")), 0)
            .unwrap();
        assert_eq!(a.close_due(now + 30_000).unwrap(), 0, "not yet");
        assert_eq!(a.close_due(now + 61_000).unwrap(), 1);
        let out = a.pending(now + 61_000, 10).unwrap();
        let t = text(&out[0].1);
        assert!(
            t.contains(r#"Array([String("a"), String("b")])"#) && t.contains("Bool(false)"),
            "{t}"
        );

        let mut a =
            engine(json!({"schema": schema(), "count": 10, "timeout": "1m", "on_timeout": "drop"}));
        a.process_at(&line("o1", "a", 1), None, 0).unwrap();
        assert_eq!(a.close_due(now + 61_000).unwrap(), 1);
        assert!(a.pending(now + 61_000, 10).unwrap().is_empty());
    }

    fn meta(id: &str) -> flwrs_plugin::schema::protocol::EventMetadata {
        flwrs_plugin::schema::protocol::EventMetadata {
            event_id: id.into(),
            ..Default::default()
        }
    }

    #[test]
    fn forms_are_checked() {
        let e = generate(&json!({"schema": schema()})).unwrap_err();
        assert!(e[0].starts_with("say when"), "{e:?}");
        let e = generate(&json!({"count": 2})).unwrap_err();
        assert!(e[0].starts_with("schema"), "{e:?}");
        let e = generate(&json!({"schema": schema(), "count": 2, "items": "count"})).unwrap_err();
        assert!(e[0].contains("taken"), "{e:?}");
    }
}
