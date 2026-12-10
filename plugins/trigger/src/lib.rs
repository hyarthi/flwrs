//! The trigger preset. `watchdog`: per group, an alarm when events stop for
//! a timeout (again every timeout with `repeat`), and a recovery when they
//! come back. `trigger`: an event goes on at once and/or again after a
//! duration (the first event or the latest one meanwhile), events while it
//! waits ignored or starting the wait over. Runs the accumulator;
//! [`generate`] turns the node's form into its settings.

use flwrs_accumulator::preset::{Form, Generated};
use flwrs_plugin::schema::payload::field_type::Enum as FieldType;
use flwrs_plugin::schema::payload::{FieldDefinition, SchemaDefinition};
use serde_json::Value;

/// The watchdog's out schema.
pub fn watchdog_schema() -> SchemaDefinition {
    let field = |key: &str, t: FieldType, description: &str| FieldDefinition {
        key: key.into(),
        r#type: t as i32,
        description: description.into(),
        ..Default::default()
    };
    SchemaDefinition {
        fields: vec![
            field(
                "key",
                FieldType::String,
                "The group's key (empty without Group by).",
            ),
            field(
                "status",
                FieldType::String,
                "timeout (events stopped) or recovered (they came back).",
            ),
            field(
                "last_time",
                FieldType::Datetime,
                "When the group's last event came.",
            ),
            field(
                "silent_ms",
                FieldType::I64,
                "How long it has been silent, in ms.",
            ),
        ],
    }
}

