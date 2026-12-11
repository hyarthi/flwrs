//! Reservations against a fake hub: granted, refused with conflicts, sent
//! again after a reconnect, and refused locally by a hub that doesn't enable
//! them. The plugin logger is process-wide, so this file runs one plugin, in
//! one test.

mod common;

use common::{FakeHub, connection, listen};
use flwrs_plugin::plugin::core::InitializeRequest;
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, SourceError};
use flwrs_plugin::plugin::reservations::{
    ReservationConflict, Reservations, ReserveError, location, path,
};
use flwrs_plugin::schema::protocol::{
    Release, Reserve, ReserveResult, capability::Enum as Capability, log_level::Enum as LogLevel,
    msg_code::Enum as MsgCode,
};
use flwrs_plugin::source::local_sink::LocalSink;
use flwrs_plugin::source::plugin::Source;
use flwrs_plugin::source::runner::{SourceRunner, SourceRunnerConfig};
use std::time::Duration;

struct Reserving(Reservations);

impl Source for Reserving {
    fn initialize(
        &mut self,
        id: String,
        _: LogLevel,
        _: LocalSink,
    ) -> Result<InitializeRequest, InitializeError> {
        Ok(InitializeRequest::new()
            .with_id(id)
            .with_version(self.version())
            .with_reservations(self.0.clone()))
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

/// The next reservation frame, logs skipped.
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

#[tokio::test]
async fn requests_are_answered_and_survive_a_reconnect() {
    let (listener, port) = listen().await;
    let reservations = Reservations::new();
    let plugin = Reserving(reservations.clone());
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
    assert!(
        init.capabilities
            .contains(&(Capability::Reservations as i32))
    );
    hub.accept_plugin(&[Capability::Reservations], 0).await;

    // Granted.
    let r = reservations.clone();
    let asked = tokio::spawn(async move { r.reserve([path("out"), location("s3://b/x")]).await });
    let request: Reserve = next_code(&mut hub, MsgCode::Reserve)
        .await
        .decode()
        .unwrap();
    assert_eq!(request.resources, [path("out"), location("s3://b/x")]);
    hub.send(&ReserveResult {
        request_id: request.request_id,
        granted: true,
        ..Default::default()
    })
    .await;
    within(asked).await.unwrap().unwrap().unwrap();

    // Refused, with who holds it.
    let r = reservations.clone();
    let asked = tokio::spawn(async move { r.reserve([location("s3://b/in")]).await });
    let request: Reserve = next_code(&mut hub, MsgCode::Reserve)
        .await
        .decode()
        .unwrap();
    let conflict = ReservationConflict {
        resource: Some(location("s3://b/in")),
        held: Some(location("s3://b")),
        scene_id: "s".into(),
        node_id: "n".into(),
    };
    hub.send(&ReserveResult {
        request_id: request.request_id,
        conflicts: vec![conflict.clone()],
        ..Default::default()
    })
    .await;
    assert_eq!(
        within(asked).await.unwrap().unwrap(),
        Err(ReserveError::Conflicts(vec![conflict]))
    );

    // Released.
    within(reservations.release([path("out")]))
        .await
        .unwrap()
        .unwrap();
    let release: Release = next_code(&mut hub, MsgCode::Release)
        .await
        .decode()
        .unwrap();
    assert_eq!(release.resources, [path("out")]);

    // A request cut off by a reconnect is sent again on the new connection.
    let r = reservations.clone();
    let asked = tokio::spawn(async move { r.reserve([path("again")]).await });
    let _: Reserve = next_code(&mut hub, MsgCode::Reserve)
        .await
        .decode()
        .unwrap();
    drop(hub);
    let (mut hub, _) = FakeHub::handshake(&listener).await;
    hub.accept_plugin(&[Capability::Reservations], 0).await;
    let request: Reserve = next_code(&mut hub, MsgCode::Reserve)
        .await
        .decode()
        .unwrap();
    assert_eq!(request.resources, [path("again")]);
    hub.send(&ReserveResult {
        request_id: request.request_id,
        granted: true,
        ..Default::default()
    })
    .await;
    within(asked).await.unwrap().unwrap().unwrap();

    // A hub that doesn't enable it: refused here, nothing sent.
    drop(hub);
    let (mut hub, _) = FakeHub::handshake(&listener).await;
    hub.accept_plugin(&[], 0).await;
    assert_eq!(
        within(reservations.reserve([path("x")])).await.unwrap(),
        Err(ReserveError::NotOffered)
    );
    hub.expect_quiet(Duration::from_millis(200)).await;
}
