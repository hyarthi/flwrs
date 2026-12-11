//! Avro and Protobuf through a schema registry: a mock with the Confluent
//! REST API in the test process, the node built as the plugin builds it
//! (settings, configurator, engine).

use crate::configure;
use crate::engine::{Engine, Outcome};
use crate::settings::Form;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use flwrs_plugin::schema::payload::PluginPayload;
use flwrs_types::value::Value;
use parking_lot::Mutex;
use serde_json::{Value as J, json};
use std::sync::Arc;

#[derive(Clone)]
struct Entry {
    id: u32,
    subject: String,
    version: u32,
    schema: String,
    schema_type: Option<&'static str>,
    references: J,
}

#[derive(Clone, Default)]
struct Mock {
    entries: Arc<Mutex<Vec<Entry>>>,
    by_id_calls: Arc<Mutex<u32>>,
}

impl Mock {
    fn add(
        &self,
        subject: &str,
        schema: &str,
        schema_type: Option<&'static str>,
        references: J,
    ) -> u32 {
        let mut entries = self.entries.lock();
        let id = entries.len() as u32 + 1;
        let version = entries.iter().filter(|e| e.subject == subject).count() as u32 + 1;
        entries.push(Entry {
            id,
            subject: subject.into(),
            version,
            schema: schema.into(),
            schema_type,
            references,
        });
        id
    }
}

fn not_found(message: &str) -> (StatusCode, Json<J>) {
    (
        StatusCode::NOT_FOUND,
        Json(json!({"error_code": 40403, "message": message})),
    )
}

fn answer(e: &Entry) -> J {
    let mut out = json!({"id": e.id, "subject": e.subject, "version": e.version, "schema": e.schema, "references": e.references});
    if let Some(t) = e.schema_type {
        out["schemaType"] = json!(t);
    }
    out
}

/// Serves the mock on a thread of its own; its base URL.
fn serve(mock: Mock) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route(
            "/schemas/ids/{id}",
            get(|State(m): State<Mock>, Path(id): Path<u32>| async move {
                *m.by_id_calls.lock() += 1;
                match m.entries.lock().iter().find(|e| e.id == id) {
                    Some(e) => (StatusCode::OK, Json(answer(e))),
                    None => not_found("Schema not found"),
                }
            }),
        )
        .route(
            "/subjects/{subject}/versions/{version}",
            get(|State(m): State<Mock>, Path((subject, version)): Path<(String, String)>| async move {
                let entries = m.entries.lock();
                let found = entries
                    .iter()
                    .filter(|e| e.subject == subject)
                    .filter(|e| version == "latest" || e.version.to_string() == version)
                    .max_by_key(|e| e.version);
                match found {
                    Some(e) => (StatusCode::OK, Json(answer(e))),
                    None => not_found("Subject not found"),
                }
            }),
        )
        .route(
            "/subjects/{subject}",
            post(|State(m): State<Mock>, Path(subject): Path<String>, Json(body): Json<J>| async move {
                let entries = m.entries.lock();
                match entries
                    .iter()
                    .find(|e| e.subject == subject && e.schema == body["schema"].as_str().unwrap_or_default())
                {
                    Some(e) => (StatusCode::OK, Json(answer(e))),
                    None => not_found("Schema not found"),
                }
            }),
        )
        .route(
            "/subjects/{subject}/versions",
            post(|State(m): State<Mock>, Path(subject): Path<String>, Json(body): Json<J>| async move {
                let text = body["schema"].as_str().unwrap_or_default().to_string();
                let kind = body["schemaType"].as_str().map(|_| "PROTOBUF");
                let existing = m
                    .entries
                    .lock()
                    .iter()
                    .find(|e| e.subject == subject && e.schema == text)
                    .map(|e| e.id);
                let id = existing.unwrap_or_else(|| m.add(&subject, &text, kind, json!([])));
                (StatusCode::OK, Json(json!({"id": id})))
            }),
        )
        .with_state(mock);
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            axum::serve(listener, app).await.unwrap();
        });
    });
    url
}

