//! The main database in Postgres (feature `postgres`): the query modules
//! (async functions on a client or a transaction, `$N` parameters), the row
//! mappings, and [`Handle`], which implements the storage traits on a pooled
//! connection or a transaction. The tables live in the database's schema
//! (`[db.main] schema`): `~.` in the SQL (`flwrs_core::pools`).

mod checks;
mod drafts;
mod history;
mod notes;
mod plugins;
mod probes;
mod rows;
mod scenes;

use super::*;
use flwrs_core::postgres::tokio_postgres::Row;
use flwrs_core::postgres::tokio_postgres::types::{IsNull, ToSql, Type, to_sql_checked};
use flwrs_core::postgres::{Client as PooledClient, GenericClient, Pool, Transaction};
use flwrs_core::postgres::{JsonParam, WRITE_LOCK};

type Result<T, E = StoreError> = std::result::Result<T, E>;

/// What the query functions run on: a pooled connection or a transaction.
pub(super) trait Client: GenericClient + Send {}

impl<T: GenericClient + Send> Client for T {}

/// Query parameters.
type Params<'a> = &'a [&'a (dyn ToSql + Sync)];

/// `TRUE AND …`: each of `words` search patterns (`$first`, …) in one of
/// `columns` (lowercased), `!` escaping.
fn search_cond(columns: &[&str], words: usize, first: usize) -> String {
    let mut sql = String::from("TRUE");
    for i in first..first + words {
        let any: Vec<String> = columns
            .iter()
            .map(|c| format!("LOWER({c}) LIKE ${i} ESCAPE '!'"))
            .collect();
        sql.push_str(&format!(" AND ({})", any.join(" OR ")));
    }
    sql
}

/// Every row `sql` answers, mapped by `f`.
async fn all<T>(
    c: &impl Client,
    sql: &str,
    params: Params<'_>,
    f: impl Fn(&Row) -> Result<T> + Send,
) -> Result<Vec<T>> {
    let statement = c.prepare_cached(sql).await?;
    c.query(&statement, params).await?.iter().map(f).collect()
}

/// The row `sql` answers, if any.
async fn opt<T>(
    c: &impl Client,
    sql: &str,
    params: Params<'_>,
    f: impl Fn(&Row) -> Result<T> + Send,
) -> Result<Option<T>> {
    let statement = c.prepare_cached(sql).await?;
    c.query_opt(&statement, params)
        .await?
        .as_ref()
        .map(f)
        .transpose()
}

/// The row `sql` answers; none is `NotFound`.
async fn one<T>(
    c: &impl Client,
    sql: &str,
    params: Params<'_>,
    f: impl Fn(&Row) -> Result<T> + Send,
) -> Result<T> {
    opt(c, sql, params, f).await?.ok_or(StoreError::NotFound)
}

/// Runs `sql`; the rows it changed.
async fn exec(c: &impl Client, sql: &str, params: Params<'_>) -> Result<u64> {
    let statement = c.prepare_cached(sql).await?;
    Ok(c.execute(&statement, params).await?)
}

/// A value for a JSON column (`jsonb`), serialized.
fn json_text<T: serde::Serialize + ?Sized>(value: &T) -> Result<JsonOwned> {
    serde_json::to_string(value)
        .map(JsonOwned)
        .map_err(StoreError::other)
}

/// Serialized JSON bound to a `jsonb` column (as [`JsonParam`]).
#[derive(Debug)]
struct JsonOwned(String);

impl ToSql for JsonOwned {
    fn to_sql(
        &self,
        ty: &Type,
        out: &mut bytes::BytesMut,
    ) -> std::result::Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        JsonParam(&self.0).to_sql(ty, out)
    }

    fn accepts(ty: &Type) -> bool {
        <JsonParam<'_> as ToSql>::accepts(ty)
    }

    to_sql_checked!();
}

/// The main database in a Postgres schema.
pub(crate) struct PostgresMain {
    pool: Pool,
}

