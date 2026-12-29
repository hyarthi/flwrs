//! The engine against the `FLWRS_TEST_NATS` server (skipped without one),
//! with an output that answers as told: what the trellis tests' fake hub
//! (which confirms everything) can't show.

use super::*;
use crate::settings::Form;
use flwrs_plugin_kit::nats::{self as kit, Secrets, TestStreams};
use parking_lot::Mutex;
use serde_json::json;
use std::collections::VecDeque;

const WAIT: Duration = Duration::from_secs(15);

/// Collects events; each ticket answers with the next planned answer (then
/// confirmed).
#[derive(Default)]
struct Collect {
    events: Mutex<Vec<Value>>,
    answers: Mutex<VecDeque<Result<(), Unconfirmed>>>,
    changed: tokio::sync::Notify,
}

impl Collect {
    fn answering(answers: Vec<Result<(), Unconfirmed>>) -> Collect {
        Collect {
            answers: Mutex::new(answers.into()),
            ..Default::default()
        }
    }

    fn push(&self, payload: PluginPayload) {
        self.events.lock().push(Value::from_payload(&payload));
        self.changed.notify_waiters();
    }

    async fn wait_for(&self, n: usize) -> Vec<Value> {
        tokio::time::timeout(WAIT, async {
            loop {
                let notified = self.changed.notified();
                if self.events.lock().len() >= n {
                    return self.events.lock().clone();
                }
                notified.await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{n} events: got {:?}", self.events.lock()))
    }
}

impl Output for Collect {
    async fn send(&self, payload: PluginPayload, _: Option<&str>) -> Result<Ticket, SourceError> {
        self.push(payload);
        let answer = self.answers.lock().pop_front().unwrap_or(Ok(()));
        Ok(Box::pin(async move { answer }))
    }

    async fn emit(&self, payload: PluginPayload, _: Option<&str>) -> Result<(), SourceError> {
        self.push(payload);
        Ok(())
    }
}

fn field<'a>(event: &'a Value, key: &str) -> &'a Value {
    let Value::Object(fields) = event else {
        panic!("{event:?}")
    };
    fields
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
        .unwrap_or_else(|| panic!("{key} in {event:?}"))
}

async fn engine(url: &str, args: serde_json::Value, dir: &Path) -> Engine {
    let mut args = args;
    args["url"] = json!(url);
    let settings = Form::parse(&args).unwrap().check("node").unwrap();
    let (out, _) = crate::schema::out_schema(&settings, dir).unwrap();
    let codec = crate::schema::codec_settings(&settings, dir)
        .unwrap()
        .map(|c| {
            let input = SchemaDefinition {
                fields: crate::schema::message_fields(&settings),
            };
            Codec::new(c, &input, out.clone()).unwrap()
        });
    let checkpoint = Checkpoint::open(
        crate::checkpoint::Store::File(dir.join(crate::checkpoint::FILE)),
        "test".into(),
    );
    let client = settings
        .connection
        .connect(dir, &Secrets::default(), "test", kit::Start::Once)
        .await
        .unwrap();
    Engine::new(settings, client, out, codec, checkpoint)
}

use std::path::Path;

#[tokio::test(flavor = "multi_thread")]
async fn a_message_the_hub_refused_for_now_comes_again() {
    let Some(url) = kit::test_url() else { return };
    let name = kit::test_name();
    let mut cleanup = TestStreams::new(&url);
    cleanup.add(&name);
    let client = async_nats::connect(url.as_str()).await.unwrap();
    let js = jetstream::new(client);
    js.create_stream(jetstream::stream::Config {
        name: name.clone(),
        subjects: vec![format!("{name}.>")],
        ..Default::default()
    })
    .await
    .unwrap();
    for n in 1..=2 {
        js.publish(format!("{name}.{n}"), format!("m{n}").into())
            .await
            .unwrap()
            .await
            .unwrap();
    }
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(
        &url,
        json!({"mode": "jetstream", "stream": name, "nak_delay_ms": 0, "as_text": true}),
        dir.path(),
    )
    .await;
    // The first event refused for now, the second for good, then all taken.
    let out = Collect::answering(vec![
        Err(Unconfirmed::Refused {
            reason: "full".into(),
            retry: true,
        }),
        Err(Unconfirmed::Refused {
            reason: "bad".into(),
            retry: false,
        }),
    ]);
    let run = engine.run(&out);
    tokio::select! {
        _ = run => panic!("the engine stopped"),
        events = out.wait_for(3) => {
            let data: Vec<_> = events.iter().map(|e| field(e, "data").clone()).collect();
            assert_eq!(data[2], Value::String("m1".into()), "{events:?}");
            assert_eq!(field(&events[2], "delivered"), &Value::I64(2));
            assert_eq!(field(&events[1], "data"), &Value::String("m2".into()));
        }
    }
    // Nothing pending: m1 acknowledged, m2 terminated.
    let mut consumer: consumer::PullConsumer = js
        .get_consumer_from_stream("flwrs-node", &name)
        .await
        .unwrap();
    tokio::time::timeout(WAIT, async {
        loop {
            let info = consumer.info().await.unwrap();
            if info.num_ack_pending == 0 && info.num_pending == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("every message settled");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_kv_watch_goes_on_from_its_checkpoint() {
    let Some(url) = kit::test_url() else { return };
    let bucket = kit::test_name();
    let mut cleanup = TestStreams::new(&url);
    cleanup.add(format!("KV_{bucket}"));
    let client = async_nats::connect(url.as_str()).await.unwrap();
    let js = jetstream::new(client);
    let kv = js
        .create_key_value(jetstream::kv::Config {
            bucket: bucket.clone(),
            history: 5,
            ..Default::default()
        })
        .await
        .unwrap();
    kv.put("a", "1".into()).await.unwrap();
    kv.put("b.x", "2".into()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let args = json!({"mode": "kv", "bucket": bucket, "keys": ["a"], "as_text": true});
    {
        let engine = engine(&url, args.clone(), dir.path()).await;
        let out = Collect::default();
        tokio::select! {
            _ = engine.run(&out) => panic!("the engine stopped"),
            events = async {
                let events = out.wait_for(1).await;
                while engine.place().is_none() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                events
            } => {
                assert_eq!(field(&events[0], "key"), &Value::String("a".into()));
                assert_eq!(field(&events[0], "data"), &Value::String("1".into()));
                assert_eq!(field(&events[0], "operation"), &Value::String("put".into()));
            }
        }
        // The run ends (dropped): its place is written.
    }
    kv.put("a", "3".into()).await.unwrap();
    kv.delete("a").await.unwrap();
    let engine = engine(&url, args, dir.path()).await;
    let out = Collect::default();
    tokio::select! {
        _ = engine.run(&out) => panic!("the engine stopped"),
        events = out.wait_for(2) => {
            assert_eq!(field(&events[0], "data"), &Value::String("3".into()), "{events:?}");
            assert_eq!(field(&events[1], "operation"), &Value::String("delete".into()));
            assert_eq!(field(&events[1], "data"), &Value::Null);
        }
    }
}
