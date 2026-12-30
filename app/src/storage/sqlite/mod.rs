//! The main database in SQLite: the query modules (plain `rusqlite`
//! functions on a connection), the row mappings, and [`Handle`], which
//! implements the storage traits by running those functions on a pooled
//! connection or a transaction (`flwrs_core::sqlite`).

mod checks;
mod drafts;
mod history;
mod notes;
mod plugins;
mod probes;
mod rows;
mod scenes;

use super::*;
use flwrs_core::sqlite::{Conn, Pool, Tx};

/// The main database in a SQLite file.
pub(crate) struct SqliteMain {
    pool: Pool,
}

impl SqliteMain {
    pub(crate) fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl MainStore for SqliteMain {
    /// SQLite is never shared: no change feed.
    async fn conn_on(&self, _topic: Topic) -> Result<Box<dyn Ops>, StoreError> {
        Ok(Box::new(Handle::Conn(self.pool.get().await?)))
    }

    async fn ping(&self) -> Result<(), StoreError> {
        Ok(self.pool.ping().await?)
    }

    #[cfg(test)]
    fn raw(&self) -> Raw<'_> {
        Raw::Sqlite(&self.pool)
    }
}

/// A pooled connection, or a transaction on one.
pub(crate) enum Handle<'c> {
    Conn(Conn),
    Tx(Tx<'c>),
}

impl Handle<'_> {
    fn c(&mut self) -> &mut Conn {
        match self {
            Handle::Conn(c) => c,
            Handle::Tx(t) => t,
        }
    }
}

/// Runs a query function on the handle's connection. Its arguments are
/// marked by how they get to the blocking thread: `=x` moved (`Copy`
/// values), `&x` owned (`ToOwned`) and passed by reference, `?x` an
/// `Option<&str>` owned and passed back as one.
macro_rules! run {
    ($self:ident, $f:path, ($($mark:tt $arg:ident),* $(,)?)) => {{
        $( run!(@own $mark $arg); )*
        Ok($self.c().call(move |c| $f(c, $( run!(@pass $mark $arg) ),*)).await?)
    }};
    (@own = $arg:ident) => {};
    (@own & $arg:ident) => { let $arg = ToOwned::to_owned($arg); };
    (@own ? $arg:ident) => { let $arg = $arg.map(str::to_owned); };
    (@pass = $arg:ident) => { $arg };
    (@pass & $arg:ident) => { &$arg };
    (@pass ? $arg:ident) => { $arg.as_deref() };
}

/// [`NodeValues`] with its own strings, to send to the blocking thread.
struct NodeVals {
    name: Option<String>,
    node_type: String,
    plugin_id: String,
    plugin_version: Option<String>,
    config: String,
}

impl From<&NodeValues<'_>> for NodeVals {
    fn from(v: &NodeValues<'_>) -> Self {
        Self {
            name: v.name.map(str::to_owned),
            node_type: v.node_type.to_owned(),
            plugin_id: v.plugin_id.to_owned(),
            plugin_version: v.plugin_version.map(str::to_owned),
            config: v.config.to_owned(),
        }
    }
}

/// [`EdgeValues`] with its own strings.
struct EdgeVals {
    name: Option<String>,
    source_node_id: String,
    target_node_id: String,
    mapping: Option<String>,
}

impl From<&EdgeValues<'_>> for EdgeVals {
    fn from(v: &EdgeValues<'_>) -> Self {
        Self {
            name: v.name.map(str::to_owned),
            source_node_id: v.source_node_id.to_owned(),
            target_node_id: v.target_node_id.to_owned(),
            mapping: v.mapping.map(str::to_owned),
        }
    }
}

