//! Node queues in SQLite files: `<spool_dir>/<scene-id>/<node-id>.<ulid>.db`,
//! one per queue (WAL; `synchronous` NORMAL for spill queues, FULL for
//! durable ones; incremental vacuum), each with an
//! `events(seq, enqueue_time, size, header, event)` table. A fresh start of
//! a durable queue adopts the node's files: the oldest is kept, newer ones
//! (e.g. of a queue a reload replaced before a crash) are merged into it.
//! Writes leave `min_free_bytes` free on the device.

use super::codec::{decode, encode_header};
use super::dedup::KeyId;
use super::index::{LIST_CHUNK, Listing};
use super::store::{Durability, Fence, LiveQueues, Opened, QueueBackend, QueueId, QueueStore, Row};
use crate::modules::hub::wire::DataEvent;
use async_trait::async_trait;
use flwrs_core::sqlite::rusqlite::{self, params};
use flwrs_core::sqlite::{Options, Pool, Synchronous};
use flwrs_core::store::StoreError;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// A SQLite store's node queues: files under `root`.
pub(crate) struct SqliteQueues {
    name: String,
    root: PathBuf,
    min_free_bytes: u64,
    /// Open key files (`<node-id>.dedup`), by path. Held while one is opened
    /// or deleted, so nobody opens it twice or while it goes.
    keys: tokio::sync::Mutex<std::collections::HashMap<PathBuf, Pool>>,
}

impl SqliteQueues {
    pub(crate) fn new(name: &str, root: PathBuf, min_free_bytes: u64) -> Self {
        Self {
            name: name.to_string(),
            root,
            min_free_bytes,
            keys: Default::default(),
        }
    }

    fn keys_file(&self, scene: &str, node: &str) -> PathBuf {
        self.scene_dir(scene).join(format!("{node}.dedup"))
    }

    /// A node's seen keys; `None` when there's no file and `create` is off.
    async fn keys(
        &self,
        scene: &str,
        node: &str,
        create: bool,
    ) -> Result<Option<Pool>, StoreError> {
        let file = self.keys_file(scene, node);
        let mut open = self.keys.lock().await;
        if let Some(pool) = open.get(&file) {
            return Ok(Some(pool.clone()));
        }
        if !create && !file.exists() {
            return Ok(None);
        }
        tokio::fs::create_dir_all(self.scene_dir(scene))
            .await
            .map_err(|e| StoreError::Unavailable(format!("{}: {e}", file.display())))?;
        let pool = Pool::open(
            Options::new(&file)
                .create_if_missing(true)
                .wal(true)
                .synchronous(Synchronous::Normal)
                .auto_vacuum_incremental(true)
                .max_connections(1),
        )
        .await?;
        pool.call(|c| {
            c.execute_batch(
                "CREATE TABLE IF NOT EXISTS keys (
                    dedup_key BLOB    NOT NULL PRIMARY KEY,
                    seen_time INTEGER NOT NULL
                ) WITHOUT ROWID;
                CREATE INDEX IF NOT EXISTS keys__seen_time_idx ON keys (seen_time)",
            )
        })
        .await?;
        open.insert(file, pool.clone());
        Ok(Some(pool))
    }

    /// Closes the key files under `path` that are open. Nobody opens one
    /// until the returned guard goes: after they were deleted.
    async fn close_keys(&self, path: &Path) -> impl Sized + '_ {
        let mut open = self.keys.lock().await;
        open.retain(|file, pool| {
            let close = file.starts_with(path);
            if close {
                pool.close();
            }
            !close
        });
        open
    }

    fn scene_dir(&self, scene: &str) -> PathBuf {
        self.root.join(scene)
    }
}

#[async_trait]
impl QueueBackend for SqliteQueues {
    fn name(&self) -> &str {
        &self.name
    }

    fn dedup(&self) -> Option<&dyn super::dedup::DedupStore> {
        Some(self)
    }

    async fn init(&self) -> Result<(), StoreError> {
        tokio::fs::create_dir_all(&self.root).await.map_err(|e| {
            StoreError::Unavailable(format!("spool folder {}: {e}", self.root.display()))
        })
    }

