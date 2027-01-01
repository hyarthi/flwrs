//! Blob references (`BLOB_REF` fields) as the engine reads and makes them:
//! through the hub in the plugin ([`Hub`]), in memory in tests.

use flwrs_plugin::plugin::blob::Blobs;
use flwrs_plugin::schema::payload::BlobRef;
use flwrs_plugin_kit::binary::BinaryError;

/// Where blobs are read from and made.
pub trait BlobStore {
    fn read(&self, blob: &BlobRef) -> Result<Vec<u8>, BinaryError>;
    fn create(&self, data: Vec<u8>, content_type: &str) -> Result<BlobRef, BinaryError>;
}

/// The hub's blob store, from a transform's synchronous `process_event`:
/// each call waits in place (`block_in_place`), so the runtime needs at
/// least two threads.
#[derive(Clone)]
pub struct Hub(pub Blobs);

fn block<F: std::future::Future>(f: F) -> F::Output {
    let handle = tokio::runtime::Handle::current();
    tokio::task::block_in_place(|| handle.block_on(f))
}

impl BlobStore for Hub {
    fn read(&self, blob: &BlobRef) -> Result<Vec<u8>, BinaryError> {
        block(self.0.read(blob)).map_err(BinaryError::from)
    }

    fn create(&self, data: Vec<u8>, content_type: &str) -> Result<BlobRef, BinaryError> {
        block(self.0.create(&data, content_type)).map_err(BinaryError::from)
    }
}

/// Blobs kept in memory, for tests; `fail` makes every call fail.
#[cfg(test)]
#[derive(Default)]
pub struct Memory {
    pub blobs: parking_lot::Mutex<Vec<(BlobRef, Vec<u8>)>>,
    pub fail: Option<BinaryError>,
}

#[cfg(test)]
impl Memory {
    /// `data` stored, and its reference.
    pub fn put(&self, data: &[u8]) -> BlobRef {
        self.create(data.to_vec(), "").unwrap()
    }

    /// A blob's bytes and media type, by its id.
    pub fn get(&self, id: &str) -> (Vec<u8>, String) {
        let blobs = self.blobs.lock();
        let (r, data) = blobs.iter().find(|(r, _)| r.id == id).expect("a blob");
        (data.clone(), r.content_type.clone())
    }
}

#[cfg(test)]
impl BlobStore for Memory {
    fn read(&self, blob: &BlobRef) -> Result<Vec<u8>, BinaryError> {
        if let Some(e) = &self.fail {
            return Err(e.clone());
        }
        Ok(self.get(&blob.id).0)
    }

    fn create(&self, data: Vec<u8>, content_type: &str) -> Result<BlobRef, BinaryError> {
        if let Some(e) = &self.fail {
            return Err(e.clone());
        }
        let mut blobs = self.blobs.lock();
        let r = BlobRef {
            id: format!("b{}", blobs.len() + 1),
            size: data.len() as u64,
            content_type: content_type.into(),
            ..Default::default()
        };
        blobs.push((r.clone(), data));
        Ok(r)
    }
}