/// Write transactions take SQLite's write lock up front. A deferred one
/// would read first and then fail with "database is locked" (instead of
/// waiting) if it can't upgrade to a write.
#[async_trait]
impl Ops for Handle<'_> {
    async fn begin(&mut self) -> Result<Box<dyn WriteTx + '_>, StoreError> {
        // Inside a transaction, a savepoint.
        let tx = self.c().begin_immediate().await?;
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
/// only these fixed names and filters (never a caller's text). The draft
/// tables mirror the live ones (plus `base_hash`, `removed`, `conflict`),
/// so the same queries serve both.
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
        run!(self, scenes::get_scene, (&id))
    }

    async fn create_scene(
        &mut self,
        id: &str,
        name: &str,
        max_hops: Option<u32>,
        defaults: &SceneDefaults,
        groups: &[Group],
    ) -> Result<Scene, StoreError> {
        run!(self, scenes::create_scene, (& id, & name, = max_hops, & defaults, & groups))
    }

    async fn update_scene(
        &mut self,
        id: &str,
        name: &str,
        max_hops: Option<u32>,
        defaults: &SceneDefaults,
        groups: &[Group],
    ) -> Result<Scene, StoreError> {
        run!(self, scenes::update_scene, (& id, & name, = max_hops, & defaults, & groups))
    }

    async fn bump_revision(&mut self, scene_id: &str) -> Result<(), StoreError> {
        run!(self, scenes::bump_revision, (&scene_id))
    }

    async fn set_scene_enabled(&mut self, id: &str, enabled: bool) -> Result<Scene, StoreError> {
        run!(self, scenes::set_scene_enabled, (& id, = enabled))
    }

    async fn delete_scene(&mut self, id: &str) -> Result<u64, StoreError> {
        run!(self, scenes::delete_scene, (&id))
    }

    async fn set_managed_by(
        &mut self,
        id: &str,
        managed_by: Option<&str>,
    ) -> Result<(), StoreError> {
        run!(self, scenes::set_managed_by, (&id, ?managed_by))
    }

    async fn managed_scene_id(&mut self, managed_by: &str) -> Result<Option<String>, StoreError> {
        run!(self, scenes::managed_scene_id, (&managed_by))
    }

    async fn all_scenes(&mut self) -> Result<Vec<Scene>, StoreError> {
        run!(self, scenes::all_scenes, ())
    }

    async fn scene_page(&mut self, filters: &ListFilters) -> Result<Vec<ScenePageRow>, StoreError> {
        run!(self, scenes::scene_page, (&filters))
    }

    async fn scene_names(&mut self, ids: &[String]) -> Result<Vec<SceneNameRow>, StoreError> {
        run!(self, scenes::scene_names, (&ids))
    }

    async fn count_scenes(&mut self, filters: &ListFilters) -> Result<i64, StoreError> {
        run!(self, scenes::count_scenes, (&filters))
    }

    async fn enabled_scene_ids(&mut self) -> Result<Vec<String>, StoreError> {
        run!(self, scenes::enabled_scene_ids, ())
    }

    async fn plugin_usage(&mut self, plugin_ids: &[String]) -> Result<Vec<PluginUse>, StoreError> {
        run!(self, scenes::plugin_usage, (&plugin_ids))
    }

    async fn tunnel_nodes(&mut self) -> Result<Vec<crate::storage::TunnelNodeRow>, StoreError> {
        run!(self, scenes::tunnel_nodes, ())
    }
}

#[async_trait]
impl GraphOps for Handle<'_> {
    async fn list_nodes(
        &mut self,
        store: Store,
        scene_id: &str,
    ) -> Result<Vec<NodeRow>, StoreError> {
        run!(self, scenes::list_nodes, (= store, & scene_id))
    }

    async fn get_node(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
    ) -> Result<NodeRow, StoreError> {
        run!(self, scenes::get_node, (= store, & scene_id, & id))
    }

    async fn insert_node(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
        v: &NodeValues<'_>,
    ) -> Result<NodeRow, StoreError> {
        let v = NodeVals::from(v);
        run!(self, scenes::insert_node, (= store, & scene_id, & id, = v))
    }

    async fn update_node(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
        v: &NodeValues<'_>,
    ) -> Result<NodeRow, StoreError> {
        let v = NodeVals::from(v);
        run!(self, scenes::update_node, (= store, & scene_id, & id, = v))
    }

    async fn get_ui(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
    ) -> Result<Option<Option<String>>, StoreError> {
        run!(self, scenes::get_ui, (= store, & scene_id, & id))
    }

    async fn set_ui(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
        ui: Option<&str>,
    ) -> Result<bool, StoreError> {
        run!(self, scenes::set_ui, (= store, & scene_id, & id, ? ui))
    }

    async fn set_edge_ui(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
        ui: Option<&str>,
    ) -> Result<bool, StoreError> {
        run!(self, scenes::set_edge_ui, (= store, & scene_id, & id, ? ui))
    }

    async fn delete_node(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
    ) -> Result<u64, StoreError> {
        run!(self, scenes::delete_node, (= store, & scene_id, & id))
    }

    async fn list_edges(
        &mut self,
        store: Store,
        scene_id: &str,
    ) -> Result<Vec<EdgeRow>, StoreError> {
        run!(self, scenes::list_edges, (= store, & scene_id))
    }

    async fn get_edge(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
    ) -> Result<EdgeRow, StoreError> {
        run!(self, scenes::get_edge, (= store, & scene_id, & id))
    }

    async fn insert_edge(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
        v: &EdgeValues<'_>,
    ) -> Result<EdgeRow, StoreError> {
        let v = EdgeVals::from(v);
        run!(self, scenes::insert_edge, (= store, & scene_id, & id, = v))
    }

    async fn update_edge(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
        v: &EdgeValues<'_>,
    ) -> Result<EdgeRow, StoreError> {
        let v = EdgeVals::from(v);
        run!(self, scenes::update_edge, (= store, & scene_id, & id, = v))
    }

    async fn delete_edge(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
    ) -> Result<u64, StoreError> {
        run!(self, scenes::delete_edge, (= store, & scene_id, & id))
    }
}