    async fn collect_garbage(&self, live: &LiveQueues) {
        let Ok(mut entries) = tokio::fs::read_dir(&self.root).await else {
            return; // nothing there
        };
        let mut removed = 0;
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let scene = entry.file_name().to_string_lossy().into_owned();
            if scene == crate::modules::director::tunnel_log::TUNNELS_DIR {
                continue; // tunnel logs: not node queues
            }
            let Some(nodes) = live.get(&scene) else {
                match tokio::fs::remove_dir_all(&path).await {
                    Ok(()) => removed += 1,
                    Err(err) => log::warn!("Spool: couldn't remove {}: {err}", path.display()),
                }
                continue;
            };
            for file in db_files(&path) {
                if !nodes.contains(node_of(&file)) {
                    delete_files(&file).await;
                    removed += 1;
                }
            }
        }
        if removed > 0 {
            log::info!(
                "Spool: removed {removed} orphaned entries from {}",
                self.root.display()
            );
        }
    }

    async fn prepare_scene(
        &self,
        scene: &str,
        durable: &HashSet<String>,
        fence: Fence,
    ) -> Result<(), StoreError> {
        let _ = fence; // per instance: nothing to fence
        let dir = self.scene_dir(scene);
        for file in db_files(&dir) {
            if !durable.contains(node_of(&file)) {
                log::debug!("[{scene}] removing leftover spool file {}", file.display());
                delete_files(&file).await;
            }
        }
        Ok(())
    }

    async fn open(
        &self,
        queue: &QueueId,
        durability: Durability,
        adopt: bool,
    ) -> Result<Opened, StoreError> {
        let dir = self.scene_dir(&queue.scene);
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| StoreError::Unavailable(format!("{}: {e}", dir.display())))?;
        let existing = if adopt {
            node_files(&dir, &queue.node)
        } else {
            vec![]
        };
        let file = existing
            .first()
            .cloned()
            .unwrap_or_else(|| dir.join(format!("{}.{}.db", queue.node, ulid::Ulid::generate())));
        let merge = existing.get(1..).unwrap_or_default();
        match SqliteQueue::open(&file, durability, merge).await {
            Ok(opened) => Ok(opened),
            Err(err) => {
                if existing.is_empty() {
                    // Only what this call created: adopted files are kept
                    // (a purge drops them).
                    delete_files(&file).await;
                }
                Err(StoreError::Unavailable(format!(
                    "{}: {err}",
                    file.display()
                )))
            }
        }
    }

    async fn drop_stored(
        &self,
        scene: &str,
        node: Option<&str>,
        _fence: Fence,
    ) -> Result<u64, StoreError> {
        // Never fenced: cluster mode refuses SQLite stores to queues.
        let dir = self.scene_dir(scene);
        let files = match node {
            Some(node) => node_files(&dir, node),
            None => db_files(&dir),
        };
        let mut dropped = 0;
        for file in files {
            dropped += count_rows(&file).await.unwrap_or(0);
            delete_files(&file).await;
        }
        Ok(dropped)
    }

    async fn scene_stopped(&self, scene: &str) {
        // Fails (harmlessly) while durable files are left in it.
        let _ = tokio::fs::remove_dir(self.scene_dir(scene)).await;
    }

    async fn remove_scene(&self, scene: &str) {
        let dir = self.scene_dir(scene);
        let _closed = self.close_keys(&dir).await;
        if let Err(err) = tokio::fs::remove_dir_all(&dir).await
            && err.kind() != std::io::ErrorKind::NotFound
        {
            log::warn!("Spool: couldn't remove {}: {err}", dir.display());
        }
    }

    async fn has_room(&self, scene: &str, bytes: u64) -> Result<(), String> {
        let dir = self.scene_dir(scene);
        match available_space(&dir).await {
            Ok(free) if free >= self.min_free_bytes.saturating_add(bytes) => Ok(()),
            Ok(_) => Err(format!(
                "less than {} bytes would be left free in {}",
                self.min_free_bytes,
                dir.display()
            )),
            Err(err) => Err(format!(
                "can't check free space in {}: {err}",
                dir.display()
            )),
        }
    }
}

