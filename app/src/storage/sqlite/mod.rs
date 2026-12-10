//! The main database in SQLite: the query modules, and [`Handle`], which
//! implements the storage traits on a pooled connection or a transaction.

mod drafts;
mod history;
mod notes;
mod plugins;
mod scenes;

use super::*;
use sqlx::pool::PoolConnection;
use sqlx::{Connection, Sqlite, SqliteConnection, SqlitePool, Transaction};

/// The main database in a SQLite file.
pub(crate) struct SqliteMain {
    pool: SqlitePool,
}

impl SqliteMain {
    pub(crate) fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl MainStore for SqliteMain {
    async fn conn(&self) -> Result<Box<dyn Ops>, StoreError> {
        Ok(Box::new(Handle::Conn(self.pool.acquire().await?)))
    }

    #[cfg(test)]
    fn sqlite_pool(&self) -> &SqlitePool {
        &self.pool
    }
}

/// A pooled connection, or a transaction on one.
pub(crate) enum Handle<'c> {
    Conn(PoolConnection<Sqlite>),
    Tx(Transaction<'c, Sqlite>),
}

impl Handle<'_> {
    fn c(&mut self) -> &mut SqliteConnection {
        match self {
            Handle::Conn(c) => c,
            Handle::Tx(t) => t,
        }
    }
}

/// Write transactions take SQLite's write lock up front. A deferred one
/// would read first and then fail with "database is locked" (instead of
/// waiting) if it can't upgrade to a write.
const WRITE_TX: &str = "BEGIN IMMEDIATE";

#[async_trait]
impl Ops for Handle<'_> {
    async fn begin(&mut self) -> Result<Box<dyn WriteTx + '_>, StoreError> {
        let tx = match self {
            Handle::Conn(c) => c.begin_with(WRITE_TX).await?,
            // Already writing: a savepoint.
            Handle::Tx(t) => t.begin().await?,
        };
        Ok(Box::new(Handle::Tx(tx)))
    }
}

#[async_trait]
impl WriteTx for Handle<'_> {
    async fn commit(self: Box<Self>) -> Result<(), StoreError> {
        match *self {
            Handle::Conn(_) => Ok(()),
            Handle::Tx(t) => Ok(t.commit().await?),
        }
    }
}

/// The SQLite tables behind [`Store`] and [`RowKind`]. Queries splice in
/// only these fixed names and filters, so their formatted SQL is marked
/// `AssertSqlSafe`. The draft tables mirror the live ones (plus `base_hash`,
/// `removed`, `conflict`), so the same queries serve both.
trait TableNames {
    fn nodes(self) -> &'static str;
    fn edges(self) -> &'static str;
    fn uploads(self) -> &'static str;
    /// ` AND <alias>removed = FALSE` for drafts (tombstones don't count).
    fn present(self, alias: &str) -> String;
}

impl TableNames for Store {
    fn nodes(self) -> &'static str {
        match self {
            Store::Live => "scene_nodes",
            Store::Draft => "scene_draft_nodes",
        }
    }

    fn edges(self) -> &'static str {
        match self {
            Store::Live => "scene_edges",
            Store::Draft => "scene_draft_edges",
        }
    }

    fn uploads(self) -> &'static str {
        match self {
            Store::Live => "scene_node_uploads",
            Store::Draft => "scene_draft_node_uploads",
        }
    }

    fn present(self, alias: &str) -> String {
        match self {
            Store::Live => String::new(),
            Store::Draft => format!(" AND {alias}removed = FALSE"),
        }
    }
}

impl RowKind {
    /// The draft table holding rows of this kind.
    fn draft_table(self) -> &'static str {
        match self {
            RowKind::Node => "scene_draft_nodes",
            RowKind::Edge => "scene_draft_edges",
        }
    }
}

