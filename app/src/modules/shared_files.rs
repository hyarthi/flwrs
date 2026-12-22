//! Where uploaded files live besides `[director] files_dir`: in cluster
//! mode, the shared store (`[cluster.files]`) every instance reads from,
//! with `files_dir` as this instance's cache. A file goes there before its
//! row is written ([`publish`]), and anything about to read a stored file
//! makes sure it's here first ([`ensure`]). On a single server both do
//! nothing, and `files_dir` is the only copy.
//!
//! In cluster mode the cache is trimmed ([`sweep`]): copies of files no
//! row names, then the least recently used beyond `[cluster.files]
//! max_upload_cache_bytes`; never a file a running scene uses ([`Pin`]) or
//! one used in the last [`RECENT`] (an upload between its file and its
//! row, a configurator run, a download).

use crate::modules::scene::service::SceneSnapshot;
use crate::modules::scene::service::uploads::stored_name;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

/// A copy used this recently stays, whatever the limit.
#[cfg_attr(
    not(feature = "cluster"),
    allow(dead_code, reason = "cluster mode's cache")
)]
pub(crate) const RECENT: Duration = Duration::from_secs(600);

/// Stored files in use here, and when each was last asked for.
#[derive(Default)]
struct Uses {
    pins: HashMap<String, usize>,
    used: HashMap<String, SystemTime>,
}

static USES: LazyLock<parking_lot::Mutex<Uses>> = LazyLock::new(Default::default);

fn touch(stored: &str) {
    USES.lock()
        .used
        .insert(stored.to_string(), SystemTime::now());
}

/// A stored file a running scene uses: its copy here stays while this
/// lives.
#[must_use]
pub(crate) struct Pin(String);

impl Pin {
    fn new(stored: String) -> Self {
        *USES.lock().pins.entry(stored.clone()).or_default() += 1;
        Self(stored)
    }
}

impl Drop for Pin {
    fn drop(&mut self) {
        let mut uses = USES.lock();
        if let Some(n) = uses.pins.get_mut(&self.0) {
            *n -= 1;
            if *n == 0 {
                uses.pins.remove(&self.0);
            }
        }
    }
}

impl std::fmt::Debug for Pin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Pin({})", self.0)
    }
}

/// Puts the stored file at `local` (named `stored`) where every instance
/// finds it. Before the row naming it is written.
pub(crate) async fn publish(local: &Path, stored: &str) -> Result<(), String> {
    touch(stored);
    #[cfg(feature = "cluster")]
    if let Some(shared) = crate::modules::cluster::files() {
        return shared.put(local, stored).await;
    }
    let _ = local;
    Ok(())
}

/// Whether uploads are shared with other instances ([`publish`] uploads).
pub(crate) fn shared() -> bool {
    #[cfg(feature = "cluster")]
    if crate::modules::cluster::files().is_some() {
        return true;
    }
    false
}

/// The stored file of upload `name` with content `sha256`, fetched into
/// `files_dir` if it isn't there.
pub(crate) async fn ensure(files_dir: &Path, name: &str, sha256: &str) -> Result<PathBuf, String> {
    let stored = stored_name(name, sha256);
    touch(&stored);
    #[cfg(feature = "cluster")]
    if let Some(shared) = crate::modules::cluster::files() {
        shared.fetch(files_dir, &stored, sha256).await?;
    }
    Ok(files_dir.join(stored))
}

/// Every upload of `snapshot`'s nodes, here (before they're run or
/// checked); the pins keep them while they're used.
pub(crate) async fn ensure_snapshot(
    files_dir: &Path,
    snapshot: &SceneSnapshot,
) -> Result<Vec<Pin>, String> {
    let mut pins = vec![];
    for upload in snapshot.nodes.iter().flat_map(|n| &n.uploads) {
        // Pinned first, so a sweep leaves a fresh fetch alone.
        pins.push(Pin::new(stored_name(&upload.name, &upload.sha256)));
        ensure(files_dir, &upload.name, &upload.sha256).await?;
    }
    Ok(pins)
}

/// A copy in the cache.
#[cfg(feature = "cluster")]
struct Copy {
    name: String,
    bytes: u64,
    last: SystemTime,
}