#[async_trait]
impl super::dedup::DedupStore for SqliteQueues {
    async fn load(
        &self,
        scene: &str,
        node: &str,
        since: i64,
        limit: usize,
    ) -> Result<Vec<(KeyId, i64)>, StoreError> {
        let Some(pool) = self.keys(scene, node, false).await? else {
            return Ok(vec![]);
        };
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut keys = pool
            .call(move |c| {
                c.prepare(
                    "SELECT dedup_key, seen_time FROM keys WHERE seen_time >= ?1
                     ORDER BY seen_time DESC LIMIT ?2",
                )?
                .query_map([since, limit], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()
            })
            .await?;
        keys.reverse();
        Ok(keys)
    }

    async fn seen(
        &self,
        scene: &str,
        node: &str,
        key: &KeyId,
        since: i64,
    ) -> Result<Option<i64>, StoreError> {
        use rusqlite::OptionalExtension;
        let Some(pool) = self.keys(scene, node, false).await? else {
            return Ok(None);
        };
        let key = *key;
        Ok(pool
            .call(move |c| {
                c.query_row(
                    "SELECT seen_time FROM keys WHERE dedup_key = ?1 AND seen_time >= ?2",
                    params![key, since],
                    |r| r.get(0),
                )
                .optional()
            })
            .await?)
    }

    async fn mark(&self, scene: &str, node: &str, keys: &[(KeyId, i64)]) -> Result<(), StoreError> {
        let Some(pool) = self.keys(scene, node, true).await? else {
            return Ok(());
        };
        let keys = keys.to_vec();
        pool.call(move |c| {
            let tx = c.unchecked_transaction()?;
            {
                let mut insert = tx.prepare_cached(
                    "INSERT INTO keys (dedup_key, seen_time) VALUES (?1, ?2)
                     ON CONFLICT (dedup_key) DO UPDATE SET seen_time = MAX(seen_time, excluded.seen_time)",
                )?;
                for (key, time) in keys {
                    insert.execute(params![key, time])?;
                }
            }
            tx.commit()
        })
        .await?;
        Ok(())
    }

    async fn trim(
        &self,
        scene: &str,
        node: &str,
        before: i64,
        max: usize,
    ) -> Result<(), StoreError> {
        let Some(pool) = self.keys(scene, node, false).await? else {
            return Ok(());
        };
        let max = i64::try_from(max).unwrap_or(i64::MAX);
        pool.call(move |c| {
            c.execute(
                "DELETE FROM keys WHERE seen_time < MAX(?1, COALESCE((SELECT seen_time + 1 FROM keys
                     ORDER BY seen_time DESC LIMIT 1 OFFSET ?2), ?1))",
                [before, max],
            )?;
            c.execute_batch("PRAGMA incremental_vacuum")
        })
        .await?;
        Ok(())
    }

    async fn clear(&self, scene: &str, node: Option<&str>) -> Result<(), StoreError> {
        for (s, n) in self.nodes().await? {
            if s == scene && node.is_none_or(|node| node == n) {
                let file = self.keys_file(&s, &n);
                let _closed = self.close_keys(&file).await;
                delete_files(&file).await;
            }
        }
        Ok(())
    }

    async fn nodes(&self) -> Result<Vec<(String, String)>, StoreError> {
        let mut nodes = vec![];
        for scene in std::fs::read_dir(&self.root)
            .into_iter()
            .flatten()
            .flatten()
        {
            for file in std::fs::read_dir(scene.path())
                .into_iter()
                .flatten()
                .flatten()
            {
                let file = file.path();
                if file.extension().is_some_and(|e| e == "dedup") {
                    let scene = scene.file_name().to_string_lossy().into_owned();
                    nodes.push((scene, node_of(&file).to_string()));
                }
            }
        }
        Ok(nodes)
    }
}

/// One queue's file.
struct SqliteQueue {
    pool: Pool,
    file: PathBuf,
}

