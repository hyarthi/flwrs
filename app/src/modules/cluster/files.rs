//! Shared files (`[cluster.files]`): every instance keeps the files uploaded
//! to nodes there, by their stored name (content-addressed: the name holds
//! the file's SHA-256), and fetches what it needs into its own
//! `[director] files_dir`, which works as a cache. A file is written here
//! before its row, so any instance that sees the row finds the file.
//! Plugin packages are kept here too (`packages.rs`).

use super::config::FilesSettings;
use flwrs_plugin_kit::storage::{IfExists, Location, LocationConfig, Secrets, transfer};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// Uploads' folder in the location (packages have their own, `packages.rs`).
const UPLOADS: &str = "uploads";
/// The local folder (in `files_dir`) fetches are written to first.
const FETCH: &str = ".fetch";
/// The local folder (beside the file) copies to upload are made in.
const PUBLISH: &str = ".publish";
/// How long the start waits for the location to answer.
const OPEN_TIMEOUT: Duration = Duration::from_secs(15);

pub(crate) struct SharedFiles {
    location: Arc<dyn Location>,
    grace: Duration,
    share_packages: bool,
    max_package_cache_bytes: Option<u64>,
    max_upload_cache_bytes: Option<u64>,
    /// One fetch per file at a time (they share the partial file).
    fetching: parking_lot::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl SharedFiles {
    /// The location itself (the blob store keeps blobs in it).
    pub(crate) fn location(&self) -> Arc<dyn Location> {
        self.location.clone()
    }
}

fn key(stored: &str) -> String {
    format!("{UPLOADS}/{stored}")
}

impl SharedFiles {
    /// Opens the location and checks that it answers. A relative local root
    /// is in the server's working folder.
    pub(crate) async fn open(settings: &FilesSettings) -> Result<Self, String> {
        let config: LocationConfig =
            serde_json::from_value(settings.location.clone()).map_err(|e| e.to_string())?;
        let secrets = Secrets {
            secret: settings.secret.clone(),
            credentials: settings.credentials.clone(),
            ca: settings.ca.clone(),
        };
        let location = config
            .open_with(Path::new("."), &secrets)
            .map_err(|e| e.to_string())?;
        if let LocationConfig::Local { .. } = config
            && let Some(dir) = location.local_path(UPLOADS)
        {
            tokio::fs::create_dir_all(&dir)
                .await
                .map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        match tokio::time::timeout(OPEN_TIMEOUT, location.list(UPLOADS, false)).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => return Err(format!("{}: {e}", location.describe())),
            Err(_) => {
                return Err(format!(
                    "{}: no answer in {}s",
                    location.describe(),
                    OPEN_TIMEOUT.as_secs()
                ));
            }
        }
        Ok(Self {
            location,
            grace: settings.grace,
            share_packages: settings.share_packages,
            max_package_cache_bytes: settings.max_package_cache_bytes,
            max_upload_cache_bytes: settings.max_upload_cache_bytes,
            fetching: parking_lot::Mutex::default(),
        })
    }

    pub(crate) fn describe(&self) -> String {
        self.location.describe()
    }

    /// Whether plugin packages are installed here (`share_packages`).
    pub(crate) fn share_packages(&self) -> bool {
        self.share_packages
    }

    /// `max_package_cache_bytes` (`None`: no limit).
    pub(crate) fn max_package_cache_bytes(&self) -> Option<u64> {
        self.max_package_cache_bytes
    }

    /// `max_upload_cache_bytes` (`None`: no limit).
    pub(crate) fn max_upload_cache_bytes(&self) -> Option<u64> {
        self.max_upload_cache_bytes
    }

    /// Writes the stored file at `local` (a file with that name already
    /// there is the same content: left as it is).
    pub(crate) async fn put(&self, local: &Path, stored: &str) -> Result<(), String> {
        self.put_object(local, &key(stored)).await
    }

    /// Writes the file at `local` as `key`, unless something is there
    /// already (keys are content-addressed: it's the same content).
    pub(crate) async fn put_object(&self, local: &Path, key: &str) -> Result<(), String> {
        let stored = key;
        let fail = |e: String| format!("{stored} to {}: {e}", self.describe());
        if self
            .location
            .stat(key)
            .await
            .map_err(|e| fail(e.to_string()))?
            .is_some()
        {
            return Ok(());
        }
        // The location consumes what it's given: a copy beside the file.
        let dir = local.parent().unwrap_or(Path::new(".")).join(PUBLISH);
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| fail(e.to_string()))?;
        let copy = dir.join(ulid::Ulid::generate().to_string());
        tokio::fs::copy(local, &copy)
            .await
            .map_err(|e| fail(e.to_string()))?;
        let result = self.location.put_file(key, &copy, IfExists::Skip).await;
        let _ = tokio::fs::remove_file(&copy).await;
        result.map(|_| ()).map_err(|e| fail(e.to_string()))
    }