#[async_trait]
impl SceneOps for Handle<'_> {
    async fn get_scene(&mut self, id: &str) -> Result<Scene, StoreError> {
        Ok(scenes::get_scene(self.c(), id).await?)
    }

    async fn create_scene(
        &mut self,
        id: &str,
        name: &str,
        max_hops: Option<u32>,
        defaults: &SceneDefaults,
        groups: &[Group],
    ) -> Result<Scene, StoreError> {
        Ok(scenes::create_scene(self.c(), id, name, max_hops, defaults, groups).await?)
    }

    async fn update_scene(
        &mut self,
        id: &str,
        name: &str,
        max_hops: Option<u32>,
        defaults: &SceneDefaults,
        groups: &[Group],
    ) -> Result<Scene, StoreError> {
        Ok(scenes::update_scene(self.c(), id, name, max_hops, defaults, groups).await?)
    }

    async fn bump_revision(&mut self, scene_id: &str) -> Result<(), StoreError> {
        Ok(scenes::bump_revision(self.c(), scene_id).await?)
    }

    async fn set_scene_enabled(&mut self, id: &str, enabled: bool) -> Result<Scene, StoreError> {
        Ok(scenes::set_scene_enabled(self.c(), id, enabled).await?)
    }

    async fn delete_scene(&mut self, id: &str) -> Result<u64, StoreError> {
        Ok(scenes::delete_scene(self.c(), id).await?)
    }

    async fn list_scenes(&mut self, filters: &ListFilters) -> Result<Vec<Scene>, StoreError> {
        Ok(scenes::list_scenes(self.c(), filters).await?)
    }

    async fn all_scenes(&mut self) -> Result<Vec<Scene>, StoreError> {
        Ok(scenes::all_scenes(self.c()).await?)
    }

    async fn graph_sizes(&mut self) -> Result<Vec<(String, i64, i64)>, StoreError> {
        Ok(scenes::graph_sizes(self.c()).await?)
    }

    async fn enabled_scene_ids(&mut self) -> Result<Vec<String>, StoreError> {
        Ok(scenes::enabled_scene_ids(self.c()).await?)
    }

    async fn plugin_usage(&mut self) -> Result<Vec<PluginUse>, StoreError> {
        Ok(scenes::plugin_usage(self.c()).await?)
    }

    async fn tunnel_nodes(
        &mut self,
    ) -> Result<Vec<crate::storage::TunnelNodeRow>, StoreError> {
        Ok(scenes::tunnel_nodes(self.c()).await?)
    }
}

#[async_trait]
impl GraphOps for Handle<'_> {
    async fn list_nodes(
        &mut self,
        store: Store,
        scene_id: &str,
    ) -> Result<Vec<NodeRow>, StoreError> {
        Ok(scenes::list_nodes(self.c(), store, scene_id).await?)
    }

    async fn get_node(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
    ) -> Result<NodeRow, StoreError> {
        Ok(scenes::get_node(self.c(), store, scene_id, id).await?)
    }

    async fn insert_node(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
        v: &NodeValues<'_>,
    ) -> Result<NodeRow, StoreError> {
        Ok(scenes::insert_node(self.c(), store, scene_id, id, v).await?)
    }

    async fn update_node(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
        v: &NodeValues<'_>,
    ) -> Result<NodeRow, StoreError> {
        Ok(scenes::update_node(self.c(), store, scene_id, id, v).await?)
    }

    async fn get_ui(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
    ) -> Result<Option<Option<String>>, StoreError> {
        Ok(scenes::get_ui(self.c(), store, scene_id, id).await?)
    }

    async fn set_ui(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
        ui: Option<&str>,
    ) -> Result<bool, StoreError> {
        Ok(scenes::set_ui(self.c(), store, scene_id, id, ui).await?)
    }

    async fn set_edge_ui(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
        ui: Option<&str>,
    ) -> Result<bool, StoreError> {
        Ok(scenes::set_edge_ui(self.c(), store, scene_id, id, ui).await?)
    }

    async fn delete_node(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
    ) -> Result<u64, StoreError> {
        Ok(scenes::delete_node(self.c(), store, scene_id, id).await?)
    }

    async fn list_edges(
        &mut self,
        store: Store,
        scene_id: &str,
    ) -> Result<Vec<EdgeRow>, StoreError> {
        Ok(scenes::list_edges(self.c(), store, scene_id).await?)
    }

    async fn get_edge(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
    ) -> Result<EdgeRow, StoreError> {
        Ok(scenes::get_edge(self.c(), store, scene_id, id).await?)
    }

    async fn insert_edge(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
        v: &EdgeValues<'_>,
    ) -> Result<EdgeRow, StoreError> {
        Ok(scenes::insert_edge(self.c(), store, scene_id, id, v).await?)
    }

    async fn update_edge(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
        v: &EdgeValues<'_>,
    ) -> Result<EdgeRow, StoreError> {
        Ok(scenes::update_edge(self.c(), store, scene_id, id, v).await?)
    }

    async fn delete_edge(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
    ) -> Result<u64, StoreError> {
        Ok(scenes::delete_edge(self.c(), store, scene_id, id).await?)
    }
}