#[async_trait]
impl UploadOps for Handle<'_> {
    async fn list_uploads(
        &mut self,
        store: Store,
        node_id: &str,
    ) -> Result<Vec<NodeUpload>, StoreError> {
        run!(self, scenes::list_uploads, (= store, & node_id))
    }

    async fn list_scene_uploads(
        &mut self,
        store: Store,
        scene_id: &str,
    ) -> Result<Vec<NodeUpload>, StoreError> {
        run!(self, scenes::list_scene_uploads, (= store, & scene_id))
    }

    async fn get_upload(
        &mut self,
        store: Store,
        node_id: &str,
        name: &str,
    ) -> Result<NodeUpload, StoreError> {
        run!(self, scenes::get_upload, (= store, & node_id, & name))
    }

    async fn put_upload(
        &mut self,
        store: Store,
        node_id: &str,
        name: &str,
        sha256: &str,
        size: i64,
    ) -> Result<NodeUpload, StoreError> {
        run!(self, scenes::put_upload, (= store, & node_id, & name, & sha256, = size))
    }

    async fn delete_upload(
        &mut self,
        store: Store,
        node_id: &str,
        name: &str,
    ) -> Result<u64, StoreError> {
        run!(self, scenes::delete_upload, (= store, & node_id, & name))
    }

    async fn stored_files(&mut self) -> Result<Vec<(String, String)>, StoreError> {
        run!(self, scenes::stored_files, ())
    }

    async fn replace_uploads(
        &mut self,
        store: Store,
        node_id: &str,
        uploads: &[NodeUpload],
    ) -> Result<(), StoreError> {
        run!(self, drafts::replace_uploads, (= store, & node_id, & uploads))
    }

    async fn draft_uploads(&mut self, scene_id: &str) -> Result<Vec<NodeUpload>, StoreError> {
        run!(self, drafts::all_uploads, (&scene_id))
    }
}

