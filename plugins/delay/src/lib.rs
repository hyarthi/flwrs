//! The delay preset: holds events back. Modes: a fixed `delay`, a
//! `rate_limit` (events spaced evenly, or the ones over the limit dropped)
//! and a `debounce` (only the last event of a burst, once it's quiet). Runs
//! the accumulator; [`generate`] turns the node's form into its settings.

use flwrs_accumulator::preset::{Form, Generated};
use serde_json::Value;

/// The accumulator's settings for the form `args`.
pub fn generate(args: &Value) -> Result<Generated, Vec<String>> {
    let mut form = Form::new(args);
    let schema = form.schema("schema");
    let mode = form.choice("mode", &["delay", "rate_limit", "debounce"]);
    let group_by = form.path("group_by", &schema).map(|(p, _)| p);
    let mut generated = Generated {
        input: schema.clone(),
        output: schema,
        ..Default::default()
    };
    match mode {
        "delay" => {
            let delay = form.duration("delay", Some("1s")).unwrap_or(1);
            generated.step = format!("emit_after({delay}, pass_through())\nreturn nil\n");
        }
        "rate_limit" => {
            let rate = form.number("rate", 1, 1, 1_000_000);
            let per = form.duration("per", Some("1s")).unwrap_or(1);
            let over = form.choice("when_over", &["queue", "drop"]);
            generated.key = group_by;
            if over == "drop" {
                // At most `rate` per period, the period starting with its first event.
                generated.step = format!(
                    "local now = time.now()
local s = state
if not s or now - s.start >= {per} then s = {{ start = now, n = 0 }} end
if s.n >= {rate} then return s end
s.n = s.n + 1
return s, pass_through()
"
                );
                generated.idle_ttl = Some(per);
            } else {
                // Spaced `per / rate` apart; the state is the next free slot.
                let max = form.number("max_queued", 1_000, 1, 1_000_000);
                let gap = per as f64 / rate as f64;
                generated.step = format!(
                    "local now = time.now()
local slot = state or now
if slot <= now then return now + {gap:?}, pass_through() end
if (slot - now) / {gap:?} > {max} then return state end
emit_at(math.ceil(slot), pass_through())
return slot + {gap:?}
"
                );
                generated.idle_ttl = Some((gap * (max as f64 + 1.0)).ceil() as i64);
            }
        }
        _ => {
            let quiet = form.duration("quiet", Some("1s")).unwrap_or(1);
            generated.key = group_by;
            // The state is the waiting event's id: each event replaces it.
            generated.step = format!("cancel(state)\nreturn emit_after({quiet}, pass_through())\n");
            generated.idle_ttl = Some(quiet * 2);
        }
    }
    form.finish(generated)
}

#[cfg(test)]
mod tests {
    use super::*;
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

    fn engine(args: Value) -> flwrs_accumulator::engine::Accumulator {
        let values = generate(&args).unwrap().values("delay").unwrap();
        flwrs_accumulator::preset::engine_for(&values).unwrap()
    }

    fn n_of(p: &PluginPayload) -> Option<V> {
        match V::from_payload(p) {
            V::Object(fields) => fields.into_iter().find(|(k, _)| k == "n").map(|(_, v)| v),
            _ => None,
        }
    }

    #[test]
    fn delays_each_event() {
        let mut a = engine(json!({"delay": "1m"}));
        let now = now_ms();
        assert!(a.process_at(&event("d", 1), None, 0).unwrap().is_empty());
        assert!(a.pending(now + 50_000, 10).unwrap().is_empty());
        let out = a.pending(now + 70_000, 10).unwrap();
        assert_eq!(out[0].1, event("d", 1), "passed through as it was");
    }

    #[test]
    fn rate_limits_drop_or_space_events() {
        let mut a = engine(
            json!({"mode": "rate_limit", "rate": 2, "per": "1m", "when_over": "drop", "group_by": "device"}),
        );
        let passed: Vec<usize> = (0..4)
            .map(|n| a.process_at(&event("d", n), None, 0).unwrap().len())
            .collect();
        assert_eq!(passed, [1, 1, 0, 0]);
        assert_eq!(
            a.process_at(&event("other", 9), None, 0).unwrap().len(),
            1,
            "per group"
        );

        let mut a = engine(json!({"mode": "rate_limit", "rate": 1, "per": "10s", "max_queued": 2}));
        let now = now_ms();
        let direct: Vec<usize> = (0..5)
            .map(|n| a.process_at(&event("d", n), None, 0).unwrap().len())
            .collect();
        assert_eq!(direct, [1, 0, 0, 0, 0], "the first goes at once");
        let queued = a.pending(now + 100_000, 10).unwrap();
        assert_eq!(
            queued.iter().map(|(_, p)| n_of(p)).collect::<Vec<_>>(),
            [Some(V::I64(1)), Some(V::I64(2))],
            "two queued 10 s apart, the rest dropped"
        );
        assert!(
            a.pending(now + 5_000, 10).unwrap().is_empty(),
            "not before their slots"
        );
    }

    #[test]
    fn debounces_bursts() {
        let mut a = engine(json!({"mode": "debounce", "quiet": "30s", "group_by": "device"}));
        let now = now_ms();
        for n in 0..3 {
            a.process_at(&event("d", n), None, 0).unwrap();
        }
        a.process_at(&event("e", 7), None, 0).unwrap();
        let out = a.pending(now + 60_000, 10).unwrap();
        let mut ns: Vec<_> = out.iter().map(|(_, p)| n_of(p)).collect();
        ns.sort_by_key(|v| format!("{v:?}"));
        assert_eq!(
            ns,
            [Some(V::I64(2)), Some(V::I64(7))],
            "the last of each group's burst"
        );
    }

    #[test]
    fn forms_are_checked() {
        let e =
            generate(&json!({"mode": "sometimes", "delay": "0s", "rate": 0, "group_by": "a..b"}))
                .unwrap_err();
        assert!(e.iter().any(|e| e.starts_with("mode")), "{e:?}");
        let e = generate(&json!({"mode": "rate_limit", "rate": 0, "per": "x"})).unwrap_err();
        assert_eq!(e.len(), 2, "{e:?}");
        let e = generate(&json!({
            "mode": "debounce", "group_by": "site",
            "schema": {"fields": [{"key": "device", "type": "STRING"}]}
        }))
        .unwrap_err();
        assert!(e[0].starts_with("group_by"), "{e:?}");
    }
}
