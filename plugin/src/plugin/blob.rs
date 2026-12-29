//! Blobs (capability `BLOB_REF`): bytes kept in the hub's blob store
//! instead of in an event, named by a [`BlobRef`].
//!
//! The runners use them on their own: an event the hub sends as a blob is
//! read before the plugin sees it, and an event over the limit the hub gave
//! (`InitializeResponse.max_event_bytes`) goes out as a blob where the hub
//! allows it (`blob_fallback`). A plugin with `BLOB_REF` fields reads and
//! makes blobs with [`Blobs`] ([`crate::plugin::core::InitializeRequest::blobs`]).
//!
//! Also the reference's JSON form and key, shared by the hub, the SDK and
//! trellis.

use crate::plugin::msg_client::HubClient;
use crate::plugin::trace;
use crate::schema::payload::{BlobRef, blob_ref::Access};
use crate::schema::protocol::{
    BlobCreate, BlobCreated, BlobData, BlobRead, BlobWrite, BlobWritten, blob_created::Target,
};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use tokio::sync::oneshot;

/// The most bytes one `BLOB_WRITE` or `BLOB_DATA` carries.
pub const CHUNK: usize = 1024 * 1024;

/// The media type of a blob holding an encoded `Event` (the runners'
/// fallback).
pub const EVENT_TYPE: &str = "application/vnd.flwrs.event+protobuf";

/// Why a blob couldn't be read or made.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BlobError {
    /// The hub didn't enable `BLOB_REF` on the connection (or has no store).
    #[error("the hub keeps no blobs for this plugin")]
    NotOffered,
    /// The connection ended before the answer: try again.
    #[error("the connection to the hub ended")]
    Interrupted,
    /// The hub refused or failed (gone, too large, …).
    #[error("{0}")]
    Refused(String),
    /// The plugin is stopping.
    #[error("the plugin is stopping")]
    Stopped,
}

impl BlobError {
    /// Trying again later may help.
    pub fn retryable(&self) -> bool {
        matches!(self, BlobError::Interrupted | BlobError::NotOffered)
    }
}

/// Reads and makes blobs through the hub. Cloned freely; one per plugin.
#[derive(Clone, Default)]
pub struct Blobs {
    inner: Arc<Inner>,
}

#[derive(Default)]
struct Inner {
    client: OnceLock<Weak<HubClient>>,
    next_id: AtomicU64,
    creates: Mutex<HashMap<u64, oneshot::Sender<BlobCreated>>>,
    writes: Mutex<HashMap<String, oneshot::Sender<BlobWritten>>>,
    reads: Mutex<HashMap<u64, oneshot::Sender<BlobData>>>,
}

impl std::fmt::Debug for Blobs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Blobs")
    }
}

impl Blobs {
    pub fn new() -> Self {
        Self::default()
    }

    /// The runner's client: requests go through it.
    pub(crate) fn attach(&self, client: &Arc<HubClient>) {
        let _ = self.inner.client.set(Arc::downgrade(client));
    }

    fn client(&self) -> Result<Arc<HubClient>, BlobError> {
        self.inner
            .client
            .get()
            .and_then(Weak::upgrade)
            .ok_or(BlobError::Stopped)
    }