/// A node: its settings configured (uploads in `files`) and its engine.
fn node(args: J, files: &[(&str, &str)]) -> Result<(Engine, J), Vec<String>> {
    let dir = tempfile::tempdir().unwrap();
    for (name, text) in files {
        std::fs::write(dir.path().join(name), text).unwrap();
    }
    let (values, _) = configure::configure(&args, dir.path())?;
    let settings = Form::parse(&args)?.check_in(dir.path())?;
    let (input, output) = configure::schemas(&settings, dir.path(), &mut vec![])?;
    Ok((
        Engine::new(settings, &input, output).unwrap(),
        values["schemas"].clone(),
    ))
}

fn event(fields: Vec<(&str, Value)>) -> PluginPayload {
    Value::Object(
        fields
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    )
    .into_payload()
    .unwrap()
}

fn plain(outcome: &Outcome) -> Vec<J> {
    outcome
        .outputs
        .iter()
        .map(|p| flwrs_types::json::to_json(&Value::from_payload(p)).unwrap())
        .collect()
}

fn document(outcome: &Outcome) -> Vec<u8> {
    let Value::Object(fields) = Value::from_payload(&outcome.outputs[0]) else {
        panic!()
    };
    match &fields[0].1 {
        Value::Bytes(b) => b.clone(),
        other => panic!("{other:?}"),
    }
}

const READING_V1: &str = r#"{"type":"record","name":"Reading","fields":[{"name":"id","type":"long"},{"name":"temp","type":"double"}]}"#;
const READING_V2: &str = r#"{"type":"record","name":"Reading","fields":[{"name":"id","type":"long"},{"name":"temp","type":"double"},{"name":"unit","type":"string","default":"C"}]}"#;

#[test]
fn avro_through_a_subject_and_by_id() {
    let mock = Mock::default();
    let v1 = mock.add("readings-value", READING_V1, None, json!([]));
    let url = serve(mock.clone());
    let registry = json!({"url": url, "subject": "readings-value"});

    // The registry's schema types an encoding node.
    let (encode, schemas) = node(
        json!({"format": "avro", "mode": "encode", "avro": {"framing": "confluent"}, "registry": registry}),
        &[],
    )
    .unwrap();
    assert_eq!(
        schemas["in"]["fields"][1],
        json!({"key": "temp", "type": "F64"})
    );
    let reading = event(vec![("id", Value::I64(1)), ("temp", Value::F64(21.5))]);
    let bytes = document(&encode.process(&reading).unwrap());
    assert_eq!(bytes[..5], [0, 0, 0, 0, v1 as u8]);

    // A decoding node with a newer schema of its own: the old message is
    // read as it (defaults filled in), and the writer schema fetched once.
    let (decode, schemas) = node(
        json!({"format": "avro", "avro": {"framing": "confluent", "schema": READING_V2},
               "registry": {"url": url}}),
        &[],
    )
    .unwrap();
    assert_eq!(schemas["out"]["fields"].as_array().unwrap().len(), 3);
    for _ in 0..3 {
        let out = decode
            .process(&event(vec![("data", Value::Bytes(bytes.clone()))]))
            .unwrap();
        assert_eq!(plain(&out), [json!({"id": 1, "temp": 21.5, "unit": "C"})]);
    }
    assert_eq!(*mock.by_id_calls.lock(), 1);

    // An unknown id isn't worth a retry.
    let mut unknown = bytes.clone();
    unknown[4] = 99;
    let e = decode
        .process(&event(vec![("data", Value::Bytes(unknown))]))
        .unwrap_err();
    assert!(!e.retry && e.message.contains("404"), "{e:?}");
}

