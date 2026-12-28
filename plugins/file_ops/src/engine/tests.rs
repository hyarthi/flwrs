use super::*;
use crate::settings::Form;
use serde_json::{Value as Json, json};

struct Fixture {
    dir: tempfile::TempDir,
    engine: Engine,
}

fn fixture(mut args: Json) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("files")).unwrap();
    args["location"] = json!({"type": "local", "root": dir.path().join("files")});
    args.as_object_mut()
        .unwrap()
        .entry("in_schema")
        .or_insert(json!({"fields": [
            {"key": "name", "type": "STRING"},
            {"key": "data", "type": "BYTES"}
        ]}));
    let settings = Form::parse(&args).unwrap().check().unwrap();
    let (_, output) = crate::configure::schemas(&settings).unwrap();
    let location = settings.location.open(dir.path()).unwrap();
    let engine = Engine::new(location, settings, output, "node-1".into())
        .with_staging(dir.path().join("staging"));
    Fixture { dir, engine }
}

impl Fixture {
    async fn run(&mut self, payload: Json) -> Outcome {
        let schema = &self.engine.settings.in_schema;
        let def = flwrs_plugin::schema::payload::FieldDefinition {
            r#type: flwrs_plugin::schema::payload::field_type::Enum::Object as i32,
            object_fields: schema.fields.clone(),
            ..Default::default()
        };
        let value = flwrs_types::value::from_json(&payload, Some(&def)).unwrap();
        self.engine
            .process(
                value,
                Meta {
                    event_id: "e1",
                    ..Default::default()
                },
            )
            .await
    }

    fn file(&self, key: &str) -> Option<String> {
        std::fs::read_to_string(self.dir.path().join("files").join(key)).ok()
    }
}

fn out(outcome: Outcome) -> Json {
    let Outcome::Out(p) = outcome else {
        panic!("{outcome:?}")
    };
    flwrs_types::json::to_json(&Value::from_payload(&p)).unwrap()
}

#[tokio::test]
async fn writes_reads_lists_copies_moves_and_deletes() {
    let mut f = fixture(json!({"steps": [
        {"op": "write", "path": "in/{name}", "from": "data", "output": "written"},
        {"op": "read", "path": "in/{name}", "output": "text", "as_text": true},
        {"op": "copy", "path": "in/{name}", "to": "copies/{name}", "output": "copy"},
        {"op": "move", "path": "in/{name}", "to": "done/{name}", "if_exists": "unique", "output": "moved"},
        {"op": "list", "path": "", "recursive": true, "include": ["**/*.txt"], "output": "files"},
        {"op": "stat", "path": "done/{name}", "output": "info"},
        {"op": "delete", "path": "copies/{name}", "output": "deleted"},
        {"op": "stat", "path": "copies/{name}", "output": "gone"}
    ]}));
    let o = out(f.run(json!({"name": "a.txt", "data": "hello"})).await);
    assert_eq!(o["written"], "in/a.txt");
    assert_eq!(o["text"], "hello");
    assert_eq!(o["copy"], "copies/a.txt");
    assert_eq!(o["moved"], "done/a.txt");
    let paths: Vec<&str> = o["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, ["copies/a.txt", "done/a.txt"]);
    assert_eq!(o["info"]["size"], 5);
    assert_eq!(o["info"]["name"], "a.txt");
    assert!(o["info"]["modify_time"].is_string());
    assert_eq!(o["deleted"], true);
    assert!(o["gone"].is_null());
    assert_eq!(f.file("done/a.txt").as_deref(), Some("hello"));
    assert!(f.file("copies/a.txt").is_none() && f.file("in/a.txt").is_none());
    assert_eq!(
        std::fs::read_dir(f.dir.path().join("staging"))
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test]
async fn failures_go_by_on_error() {
    let steps = json!([
        {"op": "read", "path": "in/{name}", "output": "content"},
    ]);
    let mut f = fixture(json!({"steps": steps}));
    let Outcome::Refused { message, retry } = f.run(json!({"name": "x"})).await else {
        panic!()
    };
    assert!(
        !retry && message.starts_with("steps[0] (read): "),
        "{message}"
    );
    let mut f = fixture(json!({"steps": steps, "on_error": "emit"}));
    let o = out(f.run(json!({})).await);
    assert!(
        o["file_error"]
            .as_str()
            .unwrap()
            .contains("the event has no name"),
        "{o}"
    );
    let mut f = fixture(json!({"steps": steps, "on_error": "drop"}));
    assert!(matches!(
        f.run(json!({"name": "x"})).await,
        Outcome::Dropped(_)
    ));
    // Not required: null.
    let mut f = fixture(
        json!({"steps": [{"op": "read", "path": "{name}", "output": "c", "required": false}]}),
    );
    assert!(out(f.run(json!({"name": "x"})).await)["c"].is_null());
    // Too large; a file that's there (fail).
    let mut f = fixture(json!({"steps": [
        {"op": "write", "path": "{name}", "from": "data", "if_exists": "fail"},
        {"op": "read", "path": "{name}", "output": "c", "max_bytes": 2}
    ], "on_error": "emit"}));
    let o = out(f.run(json!({"name": "x", "data": "hello"})).await);
    assert!(
        o["file_error"].as_str().unwrap().contains("max_bytes"),
        "{o}"
    );
    let o = out(f.run(json!({"name": "x", "data": "hello"})).await);
    assert!(
        o["file_error"]
            .as_str()
            .unwrap()
            .starts_with("steps[0] (write)"),
        "{o}"
    );
}

#[tokio::test]
async fn too_many_entries() {
    let mut f = fixture(json!({"steps": [
        {"op": "write", "path": "{name}", "from": "data"},
        {"op": "list", "path": "", "output": "l", "max_entries": 1}
    ]}));
    assert!(matches!(
        f.run(json!({"name": "a", "data": ""})).await,
        Outcome::Out(_)
    ));
    let Outcome::Refused { message, .. } = f.run(json!({"name": "b", "data": ""})).await else {
        panic!()
    };
    assert!(message.contains("max_entries"), "{message}");
}

#[tokio::test]
async fn blobs_go_through_the_hub() {
    // binary_as blob: a read makes a blob, which needs the hub (none here:
    // the plugin's stopping, a failure for good).
    let mut f = fixture(json!({"binary_as": "blob", "steps": [
        {"op": "write", "path": "{name}", "from": "data"},
        {"op": "read", "path": "{name}", "output": "content"}
    ]}));
    let Outcome::Refused { message, retry } = f.run(json!({"name": "a", "data": "hi"})).await
    else {
        panic!()
    };
    assert!(
        !retry && message.starts_with("steps[1] (read): blob:"),
        "{message}"
    );
    assert_eq!(f.file("a").as_deref(), Some("hi"));
    // A write from a blob reference reads it through the hub.
    let mut f = fixture(json!({"steps": [
        {"op": "write", "path": "{name}", "from": "data"}
    ]}));
    let payload = Value::Object(vec![
        ("name".into(), Value::String("b".into())),
        (
            "data".into(),
            Value::Blob(flwrs_plugin::schema::payload::BlobRef {
                id: "x".into(),
                size: 2,
                ..Default::default()
            }),
        ),
    ]);
    let Outcome::Refused { message, .. } = f.engine.process(payload, Meta::default()).await else {
        panic!()
    };
    assert!(message.starts_with("steps[0] (write): blob:"), "{message}");
    assert!(f.file("b").is_none());
}