    /// Writes `data` as `key` (replacing what's there).
    pub(crate) async fn put_bytes(&self, key: &str, data: Vec<u8>) -> Result<(), String> {
        self.location
            .put(key, data, IfExists::Overwrite)
            .await
            .map(|_| ())
            .map_err(|e| format!("{key} to {}: {e}", self.describe()))
    }

    /// The whole of a small file (at most `max` bytes); `None` if it's
    /// missing.
    pub(crate) async fn read_bytes(&self, key: &str, max: u64) -> Result<Option<Vec<u8>>, String> {
        use tokio::io::AsyncReadExt;
        let fail = |e: String| format!("{key} from {}: {e}", self.describe());
        let Some(entry) = self
            .location
            .stat(key)
            .await
            .map_err(|e| fail(e.to_string()))?
        else {
            return Ok(None);
        };
        if entry.size > max {
            return Err(fail(format!("{} bytes, more than {max}", entry.size)));
        }
        let reader = self
            .location
            .read(key, 0)
            .await
            .map_err(|e| fail(e.to_string()))?;
        let mut data = vec![];
        reader
            .take(max + 1)
            .read_to_end(&mut data)
            .await
            .map_err(|e| fail(e.to_string()))?;
        if data.len() as u64 > max {
            return Err(fail(format!("more than {max} bytes")));
        }
        Ok(Some(data))
    }

    /// Downloads `key` to `partial` (resumed if it's there from before),
    /// checks its SHA-256 and renames it to `dest`.
    pub(crate) async fn download_checked(
        &self,
        key: &str,
        partial: &Path,
        dest: &Path,
        sha256: &str,
    ) -> Result<(), String> {
        let fail = |e: String| format!("{key} from {}: {e}", self.describe());
        let file = transfer::download(&*self.location, key, partial)
            .await
            .map_err(|e| fail(e.to_string()))?;
        drop(file);
        let (check, expected) = (partial.to_path_buf(), sha256.to_string());
        let actual = tokio::task::spawn_blocking(move || sha256::try_digest(check.as_path()))
            .await
            .map_err(|e| fail(e.to_string()))?
            .map_err(|e| fail(e.to_string()))?;
        if actual != expected {
            transfer::discard(partial);
            return Err(fail(format!(
                "its content doesn't match its name (sha256 {actual}, not {expected})"
            )));
        }
        tokio::fs::rename(partial, dest)
            .await
            .map_err(|e| fail(e.to_string()))?;
        transfer::discard(partial);
        Ok(())
    }

    /// The files below `prefix`, every level.
    pub(crate) async fn list_all(
        &self,
        prefix: &str,
    ) -> Result<Vec<flwrs_plugin_kit::storage::Entry>, String> {
        self.location
            .list(prefix, true)
            .await
            .map_err(|e| format!("{prefix} on {}: {e}", self.describe()))
    }

    pub(crate) async fn delete(&self, key: &str) -> Result<(), String> {
        self.location
            .delete(key)
            .await
            .map_err(|e| format!("{key} on {}: {e}", self.describe()))
    }

    /// Whether an entry is older than the grace (unknown times aren't).
    pub(crate) fn past_grace(&self, entry: &flwrs_plugin_kit::storage::Entry) -> bool {
        let now = chrono::Utc::now().timestamp_millis();
        let grace = i64::try_from(self.grace.as_millis()).unwrap_or(i64::MAX);
        entry
            .modify_time
            .is_some_and(|t| now.saturating_sub(t) > grace)
    }