#[test]
fn avro_lookup_and_auto_register() {
    let mock = Mock::default();
    let url = serve(mock.clone());
    let args = |auto: bool| {
        json!({"format": "avro", "mode": "encode", "on_error": "emit",
               "avro": {"framing": "confluent", "schema": READING_V2},
               "registry": {"url": url, "subject": "r-value", "auto_register": auto}})
    };
    let reading = event(vec![
        ("id", Value::I64(2)),
        ("temp", Value::F64(1.0)),
        ("unit", Value::String("F".into())),
    ]);
    // Not registered: refused, emitted as an error (not a retry).
    let (node1, _) = node(args(false), &[]).unwrap();
    let out = node1.process(&reading).unwrap();
    assert!(
        plain(&out)[0]["error"]
            .as_str()
            .unwrap()
            .contains("isn't registered"),
        "{:?}",
        plain(&out)
    );
    // Registered on first use, then looked up by the other node.
    let (node2, _) = node(args(true), &[]).unwrap();
    let bytes = document(&node2.process(&reading).unwrap());
    let (node3, _) = node(args(false), &[]).unwrap();
    assert_eq!(document(&node3.process(&reading).unwrap()), bytes);
    assert_eq!(mock.entries.lock().len(), 1);
}

#[test]
fn protobuf_with_references() {
    let common = "syntax = \"proto3\";\npackage shop;\nmessage Money { string currency = 1; sint64 cents = 2; }\n";
    let order = "syntax = \"proto3\";\npackage shop;\nimport \"common.proto\";\nmessage Order { int64 id = 1; Money total = 2; message Line { string sku = 1; } repeated Line lines = 3; }\n";
    let mock = Mock::default();
    mock.add("common", common, Some("PROTOBUF"), json!([]));
    mock.add(
        "orders-value",
        order,
        Some("PROTOBUF"),
        json!([{"name": "common.proto", "subject": "common", "version": 1}]),
    );
    let url = serve(mock);
    // The writer has the .proto files; its schema is looked up by text.
    let (encode, _) = node(
        json!({"format": "protobuf", "mode": "encode", "protobuf": {"framing": "confluent", "proto": order},
               "proto_files": ["common.proto"], "registry": {"url": url, "subject": "orders-value"}}),
        &[("common.proto", common)],
    )
    .unwrap();
    let value =
        json!({"id": 5, "total": {"currency": "EUR", "cents": -350}, "lines": [{"sku": "tea"}]});
    let input = flwrs_types::value::from_json(&value, None).unwrap();
    let Value::Object(fields) = input else {
        panic!()
    };
    let bytes = document(
        &encode
            .process(&Value::Object(fields).into_payload().unwrap())
            .unwrap(),
    );
    assert_eq!(bytes[..6], [0, 0, 0, 0, 2, 0]);
    // The reader has only the registry: the schema and its reference are
    // fetched, the message found by its indexes, its fields typed by the
    // subject's latest version.
    let (decode, schemas) = node(
        json!({"format": "protobuf", "protobuf": {"framing": "confluent"},
               "registry": {"url": url, "subject": "orders-value"}}),
        &[],
    )
    .unwrap();
    assert_eq!(schemas["out"]["fields"][1]["type"], "OBJECT");
    let out = decode
        .process(&event(vec![("data", Value::Bytes(bytes))]))
        .unwrap();
    assert_eq!(plain(&out), [value]);
}

#[test]
fn a_registry_out_of_reach_is_retried() {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let (decode, _) = node(
        json!({"format": "avro", "on_error": "emit", "record_schema": {"fields": [{"key": "id", "type": "I64"}]},
               "avro": {"framing": "confluent"},
               "registry": {"url": format!("http://127.0.0.1:{port}"), "timeout_ms": 2000}}),
        &[],
    )
    .unwrap();
    let e = decode
        .process(&event(vec![("data", Value::Bytes(vec![0, 0, 0, 0, 1, 2]))]))
        .unwrap_err();
    assert!(e.retry, "{e:?}");
    // Settings the registry refuses up front.
    let e = node(
        json!({"format": "avro", "registry": {"url": "ftp://x"}}),
        &[],
    )
    .err()
    .unwrap();
    assert!(e[0].contains("isn't an http(s) URL"), "{e:?}");
    let e = node(
        json!({"format": "csv", "registry": {"url": "http://x"}}),
        &[],
    )
    .err()
    .unwrap();
    assert_eq!(e, ["registry: for the avro and protobuf formats"]);
    let e = node(
        json!({"format": "avro", "registry": {"url": "http://x", "auth": "bearer"}}),
        &[],
    )
    .err()
    .unwrap();
    assert_eq!(e, ["registry_secret: the registry's auth needs it"]);
}
