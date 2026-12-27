//! The NATS source checked with trellis: the protocol audit (with a server
//! only, events too), and with the `FLWRS_TEST_NATS` server (skipped
//! without): core subjects in a queue group, a JetStream consumer whose
//! message waits for the hub across a restart, KV changes (also going on
//! from a place kept by the server or in a database), objects and a codec. Each test makes its own subjects, streams and buckets, deleted
//! when it ends.

use flwrs_plugin_kit::nats::async_nats::{self, HeaderMap, jetstream};
use flwrs_plugin_kit::nats::{TestStreams, test_name, test_url};
use flwrs_trellis::{Audit, Outcome, StimulusCtx, Target, Tester};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

fn target() -> Target {
    Target::from_package(Path::new(env!("CARGO_MANIFEST_DIR")))
        .unwrap()
        .with_executable(env!("CARGO_BIN_EXE_flwrs-nats-source"))
        .with_configurator_executable(env!("CARGO_BIN_EXE_flwrs-nats-source-config"))
}

type Step = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;

/// A stimulus running `publish(n)` for n = 1, 2, … (the first after `wait`:
/// core subscriptions miss what comes before them).
fn stimulus(
    wait: Duration,
    publish: impl Fn(u32) -> Step + Send + Sync + 'static,
) -> impl flwrs_trellis::stimulus::Stimulus {
    let n = Arc::new(AtomicU32::new(0));
    let publish = Arc::new(publish);
    move |_: StimulusCtx| {
        let n = n.fetch_add(1, Ordering::SeqCst) + 1;
        let publish = publish.clone();
        Box::pin(async move {
            if n == 1 {
                tokio::time::sleep(wait).await;
            }
            publish(n).await?;
            Ok(None)
        })
    }
}

async fn client(url: &str) -> async_nats::Client {
    async_nats::connect(url).await.unwrap()
}