/// Its totals: rows, bytes, highest seq.
fn totals(c: &rusqlite::Connection) -> rusqlite::Result<(i64, i64, i64)> {
    c.query_row(
        "SELECT COUNT(*), COALESCE(SUM(size), 0), COALESCE(MAX(seq), 0) FROM events",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
}

impl SqliteQueue {
    /// Opens (or creates) `file` and merges `merge` into it.
    async fn open(
        file: &Path,
        durability: Durability,
        merge: &[PathBuf],
    ) -> Result<Opened, flwrs_core::sqlite::Error> {
        let pool = Pool::open(
            Options::new(file)
                .create_if_missing(true)
                .wal(true)
                .synchronous(match durability {
                    Durability::Spill => Synchronous::Normal,
                    Durability::Durable => Synchronous::Full,
                })
                .auto_vacuum_incremental(true)
                .max_connections(1),
        )
        .await?;
        pool.call(|c| {
            c.execute_batch(
                "CREATE TABLE IF NOT EXISTS events (
                    seq          INTEGER PRIMARY KEY AUTOINCREMENT,
                    enqueue_time INTEGER NOT NULL,
                    size         INTEGER NOT NULL,
                    header       BLOB    NOT NULL,
                    event        BLOB    NOT NULL
                )",
            )
        })
        .await?;
        // Newer files of the same node are merged in after the oldest one's
        // rows (renumbered after them, so they replay in order).
        for other in merge {
            let path = other.to_string_lossy().into_owned();
            let merged = pool
                .call(move |c| {
                    c.execute("ATTACH DATABASE ?1 AS other", [path])?;
                    let copied = c.execute(
                        "INSERT INTO events (enqueue_time, size, header, event)
                         SELECT enqueue_time, size, header, event FROM other.events ORDER BY seq",
                        [],
                    );
                    c.execute("DETACH DATABASE other", [])?;
                    copied.map(|_| ())
                })
                .await;
            match merged {
                Ok(()) => delete_files(other).await,
                Err(err) => log::error!(
                    "Spool {}: couldn't merge it into {}: {err}",
                    other.display(),
                    file.display()
                ),
            }
        }
        // Only the totals: the queue lists the rows themselves as it goes.
        let (rows, bytes, max_seq) = pool.call(|c| totals(c)).await?;
        Ok(Opened {
            rows: u64::try_from(rows).unwrap_or(0),
            bytes: u64::try_from(bytes).unwrap_or(0),
            max_seq,
            store: Box::new(SqliteQueue {
                pool,
                file: file.to_path_buf(),
            }),
        })
    }
}

#[async_trait]
impl QueueStore for SqliteQueue {
    fn describe(&self) -> String {
        self.file.display().to_string()
    }

    async fn append(&self, batch: &[(&DataEvent, usize)]) -> Result<Vec<i64>, StoreError> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
        let rows: Vec<(i64, Vec<u8>, bytes::Bytes)> = batch
            .iter()
            .map(|(event, size)| {
                (
                    i64::try_from(*size).unwrap_or(i64::MAX),
                    encode_header(event),
                    event.body.clone(),
                )
            })
            .collect();
        Ok(self
            .pool
            .call(move |c| {
                let tx = c.transaction()?;
                let mut seqs = Vec::with_capacity(rows.len());
                {
                    let mut insert = tx.prepare_cached(
                        "INSERT INTO events (enqueue_time, size, header, event) VALUES (?1, ?2, ?3, ?4) RETURNING seq",
                    )?;
                    for (size, header, body) in &rows {
                        seqs.push(insert.query_row(
                            params![now, size, header, &body[..]],
                            |r| r.get(0),
                        )?);
                    }
                }
                tx.commit()?;
                Ok(seqs)
            })
            .await?)
    }

    async fn read_range(&self, first: i64, last: i64) -> Result<Vec<Row>, StoreError> {
        let rows: Vec<(i64, i64, Vec<u8>, Vec<u8>)> = self
            .pool
            .call(move |c| {
                c.prepare_cached(
                    "SELECT seq, size, header, event FROM events WHERE seq >= ?1 AND seq <= ?2 ORDER BY seq",
                )?
                .query_map([first, last], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })?
                .collect()
            })
            .await?;
        Ok(rows
            .into_iter()
            .map(|(seq, size, header, body)| {
                let event = decode(&header, body);
                if event.is_none() {
                    // Can't happen for files we wrote; skip rather than stall.
                    log::error!("Spool {}: skipped an unreadable event", self.file.display());
                }
                Row {
                    seq,
                    size: usize::try_from(size).unwrap_or(usize::MAX),
                    event,
                }
            })
            .collect())
    }

    async fn list(&self, listing: &Listing) -> Result<Vec<(i64, usize)>, StoreError> {
        let mut out = Vec::new();
        let (mut after, mut bytes) = (listing.after, 0u64);
        loop {
            let chunk = listing.max_rows.saturating_sub(out.len()).min(LIST_CHUNK);
            if chunk == 0 {
                break;
            }
            let limit = i64::try_from(chunk).unwrap_or(i64::MAX);
            let rows: Vec<(i64, i64)> = self
                .pool
                .call(move |c| {
                    c.prepare_cached(
                        "SELECT seq, size FROM events WHERE seq > ?1 ORDER BY seq LIMIT ?2",
                    )?
                    .query_map([after, limit], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect()
                })
                .await?;
            let done = rows.len() < chunk;
            for (seq, size) in rows {
                let size = usize::try_from(size).unwrap_or(usize::MAX);
                out.push((seq, size));
                after = seq;
                bytes += size as u64;
                if listing.want_bytes.is_some_and(|want| bytes >= want) {
                    return Ok(out);
                }
            }
            if done {
                break;
            }
        }
        Ok(out)
    }

    async fn delete_through(&self, last: i64) -> Result<(), StoreError> {
        self.pool
            .call(move |c| c.execute("DELETE FROM events WHERE seq <= ?1", [last]))
            .await?;
        Ok(())
    }

    async fn delete(&self, seqs: &[i64]) -> Result<(), StoreError> {
        if seqs.is_empty() {
            return Ok(());
        }
        let seqs = seqs.to_vec();
        self.pool
            .call(move |c| {
                let tx = c.transaction()?;
                {
                    let mut delete = tx.prepare_cached("DELETE FROM events WHERE seq = ?1")?;
                    for seq in &seqs {
                        delete.execute([seq])?;
                    }
                }
                tx.commit()
            })
            .await?;
        Ok(())
    }

    async fn compact(&self) {
        let _ = self
            .pool
            .call(|c| c.execute_batch("PRAGMA incremental_vacuum"))
            .await;
    }

    async fn close(self: Box<Self>, destroy: bool) {
        self.pool.close();
        // The connection closes when the pool's last handle goes.
        drop(self.pool);
        if destroy {
            delete_files(&self.file).await;
        }
    }
}

