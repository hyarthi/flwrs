//! Distributed tracing (`TRACING`) through the runners: spans under the
//! hub's delivery span, and traces a source starts.

mod common;

use common::{FakeHub, connection, listen, payload, text};
use flwrs_plugin::plugin::core::{InboundEvent, InitializeRequest};
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, SinkError, SourceError};
use flwrs_plugin::plugin::frame::Frame;
use flwrs_plugin::plugin::trace::{self, SpanKind};
use flwrs_plugin::schema::protocol::{
    Ack, Event, Exit, FrameHeader, Span, SpanContext, Spans, TraceControl,
    capability::Enum as Capability, log_level::Enum as LogLevel, msg_code::Enum as MsgCode,
    span_kind::Enum as Kind,
};
use flwrs_plugin::sink::plugin::Sink;
use flwrs_plugin::sink::runner::{SinkRunner, SinkRunnerConfig};
use flwrs_plugin::source::local_sink::LocalSink;
use flwrs_plugin::source::plugin::Source;
use flwrs_plugin::source::runner::{SourceRunner, SourceRunnerConfig};
use prost::Message;
use tokio::sync::mpsc;

const TRACE: [u8; 16] = [
    0x0a, 0xf7, 0x65, 0x19, 0x16, 0xcd, 0x43, 0xdd, 0x84, 0x48, 0xeb, 0x21, 0x1c, 0x80, 0x31, 0x9c,
];
const CALLER: &str = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";

// The tests share the process-wide logger, so they run one at a time.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn request(id: String) -> InitializeRequest {
    InitializeRequest::new()
        .with_id(id)
        .with_version("1".into())
}

/// Sends what it gets on to "another system", reporting the traceparent it
/// would send.
struct Calls(mpsc::UnboundedSender<Option<String>>);

impl Sink for Calls {
    fn initialize(
        &mut self,
        id: String,
        _: LogLevel,
    ) -> Result<InitializeRequest, InitializeError> {
        Ok(request(id))
    }
    fn shutdown(&mut self) -> Result<(), ShutdownError> {
        Ok(())
    }
    fn version(&self) -> String {
        "1".into()
    }
    async fn consume_event(&self, _: InboundEvent) -> Result<(), SinkError> {
        let mut span = trace::client("call").with("n", 1);
        self.0.send(span.traceparent()).unwrap();
        span.run(async { Err(SinkError::new("refused")) }).await
    }
}

/// The next `n` spans, other frames skipped.
async fn spans(hub: &mut FakeHub, n: usize) -> Vec<Span> {
    let mut spans = vec![];
    while spans.len() < n {
        let frame: Frame = hub.frame().await;
        if frame.code() == MsgCode::Spans {
            spans.extend(frame.decode::<Spans>().unwrap().spans);
        }
    }
    spans
}

fn event(seq: u64, span: Option<SpanContext>) -> (FrameHeader, Vec<u8>) {
    let header = FrameHeader {
        seq,
        span,
        ..FakeHub::header(MsgCode::Event)
    };
    let body = Event {
        payload: Some(payload(vec![text("text", "x")])),
    };
    (header, body.encode_to_vec())
}

#[tokio::test]
async fn a_sinks_spans_go_under_its_delivery() {
    let _serial = SERIAL.lock().await;
    let (listener, port) = listen().await;
    let (tx, mut sent) = mpsc::unbounded_channel();
    let runner = tokio::spawn(async move {
        let config = SinkRunnerConfig::new("s".into(), LogLevel::Error, connection(port));
        let mut runner = SinkRunner::initialize(Calls(tx), config).await.unwrap();
        runner.run().await
    });
    let (mut hub, init) = FakeHub::handshake(&listener).await;
    assert!(init.capabilities.contains(&(Capability::Tracing as i32)));
    hub.accept_plugin(&[Capability::Acks, Capability::Tracing], 0)
        .await;
    // Not recorded: nothing sent on, no spans.
    let (header, body) = event(1, None);
    hub.send_raw(&header, &body).await;
    assert_eq!(sent.recv().await.unwrap(), None);
    let delivery = SpanContext {
        trace_id: TRACE.to_vec(),
        span_id: 7,
    };
    let (header, body) = event(2, Some(delivery));
    hub.send_raw(&header, &body).await;
    let traceparent = sent.recv().await.unwrap().unwrap();

    let spans = spans(&mut hub, 2).await;
    let [call, handle] = &spans[..] else {
        panic!("{spans:?}")
    };
    assert_eq!((&*handle.name, handle.parent_span_id), ("handle", 7));
    assert_eq!((&*call.name, call.kind()), ("call", Kind::Client));
    assert_eq!(call.parent_span_id, handle.span_id);
    assert_eq!(
        traceparent,
        format!("00-{}-{:016x}-01", &CALLER[3..35], call.span_id)
    );
    for span in [call, handle] {
        assert_eq!(span.trace_id, TRACE);
        assert!(span.error.as_deref().unwrap().contains("refused"));
        assert!(span.start_time.as_ref().unwrap().seconds > 0);
    }
    hub.shutdown("done").await;
    let _: Exit = hub.expect().await;
    common::finished(runner).await.unwrap();
}