#[async_trait]
impl DraftOps for Handle<'_> {
    async fn clear_submit(&mut self, scene_id: &str) -> Result<u64, StoreError> {
        run!(self, drafts::clear_submit, (&scene_id))
    }

    async fn mark_waiting(&mut self, scene_id: &str, id: &str) -> Result<(), StoreError> {
        run!(self, drafts::mark_waiting, (&scene_id, &id))
    }

    async fn set_wait_problems(
        &mut self,
        scene_id: &str,
        id: &str,
        problems: &str,
    ) -> Result<(), StoreError> {
        run!(self, drafts::set_wait_problems, (&scene_id, &id, &problems))
    }

    async fn mark_failed(
        &mut self,
        scene_id: &str,
        id: &str,
        problems: &str,
        message: Option<&str>,
    ) -> Result<(), StoreError> {
        run!(
            self,
            drafts::mark_failed,
            (&scene_id, &id, &problems, ?message)
        )
    }

    async fn fail_all_waiting(&mut self, message: &str) -> Result<u64, StoreError> {
        run!(self, drafts::fail_all_waiting, (&message))
    }

    async fn get_draft(&mut self, scene_id: &str) -> Result<Option<DraftRow>, StoreError> {
        run!(self, drafts::get, (&scene_id))
    }

    async fn insert_draft(
        &mut self,
        scene: &Scene,
        base_hash: &str,
    ) -> Result<DraftRow, StoreError> {
        run!(self, drafts::insert, (&scene, &base_hash))
    }

    async fn draft_touched(&mut self, scene_id: &str) -> Result<(), StoreError> {
        run!(self, drafts::touched, (&scene_id))
    }

    async fn set_draft_settings(
        &mut self,
        scene_id: &str,
        name: &str,
        max_hops: Option<u32>,
        defaults: &SceneDefaults,
        groups: &[Group],
    ) -> Result<(), StoreError> {
        run!(self, drafts::set_settings, (& scene_id, & name, = max_hops, & defaults, & groups))
    }

    async fn set_draft_settings_meta(
        &mut self,
        scene_id: &str,
        base_hash: &str,
        conflict: Option<&str>,
    ) -> Result<(), StoreError> {
        run!(
            self,
            drafts::set_settings_meta,
            (&scene_id, &base_hash, ?conflict)
        )
    }

    async fn set_draft_base_revision(
        &mut self,
        scene_id: &str,
        revision: i64,
    ) -> Result<(), StoreError> {
        run!(self, drafts::set_base_revision, (& scene_id, = revision))
    }

    async fn delete_draft(&mut self, scene_id: &str) -> Result<u64, StoreError> {
        run!(self, drafts::delete, (&scene_id))
    }

    async fn draft_nodes(&mut self, scene_id: &str) -> Result<Vec<(NodeRow, RowMeta)>, StoreError> {
        run!(self, drafts::all_nodes, (&scene_id))
    }

    async fn draft_edges(&mut self, scene_id: &str) -> Result<Vec<(EdgeRow, RowMeta)>, StoreError> {
        run!(self, drafts::all_edges, (&scene_id))
    }

    async fn row_meta(
        &mut self,
        kind: RowKind,
        scene_id: &str,
        id: &str,
    ) -> Result<Option<RowMeta>, StoreError> {
        run!(self, drafts::meta, (= kind, & scene_id, & id))
    }

    async fn set_row_meta(
        &mut self,
        kind: RowKind,
        id: &str,
        meta: &RowMeta,
    ) -> Result<(), StoreError> {
        run!(self, drafts::set_meta, (= kind, & id, & meta))
    }

    async fn delete_draft_row(&mut self, kind: RowKind, id: &str) -> Result<(), StoreError> {
        run!(self, drafts::delete_row, (= kind, & id))
    }

    async fn put_draft_node(&mut self, row: &NodeRow, meta: &RowMeta) -> Result<(), StoreError> {
        run!(self, drafts::put_node, (&row, &meta))
    }

    async fn put_draft_edge(&mut self, row: &EdgeRow, meta: &RowMeta) -> Result<(), StoreError> {
        run!(self, drafts::put_edge, (&row, &meta))
    }
}

