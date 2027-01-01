//! What a transform is handed and when its answers go out: several events at
//! once with a `handler`, still answered in order; one at a time without.

mod common;

use common::{FakeHub, connection, listen, payload, text};
use flwrs_plugin::plugin::core::{InboundEvent, InitializeRequest};
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, TransformError};
use flwrs_plugin::schema::payload::PluginPayload;
use flwrs_plugin::schema::protocol::{
    Ack, Credit, Exit, Nack, capability::Enum as Capability, log_level::Enum as LogLevel,
    msg_code::Enum as MsgCode,
};
use flwrs_plugin::transform::local_sink::LocalSink;
use flwrs_plugin::transform::plugin::{Handler, Transform};
use flwrs_plugin::transform::runner::{TransformRunner, TransformRunnerConfig};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

/// Each event waits until three are being handled; the earlier ones then
/// take longer. An event without fields fails.
struct Three;

impl Transform for Three {
    fn initialize(
        &mut self,
        id: String,
        _: LogLevel,
        _: LocalSink,
    ) -> Result<InitializeRequest, InitializeError> {
        Ok(InitializeRequest::new().with_id(id))
    }
    fn shutdown(&mut self) -> Result<(), ShutdownError> {
        Ok(())
    }
    fn version(&self) -> String {
        "1".into()
    }
    fn process_event(&mut self, _: InboundEvent) -> Result<Vec<PluginPayload>, TransformError> {
        unreachable!("the handler takes its place")
    }
    fn handler(&self) -> Option<Handler> {
        let together = Arc::new(Barrier::new(3));
        Some(Arc::new(move |event| {
            together.wait();
            std::thread::sleep(Duration::from_millis(30 * (3 - event.seq % 3)));
            if event.payload.fields.is_empty() {
                return Err(TransformError::new("no fields"));
            }
            Ok(vec![event.payload])
        }))
    }
}

#[tokio::test]
async fn events_are_handled_at_once_and_answered_in_order() {
    let (listener, port) = listen().await;
    let runner = tokio::spawn(async move {
        let config = TransformRunnerConfig::new("three".into(), LogLevel::Warn, connection(port))
            .with_max_concurrent(3);
        let mut runner = TransformRunner::initialize(Three, config).await.unwrap();
        runner.run().await
    });
    let (mut hub, _) = FakeHub::handshake(&listener).await;
    hub.accept_plugin(&[Capability::Acks, Capability::Credits], 0)
        .await;
    hub.send(&Credit {
        events: 100,
        bytes: 0,
    })
    .await;
    let event = |n: u32| match n {
        5 => payload(vec![]),
        _ => payload(vec![text("n", &n.to_string())]),
    };
    for n in 1..=6 {
        hub.send_event(event(n), None).await;
    }
    // What was received before the shutdown is still answered.
    hub.shutdown("").await;
    for n in 1..=6u64 {
        if n == 5 {
            loop {
                // The failure is logged too.
                let frame = hub.next().await;
                if frame.code() == MsgCode::Nack {
                    assert_eq!(frame.decode::<Nack>().unwrap().seq, 5);
                    break;
                }
                assert!(matches!(frame.code(), MsgCode::Error | MsgCode::Log));
            }
            continue;
        }
        let frame = hub.next().await;
        assert_eq!((frame.code(), frame.header.input_seq), (MsgCode::Event, n));
        let ack: Ack = hub.expect().await;
        assert_eq!(ack.seqs, vec![n]);
    }
    let _: Exit = hub.expect().await;
    common::finished(runner).await.unwrap();
}

/// Takes 400 ms over an event with a field "slow".
struct Sleepy;

const SLOW: Duration = Duration::from_millis(400);

impl Transform for Sleepy {
    fn initialize(
        &mut self,
        id: String,
        _: LogLevel,
        _: LocalSink,
    ) -> Result<InitializeRequest, InitializeError> {
        Ok(InitializeRequest::new().with_id(id))
    }
    fn shutdown(&mut self) -> Result<(), ShutdownError> {
        Ok(())
    }
    fn version(&self) -> String {
        "1".into()
    }
    fn process_event(&mut self, event: InboundEvent) -> Result<Vec<PluginPayload>, TransformError> {
        if event.payload.fields[0].key == "slow" {
            std::thread::sleep(SLOW);
        }
        Ok(vec![event.payload])
    }
}

#[tokio::test]
async fn an_answer_does_not_wait_for_a_slow_event_after_it() {
    let (listener, port) = listen().await;
    // On a thread of its own, as in a plugin given one.
    let runner = std::thread::spawn(move || {
        let config = TransformRunnerConfig::new("sleepy".into(), LogLevel::Warn, connection(port));
        flwrs_plugin::rt::runtime(Some(1)).unwrap().block_on(async {
            let mut runner = TransformRunner::initialize(Sleepy, config).await.unwrap();
            runner.run().await
        })
    });
    let (mut hub, _) = FakeHub::handshake(&listener).await;
    hub.accept_plugin(&[Capability::Acks, Capability::Credits], 0)
        .await;
    hub.send(&Credit {
        events: 100,
        bytes: 0,
    })
    .await;
    for key in ["slow", "quick", "quick", "slow"] {
        hub.send_event(payload(vec![text(key, "x")]), None).await;
    }
    let mut answered = Vec::new();
    for n in 1..=4u64 {
        assert_eq!(hub.next().await.header.input_seq, n);
        let ack: Ack = hub.expect().await;
        assert_eq!(ack.seqs, vec![n]);
        answered.push(Instant::now());
    }
    assert!(answered[3] - answered[2] > SLOW / 2, "{answered:?}");
    hub.shutdown("").await;
    let _: Exit = hub.expect().await;
    tokio::task::spawn_blocking(move || runner.join().unwrap())
        .await
        .unwrap()
        .unwrap();
}
