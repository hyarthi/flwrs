//! Commands, as the sink and the transform run them: an event encoded (by
//! the packet schema or the encode script), written to the device and its
//! reply waited for; failures turned into the hub's terms.
//!
//! The plugin never guarantees a command reached the device. What it does:
//! - a command that couldn't be written (the port isn't open) is refused as
//!   retryable, and its redelivery is written;
//! - an event delivered again for another reason (the plugin restarted, the
//!   connection dropped, a refusal after writing) may have reached the device
//!   already: it's written again only with `retry_on_restart` (the node's, or
//!   its command type's), otherwise acknowledged with a warning;
//! - no reply in time: refused, retryable only with `retry_on_restart`;
//! - an error reply: refused, not retried.

use super::encode::{Encoded, encode};
use super::link::{ExchangeError, Exchanged, Link, Redeliveries};
use super::packet::Packet;
use flwrs_plugin::plugin::core::InboundEvent;
use flwrs_plugin::plugin::trace::{self, SpanKind};
use parking_lot::Mutex;
use std::sync::Arc;

pub struct Commander {
    pub link: Arc<Link>,
    pub packet: Arc<Packet>,
    /// The node's `retry_on_restart` (command types may override it).
    pub retry_on_restart: bool,
    #[cfg(feature = "serial-lua")]
    pub encoder: Option<Mutex<super::script::LuaEncoder>>,
    redeliveries: Redeliveries,
    /// Serialises encoding and the exchange, so commands go out in order
    /// and a script's state sees them in that order.
    order: Mutex<()>,
}

/// What became of a command.
#[derive(Debug)]
pub enum Done {
    /// Written; its reply (if it waits for one).
    Exchanged {
        command: Box<Encoded>,
        exchanged: Exchanged,
    },
    /// A redelivery that may have reached the device already: not written.
    Skipped,
}

/// A command refused: the event is NACKed.
#[derive(Debug)]
pub struct Failure {
    pub message: String,
    pub retry: bool,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl Commander {
    pub fn new(link: Arc<Link>, packet: Arc<Packet>, retry_on_restart: bool) -> Self {
        Self {
            link,
            packet,
            retry_on_restart,
            #[cfg(feature = "serial-lua")]
            encoder: None,
            redeliveries: Redeliveries::default(),
            order: Mutex::new(()),
        }
    }

    /// With the encode script.
    #[cfg(feature = "serial-lua")]
    pub fn with_encoder(mut self, code: &str) -> Result<Self, String> {
        self.encoder = Some(Mutex::new(super::script::LuaEncoder::new(code)?));
        Ok(self)
    }

    fn encode(&self, event: &InboundEvent) -> Result<Encoded, String> {
        #[cfg(feature = "serial-lua")]
        if let Some(encoder) = &self.encoder {
            return encoder.lock().encode(&self.packet, &event.payload);
        }
        encode(&self.packet, &event.payload)
    }

    /// Runs one command. Blocks until its exchange ends.
    pub fn run(&self, event: &InboundEvent) -> Result<Done, Failure> {
        let _turn = self.order.lock();
        let id = event
            .metadata
            .as_ref()
            .map(|m| m.event_id.as_str())
            .filter(|s| !s.is_empty());
        let command = self.encode(event).map_err(|e| Failure {
            message: format!("the command doesn't encode: {e}"),
            retry: false,
        })?;
        let retry = command.retry_on_restart.unwrap_or(self.retry_on_restart);
        if !self.redeliveries.may_write(id, event.attempt, retry) {
            log::warn!(
                "{}: a command delivered again (attempt {}) may have reached the device already: not written again (retry_on_restart is off)",
                command.event.name.as_deref().unwrap_or("raw command"),
                event.attempt
            );
            return Ok(Done::Skipped);
        }
        let name = command.event.name.as_deref().unwrap_or("raw command");
        // By the event's own context: this may be a blocking thread.
        let mut span = trace::start_in(event.trace(), SpanKind::Client, "exchange")
            .with("serial.command", name);
        let exchanged = self.link.exchange(&command);
        if let Err(e) = &exchanged {
            span.fail(e);
        }
        span.end();
        match exchanged {
            Ok(exchanged) => Ok(Done::Exchanged {
                command: Box::new(command),
                exchanged,
            }),
            Err(e) => {
                let retry = match &e {
                    ExchangeError::NotOpen(_) => {
                        self.redeliveries.not_written(id);
                        true
                    }
                    ExchangeError::Write(_) | ExchangeError::Timeout { .. } => retry,
                    ExchangeError::Refused { .. } => false,
                };
                let name = command.event.name.as_deref().unwrap_or("raw command");
                Err(Failure {
                    message: format!("{name}: {e}"),
                    retry,
                })
            }
        }
    }

    /// Runs one command from async code: on a blocking thread.
    pub async fn run_async(self: &Arc<Self>, event: InboundEvent) -> Result<Done, Failure> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.run(&event))
            .await
            .unwrap_or_else(|e| {
                Err(Failure {
                    message: format!("the command's task failed: {e}"),
                    retry: true,
                })
            })
    }

    /// Runs one command from a synchronous call inside the runtime (the
    /// transform's `process_event`): in place, letting the runtime move its
    /// other tasks to other threads; on a single-threaded runtime it blocks
    /// it for the exchange.
    pub fn run_in_place(&self, event: &InboundEvent) -> Result<Done, Failure> {
        match tokio::runtime::Handle::try_current().map(|h| h.runtime_flavor()) {
            Ok(tokio::runtime::RuntimeFlavor::MultiThread) => {
                tokio::task::block_in_place(|| self.run(event))
            }
            _ => self.run(event),
        }
    }
}