#[async_trait]
impl UploadOps for Handle<'_> {
    async fn list_uploads(
        &mut self,
        store: Store,
        node_id: &str,
    ) -> Result<Vec<NodeUpload>, StoreError> {
        Ok(scenes::list_uploads(self.c(), store, node_id).await?)
    }

    async fn list_scene_uploads(
        &mut self,
        store: Store,
        scene_id: &str,
    ) -> Result<Vec<NodeUpload>, StoreError> {
        Ok(scenes::list_scene_uploads(self.c(), store, scene_id).await?)
    }

    async fn get_upload(
        &mut self,
        store: Store,
        node_id: &str,
        name: &str,
    ) -> Result<NodeUpload, StoreError> {
        Ok(scenes::get_upload(self.c(), store, node_id, name).await?)
    }

    async fn put_upload(
        &mut self,
        store: Store,
        node_id: &str,
        name: &str,
        sha256: &str,
        size: i64,
    ) -> Result<NodeUpload, StoreError> {
        Ok(scenes::put_upload(self.c(), store, node_id, name, sha256, size).await?)
    }

    async fn delete_upload(
        &mut self,
        store: Store,
        node_id: &str,
        name: &str,
    ) -> Result<u64, StoreError> {
        Ok(scenes::delete_upload(self.c(), store, node_id, name).await?)
    }

    async fn stored_files(&mut self) -> Result<Vec<(String, String)>, StoreError> {
        Ok(scenes::stored_files(self.c()).await?)
    }

    async fn replace_uploads(
        &mut self,
        store: Store,
        node_id: &str,
        uploads: &[NodeUpload],
    ) -> Result<(), StoreError> {
        Ok(drafts::replace_uploads(self.c(), store, node_id, uploads).await?)
    }

    async fn draft_uploads(&mut self, scene_id: &str) -> Result<Vec<NodeUpload>, StoreError> {
        Ok(drafts::all_uploads(self.c(), scene_id).await?)
    }
}

