//! Plugin packages in the shared store (`[cluster.files] share_packages`).
//!
//! An install unpacks and checks a package on the instance that took the
//! upload, as on a single server, then writes it here: every file once, by
//! its SHA-256 (`packages/blobs/<sha256>`), and an index of the package's
//! files (`packages/index/<id>/<version>-<tag>.json`, the tag being the
//! index's own hash), before the registry row names it (`install_path` =
//! `shared:<id>/<version>-<tag>`). Nothing here is ever changed: an upgrade
//! or a target merge writes a new index (files they share aren't written
//! again), and old ones go with the garbage once no row names them.
//!
//! Instances fetch what they need into `<[plugins] dir>/.shared/<id>/
//! <version>-<tag>/` when they need it ([`ensure`]): the root files and the
//! target that fits this machine to run a node or a configurator, only the
//! probes to run them. That folder is a cache, limited in size
//! (`max_package_cache_bytes`): what no row names goes at once, then the
//! least recently used, never what something here uses ([`Pin`]).

use super::files::SharedFiles;
use flwrs_plugin::package::Manifest;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::SystemTime;

const INDEX: &str = "packages/index";
const BLOBS: &str = "packages/blobs";
/// The cache's folder (beside the packages) fetches are written to first.
const FETCH: &str = ".fetch";
const FORMAT: u32 = 1;
/// An index is a list of file names and hashes.
const MAX_INDEX_BYTES: u64 = 16 << 20;

/// A package's files, as the shared store keeps them.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub(crate) struct Index {
    pub format: u32,
    pub id: String,
    pub version: String,
    /// The uploaded archive's hash (a merge keeps the first upload's).
    pub archive_sha256: String,
    /// Sorted by path.
    pub files: Vec<FileEntry>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub(crate) struct FileEntry {
    /// From the package root, `/`-separated.
    pub path: String,
    pub sha256: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub executable: bool,
}

impl Index {
    fn check(&self) -> Result<(), String> {
        if self.format != FORMAT {
            return Err(format!("format {} isn't known here", self.format));
        }
        for file in &self.files {
            if !valid_path(&file.path) {
                return Err(format!("{:?} isn't a package path", file.path));
            }
            if file.sha256.len() != 64 || !file.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(format!("{:?} has no SHA-256", file.path));
            }
        }
        Ok(())
    }
}

/// What a caller needs of a package.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scope {
    /// Everything but the targets this machine doesn't run: nodes,
    /// configurators, the plugin's files the API serves.
    Run,
    /// Only the plugin's probes.
    Probes,
}

fn valid_path(path: &str) -> bool {
    !path.is_empty()
        && !path.contains(['\\', ':'])
        && path
            .split('/')
            .all(|s| !s.is_empty() && s != "." && s != "..")
}

fn index_key(key: &str) -> String {
    format!("{INDEX}/{key}.json")
}

fn blob_key(sha256: &str) -> String {
    format!("{BLOBS}/{sha256}")
}

fn hex_sha256(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, bytes);
    digest
        .as_ref()
        .iter()
        .fold(String::with_capacity(64), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// A path below `root` from a package path.
fn below(root: &Path, path: &str) -> PathBuf {
    path.split('/').fold(root.to_path_buf(), |p, s| p.join(s))
}

#[cfg(unix)]
fn is_executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_: &std::fs::Metadata) -> bool {
    false
}

