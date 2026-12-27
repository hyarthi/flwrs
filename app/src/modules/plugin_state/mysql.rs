//! Nodes' state in MySQL / MariaDB (feature `mysql`): a database per plugin
//! type, `<[plugins] state_schema_prefix>_<id>`, made on first use, holding
//! each node's tables (the kit's `state` module) and a registry of them
//! (`nodes`: scene, node, prefix); one pool (working in `<prefix>`) for
//! every database (tables are named with theirs).

use super::{
    Commit, Committed, NodeKey, Page, Rules, StateStore, Tables, fenced, plugin_of, schema_name,
    valid_prefix,
};
use async_trait::async_trait;
use flwrs_core::mysql::Pool;
use flwrs_core::mysql::mysql_async::Conn;
use flwrs_core::mysql::mysql_async::prelude::Queryable;
use flwrs_core::store::{MysqlStore, StoreError};
use flwrs_plugin_kit::state::mysql as ops;
use std::collections::HashSet;
use tokio::sync::{Mutex, OnceCell};

pub(crate) struct MysqlState {
    store: MysqlStore,
    prefix: String,
    pool: OnceCell<Pool>,
    /// Databases (with their registry) and nodes' tables made, or found, by
    /// this process.
    made: Mutex<HashSet<String>>,
    nodes: Mutex<HashSet<NodeKey>>,
}

impl MysqlState {
    pub(crate) fn new(store: MysqlStore, prefix: &str) -> Result<Self, String> {
        valid_prefix(prefix)?;
        Ok(Self {
            store,
            prefix: prefix.to_string(),
            pool: OnceCell::new(),
            made: Mutex::new(HashSet::new()),
            nodes: Mutex::new(HashSet::new()),
        })
    }

    async fn conn(&self) -> Result<Conn, StoreError> {
        self.pool
            .get_or_try_init(|| flwrs_core::mysql::open(&self.store, &self.prefix))
            .await?
            .get()
            .await
    }

    /// `plugin`'s database with its registry, made on first use.
    async fn db(&self, plugin: &str) -> Result<String, StoreError> {
        if !flwrs_plugin::package::is_valid_id(plugin) {
            return Err(StoreError::other(format!("not a plugin id: {plugin:?}")));
        }
        let db = schema_name(&self.prefix, plugin);
        let mut made = self.made.lock().await;
        if !made.contains(&db) {
            let mut c = self.conn().await?;
            c.query_drop(format!(
                "CREATE DATABASE IF NOT EXISTS `{db}` CHARACTER SET utf8mb4 COLLATE utf8mb4_bin"
            ))
            .await?;
            c.query_drop(format!(
                "CREATE TABLE IF NOT EXISTS `{db}`.nodes (
                    scene_id VARCHAR(255) NOT NULL,
                    node_id  VARCHAR(255) NOT NULL,
                    prefix   VARCHAR(64)  NOT NULL,
                    PRIMARY KEY (scene_id, node_id)
                ) ENGINE = InnoDB"
            ))
            .await?;
            made.insert(db.clone());
        }
        Ok(db)
    }

    fn tables(db: &str, node: &NodeKey) -> Result<Tables, StoreError> {
        Tables::new(Some(db), &node.prefix()).map_err(StoreError::other)
    }

    /// The node's tables, made (and registered) on first use, and a
    /// connection.
    async fn node(&self, node: &NodeKey) -> Result<(Tables, Conn), StoreError> {
        let db = self.db(&node.plugin_id).await?;
        let tables = Self::tables(&db, node)?;
        let mut c = self.conn().await?;
        let mut nodes = self.nodes.lock().await;
        if !nodes.contains(node) {
            ops::ensure(&mut c, &tables, false, &node.scene_id, &node.node_id).await?;
            c.exec_drop(
                format!(
                    "INSERT IGNORE INTO `{db}`.nodes (scene_id, node_id, prefix) VALUES (?, ?, ?)"
                ),
                (&node.scene_id, &node.node_id, &tables.prefix),
            )
            .await?;
            nodes.insert(node.clone());
        }
        Ok((tables, c))
    }
}