#[async_trait]
impl DraftOps for Handle<'_> {
    async fn clear_submit(&mut self, scene_id: &str) -> Result<u64, StoreError> {
        Ok(drafts::clear_submit(self.c(), scene_id).await?)
    }

    async fn mark_waiting(&mut self, scene_id: &str, id: &str) -> Result<(), StoreError> {
        Ok(drafts::mark_waiting(self.c(), scene_id, id).await?)
    }

    async fn set_wait_problems(
        &mut self,
        scene_id: &str,
        id: &str,
        problems: &str,
    ) -> Result<(), StoreError> {
        Ok(drafts::set_wait_problems(self.c(), scene_id, id, problems).await?)
    }

    async fn mark_failed(
        &mut self,
        scene_id: &str,
        id: &str,
        problems: &str,
        message: Option<&str>,
    ) -> Result<(), StoreError> {
        Ok(drafts::mark_failed(self.c(), scene_id, id, problems, message).await?)
    }

    async fn fail_all_waiting(&mut self, message: &str) -> Result<u64, StoreError> {
        Ok(drafts::fail_all_waiting(self.c(), message).await?)
    }

    async fn get_draft(&mut self, scene_id: &str) -> Result<Option<DraftRow>, StoreError> {
        Ok(drafts::get(self.c(), scene_id).await?)
    }

    async fn insert_draft(
        &mut self,
        scene: &Scene,
        base_hash: &str,
    ) -> Result<DraftRow, StoreError> {
        Ok(drafts::insert(self.c(), scene, base_hash).await?)
    }

    async fn draft_touched(&mut self, scene_id: &str) -> Result<(), StoreError> {
        Ok(drafts::touched(self.c(), scene_id).await?)
    }

    async fn set_draft_settings(
        &mut self,
        scene_id: &str,
        name: &str,
        max_hops: Option<u32>,
        defaults: &SceneDefaults,
        groups: &[Group],
    ) -> Result<(), StoreError> {
        Ok(drafts::set_settings(self.c(), scene_id, name, max_hops, defaults, groups).await?)
    }

    async fn set_draft_settings_meta(
        &mut self,
        scene_id: &str,
        base_hash: &str,
        conflict: Option<&str>,
    ) -> Result<(), StoreError> {
        Ok(drafts::set_settings_meta(self.c(), scene_id, base_hash, conflict).await?)
    }

    async fn set_draft_base_revision(
        &mut self,
        scene_id: &str,
        revision: i64,
    ) -> Result<(), StoreError> {
        Ok(drafts::set_base_revision(self.c(), scene_id, revision).await?)
    }

    async fn delete_draft(&mut self, scene_id: &str) -> Result<u64, StoreError> {
        Ok(drafts::delete(self.c(), scene_id).await?)
    }

    async fn draft_nodes(&mut self, scene_id: &str) -> Result<Vec<(NodeRow, RowMeta)>, StoreError> {
        Ok(drafts::all_nodes(self.c(), scene_id).await?)
    }

    async fn draft_edges(&mut self, scene_id: &str) -> Result<Vec<(EdgeRow, RowMeta)>, StoreError> {
        Ok(drafts::all_edges(self.c(), scene_id).await?)
    }

    async fn row_meta(
        &mut self,
        kind: RowKind,
        scene_id: &str,
        id: &str,
    ) -> Result<Option<RowMeta>, StoreError> {
        Ok(drafts::meta(self.c(), kind, scene_id, id).await?)
    }

    async fn set_row_meta(
        &mut self,
        kind: RowKind,
        id: &str,
        meta: &RowMeta,
    ) -> Result<(), StoreError> {
        Ok(drafts::set_meta(self.c(), kind, id, meta).await?)
    }

    async fn delete_draft_row(&mut self, kind: RowKind, id: &str) -> Result<(), StoreError> {
        Ok(drafts::delete_row(self.c(), kind, id).await?)
    }

    async fn put_draft_node(&mut self, row: &NodeRow, meta: &RowMeta) -> Result<(), StoreError> {
        Ok(drafts::put_node(self.c(), row, meta).await?)
    }

    async fn put_draft_edge(&mut self, row: &EdgeRow, meta: &RowMeta) -> Result<(), StoreError> {
        Ok(drafts::put_edge(self.c(), row, meta).await?)
    }
}

#[async_trait]
impl HistoryOps for Handle<'_> {
    async fn history_snapshot(&mut self, scene_id: &str) -> Result<String, StoreError> {
        Ok(history::history_snapshot(self.c(), scene_id).await?)
    }

    async fn history_at(&mut self, scene_id: &str) -> Result<i64, StoreError> {
        Ok(history::history_at(self.c(), scene_id).await?)
    }

    async fn history_set_at(&mut self, scene_id: &str, seq: i64) -> Result<(), StoreError> {
        Ok(history::history_set_at(self.c(), scene_id, seq).await?)
    }

    async fn history_state(
        &mut self,
        scene_id: &str,
        seq: i64,
    ) -> Result<Option<(String, Option<String>, String)>, StoreError> {
        Ok(history::history_state(self.c(), scene_id, seq).await?)
    }

    async fn history_drop_after(&mut self, scene_id: &str, at: i64) -> Result<(), StoreError> {
        Ok(history::history_drop_after(self.c(), scene_id, at).await?)
    }

    async fn history_delete(&mut self, scene_id: &str, seq: i64) -> Result<(), StoreError> {
        Ok(history::history_delete(self.c(), scene_id, seq).await?)
    }

    async fn history_insert(
        &mut self,
        scene_id: &str,
        seq: i64,
        label: &str,
        group: Option<&str>,
        snapshot: &str,
    ) -> Result<(), StoreError> {
        Ok(history::history_insert(self.c(), scene_id, seq, label, group, snapshot).await?)
    }

    async fn history_trim(
        &mut self,
        scene_id: &str,
        at: i64,
        max_steps: i64,
        max_bytes: i64,
    ) -> Result<(), StoreError> {
        Ok(history::history_trim(self.c(), scene_id, at, max_steps, max_bytes).await?)
    }

    async fn history_has_before(&mut self, scene_id: &str, at: i64) -> Result<bool, StoreError> {
        Ok(history::history_has_before(self.c(), scene_id, at).await?)
    }

    async fn history_label(
        &mut self,
        scene_id: &str,
        seq: i64,
    ) -> Result<Option<String>, StoreError> {
        Ok(history::history_label(self.c(), scene_id, seq).await?)
    }

    async fn history_next(
        &mut self,
        scene_id: &str,
        at: i64,
        back: bool,
    ) -> Result<Option<(i64, String)>, StoreError> {
        Ok(history::history_next(self.c(), scene_id, at, back).await?)
    }

    async fn history_moved(&mut self, scene_id: &str, seq: i64) -> Result<(), StoreError> {
        Ok(history::history_moved(self.c(), scene_id, seq).await?)
    }

    async fn history_restore(&mut self, scene_id: &str, snapshot: &str) -> Result<(), StoreError> {
        Ok(history::history_restore(self.c(), scene_id, snapshot).await?)
    }
}