/// Every file below `root` (an unpacked package), with its hash (blocking).
pub(crate) fn scan(root: &Path) -> std::io::Result<Vec<FileEntry>> {
    let mut files = vec![];
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file() {
                let meta = entry.metadata()?;
                let rel = path
                    .strip_prefix(root)
                    .map_err(std::io::Error::other)?
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/");
                files.push(FileEntry {
                    sha256: sha256::try_digest(path.as_path())?,
                    size: meta.len(),
                    executable: is_executable(&meta),
                    path: rel,
                });
            }
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

/// Writes the files at `local` (path, SHA-256) that the store may lack,
/// then `index`; returns the package's key, `<id>/<version>-<tag>`.
pub(crate) async fn publish(
    shared: &SharedFiles,
    index: &Index,
    local: &[(PathBuf, String)],
) -> Result<String, String> {
    index.check()?;
    let mut written = HashSet::new();
    for (path, sha256) in local {
        if written.insert(sha256.as_str()) {
            shared.put_object(path, &blob_key(sha256)).await?;
        }
    }
    let bytes = serde_json::to_vec_pretty(index).map_err(|e| e.to_string())?;
    let key = format!(
        "{}/{}-{}",
        index.id,
        index.version,
        &hex_sha256(&bytes)[..32]
    );
    shared.put_bytes(&index_key(&key), bytes).await?;
    Ok(key)
}

/// Publishes the unpacked package at `dir`.
pub(crate) async fn publish_dir(
    shared: &SharedFiles,
    dir: &Path,
    id: &str,
    version: &str,
    archive_sha256: &str,
) -> Result<String, String> {
    let root = dir.to_path_buf();
    let files = tokio::task::spawn_blocking(move || scan(&root))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    let local: Vec<_> = files
        .iter()
        .map(|f| (below(dir, &f.path), f.sha256.clone()))
        .collect();
    let index = Index {
        format: FORMAT,
        id: id.into(),
        version: version.into(),
        archive_sha256: archive_sha256.into(),
        files,
    };
    publish(shared, &index, &local).await
}

/// Publishes a target merge: package `base`'s files with the targets in
/// `added_dirs` of the upload unpacked at `staged`, and the merged
/// `manifest` (its JSON). The archive hash stays `base`'s.
pub(crate) async fn publish_merge(
    shared: &SharedFiles,
    base: &str,
    staged: &Path,
    added_dirs: &[String],
    manifest: Vec<u8>,
) -> Result<String, String> {
    let mut index = self::index(shared, base).await?;
    let manifest_file = staged.join(format!(".manifest-{}", ulid::Ulid::generate()));
    tokio::fs::write(&manifest_file, &manifest)
        .await
        .map_err(|e| format!("{}: {e}", manifest_file.display()))?;
    let mut local = vec![(manifest_file.clone(), hex_sha256(&manifest))];
    index
        .files
        .retain(|f| f.path != flwrs_plugin::package::MANIFEST_FILE);
    index.files.push(FileEntry {
        path: flwrs_plugin::package::MANIFEST_FILE.into(),
        sha256: hex_sha256(&manifest),
        size: manifest.len() as u64,
        executable: false,
    });
    for dir in added_dirs {
        let dir = dir.trim_end_matches('/').to_string();
        let root = below(staged, &dir);
        let scanned = tokio::task::spawn_blocking({
            let root = root.clone();
            move || scan(&root)
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{}: {e}", root.display()))?;
        for mut file in scanned {
            local.push((below(&root, &file.path), file.sha256.clone()));
            file.path = format!("{dir}/{}", file.path);
            index.files.retain(|f| f.path != file.path);
            index.files.push(file);
        }
    }
    index.files.sort_by(|a, b| a.path.cmp(&b.path));
    let result = publish(shared, &index, &local).await;
    let _ = tokio::fs::remove_file(&manifest_file).await;
    result
}

/// This instance's copies of shared packages.
struct Cache {
    root: PathBuf,
    /// In use here: (plugin id, archive hash) → how many users. Keyed by
    /// the archive, so a target merge (a new index, the same archive)
    /// keeps the folder its running nodes use.
    pins: parking_lot::Mutex<HashMap<(String, String), usize>>,
    /// When each package (key) was last asked for, since the start.
    used: parking_lot::Mutex<HashMap<String, SystemTime>>,
    /// One fetch per package, and per blob, at a time.
    locks: parking_lot::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

static CACHE: OnceLock<Cache> = OnceLock::new();

/// Sets the cache's folder (`<[plugins] dir>/.shared`), once.
pub(crate) fn set_root(root: PathBuf) {
    let _ = CACHE.set(Cache {
        root,
        pins: parking_lot::Mutex::default(),
        used: parking_lot::Mutex::default(),
        locks: parking_lot::Mutex::default(),
    });
}

fn cache() -> Result<&'static Cache, String> {
    CACHE
        .get()
        .ok_or_else(|| "the shared package cache isn't set up".to_string())
}

impl Cache {
    fn lock_for(&self, name: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.locks
            .lock()
            .entry(name.to_string())
            .or_default()
            .clone()
    }

    fn dir(&self, key: &str) -> PathBuf {
        below(&self.root, key)
    }

    fn index_file(&self, key: &str) -> PathBuf {
        below(&self.root, &format!("{key}.json"))
    }
}

/// A package (by plugin and archive) in use here: its cached files stay
/// while this lives.
pub(crate) struct Pin {
    key: (String, String),
}

impl Pin {
    fn new(cache: &Cache, plugin_id: &str, archive_sha256: &str) -> Self {
        let key = (plugin_id.to_string(), archive_sha256.to_string());
        *cache.pins.lock().entry(key.clone()).or_default() += 1;
        Self { key }
    }
}

impl Drop for Pin {
    fn drop(&mut self) {
        if let Some(cache) = CACHE.get() {
            let mut pins = cache.pins.lock();
            if let Some(n) = pins.get_mut(&self.key) {
                *n -= 1;
                if *n == 0 {
                    pins.remove(&self.key);
                }
            }
        }
    }
}

/// The index of package `key`: from the cache, else from the store
/// (checked against its tag, then cached).
pub(crate) async fn index(shared: &SharedFiles, key: &str) -> Result<Index, String> {
    let cache = cache()?;
    let local = cache.index_file(key);
    if let Ok(bytes) = tokio::fs::read(&local).await
        && let Ok(index) = serde_json::from_slice::<Index>(&bytes)
    {
        return Ok(index);
    }
    let bytes = shared
        .read_bytes(&index_key(key), MAX_INDEX_BYTES)
        .await?
        .ok_or_else(|| format!("package {key} isn't in {}", shared.describe()))?;
    let tag = key.rsplit('-').next().unwrap_or_default();
    if hex_sha256(&bytes).get(..32) != Some(tag) {
        return Err(format!("package {key}'s index doesn't match its name"));
    }
    let index: Index =
        serde_json::from_slice(&bytes).map_err(|e| format!("package {key}'s index: {e}"))?;
    index
        .check()
        .map_err(|e| format!("package {key}'s index: {e}"))?;
    if let Some(parent) = local.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let partial = local.with_extension(format!("json.{}", ulid::Ulid::generate()));
    tokio::fs::write(&partial, &bytes)
        .await
        .map_err(|e| format!("{}: {e}", partial.display()))?;
    tokio::fs::rename(&partial, &local)
        .await
        .map_err(|e| format!("{}: {e}", local.display()))?;
    Ok(index)
}

/// The files of `index` that `scope` needs on this machine.
fn select<'a>(index: &'a Index, manifest: &Manifest, scope: Scope) -> Vec<&'a FileEntry> {
    match scope {
        Scope::Probes => {
            let probes: HashSet<&str> = manifest
                .probes
                .iter()
                .map(|p| p.executable.as_str())
                .collect();
            index
                .files
                .iter()
                .filter(|f| probes.contains(f.path.as_str()))
                .collect()
        }
        Scope::Run => {
            let caps = crate::modules::capabilities::host();
            let fit = manifest.fit(&caps).ok();
            let mine = fit.as_ref().map(|f| manifest.program_dir(f));
            let others: Vec<String> = manifest
                .targets
                .iter()
                .flatten()
                .filter(|t| Some(t.dir.as_str()) != mine)
                .map(|t| t.dir.trim_end_matches('/').to_string())
                .collect();
            index
                .files
                .iter()
                .filter(|f| {
                    !others.iter().any(|d| {
                        f.path == *d
                            || f.path
                                .strip_prefix(d.as_str())
                                .is_some_and(|rest| rest.starts_with('/'))
                    })
                })
                .collect()
        }
    }
}

/// Makes the files of package `key` that `scope` needs present in its
/// cache folder. Returns the pin (held while they're used) and whether
/// anything was fetched.
pub(crate) async fn ensure(
    shared: &SharedFiles,
    key: &str,
    plugin_id: &str,
    archive_sha256: &str,
    manifest: &Manifest,
    scope: Scope,
) -> Result<(Pin, bool), String> {
    let cache = cache()?;
    // Pinned before anything is fetched, so a sweep leaves it alone.
    let pin = Pin::new(cache, plugin_id, archive_sha256);
    let lock = cache.lock_for(key);
    let _one = lock.lock().await;
    let index = index(shared, key).await?;
    let dir = cache.dir(key);
    let mut fetched = false;
    for file in select(&index, manifest, scope) {
        let dest = below(&dir, &file.path);
        if tokio::fs::metadata(&dest)
            .await
            .is_ok_and(|m| m.is_file() && m.len() == file.size)
        {
            continue;
        }
        fetch_blob(shared, cache, file, &dest).await?;
        fetched = true;
    }
    cache.used.lock().insert(key.to_string(), SystemTime::now());
    if fetched {
        log::debug!("Shared packages: fetched {key} ({scope:?})");
    }
    Ok((pin, fetched))
}

async fn fetch_blob(
    shared: &SharedFiles,
    cache: &Cache,
    file: &FileEntry,
    dest: &Path,
) -> Result<(), String> {
    let lock = cache.lock_for(&format!("blob:{}", file.sha256));
    let _one = lock.lock().await;
    let fetch_dir = cache.root.join(FETCH);
    let parent = dest.parent().unwrap_or(Path::new("."));
    for dir in [&fetch_dir, &parent.to_path_buf()] {
        tokio::fs::create_dir_all(dir)
            .await
            .map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let partial = fetch_dir.join(&file.sha256);
    shared
        .download_checked(&blob_key(&file.sha256), &partial, dest, &file.sha256)
        .await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if file.executable { 0o755 } else { 0o644 };
        tokio::fs::set_permissions(dest, std::fs::Permissions::from_mode(mode))
            .await
            .map_err(|e| format!("{}: {e}", dest.display()))?;
    }
    Ok(())
}

/// A package folder in the cache.
#[derive(Debug)]
struct Cached {
    key: String,
    plugin_id: String,
    archive_sha256: Option<String>,
    bytes: u64,
    has_dir: bool,
    modified: SystemTime,
}

fn folder_bytes(dir: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            match entry.file_type() {
                Ok(t) if t.is_dir() => stack.push(entry.path()),
                Ok(t) if t.is_file() => total += entry.metadata().map_or(0, |m| m.len()),
                _ => {}
            }
        }
    }
    total
}

