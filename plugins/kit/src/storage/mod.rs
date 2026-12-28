//! Storage (feature `storage`): files on a location, for the file plugins.
//! One async trait, [`Location`], with a backend per kind of location
//! (local files; S3, GCS and Azure object stores; SFTP and FTP later), so the plugins work
//! the same on all of them. Keys are `/`-separated paths relative to the
//! location's root; a backend refuses keys that would leave it.
//!
//! Also what the plugins share around it: a location's settings
//! ([`LocationConfig`], tagged by `type`), path templates ([`template`]),
//! include / exclude globs ([`Filter`]) and file watching ([`watch`]).

pub mod args;
#[cfg(test)]
pub mod conformance;
pub mod local;
#[cfg(any(
    feature = "storage-s3",
    feature = "storage-gcs",
    feature = "storage-azure"
))]
pub mod object;
#[cfg(feature = "s3-test-server")]
pub mod s3_test_server;
pub mod template;
pub mod transfer;
pub mod watch;

#[cfg(any(
    feature = "storage-s3",
    feature = "storage-gcs",
    feature = "storage-azure"
))]
pub use object::{AzureAuth, AzureConfig, GcsConfig, S3Config, S3Provider, Secrets};

use async_trait::async_trait;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::AsyncRead;

/// A file (or object) found on a location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Its key: the path below the location's root, `/`-separated.
    pub key: String,
    pub size: u64,
    /// When it was last modified (Unix milliseconds), if the backend knows.
    pub modify_time: Option<i64>,
    /// The backend's version tag (an object store's ETag), if it has one.
    pub etag: Option<String>,
}

impl Entry {
    /// The last segment of the key.
    pub fn name(&self) -> &str {
        self.key.rsplit('/').next().unwrap_or(&self.key)
    }
}

/// What went wrong, and whether trying again later may help.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageError {
    pub kind: ErrorKind,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// No such file.
    NotFound,
    /// The target exists (writes that mustn't overwrite).
    Exists,
    /// Refused for good: a bad key, a permission, a backend that can't.
    Refused,
    /// May work later: the network, a busy server, a full disk.
    Retryable,
    /// The file isn't the version asked for any more (a read with a version
    /// check, [`Location::read_version`]): it changed since.
    Changed,
}

impl StorageError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn refused(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Refused, message)
    }

    pub fn retryable(&self) -> bool {
        self.kind == ErrorKind::Retryable
    }

    /// An I/O error on `what`: missing → `NotFound`, exists → `Exists`,
    /// permissions and bad names → `Refused`, the rest → `Retryable`.
    pub fn io(what: &str, e: &std::io::Error) -> Self {
        use std::io::ErrorKind as K;
        let kind = match e.kind() {
            K::NotFound => ErrorKind::NotFound,
            K::AlreadyExists => ErrorKind::Exists,
            K::PermissionDenied
            | K::InvalidInput
            | K::InvalidFilename
            | K::IsADirectory
            | K::NotADirectory
            | K::ReadOnlyFilesystem => ErrorKind::Refused,
            _ => ErrorKind::Retryable,
        };
        Self::new(kind, format!("{what}: {e}"))
    }
}

impl std::fmt::Display for StorageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for StorageError {}

pub type Result<T> = std::result::Result<T, StorageError>;

/// What a write does when its target exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum IfExists {
    /// Replaced.
    #[default]
    Overwrite,
    /// Not written (the write still succeeds).
    Skip,
    /// The write fails (for good).
    Fail,
    /// Written under the first free name: `name-1.ext`, `name-2.ext`, …
    Unique,
}

/// What a write did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Written {
    /// Written under this key.
    At(String),
    /// Skipped: the target existed (`IfExists::Skip`).
    Skipped,
}

/// What a backend can do beyond the common operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Capabilities {
    /// [`Location::appender`]: appending to a file in place.
    pub append: bool,
    /// [`Location::local_path`] gives the real file (watching, tailing,
    /// random access without a download).
    pub local: bool,
    /// [`Location::read`] from an offset reads only what's after it, and
    /// [`Location::read_version`] checks the version: a download can resume
    /// ([`transfer::download`]).
    pub ranged_reads: bool,
    /// [`Location::put_file_resumable`] goes on where an interrupted upload
    /// stopped (object stores' multipart uploads).
    pub resumable_uploads: bool,
}

