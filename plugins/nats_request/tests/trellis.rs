//! The NATS request transform checked with trellis: the protocol audit,
//! events refused retryably without a server, and with the `FLWRS_TEST_NATS`
//! server (skipped without) a responder here: replies as events, errors by
//! `on_error`, records encoded and decoded. Each test makes its own subjects.

use flwrs_plugin_kit::nats::async_nats::{self, HeaderMap};
use flwrs_plugin_kit::nats::request::SERVICE_ERROR;
use flwrs_plugin_kit::nats::{test_name, test_url};
use flwrs_trellis::{Audit, Outcome, Target, Tester};
use futures_util::StreamExt;
use std::path::Path;

fn target() -> Target {
    Target::from_package(Path::new(env!("CARGO_MANIFEST_DIR")))
        .unwrap()
        .with_executable(env!("CARGO_BIN_EXE_flwrs-nats-request"))
        .with_configurator_executable(env!("CARGO_BIN_EXE_flwrs-nats-request-config"))
}

async fn run(file: &str, tester: Tester) {
    let mut tester = tester.update(std::env::var_os("FLWRS_UPDATE").is_some());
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

/// Answers requests on `<subject>.echo` with their data and a header
/// `x-reply: yes`; data `fail` with a service's error.
async fn responder(url: &str, subject: &str) {
    let client = async_nats::connect(url).await.unwrap();
    let mut requests = client.subscribe(format!("{subject}.echo")).await.unwrap();
    client.flush().await.unwrap();
    tokio::spawn(async move {
        while let Some(m) = requests.next().await {
            let Some(reply) = m.reply else { continue };
            let mut headers = HeaderMap::new();
            match m.payload.as_ref() {
                b"fail" => headers.insert(SERVICE_ERROR, "no such sensor"),
                _ => headers.insert("x-reply", "yes"),
            }
            let _ = client.publish_with_headers(reply, headers, m.payload).await;
        }
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn follows_the_plugin_protocol() {
    let (url, subject) = match test_url() {
        Some(url) => {
            let subject = test_name();
            responder(&url, &subject).await;
            (url, subject)
        }
        None => ("nats://127.0.0.1:1".into(), "flwrs.audit".into()),
    };
    let args = serde_json::json!({ "url": url, "subject": format!("{subject}.echo") });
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
async fn replies_as_events() {
    let Some(url) = test_url() else { return };
    let subject = test_name();
    responder(&url, &subject).await;
    run(
        "echo.test.toml",
        Tester::new(target())
            .var("url", &url)
            .var("subject", &subject),
    )
    .await;
    run(
        "emit.test.toml",
        Tester::new(target())
            .var("url", &url)
            .var("subject", &subject),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn records_both_ways() {
    let Some(url) = test_url() else { return };
    let subject = test_name();
    responder(&url, &subject).await;
    run(
        "codec.test.toml",
        Tester::new(target())
            .var("url", &url)
            .var("subject", &subject),
    )
    .await;
}

/// The configurator's schemas, and its pre-flight check of a server that
/// isn't there (retryable).
#[tokio::test(flavor = "multi_thread")]
async fn configures_nodes() {
    for file in ["codec.configure.toml", "unreachable.configure.toml"] {
        run(
            file,
            Tester::new(target())
                .var("url", "nats://127.0.0.1:1")
                .var("subject", "svc"),
        )
        .await;
    }
}