/// What's in the cache (blocking).
fn cached(root: &Path) -> Vec<Cached> {
    let mut out: HashMap<String, Cached> = HashMap::new();
    let Ok(plugins) = std::fs::read_dir(root) else {
        return vec![];
    };
    for plugin in plugins.flatten() {
        let id = plugin.file_name().to_string_lossy().into_owned();
        if id.starts_with('.') || !plugin.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(plugin.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            let file_name = entry.file_name().to_string_lossy().into_owned();
            let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
            let name = if is_dir {
                file_name
            } else if let Some(stem) = file_name.strip_suffix(".json") {
                stem.to_string()
            } else {
                continue; // a partial index
            };
            let key = format!("{id}/{name}");
            let item = out.entry(key.clone()).or_insert_with(|| Cached {
                key,
                plugin_id: id.clone(),
                archive_sha256: None,
                bytes: 0,
                has_dir: false,
                modified: SystemTime::UNIX_EPOCH,
            });
            let modified = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            item.modified = item.modified.max(modified);
            if is_dir {
                item.has_dir = true;
                item.bytes = folder_bytes(&entry.path());
            } else if let Ok(bytes) = std::fs::read(entry.path())
                && let Ok(index) = serde_json::from_slice::<Index>(&bytes)
            {
                item.archive_sha256 = Some(index.archive_sha256);
            }
        }
    }
    out.into_values().collect()
}

