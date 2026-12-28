//! The engine's outcomes: refusals without a server, and against the
//! `FLWRS_TEST_NATS` server (skipped without one) which failures are worth
//! trying again.

use super::*;
use crate::settings::Form;
use flwrs_plugin_kit::nats::{self as kit, Secrets, TestStreams};
use serde_json::json;

fn payload(fields: serde_json::Value) -> PluginPayload {
    let mut out = vec![];
    for (k, v) in fields.as_object().unwrap() {
        let v = match (k.as_str(), v) {
            ("data", serde_json::Value::String(s)) => Value::Bytes(s.as_bytes().to_vec()),
            (_, serde_json::Value::String(s)) => Value::String(s.clone()),
            (_, serde_json::Value::Number(n)) => Value::U64(n.as_u64().unwrap()),
            _ => panic!("{v}"),
        };
        out.push((k.clone(), v));
    }
    Value::Object(out).into_payload().unwrap()
}

async fn engine(url: &str, args: serde_json::Value) -> Engine {
    let mut args = args;
    args["url"] = json!(url);
    let settings = Form::parse(&args).unwrap().check().unwrap();
    let client = settings
        .connection
        .connect(
            std::path::Path::new("."),
            &Secrets::default(),
            "test",
            kit::Start::Once,
        )
        .await
        .unwrap();
    Engine::new(settings, client, None)
}

#[tokio::test]
async fn subjects_named_by_events_must_be_allowed() {
    // A server that isn't there: refusals come before any sending.
    let settings = Form::parse(&json!({"url": "nats://127.0.0.1:1", "subject": "out.default"}))
        .unwrap()
        .check()
        .unwrap();
    let client = settings
        .connection
        .connect(
            std::path::Path::new("."),
            &Secrets::default(),
            "test",
            kit::Start::Background,
        )
        .await
        .unwrap();
    let e = Engine::new(settings.clone(), client.clone(), None);
    let refused = e
        .deliver("1", &payload(json!({"subject": "other", "data": "x"})))
        .await
        .unwrap_err();
    assert!(
        !refused.retry && refused.message.contains("allowed_subjects"),
        "{refused:?}"
    );
    // The fixed subject: not connected, so worth trying again.
    let later = e
        .deliver("1", &payload(json!({"data": "x"})))
        .await
        .unwrap_err();
    assert!(later.retry, "{later:?}");
    let mut allowing = settings;
    allowing.allowed_subjects = vec!["out.*".into()];
    let e = Engine::new(allowing, client, None);
    let refused = e
        .deliver("1", &payload(json!({"subject": "in.x", "data": "x"})))
        .await
        .unwrap_err();
    assert!(!refused.retry, "{refused:?}");
    let later = e
        .deliver("1", &payload(json!({"subject": "out.x", "data": "x"})))
        .await
        .unwrap_err();
    assert!(later.retry, "{later:?}");
}

#[tokio::test]
async fn blobs_are_read_before_sending() {
    let settings = Form::parse(&json!({
        "url": "nats://127.0.0.1:1", "mode": "object", "bucket": "b", "binary_as": "blob"
    }))
    .unwrap()
    .check()
    .unwrap();
    let client = settings
        .connection
        .connect(
            std::path::Path::new("."),
            &Secrets::default(),
            "test",
            kit::Start::Background,
        )
        .await
        .unwrap();
    let e = Engine::new(settings, client, None);
    let blob = Value::Object(vec![
        ("name".into(), Value::String("o".into())),
        (
            "data".into(),
            Value::Blob(BlobRef {
                id: "b1".into(),
                size: 3,
                ..Default::default()
            }),
        ),
    ])
    .into_payload()
    .unwrap();
    // No hub to read it from (the plugin stopping): refused, never sent empty.
    let refused = e.deliver("1", &blob).await.unwrap_err();
    assert!(
        refused.message.starts_with("data: blob:") && !refused.retry,
        "{refused:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn failures_are_sorted() {
    let Some(url) = kit::test_url() else { return };
    let name = kit::test_name();
    let mut cleanup = TestStreams::new(&url);
    cleanup.add(&name).add(format!("KV_{name}"));
    let js = jetstream::new(async_nats::connect(url.as_str()).await.unwrap());
    js.create_stream(jetstream::stream::Config {
        name: name.clone(),
        subjects: vec![format!("{name}.>")],
        ..Default::default()
    })
    .await
    .unwrap();
    js.create_key_value(jetstream::kv::Config {
        bucket: name.clone(),
        ..Default::default()
    })
    .await
    .unwrap();
    // JetStream: the same event once; a wrong last sequence refused.
    let e = engine(
        &url,
        json!({"mode": "jetstream", "subject": format!("{name}.a")}),
    )
    .await;
    for _ in 0..2 {
        e.deliver("ev1", &payload(json!({"data": "x"})))
            .await
            .unwrap();
    }
    assert_eq!(
        js.get_stream(&name)
            .await
            .unwrap()
            .info()
            .await
            .unwrap()
            .state
            .messages,
        1
    );
    let refused = e
        .deliver(
            "ev2",
            &payload(json!({"data": "y", "expected_last_sequence": 7})),
        )
        .await
        .unwrap_err();
    assert!(!refused.retry, "{refused:?}");
    // KV: create twice refused, an update by revision.
    let e = engine(
        &url,
        json!({"mode": "kv", "bucket": name, "operation": "create"}),
    )
    .await;
    e.deliver("1", &payload(json!({"key": "k", "data": "1"})))
        .await
        .unwrap();
    let refused = e
        .deliver("2", &payload(json!({"key": "k", "data": "2"})))
        .await
        .unwrap_err();
    assert!(!refused.retry, "{refused:?}");
    e.deliver(
        "3",
        &payload(json!({"key": "k", "data": "3", "operation": "update", "revision": 1})),
    )
    .await
    .unwrap();
    let kv = js.get_key_value(&name).await.unwrap();
    assert_eq!(kv.get("k").await.unwrap().unwrap().as_ref(), b"3");
    // A request nobody answers: again later.
    let e = engine(
        &url,
        json!({"mode": "request", "subject": format!("{name}_nobody.x"), "request_timeout_ms": 500}),
    )
    .await;
    let later = e
        .deliver("1", &payload(json!({"data": "x"})))
        .await
        .unwrap_err();
    assert!(later.retry, "{later:?}");
}