/// Trims the cache in `files_dir` (cluster mode): copies no row names
/// (`live`: stored names), then the least recently used beyond `max_bytes`;
/// never pinned or recent ones. Returns the bytes kept.
#[cfg(feature = "cluster")]
pub(crate) async fn trim(
    files_dir: &Path,
    live: &std::collections::HashSet<String>,
    max_bytes: Option<u64>,
) -> u64 {
    let dir = files_dir.to_path_buf();
    let mut copies: Vec<Copy> = tokio::task::spawn_blocking(move || {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return vec![];
        };
        entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let meta = e.metadata().ok()?;
                (!name.starts_with('.') && meta.is_file()).then(|| Copy {
                    name,
                    bytes: meta.len(),
                    last: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                })
            })
            .collect()
    })
    .await
    .unwrap_or_default();
    {
        let uses = USES.lock();
        for copy in &mut copies {
            if let Some(used) = uses.used.get(&copy.name) {
                copy.last = copy.last.max(*used);
            }
        }
    }
    copies.sort_by_key(|c| c.last);
    let now = SystemTime::now();
    let mut total: u64 = copies.iter().map(|c| c.bytes).sum();
    for copy in &copies {
        let unused = !live.contains(&copy.name);
        let over = max_bytes.is_some_and(|max| total > max);
        if !(unused || over) {
            continue;
        }
        {
            let uses = USES.lock();
            let recent = uses
                .used
                .get(&copy.name)
                .copied()
                .unwrap_or(copy.last)
                .max(copy.last);
            if uses.pins.contains_key(&copy.name)
                || now.duration_since(recent).unwrap_or_default() < RECENT
            {
                continue;
            }
        }
        let path = files_dir.join(&copy.name);
        writable(&path);
        match tokio::fs::remove_file(&path).await {
            Ok(()) => {
                total = total.saturating_sub(copy.bytes);
                USES.lock().used.remove(&copy.name);
                log::debug!(
                    "Shared files: removed the local copy of {} ({})",
                    copy.name,
                    if unused {
                        "no longer used"
                    } else {
                        "cache full"
                    }
                );
            }
            Err(e) => log::warn!("Shared files: couldn't remove {}: {e}", path.display()),
        }
    }
    if let Some(max) = max_bytes
        && total > max
    {
        log::warn!(
            "Shared files: the local copies take {total} bytes, more than max_upload_cache_bytes ({max}): the rest is in use"
        );
    }
    total
}

/// Copies are read-only; Windows won't delete those.
#[cfg(feature = "cluster")]
fn writable(path: &Path) {
    #[cfg(windows)]
    if let Ok(meta) = std::fs::metadata(path) {
        let mut perms = meta.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        let _ = std::fs::set_permissions(path, perms);
    }
    #[cfg(not(windows))]
    let _ = path;
}

/// [`trim`] with the scene service's files and the configured limit
/// (cluster mode only; a single server's `files_dir` is the only copy).
#[cfg(feature = "cluster")]
pub(crate) async fn sweep() {
    let Some(shared) = crate::modules::cluster::files() else {
        return;
    };
    let service = crate::modules::scene::service();
    match service.stored_files().await {
        Ok(live) => {
            trim(
                &service.files().files_dir,
                &live,
                shared.max_upload_cache_bytes(),
            )
            .await;
        }
        Err(e) => log::warn!("Shared files: couldn't list the files in use to trim the cache: {e}"),
    }
}

#[cfg(all(test, feature = "cluster"))]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn set_time(path: &Path, ago: Duration) {
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - ago).unwrap();
    }

    /// Unused copies go, then the oldest beyond the limit; pinned and
    /// recent ones stay.
    #[tokio::test]
    async fn the_cache_keeps_to_its_limit() {
        let dir = tempfile::tempdir().unwrap();
        let old = Duration::from_secs(3600);
        for (name, ago) in [
            ("gone_1.bin", old),
            ("a_2.bin", old * 3),
            ("b_3.bin", old * 2),
            ("pinned_4.bin", old * 4),
            ("fresh_5.bin", Duration::ZERO),
        ] {
            std::fs::write(dir.path().join(name), [0u8; 100]).unwrap();
            set_time(&dir.path().join(name), ago);
        }
        std::fs::create_dir(dir.path().join(".fetch")).unwrap();
        let live: HashSet<String> = ["a_2.bin", "b_3.bin", "pinned_4.bin", "fresh_5.bin"]
            .map(String::from)
            .into();
        let pin = Pin::new("pinned_4.bin".into());
        // No limit: only the unused one.
        assert_eq!(trim(dir.path(), &live, None).await, 400);
        assert!(!dir.path().join("gone_1.bin").exists());
        // 250 bytes: the oldest unpinned, not recent ones go (a, then b).
        assert_eq!(trim(dir.path(), &live, Some(250)).await, 200);
        assert!(!dir.path().join("a_2.bin").exists());
        assert!(!dir.path().join("b_3.bin").exists());
        assert!(dir.path().join("pinned_4.bin").exists());
        assert!(dir.path().join("fresh_5.bin").exists());
        drop(pin);
        assert_eq!(trim(dir.path(), &live, Some(150)).await, 100);
        assert!(!dir.path().join("pinned_4.bin").exists());
        assert!(dir.path().join(".fetch").exists());
    }
}
