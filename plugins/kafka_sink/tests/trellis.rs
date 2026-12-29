//! The Kafka sink checked with trellis: the protocol audit, and with
//! brokers (`FLWRS_TEST_KAFKA`, `host:port`; skipped otherwise) events
//! written as records (read back here), values given as blobs, in
//! transactions, and encoded by the codec. Each test makes its own `test_<ulid>` topic, deleted when it ends.

use flwrs_plugin_kit::kafka::test_bootstrap;
use flwrs_plugin_kit::kafka::testing::{Topic, read};
use flwrs_trellis::{Audit, Outcome, Target, Tester};
use std::path::Path;
use std::time::Duration;

fn target() -> Target {
    Target::from_package(Path::new(env!("CARGO_MANIFEST_DIR")))
        .unwrap()
        .with_executable(env!("CARGO_BIN_EXE_flwrs-kafka-sink"))
        .with_configurator_executable(env!("CARGO_BIN_EXE_flwrs-kafka-sink-config"))
}

async fn run(file: &str, bootstrap: &str, topic: &Topic) {
    let mut tester = Tester::new(target())
        .var("bootstrap", bootstrap.to_string())
        .var("topic", topic.name.clone());
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/trellis")
        .join(file);
    let result = tester.run_file(&path).await;
    assert_eq!(
        result.outcome,
        Outcome::Pass,
        "{}",
        flwrs_trellis::testing::report(std::slice::from_ref(&result))
    );
}