/// The free space on `dir`'s device (creating `dir` first).
async fn available_space(dir: &Path) -> std::io::Result<u64> {
    tokio::fs::create_dir_all(dir).await?;
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || fs4::available_space(dir))
        .await
        .map_err(std::io::Error::other)?
}

/// Every queue file in a scene's folder.
fn db_files(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "db"))
        .collect()
}

/// The node a queue file belongs to (`<node-id>.<ulid>.db`).
fn node_of(file: &Path) -> &str {
    file.file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.split('.').next())
        .unwrap_or_default()
}

/// The node's files in `dir`, oldest first (ULIDs sort by time).
pub(super) fn node_files(dir: &Path, node_id: &str) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = db_files(dir)
        .into_iter()
        .filter(|f| node_of(f) == node_id)
        .collect();
    files.sort();
    files
}

/// Tests: the node's oldest queue file in `<spool_dir>/<scene>`, if any.
#[cfg(test)]
pub(crate) fn queue_file(spool_dir: &Path, scene: &str, node: &str) -> Option<PathBuf> {
    node_files(&spool_dir.join(scene), node).into_iter().next()
}

/// Deletes a queue file and its WAL companions.
pub(super) async fn delete_files(file: &Path) {
    if let Err(err) = flwrs_core::sqlite::delete_files(file).await {
        log::warn!("Spool: couldn't delete {}: {err}", file.display());
    }
}

