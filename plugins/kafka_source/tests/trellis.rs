//! The Kafka source checked with trellis: the protocol audit, and with
//! brokers (`FLWRS_TEST_KAFKA`, `host:port`; skipped otherwise) records as
//! events in each mode, commits across a crash, a retryable NACK sent again
//! (through a fake hub of this file's own: trellis' confirms every event)
//! and values decoded by the codec. Each test makes its own `test_<ulid>`
//! topic, deleted when it ends.

use flwrs_plugin::plugin::frame::{Frame, read_frame, write_message};
use flwrs_plugin::schema::protocol::{
    Ack, Credit, Event, Initialize, InitializeResponse, Nack, Ping, Pong,
    capability::Enum as Capability, msg_code::Enum as MsgCode,
};
use flwrs_plugin_kit::kafka::test_bootstrap;
use flwrs_plugin_kit::kafka::testing::{Topic, produce};
use flwrs_trellis::{Audit, Outcome, StimulusCtx, Target, Tester};
use flwrs_types::value::Value;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

fn target() -> Target {
    Target::from_package(Path::new(env!("CARGO_MANIFEST_DIR")))
        .unwrap()
        .with_executable(env!("CARGO_BIN_EXE_flwrs-kafka-source"))
        .with_configurator_executable(env!("CARGO_BIN_EXE_flwrs-kafka-source-config"))
}

#[derive(Clone, Copy)]
enum Values {
    /// key k<n>, value v<n>, header n = <n>.
    Plain,
    /// {"n": <n>, "name": "r<n>"}; the third not JSON.
    Json,
}