impl PostgresMain {
    pub(crate) fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl MainStore for PostgresMain {
    async fn conn_on(&self, topic: Topic) -> Result<Box<dyn Ops>> {
        Ok(Box::new(Handle::Conn(self.pool.get().await?, topic)))
    }

    async fn lookup(&self) -> Result<Box<dyn Ops>> {
        let c = self.pool.clone().reserved().get().await?;
        Ok(Box::new(Handle::Conn(c, Topic::All)))
    }

    async fn ping(&self) -> Result<()> {
        flwrs_core::postgres::ping(&self.pool).await
    }

    #[cfg(test)]
    fn raw(&self) -> Raw<'_> {
        Raw::Postgres(&self.pool)
    }
}

/// A pooled connection, or a transaction on one (`Some`: the outermost, not
/// a savepoint, with what it changes for the change feed).
pub(crate) enum Handle<'c> {
    Conn(PooledClient, Topic),
    Tx(Transaction<'c>, Option<Topic>, super::TouchedSet),
}

impl Handle<'_> {
    /// The transaction touched this scene (the change feed logs it).
    fn touch(&self, scene_id: &str) {
        if let Handle::Tx(_, _, touched) = self {
            touched.lock().scenes.insert(scene_id.to_string());
        }
    }

    /// The transaction touched something no scene names.
    fn touch_all(&self) {
        if let Handle::Tx(_, _, touched) = self {
            touched.lock().unknown = true;
        }
    }
}

/// Runs a query function on the handle's connection or transaction.
macro_rules! pg {
    ($self:ident, $f:path $(, $arg:expr)* $(,)?) => {
        match $self {
            Handle::Conn(c, _) => $f(&*c $(, $arg)*).await,
            Handle::Tx(t, ..) => $f(&*t $(, $arg)*).await,
        }
    };
}

/// Write transactions take the schema's write lock first: writers go one
/// at a time, as with SQLite's `BEGIN IMMEDIATE`. Nested ones are savepoints.
#[async_trait]
impl Ops for Handle<'_> {
    async fn begin(&mut self) -> Result<Box<dyn WriteTx + '_>> {
        match self {
            Handle::Conn(c, topic) => {
                let topic = *topic;
                let tx = c.transaction().await?;
                tx.batch_execute(WRITE_LOCK).await?;
                Ok(Box::new(Handle::Tx(tx, Some(topic), Default::default())))
            }
            Handle::Tx(t, _, touched) => {
                let touched = touched.clone();
                Ok(Box::new(Handle::Tx(t.transaction().await?, None, touched)))
            }
        }
    }
}

#[async_trait]
impl WriteTx for Handle<'_> {
    async fn commit(self: Box<Self>) -> Result<()> {
        match *self {
            Handle::Conn(..) => Ok(()),
            Handle::Tx(t, None, _) => Ok(t.commit().await?),
            Handle::Tx(t, Some(topic), touched) => {
                let Some(feed) = super::feed() else {
                    return Ok(t.commit().await?);
                };
                let touched = touched.lock().clone();
                for statement in (feed.bump)(topic, &touched) {
                    t.batch_execute(&statement).await?;
                }
                t.commit().await?;
                (feed.committed)();
                Ok(())
            }
        }
    }
}

/// The tables behind [`Store`] and [`RowKind`] (the same names as SQLite's).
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
            Store::Live => "~.scene_nodes",
            Store::Draft => "~.scene_draft_nodes",
        }
    }

    fn edges(self) -> &'static str {
        match self {
            Store::Live => "~.scene_edges",
            Store::Draft => "~.scene_draft_edges",
        }
    }

    fn uploads(self) -> &'static str {
        match self {
            Store::Live => "~.scene_node_uploads",
            Store::Draft => "~.scene_draft_node_uploads",
        }
    }

    fn present(self, alias: &str) -> String {
        match self {
            Store::Live => String::new(),
            Store::Draft => format!(" AND {alias}removed = FALSE"),
        }
    }
}

trait DraftTable {
    fn table(self) -> &'static str;
}

impl DraftTable for RowKind {
    /// The draft table holding rows of this kind.
    fn table(self) -> &'static str {
        match self {
            RowKind::Node => "~.scene_draft_nodes",
            RowKind::Edge => "~.scene_draft_edges",
        }
    }
}

