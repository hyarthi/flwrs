//! The node's state kept by the hub, against a fake hub: answered requests,
//! ALREADY_APPLIED, reads and outbox commits sent again after a reconnect, a
//! plain commit reported interrupted, and a hub that doesn't enable it. The
//! ownership epoch (`fence`) follows each accepted connection; `no_wait`
//! requests fail instead of waiting for a connection. The
//! plugin logger is process-wide, so this file runs one plugin, in one test.

mod common;

use common::{FakeHub, connection, listen};
use flwrs_plugin::plugin::core::InitializeRequest;
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, SourceError};
use flwrs_plugin::plugin::fence::Fence;
use flwrs_plugin::plugin::state::{Change, State, StateError, Usage};
use flwrs_plugin::schema::protocol::{
    InitializeResponse, StateCommit, StateEntry, StateGet, StateResult,
    capability::Enum as Capability, log_level::Enum as LogLevel, msg_code::Enum as MsgCode,
    state_status::Enum as Status,
};
use flwrs_plugin::source::local_sink::LocalSink;
use flwrs_plugin::source::plugin::Source;
use flwrs_plugin::source::runner::{SourceRunner, SourceRunnerConfig};
use std::time::Duration;

struct Stateful(State, Fence);

impl Source for Stateful {
    fn initialize(
        &mut self,
        id: String,
        _: LogLevel,
        _: LocalSink,
    ) -> Result<InitializeRequest, InitializeError> {
        Ok(InitializeRequest::new()
            .with_id(id)
            .with_version(self.version())
            .with_state(self.0.clone())
            .with_fence(self.1.clone()))
    }
    fn shutdown(&mut self) -> Result<(), ShutdownError> {
        Ok(())
    }
    fn version(&self) -> String {
        "1.0.0".into()
    }
    async fn run(&self) -> Result<(), SourceError> {
        std::future::pending().await
    }
}

async fn next_code(hub: &mut FakeHub, want: MsgCode) -> flwrs_plugin::plugin::frame::Frame {
    loop {
        let frame = hub.frame().await;
        match frame.code() {
            c if c == want => return frame,
            MsgCode::Log | MsgCode::Error => {}
            other => panic!("unexpected {other:?}, expected {want:?}"),
        }
    }
}

fn within<F: std::future::Future>(f: F) -> tokio::time::Timeout<F> {
    tokio::time::timeout(Duration::from_secs(5), f)
}

fn put(key: &str, value: &str) -> (String, Change) {
    (
        key.into(),
        Change::Put {
            value: value.into(),
            ttl_ms: 0,
        },
    )
}

