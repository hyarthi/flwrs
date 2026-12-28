//! How a stored event is written: its metadata and attempt as a
//! `FrameHeader`, its body as is. Shared by every queue backend.

use crate::modules::hub::wire::DataEvent;
use flwrs_plugin::schema::protocol::FrameHeader;
use prost::Message;

/// The event's metadata and attempt, as a `FrameHeader` (the rest of the
/// header is filled in when it's sent).
pub(crate) fn encode_header(event: &DataEvent) -> Vec<u8> {
    FrameHeader {
        metadata: event.metadata.clone(),
        attempt: event.attempt,
        blob: event.blob,
        ..Default::default()
    }
    .encode_to_vec()
}

/// The event back from its header and body; `None` if the header can't be
/// read.
pub(crate) fn decode(header: &[u8], body: Vec<u8>) -> Option<DataEvent> {
    let header = FrameHeader::decode(header).ok()?;
    Some(DataEvent {
        body: body.into(),
        metadata: header.metadata,
        attempt: header.attempt,
        blob: header.blob,
    })
}
