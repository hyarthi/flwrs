//! Blobs (`BLOB_REF`) through the runners: events the hub sends as blobs
//! are read before the plugin sees them (from the path the hub names, else
//! through it), and outputs over the hub's limit go as blobs where it
//! allows them.

mod common;

use common::{FakeHub, connection, listen, payload, text};
use flwrs_plugin::plugin::core::{InboundEvent, InitializeRequest};
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, TransformError};
use flwrs_plugin::plugin::frame::PROTOCOL_VERSION;
use flwrs_plugin::schema::payload::{BlobRef, PluginPayload, blob_ref::Access};
use flwrs_plugin::schema::protocol::{
    Ack, BlobCreate, BlobCreated, BlobData, BlobRead, BlobWrite, BlobWritten, Event, FrameHeader,
    InitializeResponse, Nack, blob_created::Target, capability::Enum as Capability,
    log_level::Enum as LogLevel, msg_code::Enum as MsgCode,
};
use flwrs_plugin::transform::local_sink::LocalSink;
use flwrs_plugin::transform::plugin::Transform;
use flwrs_plugin::transform::runner::{TransformRunner, TransformRunnerConfig};
use prost::Message;

/// Answers each input with its payload, or with a long text for "big".
struct Echo;

impl Transform for Echo {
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
        Ok(vec![if event.payload == payload(vec![text("t", "big")]) {
            payload(vec![text("t", &"y".repeat(500))])
        } else {
            event.payload
        }])
    }
}

fn body(p: &PluginPayload) -> Vec<u8> {
    Event {
        payload: Some(p.clone()),
    }
    .encode_to_vec()
}

#[tokio::test]
async fn blob_events_are_read_and_large_outputs_go_as_blobs() {
    // Set up.
    let dir = tempfile::tempdir().unwrap();
    let (listener, port) = listen().await;
    let runner = tokio::spawn(async move {
        let mut runner = TransformRunner::initialize(
            Echo,
            TransformRunnerConfig::new("echo".into(), LogLevel::Warn, connection(port)),
        )
        .await
        .unwrap();
        runner.run().await
    });
    let (mut hub, init) = FakeHub::handshake(&listener).await;
    assert!(init.capabilities.contains(&(Capability::BlobRef as i32)));
    hub.send(&InitializeResponse {
        protocol_version: PROTOCOL_VERSION,
        capabilities: vec![Capability::Acks as i32, Capability::BlobRef as i32],
        max_unacked: 16,
        max_event_bytes: 100,
        blob_fallback: true,
        ..Default::default()
    })
    .await;
    let blob_event = |seq: u64, blob: &BlobRef| {
        (
            FrameHeader {
                code: MsgCode::Event as i32,
                seq,
                attempt: 1,
                blob: true,
                ..Default::default()
            },
            blob.encode_to_vec(),
        )
    };

    // Act / verify: a blob event with a path is read from the file.
    let small = payload(vec![text("t", "from a file")]);
    let file = dir.path().join("a");
    std::fs::write(&file, body(&small)).unwrap();
    let by_path = BlobRef {
        id: "a".into(),
        size: body(&small).len() as u64,
        access: Some(Access::Path(file.to_string_lossy().into_owned())),
        ..Default::default()
    };
    let (header, frame_body) = blob_event(1, &by_path);
    hub.send_raw(&header, &frame_body).await;
    let out = hub.next().await;
    assert!(!out.header.blob, "a small output goes whole");
    assert_eq!(out.decode::<Event>().unwrap().payload.unwrap(), small);
    let ack: Ack = hub.expect().await;
    assert_eq!(ack.seqs, vec![1]);

    // Without a path: read through the hub, in parts.
    let through = payload(vec![text("t", "through the hub")]);
    let through_body = body(&through);
    let by_hub = BlobRef {
        id: "b".into(),
        size: through_body.len() as u64,
        ..Default::default()
    };
    let (header, frame_body) = blob_event(2, &by_hub);
    hub.send_raw(&header, &frame_body).await;
    let mut offset = 0;
    loop {
        let read: BlobRead = hub.expect().await;
        assert_eq!((read.blob_id.as_str(), read.offset), ("b", offset as u64));
        let end = (offset + 7).min(through_body.len());
        hub.send(&BlobData {
            request_id: read.request_id,
            offset: read.offset,
            data: through_body[offset..end].to_vec(),
            eof: end == through_body.len(),
            error: String::new(),
        })
        .await;
        offset = end;
        if end == through_body.len() {
            break;
        }
    }
    let out = hub.next().await;
    assert_eq!(out.decode::<Event>().unwrap().payload.unwrap(), through);
    let _: Ack = hub.expect().await;

    // A blob that's gone fails the event for good.
    let (header, frame_body) = blob_event(
        3,
        &BlobRef {
            id: "gone".into(),
            size: 5,
            ..Default::default()
        },
    );
    hub.send_raw(&header, &frame_body).await;
    let read: BlobRead = hub.expect().await;
    hub.send(&BlobData {
        request_id: read.request_id,
        error: "blob gone is gone (expired or deleted)".into(),
        ..Default::default()
    })
    .await;
    let nack: Nack = hub.expect().await;
    assert_eq!((nack.seq, nack.retry), (3, false));
    assert!(nack.reason.contains("gone"), "{}", nack.reason);

    // An output over the hub's limit goes as a blob: written to the path
    // the hub names.
    hub.send_raw(
        &FrameHeader {
            code: MsgCode::Event as i32,
            seq: 4,
            attempt: 1,
            ..Default::default()
        },
        &body(&payload(vec![text("t", "big")])),
    )
    .await;
    let create: BlobCreate = hub.expect().await;
    assert!(create.direct);
    let big = body(&payload(vec![text("t", &"y".repeat(500))]));
    assert_eq!(create.size, big.len() as u64);
    let target = dir.path().join("out");
    hub.send(&BlobCreated {
        request_id: create.request_id,
        blob: Some(BlobRef {
            id: "c".into(),
            size: create.size,
            ..Default::default()
        }),
        target: Some(Target::Path(target.to_string_lossy().into_owned())),
        error: String::new(),
    })
    .await;
    let out = hub.next().await;
    assert!(out.header.blob);
    assert_eq!(BlobRef::decode(out.body.clone()).unwrap().id, "c");
    assert_eq!(std::fs::read(&target).unwrap(), big);
    let _: Ack = hub.expect().await;

    // Without a target: its bytes go through the hub.
    hub.send_raw(
        &FrameHeader {
            code: MsgCode::Event as i32,
            seq: 5,
            attempt: 1,
            ..Default::default()
        },
        &body(&payload(vec![text("t", "big")])),
    )
    .await;
    let create: BlobCreate = hub.expect().await;
    hub.send(&BlobCreated {
        request_id: create.request_id,
        blob: Some(BlobRef {
            id: "d".into(),
            size: create.size,
            ..Default::default()
        }),
        ..Default::default()
    })
    .await;
    let write: BlobWrite = hub.expect().await;
    assert_eq!(
        (write.blob_id.as_str(), write.offset, write.last),
        ("d", 0, true)
    );
    assert_eq!(write.data, big);
    hub.send(&BlobWritten {
        blob_id: "d".into(),
        error: String::new(),
    })
    .await;
    let out = hub.next().await;
    assert!(out.header.blob);
    assert_eq!(BlobRef::decode(out.body.clone()).unwrap().id, "d");
    let _: Ack = hub.expect().await;

    // Clean up.
    hub.shutdown("done").await;
    common::finished(runner).await.unwrap();
}