#[async_trait]
impl SceneOps for Handle<'_> {
    async fn get_scene(&mut self, id: &str) -> Result<Scene, StoreError> {
        pg!(self, scenes::get_scene, id)
    }

    async fn create_scene(
        &mut self,
        id: &str,
        name: &str,
        max_hops: Option<u32>,
        defaults: &SceneDefaults,
        groups: &[Group],
    ) -> Result<Scene, StoreError> {
        self.touch(id);
        pg!(
            self,
            scenes::create_scene,
            id,
            name,
            max_hops,
            defaults,
            groups
        )
    }

    async fn update_scene(
        &mut self,
        id: &str,
        name: &str,
        max_hops: Option<u32>,
        defaults: &SceneDefaults,
        groups: &[Group],
    ) -> Result<Scene, StoreError> {
        self.touch(id);
        pg!(
            self,
            scenes::update_scene,
            id,
            name,
            max_hops,
            defaults,
            groups
        )
    }

    async fn bump_revision(&mut self, scene_id: &str) -> Result<(), StoreError> {
        self.touch(scene_id);
        pg!(self, scenes::bump_revision, scene_id)
    }

    async fn set_scene_enabled(&mut self, id: &str, enabled: bool) -> Result<Scene, StoreError> {
        self.touch(id);
        pg!(self, scenes::set_scene_enabled, id, enabled)
    }

    async fn delete_scene(&mut self, id: &str) -> Result<u64, StoreError> {
        self.touch(id);
        pg!(self, scenes::delete_scene, id)
    }

    async fn set_managed_by(
        &mut self,
        id: &str,
        managed_by: Option<&str>,
    ) -> Result<(), StoreError> {
        self.touch(id);
        pg!(self, scenes::set_managed_by, id, managed_by)
    }

    async fn managed_scene_id(&mut self, managed_by: &str) -> Result<Option<String>, StoreError> {
        pg!(self, scenes::managed_scene_id, managed_by)
    }

    async fn all_scenes(&mut self) -> Result<Vec<Scene>, StoreError> {
        pg!(self, scenes::all_scenes)
    }

    async fn scene_page(&mut self, filters: &ListFilters) -> Result<Vec<ScenePageRow>> {
        pg!(self, scenes::scene_page, filters)
    }

    async fn scene_names(&mut self, ids: &[String]) -> Result<Vec<SceneNameRow>, StoreError> {
        pg!(self, scenes::scene_names, ids)
    }

    async fn count_scenes(&mut self, filters: &ListFilters) -> Result<i64, StoreError> {
        pg!(self, scenes::count_scenes, filters)
    }

    async fn enabled_scene_ids(&mut self) -> Result<Vec<String>, StoreError> {
        pg!(self, scenes::enabled_scene_ids)
    }

    async fn plugin_usage(&mut self, plugin_ids: &[String]) -> Result<Vec<PluginUse>, StoreError> {
        pg!(self, scenes::plugin_usage, plugin_ids)
    }

    async fn tunnel_nodes(&mut self) -> Result<Vec<crate::storage::TunnelNodeRow>, StoreError> {
        pg!(self, scenes::tunnel_nodes)
    }
}