fn text(b: &Option<bytes::Bytes>) -> Option<&str> {
    b.as_deref().map(|b| std::str::from_utf8(b).unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn follows_the_plugin_protocol() {
    let (args, _topic) = match test_bootstrap() {
        Some(bootstrap) => {
            let topic = Topic::new(&bootstrap, 1).await;
            let args = serde_json::json!({"bootstrap": bootstrap, "topic": topic.name});
            (args, Some(topic))
        }
        // No brokers: the protocol alone (events refused, retryable).
        None => (
            serde_json::json!({"bootstrap": "127.0.0.1:1", "topic": "orders"}),
            None,
        ),
    };
    let target = target().with_launch_args(args).unwrap();
    let results = Audit::new(target).run().await;
    assert!(
        results
            .iter()
            .all(|r| !matches!(r.outcome, Outcome::Fail(_))),
        "{}",
        flwrs_trellis::report(&results)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn events_become_records() {
    let Some(bootstrap) = test_bootstrap() else {
        eprintln!("FLWRS_TEST_KAFKA isn't set: skipped");
        return;
    };
    let topic = Topic::new(&bootstrap, 1).await;
    run("records.test.toml", &bootstrap, &topic).await;
    let records = read(&bootstrap, &topic.name, 3, Duration::from_secs(20)).await;
    assert_eq!(records.len(), 3, "{records:?}");
    let first = &records[0];
    assert_eq!(
        (text(&first.key), text(&first.value)),
        (Some("k1"), Some("v1"))
    );
    let headers: Vec<(String, Option<&str>)> = first
        .headers
        .iter()
        .map(|(k, v)| (k.to_string(), v.map(|v| std::str::from_utf8(v).unwrap())))
        .collect();
    // Its own, then the trace it's sent on with (`trace` in the test file).
    assert_eq!(
        headers[..2],
        [("h".to_string(), Some("1")), ("h".to_string(), Some("2"))]
    );
    assert_eq!((headers.len(), &*headers[2].0), (3, "traceparent"));
    let traceparent = headers[2].1.unwrap();
    assert!(
        traceparent.starts_with("00-4bf92f3577b34da6a3ce929d0e0e4736-"),
        "{traceparent}"
    );
    // 2026-01-02T03:04:05Z
    assert_eq!(first.timestamp, 1_767_323_045_000);
    assert_eq!(
        (text(&records[1].key), text(&records[1].value)),
        (Some("k2"), Some("v2"))
    );
    assert_eq!(
        (text(&records[2].key), records[2].value.as_ref()),
        (Some("k1"), None)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn values_may_be_blobs() {
    let Some(bootstrap) = test_bootstrap() else {
        eprintln!("FLWRS_TEST_KAFKA isn't set: skipped");
        return;
    };
    let topic = Topic::new(&bootstrap, 1).await;
    run("blob.test.toml", &bootstrap, &topic).await;
    let records = read(&bootstrap, &topic.name, 2, Duration::from_secs(20)).await;
    assert_eq!(records.len(), 2, "{records:?}");
    assert_eq!(records[0].value.as_deref(), Some(&[0u8, 1, 254, 255][..]));
    assert_eq!(
        (text(&records[1].key), records[1].value.as_ref()),
        (Some("b1"), None)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn transactions_commit_the_events() {
    let Some(bootstrap) = test_bootstrap() else {
        eprintln!("FLWRS_TEST_KAFKA isn't set: skipped");
        return;
    };
    let topic = Topic::new(&bootstrap, 1).await;
    run("transactional.test.toml", &bootstrap, &topic).await;
    let records = read(&bootstrap, &topic.name, 3, Duration::from_secs(20)).await;
    let values: Vec<_> = records.iter().map(|r| text(&r.value)).collect();
    assert_eq!(values, [Some("t1"), Some("t2"), Some("t3")]);
}

#[tokio::test(flavor = "multi_thread")]
async fn values_are_encoded() {
    let Some(bootstrap) = test_bootstrap() else {
        eprintln!("FLWRS_TEST_KAFKA isn't set: skipped");
        return;
    };
    let topic = Topic::new(&bootstrap, 1).await;
    run("codec.test.toml", &bootstrap, &topic).await;
    let records = read(&bootstrap, &topic.name, 1, Duration::from_secs(20)).await;
    assert_eq!(records.len(), 1);
    let value: serde_json::Value =
        serde_json::from_slice(records[0].value.as_deref().unwrap()).unwrap();
    assert_eq!(value, serde_json::json!({"n": 7, "name": "seven"}));
    assert_eq!(text(&records[0].key), Some("k"));
}

/// The configurator types the value by the codec's record schema (or as a
/// blob reference with `binary_as: blob`), and
/// leaves the topic out when it's fixed; the pre-flight check finds a
/// missing topic (permanent) and no brokers (retryable).
#[tokio::test(flavor = "multi_thread")]
async fn the_configurator_types_and_checks() {
    let codec = serde_json::json!({
        "bootstrap": "127.0.0.1:1", "topic": "orders",
        "codec": {"format": "json", "record_schema": {"fields": [{"key": "n", "type": "I64"}]}}
    });
    let values = target().configure(&codec).unwrap().values;
    let fields = values["in_schema"]["fields"].as_array().unwrap();
    assert!(fields.iter().all(|f| f["key"] != "topic"), "{fields:?}");
    let value = fields.iter().find(|f| f["key"] == "value").unwrap();
    assert_eq!(value["type"], "OBJECT", "{value}");
    let blob = serde_json::json!({"bootstrap": "127.0.0.1:1", "binary_as": "blob"});
    let values = target().configure(&blob).unwrap().values;
    let fields = values["in_schema"]["fields"].as_array().unwrap();
    let value = fields.iter().find(|f| f["key"] == "value").unwrap();
    assert_eq!(value["type"], "BLOB_REF", "{value}");
    let unreachable = target().preflight(&codec).unwrap();
    assert!(
        !unreachable.problems.is_empty() && unreachable.problems.iter().all(|p| p.retryable),
        "{unreachable:?}"
    );
    let Some(bootstrap) = test_bootstrap() else {
        return;
    };
    let missing = serde_json::json!({"bootstrap": bootstrap, "topic": "test_missing_topic"});
    let answer = target().preflight(&missing).unwrap();
    assert!(
        answer
            .problems
            .iter()
            .any(|p| !p.retryable && p.message.contains("doesn't exist")),
        "{answer:?}"
    );
}