/// A stimulus writing record n (n = 1, 2, …) to `topic`.
fn producer(
    bootstrap: String,
    topic: String,
    values: Values,
) -> impl flwrs_trellis::stimulus::Stimulus {
    let n = Arc::new(AtomicU32::new(0));
    move |_: StimulusCtx| {
        let n = n.fetch_add(1, Ordering::SeqCst) + 1;
        let (bootstrap, topic) = (bootstrap.clone(), topic.clone());
        Box::pin(async move {
            let key = format!("k{n}");
            let header = n.to_string();
            let value = match values {
                Values::Plain => format!("v{n}").into_bytes(),
                Values::Json if n == 3 => b"not json".to_vec(),
                Values::Json => format!(r#"{{"n": {n}, "name": "r{n}"}}"#).into_bytes(),
            };
            produce(
                &bootstrap,
                &topic,
                vec![(Some(&key), Some(value), vec![("n", &header)])],
            )
            .await?;
            Ok(None)
        })
    }
}

async fn run(file: &str, bootstrap: &str, topic: &Topic, values: Values) {
    let mut tester = Tester::new(target())
        .var("bootstrap", bootstrap.to_string())
        .var("topic", topic.name.clone())
        .stimulus(producer(bootstrap.into(), topic.name.clone(), values));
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

#[tokio::test(flavor = "multi_thread")]
async fn follows_the_plugin_protocol() {
    let (args, stimulus, _topic) = match test_bootstrap() {
        Some(bootstrap) => {
            let topic = Topic::new(&bootstrap, 1).await;
            // Assigned partitions: no group membership, which a case's killed
            // plugin would leave behind until its session ran out.
            let args = serde_json::json!({
                "bootstrap": bootstrap, "mode": "assign", "group_id": topic.name,
                "partitions": [{"topic": topic.name, "partitions": [0]}],
                "start": "earliest"
            });
            let stimulus = producer(bootstrap, topic.name.clone(), Values::Plain);
            (args, Some(stimulus), Some(topic))
        }
        // No brokers: the protocol alone (the consumer keeps retrying).
        None => (
            serde_json::json!({"bootstrap": "127.0.0.1:1", "topics": ["orders"]}),
            None,
            None,
        ),
    };
    let target = target().with_launch_args(args).unwrap();
    let mut audit = Audit::new(target);
    if let Some(s) = stimulus {
        audit = audit.stimulus(s);
    }
    let results = audit.run().await;
    assert!(
        results
            .iter()
            .all(|r| !matches!(r.outcome, Outcome::Fail(_))),
        "{}",
        flwrs_trellis::report(&results)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_group_commits_what_the_hub_confirmed() {
    let Some(bootstrap) = test_bootstrap() else {
        eprintln!("FLWRS_TEST_KAFKA isn't set: skipped");
        return;
    };
    let topic = Topic::new(&bootstrap, 1).await;
    run("group.test.toml", &bootstrap, &topic, Values::Plain).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_share_group_hands_out_records() {
    let Some(bootstrap) = test_bootstrap() else {
        eprintln!("FLWRS_TEST_KAFKA isn't set: skipped");
        return;
    };
    let topic = Topic::new(&bootstrap, 1).await;
    run("share.test.toml", &bootstrap, &topic, Values::Plain).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn values_are_decoded() {
    let Some(bootstrap) = test_bootstrap() else {
        eprintln!("FLWRS_TEST_KAFKA isn't set: skipped");
        return;
    };
    let topic = Topic::new(&bootstrap, 1).await;
    run("codec.test.toml", &bootstrap, &topic, Values::Json).await;
}

/// The configurator types the value by the codec's record schema; the
/// pre-flight check finds a missing topic (permanent) and no brokers
/// (retryable).
#[tokio::test(flavor = "multi_thread")]
async fn the_configurator_types_and_checks() {
    let codec = serde_json::json!({
        "bootstrap": "127.0.0.1:1", "topics": ["orders"],
        "codec": {"format": "json", "record_schema": {"fields": [{"key": "n", "type": "I64"}]}}
    });
    let values = target().configure(&codec).unwrap().values;
    let fields = values["out_schema"]["fields"].as_array().unwrap();
    let value = fields.iter().find(|f| f["key"] == "value").unwrap();
    assert_eq!(value["type"], "OBJECT", "{value}");
    let unreachable = target().preflight(&codec).unwrap();
    assert!(
        unreachable.problems.iter().all(|p| p.retryable) && !unreachable.problems.is_empty(),
        "{unreachable:?}"
    );
    let Some(bootstrap) = test_bootstrap() else {
        return;
    };
    let missing = serde_json::json!({"bootstrap": bootstrap, "topics": ["test_missing_topic"]});
    let answer = target().preflight(&missing).unwrap();
    assert!(
        answer
            .problems
            .iter()
            .any(|p| !p.retryable && p.message.contains("doesn't exist")),
        "{answer:?}"
    );
}

/// A minimal hub: the handshake, then credit; events NACKed (retryable)
/// when `nack` says so, else ACKed. Returns each event's value.
struct Hub {
    stream: tokio::net::TcpStream,
}

impl Hub {
    async fn accept(listener: &tokio::net::TcpListener) -> Hub {
        let (mut stream, _) = tokio::time::timeout(Duration::from_secs(20), listener.accept())
            .await
            .expect("the plugin connects")
            .unwrap();
        let first = read_frame(&mut stream).await.unwrap().unwrap();
        let init: Initialize = first.decode().unwrap();
        assert!(init.capabilities.contains(&(Capability::Acks as i32)));
        write_message(
            &mut stream,
            &InitializeResponse {
                protocol_version: flwrs_plugin::plugin::frame::PROTOCOL_VERSION,
                capabilities: vec![Capability::Acks as i32, Capability::Credits as i32],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        write_message(
            &mut stream,
            &Credit {
                events: 100,
                bytes: 0,
            },
        )
        .await
        .unwrap();
        Hub { stream }
    }

    /// The next event: its seq and value (as text).
    async fn event(&mut self) -> (u64, String) {
        loop {
            let frame: Frame =
                tokio::time::timeout(Duration::from_secs(30), read_frame(&mut self.stream))
                    .await
                    .expect("an event in time")
                    .unwrap()
                    .expect("the connection stays");
            match frame.code() {
                MsgCode::Event => {
                    let event: Event = frame.decode().unwrap();
                    let payload = Value::from_payload(&event.payload.unwrap_or_default());
                    let Value::Object(fields) = payload else {
                        panic!()
                    };
                    let value = fields
                        .iter()
                        .find(|(k, _)| k == "value")
                        .map(|(_, v)| match v {
                            Value::String(s) => s.clone(),
                            other => format!("{other:?}"),
                        })
                        .unwrap();
                    return (frame.header.seq, value);
                }
                MsgCode::Ping => {
                    let ping: Ping = frame.decode().unwrap();
                    write_message(&mut self.stream, &Pong { nonce: ping.nonce })
                        .await
                        .unwrap();
                }
                _ => {}
            }
        }
    }

    async fn ack(&mut self, seq: u64) {
        write_message(
            &mut self.stream,
            &Ack {
                up_to: 0,
                seqs: vec![seq],
            },
        )
        .await
        .unwrap();
    }

    async fn shutdown(&mut self) {
        let _ = write_message(
            &mut self.stream,
            &flwrs_plugin::schema::protocol::Shutdown {
                reason: "the test is over".into(),
                ..Default::default()
            },
        )
        .await;
    }

    async fn nack(&mut self, seq: u64) {
        write_message(
            &mut self.stream,
            &Nack {
                seq,
                reason: "try later".into(),
                retry: true,
            },
        )
        .await
        .unwrap();
    }
}

/// A retryable NACK: the record isn't committed, and comes again.
#[tokio::test(flavor = "multi_thread")]
async fn a_retryable_nack_sends_the_record_again() {
    let Some(bootstrap) = test_bootstrap() else {
        eprintln!("FLWRS_TEST_KAFKA isn't set: skipped");
        return;
    };
    let topic = Topic::new(&bootstrap, 1).await;
    produce(
        &bootstrap,
        &topic.name,
        vec![
            (None, Some(b"a".to_vec()), vec![]),
            (None, Some(b"b".to_vec()), vec![]),
        ],
    )
    .await
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let dir = tempfile::tempdir().unwrap();
    let topics = dir.path().join("topics.json");
    std::fs::write(&topics, serde_json::json!([topic.name]).to_string()).unwrap();
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_flwrs-kafka-source"))
        .args([
            "--id",
            "retry",
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
        ])
        .args([
            "--bootstrap",
            &bootstrap,
            "--group-id",
            &topic.name,
            "--start",
            "earliest",
        ])
        .args(["--value-as-text", "--topics"])
        .arg(&topics)
        .current_dir(dir.path())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut hub = Hub::accept(&listener).await;
    let (seq, value) = hub.event().await;
    assert_eq!(value, "a");
    hub.nack(seq).await;
    // The run starts over: "a" again (after "b", which may have been sent
    // already), then "b" after it.
    let mut seen = vec![];
    while !seen.ends_with(&["a".to_string(), "b".to_string()]) {
        let (seq, value) = hub.event().await;
        hub.ack(seq).await;
        seen.push(value);
        assert!(seen.len() <= 4, "{seen:?}");
    }
    // Stopped as the server stops it: it leaves its group (deleted with the
    // topic).
    hub.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(10), child.wait()).await;
    let _ = child.start_kill();
    let _ = child.wait().await;
}