    fn request_id(&self) -> u64 {
        self.inner.next_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// A blob's bytes, whole: from the file the hub named, else through it.
    pub async fn read(&self, blob: &BlobRef) -> Result<Vec<u8>, BlobError> {
        trace::client("read blob")
            .with("blob.size", blob.size)
            .run(self.read_whole(blob))
            .await
    }

    async fn read_whole(&self, blob: &BlobRef) -> Result<Vec<u8>, BlobError> {
        if let Some(Access::Path(path)) = &blob.access
            && let Ok(data) = tokio::fs::read(path).await
            && data.len() as u64 == blob.size
        {
            return Ok(data);
        }
        let mut data = Vec::with_capacity(usize::try_from(blob.size).unwrap_or(0).min(1 << 30));
        loop {
            let (part, eof) = self.read_at(blob, data.len() as u64, CHUNK).await?;
            data.extend_from_slice(&part);
            if eof || part.is_empty() {
                break;
            }
        }
        if data.len() as u64 != blob.size {
            return Err(BlobError::Refused(format!(
                "blob {} holds {} bytes, not the {} declared",
                blob.id,
                data.len(),
                blob.size
            )));
        }
        Ok(data)
    }

    /// Up to `max` bytes of a blob from `offset` (through the hub), and
    /// whether that's its end.
    pub async fn read_at(
        &self,
        blob: &BlobRef,
        offset: u64,
        max: usize,
    ) -> Result<(Vec<u8>, bool), BlobError> {
        let client = self.client()?;
        let request_id = self.request_id();
        let (tx, rx) = oneshot::channel();
        self.inner.reads.lock().insert(request_id, tx);
        let sent = client
            .send_blob(&BlobRead {
                request_id,
                blob_id: blob.id.clone(),
                offset,
                max_bytes: max.min(CHUNK) as u64,
            })
            .await;
        if let Err(e) = sent {
            self.inner.reads.lock().remove(&request_id);
            return Err(e);
        }
        drop(client);
        let data = rx.await.map_err(|_| BlobError::Interrupted)?;
        if !data.error.is_empty() {
            return Err(BlobError::Refused(data.error));
        }
        Ok((data.data, data.eof))
    }

    /// `data` as a new blob: written to the file the hub names (a local
    /// plugin), else sent through it.
    pub async fn create(&self, data: &[u8], content_type: &str) -> Result<BlobRef, BlobError> {
        trace::client("write blob")
            .with("blob.size", data.len())
            .run(self.create_whole(data, content_type))
            .await
    }

    async fn create_whole(&self, data: &[u8], content_type: &str) -> Result<BlobRef, BlobError> {
        // No SHA-256 said: the SDK carries no hashing of its own.
        let (blob, target) = self.open(data.len() as u64, vec![], content_type).await?;
        if let Some(Target::Path(path)) = &target
            && write_file(path, data).await.is_ok()
        {
            return Ok(blob);
        }
        self.write_parts(&blob, data).await?;
        Ok(blob)
    }

    /// A file's bytes as a new blob (read in parts, never whole in memory).
    pub async fn create_from_file(
        &self,
        file: &std::path::Path,
        content_type: &str,
    ) -> Result<BlobRef, BlobError> {
        trace::client("write blob")
            .run(self.copy_file(file, content_type))
            .await
    }

    async fn copy_file(
        &self,
        file: &std::path::Path,
        content_type: &str,
    ) -> Result<BlobRef, BlobError> {
        use tokio::io::AsyncReadExt;
        let io = |e: std::io::Error| BlobError::Refused(format!("{}: {e}", file.display()));
        let size = tokio::fs::metadata(file).await.map_err(io)?.len();
        let (blob, target) = self.open(size, vec![], content_type).await?;
        if let Some(Target::Path(path)) = &target
            && tokio::fs::copy(file, path).await.is_ok()
        {
            return Ok(blob);
        }
        let mut reader = tokio::fs::File::open(file).await.map_err(io)?;
        let mut offset = 0u64;
        let mut buf = vec![0; CHUNK];
        loop {
            let mut n = 0;
            while n < CHUNK {
                let read = reader.read(&mut buf[n..]).await.map_err(io)?;
                if read == 0 {
                    break;
                }
                n += read;
            }
            let last = offset + n as u64 >= size;
            self.write_part(&blob, offset, &buf[..n], last).await?;
            offset += n as u64;
            if last {
                return Ok(blob);
            }
        }
    }

    async fn open(
        &self,
        size: u64,
        sha256: Vec<u8>,
        content_type: &str,
    ) -> Result<(BlobRef, Option<Target>), BlobError> {
        let client = self.client()?;
        let request_id = self.request_id();
        let (tx, rx) = oneshot::channel();
        self.inner.creates.lock().insert(request_id, tx);
        let sent = client
            .send_blob(&BlobCreate {
                request_id,
                size,
                sha256,
                content_type: content_type.into(),
                direct: true,
            })
            .await;
        if let Err(e) = sent {
            self.inner.creates.lock().remove(&request_id);
            return Err(e);
        }
        drop(client);
        let created = rx.await.map_err(|_| BlobError::Interrupted)?;
        match created.blob {
            Some(blob) if created.error.is_empty() => Ok((blob, created.target)),
            _ => Err(BlobError::Refused(created.error)),
        }
    }

    async fn write_parts(&self, blob: &BlobRef, data: &[u8]) -> Result<(), BlobError> {
        if data.is_empty() {
            return self.write_part(blob, 0, &[], true).await;
        }
        let mut offset = 0;
        for part in data.chunks(CHUNK) {
            let last = offset + part.len() == data.len();
            self.write_part(blob, offset as u64, part, last).await?;
            offset += part.len();
        }
        Ok(())
    }

    /// One part; the last waits for the hub's answer.
    async fn write_part(
        &self,
        blob: &BlobRef,
        offset: u64,
        data: &[u8],
        last: bool,
    ) -> Result<(), BlobError> {
        let client = self.client()?;
        let rx = last.then(|| {
            let (tx, rx) = oneshot::channel();
            self.inner.writes.lock().insert(blob.id.clone(), tx);
            rx
        });
        client
            .send_blob(&BlobWrite {
                blob_id: blob.id.clone(),
                offset,
                data: data.to_vec(),
                last,
            })
            .await?;
        drop(client);
        let Some(rx) = rx else { return Ok(()) };
        let written = rx.await.map_err(|_| BlobError::Interrupted)?;
        if written.error.is_empty() {
            Ok(())
        } else {
            Err(BlobError::Refused(written.error))
        }
    }

    /// The hub's answers, routed by the reader.
    pub(crate) fn created(&self, answer: BlobCreated) {
        if let Some(tx) = self.inner.creates.lock().remove(&answer.request_id) {
            let _ = tx.send(answer);
        }
    }

    pub(crate) fn written(&self, answer: BlobWritten) {
        // A failed part is answered at once: whoever waits for the blob.
        if let Some(tx) = self.inner.writes.lock().remove(&answer.blob_id) {
            let _ = tx.send(answer);
        }
    }

    pub(crate) fn data(&self, answer: BlobData) {
        if let Some(tx) = self.inner.reads.lock().remove(&answer.request_id) {
            let _ = tx.send(answer);
        }
    }

    /// The connection ended: every request waiting on it is interrupted.
    pub(crate) fn connection_ended(&self) {
        self.inner.creates.lock().clear();
        self.inner.writes.lock().clear();
        self.inner.reads.lock().clear();
    }
}

async fn write_file(path: &str, data: &[u8]) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut file = tokio::fs::File::create(path).await?;
    file.write_all(data).await?;
    file.sync_all().await
}