/// An open file being appended to.
#[async_trait]
pub trait Appender: Send {
    /// Appends `data` (all of it, or an error).
    async fn write(&mut self, data: &[u8]) -> Result<()>;
    /// What's written so far is durable.
    async fn sync(&mut self) -> Result<()>;
    /// The file's length.
    fn len(&self) -> u64;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A place holding files: one backend's implementation.
#[async_trait]
pub trait Location: Send + Sync {
    /// For messages: the root (`/data/in`, `s3://bucket/prefix`).
    fn describe(&self) -> String;

    fn capabilities(&self) -> Capabilities;

    /// What a node using `prefix` of this location reserves on the server:
    /// a path (local roots) or a location (a URL), as the server compares
    /// them. `None`: nothing to reserve.
    fn reservation(&self, prefix: &str) -> Option<Reservation>;

    /// The files under the folder `prefix` (`""`: the root): only its own
    /// files, or with `recursive` those of every folder below too. Folders
    /// themselves aren't listed. In no particular order.
    async fn list(&self, prefix: &str, recursive: bool) -> Result<Vec<Entry>>;

    /// One file's entry, or `None` if it doesn't exist.
    async fn stat(&self, key: &str) -> Result<Option<Entry>>;

    /// The file's bytes from `offset` on, streamed.
    async fn read(&self, key: &str, offset: u64) -> Result<Box<dyn AsyncRead + Send + Unpin>>;

    /// [`Location::read`], only while the file is the version `etag` (an
    /// [`Entry::etag`]); else [`ErrorKind::Changed`]. Backends without
    /// versions read whatever is there.
    async fn read_version(
        &self,
        key: &str,
        offset: u64,
        etag: Option<&str>,
    ) -> Result<Box<dyn AsyncRead + Send + Unpin>> {
        let _ = etag;
        self.read(key, offset).await
    }

    /// The file on this machine's disk, if the backend has it there (local
    /// files): read in place, watched, seeked.
    fn local_path(&self, key: &str) -> Option<PathBuf>;

    /// Writes `data` as the whole file `key`, atomically: readers see the
    /// old file or the new one, never part of it.
    async fn put(&self, key: &str, data: Vec<u8>, if_exists: IfExists) -> Result<Written>;

    /// [`Location::put`] of a file on this machine (a rolled batch); the
    /// file is consumed (moved or copied, then removed).
    async fn put_file(&self, key: &str, file: &Path, if_exists: IfExists) -> Result<Written>;

    /// [`Location::put_file`] that an interruption (an error, a restart)
    /// doesn't start over: where [`Capabilities::resumable_uploads`], a large
    /// file goes up in parts, and what's uploaded is noted in the file
    /// `state` (the caller's, beside `file`), so a later call with the same
    /// unchanged `file` and `state` goes on from the last part done. `state`
    /// is removed once the file is written. Elsewhere: `put_file`.
    async fn put_file_resumable(
        &self,
        key: &str,
        file: &Path,
        if_exists: IfExists,
        state: &Path,
    ) -> Result<Written> {
        let _ = std::fs::remove_file(state);
        self.put_file(key, file, if_exists).await
    }

    /// Opens `key` for appending (created if missing, with its folders).
    /// Only where [`Capabilities::append`].
    async fn appender(&self, key: &str) -> Result<Box<dyn Appender>>;

    /// Deletes the file; a missing one is fine.
    async fn delete(&self, key: &str) -> Result<()>;

    /// Moves `from` to `to` (folders created).
    async fn rename(&self, from: &str, to: &str, if_exists: IfExists) -> Result<Written>;

    /// A short-lived URL to GET `key` (`write`: to PUT it) without this
    /// location's credentials, valid for `expires`: an object store's signed
    /// URL. `None`: the backend has none.
    async fn signed_url(
        &self,
        key: &str,
        write: bool,
        expires: std::time::Duration,
    ) -> Result<Option<String>> {
        let _ = (key, write, expires);
        Ok(None)
    }

    /// Copies `from` to `to`, replacing it: inside the backend where it can
    /// (an object store's copy, a hard link), else read and written.
    async fn copy(&self, from: &str, to: &str) -> Result<()> {
        use tokio::io::AsyncReadExt;
        let mut data = vec![];
        self.read(from, 0)
            .await?
            .read_to_end(&mut data)
            .await
            .map_err(|e| StorageError::io(from, &e))?;
        self.put(to, data, IfExists::Overwrite).await.map(|_| ())
    }
}

/// A resource a node reserves (see the server's reservations).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reservation {
    /// A file or folder on this machine (relative: to the node's folder).
    Path(String),
    /// A remote place, as a URL.
    Location(String),
}

