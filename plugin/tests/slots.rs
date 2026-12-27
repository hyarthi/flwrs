//! Slots (capability `SLOTS`) against a fake hub: a transform offering
//! them, its claim hook, events naming their slot, a release answered once
//! the hook ran (what's held updated before), an output named into a slot,
//! and a new connection starting over. The plugin logger is process-wide, so
//! this file runs one plugin, in one test.

mod common;

use common::{FakeHub, connection, listen, payload, text};
use flwrs_plugin::plugin::core::{InboundEvent, InitializeRequest};
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, TransformError};
use flwrs_plugin::plugin::slots::{Claim, SlotRange, Slots};
use flwrs_plugin::schema::payload::PluginPayload;
use flwrs_plugin::schema::protocol::{
    Ack, Credit, FrameHeader, SlotClaim, SlotRange as WireRange, SlotRelease, SlotReleased,
    capability::Enum as Capability, log_level::Enum as LogLevel, msg_code::Enum as MsgCode,
};
use flwrs_plugin::transform::local_sink::LocalSink;
use flwrs_plugin::transform::plugin::Transform;
use flwrs_plugin::transform::runner::{TransformRunner, TransformRunnerConfig};
use parking_lot::Mutex;
use std::sync::Arc;

struct Slotted {
    slots: Slots,
    seen: Arc<Mutex<Vec<String>>>,
    sink: Arc<Mutex<Option<LocalSink>>>,
}

impl Transform for Slotted {
    fn initialize(
        &mut self,
        id: String,
        _: LogLevel,
        sink: LocalSink,
    ) -> Result<InitializeRequest, InitializeError> {
        *self.sink.lock() = Some(sink);
        Ok(InitializeRequest::new()
            .with_id(id)
            .with_slots(self.slots.clone()))
    }
    fn shutdown(&mut self) -> Result<(), ShutdownError> {
        Ok(())
    }
    fn version(&self) -> String {
        "1".into()
    }
    async fn claim_slots(&mut self, claim: Claim) {
        let ranges: Vec<String> = claim
            .ranges
            .iter()
            .map(|r| format!("{}-{}", r.from, r.to))
            .collect();
        self.seen.lock().push(format!(
            "claim {}@{} of {}",
            ranges.join(","),
            claim.epoch,
            claim.slots
        ));
    }
    async fn release_slots(&mut self, ranges: &[SlotRange]) {
        // Already out of what's held: other tasks stop using them first.
        assert!(
            ranges
                .iter()
                .all(|r| r.slots().all(|s| !self.slots.holds(s)))
        );
        self.seen
            .lock()
            .push(format!("release {}-{}", ranges[0].from, ranges[0].to));
    }
    fn process_event(&mut self, event: InboundEvent) -> Result<Vec<PluginPayload>, TransformError> {
        self.seen
            .lock()
            .push(format!("event {:?}@{}", event.slot, event.slot_epoch));
        Ok(vec![event.payload])
    }
}

fn range(from: u32, to: u32) -> WireRange {
    WireRange { from, to }
}

#[tokio::test]
async fn slots_are_claimed_named_and_released() {
    let (listener, port) = listen().await;
    let slots = Slots::new();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::new(Mutex::new(None));
    let plugin = Slotted {
        slots: slots.clone(),
        seen: seen.clone(),
        sink: sink.clone(),
    };
    tokio::spawn(async move {
        let mut runner = TransformRunner::initialize(
            plugin,
            TransformRunnerConfig::new("t-1".into(), LogLevel::Info, connection(port)),
        )
        .await
        .unwrap();
        let _ = runner.run().await;
    });

    let (mut hub, init) = FakeHub::handshake(&listener).await;
    assert!(init.capabilities.contains(&(Capability::Slots as i32)));
    hub.accept_plugin(
        &[Capability::Acks, Capability::Credits, Capability::Slots],
        0,
    )
    .await;
    hub.send(&Credit {
        events: 100,
        bytes: 0,
    })
    .await;
    hub.send(&SlotClaim {
        slots: 8,
        ranges: vec![range(0, 4)],
        epoch: 3,
        key: vec![],
        ..Default::default()
    })
    .await;

    // An event of slot 2: its slot reaches the plugin; the output is
    // linked to it, so it names no slot.
    let header = FrameHeader {
        code: MsgCode::Event as i32,
        seq: 1,
        attempt: 1,
        slot: Some(2),
        slot_epoch: 3,
        ..Default::default()
    };
    let body = prost::Message::encode_to_vec(&flwrs_plugin::schema::protocol::Event {
        payload: Some(payload(vec![text("text", "a")])),
    });
    hub.send_raw(&header, &body).await;
    let out = hub.next().await;
    assert_eq!(
        (out.code(), out.header.input_seq, out.header.slot),
        (MsgCode::Event, 1, None)
    );
    let _: Ack = hub.expect().await;
    assert_eq!(slots.held().iter().collect::<Vec<_>>(), [0, 1, 2, 3]);

    // A release: answered after the hook.
    hub.send(&SlotRelease {
        request_id: 9,
        ranges: vec![range(2, 4)],
    })
    .await;
    let released: SlotReleased = hub.expect().await;
    assert_eq!(released.request_id, 9);
    assert_eq!(slots.held().iter().collect::<Vec<_>>(), [0, 1]);
    assert_eq!(
        *seen.lock(),
        ["claim 0-4@3 of 8", "event Some(2)@3", "release 2-4"]
    );

    // An output not linked to an input, named into slot 1.
    let local = sink.lock().clone().unwrap();
    local
        .emit_in_slot(1, payload(vec![text("text", "timer")]))
        .await
        .unwrap();
    let out = hub.next().await;
    assert_eq!((out.header.input_seq, out.header.slot), (0, Some(1)));

    // A new connection: nothing is held until the hub claims again.
    drop(hub);
    let (mut hub, _) = FakeHub::handshake(&listener).await;
    hub.accept_plugin(
        &[Capability::Acks, Capability::Credits, Capability::Slots],
        0,
    )
    .await;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !slots.held().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}
