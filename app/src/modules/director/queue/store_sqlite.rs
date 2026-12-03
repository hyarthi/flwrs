//! Node queues in SQLite files: `<spool_dir>/<scene-id>/<node-id>.<ulid>.db`,
//! one per queue (WAL; `synchronous` NORMAL for spill queues, FULL for
//! durable ones; incremental vacuum), each with an
//! `events(seq, enqueue_time, size, header, event)` table. A fresh start of
//! a durable queue adopts the node's files: the oldest is kept, newer ones
//! (e.g. of a queue a reload replaced before a crash) are merged into it.
//! Writes leave `min_free_bytes` free on the device.

use super::codec::{decode, encode_header};
use super::index::{LIST_CHUNK, Listing};
use super::store::{Durability, LiveQueues, Opened, QueueBackend, QueueId, QueueStore, Row};
use crate::modules::hub::wire::DataEvent;
use async_trait::async_trait;
use flwrs_core::store::StoreError;
use sqlx::sqlite::{
    SqliteAutoVacuum, SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous,
};
use sqlx::{Row as _, SqlitePool};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// A SQLite store's node queues: files under `root`.
pub(crate) struct SqliteQueues {
    name: String,
    root: PathBuf,
    min_free_bytes: u64,
}

impl SqliteQueues {
    pub(crate) fn new(name: &str, root: PathBuf, min_free_bytes: u64) -> Self {
        Self {
            name: name.to_string(),
            root,
            min_free_bytes,
        }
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
    ) -> Result<(), StoreError> {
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

    async fn drop_stored(&self, scene: &str, node: Option<&str>) -> u64 {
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
        dropped
    }

    async fn scene_stopped(&self, scene: &str) {
        // Fails (harmlessly) while durable files are left in it.
        let _ = tokio::fs::remove_dir(self.scene_dir(scene)).await;
    }

    async fn remove_scene(&self, scene: &str) {
        let dir = self.scene_dir(scene);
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

/// One queue's file.
struct SqliteQueue {
    pool: SqlitePool,
    file: PathBuf,
}

impl SqliteQueue {
    /// Opens (or creates) `file` and merges `merge` into it.
    async fn open(
        file: &Path,
        durability: Durability,
        merge: &[PathBuf],
    ) -> Result<Opened, sqlx::Error> {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(file)
                    .create_if_missing(true)
                    .journal_mode(SqliteJournalMode::Wal)
                    .synchronous(match durability {
                        Durability::Spill => SqliteSynchronous::Normal,
                        Durability::Durable => SqliteSynchronous::Full,
                    })
                    .auto_vacuum(SqliteAutoVacuum::Incremental),
            )
            .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS events (
                seq          INTEGER PRIMARY KEY AUTOINCREMENT,
                enqueue_time INTEGER NOT NULL,
                size         INTEGER NOT NULL,
                header       BLOB    NOT NULL,
                event        BLOB    NOT NULL
            )",
        )
        .execute(&pool)
        .await?;
        // Newer files of the same node are merged in after the oldest one's
        // rows (renumbered after them, so they replay in order).
        for other in merge {
            let merged = async {
                let mut conn = pool.acquire().await?;
                sqlx::query("ATTACH DATABASE $1 AS other")
                    .bind(other.to_string_lossy().into_owned())
                    .execute(&mut *conn)
                    .await?;
                let copied = sqlx::query(
                    "INSERT INTO events (enqueue_time, size, header, event)
                     SELECT enqueue_time, size, header, event FROM other.events ORDER BY seq",
                )
                .execute(&mut *conn)
                .await;
                sqlx::query("DETACH DATABASE other")
                    .execute(&mut *conn)
                    .await?;
                copied.map(|_| ())
            };
            match merged.await {
                Ok(()) => delete_files(other).await,
                Err(err) => log::error!(
                    "Spool {}: couldn't merge it into {}: {err}",
                    other.display(),
                    file.display()
                ),
            }
        }
        // Only the totals: the queue lists the rows themselves as it goes.
        let totals = sqlx::query(
            "SELECT COUNT(*) AS n, COALESCE(SUM(size), 0) AS bytes, COALESCE(MAX(seq), 0) AS last FROM events",
        )
        .fetch_one(&pool)
        .await?;
        Ok(Opened {
            rows: u64::try_from(totals.get::<i64, _>("n")).unwrap_or(0),
            bytes: u64::try_from(totals.get::<i64, _>("bytes")).unwrap_or(0),
            max_seq: totals.get::<i64, _>("last"),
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
        let mut tx = self.pool.begin().await?;
        let mut seqs = Vec::with_capacity(batch.len());
        for (event, size) in batch {
            let row = sqlx::query(
                "INSERT INTO events (enqueue_time, size, header, event) VALUES ($1, $2, $3, $4) RETURNING seq",
            )
            .bind(now)
            .bind(i64::try_from(*size).unwrap_or(i64::MAX))
            .bind(encode_header(event))
            .bind(event.body.to_vec())
            .fetch_one(&mut *tx)
            .await?;
            seqs.push(row.get::<i64, _>("seq"));
        }
        tx.commit().await?;
        Ok(seqs)
    }

    async fn read_range(&self, first: i64, last: i64) -> Result<Vec<Row>, StoreError> {
        let rows = sqlx::query(
            "SELECT seq, size, header, event FROM events WHERE seq >= $1 AND seq <= $2 ORDER BY seq",
        )
        .bind(first)
        .bind(last)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| {
                let event = decode(&row.get::<Vec<u8>, _>("header"), row.get("event"));
                if event.is_none() {
                    // Can't happen for files we wrote; skip rather than stall.
                    log::error!("Spool {}: skipped an unreadable event", self.file.display());
                }
                Row {
                    seq: row.get("seq"),
                    size: usize::try_from(row.get::<i64, _>("size")).unwrap_or(usize::MAX),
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
            let rows =
                sqlx::query("SELECT seq, size FROM events WHERE seq > $1 ORDER BY seq LIMIT $2")
                    .bind(after)
                    .bind(i64::try_from(chunk).unwrap_or(i64::MAX))
                    .fetch_all(&self.pool)
                    .await?;
            let done = rows.len() < chunk;
            for row in rows {
                let seq: i64 = row.get("seq");
                let size = usize::try_from(row.get::<i64, _>("size")).unwrap_or(usize::MAX);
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
        sqlx::query("DELETE FROM events WHERE seq <= $1")
            .bind(last)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn delete(&self, seqs: &[i64]) -> Result<(), StoreError> {
        if seqs.is_empty() {
            return Ok(());
        }
        let mut tx = self.pool.begin().await?;
        for seq in seqs {
            sqlx::query("DELETE FROM events WHERE seq = $1")
                .bind(seq)
                .execute(&mut *tx)
                .await?;
        }
        Ok(tx.commit().await?)
    }

    async fn compact(&self) {
        let _ = sqlx::query("PRAGMA incremental_vacuum")
            .execute(&self.pool)
            .await;
    }

    async fn close(self: Box<Self>, destroy: bool) {
        self.pool.close().await;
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
    for suffix in ["", "-wal", "-shm"] {
        let mut path = file.as_os_str().to_owned();
        path.push(suffix);
        let _ = tokio::fs::remove_file(PathBuf::from(path)).await;
    }
}

/// How many events a file holds (for a purge's count).
async fn count_rows(file: &Path) -> Result<u64, sqlx::Error> {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(SqliteConnectOptions::new().filename(file))
        .await?;
    let n: i64 = sqlx::query("SELECT count(*) AS n FROM events")
        .fetch_one(&pool)
        .await?
        .get("n");
    pool.close().await;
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
            .prepare_scene("kept", &HashSet::from(["durable".to_string()]))
            .await
            .unwrap();
        assert!(node_files(&root.join("kept"), "spill").is_empty());
        assert_eq!(node_files(&root.join("kept"), "durable").len(), 1);

        // Stopped: the folder stays while a durable queue is in it.
        store.scene_stopped("kept").await;
        assert!(root.join("kept").is_dir());
        // A purge of the stopped scene drops it and counts the events.
        assert_eq!(store.drop_stored("kept", Some("durable")).await, 2);
        assert_eq!(store.drop_stored("kept", None).await, 0);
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

    #[tokio::test]
    async fn a_store_shared_with_the_main_db_sets_up_only_its_own_part() {
        let dir = tempfile::tempdir().unwrap();
        let text = format!(
            "[sqlite]\nbackend = \"sqlite\"\ndir = \"{}\"",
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
        let main = crate::db::test_db(&dir.path().join("main.db")).await;
        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'migrations'",
        )
        .fetch_all(main.sqlite_pool())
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
            default_store: default_store.into(),
            spool_dir: "spool".into(),
            min_free_bytes: 0,
        }
    }

    #[test]
    fn every_store_gets_a_queue_backend() {
        let stores = stores("[fast]\nbackend = \"sqlite\"\ndir = \"/ssd\"");
        let queues = QueueStores::new(&stores, &settings("fast")).unwrap();
        assert_eq!(queues.default_store(), "fast");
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
}