    /// Fetches `stored` into `files_dir` unless it's there, checking its
    /// content against `sha256` (a partial fetch is resumed next time).
    pub(crate) async fn fetch(
        &self,
        files_dir: &Path,
        stored: &str,
        sha256: &str,
    ) -> Result<(), String> {
        let lock = self
            .fetching
            .lock()
            .entry(stored.to_string())
            .or_default()
            .clone();
        let _one = lock.lock().await;
        let target = files_dir.join(stored);
        if tokio::fs::try_exists(&target).await.unwrap_or(false) {
            return Ok(());
        }
        let dir = files_dir.join(FETCH);
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        let partial = dir.join(stored);
        self.download_checked(&key(stored), &partial, &target, sha256)
            .await?;
        if let Ok(meta) = std::fs::metadata(&target) {
            let mut perms = meta.permissions();
            perms.set_readonly(true);
            let _ = std::fs::set_permissions(&target, perms);
        }
        self.fetching.lock().remove(stored);
        log::debug!("Shared files: fetched {stored}");
        Ok(())
    }

    /// Deletes the files no row names (`in_use`: stored names) that are
    /// older than the grace; returns how many. Run by one instance (the
    /// assigner).
    pub(crate) async fn collect(&self, in_use: &HashSet<String>) -> Result<usize, String> {
        let entries = self
            .location
            .list(UPLOADS, false)
            .await
            .map_err(|e| e.to_string())?;
        let mut deleted = 0;
        for entry in entries {
            let name = entry.name().to_string();
            if in_use.contains(&name) || !self.past_grace(&entry) {
                continue;
            }
            match self.location.delete(&entry.key).await {
                Ok(()) => deleted += 1,
                Err(e) => log::warn!("Shared files: couldn't delete {}: {e}", entry.key),
            }
        }
        Ok(deleted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(location: serde_json::Value) -> FilesSettings {
        FilesSettings {
            location,
            secret: None,
            credentials: None,
            ca: None,
            grace: Duration::from_secs(60),
            share_packages: true,
            max_package_cache_bytes: None,
            max_upload_cache_bytes: None,
        }
    }

    /// Two instances' caches on one store: what one puts, the other fetches
    /// and checks; unused files go only once past the grace.
    async fn round_trip(shared: SharedFiles, label: &str) {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::create_dir_all(&a).unwrap();
        let content = format!("model weights {label}");
        let sha = sha256::digest(content.as_bytes());
        let stored = format!("model_{sha}.onnx");
        std::fs::write(a.join(&stored), &content).unwrap();
        shared.put(&a.join(&stored), &stored).await.unwrap();
        shared.put(&a.join(&stored), &stored).await.unwrap(); // again: kept
        shared.fetch(&b, &stored, &sha).await.unwrap();
        assert_eq!(std::fs::read_to_string(b.join(&stored)).unwrap(), content);
        assert!(std::fs::read_dir(b.join(FETCH)).unwrap().next().is_none());
        shared.fetch(&b, &stored, &sha).await.unwrap(); // there: nothing to do
        // A name its content doesn't match is refused.
        let wrong = format!("other_{}.bin", "0".repeat(64));
        shared.put(&a.join(&stored), &wrong).await.unwrap();
        let e = shared.fetch(&b, &wrong, &"0".repeat(64)).await.unwrap_err();
        assert!(e.contains("doesn't match"), "{e}");
        assert!(!b.join(&wrong).exists());
        // Unused, but within the grace: kept.
        let in_use = HashSet::from([stored.clone()]);
        assert_eq!(shared.collect(&in_use).await.unwrap(), 0, "{label}");
        let past = SharedFiles {
            grace: Duration::ZERO,
            ..shared
        };
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert_eq!(past.collect(&in_use).await.unwrap(), 1, "{label}");
        let left = past.location.list(UPLOADS, false).await.unwrap();
        assert_eq!(left.len(), 1, "{label}");
        assert_eq!(left[0].name(), stored);
    }

    #[tokio::test]
    async fn on_a_folder() {
        let dir = tempfile::tempdir().unwrap();
        let shared = SharedFiles::open(&settings(
            serde_json::json!({"type": "local", "root": dir.path()}),
        ))
        .await
        .unwrap();
        round_trip(shared, "local").await;
    }

    #[tokio::test]
    async fn on_s3() {
        use flwrs_plugin_kit::storage::s3_test_server::{S3TestServer, SECRET_KEY};
        let dir = tempfile::tempdir().unwrap();
        let server = S3TestServer::start(&dir.path().join("s3")).await;
        server.bucket("shared");
        let mut settings = settings(server.location("shared", "flwrs"));
        settings.secret = Some(SECRET_KEY.into());
        let shared = SharedFiles::open(&settings).await.unwrap();
        round_trip(shared, "s3").await;
    }
}
