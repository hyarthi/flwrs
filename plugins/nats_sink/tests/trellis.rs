//! The NATS sink checked with trellis: the protocol audit, events refused
//! retryably without a server, and with the `FLWRS_TEST_NATS` server
//! (skipped without): core publishes, JetStream deduplication by event id,
//! KV writes, data given as blobs (published, put into an object store),
//! requests answered by a responder here, and a codec. Each test
//! makes its own subjects, streams and buckets, deleted when it ends.

use flwrs_plugin_kit::nats::async_nats::{self, HeaderMap, Message, jetstream};
use flwrs_plugin_kit::nats::request::SERVICE_ERROR;
use flwrs_plugin_kit::nats::{TestStreams, test_name, test_url};
use flwrs_trellis::{Audit, Outcome, Target, Tester};
use futures_util::StreamExt;
use std::path::Path;
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(10);

fn target() -> Target {
    Target::from_package(Path::new(env!("CARGO_MANIFEST_DIR")))
        .unwrap()
        .with_executable(env!("CARGO_BIN_EXE_flwrs-nats-sink"))
        .with_configurator_executable(env!("CARGO_BIN_EXE_flwrs-nats-sink-config"))
}

fn dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/trellis")
}

async fn run(file: &str, tester: Tester) {
    let mut tester = tester.update(std::env::var_os("FLWRS_UPDATE").is_some());
    let result = tester.run_file(&dir().join(file)).await;
    assert_eq!(
        result.outcome,
        Outcome::Pass,
        "{}",
        flwrs_trellis::testing::report(std::slice::from_ref(&result))
    );
}

async fn client(url: &str) -> async_nats::Client {
    async_nats::connect(url).await.unwrap()
}

/// The next `n` messages of a subscription.
async fn next(sub: &mut async_nats::Subscriber, n: usize) -> Vec<Message> {
    let mut got = vec![];
    while got.len() < n {
        match tokio::time::timeout(WAIT, sub.next()).await {
            Ok(Some(m)) => got.push(m),
            _ => panic!("{n} messages: got {got:?}"),
        }
    }
    got
}

