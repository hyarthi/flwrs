//! The blob store (`[blobs]`, capability `BLOB_REF`): bytes kept outside
//! events, named by a [`BlobRef`]. Events too large for their scene or
//! their queue's store travel as a reference to a blob holding their body
//! (the hub's or the producer's fallback), and `BLOB_REF` payload fields
//! hold references to blobs.
//!
//! **Where.** A folder on this server (`[blobs] dir`), or in cluster mode
//! the shared files' location (`[cluster.files]`, under `blobs/`), so a
//! reference means the same blob on every instance. Keys are
//! `blobs/<day>/<id>` (`day` = the UTC date it was made), so the sweep lists
//! whole days.
//!
//! **Reaching it.** A plugin is handed, per connection, a file path (a
//! local plugin and a folder or local location), a short-lived signed URL
//! (an object store), or nothing: then it reads and writes through the hub
//! (`BLOB_READ`, `BLOB_WRITE`).
//!
//! **Lifetime.** No reference counts: each queue entry holds its own blob
//! (a second target gets a copy: a hard link, a store-side copy), deleted
//! when the entry leaves for good (delivered, dead-lettered, dropped,
//! purged); blobs older than `ttl` are swept as the backstop. A delivery
//! whose blob is gone fails for good, naming it.

use crate::modules::duration::parse_duration;
use flwrs_plugin::schema::payload::{BlobRef, blob_ref::Access};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The most bytes one `BLOB_READ` answer carries.
pub(crate) const CHUNK: usize = 1024 * 1024;
/// How often blobs past their TTL are swept.
const SWEEP_EVERY: Duration = Duration::from_secs(10 * 60);
/// A blob being written in parts is given up after this long without a part.
const PARTIAL_IDLE: Duration = Duration::from_secs(10 * 60);

/// `[blobs]` config section.
#[derive(Deserialize, Serialize, Clone, Debug, utoipa::ToSchema)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct BlobsConfig {
    /// The folder holding blobs on a single server (relative to the working
    /// folder). In cluster mode blobs live in `[cluster.files]`.
    #[schema(value_type = String)]
    pub dir: PathBuf,
    /// The default of scenes' `defaults.blob_fallback`: events over a
    /// scene's or a queue store's size limit travel as blobs (to plugins
    /// with the `BLOB_REF` capability) instead of being refused.
    pub fallback: bool,
    /// Blobs older than this are deleted (`30m`, `1d`, …): the backstop for
    /// ones no queue entry let go of.
    pub ttl: String,
    /// How long a signed URL handed to a plugin stays valid.
    pub url_ttl: String,
    /// The largest blob a plugin may create.
    pub max_blob_bytes: u64,
    /// The most bytes the hub loads into memory from a blob: an edge whose
    /// mapping, condition or key needs a blob event's payload, a reference
    /// turned into BYTES. Larger blobs fail such an edge.
    pub max_fetch_bytes: u64,
}

impl Default for BlobsConfig {
    fn default() -> Self {
        Self {
            dir: PathBuf::from("./blobs"),
            fallback: false,
            ttl: "1d".into(),
            url_ttl: "15m".into(),
            max_blob_bytes: 4 * 1024 * 1024 * 1024,
            max_fetch_bytes: 64 * 1024 * 1024,
        }
    }
}

impl BlobsConfig {
    pub(crate) fn read() -> Self {
        flwrs_core::config::read_struct(flwrs_core::config::main_config(), &["blobs".to_string()])
            .unwrap_or_default()
    }

    /// Every problem with the section.
    pub(crate) fn problems(&self) -> Vec<String> {
        let mut problems = vec![];
        for (key, value) in [("ttl", &self.ttl), ("url_ttl", &self.url_ttl)] {
            match parse_duration(value) {
                Ok(d) if d >= Duration::from_secs(60) => {}
                Ok(_) => problems.push(format!("[blobs] {key} must be at least a minute")),
                Err(e) => problems.push(format!("[blobs] {key}: {e}")),
            }
        }
        if self.max_fetch_bytes == 0 || self.max_blob_bytes == 0 {
            problems.push("[blobs] max_fetch_bytes and max_blob_bytes must be above 0".into());
        }
        problems
    }
}