#[async_trait]
impl StateStore for MysqlState {
    fn describe(&self) -> String {
        format!("MySQL state in databases {}_*", self.prefix)
    }

    async fn claim_slots(&self, node: &NodeKey, slots: &[(u32, i64)]) -> Result<(), StoreError> {
        let (t, mut c) = self.node(node).await?;
        let now = ops::claim_slots(&mut c, &t, slots).await?;
        super::slots_claimed(&node.scene_id, slots, &now)
    }

    async fn claim(&self, node: &NodeKey, epoch: i64) -> Result<(), StoreError> {
        let (t, mut c) = self.node(node).await?;
        let now = ops::claim(&mut c, &t, epoch).await?;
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
        let (t, mut c) = self.node(node).await?;
        Ok(ops::get(&mut c, &t, keys, now).await?)
    }

    async fn scan(
        &self,
        node: &NodeKey,
        from: &str,
        to: &str,
        limit: u32,
        now: i64,
    ) -> Result<Page, StoreError> {
        let (t, mut c) = self.node(node).await?;
        Ok(ops::scan(&mut c, &t, from, to, limit, now).await?)
    }

    async fn outbox(
        &self,
        node: &NodeKey,
        id: &str,
        oldest: i64,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let (t, mut c) = self.node(node).await?;
        Ok(ops::outbox(&mut c, &t, id, oldest).await?)
    }

    async fn commit(
        &self,
        node: &NodeKey,
        fence: Option<super::Fence>,
        commit: &Commit,
        rules: &Rules,
        now: i64,
    ) -> Result<Committed, StoreError> {
        let (t, mut c) = self.node(node).await?;
        Ok(ops::commit(&mut c, &t, fence, commit, rules, now).await?)
    }

    async fn plugins(&self) -> Result<Vec<String>, StoreError> {
        let mut c = self.conn().await?;
        let names: Vec<String> = c
            .exec(
                "SELECT table_schema FROM information_schema.tables WHERE table_name = 'nodes' \
                 AND table_schema LIKE CONCAT(?, '!_%') ESCAPE '!'",
                (&self.prefix,),
            )
            .await?;
        let mut plugins: Vec<String> = names
            .into_iter()
            .filter_map(|db| {
                plugin_of(&self.prefix, &db).filter(|p| schema_name(&self.prefix, p) == db)
            })
            .collect();
        plugins.sort();
        Ok(plugins)
    }

    async fn nodes(&self, plugin: &str) -> Result<Vec<(String, String)>, StoreError> {
        let db = self.db(plugin).await?;
        let mut c = self.conn().await?;
        Ok(
            c.query(format!("SELECT scene_id, node_id FROM `{db}`.nodes"))
                .await?,
        )
    }

    async fn drop_nodes(&self, plugin: &str, nodes: &[(String, String)]) -> Result<(), StoreError> {
        let db = self.db(plugin).await?;
        let mut c = self.conn().await?;
        for (scene, node) in nodes {
            let key = NodeKey {
                plugin_id: plugin.into(),
                scene_id: scene.clone(),
                node_id: node.clone(),
            };
            self.nodes.lock().await.remove(&key);
            ops::drop(&mut c, &Self::tables(&db, &key)?).await?;
            c.exec_drop(
                format!("DELETE FROM `{db}`.nodes WHERE scene_id = ? AND node_id = ?"),
                (scene, node),
            )
            .await?;
        }
        Ok(())
    }

    async fn sweep(&self, plugin: &str, now: i64) -> Result<u64, StoreError> {
        let mut gone = 0;
        for (scene, node) in self.nodes(plugin).await? {
            let key = NodeKey {
                plugin_id: plugin.into(),
                scene_id: scene,
                node_id: node,
            };
            let (t, mut c) = self.node(&key).await?;
            gone += ops::sweep(&mut c, &t, now).await?;
        }
        Ok(gone)
    }
}