/// A location's settings, tagged by `type` (one form per backend).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum LocationConfig {
    /// Files on this machine.
    Local {
        /// The folder everything is in (relative: in the node's folder).
        #[serde(default = "dot")]
        root: String,
        /// Symbolic links are followed, also out of the root.
        #[serde(default)]
        follow_links: bool,
    },
    /// S3 or an S3-compatible service.
    #[cfg(feature = "storage-s3")]
    S3(S3Config),
    /// Google Cloud Storage.
    #[cfg(feature = "storage-gcs")]
    Gcs(GcsConfig),
    /// Azure Blob Storage.
    #[cfg(feature = "storage-azure")]
    Azure(AzureConfig),
}

#[cfg(not(any(
    feature = "storage-s3",
    feature = "storage-gcs",
    feature = "storage-azure"
)))]
/// What an object store's settings leave out (no object stores in this build).
#[derive(Debug, Clone, Default)]
pub struct Secrets {
    pub secret: Option<String>,
    pub credentials: Option<String>,
    pub ca: Option<Vec<u8>>,
}

fn dot() -> String {
    ".".into()
}

impl Default for LocationConfig {
    fn default() -> Self {
        Self::Local {
            root: dot(),
            follow_links: false,
        }
    }
}

impl LocationConfig {
    /// The backend's name.
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Local { .. } => "local",
            #[cfg(feature = "storage-s3")]
            Self::S3(_) => "s3",
            #[cfg(feature = "storage-gcs")]
            Self::Gcs(_) => "gcs",
            #[cfg(feature = "storage-azure")]
            Self::Azure(_) => "azure",
        }
    }

    /// Whether it's files on this machine.
    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local { .. })
    }

    /// What the backend can do, from the settings alone.
    pub fn capabilities(&self) -> Capabilities {
        match self {
            Self::Local { .. } => local::CAPABILITIES,
            #[allow(unreachable_patterns)]
            _ => Capabilities {
                ranged_reads: true,
                resumable_uploads: true,
                ..Capabilities::default()
            },
        }
    }

    /// Every problem with the settings, before anything is opened.
    pub fn check(&self) -> Vec<String> {
        #[allow(unused_mut)]
        let mut problems = vec![];
        match self {
            Self::Local { .. } => {}
            #[cfg(feature = "storage-s3")]
            Self::S3(c) => c.check(&mut problems),
            #[cfg(feature = "storage-gcs")]
            Self::Gcs(c) => c.check(&mut problems),
            #[cfg(feature = "storage-azure")]
            Self::Azure(c) => c.check(&mut problems),
        }
        problems
    }

    /// What `prefix` of this location reserves, from the settings alone
    /// (before anything is opened): for the configurator. A local root is a
    /// path (declared by the schema); a remote location a URL.
    pub fn reservation(&self, prefix: &str) -> Option<Reservation> {
        match self {
            Self::Local { root, .. } => Some(Reservation::Path(local::join_prefix(root, prefix))),
            #[cfg(feature = "storage-s3")]
            Self::S3(c) => Some(Reservation::Location(c.url(prefix))),
            #[cfg(feature = "storage-gcs")]
            Self::Gcs(c) => Some(Reservation::Location(c.url(prefix))),
            #[cfg(feature = "storage-azure")]
            Self::Azure(c) => Some(Reservation::Location(c.url(prefix))),
        }
    }

    /// Opens the location; a relative local root is in `base` (the node's
    /// folder: the working directory).
    pub fn open(&self, base: &Path) -> Result<Arc<dyn Location>> {
        self.open_with(base, &Secrets::default())
    }

    /// [`LocationConfig::open`] with the secrets (object stores).
    pub fn open_with(&self, base: &Path, secrets: &Secrets) -> Result<Arc<dyn Location>> {
        let _ = secrets;
        match self {
            Self::Local { root, follow_links } => Ok(Arc::new(local::LocalLocation::new(
                base.join(root),
                *follow_links,
            )?)),
            #[cfg(feature = "storage-s3")]
            Self::S3(c) => Ok(Arc::new(object::open_s3(c, secrets)?)),
            #[cfg(feature = "storage-gcs")]
            Self::Gcs(c) => Ok(Arc::new(object::open_gcs(c, secrets)?)),
            #[cfg(feature = "storage-azure")]
            Self::Azure(c) => Ok(Arc::new(object::open_azure(c, secrets)?)),
        }
    }
}