/// Where blobs are kept.
enum Backend {
    /// A folder on this server.
    Folder(PathBuf),
    /// A storage location (cluster mode's shared files).
    #[cfg_attr(not(feature = "cluster"), allow(dead_code, reason = "cluster mode's"))]
    Location(Arc<dyn flwrs_plugin_kit_location::Location>),
}

/// The kit's location type where the build has it.
#[cfg(feature = "cluster")]
mod flwrs_plugin_kit_location {
    pub(crate) use flwrs_plugin_kit::storage::Location;
}
/// Builds without storage locations: never constructed.
#[cfg(not(feature = "cluster"))]
mod flwrs_plugin_kit_location {
    pub(crate) trait Location: Send + Sync {}
}

/// A blob being written in parts (`BLOB_WRITE`): to a file beside the
/// store, moved in once complete.
struct Partial {
    file: PathBuf,
    written: u64,
    size: u64,
    sha256: Vec<u8>,
    hasher: aws_lc_rs::digest::Context,
    touched: tokio::time::Instant,
}

/// Where a plugin writes a blob it creates itself.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Target {
    Path(String),
    #[cfg_attr(
        not(feature = "cluster"),
        allow(dead_code, reason = "object stores are cluster mode's")
    )]
    Url(String),
}

pub(crate) struct Blobs {
    backend: Backend,
    /// Folder for partial writes and downloads (beside the store's folder,
    /// or under the data folder).
    work: PathBuf,
    ttl: Duration,
    #[cfg_attr(
        not(feature = "cluster"),
        allow(dead_code, reason = "object stores are cluster mode's")
    )]
    url_ttl: Duration,
    max_blob_bytes: u64,
    max_fetch_bytes: u64,
    fallback: bool,
    partial: parking_lot::Mutex<HashMap<String, Arc<tokio::sync::Mutex<Partial>>>>,
    /// Blobs made here (by the hub or for a plugin), since the start.
    made: std::sync::atomic::AtomicU64,
}

static BLOBS: OnceLock<Blobs> = OnceLock::new();

/// The blob store, once [`init`] ran.
pub(crate) fn get() -> Option<&'static Blobs> {
    BLOBS.get()
}

/// Opens the store: the folder on a single server, the shared files in
/// cluster mode. Runs at start-up after cluster mode's `init`.
pub(crate) fn init() -> Result<(), String> {
    if BLOBS.get().is_some() {
        return Ok(());
    }
    let config = BlobsConfig::read();
    let problems = config.problems();
    if !problems.is_empty() {
        return Err(problems.join("; "));
    }
    let blobs = Blobs::new(&config, shared_location())?;
    let _ = BLOBS.set(blobs);
    Ok(())
}

#[cfg(feature = "cluster")]
fn shared_location() -> Option<Arc<dyn flwrs_plugin_kit_location::Location>> {
    crate::modules::cluster::files().map(|f| f.location())
}
#[cfg(not(feature = "cluster"))]
fn shared_location() -> Option<Arc<dyn flwrs_plugin_kit_location::Location>> {
    None
}

impl Blobs {
    fn new(
        config: &BlobsConfig,
        shared: Option<Arc<dyn flwrs_plugin_kit_location::Location>>,
    ) -> Result<Self, String> {
        let dur = |v: &str| parse_duration(v).map_err(|e| format!("[blobs]: {e}"));
        let work = config.dir.join(".work");
        std::fs::create_dir_all(&work)
            .map_err(|e| format!("[blobs] dir {}: {e}", config.dir.display()))?;
        let backend = match shared {
            Some(location) => Backend::Location(location),
            None => Backend::Folder(config.dir.clone()),
        };
        Ok(Self {
            backend,
            work,
            ttl: dur(&config.ttl)?,
            url_ttl: dur(&config.url_ttl)?,
            max_blob_bytes: config.max_blob_bytes,
            max_fetch_bytes: config.max_fetch_bytes,
            fallback: config.fallback,
            partial: Default::default(),
            made: Default::default(),
        })
    }

    /// For tests: a store in `dir`.
    #[cfg(test)]
    pub(crate) fn in_folder(dir: &Path) -> Self {
        let config = BlobsConfig {
            dir: dir.to_path_buf(),
            ..Default::default()
        };
        Self::new(&config, None).unwrap()
    }

    /// The work folder, made if missing (a test store's may be removed).
    fn work_dir(&self) -> &Path {
        let _ = std::fs::create_dir_all(&self.work);
        &self.work
    }

