//! Local files: a folder on this machine as a location. Keys resolve inside
//! the root; symbolic links out of it are refused unless `follow_links`.
//! Whole-file writes go to a temporary file beside the target, then into
//! place (create-if-absent by a hard link, which fails if the target exists;
//! a rename where links aren't supported), so readers never see half a file.

use super::{
    Appender, Capabilities, Entry, ErrorKind, IfExists, Location, Reservation, Result,
    StorageError, Written, check_key,
};
use async_trait::async_trait;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncRead, AsyncSeekExt, AsyncWriteExt};

/// Temporary files' marker: `.<name>.flwrs-tmp-<ulid>`; listings skip them.
pub const TEMP_MARK: &str = ".flwrs-tmp-";

pub struct LocalLocation {
    root: PathBuf,
    /// The root with its links resolved, once it exists.
    real_root: parking_lot::Mutex<Option<PathBuf>>,
    follow_links: bool,
}

/// `root` and `prefix` as one path, for a reservation.
pub fn join_prefix(root: &str, prefix: &str) -> String {
    let prefix = prefix.trim_matches('/');
    if prefix.is_empty() {
        root.to_string()
    } else if root.is_empty() || root == "." {
        prefix.to_string()
    } else {
        Path::new(root).join(prefix).to_string_lossy().into_owned()
    }
}

/// Flushes a file written by other means (a copy) to disk.
fn sync_file(path: &Path) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .read(true)
        // Windows flushes only what's open for writing; elsewhere a copy of
        // a read-only file couldn't be opened so.
        .write(cfg!(windows))
        .open(path)?
        .sync_all()
}

