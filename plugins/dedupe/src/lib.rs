//! The dedupe preset: drops an event whose key (a field, or the whole
//! payload) was seen within a window. Runs the accumulator; [`generate`]
//! turns the node's form into its settings.

use flwrs_accumulator::preset::{Form, Generated};
use serde_json::Value;

/// The accumulator's settings for the form `args`.
pub fn generate(args: &Value) -> Result<Generated, Vec<String>> {
    let mut form = Form::new(args);
    let schema = form.schema("schema");
    let key = form.path("key_field", &schema).map(|(p, _)| p);
    let window = form.duration("within", Some("10m")).unwrap_or(1);
    let from = form.choice("from", &["first", "last"]);
    // The state is when the key was seen (first: when its window started).
    let step = match from {
        "first" => format!(
            "local now = time.now()
if state and now - state < {window} then return state end
return now, pass_through()
"
        ),
        _ => format!(
            "local now = time.now()
if state and now - state < {window} then return now end
return now, pass_through()
"
        ),
    };
    form.finish(Generated {
        input: schema.clone(),
        output: schema,
        key: Some(key.unwrap_or_else(|| ".".into())),
        step,
        idle_ttl: Some(window),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use flwrs_plugin::schema::payload::PluginPayload;
    use flwrs_types::value::Value as V;
    use serde_json::json;

    fn event(id: &str, n: i64) -> PluginPayload {
        V::Object(vec![
            ("id".into(), V::String(id.into())),
            ("n".into(), V::I64(n)),
        ])
        .into_payload()
        .unwrap()
    }

    fn engine(args: Value) -> flwrs_accumulator::engine::Accumulator {
        let values = generate(&args).unwrap().values("dedupe").unwrap();
        flwrs_accumulator::preset::engine_for(&values).unwrap()
    }

    fn passed(
        a: &mut flwrs_accumulator::engine::Accumulator,
        events: &[(&str, i64)],
    ) -> Vec<usize> {
        events
            .iter()
            .map(|(id, n)| a.process_at(&event(id, *n), None, 0).unwrap().len())
            .collect()
    }

    #[test]
    fn drops_repeats_by_field_or_payload() {
        let mut a = engine(json!({"key_field": "id", "within": "1h"}));
        assert_eq!(
            passed(&mut a, &[("a", 1), ("a", 2), ("b", 1), ("a", 3)]),
            [1, 0, 1, 0]
        );
        let mut a = engine(json!({"within": "1h", "from": "last"}));
        assert_eq!(
            passed(&mut a, &[("a", 1), ("a", 2), ("a", 1), ("b", 2)]),
            [1, 1, 0, 1],
            "whole payloads"
        );
        let out = a.process_at(&event("c", 1), None, 0).unwrap();
        assert_eq!(out[0], event("c", 1), "passed through as it was");
    }

    #[test]
    fn a_window_ends() {
        // a window of 1 ms: the same key passes again once it's over
        let mut a = engine(json!({"key_field": "id", "within": "1ms"}));
        assert_eq!(passed(&mut a, &[("a", 1)]), [1]);
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert_eq!(passed(&mut a, &[("a", 2)]), [1]);
    }

    #[test]
    fn forms_are_checked() {
        let e = generate(&json!({
            "key_field": "nope", "within": "0s", "from": "middle",
            "schema": {"fields": [{"key": "id", "type": "STRING"}]}
        }))
        .unwrap_err();
        assert_eq!(e.len(), 3, "{e:?}");
    }
}