    /// Blobs made here since the start.
    #[cfg_attr(not(test), allow(dead_code, reason = "tests count them"))]
    pub(crate) fn made(&self) -> u64 {
        self.made.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// `[blobs] fallback`: scenes' default.
    pub(crate) fn fallback(&self) -> bool {
        self.fallback
    }

    /// A new blob's id and key.
    fn new_id() -> String {
        let day = chrono::Utc::now().format("%Y%m%d");
        format!("{day}-{}", ulid::Ulid::generate())
    }

    /// The store key of blob `id` (`<day>-<ulid>` → `blobs/<day>/<ulid>`).
    fn key(id: &str) -> Result<String, String> {
        let (day, rest) = id
            .split_once('-')
            .filter(|(d, r)| d.len() == 8 && d.bytes().all(|b| b.is_ascii_digit()) && r.len() == 26)
            .filter(|(_, r)| r.bytes().all(|b| b.is_ascii_alphanumeric()))
            .ok_or_else(|| format!("{id:?} isn't a blob id"))?;
        Ok(format!("blobs/{day}/{rest}"))
    }

    fn folder_path(dir: &Path, key: &str) -> PathBuf {
        dir.join(key.trim_start_matches("blobs/"))
    }

    /// Writes `data` as a new blob.
    pub(crate) async fn put(&self, data: Vec<u8>, content_type: &str) -> Result<BlobRef, String> {
        self.made.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let id = Self::new_id();
        let blob = BlobRef {
            id: id.clone(),
            size: data.len() as u64,
            sha256: sha256(&data),
            content_type: content_type.into(),
            expire_time: Some(self.expiry()),
            access: None,
        };
        self.store_bytes(&Self::key(&id)?, data).await?;
        Ok(blob)
    }

    async fn store_bytes(&self, key: &str, data: Vec<u8>) -> Result<(), String> {
        match &self.backend {
            Backend::Folder(dir) => {
                let path = Self::folder_path(dir, key);
                let temp = self.work_dir().join(ulid::Ulid::generate().to_string());
                write_file(&temp, &data).await?;
                move_in(&temp, &path).await
            }
            #[cfg(feature = "cluster")]
            Backend::Location(l) => l
                .put(key, data, flwrs_plugin_kit::storage::IfExists::Overwrite)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string()),
            #[cfg(not(feature = "cluster"))]
            Backend::Location(_) => Err("no storage location in this build".into()),
        }
    }

    fn expiry(&self) -> pbjson_types::Timestamp {
        let at = chrono::Utc::now() + self.ttl;
        pbjson_types::Timestamp {
            seconds: at.timestamp(),
            nanos: at.timestamp_subsec_nanos() as i32,
        }
    }

    /// A blob a plugin is to write (`BLOB_CREATE`): its reference and, if
    /// it asked and one exists, where to write it itself (`local`: the
    /// plugin runs on this machine). Its bytes may also come in `BLOB_WRITE`
    /// parts ([`Blobs::write`]), with or without a target.
    pub(crate) async fn create(
        &self,
        size: u64,
        sha256: Vec<u8>,
        content_type: &str,
        direct: bool,
        local: bool,
    ) -> Result<(BlobRef, Option<Target>), String> {
        if size > self.max_blob_bytes {
            return Err(format!(
                "{size} bytes is over the blob limit ({} bytes, [blobs] max_blob_bytes)",
                self.max_blob_bytes
            ));
        }
        if !sha256.is_empty() && sha256.len() != 32 {
            return Err("sha256 must be 32 bytes".into());
        }
        self.made.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let id = Self::new_id();
        let key = Self::key(&id)?;
        let blob = BlobRef {
            id: id.clone(),
            size,
            sha256: sha256.clone(),
            content_type: content_type.into(),
            expire_time: Some(self.expiry()),
            access: None,
        };
        let target = if direct {
            self.write_target(&key, local).await
        } else {
            None
        };
        // Parts may come either way (a plugin that can't use the target
        // sends them); the file is made with the first one.
        {
            let file = self
                .work_dir()
                .join(format!("{}.part", ulid::Ulid::generate()));
            self.partial.lock().insert(
                id,
                Arc::new(tokio::sync::Mutex::new(Partial {
                    file,
                    written: 0,
                    size,
                    sha256,
                    hasher: aws_lc_rs::digest::Context::new(&aws_lc_rs::digest::SHA256),
                    touched: tokio::time::Instant::now(),
                })),
            );
        }
        Ok((blob, target))
    }