#[tokio::test]
async fn requests_are_answered_and_survive_a_reconnect() {
    let (listener, port) = listen().await;
    let state = State::new(500, 60_000);
    let fence = Fence::new();
    let plugin = Stateful(state.clone(), fence.clone());
    tokio::spawn(async move {
        let mut runner = SourceRunner::initialize(
            plugin,
            SourceRunnerConfig {
                plugin_id: "src-1".into(),
                log_level: LogLevel::Info,
                hub_connection: connection(port),
            },
        )
        .await
        .unwrap();
        let _ = runner.run().await;
    });

    let (mut hub, init) = FakeHub::handshake(&listener).await;
    assert!(init.capabilities.contains(&(Capability::State as i32)));
    let options = init.state.unwrap();
    assert_eq!(
        (options.outbox_window, options.outbox_ttl_ms),
        (500, 60_000)
    );
    hub.accept_plugin(&[Capability::State], 0).await;
    within(state.ready()).await.unwrap().unwrap();
    assert_eq!(fence.current(), Some(0));

    // A commit, answered with the node's totals.
    let s = state.clone();
    let asked = tokio::spawn(async move {
        s.commit([put("count", "1")], Some(("event-1", b"out".as_slice())))
            .await
    });
    let commit: StateCommit = next_code(&mut hub, MsgCode::StateCommit)
        .await
        .decode()
        .unwrap();
    assert_eq!(commit.changes[0].key, "count");
    assert!(!commit.changes[0].delete);
    assert_eq!(commit.outbox_id, "event-1");
    hub.send(&StateResult {
        request_id: commit.request_id,
        status: Status::Ok as i32,
        usage_keys: 1,
        usage_bytes: 6,
        ..Default::default()
    })
    .await;
    assert_eq!(
        within(asked).await.unwrap().unwrap(),
        Ok(Usage { keys: 1, bytes: 6 })
    );

    // Applied before: the recorded data comes back as the error.
    let s = state.clone();
    let asked = tokio::spawn(async move {
        s.commit([put("count", "2")], Some(("event-1", b"x".as_slice())))
            .await
    });
    let commit: StateCommit = next_code(&mut hub, MsgCode::StateCommit)
        .await
        .decode()
        .unwrap();
    hub.send(&StateResult {
        request_id: commit.request_id,
        status: Status::AlreadyApplied as i32,
        found: true,
        outbox_data: b"out".to_vec(),
        ..Default::default()
    })
    .await;
    assert_eq!(
        within(asked).await.unwrap().unwrap(),
        Err(StateError::AlreadyApplied(b"out".to_vec()))
    );

    // A read cut off by a reconnect is sent again on the new connection.
    let s = state.clone();
    let asked = tokio::spawn(async move { s.get(["count"]).await });
    let _: StateGet = next_code(&mut hub, MsgCode::StateGet)
        .await
        .decode()
        .unwrap();
    drop(hub);
    // The new connection comes with a higher epoch (as after a move).
    let (mut hub, _) = FakeHub::handshake(&listener).await;
    hub.send(&InitializeResponse {
        protocol_version: flwrs_plugin::plugin::frame::PROTOCOL_VERSION,
        capabilities: vec![Capability::State as i32],
        heartbeat_interval_ms: 0,
        max_unacked: 16,
        fence: 7,
        max_unacked_bytes: 0,
        max_event_bytes: 0,
        blob_fallback: false,
    })
    .await;
    assert_eq!(within(fence.changed(0)).await.unwrap(), 7);
    let get: StateGet = next_code(&mut hub, MsgCode::StateGet)
        .await
        .decode()
        .unwrap();
    assert_eq!(get.keys, ["count"]);
    hub.send(&StateResult {
        request_id: get.request_id,
        status: Status::Ok as i32,
        entries: vec![StateEntry {
            key: "count".into(),
            value: b"1".to_vec(),
        }],
        ..Default::default()
    })
    .await;
    assert_eq!(
        within(asked).await.unwrap().unwrap(),
        Ok(vec![("count".to_string(), b"1".to_vec())])
    );

    // A commit without an outbox id isn't sent again: it may have applied.
    let s = state.clone();
    let asked = tokio::spawn(async move { s.commit([put("k", "v")], None).await });
    let _: StateCommit = next_code(&mut hub, MsgCode::StateCommit)
        .await
        .decode()
        .unwrap();
    drop(hub);
    assert_eq!(
        within(asked).await.unwrap().unwrap(),
        Err(StateError::Interrupted)
    );

    // A refusal and a fence come back as such.
    let (mut hub, _) = FakeHub::handshake(&listener).await;
    hub.accept_plugin(&[Capability::State], 0).await;
    let s = state.clone();
    let asked = tokio::spawn(async move { s.commit([put("k", "v")], None).await });
    let commit: StateCommit = next_code(&mut hub, MsgCode::StateCommit)
        .await
        .decode()
        .unwrap();
    hub.send(&StateResult {
        request_id: commit.request_id,
        status: Status::Fenced as i32,
        message: "moved".into(),
        ..Default::default()
    })
    .await;
    assert_eq!(
        within(asked).await.unwrap().unwrap(),
        Err(StateError::Fenced("moved".into()))
    );

    // Too long a key is refused here, nothing sent.
    assert!(matches!(
        state.get(["k".repeat(2000)]).await,
        Err(StateError::Refused(_))
    ));

    // A hub that doesn't enable it: refused here, nothing sent.
    drop(hub);
    let (mut hub, _) = FakeHub::handshake(&listener).await;
    hub.accept_plugin(&[], 0).await;
    assert_eq!(
        within(state.ready()).await.unwrap(),
        Err(StateError::NotOffered)
    );
    assert_eq!(
        within(state.get(["x"])).await.unwrap(),
        Err(StateError::NotOffered)
    );
    hub.expect_quiet(Duration::from_millis(200)).await;

    // Without waiting (a plugin blocking the runner's task): a read cut
    // off by the connection's end isn't sent again, and one made while no
    // connection is ready fails at once.
    drop(hub);
    let (mut hub, _) = FakeHub::handshake(&listener).await;
    hub.accept_plugin(&[Capability::State], 0).await;
    within(state.ready()).await.unwrap().unwrap();
    let state = state.no_wait();
    let s = state.clone();
    let asked = tokio::spawn(async move { s.get(["count"]).await });
    let _: StateGet = next_code(&mut hub, MsgCode::StateGet)
        .await
        .decode()
        .unwrap();
    drop(hub);
    assert_eq!(
        within(asked).await.unwrap().unwrap(),
        Err(StateError::Interrupted)
    );
    assert_eq!(
        within(state.get(["count"])).await.unwrap(),
        Err(StateError::Interrupted)
    );
}