#[async_trait]
impl NotesOps for Handle<'_> {
    async fn upload_hashes(
        &mut self,
        store: Store,
        node_id: &str,
    ) -> Result<Vec<(String, String)>, StoreError> {
        Ok(notes::upload_hashes(self.c(), store, node_id).await?)
    }

    async fn clear_run_notes(&mut self, node_id: &str, key: &str) -> Result<(), StoreError> {
        Ok(notes::clear_run_notes(self.c(), node_id, key).await?)
    }

    async fn put_run_warnings(
        &mut self,
        node_id: &str,
        key: &str,
        warnings: &[String],
    ) -> Result<(), StoreError> {
        Ok(notes::put_run_warnings(self.c(), node_id, key, warnings).await?)
    }

    async fn put_run_refusal(
        &mut self,
        node_id: &str,
        key: &str,
        errors: &[String],
    ) -> Result<(), StoreError> {
        Ok(notes::put_run_refusal(self.c(), node_id, key, errors).await?)
    }

    async fn keep_recent_runs(&mut self, node_id: &str, runs: i64) -> Result<(), StoreError> {
        Ok(notes::keep_recent_runs(self.c(), node_id, runs).await?)
    }

    async fn run_notes(
        &mut self,
        node_id: &str,
        key: &str,
    ) -> Result<Option<RunNotes>, StoreError> {
        Ok(notes::run_notes(self.c(), node_id, key).await?)
    }

    async fn forget_run_notes(&mut self) -> Result<(), StoreError> {
        Ok(notes::forget_run_notes(self.c()).await?)
    }
}

#[async_trait]
impl PluginOps for Handle<'_> {
    async fn get_plugin(&mut self, id: &str) -> Result<Plugin, StoreError> {
        Ok(plugins::get(self.c(), id).await?)
    }

    async fn list_plugins(&mut self) -> Result<Vec<Plugin>, StoreError> {
        Ok(plugins::list(self.c()).await?)
    }

    async fn insert_plugin(&mut self, p: &NewPlugin) -> Result<Plugin, StoreError> {
        Ok(plugins::insert(self.c(), p).await?)
    }

    async fn update_plugin_package(&mut self, p: &NewPlugin) -> Result<Plugin, StoreError> {
        Ok(plugins::update_package(self.c(), p).await?)
    }

    async fn delete_plugin(&mut self, id: &str) -> Result<u64, StoreError> {
        Ok(plugins::delete(self.c(), id).await?)
    }

    async fn nodes_using(&mut self, plugin_id: &str) -> Result<Vec<(String, String)>, StoreError> {
        Ok(plugins::nodes_using(self.c(), plugin_id).await?)
    }

    async fn set_nodes_plugin_version(
        &mut self,
        plugin_id: &str,
        version: &str,
    ) -> Result<(), StoreError> {
        Ok(plugins::set_nodes_plugin_version(self.c(), plugin_id, version).await?)
    }

    async fn set_node_config(&mut self, node_id: &str, config: &str) -> Result<(), StoreError> {
        Ok(plugins::set_node_config(self.c(), node_id, config).await?)
    }

    async fn enabled_scenes_using(&mut self, plugin_id: &str) -> Result<Vec<String>, StoreError> {
        Ok(plugins::enabled_scenes_using(self.c(), plugin_id).await?)
    }
}