/// Checks a key: relative, `/`-separated, no `.` / `..` / empty segments,
/// no backslashes or NUL. `""` is the root.
pub fn check_key(key: &str) -> Result<()> {
    if key.is_empty() {
        return Ok(());
    }
    let bad = |why: &str| Err(StorageError::refused(format!("path {key:?}: {why}")));
    if key.starts_with('/') {
        return bad("absolute paths aren't allowed (paths are below the location's root)");
    }
    if key.contains('\\') || key.contains('\0') {
        return bad("no backslashes or NUL characters");
    }
    for segment in key.split('/') {
        match segment {
            "" => return bad("an empty segment"),
            "." | ".." => return bad("no `.` or `..` segments"),
            s if cfg!(windows) && s.contains(':') => return bad("no `:` on Windows"),
            _ => {}
        }
    }
    Ok(())
}

/// `a` and `b` as one key (`""` is the root).
pub fn join(a: &str, b: &str) -> String {
    match (a.trim_end_matches('/'), b.trim_start_matches('/')) {
        ("", b) => b.to_string(),
        (a, "") => a.to_string(),
        (a, b) => format!("{a}/{b}"),
    }
}

/// The folder of a key (`""` for one at the root).
pub fn parent(key: &str) -> &str {
    key.rsplit_once('/').map_or("", |(p, _)| p)
}

/// Include / exclude globs on keys (`*` within a segment, `**` across,
/// `?`, `[…]`, `{a,b}`). No include: everything; an exclude wins.
#[derive(Debug, Clone)]
pub struct Filter {
    include: Option<globset::GlobSet>,
    exclude: Option<globset::GlobSet>,
}

impl Filter {
    pub fn new(include: &[String], exclude: &[String]) -> std::result::Result<Self, Vec<String>> {
        let mut problems = vec![];
        let mut set = |name: &str, globs: &[String]| {
            if globs.is_empty() {
                return None;
            }
            let mut builder = globset::GlobSetBuilder::new();
            for g in globs {
                match globset::GlobBuilder::new(g).literal_separator(true).build() {
                    Ok(glob) => {
                        builder.add(glob);
                    }
                    Err(e) => problems.push(format!("{name}: {g:?}: {e}")),
                }
            }
            builder.build().ok()
        };
        let include = set("include", include);
        let exclude = set("exclude", exclude);
        if problems.is_empty() {
            Ok(Self { include, exclude })
        } else {
            Err(problems)
        }
    }

    /// Whether `key` (relative to the listed folder) is taken.
    pub fn matches(&self, key: &str) -> bool {
        self.include.as_ref().is_none_or(|s| s.is_match(key))
            && !self.exclude.as_ref().is_some_and(|s| s.is_match(key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_stay_below_the_root() {
        for good in ["", "a", "a/b.csv", "in/2026/x y.txt"] {
            assert!(check_key(good).is_ok(), "{good}");
        }
        for bad in ["/a", "a/../b", "./a", "a//b", "a\\b", "..", "a/"] {
            assert!(check_key(bad).is_err(), "{bad}");
        }
        assert_eq!(join("", "a"), "a");
        assert_eq!(join("in/", "a/b"), "in/a/b");
        assert_eq!(parent("in/a/b"), "in/a");
        assert_eq!(parent("b"), "");
    }

    #[test]
    fn filters() {
        let f = Filter::new(&["**/*.csv".into(), "*.csv".into()], &["tmp/**".into()]).unwrap();
        assert!(f.matches("a.csv") && f.matches("x/y/a.csv"));
        assert!(!f.matches("tmp/a.csv") && !f.matches("a.txt"));
        let all = Filter::new(&[], &["*.part".into()]).unwrap();
        assert!(all.matches("x/a.part") && !all.matches("a.part"));
        assert!(Filter::new(&["[".into()], &[]).is_err());
    }

    #[test]
    fn settings() {
        let c: LocationConfig =
            serde_json::from_value(serde_json::json!({"type": "local"})).unwrap();
        assert_eq!(c, LocationConfig::default());
        assert_eq!(c.reservation("in"), Some(Reservation::Path("in".into())));
        let c: LocationConfig =
            serde_json::from_value(serde_json::json!({"type": "local", "root": "/data"})).unwrap();
        assert_eq!(c.reservation(""), Some(Reservation::Path("/data".into())));
        assert!(
            serde_json::from_value::<LocationConfig>(serde_json::json!({"type": "ftp"})).is_err()
        );
    }
}
