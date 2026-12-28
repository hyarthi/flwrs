//! Nodes' state in Postgres (feature `postgres`): a schema per plugin type,
//! `<[plugins] state_schema_prefix>_<id>`, made on first use, holding each
//! node's tables (the kit's `state` module) and a registry of them
//! (`nodes`: scene, node, prefix); one pool for every schema (tables are
//! named with theirs).

use super::{
    Commit, Committed, NodeKey, Page, Rules, StateStore, Tables, fenced, plugin_of, schema_name,
    valid_prefix,
};
use async_trait::async_trait;
use flwrs_core::postgres::{Client, GenericClient, Pool};
use flwrs_core::store::{PostgresStore, StoreError};
use flwrs_plugin_kit::state::postgres as ops;
use std::collections::HashSet;
use tokio::sync::{Mutex, OnceCell};

pub(crate) struct PostgresState {
    store: PostgresStore,
    prefix: String,
    pool: OnceCell<Pool>,
    /// Schemas (with their registry) and nodes' tables made, or found, by
    /// this process.
    made: Mutex<HashSet<String>>,
    nodes: Mutex<HashSet<NodeKey>>,
}

fn pg(e: impl Into<StoreError>) -> StoreError {
    e.into()
}

impl PostgresState {
    pub(crate) fn new(store: PostgresStore, prefix: &str) -> Result<Self, String> {
        valid_prefix(prefix)?;
        Ok(Self {
            store,
            prefix: prefix.to_string(),
            pool: OnceCell::new(),
            made: Mutex::new(HashSet::new()),
            nodes: Mutex::new(HashSet::new()),
        })
    }

    async fn client(&self) -> Result<Client, StoreError> {
        self.pool
            .get_or_try_init(|| flwrs_core::postgres::open(&self.store, &self.prefix))
            .await?
            .get()
            .await
            .map_err(pg)
    }

    /// `plugin`'s schema with its registry, made on first use.
    async fn schema(&self, plugin: &str) -> Result<String, StoreError> {
        if !flwrs_plugin::package::is_valid_id(plugin) {
            return Err(StoreError::other(format!("not a plugin id: {plugin:?}")));
        }
        let schema = schema_name(&self.prefix, plugin);
        let mut made = self.made.lock().await;
        if !made.contains(&schema) {
            let client = self.client().await?;
            // Servers sharing the database make it one at a time.
            client
                .batch_execute(&format!(
                    "BEGIN; SELECT pg_advisory_xact_lock(hashtextextended('flwrs-state:{schema}', 0));
                     CREATE SCHEMA IF NOT EXISTS \"{schema}\";
                     CREATE TABLE IF NOT EXISTS \"{schema}\".nodes (
                         scene_id TEXT NOT NULL,
                         node_id  TEXT NOT NULL,
                         prefix   TEXT NOT NULL,
                         PRIMARY KEY (scene_id, node_id)
                     ); COMMIT;"
                ))
                .await
                .map_err(pg)?;
            made.insert(schema.clone());
        }
        Ok(schema)
    }

    fn tables(schema: &str, node: &NodeKey) -> Result<Tables, StoreError> {
        Tables::new(Some(schema), &node.prefix()).map_err(StoreError::other)
    }

    /// The node's tables, made (and registered) on first use, and a client.
    async fn node(&self, node: &NodeKey) -> Result<(Tables, Client), StoreError> {
        let schema = self.schema(&node.plugin_id).await?;
        let tables = Self::tables(&schema, node)?;
        let mut client = self.client().await?;
        let mut nodes = self.nodes.lock().await;
        if !nodes.contains(node) {
            ops::ensure(
                client.raw_mut(),
                &tables,
                false,
                &node.scene_id,
                &node.node_id,
            )
            .await
            .map_err(pg)?;
            client
                .execute(
                    &format!(
                        "INSERT INTO \"{schema}\".nodes (scene_id, node_id, prefix) VALUES ($1, $2, $3) \
                         ON CONFLICT DO NOTHING"
                    ),
                    &[&node.scene_id, &node.node_id, &tables.prefix],
                )
                .await
                .map_err(pg)?;
            nodes.insert(node.clone());
        }
        Ok((tables, client))
    }
}