#[async_trait]
impl GraphOps for Handle<'_> {
    async fn list_nodes(
        &mut self,
        store: Store,
        scene_id: &str,
    ) -> Result<Vec<NodeRow>, StoreError> {
        pg!(self, scenes::list_nodes, store, scene_id)
    }

    async fn get_node(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
    ) -> Result<NodeRow, StoreError> {
        pg!(self, scenes::get_node, store, scene_id, id)
    }

    async fn insert_node(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
        v: &NodeValues<'_>,
    ) -> Result<NodeRow, StoreError> {
        self.touch(scene_id);
        pg!(self, scenes::insert_node, store, scene_id, id, v)
    }

    async fn update_node(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
        v: &NodeValues<'_>,
    ) -> Result<NodeRow, StoreError> {
        self.touch(scene_id);
        pg!(self, scenes::update_node, store, scene_id, id, v)
    }

    async fn get_ui(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
    ) -> Result<Option<Option<String>>, StoreError> {
        pg!(self, scenes::get_ui, store, scene_id, id)
    }

    async fn set_ui(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
        ui: Option<&str>,
    ) -> Result<bool, StoreError> {
        self.touch(scene_id);
        pg!(self, scenes::set_ui, store, scene_id, id, ui)
    }

    async fn set_edge_ui(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
        ui: Option<&str>,
    ) -> Result<bool, StoreError> {
        self.touch(scene_id);
        pg!(self, scenes::set_edge_ui, store, scene_id, id, ui)
    }

    async fn delete_node(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
    ) -> Result<u64, StoreError> {
        self.touch(scene_id);
        pg!(self, scenes::delete_node, store, scene_id, id)
    }

    async fn list_edges(
        &mut self,
        store: Store,
        scene_id: &str,
    ) -> Result<Vec<EdgeRow>, StoreError> {
        pg!(self, scenes::list_edges, store, scene_id)
    }

    async fn get_edge(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
    ) -> Result<EdgeRow, StoreError> {
        pg!(self, scenes::get_edge, store, scene_id, id)
    }

    async fn insert_edge(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
        v: &EdgeValues<'_>,
    ) -> Result<EdgeRow, StoreError> {
        self.touch(scene_id);
        pg!(self, scenes::insert_edge, store, scene_id, id, v)
    }

    async fn update_edge(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
        v: &EdgeValues<'_>,
    ) -> Result<EdgeRow, StoreError> {
        self.touch(scene_id);
        pg!(self, scenes::update_edge, store, scene_id, id, v)
    }

    async fn delete_edge(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
    ) -> Result<u64, StoreError> {
        self.touch(scene_id);
        pg!(self, scenes::delete_edge, store, scene_id, id)
    }
}

#[async_trait]
impl UploadOps for Handle<'_> {
    async fn list_uploads(
        &mut self,
        store: Store,
        node_id: &str,
    ) -> Result<Vec<NodeUpload>, StoreError> {
        pg!(self, scenes::list_uploads, store, node_id)
    }

    async fn list_scene_uploads(
        &mut self,
        store: Store,
        scene_id: &str,
    ) -> Result<Vec<NodeUpload>, StoreError> {
        pg!(self, scenes::list_scene_uploads, store, scene_id)
    }

    async fn get_upload(
        &mut self,
        store: Store,
        node_id: &str,
        name: &str,
    ) -> Result<NodeUpload, StoreError> {
        pg!(self, scenes::get_upload, store, node_id, name)
    }

    async fn put_upload(
        &mut self,
        store: Store,
        node_id: &str,
        name: &str,
        sha256: &str,
        size: i64,
    ) -> Result<NodeUpload, StoreError> {
        self.touch_all();
        pg!(self, scenes::put_upload, store, node_id, name, sha256, size)
    }

    async fn delete_upload(
        &mut self,
        store: Store,
        node_id: &str,
        name: &str,
    ) -> Result<u64, StoreError> {
        self.touch_all();
        pg!(self, scenes::delete_upload, store, node_id, name)
    }

    async fn stored_files(&mut self) -> Result<Vec<(String, String)>, StoreError> {
        pg!(self, scenes::stored_files)
    }

    async fn replace_uploads(
        &mut self,
        store: Store,
        node_id: &str,
        uploads: &[NodeUpload],
    ) -> Result<(), StoreError> {
        self.touch_all();
        pg!(self, drafts::replace_uploads, store, node_id, uploads)
    }

    async fn draft_uploads(&mut self, scene_id: &str) -> Result<Vec<NodeUpload>, StoreError> {
        pg!(self, drafts::all_uploads, scene_id)
    }
}