    async fn write_target(&self, key: &str, local: bool) -> Option<Target> {
        match &self.backend {
            Backend::Folder(dir) if local => {
                let path = Self::folder_path(dir, key);
                tokio::fs::create_dir_all(path.parent()?).await.ok()?;
                Some(Target::Path(path.to_string_lossy().into_owned()))
            }
            Backend::Folder(_) => None,
            #[cfg(feature = "cluster")]
            Backend::Location(l) => {
                if local && let Some(path) = l.local_path(key) {
                    tokio::fs::create_dir_all(path.parent()?).await.ok()?;
                    return Some(Target::Path(path.to_string_lossy().into_owned()));
                }
                l.signed_url(key, true, self.url_ttl)
                    .await
                    .ok()
                    .flatten()
                    .map(Target::Url)
            }
            #[cfg(not(feature = "cluster"))]
            Backend::Location(_) => None,
        }
    }

    /// A part of a blob being written (`BLOB_WRITE`): in order; the last one
    /// checks the size (and the SHA-256 when declared) and stores it.
    pub(crate) async fn write(
        &self,
        id: &str,
        offset: u64,
        data: &[u8],
        last: bool,
    ) -> Result<(), String> {
        let partial = self
            .partial
            .lock()
            .get(id)
            .cloned()
            .ok_or_else(|| format!("blob {id} isn't being written"))?;
        let mut p = partial.lock().await;
        let fail = |this: &Self, message: String| {
            this.partial.lock().remove(id);
            message
        };
        if offset != p.written {
            return Err(fail(
                self,
                format!("blob {id}: part at {offset}, expected {}", p.written),
            ));
        }
        if p.written + data.len() as u64 > p.size {
            return Err(fail(
                self,
                format!("blob {id}: more than its {} bytes", p.size),
            ));
        }
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&p.file)
            .await
            .map_err(|e| format!("blob {id}: {e}"))?;
        file.write_all(data)
            .await
            .map_err(|e| format!("blob {id}: {e}"))?;
        p.hasher.update(data);
        p.written += data.len() as u64;
        p.touched = tokio::time::Instant::now();
        if !last {
            return Ok(());
        }
        file.sync_all()
            .await
            .map_err(|e| format!("blob {id}: {e}"))?;
        drop(file);
        self.partial.lock().remove(id);
        if p.written != p.size {
            let _ = tokio::fs::remove_file(&p.file).await;
            return Err(format!("blob {id}: {} bytes of {}", p.written, p.size));
        }
        let digest = p.hasher.clone().finish();
        if !p.sha256.is_empty() && digest.as_ref() != p.sha256.as_slice() {
            let _ = tokio::fs::remove_file(&p.file).await;
            return Err(format!(
                "blob {id}: its bytes don't match the declared sha256"
            ));
        }
        let key = Self::key(id)?;
        self.store_file(&key, &p.file).await
    }

    async fn store_file(&self, key: &str, file: &Path) -> Result<(), String> {
        match &self.backend {
            Backend::Folder(dir) => move_in(file, &Self::folder_path(dir, key)).await,
            #[cfg(feature = "cluster")]
            Backend::Location(l) => l
                .put_file(key, file, flwrs_plugin_kit::storage::IfExists::Overwrite)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string()),
            #[cfg(not(feature = "cluster"))]
            Backend::Location(_) => Err("no storage location in this build".into()),
        }
    }

    /// Whether the blob is there with its declared size (a producer's own
    /// write, checked before its event is taken).
    pub(crate) async fn check(&self, blob: &BlobRef) -> Result<(), String> {
        let key = Self::key(&blob.id)?;
        let size = match &self.backend {
            Backend::Folder(dir) => tokio::fs::metadata(Self::folder_path(dir, &key))
                .await
                .map(|m| Some(m.len()))
                .or_else(|e| match e.kind() {
                    std::io::ErrorKind::NotFound => Ok(None),
                    _ => Err(e.to_string()),
                })?,
            #[cfg(feature = "cluster")]
            Backend::Location(l) => l
                .stat(&key)
                .await
                .map_err(|e| e.to_string())?
                .map(|e| e.size),
            #[cfg(not(feature = "cluster"))]
            Backend::Location(_) => None,
        };
        match size {
            None => Err(format!("blob {} doesn't exist", blob.id)),
            Some(n) if n != blob.size => Err(format!(
                "blob {} holds {n} bytes, not the {} declared",
                blob.id, blob.size
            )),
            Some(_) => Ok(()),
        }
    }

    /// Part of a blob (`BLOB_READ`): up to `max` bytes (at most [`CHUNK`])
    /// from `offset`, and whether that's the end.
    pub(crate) async fn read(
        &self,
        id: &str,
        offset: u64,
        max: usize,
    ) -> Result<(Vec<u8>, bool), String> {
        let max = if max == 0 { CHUNK } else { max.min(CHUNK) };
        let key = Self::key(id)?;
        let mut reader = self.reader(&key, offset).await?;
        let mut data = vec![0; max];
        let mut n = 0;
        while n < max {
            let read = reader
                .read(&mut data[n..])
                .await
                .map_err(|e| format!("blob {id}: {e}"))?;
            if read == 0 {
                break;
            }
            n += read;
        }
        data.truncate(n);
        // At the end unless a byte follows (one more read tells).
        let eof = n < max || {
            let mut probe = [0u8; 1];
            reader.read(&mut probe).await.map_or(true, |r| r == 0)
        };
        Ok((data, eof))
    }

    async fn reader(
        &self,
        key: &str,
        offset: u64,
    ) -> Result<Box<dyn tokio::io::AsyncRead + Send + Unpin>, String> {
        match &self.backend {
            Backend::Folder(dir) => {
                use tokio::io::AsyncSeekExt;
                let path = Self::folder_path(dir, key);
                let mut file = tokio::fs::File::open(&path).await.map_err(|e| {
                    if e.kind() == std::io::ErrorKind::NotFound {
                        format!("blob {key} is gone (expired or deleted)")
                    } else {
                        format!("blob {key}: {e}")
                    }
                })?;
                file.seek(std::io::SeekFrom::Start(offset))
                    .await
                    .map_err(|e| format!("blob {key}: {e}"))?;
                Ok(Box::new(file))
            }
            #[cfg(feature = "cluster")]
            Backend::Location(l) => l.read(key, offset).await.map_err(|e| e.to_string()),
            #[cfg(not(feature = "cluster"))]
            Backend::Location(_) => Err("no storage location in this build".into()),
        }
    }

    /// A whole blob in memory, up to `[blobs] max_fetch_bytes`.
    pub(crate) async fn fetch(&self, blob: &BlobRef) -> Result<Vec<u8>, String> {
        if blob.size > self.max_fetch_bytes {
            return Err(format!(
                "blob {} is {} bytes, over [blobs] max_fetch_bytes ({})",
                blob.id, blob.size, self.max_fetch_bytes
            ));
        }
        let key = Self::key(&blob.id)?;
        let mut data = Vec::with_capacity(blob.size as usize);
        self.reader(&key, 0)
            .await?
            .take(self.max_fetch_bytes + 1)
            .read_to_end(&mut data)
            .await
            .map_err(|e| format!("blob {}: {e}", blob.id))?;
        if data.len() as u64 != blob.size {
            return Err(format!(
                "blob {} holds {} bytes, not the {} declared",
                blob.id,
                data.len(),
                blob.size
            ));
        }
        Ok(data)
    }

    /// A copy of a blob under a new id (another queue entry's own).
    pub(crate) async fn copy(&self, blob: &BlobRef) -> Result<BlobRef, String> {
        let id = Self::new_id();
        let (from, to) = (Self::key(&blob.id)?, Self::key(&id)?);
        match &self.backend {
            Backend::Folder(dir) => {
                let (source, target) = (Self::folder_path(dir, &from), Self::folder_path(dir, &to));
                let temp = self.work_dir().join(ulid::Ulid::generate().to_string());
                let linked = tokio::fs::hard_link(&source, &temp).await;
                if linked.is_err() {
                    tokio::fs::copy(&source, &temp)
                        .await
                        .map_err(|e| format!("blob {}: {e}", blob.id))?;
                }
                move_in(&temp, &target).await?;
            }
            #[cfg(feature = "cluster")]
            Backend::Location(l) => l.copy(&from, &to).await.map_err(|e| e.to_string())?,
            #[cfg(not(feature = "cluster"))]
            Backend::Location(_) => return Err("no storage location in this build".into()),
        }
        Ok(BlobRef {
            id,
            expire_time: Some(self.expiry()),
            access: None,
            ..blob.clone()
        })
    }

    /// Deletes a blob (a missing one is fine).
    pub(crate) async fn delete(&self, id: &str) {
        let Ok(key) = Self::key(id) else { return };
        let result = match &self.backend {
            Backend::Folder(dir) => {
                match tokio::fs::remove_file(Self::folder_path(dir, &key)).await {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
                    _ => Ok(()),
                }
            }
            #[cfg(feature = "cluster")]
            Backend::Location(l) => l.delete(&key).await.map_err(|e| e.to_string()),
            #[cfg(not(feature = "cluster"))]
            Backend::Location(_) => Ok(()),
        };
        if let Err(e) = result {
            log::warn!("Blobs: couldn't delete {id} (the sweep will): {e}");
        }
    }

    /// Where a plugin may read `blob` itself (`local`: it runs here): a
    /// path, a signed URL, or nothing (through the hub).
    pub(crate) async fn access(&self, blob: &BlobRef, local: bool) -> Option<Access> {
        let key = Self::key(&blob.id).ok()?;
        match &self.backend {
            Backend::Folder(dir) if local => Some(Access::Path(
                Self::folder_path(dir, &key).to_string_lossy().into_owned(),
            )),
            Backend::Folder(_) => None,
            #[cfg(feature = "cluster")]
            Backend::Location(l) => {
                if local && let Some(path) = l.local_path(&key) {
                    return Some(Access::Path(path.to_string_lossy().into_owned()));
                }
                l.signed_url(&key, false, self.url_ttl)
                    .await
                    .ok()
                    .flatten()
                    .map(Access::Url)
            }
            #[cfg(not(feature = "cluster"))]
            Backend::Location(_) => None,
        }
    }

    /// Deletes blobs of days past the TTL, and partial writes left idle.
    /// In cluster mode only the assigner sweeps the shared store.
    pub(crate) async fn sweep(&self) {
        let idle: Vec<String> = self
            .partial
            .lock()
            .iter()
            .filter(|(_, p)| {
                p.try_lock()
                    .is_ok_and(|p| p.touched.elapsed() > PARTIAL_IDLE)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in idle {
            let removed = self.partial.lock().remove(&id);
            if let Some(p) = removed {
                let file = p.lock().await.file.clone();
                let _ = tokio::fs::remove_file(file).await;
            }
        }
        // A day goes once the whole of it is past the TTL.
        let cutoff = chrono::Utc::now() - self.ttl - chrono::Duration::days(1);
        let cutoff = cutoff.format("%Y%m%d").to_string();
        match &self.backend {
            Backend::Location(_) if !crate::modules::cluster::is_assigner() => {}
            Backend::Folder(dir) => {
                let Ok(mut days) = tokio::fs::read_dir(dir).await else {
                    return;
                };
                while let Ok(Some(day)) = days.next_entry().await {
                    let name = day.file_name().to_string_lossy().into_owned();
                    if name.len() == 8
                        && name.bytes().all(|b| b.is_ascii_digit())
                        && name < cutoff
                        && let Err(e) = tokio::fs::remove_dir_all(day.path()).await
                    {
                        log::warn!("Blobs: couldn't sweep {name}: {e}");
                    }
                }
            }
            #[cfg(feature = "cluster")]
            Backend::Location(l) => {
                let Ok(entries) = l.list("blobs", true).await else {
                    return;
                };
                for entry in entries {
                    let day = entry.key.split('/').nth(1).unwrap_or_default();
                    if day.len() == 8 && day < cutoff.as_str() {
                        let _ = l.delete(&entry.key).await;
                    }
                }
            }
            #[cfg(not(feature = "cluster"))]
            Backend::Location(_) => {}
        }
    }

    /// The sweep, every [`SWEEP_EVERY`] until `stop`.
    pub(crate) async fn sweep_now_and_then(&self, stop: tokio_util::sync::CancellationToken) {
        loop {
            self.sweep().await;
            tokio::select! {
                _ = stop.cancelled() => return,
                _ = tokio::time::sleep(SWEEP_EVERY) => {}
            }
        }
    }
}

/// `event` kept in the blob store: the same event as a reference to a
/// blob holding its body.
pub(crate) async fn to_blob(
    event: crate::modules::hub::wire::DataEvent,
) -> Result<crate::modules::hub::wire::DataEvent, String> {
    use prost::Message;
    let blobs = get().ok_or("no blob store")?;
    let blob = blobs.put(event.body.to_vec(), EVENT_TYPE).await?;
    Ok(crate::modules::hub::wire::DataEvent {
        body: blob.encode_to_vec().into(),
        blob: true,
        ..event
    })
}

/// The media type of a blob holding an encoded `Event`.
pub(crate) const EVENT_TYPE: &str = "application/vnd.flwrs.event+protobuf";

/// A blob event's body (its encoded `Event`), fetched.
pub(crate) async fn fetch_event(
    event: &crate::modules::hub::wire::DataEvent,
) -> Result<Vec<u8>, String> {
    let blobs = get().ok_or("no blob store")?;
    let blob = event.blob_ref().ok_or("a blob event without a reference")?;
    blobs.fetch(&blob).await
}

/// A blob event of its own (another queue entry): the blob copied. Other
/// events as they are.
pub(crate) async fn own_copy(
    event: &crate::modules::hub::wire::DataEvent,
) -> Result<crate::modules::hub::wire::DataEvent, String> {
    use prost::Message;
    let Some(blob) = event.blob_ref() else {
        return Ok(event.clone());
    };
    let blobs = get().ok_or("no blob store")?;
    let copy = blobs.copy(&blob).await?;
    Ok(crate::modules::hub::wire::DataEvent {
        body: copy.encode_to_vec().into(),
        ..event.clone()
    })
}

/// A queue entry that's gone for good (delivered, dead-lettered, dropped):
/// its blob, if any, deleted in the background.
pub(crate) fn release(event: &crate::modules::hub::wire::DataEvent) {
    let (Some(blob), Some(blobs)) = (event.blob_ref(), get()) else {
        return;
    };
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move { blobs.delete(&blob.id).await });
    }
}

