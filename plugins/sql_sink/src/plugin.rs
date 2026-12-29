//! The `Sink`: each event handed to the batcher (`engine.rs`), acknowledged
//! once its transaction commits.

use crate::engine::Job;
use flwrs_plugin::plugin::core::{InboundEvent, InitializeRequest};
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, SinkError};
use flwrs_plugin::schema::payload::SchemaDefinition;
use flwrs_plugin::schema::protocol::log_level::Enum as LogLevel;
use flwrs_plugin::sink::plugin::Sink;
use flwrs_types::value::Value;
use tokio::sync::{mpsc, oneshot};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct SqlSink {
    pub jobs: mpsc::Sender<Job>,
    pub input: SchemaDefinition,
}

impl Sink for SqlSink {
    fn initialize(
        &mut self,
        plugin_id: String,
        _: LogLevel,
    ) -> Result<InitializeRequest, InitializeError> {
        Ok(InitializeRequest::new()
            .with_id(plugin_id)
            .with_version(VERSION.to_string())
            .with_in_schema(self.input.clone().into()))
    }

    fn shutdown(&mut self) -> Result<(), ShutdownError> {
        Ok(())
    }

    fn version(&self) -> String {
        VERSION.to_string()
    }

    async fn consume_event(&self, event: InboundEvent) -> Result<(), SinkError> {
        let (done, outcome) = oneshot::channel();
        let job = Job {
            payload: Value::from_payload(&event.payload),
            trace: event.trace().cloned(),
            meta: event.metadata,
            done,
        };
        if self.jobs.send(job).await.is_err() {
            return Err(SinkError::retryable("the writer stopped"));
        }
        match outcome.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) if e.retryable => Err(SinkError::retryable(e.message)),
            Ok(Err(e)) => Err(SinkError::new(e.message)),
            Err(_) => Err(SinkError::retryable("the writer stopped")),
        }
    }
}