async fn run(file: &str, tester: Tester) {
    let mut tester = tester;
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

/// Core publishes of `m<n>` on `<subject>.<n>`, with a header.
fn core_publisher(url: &str, subject: &str) -> impl flwrs_trellis::stimulus::Stimulus + use<> {
    let (url, subject) = (url.to_string(), subject.to_string());
    stimulus(Duration::from_millis(1000), move |n| {
        let (url, subject) = (url.clone(), subject.clone());
        Box::pin(async move {
            let client = client(&url).await;
            let mut headers = HeaderMap::new();
            headers.insert("trace", format!("t{n}").as_str());
            client
                .publish_with_headers(format!("{subject}.{n}"), headers, format!("m{n}").into())
                .await
                .map_err(|e| e.to_string())?;
            client.flush().await.map_err(|e| e.to_string())
        })
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn follows_the_plugin_protocol() {
    let results = match test_url() {
        Some(url) => {
            let subject = test_name();
            let args = serde_json::json!({ "url": url, "subjects": [format!("{subject}.>")] });
            let target = target().with_launch_args(args).unwrap();
            Audit::new(target)
                .stimulus(core_publisher(&url, &subject))
                .run()
                .await
        }
        None => {
            let args: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(
                    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/trellis/audit.json"),
                )
                .unwrap(),
            )
            .unwrap();
            Audit::new(target().with_launch_args(args).unwrap())
                .run()
                .await
        }
    };
    assert!(
        // Without a server, the cases needing events are skipped.
        results
            .iter()
            .all(|r| !matches!(r.outcome, Outcome::Fail(_))),
        "{}",
        flwrs_trellis::report(&results)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn core_messages_in_a_queue_group() {
    let Some(url) = test_url() else { return };
    let subject = test_name();
    run(
        "core.test.toml",
        Tester::new(target())
            .var("url", &url)
            .var("subject", &subject)
            .stimulus(core_publisher(&url, &subject)),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn core_data_decoded_by_a_codec() {
    let Some(url) = test_url() else { return };
    let subject = test_name();
    let publisher = {
        let (url, subject) = (url.clone(), subject.clone());
        stimulus(Duration::from_millis(1000), move |n| {
            let (url, subject) = (url.clone(), subject.clone());
            Box::pin(async move {
                let client = client(&url).await;
                let body = match n {
                    1 => format!(r#"{{"id": {n}, "name": "sensor {n}"}}"#),
                    _ => "not json".to_string(),
                };
                client
                    .publish(format!("{subject}.x"), body.into())
                    .await
                    .map_err(|e| e.to_string())?;
                client.flush().await.map_err(|e| e.to_string())
            })
        })
    };
    run(
        "codec.test.toml",
        Tester::new(target())
            .var("url", &url)
            .var("subject", &subject)
            .stimulus(publisher),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn jetstream_messages_wait_for_the_hub() {
    let Some(url) = test_url() else { return };
    let stream = test_name();
    let mut cleanup = TestStreams::new(&url);
    cleanup.add(&stream);
    let js = jetstream::new(client(&url).await);
    js.create_stream(jetstream::stream::Config {
        name: stream.clone(),
        subjects: vec![format!("{stream}.>")],
        ..Default::default()
    })
    .await
    .unwrap();
    let publisher = {
        let (js, stream) = (js.clone(), stream.clone());
        stimulus(Duration::ZERO, move |n| {
            let (js, stream) = (js.clone(), stream.clone());
            Box::pin(async move {
                js.publish(format!("{stream}.{n}"), format!("m{n}").into())
                    .await
                    .map_err(|e| e.to_string())?
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            })
        })
    };
    run(
        "jetstream.test.toml",
        Tester::new(target())
            .var("url", &url)
            .var("stream", &stream)
            .stimulus(publisher),
    )
    .await;
    // The first message acknowledged once the hub had it (the second's
    // acknowledgement may not have been sent when the plugin was stopped).
    let mut consumer: jetstream::consumer::PullConsumer = js
        .get_consumer_from_stream("flwrs-jetstream", &stream)
        .await
        .unwrap();
    let info = consumer.info().await.unwrap();
    assert!(info.ack_floor.stream_sequence >= 1, "{info:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn kv_changes() {
    let Some(url) = test_url() else { return };
    let bucket = test_name();
    let mut cleanup = TestStreams::new(&url);
    cleanup.add(format!("KV_{bucket}"));
    let js = jetstream::new(client(&url).await);
    let kv = js
        .create_key_value(jetstream::kv::Config {
            bucket: bucket.clone(),
            ..Default::default()
        })
        .await
        .unwrap();
    kv.put("config.a", "old".into()).await.unwrap();
    kv.put("config.a", "1".into()).await.unwrap();
    let publisher = stimulus(Duration::ZERO, move |n| {
        let kv = kv.clone();
        Box::pin(async move {
            match n {
                1 => kv
                    .put("config.b", "2".into())
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string()),
                _ => kv.delete("config.b").await.map_err(|e| e.to_string()),
            }
        })
    });
    run(
        "kv.test.toml",
        Tester::new(target())
            .var("url", &url)
            .var("bucket", &bucket)
            .stimulus(publisher),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn objects_with_their_content() {
    let Some(url) = test_url() else { return };
    let bucket = test_name();
    let mut cleanup = TestStreams::new(&url);
    cleanup.add(format!("OBJ_{bucket}"));
    let js = jetstream::new(client(&url).await);
    let store = js
        .create_object_store(jetstream::object_store::Config {
            bucket: bucket.clone(),
            ..Default::default()
        })
        .await
        .unwrap();
    let publisher = stimulus(Duration::ZERO, move |n| {
        let store = store.clone();
        Box::pin(async move {
            let name = format!("report-{n}.txt");
            let mut body: &[u8] = b"hello object";
            store
                .put(name.as_str(), &mut body)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    });
    run(
        "object.test.toml",
        Tester::new(target())
            .var("url", &url)
            .var("bucket", &bucket)
            .stimulus(publisher),
    )
    .await;
}

/// An empty bucket watched from its history, its place kept by `state`;
/// the stimulus puts config.k<n> for n = 1, 2, ….
async fn kv_watch_with_state(url: &str, state: serde_json::Value) {
    let bucket = test_name();
    let mut cleanup = TestStreams::new(url);
    cleanup.add(format!("KV_{bucket}"));
    let js = jetstream::new(client(url).await);
    let kv = js
        .create_key_value(jetstream::kv::Config {
            bucket: bucket.clone(),
            ..Default::default()
        })
        .await
        .unwrap();
    let publisher = stimulus(Duration::ZERO, move |n| {
        let kv = kv.clone();
        Box::pin(async move {
            kv.put(format!("config.k{n}"), n.to_string().into())
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    });
    let args = serde_json::json!({
        "url": url, "mode": "kv", "bucket": bucket, "keys": ["config.>"],
        "start": "history", "as_text": true, "state": state
    });
    run(
        "kv_node.test.toml",
        Tester::new(target().with_launch_args(args).unwrap()).stimulus(publisher),
    )
    .await;
}

/// A KV watch's place kept by the server: a restart goes on from it.
#[tokio::test(flavor = "multi_thread")]
async fn kv_place_kept_on_the_server() {
    let Some(url) = test_url() else { return };
    kv_watch_with_state(&url, serde_json::json!({"backend": "server"})).await;
}

/// A KV watch's place in the node's own tables, on every database the test
/// variables name.
#[tokio::test(flavor = "multi_thread")]
async fn kv_place_kept_in_a_database() {
    use flwrs_plugin_kit::sql::{mysql, postgres, testing::test_name as schema_name};
    let Some(url) = test_url() else { return };
    let mut servers = vec![];
    if let Some(pg) = postgres::test_config() {
        let schema = schema_name();
        let cleanup = postgres::drop_later(&pg, &schema);
        servers.push(("postgres", pg.url.clone(), schema, cleanup));
    }
    for var in ["FLWRS_TEST_MYSQL", "FLWRS_TEST_MARIADB"] {
        let Ok(db) = std::env::var(var) else {
            continue;
        };
        let schema = schema_name();
        let cleanup = mysql::drop_later(&db, &schema);
        servers.push(("mysql", db, schema, cleanup));
    }
    for (kind, db, schema, _cleanup) in servers {
        let state = serde_json::json!({"backend": "database", "database": {
            "connection": {"type": kind, "url": db, "tls": "disable"}, "schema": schema}});
        kv_watch_with_state(&url, state).await;
    }
}

/// The configurator's out schemas, and its pre-flight check of a server
/// that isn't there (retryable) and a missing stream (permanent).
#[tokio::test(flavor = "multi_thread")]
async fn configures_nodes() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/trellis");
    for file in ["modes.configure.toml", "unreachable.configure.toml"] {
        let mut tester = Tester::new(target())
            .var("url", "nats://127.0.0.1:1")
            .var("subject", "orders")
            .update(std::env::var_os("FLWRS_UPDATE").is_some());
        let result = tester.run_file(&dir.join(file)).await;
        assert_eq!(
            result.outcome,
            Outcome::Pass,
            "{}",
            flwrs_trellis::testing::report(std::slice::from_ref(&result))
        );
    }
    if let Some(url) = test_url() {
        let mut tester = Tester::new(target())
            .var("url", &url)
            .var("stream", test_name());
        let result = tester.run_file(&dir.join("missing.configure.toml")).await;
        assert_eq!(
            result.outcome,
            Outcome::Pass,
            "{}",
            flwrs_trellis::testing::report(std::slice::from_ref(&result))
        );
    }
}