impl LocalLocation {
    pub fn new(root: PathBuf, follow_links: bool) -> Result<Self> {
        let root = std::path::absolute(&root).map_err(|e| StorageError::io("root", &e))?;
        Ok(Self {
            root,
            real_root: parking_lot::Mutex::new(None),
            follow_links,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn real_root(&self) -> Option<PathBuf> {
        let mut real = self.real_root.lock();
        if real.is_none() {
            *real = std::fs::canonicalize(&self.root).ok();
        }
        real.clone()
    }

    /// The path of `key`, checked to stay in the root.
    pub fn path_of(&self, key: &str) -> Result<PathBuf> {
        check_key(key)?;
        let path = if key.is_empty() {
            self.root.clone()
        } else {
            self.root.join(key)
        };
        if !self.follow_links {
            self.check_inside(&path, key)?;
        }
        Ok(path)
    }

    /// The existing part of `path`, links resolved, must be in the root.
    fn check_inside(&self, path: &Path, key: &str) -> Result<()> {
        let Some(real_root) = self.real_root() else {
            return Ok(()); // nothing exists yet: no links either
        };
        let mut existing = path.to_path_buf();
        loop {
            if let Ok(real) = std::fs::canonicalize(&existing) {
                return if real.starts_with(&real_root) {
                    Ok(())
                } else {
                    Err(StorageError::refused(format!(
                        "path {key:?} leads out of the root through a symbolic link (set follow_links to allow it)"
                    )))
                };
            }
            if !existing.pop() {
                return Ok(());
            }
        }
    }

    fn key_of(&self, path: &Path) -> Option<String> {
        let rel = path.strip_prefix(&self.root).ok()?;
        let parts: Vec<String> = rel
            .components()
            .map(|c| c.as_os_str().to_str().map(str::to_string))
            .collect::<Option<_>>()?;
        Some(parts.join("/"))
    }

    fn entry(&self, path: &Path, meta: &std::fs::Metadata) -> Option<Entry> {
        Some(Entry {
            key: self.key_of(path)?,
            size: meta.len(),
            modify_time: meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .and_then(|d| i64::try_from(d.as_millis()).ok()),
            etag: None,
        })
    }

    fn list_blocking(&self, prefix: &str, recursive: bool) -> Result<Vec<Entry>> {
        let dir = self.path_of(prefix)?;
        let mut out = vec![];
        let mut stack = vec![dir];
        while let Some(dir) = stack.pop() {
            let read = match std::fs::read_dir(&dir) {
                Ok(r) => r,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(StorageError::io(&dir.display().to_string(), &e)),
            };
            for item in read {
                let item = item.map_err(|e| StorageError::io(&dir.display().to_string(), &e))?;
                let path = item.path();
                let name = item.file_name();
                let Some(name) = name.to_str() else {
                    continue; // not UTF-8: not a key
                };
                if name.contains(TEMP_MARK) {
                    continue;
                }
                let Ok(file_type) = item.file_type() else {
                    continue;
                };
                let meta = if file_type.is_symlink() {
                    if !self.follow_links {
                        continue;
                    }
                    match std::fs::metadata(&path) {
                        Ok(m) => m,
                        Err(_) => continue, // a dangling link
                    }
                } else {
                    match item.metadata() {
                        Ok(m) => m,
                        Err(_) => continue, // gone meanwhile
                    }
                };
                if meta.is_dir() {
                    if recursive {
                        stack.push(path);
                    }
                } else if meta.is_file()
                    && let Some(entry) = self.entry(&path, &meta)
                {
                    out.push(entry);
                }
            }
        }
        Ok(out)
    }

    /// A temporary file's path beside `target`.
    fn temp_beside(target: &Path) -> PathBuf {
        let name = target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        target.with_file_name(format!(".{name}{TEMP_MARK}{}", ulid::Ulid::generate()))
    }

    /// Puts the finished temporary file `temp` in place as `key`.
    fn commit(&self, temp: &Path, key: &str, if_exists: IfExists) -> Result<Written> {
        let result = self.commit_inner(temp, key, if_exists);
        let _ = std::fs::remove_file(temp);
        result
    }

    fn commit_inner(&self, temp: &Path, key: &str, if_exists: IfExists) -> Result<Written> {
        let target = self.path_of(key)?;
        match if_exists {
            IfExists::Overwrite => {
                std::fs::rename(temp, &target).map_err(|e| StorageError::io(key, &e))?;
                Ok(Written::At(key.to_string()))
            }
            IfExists::Skip | IfExists::Fail => match create_new(temp, &target) {
                Ok(()) => Ok(Written::At(key.to_string())),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    if if_exists == IfExists::Skip {
                        Ok(Written::Skipped)
                    } else {
                        Err(StorageError::new(
                            ErrorKind::Exists,
                            format!("{key} exists"),
                        ))
                    }
                }
                Err(e) => Err(StorageError::io(key, &e)),
            },
            IfExists::Unique => {
                for n in 0..10_000u32 {
                    let candidate = if n == 0 {
                        key.to_string()
                    } else {
                        numbered(key, n)
                    };
                    let path = self.path_of(&candidate)?;
                    match create_new(temp, &path) {
                        Ok(()) => return Ok(Written::At(candidate)),
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                        Err(e) => return Err(StorageError::io(&candidate, &e)),
                    }
                }
                Err(StorageError::refused(format!("{key}: no free name")))
            }
        }
    }
}

/// What local files can do.
pub const CAPABILITIES: Capabilities = Capabilities {
    append: true,
    local: true,
    ranged_reads: true,
    resumable_uploads: false,
};

/// `name-<n>.ext` for `name.ext`.
pub fn numbered(key: &str, n: u32) -> String {
    let (dir, name) = match key.rsplit_once('/') {
        Some((d, n)) => (format!("{d}/"), n),
        None => (String::new(), key),
    };
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{dir}{stem}-{n}.{ext}"),
        _ => format!("{dir}{name}-{n}"),
    }
}

/// `temp` becomes `target` only if `target` doesn't exist: a hard link
/// (atomic), else (no links on this file system) a check and a rename.
fn create_new(temp: &Path, target: &Path) -> std::io::Result<()> {
    match std::fs::hard_link(temp, target) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(e),
        Err(_) => {
            if target.exists() {
                return Err(std::io::ErrorKind::AlreadyExists.into());
            }
            std::fs::rename(temp, target)
        }
    }
}

fn make_parent(path: &Path, key: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| StorageError::io(key, &e))?;
    }
    Ok(())
}

fn blocking_error(e: tokio::task::JoinError) -> StorageError {
    StorageError::new(ErrorKind::Retryable, format!("a blocking task failed: {e}"))
}

struct LocalAppender {
    file: tokio::fs::File,
    len: u64,
    key: String,
}

#[async_trait]
impl Appender for LocalAppender {
    async fn write(&mut self, data: &[u8]) -> Result<()> {
        self.file
            .write_all(data)
            .await
            .map_err(|e| StorageError::io(&self.key, &e))?;
        self.len += data.len() as u64;
        Ok(())
    }

