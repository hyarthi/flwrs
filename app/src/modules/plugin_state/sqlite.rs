//! Nodes' state in SQLite (a single server): a file per node,
//! `<[plugins] state_dir>/<plugin id>/<node prefix>.db`, holding the kit's
//! tables for it (prefix `node`); its meta row names the scene and node.

use super::{Commit, Committed, NodeKey, Page, Rules, StateStore, Tables, fenced};
use async_trait::async_trait;
use flwrs_core::sqlite::rusqlite::{self, OptionalExtension};
use flwrs_core::sqlite::{Options, Pool, Synchronous};
use flwrs_core::store::StoreError;
use flwrs_plugin_kit::state::sqlite as ops;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use tokio::sync::{Mutex, OnceCell};

/// The tables in each node's file.
static TABLES: LazyLock<Tables> =
    LazyLock::new(|| Tables::new(None, "node").expect("a valid prefix"));

pub(crate) struct SqliteState {
    dir: PathBuf,
    /// Open files, by path.
    pools: Mutex<HashMap<PathBuf, Arc<OnceCell<Pool>>>>,
}

fn file_error(path: &Path, e: std::io::Error) -> StoreError {
    StoreError::other(format!("{}: {e}", path.display()))
}

impl SqliteState {
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            pools: Mutex::new(HashMap::new()),
        }
    }

    fn plugin_dir(&self, plugin: &str) -> Result<PathBuf, StoreError> {
        if !flwrs_plugin::package::is_valid_id(plugin) {
            return Err(StoreError::other(format!("not a plugin id: {plugin:?}")));
        }
        Ok(self.dir.join(plugin))
    }

    fn file(&self, node: &NodeKey) -> Result<PathBuf, StoreError> {
        Ok(self
            .plugin_dir(&node.plugin_id)?
            .join(format!("{}.db", node.prefix())))
    }

    /// The file at `path`, opened on first use; with `node`, made (with its
    /// tables) when missing.
    async fn open(&self, path: &Path, node: Option<&NodeKey>) -> Result<Pool, StoreError> {
        let cell = self
            .pools
            .lock()
            .await
            .entry(path.to_path_buf())
            .or_default()
            .clone();
        let pool = cell
            .get_or_try_init(|| async {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| file_error(parent, e))?;
                }
                let pool = Pool::open(
                    Options::new(path)
                        .create_if_missing(node.is_some())
                        .wal(true)
                        .synchronous(Synchronous::Full)
                        .auto_vacuum_incremental(true)
                        .max_connections(2),
                )
                .await?;
                if let Some(node) = node {
                    let (scene, id) = (node.scene_id.clone(), node.node_id.clone());
                    pool.call(move |c| ops::ensure(c, &TABLES, &scene, &id))
                        .await?;
                }
                Ok::<_, StoreError>(pool)
            })
            .await?;
        Ok(pool.clone())
    }

    async fn node(&self, node: &NodeKey) -> Result<Pool, StoreError> {
        let path = self.file(node)?;
        self.open(&path, Some(node)).await
    }

    /// The node files of `plugin`.
    fn files(&self, plugin: &str) -> Result<Vec<PathBuf>, StoreError> {
        let dir = self.plugin_dir(plugin)?;
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(file_error(&dir, e)),
        };
        Ok(entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "db"))
            .collect())
    }
}

#[async_trait]
impl StateStore for SqliteState {
    fn describe(&self) -> String {
        format!("SQLite state in {}", self.dir.display())
    }

    async fn claim_slots(&self, node: &NodeKey, slots: &[(u32, i64)]) -> Result<(), StoreError> {
        let pool = self.node(node).await?;
        let wanted = slots.to_vec();
        let now = pool
            .call(move |c| ops::claim_slots(c, &TABLES, &wanted))
            .await?;
        super::slots_claimed(&node.scene_id, slots, &now)
    }