#[async_trait]
impl StateStore for PostgresState {
    fn describe(&self) -> String {
        format!("Postgres state in schemas {}_*", self.prefix)
    }

    async fn claim_slots(&self, node: &NodeKey, slots: &[(u32, i64)]) -> Result<(), StoreError> {
        let (t, client) = self.node(node).await?;
        let now = ops::claim_slots(client.raw(), &t, slots)
            .await
            .map_err(pg)?;
        super::slots_claimed(&node.scene_id, slots, &now)
    }

    async fn claim(&self, node: &NodeKey, epoch: i64) -> Result<(), StoreError> {
        let (t, client) = self.node(node).await?;
        let now = ops::claim(client.raw(), &t, epoch).await.map_err(pg)?;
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
        let (t, client) = self.node(node).await?;
        ops::get(client.raw(), &t, keys, now).await.map_err(pg)
    }

    async fn scan(
        &self,
        node: &NodeKey,
        from: &str,
        to: &str,
        limit: u32,
        now: i64,
    ) -> Result<Page, StoreError> {
        let (t, client) = self.node(node).await?;
        ops::scan(client.raw(), &t, from, to, limit, now)
            .await
            .map_err(pg)
    }

    async fn outbox(
        &self,
        node: &NodeKey,
        id: &str,
        oldest: i64,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let (t, client) = self.node(node).await?;
        ops::outbox(client.raw(), &t, id, oldest).await.map_err(pg)
    }

    async fn commit(
        &self,
        node: &NodeKey,
        fence: Option<super::Fence>,
        commit: &Commit,
        rules: &Rules,
        now: i64,
    ) -> Result<Committed, StoreError> {
        let (t, mut client) = self.node(node).await?;
        ops::commit(client.raw_mut(), &t, fence, commit, rules, now)
            .await
            .map_err(pg)
    }

    async fn plugins(&self) -> Result<Vec<String>, StoreError> {
        let client = self.client().await?;
        let rows = client
            .query(
                "SELECT n.nspname FROM pg_namespace n \
                 WHERE to_regclass(quote_ident(n.nspname) || '.nodes') IS NOT NULL",
                &[],
            )
            .await
            .map_err(pg)?;
        let mut plugins: Vec<String> = rows
            .into_iter()
            .filter_map(|r| {
                let schema: String = r.get(0);
                plugin_of(&self.prefix, &schema).filter(|p| schema_name(&self.prefix, p) == schema)
            })
            .collect();
        plugins.sort();
        Ok(plugins)
    }

    async fn nodes(&self, plugin: &str) -> Result<Vec<(String, String)>, StoreError> {
        let schema = self.schema(plugin).await?;
        let client = self.client().await?;
        let rows = client
            .query(
                &format!("SELECT scene_id, node_id FROM \"{schema}\".nodes"),
                &[],
            )
            .await
            .map_err(pg)?;
        Ok(rows.into_iter().map(|r| (r.get(0), r.get(1))).collect())
    }

    async fn drop_nodes(&self, plugin: &str, nodes: &[(String, String)]) -> Result<(), StoreError> {
        let schema = self.schema(plugin).await?;
        let client = self.client().await?;
        for (scene, node) in nodes {
            let key = NodeKey {
                plugin_id: plugin.into(),
                scene_id: scene.clone(),
                node_id: node.clone(),
            };
            self.nodes.lock().await.remove(&key);
            ops::drop(client.raw(), &Self::tables(&schema, &key)?)
                .await
                .map_err(pg)?;
            client
                .execute(
                    &format!("DELETE FROM \"{schema}\".nodes WHERE scene_id = $1 AND node_id = $2"),
                    &[scene, node],
                )
                .await
                .map_err(pg)?;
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
            let (t, mut client) = self.node(&key).await?;
            gone += ops::sweep(client.raw_mut(), &t, now).await.map_err(pg)?;
        }
        Ok(gone)
    }
}