    async fn sync(&mut self) -> Result<()> {
        self.file
            .flush()
            .await
            .map_err(|e| StorageError::io(&self.key, &e))?;
        self.file
            .sync_data()
            .await
            .map_err(|e| StorageError::io(&self.key, &e))
    }

    fn len(&self) -> u64 {
        self.len
    }
}

#[async_trait]
impl Location for LocalLocation {
    fn describe(&self) -> String {
        self.root.display().to_string()
    }

    fn capabilities(&self) -> Capabilities {
        CAPABILITIES
    }

    fn reservation(&self, prefix: &str) -> Option<Reservation> {
        Some(Reservation::Path(join_prefix(
            &self.root.to_string_lossy(),
            prefix,
        )))
    }

    async fn list(&self, prefix: &str, recursive: bool) -> Result<Vec<Entry>> {
        let this = self.clone_light();
        let prefix = prefix.to_string();
        tokio::task::spawn_blocking(move || this.list_blocking(&prefix, recursive))
            .await
            .map_err(blocking_error)?
    }

    async fn stat(&self, key: &str) -> Result<Option<Entry>> {
        let path = self.path_of(key)?;
        match tokio::fs::metadata(&path).await {
            Ok(meta) if meta.is_file() => Ok(self.entry(&path, &meta)),
            Ok(_) => Ok(None),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(StorageError::io(key, &e)),
        }
    }

    async fn read(&self, key: &str, offset: u64) -> Result<Box<dyn AsyncRead + Send + Unpin>> {
        let path = self.path_of(key)?;
        let mut file = tokio::fs::File::open(&path)
            .await
            .map_err(|e| StorageError::io(key, &e))?;
        if offset > 0 {
            file.seek(std::io::SeekFrom::Start(offset))
                .await
                .map_err(|e| StorageError::io(key, &e))?;
        }
        Ok(Box::new(file))
    }

    fn local_path(&self, key: &str) -> Option<PathBuf> {
        self.path_of(key).ok()
    }

    async fn put(&self, key: &str, data: Vec<u8>, if_exists: IfExists) -> Result<Written> {
        let target = self.path_of(key)?;
        let this = self.clone_light();
        let key = key.to_string();
        tokio::task::spawn_blocking(move || {
            make_parent(&target, &key)?;
            let temp = Self::temp_beside(&target);
            let written = (|| {
                use std::io::Write;
                let mut f = std::fs::File::create(&temp)?;
                f.write_all(&data)?;
                f.sync_all()
            })();
            if let Err(e) = written {
                let _ = std::fs::remove_file(&temp);
                return Err(StorageError::io(&key, &e));
            }
            this.commit(&temp, &key, if_exists)
        })
        .await
        .map_err(blocking_error)?
    }

    async fn put_file(&self, key: &str, file: &Path, if_exists: IfExists) -> Result<Written> {
        let target = self.path_of(key)?;
        let this = self.clone_light();
        let key = key.to_string();
        let file = file.to_path_buf();
        tokio::task::spawn_blocking(move || {
            make_parent(&target, &key)?;
            let temp = Self::temp_beside(&target);
            // Moved when on the same file system, else copied.
            if std::fs::rename(&file, &temp).is_err() {
                let copied = std::fs::copy(&file, &temp).and_then(|_| sync_file(&temp));
                if let Err(e) = copied {
                    let _ = std::fs::remove_file(&temp);
                    return Err(StorageError::io(&key, &e));
                }
                let _ = std::fs::remove_file(&file);
            }
            this.commit(&temp, &key, if_exists)
        })
        .await
        .map_err(blocking_error)?
    }