    async fn claim(&self, node: &NodeKey, epoch: i64) -> Result<(), StoreError> {
        let pool = self.node(node).await?;
        let now = pool.call(move |c| ops::claim(c, &TABLES, epoch)).await?;
        if now == epoch {
            Ok(())
        } else {
            Err(fenced(&node.scene_id, epoch, now))
        }
    }

    async fn get(
        &self,
        node: &NodeKey,
        keys: &[String],
        now: i64,
    ) -> Result<Vec<(String, Vec<u8>)>, StoreError> {
        let pool = self.node(node).await?;
        let keys = keys.to_vec();
        Ok(pool.call(move |c| ops::get(c, &TABLES, &keys, now)).await?)
    }

    async fn scan(
        &self,
        node: &NodeKey,
        from: &str,
        to: &str,
        limit: u32,
        now: i64,
    ) -> Result<Page, StoreError> {
        let pool = self.node(node).await?;
        let (from, to) = (from.to_string(), to.to_string());
        Ok(pool
            .call(move |c| ops::scan(c, &TABLES, &from, &to, limit, now))
            .await?)
    }

    async fn outbox(
        &self,
        node: &NodeKey,
        id: &str,
        oldest: i64,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let pool = self.node(node).await?;
        let id = id.to_string();
        Ok(pool
            .call(move |c| ops::outbox(c, &TABLES, &id, oldest))
            .await?)
    }

    async fn commit(
        &self,
        node: &NodeKey,
        fence: Option<super::Fence>,
        commit: &Commit,
        rules: &Rules,
        now: i64,
    ) -> Result<Committed, StoreError> {
        let pool = self.node(node).await?;
        let (commit, rules) = (commit.clone(), *rules);
        Ok(pool
            .call(move |c| ops::commit(c, &TABLES, fence, &commit, &rules, now))
            .await?)
    }

    async fn plugins(&self) -> Result<Vec<String>, StoreError> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(file_error(&self.dir, e)),
        };
        let mut plugins: Vec<String> = entries
            .flatten()
            .filter(|e| e.path().is_dir())
            .filter_map(|e| {
                let id = e.file_name().to_string_lossy().into_owned();
                flwrs_plugin::package::is_valid_id(&id).then_some(id)
            })
            .collect();
        plugins.sort();
        Ok(plugins)
    }

    async fn nodes(&self, plugin: &str) -> Result<Vec<(String, String)>, StoreError> {
        let mut nodes = Vec::new();
        for path in self.files(plugin)? {
            let pool = self.open(&path, None).await?;
            let found = pool
                .call(|c| {
                    c.query_row("SELECT scene_id, node_id FROM \"node_meta\"", [], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })
                    .optional()
                })
                .await;
            match found {
                Ok(Some(node)) => nodes.push(node),
                Ok(None) => {}
                Err(e) => log::debug!("Plugin state: {}: {e}", path.display()),
            }
        }
        Ok(nodes)
    }

    async fn drop_nodes(&self, plugin: &str, nodes: &[(String, String)]) -> Result<(), StoreError> {
        for (scene, node) in nodes {
            let path = self.file(&NodeKey {
                plugin_id: plugin.into(),
                scene_id: scene.clone(),
                node_id: node.clone(),
            })?;
            // Closed first: the pool's connections go with its last handle.
            self.pools.lock().await.remove(&path);
            for suffix in ["", "-wal", "-shm"] {
                let mut file = path.clone().into_os_string();
                file.push(suffix);
                match std::fs::remove_file(&file) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(file_error(Path::new(&file), e)),
                }
            }
        }
        Ok(())
    }

    async fn sweep(&self, plugin: &str, now: i64) -> Result<u64, StoreError> {
        let mut gone = 0;
        for path in self.files(plugin)? {
            let pool = self.open(&path, None).await?;
            gone += pool
                .call(move |c| match ops::sweep(c, &TABLES, now) {
                    // A file without the tables (not ours): nothing to sweep.
                    Err(rusqlite::Error::SqliteFailure(_, Some(m)))
                        if m.contains("no such table") =>
                    {
                        Ok(0)
                    }
                    other => other,
                })
                .await?;
        }
        Ok(gone)
    }
}