/// Emits an event under a span per caller it's given.
struct Requests {
    callers: tokio::sync::Mutex<mpsc::UnboundedReceiver<Option<&'static str>>>,
    sink: Option<LocalSink>,
}

impl Source for Requests {
    fn initialize(
        &mut self,
        id: String,
        _: LogLevel,
        sink: LocalSink,
    ) -> Result<InitializeRequest, InitializeError> {
        self.sink = Some(sink);
        Ok(request(id))
    }
    fn shutdown(&mut self) -> Result<(), ShutdownError> {
        Ok(())
    }
    fn version(&self) -> String {
        "1".into()
    }
    async fn run(&self) -> Result<(), SourceError> {
        let sink = self.sink.as_ref().unwrap();
        while let Some(caller) = self.callers.lock().await.recv().await {
            let mut span = sink.begin(SpanKind::Server, "GET /", caller);
            let sink = sink.under(&span);
            span.run(sink.emit_confirmed(payload(vec![]))).await?;
        }
        Ok(())
    }
}

#[tokio::test]
async fn a_source_starts_traces() {
    let _serial = SERIAL.lock().await;
    let (listener, port) = listen().await;
    let (requests, callers) = mpsc::unbounded_channel();
    let runner = tokio::spawn(async move {
        let plugin = Requests {
            callers: callers.into(),
            sink: None,
        };
        let config = SourceRunnerConfig {
            plugin_id: "s".into(),
            log_level: LogLevel::Error,
            hub_connection: connection(port),
        };
        let mut runner = SourceRunner::initialize(plugin, config).await.unwrap();
        runner.run().await
    });
    let (mut hub, _) = FakeHub::handshake(&listener).await;
    hub.accept_plugin(&[Capability::Acks, Capability::Tracing], 0)
        .await;
    for (rate, caller, recorded) in [
        (1.0, None, true),
        (1e-12, Some(CALLER), true),
        (1e-12, None, false),
    ] {
        hub.send(&TraceControl {
            sample_rate: rate,
            continue_traces: true,
        })
        .await;
        // Taken in order: once it has answered, it has the control.
        hub.send(&flwrs_plugin::schema::protocol::Ping { nonce: 1 })
            .await;
        while hub.frame().await.code() != MsgCode::Pong {}
        requests.send(caller).unwrap();
        let frame = hub.next().await;
        assert_eq!(frame.code(), MsgCode::Event);
        hub.send(&Ack {
            up_to: frame.header.seq,
            seqs: vec![],
        })
        .await;
        let origin = frame.header.span.clone().unwrap();
        assert_eq!(origin.span_id != 0, recorded);
        if recorded {
            let span = spans(&mut hub, 1).await.remove(0);
            assert_eq!((&*span.name, span.kind()), ("GET /", Kind::Server));
            assert_eq!(
                (span.span_id, &span.trace_id),
                (origin.span_id, &origin.trace_id)
            );
            assert_eq!(span.trace_id == TRACE, caller.is_some());
            let parent = caller.map_or(0, |_| 0xb7ad6b7169203331);
            assert_eq!(span.parent_span_id, parent);
        }
    }
    hub.shutdown("done").await;
    let _: Exit = hub.expect().await;
    common::finished(runner).await.unwrap();
}