#[tokio::test(flavor = "multi_thread")]
async fn follows_the_plugin_protocol() {
    let url = test_url().unwrap_or_else(|| "nats://127.0.0.1:1".into());
    let args = serde_json::json!({ "url": url, "subject": test_name() });
    let results = Audit::new(target().with_launch_args(args).unwrap())
        .run()
        .await;
    assert!(
        results
            .iter()
            .all(|r| !matches!(r.outcome, Outcome::Fail(_))),
        "{}",
        flwrs_trellis::report(&results)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn refuses_retryably_without_a_server() {
    run(
        "down.test.toml",
        Tester::new(target()).var("url", "nats://127.0.0.1:1"),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn publishes_core_messages() {
    let Some(url) = test_url() else { return };
    let subject = test_name();
    let client = client(&url).await;
    let mut sub = client.subscribe(format!("{subject}.>")).await.unwrap();
    client.flush().await.unwrap();
    run(
        "publish.test.toml",
        Tester::new(target())
            .var("url", &url)
            .var("subject", &subject),
    )
    .await;
    let got = next(&mut sub, 2).await;
    assert_eq!(got[0].subject.as_str(), format!("{subject}.default"));
    assert_eq!(got[0].payload.as_ref(), b"m1");
    let headers = got[0].headers.as_ref().unwrap();
    assert_eq!(headers.get("x-source").unwrap().as_str(), "flwrs");
    assert_eq!(headers.get("trace").unwrap().as_str(), "t1");
    // `trace` in the test file.
    let traceparent = headers.get("traceparent").unwrap().as_str();
    assert!(
        traceparent.starts_with("00-4bf92f3577b34da6a3ce929d0e0e4736-"),
        "{traceparent}"
    );
    assert_eq!(got[1].subject.as_str(), format!("{subject}.named.a"));
}

#[tokio::test(flavor = "multi_thread")]
async fn publishes_to_jetstream_once_per_event() {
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
    run(
        "jetstream.test.toml",
        Tester::new(target())
            .var("url", &url)
            .var("stream", &stream),
    )
    .await;
    let info = js
        .get_stream(&stream)
        .await
        .unwrap()
        .info()
        .await
        .unwrap()
        .clone();
    assert_eq!(info.state.messages, 1, "{info:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn writes_a_kv_bucket() {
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
    run(
        "kv.test.toml",
        Tester::new(target())
            .var("url", &url)
            .var("bucket", &bucket),
    )
    .await;
    assert_eq!(kv.get("config.a").await.unwrap().unwrap().as_ref(), b"3");
}

#[tokio::test(flavor = "multi_thread")]
async fn publishes_blobs() {
    let Some(url) = test_url() else { return };
    let subject = test_name();
    let client = client(&url).await;
    let mut sub = client.subscribe(format!("{subject}.>")).await.unwrap();
    client.flush().await.unwrap();
    run(
        "blob.test.toml",
        Tester::new(target())
            .var("url", &url)
            .var("subject", &subject),
    )
    .await;
    let got = next(&mut sub, 1).await;
    assert_eq!(got[0].subject.as_str(), format!("{subject}.blob"));
    assert_eq!(got[0].payload.as_ref(), b"from a blob");
}

#[tokio::test(flavor = "multi_thread")]
async fn puts_blobs_into_an_object_store() {
    use tokio::io::AsyncReadExt;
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
    run(
        "object.test.toml",
        Tester::new(target())
            .var("url", &url)
            .var("bucket", &bucket),
    )
    .await;
    let mut object = store.get("report.bin").await.unwrap();
    let mut data = vec![];
    object.read_to_end(&mut data).await.unwrap();
    assert_eq!(data, [0, 1, 2, 254, 255]);
    assert_eq!(object.info.description.as_deref(), Some("a report"));
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_wait_for_their_reply() {
    let Some(url) = test_url() else { return };
    let subject = test_name();
    let client = client(&url).await;
    let mut requests = client
        .subscribe(format!("{subject}.service"))
        .await
        .unwrap();
    client.flush().await.unwrap();
    let responder = client.clone();
    tokio::spawn(async move {
        while let Some(m) = requests.next().await {
            let Some(reply) = m.reply else { continue };
            let mut headers = HeaderMap::new();
            if m.payload.as_ref() == b"fail" {
                headers.insert(SERVICE_ERROR, "no such sensor");
            }
            let _ = responder
                .publish_with_headers(reply, headers, "done".into())
                .await;
        }
    });
    run(
        "request.test.toml",
        Tester::new(target())
            .var("url", &url)
            .var("subject", &subject),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn encodes_records() {
    let Some(url) = test_url() else { return };
    let subject = test_name();
    let client = client(&url).await;
    let mut sub = client.subscribe(format!("{subject}.json")).await.unwrap();
    client.flush().await.unwrap();
    run(
        "codec.test.toml",
        Tester::new(target())
            .var("url", &url)
            .var("subject", &subject),
    )
    .await;
    let got = next(&mut sub, 1).await;
    let json: serde_json::Value = serde_json::from_slice(&got[0].payload).unwrap();
    assert_eq!(json, serde_json::json!({"id": 7, "name": "sensor 7"}));
}

/// The configurator's in schema, and its pre-flight check of a server that
/// isn't there (retryable) and a missing bucket (permanent).
#[tokio::test(flavor = "multi_thread")]
async fn configures_nodes() {
    for file in ["codec.configure.toml", "unreachable.configure.toml"] {
        run(
            file,
            Tester::new(target())
                .var("url", "nats://127.0.0.1:1")
                .var("subject", "orders"),
        )
        .await;
    }
    if let Some(url) = test_url() {
        run(
            "missing.configure.toml",
            Tester::new(target())
                .var("url", &url)
                .var("bucket", test_name()),
        )
        .await;
    }
}