    async fn appender(&self, key: &str) -> Result<Box<dyn Appender>> {
        let path = self.path_of(key)?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| StorageError::io(key, &e))?;
        }
        let file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .await
            .map_err(|e| StorageError::io(key, &e))?;
        let len = file
            .metadata()
            .await
            .map_err(|e| StorageError::io(key, &e))?
            .len();
        Ok(Box::new(LocalAppender {
            file,
            len,
            key: key.to_string(),
        }))
    }

    async fn delete(&self, key: &str) -> Result<()> {
        let path = self.path_of(key)?;
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(StorageError::io(key, &e)),
        }
    }

    async fn copy(&self, from: &str, to: &str) -> Result<()> {
        let source = self.path_of(from)?;
        let target = self.path_of(to)?;
        let (from, to) = (from.to_string(), to.to_string());
        tokio::task::spawn_blocking(move || {
            make_parent(&target, &to)?;
            let temp = Self::temp_beside(&target);
            // A hard link where the file system allows (same file, no copy).
            if std::fs::hard_link(&source, &temp).is_err() {
                std::fs::copy(&source, &temp).map_err(|e| StorageError::io(&from, &e))?;
            }
            std::fs::rename(&temp, &target).map_err(|e| {
                let _ = std::fs::remove_file(&temp);
                StorageError::io(&to, &e)
            })
        })
        .await
        .map_err(blocking_error)?
    }

    async fn rename(&self, from: &str, to: &str, if_exists: IfExists) -> Result<Written> {
        let source = self.path_of(from)?;
        let target = self.path_of(to)?;
        let this = self.clone_light();
        let (from, to) = (from.to_string(), to.to_string());
        tokio::task::spawn_blocking(move || {
            make_parent(&target, &to)?;
            if if_exists == IfExists::Overwrite {
                std::fs::rename(&source, &target).map_err(|e| StorageError::io(&from, &e))?;
                return Ok(Written::At(to));
            }
            // Through a link at the target, so an existing file is kept.
            let temp = Self::temp_beside(&target);
            std::fs::rename(&source, &temp).map_err(|e| StorageError::io(&from, &e))?;
            let written = this.commit_inner(&temp, &to, if_exists);
            match &written {
                Ok(Written::At(_)) => {
                    let _ = std::fs::remove_file(&temp);
                }
                // Not moved: back where it was.
                _ => {
                    let _ = std::fs::rename(&temp, &source);
                }
            }
            written
        })
        .await
        .map_err(blocking_error)?
    }
}

impl LocalLocation {
    /// A copy for a blocking task (the cached real root comes along).
    fn clone_light(&self) -> Self {
        Self {
            root: self.root.clone(),
            real_root: parking_lot::Mutex::new(self.real_root.lock().clone()),
            follow_links: self.follow_links,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    async fn text(loc: &LocalLocation, key: &str, offset: u64) -> String {
        let mut s = String::new();
        loc.read(key, offset)
            .await
            .unwrap()
            .read_to_string(&mut s)
            .await
            .unwrap();
        s
    }

    #[tokio::test]
    async fn conformance_and_appending() {
        let dir = tempfile::tempdir().unwrap();
        let loc = LocalLocation::new(dir.path().join("root"), false).unwrap();
        crate::storage::conformance::run(&loc).await;
        let mut a = loc.appender("log/x.log").await.unwrap();
        a.write(b"one\n").await.unwrap();
        a.write(b"two\n").await.unwrap();
        a.sync().await.unwrap();
        assert_eq!(a.len(), 8);
        drop(a);
        let a = loc.appender("log/x.log").await.unwrap();
        assert_eq!(a.len(), 8);
        assert_eq!(text(&loc, "log/x.log", 4).await, "two\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn links_out_of_the_root_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(dir.path().join("elsewhere")).unwrap();
        std::fs::write(dir.path().join("elsewhere/secret"), "s").unwrap();
        std::os::unix::fs::symlink(dir.path().join("elsewhere"), root.join("out")).unwrap();
        let loc = LocalLocation::new(root.clone(), false).unwrap();
        assert!(loc.read("out/secret", 0).await.is_err());
        assert!(loc.list("", true).await.unwrap().is_empty());
        let open = LocalLocation::new(root, true).unwrap();
        assert_eq!(text(&open, "out/secret", 0).await, "s");
        assert_eq!(open.list("", true).await.unwrap().len(), 1);
    }

    #[test]
    fn numbered_names() {
        assert_eq!(numbered("a/b.csv", 2), "a/b-2.csv");
        assert_eq!(numbered("b", 1), "b-1");
        assert_eq!(numbered(".hidden", 1), ".hidden-1");
        assert_eq!(
            Path::new(&join_prefix("/data", "in/")),
            Path::new("/data/in")
        );
        assert_eq!(join_prefix("/data", ""), "/data");
    }
}
