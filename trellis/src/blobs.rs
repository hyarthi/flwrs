//! The fake hub's blob store (`BLOB_REF`), in memory per fixture: it
//! answers `BLOB_CREATE` / `BLOB_WRITE` / `BLOB_READ` as the hub does
//! (bytes through the connection only: no paths or URLs), and reads a
//! plugin's blob events back into ordinary ones, so cases, tests and
//! benchmarks see the events themselves.

use flwrs_plugin::plugin::frame::{Frame, encode_message};
use flwrs_plugin::schema::payload::BlobRef;
use flwrs_plugin::schema::protocol::{
    BlobCreate, BlobCreated, BlobData, BlobRead, BlobWrite, BlobWritten, msg_code::Enum as MsgCode,
};
use prost::Message;
use std::collections::HashMap;

/// The most bytes one answer carries, as the hub's.
const CHUNK: usize = 1024 * 1024;

#[derive(Default)]
pub(crate) struct MemBlobs {
    blobs: HashMap<String, Vec<u8>>,
    /// Being written: declared size and the bytes so far.
    partial: HashMap<String, (u64, Vec<u8>)>,
    next: u64,
    /// Blob events read back (the plugin's fallback), for the cases.
    pub events: u64,
    /// `BLOB_READ`s answered, for the cases.
    pub reads: u64,
}

impl MemBlobs {
    /// A blob holding `data`, as the hub would send it.
    pub(crate) fn put(&mut self, data: Vec<u8>) -> BlobRef {
        self.next += 1;
        let id = format!("trellis-{}", self.next);
        let blob = BlobRef {
            id: id.clone(),
            size: data.len() as u64,
            ..Default::default()
        };
        self.blobs.insert(id, data);
        blob
    }

    /// Blob references in a payload about to be sent that carry their
    /// contents (payload files' `blob_text` / `blob_bytes`) stored as blobs.
    pub(crate) fn stage(&mut self, payload: &mut flwrs_plugin::schema::payload::PluginPayload) {
        crate::payload::map_blobs(payload, &mut |r| {
            if let Some(data) = crate::payload::inline_contents(r) {
                let content_type = std::mem::take(&mut r.content_type);
                *r = self.put(data);
                r.content_type = content_type;
            }
        });
    }

    /// Blob references in a plugin's payload read back into references that
    /// carry their contents, so they compare as payload files write them.
    /// A blob that isn't here is left as it is.
    pub(crate) fn inline(&self, payload: &mut flwrs_plugin::schema::payload::PluginPayload) {
        crate::payload::map_blobs(payload, &mut |r| {
            if let Some(data) = self.blobs.get(&r.id) {
                *r = crate::payload::inline_blob(data);
            }
        });
    }

    /// Whether `code` is a blob request this store answers.
    pub(crate) fn is_request(code: MsgCode) -> bool {
        matches!(
            code,
            MsgCode::BlobCreate | MsgCode::BlobWrite | MsgCode::BlobRead
        )
    }

    /// The answer to a blob request (none for a part that isn't the last).
    pub(crate) fn answer(&mut self, frame: &Frame) -> Result<Option<Vec<u8>>, String> {
        let decode = |e: prost::DecodeError| format!("undecodable {:?}: {e}", frame.code());
        Ok(match frame.code() {
            MsgCode::BlobCreate => {
                let create = BlobCreate::decode(frame.body.clone()).map_err(decode)?;
                if !create.sha256.is_empty() && create.sha256.len() != 32 {
                    return Err("BLOB_CREATE with a sha256 that isn't 32 bytes".into());
                }
                self.next += 1;
                let id = format!("trellis-{}", self.next);
                self.partial.insert(id.clone(), (create.size, vec![]));
                Some(encode_message(&BlobCreated {
                    request_id: create.request_id,
                    blob: Some(BlobRef {
                        id,
                        size: create.size,
                        sha256: create.sha256,
                        content_type: create.content_type,
                        ..Default::default()
                    }),
                    ..Default::default()
                }))
            }
            MsgCode::BlobWrite => {
                let write = BlobWrite::decode(frame.body.clone()).map_err(decode)?;
                let failed = |error: String| {
                    Some(encode_message(&BlobWritten {
                        blob_id: write.blob_id.clone(),
                        error,
                    }))
                };
                let Some((size, data)) = self.partial.get_mut(&write.blob_id) else {
                    return Ok(failed(format!(
                        "blob {} isn't being written",
                        write.blob_id
                    )));
                };
                if write.offset != data.len() as u64 {
                    let expected = data.len();
                    self.partial.remove(&write.blob_id);
                    return Ok(failed(format!(
                        "a part at {}, expected {expected}",
                        write.offset
                    )));
                }
                data.extend_from_slice(&write.data);
                if data.len() as u64 > *size {
                    self.partial.remove(&write.blob_id);
                    return Ok(failed("more bytes than declared".into()));
                }
                if !write.last {
                    return Ok(None);
                }
                let (size, data) = self.partial.remove(&write.blob_id).expect("there");
                if data.len() as u64 != size {
                    return Ok(failed(format!("{} bytes of {size}", data.len())));
                }
                self.blobs.insert(write.blob_id.clone(), data);
                failed(String::new())
            }
            _ => {
                let read = BlobRead::decode(frame.body.clone()).map_err(decode)?;
                self.reads += 1;
                let answer = match self.blobs.get(&read.blob_id) {
                    None => BlobData {
                        request_id: read.request_id,
                        offset: read.offset,
                        error: format!("blob {} is gone", read.blob_id),
                        ..Default::default()
                    },
                    Some(data) => {
                        let max = match read.max_bytes {
                            0 => CHUNK,
                            n => (n as usize).min(CHUNK),
                        };
                        let from = (read.offset as usize).min(data.len());
                        let to = (from + max).min(data.len());
                        BlobData {
                            request_id: read.request_id,
                            offset: read.offset,
                            data: data[from..to].to_vec(),
                            eof: to == data.len(),
                            error: String::new(),
                        }
                    }
                };
                Some(encode_message(&answer))
            }
        })
    }

    /// A plugin's blob event read back into an ordinary one (its blob holds
    /// the encoded event).
    pub(crate) fn resolve(&mut self, frame: Frame) -> Result<Frame, String> {
        let blob = BlobRef::decode(frame.body.clone())
            .map_err(|e| format!("a blob event whose reference doesn't decode: {e}"))?;
        let data = self
            .blobs
            .get(&blob.id)
            .ok_or_else(|| format!("a blob event naming blob {}, which wasn't written", blob.id))?;
        if data.len() as u64 != blob.size {
            return Err(format!(
                "a blob event declaring {} bytes for blob {}, which holds {}",
                blob.size,
                blob.id,
                data.len()
            ));
        }
        self.events += 1;
        let mut header = frame.header;
        header.blob = false;
        Ok(Frame {
            header,
            body: data.clone().into(),
        })
    }
}