/// The store for blocking code (a mapping's conversions, run off the
/// runtime's workers).
pub(crate) struct BlockingIo {
    blobs: &'static Blobs,
    handle: tokio::runtime::Handle,
}

impl BlockingIo {
    /// Where there's a store; call from inside the runtime.
    pub(crate) fn new() -> Option<Self> {
        Some(Self {
            blobs: get()?,
            handle: tokio::runtime::Handle::current(),
        })
    }
}

impl flwrs_types::value::BlobIo for BlockingIo {
    fn fetch(&self, blob: &BlobRef) -> Result<Vec<u8>, String> {
        self.handle.block_on(self.blobs.fetch(blob))
    }
    fn put(&self, data: Vec<u8>, content_type: &str) -> Result<BlobRef, String> {
        self.handle.block_on(self.blobs.put(data, content_type))
    }
}

/// No store: refuses, and remembers that it was asked. Tells whether a
/// conversion needs the store at all, without waiting for it.
#[derive(Default)]
pub(crate) struct NoIo(std::sync::atomic::AtomicBool);

impl NoIo {
    /// Whether a blob was to be read or written: the result is an error then.
    pub(crate) fn asked(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn refuse<T>(&self) -> Result<T, String> {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
        Err("needs the blob store".into())
    }
}

impl flwrs_types::value::BlobIo for NoIo {
    fn fetch(&self, _: &BlobRef) -> Result<Vec<u8>, String> {
        self.refuse()
    }
    fn put(&self, _: Vec<u8>, _: &str) -> Result<BlobRef, String> {
        self.refuse()
    }
}

fn sha256(data: &[u8]) -> Vec<u8> {
    aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, data)
        .as_ref()
        .to_vec()
}