#[async_trait]
impl DraftOps for Handle<'_> {
    async fn clear_submit(&mut self, scene_id: &str) -> Result<u64, StoreError> {
        self.touch(scene_id);
        pg!(self, drafts::clear_submit, scene_id)
    }

    async fn mark_waiting(&mut self, scene_id: &str, id: &str) -> Result<(), StoreError> {
        self.touch(scene_id);
        pg!(self, drafts::mark_waiting, scene_id, id)
    }

    async fn set_wait_problems(
        &mut self,
        scene_id: &str,
        id: &str,
        problems: &str,
    ) -> Result<(), StoreError> {
        self.touch(scene_id);
        pg!(self, drafts::set_wait_problems, scene_id, id, problems)
    }

    async fn mark_failed(
        &mut self,
        scene_id: &str,
        id: &str,
        problems: &str,
        message: Option<&str>,
    ) -> Result<(), StoreError> {
        self.touch(scene_id);
        pg!(self, drafts::mark_failed, scene_id, id, problems, message)
    }

    async fn fail_all_waiting(&mut self, message: &str) -> Result<u64, StoreError> {
        pg!(self, drafts::fail_all_waiting, message)
    }

    async fn get_draft(&mut self, scene_id: &str) -> Result<Option<DraftRow>, StoreError> {
        pg!(self, drafts::get, scene_id)
    }

    async fn insert_draft(
        &mut self,
        scene: &Scene,
        base_hash: &str,
    ) -> Result<DraftRow, StoreError> {
        self.touch(&scene.id);
        pg!(self, drafts::insert, scene, base_hash)
    }

    async fn draft_touched(&mut self, scene_id: &str) -> Result<(), StoreError> {
        self.touch(scene_id);
        pg!(self, drafts::touched, scene_id)
    }

    async fn set_draft_settings(
        &mut self,
        scene_id: &str,
        name: &str,
        max_hops: Option<u32>,
        defaults: &SceneDefaults,
        groups: &[Group],
    ) -> Result<(), StoreError> {
        self.touch(scene_id);
        pg!(
            self,
            drafts::set_settings,
            scene_id,
            name,
            max_hops,
            defaults,
            groups
        )
    }

    async fn set_draft_settings_meta(
        &mut self,
        scene_id: &str,
        base_hash: &str,
        conflict: Option<&str>,
    ) -> Result<(), StoreError> {
        self.touch(scene_id);
        pg!(
            self,
            drafts::set_settings_meta,
            scene_id,
            base_hash,
            conflict
        )
    }

    async fn set_draft_base_revision(
        &mut self,
        scene_id: &str,
        revision: i64,
    ) -> Result<(), StoreError> {
        self.touch(scene_id);
        pg!(self, drafts::set_base_revision, scene_id, revision)
    }

    async fn delete_draft(&mut self, scene_id: &str) -> Result<u64, StoreError> {
        self.touch(scene_id);
        pg!(self, drafts::delete, scene_id)
    }

    async fn draft_nodes(&mut self, scene_id: &str) -> Result<Vec<(NodeRow, RowMeta)>, StoreError> {
        pg!(self, drafts::all_nodes, scene_id)
    }

    async fn draft_edges(&mut self, scene_id: &str) -> Result<Vec<(EdgeRow, RowMeta)>, StoreError> {
        pg!(self, drafts::all_edges, scene_id)
    }

    async fn row_meta(
        &mut self,
        kind: RowKind,
        scene_id: &str,
        id: &str,
    ) -> Result<Option<RowMeta>, StoreError> {
        pg!(self, drafts::meta, kind, scene_id, id)
    }

    async fn set_row_meta(
        &mut self,
        kind: RowKind,
        id: &str,
        meta: &RowMeta,
    ) -> Result<(), StoreError> {
        pg!(self, drafts::set_meta, kind, id, meta)
    }

    async fn delete_draft_row(&mut self, kind: RowKind, id: &str) -> Result<(), StoreError> {
        pg!(self, drafts::delete_row, kind, id)
    }

    async fn put_draft_node(&mut self, row: &NodeRow, meta: &RowMeta) -> Result<(), StoreError> {
        pg!(self, drafts::put_node, row, meta)
    }

    async fn put_draft_edge(&mut self, row: &EdgeRow, meta: &RowMeta) -> Result<(), StoreError> {
        pg!(self, drafts::put_edge, row, meta)
    }
}