/// How many events a file holds (for a purge's count).
async fn count_rows(file: &Path) -> Result<u64, flwrs_core::sqlite::Error> {
    let pool = Pool::open(Options::new(file).max_connections(1)).await?;
    let (n, _, _) = pool.call(|c| totals(c)).await?;
    pool.close();
    Ok(u64::try_from(n).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::super::store::{QueueStoreSettings, QueueStores};
    use super::*;
    use flwrs_core::store::Stores;

    fn event(n: usize) -> DataEvent {
        DataEvent {
            body: n.to_string().into(),
            attempt: 1,
            ..Default::default()
        }
    }

    fn id(scene: &str, node: &str) -> QueueId {
        QueueId {
            scene: scene.into(),
            node: node.into(),
            fence: None,
            owner: None,
            spread: false,
        }
    }

    /// A durable queue of `node` holding `n` events, closed (kept).
    async fn keep(store: &SqliteQueues, scene: &str, node: &str, n: usize) {
        let opened = store
            .open(&id(scene, node), Durability::Durable, true)
            .await
            .unwrap();
        let events: Vec<DataEvent> = (0..n).map(event).collect();
        let batch: Vec<(&DataEvent, usize)> = events.iter().map(|e| (e, 10)).collect();
        opened.store.append(&batch).await.unwrap();
        opened.store.close(false).await;
    }

    #[tokio::test]
    async fn adopting_merges_a_nodes_files_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteQueues::new("s", dir.path().join("spool"), 0);
        store.init().await.unwrap();
        keep(&store, "scene", "n", 2).await;
        // A second file, as a queue replaced by a reload leaves one.
        let other = store
            .open(&id("scene", "n"), Durability::Durable, false)
            .await
            .unwrap();
        let late = [event(7)];
        other.store.append(&[(&late[0], 10)]).await.unwrap();
        other.store.close(false).await;
        assert_eq!(node_files(&dir.path().join("spool/scene"), "n").len(), 2);

        let opened = store
            .open(&id("scene", "n"), Durability::Durable, true)
            .await
            .unwrap();
        assert_eq!((opened.rows, opened.bytes, opened.max_seq), (3, 30, 3));
        let rows = opened.store.read_range(1, 3).await.unwrap();
        let labels: Vec<String> = rows
            .iter()
            .map(|r| r.event.as_ref().unwrap().label())
            .collect();
        assert_eq!(labels, ["0", "1", "7"]);
        opened.store.close(false).await;
        assert_eq!(node_files(&dir.path().join("spool/scene"), "n").len(), 1);
    }

    #[tokio::test]
    async fn the_lifecycle_keeps_live_queues_and_drops_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("spool");
        let store = SqliteQueues::new("s", root.clone(), 0);
        store.init().await.unwrap();
        assert!(root.is_dir(), "init creates the spool folder");
        keep(&store, "kept", "durable", 2).await;
        keep(&store, "kept", "spill", 1).await;
        keep(&store, "kept", "removed", 1).await;
        keep(&store, "deleted", "n", 1).await;

        // Start-up: a deleted scene and a removed node go.
        let live = LiveQueues::from([(
            "kept".to_string(),
            HashSet::from(["durable".to_string(), "spill".to_string()]),
        )]);
        store.collect_garbage(&live).await;
        assert!(!root.join("deleted").exists());
        assert!(node_files(&root.join("kept"), "removed").is_empty());

        // A fresh start: only durable nodes keep what's stored.
        store
            .prepare_scene("kept", &HashSet::from(["durable".to_string()]), None)
            .await
            .unwrap();
        assert!(node_files(&root.join("kept"), "spill").is_empty());
        assert_eq!(node_files(&root.join("kept"), "durable").len(), 1);

        // Stopped: the folder stays while a durable queue is in it.
        store.scene_stopped("kept").await;
        assert!(root.join("kept").is_dir());
        // A purge of the stopped scene drops it and counts the events.
        assert_eq!(
            store
                .drop_stored("kept", Some("durable"), None)
                .await
                .unwrap(),
            2
        );
        assert_eq!(store.drop_stored("kept", None, None).await.unwrap(), 0);
        store.scene_stopped("kept").await;
        assert!(!root.join("kept").exists(), "empty: removed");

        keep(&store, "gone", "n", 1).await;
        store.remove_scene("gone").await;
        assert!(!root.join("gone").exists());
    }

    #[tokio::test]
    async fn the_free_space_guard_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteQueues::new("s", dir.path().join("spool"), u64::MAX);
        let why = store.has_room("scene", 1).await.unwrap_err();
        assert!(why.contains("would be left free"), "{why}");
        let roomy = SqliteQueues::new("s", dir.path().join("spool"), 0);
        assert_eq!(roomy.has_room("scene", 1).await, Ok(()));
    }

    /// Keys seen are read, trimmed and written by several tasks, while a
    /// purge clears them: none may keep the deleted file open and go on
    /// writing there, where no restart finds the keys.
    #[tokio::test(flavor = "multi_thread")]
    async fn keys_written_after_a_purge_are_in_the_file() {
        use crate::modules::director::queue::dedup::DedupStore;
        for round in 0..100u8 {
            let dir = tempfile::tempdir().unwrap();
            let open = || SqliteQueues::new("sqlite", dir.path().to_path_buf(), 0);
            open().mark("s", "n", &[([0; 16], 100)]).await.unwrap();

            let queues = std::sync::Arc::new(open());
            let trims: Vec<_> = (0..4)
                .map(|_| {
                    let queues = queues.clone();
                    // Refused when its connection was closed under it: fine.
                    tokio::spawn(async move { drop(queues.trim("s", "n", 0, 10).await) })
                })
                .collect();
            tokio::task::yield_now().await;
            queues.clear("s", Some("n")).await.unwrap();
            for trim in trims {
                trim.await.unwrap();
            }
            queues.mark("s", "n", &[([1; 16], 200)]).await.unwrap();
            drop(queues);
            assert_eq!(
                open().load("s", "n", 0, 10).await.unwrap(),
                [([1; 16], 200)],
                "round {round}"
            );
        }
    }

    #[tokio::test]
    async fn a_store_shared_with_the_main_db_sets_up_only_its_own_part() {
        let dir = tempfile::tempdir().unwrap();
        let text = format!(
            "[sqlite]\nbackend = \"sqlite\"\ndir = '{}'",
            dir.path().display()
        );
        let queues = QueueStores::new(&stores(&text), &settings("sqlite")).unwrap();
        let backend = queues.get("sqlite").unwrap();
        backend.init().await.unwrap();
        assert!(dir.path().join("spool").is_dir(), "the queues' part");
        assert!(
            !dir.path().join("main.db").exists(),
            "no main DB from the queues"
        );

        // The main DB's set-up is its migrations, in its own file.
        let main = crate::db::test_sqlite_db(&dir.path().join("main.db")).await;
        let tables: Vec<String> = main
            .raw()
            .sqlite()
            .expect("a SQLite main DB")
            .call(|c| {
                c.prepare(
                    "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'migrations'",
                )?
                .query_map([], |r| r.get(0))?
                .collect()
            })
            .await
            .unwrap();
        assert_eq!(tables, ["migrations"]);
        assert_eq!(
            db_files(&dir.path().join("spool")).len(),
            0,
            "nothing of the main DB"
        );
    }

    fn stores(text: &str) -> Stores {
        Stores::parse(&text.parse::<toml::Table>().unwrap()).unwrap()
    }

    fn settings(default_store: &str) -> QueueStoreSettings {
        QueueStoreSettings {
            picks: crate::modules::director::queue::picks::StorePicks {
                any: Some(default_store.into()),
                ..Default::default()
            },
            spool_dir: "spool".into(),
            min_free_bytes: 0,
            postgres_schema: "flwrs_queues".into(),
            postgres_tables: Default::default(),
            ledger: crate::modules::director::queue::ledger::Ledger::of_server(),
        }
    }

    #[test]
    fn every_store_gets_a_queue_backend() {
        let stores = stores("[fast]\nbackend = \"sqlite\"\ndir = \"/ssd\"");
        let queues = QueueStores::new(&stores, &settings("fast")).unwrap();
        assert_eq!(queues.picks().any.as_deref(), Some("fast"));
        let names: Vec<&str> = queues.all().map(|b| b.name()).collect();
        assert_eq!(names, ["fast", "sqlite"]);
        assert!(queues.get("pg").is_err());
    }

    #[test]
    fn stores_sharing_a_spool_folder_or_an_unknown_default_are_refused() {
        let shared = stores("[a]\nbackend = \"sqlite\"");
        let err = QueueStores::new(&shared, &settings("sqlite"))
            .err()
            .unwrap();
        assert!(err.contains("would both keep node queues"), "{err}");
        let err = QueueStores::new(&Stores::default(), &settings("pg"))
            .err()
            .unwrap();
        assert!(err.contains("[director] queue_store"), "{err}");
    }

    /// Cluster mode: SQLite stores exist but no queue may use them, and none
    /// is the default.
    #[test]
    fn shared_only_refuses_sqlite_stores() {
        let stores = stores("[pg]\nbackend = \"postgres\"\nurl = \"postgres://db/flwrs\"");
        let queues = QueueStores::shared_only(&stores, &settings("pg")).unwrap();
        let names: Vec<&str> = queues.all().map(|b| b.name()).collect();
        assert_eq!(names, ["pg"], "no backend for the SQLite store");
        assert!(queues.get("pg").is_ok());
        let err = queues.get("sqlite").err().unwrap().to_string();
        assert!(err.contains("is a SQLite store: cluster mode"), "{err}");
        let err = QueueStores::shared_only(&stores, &settings("sqlite"))
            .err()
            .unwrap();
        assert!(
            err.starts_with("[director] queue_store: store \"sqlite\" is a SQLite store"),
            "{err}"
        );
    }
}