async fn write_file(path: &Path, data: &[u8]) -> Result<(), String> {
    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(|e| format!("{}: {e}", path.display()))?;
    file.write_all(data)
        .await
        .map_err(|e| format!("{}: {e}", path.display()))?;
    file.sync_all()
        .await
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Moves `temp` to `path`, its folder made.
async fn move_in(temp: &Path, path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    tokio::fs::rename(temp, path).await.map_err(|e| {
        let _ = std::fs::remove_file(temp);
        format!("{}: {e}", path.display())
    })
}

/// A process-wide store for tests (the hub and the director use the global
/// one), in a folder of its own that goes when the last [`Guard`] does.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    static USERS: parking_lot::Mutex<usize> = parking_lot::Mutex::new(0);

    pub(crate) struct Guard(());

    fn dir() -> PathBuf {
        std::env::temp_dir().join(format!("flwrs-blobs-test-{}", std::process::id()))
    }

    /// The global store, set to the test folder; kept while the guard is.
    pub(crate) fn store() -> Guard {
        *USERS.lock() += 1;
        let _ = BLOBS.set(Blobs::in_folder(&dir()));
        Guard(())
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            let mut users = USERS.lock();
            *users -= 1;
            if *users == 0 {
                let _ = std::fs::remove_dir_all(dir());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn blobs_are_written_read_copied_and_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = Blobs::in_folder(dir.path());
        let blob = blobs
            .put(b"hello world".to_vec(), "text/plain")
            .await
            .unwrap();
        assert_eq!((blob.size, blob.sha256.len()), (11, 32));
        assert_eq!(blobs.fetch(&blob).await.unwrap(), b"hello world");
        assert_eq!(
            blobs.read(&blob.id, 6, 3).await.unwrap(),
            (b"wor".to_vec(), false)
        );
        assert_eq!(
            blobs.read(&blob.id, 6, 0).await.unwrap(),
            (b"world".to_vec(), true)
        );
        blobs.check(&blob).await.unwrap();
        let copy = blobs.copy(&blob).await.unwrap();
        assert_ne!(copy.id, blob.id);
        blobs.delete(&blob.id).await;
        assert!(blobs.fetch(&blob).await.unwrap_err().contains("gone"));
        assert_eq!(blobs.fetch(&copy).await.unwrap(), b"hello world");
        // A local plugin reads it by path; a remote one through the hub.
        assert!(matches!(
            blobs.access(&copy, true).await,
            Some(Access::Path(_))
        ));
        assert_eq!(blobs.access(&copy, false).await, None);
        assert!(Blobs::key("../etc").is_err());
    }

    #[tokio::test]
    async fn blobs_are_written_in_parts_and_checked() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = Blobs::in_folder(dir.path());
        let data = b"0123456789";
        let (blob, target) = blobs
            .create(10, sha256(data), "", false, true)
            .await
            .unwrap();
        assert_eq!(target, None);
        blobs.write(&blob.id, 0, &data[..4], false).await.unwrap();
        assert!(
            blobs.write(&blob.id, 0, &data[4..], true).await.is_err(),
            "out of order"
        );
        // A failed part ends the write.
        assert!(blobs.write(&blob.id, 4, &data[4..], true).await.is_err());
        let (blob, _) = blobs
            .create(10, sha256(data), "", false, true)
            .await
            .unwrap();
        blobs.write(&blob.id, 0, &data[..4], false).await.unwrap();
        blobs.write(&blob.id, 4, &data[4..], true).await.unwrap();
        assert_eq!(blobs.fetch(&blob).await.unwrap(), data);
        // A wrong hash is refused.
        let (bad, _) = blobs.create(2, vec![0; 32], "", false, true).await.unwrap();
        assert!(
            blobs
                .write(&bad.id, 0, b"ab", true)
                .await
                .unwrap_err()
                .contains("sha256")
        );
        // Direct: a local plugin writes a path itself.
        let (direct, target) = blobs.create(3, vec![], "", true, true).await.unwrap();
        let Some(Target::Path(path)) = target else {
            panic!("{target:?}")
        };
        std::fs::write(&path, b"abc").unwrap();
        blobs.check(&direct).await.unwrap();
        assert!(
            blobs
                .create(u64::MAX, vec![], "", false, true)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn old_days_are_swept() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = Blobs::in_folder(dir.path());
        let kept = blobs.put(b"new".to_vec(), "").await.unwrap();
        let old = dir.path().join("20000101");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("01ARZ3NDEKTSV4RRFFQ69G5FAV"), b"old").unwrap();
        blobs.sweep().await;
        assert!(!old.exists());
        assert_eq!(blobs.fetch(&kept).await.unwrap(), b"new");
    }
}