#[async_trait]
impl HistoryOps for Handle<'_> {
    async fn history_snapshot(&mut self, scene_id: &str) -> Result<String, StoreError> {
        pg!(self, history::history_snapshot, scene_id)
    }

    async fn history_at(&mut self, scene_id: &str) -> Result<i64, StoreError> {
        pg!(self, history::history_at, scene_id)
    }

    async fn history_set_at(&mut self, scene_id: &str, seq: i64) -> Result<(), StoreError> {
        pg!(self, history::history_set_at, scene_id, seq)
    }

    async fn history_state(
        &mut self,
        scene_id: &str,
        seq: i64,
    ) -> Result<Option<(String, Option<String>, String)>, StoreError> {
        pg!(self, history::history_state, scene_id, seq)
    }

    async fn history_drop_after(&mut self, scene_id: &str, at: i64) -> Result<(), StoreError> {
        pg!(self, history::history_drop_after, scene_id, at)
    }

    async fn history_delete(&mut self, scene_id: &str, seq: i64) -> Result<(), StoreError> {
        pg!(self, history::history_delete, scene_id, seq)
    }

    async fn history_insert(
        &mut self,
        scene_id: &str,
        seq: i64,
        label: &str,
        group: Option<&str>,
        snapshot: &str,
    ) -> Result<(), StoreError> {
        pg!(
            self,
            history::history_insert,
            scene_id,
            seq,
            label,
            group,
            snapshot
        )
    }

    async fn history_trim(
        &mut self,
        scene_id: &str,
        at: i64,
        max_steps: i64,
        max_bytes: i64,
    ) -> Result<(), StoreError> {
        pg!(
            self,
            history::history_trim,
            scene_id,
            at,
            max_steps,
            max_bytes
        )
    }

    async fn history_has_before(&mut self, scene_id: &str, at: i64) -> Result<bool, StoreError> {
        pg!(self, history::history_has_before, scene_id, at)
    }

    async fn history_label(
        &mut self,
        scene_id: &str,
        seq: i64,
    ) -> Result<Option<String>, StoreError> {
        pg!(self, history::history_label, scene_id, seq)
    }

    async fn history_next(
        &mut self,
        scene_id: &str,
        at: i64,
        back: bool,
    ) -> Result<Option<(i64, String)>, StoreError> {
        pg!(self, history::history_next, scene_id, at, back)
    }

    async fn history_moved(&mut self, scene_id: &str, seq: i64) -> Result<(), StoreError> {
        pg!(self, history::history_moved, scene_id, seq)
    }

    async fn history_restore(&mut self, scene_id: &str, snapshot: &str) -> Result<(), StoreError> {
        pg!(self, history::history_restore, scene_id, snapshot)
    }
}

#[async_trait]
impl NotesOps for Handle<'_> {
    async fn upload_hashes(
        &mut self,
        store: Store,
        node_id: &str,
    ) -> Result<Vec<(String, String)>, StoreError> {
        pg!(self, notes::upload_hashes, store, node_id)
    }

    async fn clear_run_notes(&mut self, node_id: &str, key: &str) -> Result<(), StoreError> {
        pg!(self, notes::clear_run_notes, node_id, key)
    }

    async fn put_run_warnings(
        &mut self,
        node_id: &str,
        key: &str,
        warnings: &[String],
    ) -> Result<(), StoreError> {
        pg!(self, notes::put_run_warnings, node_id, key, warnings)
    }

    async fn put_run_refusal(
        &mut self,
        node_id: &str,
        key: &str,
        errors: &[String],
    ) -> Result<(), StoreError> {
        pg!(self, notes::put_run_refusal, node_id, key, errors)
    }

    async fn keep_recent_runs(&mut self, node_id: &str, runs: i64) -> Result<(), StoreError> {
        pg!(self, notes::keep_recent_runs, node_id, runs)
    }

    async fn run_notes(
        &mut self,
        node_id: &str,
        key: &str,
    ) -> Result<Option<RunNotes>, StoreError> {
        pg!(self, notes::run_notes, node_id, key)
    }

    async fn forget_run_notes(&mut self) -> Result<(), StoreError> {
        pg!(self, notes::forget_run_notes)
    }
}