#[async_trait]
impl HistoryOps for Handle<'_> {
    async fn history_snapshot(&mut self, scene_id: &str) -> Result<String, StoreError> {
        run!(self, history::history_snapshot, (&scene_id))
    }

    async fn history_at(&mut self, scene_id: &str) -> Result<i64, StoreError> {
        run!(self, history::history_at, (&scene_id))
    }

    async fn history_set_at(&mut self, scene_id: &str, seq: i64) -> Result<(), StoreError> {
        run!(self, history::history_set_at, (& scene_id, = seq))
    }

    async fn history_state(
        &mut self,
        scene_id: &str,
        seq: i64,
    ) -> Result<Option<(String, Option<String>, String)>, StoreError> {
        run!(self, history::history_state, (& scene_id, = seq))
    }

    async fn history_drop_after(&mut self, scene_id: &str, at: i64) -> Result<(), StoreError> {
        run!(self, history::history_drop_after, (& scene_id, = at))
    }

    async fn history_delete(&mut self, scene_id: &str, seq: i64) -> Result<(), StoreError> {
        run!(self, history::history_delete, (& scene_id, = seq))
    }

    async fn history_insert(
        &mut self,
        scene_id: &str,
        seq: i64,
        label: &str,
        group: Option<&str>,
        snapshot: &str,
    ) -> Result<(), StoreError> {
        run!(self, history::history_insert, (& scene_id, = seq, & label, ? group, & snapshot))
    }

    async fn history_trim(
        &mut self,
        scene_id: &str,
        at: i64,
        max_steps: i64,
        max_bytes: i64,
    ) -> Result<(), StoreError> {
        run!(self, history::history_trim, (& scene_id, = at, = max_steps, = max_bytes))
    }

    async fn history_has_before(&mut self, scene_id: &str, at: i64) -> Result<bool, StoreError> {
        run!(self, history::history_has_before, (& scene_id, = at))
    }

    async fn history_label(
        &mut self,
        scene_id: &str,
        seq: i64,
    ) -> Result<Option<String>, StoreError> {
        run!(self, history::history_label, (& scene_id, = seq))
    }

    async fn history_next(
        &mut self,
        scene_id: &str,
        at: i64,
        back: bool,
    ) -> Result<Option<(i64, String)>, StoreError> {
        run!(self, history::history_next, (& scene_id, = at, = back))
    }

    async fn history_moved(&mut self, scene_id: &str, seq: i64) -> Result<(), StoreError> {
        run!(self, history::history_moved, (& scene_id, = seq))
    }

    async fn history_restore(&mut self, scene_id: &str, snapshot: &str) -> Result<(), StoreError> {
        run!(self, history::history_restore, (&scene_id, &snapshot))
    }
}

#[async_trait]
impl NotesOps for Handle<'_> {
    async fn upload_hashes(
        &mut self,
        store: Store,
        node_id: &str,
    ) -> Result<Vec<(String, String)>, StoreError> {
        run!(self, notes::upload_hashes, (= store, & node_id))
    }

    async fn clear_run_notes(&mut self, node_id: &str, key: &str) -> Result<(), StoreError> {
        run!(self, notes::clear_run_notes, (&node_id, &key))
    }

    async fn put_run_warnings(
        &mut self,
        node_id: &str,
        key: &str,
        warnings: &[String],
    ) -> Result<(), StoreError> {
        run!(self, notes::put_run_warnings, (&node_id, &key, &warnings))
    }

    async fn put_run_refusal(
        &mut self,
        node_id: &str,
        key: &str,
        errors: &[String],
    ) -> Result<(), StoreError> {
        run!(self, notes::put_run_refusal, (&node_id, &key, &errors))
    }

    async fn keep_recent_runs(&mut self, node_id: &str, runs: i64) -> Result<(), StoreError> {
        run!(self, notes::keep_recent_runs, (& node_id, = runs))
    }

    async fn run_notes(
        &mut self,
        node_id: &str,
        key: &str,
    ) -> Result<Option<RunNotes>, StoreError> {
        run!(self, notes::run_notes, (&node_id, &key))
    }

    async fn forget_run_notes(&mut self) -> Result<(), StoreError> {
        run!(self, notes::forget_run_notes, ())
    }
}

#[async_trait]
impl PluginOps for Handle<'_> {
    async fn get_plugin(&mut self, id: &str) -> Result<Plugin, StoreError> {
        run!(self, plugins::get, (&id))
    }

    async fn list_plugins(&mut self) -> Result<Vec<Plugin>, StoreError> {
        run!(self, plugins::list, ())
    }

    async fn plugin_page(&mut self, query: &PageQuery) -> Result<Vec<Plugin>, StoreError> {
        run!(self, plugins::page, (&query))
    }

    async fn count_plugins(&mut self, query: &PageQuery) -> Result<i64, StoreError> {
        run!(self, plugins::count, (&query))
    }

    async fn insert_plugin(&mut self, p: &NewPlugin) -> Result<Plugin, StoreError> {
        run!(self, plugins::insert, (&p))
    }

    async fn update_plugin_package(&mut self, p: &NewPlugin) -> Result<Plugin, StoreError> {
        run!(self, plugins::update_package, (&p))
    }

    async fn delete_plugin(&mut self, id: &str) -> Result<u64, StoreError> {
        run!(self, plugins::delete, (&id))
    }

    async fn nodes_using(&mut self, plugin_id: &str) -> Result<Vec<(String, String)>, StoreError> {
        run!(self, plugins::nodes_using, (&plugin_id))
    }

    async fn set_nodes_plugin_version(
        &mut self,
        plugin_id: &str,
        version: &str,
    ) -> Result<(), StoreError> {
        run!(
            self,
            plugins::set_nodes_plugin_version,
            (&plugin_id, &version)
        )
    }

    async fn set_node_config(&mut self, node_id: &str, config: &str) -> Result<(), StoreError> {
        run!(self, plugins::set_node_config, (&node_id, &config))
    }

    async fn enabled_scenes_using(&mut self, plugin_id: &str) -> Result<Vec<String>, StoreError> {
        run!(self, plugins::enabled_scenes_using, (&plugin_id))
    }
}