/// What stands for a blob in a partition key: its SHA-256 in hex, else its
/// id (copies of one blob key alike).
pub fn key(r: &BlobRef) -> String {
    if r.sha256.is_empty() {
        r.id.clone()
    } else {
        hex(&r.sha256)
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A reference as JSON: `{"blob": {"id", "size", "sha256" (hex),
/// "content_type"}}`, the last two when known. Where it may be read from
/// (`path`, `url`) isn't part of it: that's per connection.
pub fn to_json(r: &BlobRef) -> serde_json::Value {
    let mut inner = serde_json::Map::new();
    inner.insert("id".into(), r.id.clone().into());
    inner.insert("size".into(), r.size.into());
    if !r.sha256.is_empty() {
        inner.insert("sha256".into(), hex(&r.sha256).into());
    }
    if !r.content_type.is_empty() {
        inner.insert("content_type".into(), r.content_type.clone().into());
    }
    serde_json::json!({ "blob": inner })
}

/// A reference from its JSON form ([`to_json`]).
pub fn from_json(json: &serde_json::Value) -> Result<BlobRef, String> {
    let inner = json
        .get("blob")
        .and_then(|b| b.as_object())
        .ok_or_else(|| format!("{json} isn't a blob reference ({{\"blob\": {{\"id\": …}}}})"))?;
    let id = inner
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|id| !id.is_empty())
        .ok_or("a blob reference needs its \"id\"")?;
    let size = inner
        .get("size")
        .map_or(Some(0), |v| v.as_u64())
        .ok_or("\"size\" must be a whole number")?;
    let sha256 = match inner.get("sha256") {
        None | Some(serde_json::Value::Null) => vec![],
        Some(v) => {
            let text = v.as_str().ok_or("\"sha256\" must be hex text")?;
            let bytes: Option<Vec<u8>> = (0..text.len())
                .step_by(2)
                .map(|i| {
                    text.get(i..i + 2)
                        .and_then(|b| u8::from_str_radix(b, 16).ok())
                })
                .collect();
            bytes
                .filter(|b| b.len() == 32 && text.len() == 64)
                .ok_or("\"sha256\" must be 64 hex digits")?
        }
    };
    let content_type = inner
        .get("content_type")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    Ok(BlobRef {
        id: id.into(),
        size,
        sha256,
        content_type,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_round_trip_through_json() {
        let r = BlobRef {
            id: "b1".into(),
            size: 5,
            sha256: vec![0xab; 32],
            content_type: "text/plain".into(),
            access: Some(crate::schema::payload::blob_ref::Access::Path("/x".into())),
            ..Default::default()
        };
        let json = to_json(&r);
        assert_eq!(json["blob"]["sha256"], "ab".repeat(32));
        assert!(
            json["blob"].get("path").is_none(),
            "access isn't part of it"
        );
        let back = from_json(&json).unwrap();
        assert_eq!(
            back,
            BlobRef {
                access: None,
                ..r.clone()
            }
        );
        assert_eq!(key(&r), "ab".repeat(32));
        assert_eq!(
            key(&BlobRef {
                sha256: vec![],
                ..r
            }),
            "b1"
        );
        assert!(from_json(&serde_json::json!({"blob": {}})).is_err());
        assert!(from_json(&serde_json::json!({"blob": {"id": "x", "sha256": "ab"}})).is_err());
    }
}