/// Removes the cached packages no row names (`live`: package keys) and
/// nothing here uses, then the least recently used others while the cache
/// is over `max_bytes`. Returns the bytes kept.
pub(crate) async fn sweep(live: &HashSet<String>, max_bytes: Option<u64>) -> u64 {
    let Ok(cache) = cache() else {
        return 0;
    };
    let root = cache.root.clone();
    let mut items = tokio::task::spawn_blocking(move || cached(&root))
        .await
        .unwrap_or_default();
    let pinned = |item: &Cached| {
        item.archive_sha256.as_ref().is_some_and(|archive| {
            cache
                .pins
                .lock()
                .contains_key(&(item.plugin_id.clone(), archive.clone()))
        })
    };
    // Least recently used first (asked for since the start, else the
    // folder's time).
    let used = cache.used.lock().clone();
    items.sort_by_key(|i| used.get(&i.key).copied().unwrap_or(i.modified));
    let mut total: u64 = items.iter().map(|i| i.bytes).sum();
    for item in &items {
        let unused = !live.contains(&item.key);
        let over = max_bytes.is_some_and(|max| total > max) && item.has_dir;
        if !(unused || over) || pinned(item) {
            continue;
        }
        let lock = cache.lock_for(&item.key);
        let Ok(_one) = lock.try_lock() else {
            continue; // being fetched
        };
        if pinned(item) {
            continue;
        }
        let dir = cache.dir(&item.key);
        if item.has_dir
            && let Err(e) = tokio::fs::remove_dir_all(&dir).await
        {
            log::warn!("Shared packages: couldn't remove {}: {e}", dir.display());
            continue;
        }
        if unused {
            let _ = tokio::fs::remove_file(cache.index_file(&item.key)).await;
            cache.used.lock().remove(&item.key);
        }
        total = total.saturating_sub(item.bytes);
        log::debug!(
            "Shared packages: removed the local copy of {} ({})",
            item.key,
            if unused {
                "no longer installed"
            } else {
                "cache full"
            }
        );
    }
    if let Some(max) = max_bytes
        && total > max
    {
        log::warn!(
            "Shared packages: the local copies take {total} bytes, more than max_package_cache_bytes ({max}): the rest is in use"
        );
    }
    total
}

