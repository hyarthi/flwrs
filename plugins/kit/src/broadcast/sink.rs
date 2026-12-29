//! A push sink's `consume_event`: an event into its channel, answered by
//! the ack mode, with the refusals mapped to NACKs.

use super::{AckMode, Broadcaster, Refused, Undelivered, message_of};
use flwrs_plugin::plugin::blob::Blobs;
use flwrs_plugin::plugin::core::InboundEvent;
use flwrs_plugin::plugin::error::SinkError;
use flwrs_plugin::plugin::trace;

/// Publishes an event and waits for its ack (channel and size refusals are final;
/// limits and undelivered events retryable). A data blob is read first
/// (`blobs`: the plugin's, from its `InitializeRequest`); one that can't be
/// read is refused, retryable when the hub's connection is the cause.
pub async fn publish(
    broadcaster: &Broadcaster,
    ack_mode: AckMode,
    blobs: &Blobs,
    event: &InboundEvent,
) -> Result<(), SinkError> {
    let (channel, mut message) = message_of(&event.payload, blobs).await.map_err(|e| {
        if e.retryable {
            SinkError::retryable(e.message)
        } else {
            SinkError::new(e.message)
        }
    })?;
    let mut span = trace::producer("broadcast");
    if let Some(channel) = &channel {
        span.set("messaging.destination.name", channel);
    }
    message.traceparent = span.traceparent();
    let delivery = match broadcaster.publish(channel.as_deref(), message, ack_mode) {
        Ok(d) => d,
        Err(e @ (Refused::TooManyChannels | Refused::TooManySubscribers)) => {
            span.fail(&e);
            return Err(SinkError::retryable(e.to_string()));
        }
        Err(e) => {
            span.fail(&e);
            return Err(SinkError::new(e.to_string()));
        }
    };
    let delivered = async {
        delivery.done().await.map_err(|u| {
            SinkError::retryable(match u {
                Undelivered::Timeout => "no subscriber took it within delivery_timeout_ms",
                Undelivered::Evicted => {
                    "newer events pushed it out of the replay ring before a subscriber took it"
                }
                Undelivered::Closed => "the plugin is stopping",
            })
        })
    };
    span.run(delivered).await
}