#[async_trait]
impl PluginOps for Handle<'_> {
    async fn get_plugin(&mut self, id: &str) -> Result<Plugin, StoreError> {
        pg!(self, plugins::get, id)
    }

    async fn plugin_page(&mut self, query: &PageQuery) -> Result<Vec<Plugin>, StoreError> {
        pg!(self, plugins::page, query)
    }

    async fn count_plugins(&mut self, query: &PageQuery) -> Result<i64, StoreError> {
        pg!(self, plugins::count, query)
    }

    async fn list_plugins(&mut self) -> Result<Vec<Plugin>, StoreError> {
        pg!(self, plugins::list)
    }

    async fn insert_plugin(&mut self, p: &NewPlugin) -> Result<Plugin, StoreError> {
        pg!(self, plugins::insert, p)
    }

    async fn update_plugin_package(&mut self, p: &NewPlugin) -> Result<Plugin, StoreError> {
        pg!(self, plugins::update_package, p)
    }

    async fn delete_plugin(&mut self, id: &str) -> Result<u64, StoreError> {
        pg!(self, plugins::delete, id)
    }

    async fn nodes_using(&mut self, plugin_id: &str) -> Result<Vec<(String, String)>, StoreError> {
        pg!(self, plugins::nodes_using, plugin_id)
    }

    async fn set_nodes_plugin_version(
        &mut self,
        plugin_id: &str,
        version: &str,
    ) -> Result<(), StoreError> {
        pg!(self, plugins::set_nodes_plugin_version, plugin_id, version)
    }

    async fn set_node_config(&mut self, node_id: &str, config: &str) -> Result<(), StoreError> {
        pg!(self, plugins::set_node_config, node_id, config)
    }

    async fn enabled_scenes_using(&mut self, plugin_id: &str) -> Result<Vec<String>, StoreError> {
        pg!(self, plugins::enabled_scenes_using, plugin_id)
    }
}

#[async_trait]
impl CheckOps for Handle<'_> {
    async fn stale_checks(&mut self) -> Result<Vec<String>> {
        pg!(self, checks::stale_checks)
    }

    async fn all_scene_ids(&mut self) -> Result<Vec<String>> {
        pg!(self, checks::all_scene_ids)
    }

    async fn check_keys(&mut self, scene_id: &str) -> Result<Vec<String>> {
        pg!(self, checks::check_keys, scene_id)
    }

    async fn set_check_keys(&mut self, scene_id: &str, keys: &[String]) -> Result<()> {
        self.touch(scene_id);
        pg!(self, checks::set_check_keys, scene_id, keys)
    }

    async fn scenes_with_keys(
        &mut self,
        except: &str,
        exact: &[String],
        prefixes: &[String],
        enabled_only: bool,
    ) -> Result<Vec<String>> {
        pg!(
            self,
            checks::scenes_with_keys,
            except,
            exact,
            prefixes,
            enabled_only
        )
    }

    async fn mark_checks_stale(&mut self, scene_ids: &[String]) -> Result<()> {
        for id in scene_ids {
            self.touch(id);
        }
        pg!(self, checks::mark_checks_stale, scene_ids)
    }

    async fn put_check(&mut self, row: &CheckRow) -> Result<()> {
        self.touch(&row.scene_id);
        pg!(self, checks::put_check, row)
    }

    async fn put_state(&mut self, row: &StateRow, alive: Alive) -> Result<bool> {
        pg!(self, checks::put_state, row, &alive)
    }

    async fn delete_state(&mut self, scene_id: &str, instance_id: &str) -> Result<()> {
        pg!(self, checks::delete_state, scene_id, instance_id)
    }

    async fn states_of(&mut self, instance_id: &str) -> Result<Vec<StateRow>> {
        pg!(self, checks::states_of, instance_id)
    }

    async fn clear_states(&mut self, instance_id: Option<&str>) -> Result<()> {
        pg!(self, checks::clear_states, instance_id)
    }

    async fn state_counts(&mut self, alive: Alive) -> Result<StateCounts> {
        pg!(self, checks::state_counts, alive)
    }

    async fn attention_page(
        &mut self,
        q: &PageQuery,
        alive: Alive,
    ) -> Result<(Vec<AttentionRow>, i64)> {
        pg!(self, checks::attention_page, q, alive)
    }
}

#[async_trait]
impl ProbeOps for Handle<'_> {
    async fn list_probes(&mut self) -> Result<Vec<ProbeRow>, StoreError> {
        pg!(self, probes::list)
    }

    async fn get_probe(&mut self, name: &str) -> Result<(ProbeRow, Vec<u8>), StoreError> {
        pg!(self, probes::get, name)
    }

    async fn put_probe(&mut self, p: &NewProbe<'_>) -> Result<ProbeRow, StoreError> {
        pg!(self, probes::put, p)
    }

    async fn delete_probe(&mut self, name: &str) -> Result<u64, StoreError> {
        pg!(self, probes::delete, name)
    }
}