/// Deletes the indexes no row names (`live`: package keys) and the files
/// no remaining index lists, once older than the grace. Returns how many
/// indexes and files. Run by one instance (the assigner).
pub(crate) async fn collect(
    shared: &SharedFiles,
    live: &HashSet<String>,
) -> Result<(usize, usize), String> {
    let prefix = format!("{INDEX}/");
    let mut kept = vec![];
    let mut indexes = 0;
    for entry in shared.list_all(INDEX).await? {
        let Some(key) = entry
            .key
            .strip_prefix(&prefix)
            .and_then(|k| k.strip_suffix(".json"))
        else {
            continue;
        };
        if !live.contains(key) && shared.past_grace(&entry) {
            shared.delete(&entry.key).await?;
            indexes += 1;
        } else {
            kept.push(entry.key);
        }
    }
    let mut listed = HashSet::new();
    for key in kept {
        let Some(bytes) = shared.read_bytes(&key, MAX_INDEX_BYTES).await? else {
            continue;
        };
        // Unreadable: nothing is deleted, rather than files it may list.
        let index: Index = serde_json::from_slice(&bytes).map_err(|e| format!("{key}: {e}"))?;
        listed.extend(index.files.into_iter().map(|f| f.sha256));
    }
    let mut files = 0;
    for entry in shared.list_all(BLOBS).await? {
        if !listed.contains(entry.name()) && shared.past_grace(&entry) {
            shared.delete(&entry.key).await?;
            files += 1;
        }
    }
    Ok((indexes, files))
}

#[cfg(test)]
#[path = "packages_tests.rs"]
mod tests;