#[async_trait]
impl CheckOps for Handle<'_> {
    async fn stale_checks(&mut self) -> Result<Vec<String>, StoreError> {
        run!(self, checks::stale_checks, ())
    }

    async fn all_scene_ids(&mut self) -> Result<Vec<String>, StoreError> {
        run!(self, checks::all_scene_ids, ())
    }

    async fn check_keys(&mut self, scene_id: &str) -> Result<Vec<String>, StoreError> {
        run!(self, checks::check_keys, (&scene_id))
    }

    async fn set_check_keys(&mut self, scene_id: &str, keys: &[String]) -> Result<(), StoreError> {
        run!(self, checks::set_check_keys, (&scene_id, &keys))
    }

    async fn scenes_with_keys(
        &mut self,
        except: &str,
        exact: &[String],
        prefixes: &[String],
        enabled_only: bool,
    ) -> Result<Vec<String>, StoreError> {
        run!(self, checks::scenes_with_keys, (&except, &exact, &prefixes, = enabled_only))
    }

    async fn mark_checks_stale(&mut self, scene_ids: &[String]) -> Result<(), StoreError> {
        run!(self, checks::mark_checks_stale, (&scene_ids))
    }

    async fn put_check(&mut self, row: &CheckRow) -> Result<(), StoreError> {
        run!(self, checks::put_check, (&row))
    }

    async fn put_state(&mut self, row: &StateRow, alive: Alive) -> Result<bool, StoreError> {
        let json: Option<String> = match alive {
            Some(ids) => Some(serde_json::to_string(&ids).map_err(StoreError::other)?),
            None => None,
        };
        let alive = json.as_deref();
        run!(self, checks::put_state, (&row, ?alive))
    }

    async fn delete_state(&mut self, scene_id: &str, instance_id: &str) -> Result<(), StoreError> {
        run!(self, checks::delete_state, (&scene_id, &instance_id))
    }

    async fn states_of(&mut self, instance_id: &str) -> Result<Vec<StateRow>, StoreError> {
        run!(self, checks::states_of, (&instance_id))
    }

    async fn clear_states(&mut self, instance_id: Option<&str>) -> Result<(), StoreError> {
        run!(self, checks::clear_states, (?instance_id))
    }

    async fn state_counts(&mut self, alive: Alive) -> Result<StateCounts, StoreError> {
        run!(self, checks::state_counts, (= alive))
    }

    async fn attention_page(
        &mut self,
        q: &PageQuery,
        alive: Alive,
    ) -> Result<(Vec<AttentionRow>, i64), StoreError> {
        run!(self, checks::attention_page, (&q, = alive))
    }
}

#[async_trait]
impl ProbeOps for Handle<'_> {
    async fn list_probes(&mut self) -> Result<Vec<ProbeRow>, StoreError> {
        run!(self, probes::list, ())
    }

    async fn get_probe(&mut self, name: &str) -> Result<(ProbeRow, Vec<u8>), StoreError> {
        run!(self, probes::get, (&name))
    }

    async fn put_probe(&mut self, p: &NewProbe<'_>) -> Result<ProbeRow, StoreError> {
        let p = probes::OwnedProbe::from(p);
        Ok(self.c().call(move |c| probes::put(c, &p)).await?)
    }

    async fn delete_probe(&mut self, name: &str) -> Result<u64, StoreError> {
        run!(self, probes::delete, (&name))
    }
}
