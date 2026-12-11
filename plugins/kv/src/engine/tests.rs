use super::*;
use crate::configure::schemas;
use crate::settings::Form;
use flwrs_plugin_kit::kv::sqlite::SqliteKv;
use serde_json::json;

fn engine(dir: &std::path::Path, mut args: Json) -> Engine {
    if args.get("backend").is_none() {
        args["backend"] = json!({"type": "sqlite"});
    }
    let settings = Form::parse(&args).unwrap().check().unwrap();
    let (_, out) = schemas(&settings).unwrap();
    let kv = SqliteKv::open(&dir.join("kv.db"), Default::default()).unwrap();
    Engine::new(Box::new(kv), settings, out)
}

fn payload(j: Json, schema: &Json) -> Value {
    let schema = flwrs_plugin::schema::rules::parse_json(&schema.to_string()).unwrap();
    coerce_payload(from_json(&j, None).unwrap(), &schema).unwrap()
}

fn out(o: Outcome) -> Json {
    match o {
        Outcome::Out(p) => flwrs_types::json::to_json(&Value::from_payload(&p)).unwrap(),
        other => panic!("{other:?}"),
    }
}

fn in_schema() -> Json {
    json!({"fields": [
        {"key": "device", "type": "STRING"},
        {"key": "temp", "type": "F64"},
        {"key": "n", "type": "I64"}
    ]})
}

#[test]
fn counts_and_remembers_exactly_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = engine(
        dir.path(),
        json!({
            "in_schema": in_schema(),
            "steps": [
                {"op": "get", "key": "last:{device}", "output": "previous", "encoding": "number"},
                {"op": "set", "key": "last:{device}", "from": "temp", "encoding": "number"},
                {"op": "incr", "key": "count:{device}", "output": "count", "by_field": "n"},
                {"op": "set", "key": "first:{device}", "value": "seen", "encoding": "string", "when": "if_absent", "output": "first"}
            ]
        }),
    );
    let p = |t: f64| payload(json!({"device": "a", "temp": t, "n": 2}), &in_schema());
    assert_eq!(
        out(e.process(p(20.5), "e1")),
        json!({"device": "a", "temp": 20.5, "n": 2, "previous": null, "count": 2, "first": true})
    );
    let second = out(e.process(p(21.0), "e2"));
    assert_eq!(second["previous"], json!(20.5));
    assert_eq!(second["count"], json!(4));
    assert_eq!(second["first"], json!(false));
    // A redelivery of e2 changes nothing and answers the same.
    assert_eq!(
        out(e.process(p(99.0), "e2")),
        json!({"device": "a", "temp": 99.0, "n": 2, "previous": 20.5, "count": 4, "first": false})
    );
    assert_eq!(out(e.process(p(22.0), "e3"))["count"], json!(6));
}

#[test]
fn json_values_and_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let reading = json!({"type": "OBJECT", "object_fields": [{"key": "temp", "type": "F64"}, {"key": "device", "type": "STRING"}]});
    let mut e = engine(
        dir.path(),
        json!({
            "in_schema": in_schema(),
            "steps": [
                {"op": "get", "key": "r:{device}", "output": "before", "schema": reading, "default": {"temp": 0.0, "device": "none"}},
                {"op": "set", "key": "r:{device}", "from": ".", "ttl": "1h"},
                {"op": "get", "key": "r:{device}", "output": "after", "schema": reading}
            ]
        }),
    );
    let o = out(e.process(
        payload(json!({"device": "b", "temp": 1.5, "n": 1}), &in_schema()),
        "e1",
    ));
    assert_eq!(o["before"], json!({"temp": 0.0, "device": "none"}));
    assert_eq!(o["after"], json!({"temp": 1.5, "device": "b"}));
}

#[test]
fn stopping_by_policy() {
    let dir = tempfile::tempdir().unwrap();
    let steps = json!([
        {"op": "get", "key": "known:{device}", "output": "known", "encoding": "string", "required": true},
        {"op": "incr", "key": "hits:{device}", "output": "hits"}
    ]);
    let p = payload(json!({"device": "x", "temp": 1.0, "n": 1}), &in_schema());
    let mut nack = engine(
        dir.path(),
        json!({"in_schema": in_schema(), "steps": steps}),
    );
    assert!(
        matches!(nack.process(p.clone(), "e1"), Outcome::Refused { retry: false, ref message } if message.contains("missing"))
    );
    let mut drop = engine(
        dir.path(),
        json!({"in_schema": in_schema(), "steps": steps, "on_stopped": "drop"}),
    );
    assert!(matches!(drop.process(p.clone(), "e2"), Outcome::Dropped(_)));
    let mut emit = engine(
        dir.path(),
        json!({"in_schema": in_schema(), "steps": steps, "on_stopped": "emit"}),
    );
    let o = out(emit.process(p.clone(), "e3"));
    assert!(
        o["kv_error"].as_str().unwrap().contains("known:x: missing"),
        "{o}"
    );
    assert!(o.get("hits").is_none());
    // A missing key field stops it before anything runs.
    let o = out(emit.process(payload(json!({"temp": 1.0}), &in_schema()), "e4"));
    assert!(o["kv_error"].as_str().unwrap().contains("no device"), "{o}");
}

#[test]
fn a_backend_failure_is_retryable() {
    let dir = tempfile::tempdir().unwrap();
    let args = json!({
        "backend": {"type": "redis", "urls": ["redis://127.0.0.1:1"], "timeout_ms": 300},
        "in_schema": in_schema(),
        "steps": [{"op": "exists", "key": "k", "output": "k"}]
    });
    let settings = Form::parse(&args).unwrap().check().unwrap();
    let (_, out) = schemas(&settings).unwrap();
    let kv = settings
        .backend
        .open(dir.path(), Default::default())
        .unwrap();
    let mut e = Engine::new(kv, settings, out);
    let p = payload(json!({"device": "x"}), &in_schema());
    assert!(matches!(
        e.process(p, "e1"),
        Outcome::Refused { retry: true, .. }
    ));
}