/// The accumulator's settings for the form `args`.
pub fn generate(args: &Value) -> Result<Generated, Vec<String>> {
    let mut form = Form::new(args);
    let schema = form.schema("schema");
    let mode = form.choice("mode", &["watchdog", "trigger"]);
    let group_by = form.path("group_by", &schema).map(|(p, _)| p);
    let generated = if mode == "watchdog" {
        let timeout = form.duration("timeout", Some("1m")).unwrap_or(1);
        let repeat = form.flag("repeat", false);
        let recovery = form.flag("recovery", true);
        let recovered = if recovery {
            "if s.alarmed then
    out = { key = key, status = \"recovered\", last_time = s.last, silent_ms = now - s.last }
end
"
        } else {
            ""
        };
        let again = if repeat {
            format!("set_timer(\"silence\", time + {timeout})\n")
        } else {
            String::new()
        };
        Generated {
            input: schema,
            output: watchdog_schema(),
            key: group_by,
            step: format!(
                "local now = time.now()
local s = state or {{}}
local out = nil
{recovered}s.alarmed = false
s.last = now
set_timer(\"silence\", now + {timeout})
return s, out
"
            ),
            on_timer: Some(format!(
                "if not state then return nil end
state.alarmed = true
{again}return state, {{ key = key, status = \"timeout\", last_time = state.last, silent_ms = time - state.last }}
"
            )),
            ..Default::default()
        }
    } else {
        let duration = form.duration("duration", Some("1s")).unwrap_or(1);
        let first = form.choice("first", &["event", "none"]) == "event";
        let second = form.choice("second", &["first_event", "last_event", "none"]);
        let extend = form.choice("while_waiting", &["ignore", "extend"]) == "extend";
        if !first && second == "none" {
            form.problems
                .push("first, second: at least one of them must send something".into());
        }
        // The state: when the wait ends (`till`) and the waiting output's id.
        let waiting = match (second, extend) {
            ("last_event", true) => {
                "    s.till = now + D
    cancel(s.id)
    s.id = emit_at(s.till, pass_through())
"
            }
            ("last_event", false) => {
                "    cancel(s.id)
    s.id = emit_at(s.till, pass_through())
"
            }
            (_, true) => {
                "    s.till = now + D
    if s.id then s.id = reschedule(s.id, s.till) end
"
            }
            (_, false) => "",
        }
        .replace('D', &duration.to_string());
        let schedule = if second == "none" {
            ""
        } else {
            "s.id = emit_at(s.till, pass_through())\n"
        };
        let first_out = if first { "pass_through()" } else { "nil" };
        Generated {
            input: schema.clone(),
            output: schema,
            key: group_by,
            step: format!(
                "local now = time.now()
local s = state
if s and now < s.till then
{waiting}    return s
end
s = {{ till = now + {duration} }}
{schedule}return s, {first_out}
"
            ),
            // the state is stale once the wait is over (an extended wait
            // stores it again)
            idle_ttl: Some(duration),
            ..Default::default()
        }
    };
    form.finish(generated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flwrs_accumulator::engine::Accumulator;
    use flwrs_plugin::schema::payload::PluginPayload;
    use flwrs_script_transform::store::now_ms;
    use flwrs_types::value::Value as V;
    use serde_json::json;

    fn event(device: &str, n: i64) -> PluginPayload {
        V::Object(vec![
            ("device".into(), V::String(device.into())),
            ("n".into(), V::I64(n)),
        ])
        .into_payload()
        .unwrap()
    }

    fn engine(form: Value) -> Accumulator {
        let values = generate(&form).unwrap().values("trigger").unwrap();
        flwrs_accumulator::preset::engine_for(&values).unwrap()
    }

    fn text(p: &PluginPayload) -> String {
        format!("{:?}", V::from_payload(p))
    }

    #[test]
    fn a_watchdog_reports_silence_and_recovery() {
        let mut a = engine(
            json!({"mode": "watchdog", "timeout": "1m", "group_by": "device", "repeat": true}),
        );
        let now = now_ms();
        assert!(a.process_at(&event("d", 1), None, 0).unwrap().is_empty());
        assert_eq!(a.close_due(now + 30_000).unwrap(), 0);
        assert_eq!(a.close_due(now + 61_000).unwrap(), 1);
        let alarm = a.pending(now + 61_000, 10).unwrap();
        let t = text(&alarm[0].1);
        assert!(
            t.contains(r#"String("timeout")"#) && t.contains(r#"String("d")"#),
            "{t}"
        );
        a.sent(&[alarm[0].0.clone()]).unwrap();
        assert_eq!(a.close_due(now + 125_000).unwrap(), 1, "repeated");
        let out = a.process_at(&event("d", 2), None, 0).unwrap();
        assert!(text(&out[0]).contains(r#"String("recovered")"#));
        assert!(
            a.process_at(&event("d", 3), None, 0).unwrap().is_empty(),
            "once"
        );
    }

    #[test]
    fn a_trigger_sends_now_and_later() {
        let mut a = engine(json!({"mode": "trigger", "duration": "1m"}));
        let now = now_ms();
        assert_eq!(
            a.process_at(&event("d", 1), None, 0).unwrap(),
            [event("d", 1)]
        );
        assert!(
            a.process_at(&event("d", 2), None, 0).unwrap().is_empty(),
            "ignored while waiting"
        );
        assert!(a.pending(now + 30_000, 10).unwrap().is_empty());
        let later = a.pending(now + 61_000, 10).unwrap();
        assert_eq!(later.len(), 1);
        assert_eq!(later[0].1, event("d", 1), "the first event again");
    }

    #[test]
    fn a_trigger_can_send_the_latest_and_extend() {
        let mut a = engine(json!({"mode": "trigger", "duration": "1m", "first": "none",
                                  "second": "last_event", "while_waiting": "extend"}));
        let now = now_ms();
        for n in 1..=3 {
            assert!(a.process_at(&event("d", n), None, 0).unwrap().is_empty());
        }
        let later = a.pending(now + 70_000, 10).unwrap();
        assert_eq!(later.len(), 1, "one, the latest");
        assert_eq!(later[0].1, event("d", 3));

        let mut a = engine(json!({"mode": "trigger", "duration": "1m", "while_waiting": "extend"}));
        a.process_at(&event("d", 1), None, 0).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        a.process_at(&event("d", 2), None, 0).unwrap();
        let later = a.pending(now + 120_000, 10).unwrap();
        assert_eq!(later.len(), 1);
        assert_eq!(later[0].1, event("d", 1), "the first event, moved later");
        assert!(
            later[0].0 > format!("out:{:020}", (now + 60_000) as u64 * 1000),
            "extended"
        );
    }

    #[test]
    fn forms_are_checked() {
        let e =
            generate(&json!({"mode": "trigger", "first": "none", "second": "none"})).unwrap_err();
        assert!(e[0].contains("at least one"), "{e:?}");
        let e = generate(&json!({"mode": "watchdog", "timeout": "soon"})).unwrap_err();
        assert!(e[0].starts_with("timeout"), "{e:?}");
    }
}
