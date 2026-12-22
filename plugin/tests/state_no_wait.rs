//! A plugin that waits for its state on the runner's task
//! (`State::no_wait` + `block_in_place`, as flwrs' own plugins do) while the
//! hub keeps dropping the connection: whenever the connection ends, the
//! request in hand ends too, so the runner gets to reconnect.

mod common;

use common::{FakeHub, connection, listen};
use flwrs_plugin::plugin::core::InitializeRequest;
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, SourceError};
use flwrs_plugin::plugin::state::State;
use flwrs_plugin::schema::protocol::{
    StateGet, StateResult, capability::Enum as Capability, log_level::Enum as LogLevel,
    msg_code::Enum as MsgCode, state_status::Enum as Status,
};
use flwrs_plugin::source::local_sink::LocalSink;
use flwrs_plugin::source::plugin::Source;
use flwrs_plugin::source::runner::{SourceRunner, SourceRunnerConfig};

struct Blocking(State);

impl Source for Blocking {
    fn initialize(
        &mut self,
        id: String,
        _: LogLevel,
        _: LocalSink,
    ) -> Result<InitializeRequest, InitializeError> {
        Ok(InitializeRequest::new()
            .with_id(id)
            .with_version(self.version())
            .with_state(self.0.clone()))
    }
    fn shutdown(&mut self) -> Result<(), ShutdownError> {
        Ok(())
    }
    fn version(&self) -> String {
        "1.0.0".into()
    }
    async fn run(&self) -> Result<(), SourceError> {
        loop {
            let got = tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(async {
                    self.0.ready().await?;
                    self.0.get(["count"]).await
                })
            });
            got.map_err(|e| SourceError::new(e.to_string()))?;
            tokio::task::yield_now().await;
        }
    }
}

#[tokio::test]
async fn a_blocked_request_never_outlives_its_connection() {
    let (listener, port) = listen().await;
    let source = Blocking(State::new(0, 0).no_wait());
    // On a runtime and thread of its own, never joined: one that hangs
    // mustn't keep the test from failing.
    std::thread::spawn(move || {
        let runtime = flwrs_plugin::rt::runtime(Some(2)).unwrap();
        runtime.block_on(async move {
            let mut runner = SourceRunner::initialize(
                source,
                SourceRunnerConfig {
                    plugin_id: "state-no-wait".into(),
                    log_level: LogLevel::Info,
                    hub_connection: connection(port),
                },
            )
            .await
            .unwrap();
            let _ = runner.run().await;
        });
    });
    for round in 0..2000u32 {
        // (Waits 5 s at most for the plugin to connect.)
        let (mut hub, _) = FakeHub::handshake(&listener).await;
        hub.accept_plugin(&[Capability::State], 0).await;
        // Cut off after a few answers, so the end comes at any moment of
        // the next request.
        let mut answers = round % 4 + 1;
        while answers > 0 {
            let frame = hub.frame().await;
            if frame.code() != MsgCode::StateGet {
                continue;
            }
            let get: StateGet = frame.decode().unwrap();
            hub.send(&StateResult {
                request_id: get.request_id,
                status: Status::Ok as i32,
                ..Default::default()
            })
            .await;
            answers -= 1;
        }
    }
}
