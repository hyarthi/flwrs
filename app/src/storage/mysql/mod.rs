//! The main database in MySQL / MariaDB (feature `mysql`): the query
//! modules (async functions on a connection, `?` parameters), the row
//! mappings, and [`Handle`], which implements the storage traits on a pooled
//! connection or a transaction. The tables live in the feature's database
//! (`[db.main] schema`): `~.` in the SQL (`flwrs_core::pools`).
//!
//! MySQL has no nested transactions: a nested [`Ops::begin`] is a
//! savepoint. A transaction or savepoint dropped without a commit queues its
//! rollback, which runs before the connection's next statement (a
//! connection dropped meanwhile is reset by the pool, which rolls back).

mod checks;
mod drafts;
mod history;
mod notes;
mod plugins;
mod probes;
mod rows;
mod scenes;

use super::*;
use flwrs_core::mysql::Conn;
use flwrs_core::mysql::Queryable;
use flwrs_core::mysql::mysql_async::{Row, Value};
use flwrs_core::mysql::{Pool, WRITE_LOCK, limit_idle, unlimit_idle};
use std::sync::Arc;

type Result<T, E = StoreError> = std::result::Result<T, E>;

/// Query parameters, in the order of the statement's `?`s.
type Params = Vec<Value>;

/// `TRUE AND …`: each search pattern in one of `columns` (lowercased), `!`
/// escaping; its values (`?` is positional: each pattern once per column).
fn search_cond(columns: &[&str], patterns: &[String]) -> (String, Params) {
    let mut sql = String::from("TRUE");
    let mut values = vec![];
    for p in patterns {
        let any: Vec<String> = columns
            .iter()
            .map(|c| format!("LOWER({c}) LIKE ? ESCAPE '!'"))
            .collect();
        sql.push_str(&format!(" AND ({})", any.join(" OR ")));
        values.extend(columns.iter().map(|_| v(p.clone())));
    }
    (sql, values)
}

/// Every row `sql` answers, mapped by `f`.
async fn all<T>(
    c: &mut Conn,
    sql: &str,
    params: Params,
    f: impl Fn(&Row) -> Result<T> + Send,
) -> Result<Vec<T>> {
    let rows: Vec<Row> = c.exec(sql, params).await?;
    rows.iter().map(f).collect()
}

/// The row `sql` answers, if any.
async fn opt<T>(
    c: &mut Conn,
    sql: &str,
    params: Params,
    f: impl Fn(&Row) -> Result<T> + Send,
) -> Result<Option<T>> {
    let row: Option<Row> = c.exec_first(sql, params).await?;
    row.as_ref().map(f).transpose()
}

/// The row `sql` answers; none is `NotFound`.
async fn one<T>(
    c: &mut Conn,
    sql: &str,
    params: Params,
    f: impl Fn(&Row) -> Result<T> + Send,
) -> Result<T> {
    opt(c, sql, params, f).await?.ok_or(StoreError::NotFound)
}

/// Runs `sql`; the rows it matched.
async fn exec(c: &mut Conn, sql: &str, params: Params) -> Result<u64> {
    c.exec_drop(sql, params).await?;
    Ok(c.affected_rows())
}

/// A value for a JSON column (kept as text, as the SQLite backend keeps it).
fn json_text<T: serde::Serialize + ?Sized>(value: &T) -> Result<String> {
    serde_json::to_string(value).map_err(StoreError::other)
}

/// A time as the tables keep it (UTC).
fn time(t: &chrono::DateTime<Local>) -> Value {
    t.naive_utc().into()
}

/// Now, as the tables keep it.
fn now() -> Value {
    chrono::Utc::now().naive_utc().into()
}

/// A parameter.
fn v(x: impl Into<Value>) -> Value {
    x.into()
}

/// The main database in a MySQL / MariaDB database.
pub(crate) struct MysqlMain {
    pool: Pool,
}

impl MysqlMain {
    pub(crate) fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl MainStore for MysqlMain {
    async fn conn_on(&self, topic: Topic) -> Result<Box<dyn Ops>> {
        Ok(Box::new(Handle::owned(self.pool.get().await?, topic)))
    }

    async fn lookup(&self) -> Result<Box<dyn Ops>> {
        let c = self.pool.clone().reserved().get().await?;
        Ok(Box::new(Handle::owned(c, Topic::All)))
    }

    async fn ping(&self) -> Result<()> {
        self.pool.ping().await
    }

    #[cfg(test)]
    fn raw(&self) -> Raw<'_> {
        Raw::Mysql(&self.pool)
    }
}

/// A pooled connection, or a transaction (`depth` 1) or savepoint (deeper)
/// on one.
pub(crate) struct Handle<'c> {
    conn: Slot<'c>,
    /// Rollbacks of dropped transactions and savepoints, run before the
    /// connection's next statement.
    undo: Arc<parking_lot::Mutex<Vec<String>>>,
    /// What its write transactions change, for the change feed.
    topic: Topic,
    /// What the transaction touched (shared with its savepoints).
    touched: super::TouchedSet,
    depth: u32,
    done: bool,
}

enum Slot<'c> {
    Owned(Conn),
    Borrowed(&'c mut Conn),
}

impl Handle<'_> {
    fn owned(conn: Conn, topic: Topic) -> Self {
        Self {
            conn: Slot::Owned(conn),
            undo: Arc::default(),
            topic,
            touched: Arc::default(),
            depth: 0,
            done: false,
        }
    }

    /// The transaction touched this scene (the change feed logs it).
    fn touch(&self, scene_id: &str) {
        if self.depth > 0 {
            self.touched.lock().scenes.insert(scene_id.to_string());
        }
    }

    /// The transaction touched something no scene names.
    fn touch_all(&self) {
        if self.depth > 0 {
            self.touched.lock().unknown = true;
        }
    }

    /// The connection, once the queued rollbacks have run.
    async fn ready(&mut self) -> Result<&mut Conn> {
        let pending = std::mem::take(&mut *self.undo.lock());
        let c: &mut Conn = match &mut self.conn {
            Slot::Owned(c) => c,
            Slot::Borrowed(c) => c,
        };
        for statement in pending {
            let ended = statement == rollback(1);
            c.query_drop(statement).await?;
            if ended {
                unlimit_idle(c).await?;
            }
        }
        Ok(c)
    }
}

impl Drop for Handle<'_> {
    fn drop(&mut self) {
        if self.depth > 0 && !self.done {
            self.undo.lock().push(rollback(self.depth));
        }
    }
}

/// Undoes the transaction (`depth` 1) or savepoint at `depth`.
fn rollback(depth: u32) -> String {
    if depth == 1 {
        "ROLLBACK".to_string()
    } else {
        format!("ROLLBACK TO SAVEPOINT flwrs_{depth}")
    }
}

/// Runs a query function on the handle's connection.
macro_rules! my {
    ($self:ident, $f:path $(, $arg:expr)* $(,)?) => {{
        let c = $self.ready().await?;
        $f(c $(, $arg)*).await
    }};
}

/// Write transactions take the database's write lock first: writers go one
/// at a time, as with SQLite's `BEGIN IMMEDIATE`. Nested ones are savepoints.
#[async_trait]
impl Ops for Handle<'_> {
    async fn begin(&mut self) -> Result<Box<dyn WriteTx + '_>> {
        let undo = self.undo.clone();
        let topic = self.topic;
        let depth = self.depth + 1;
        // A new transaction starts with nothing touched; savepoints share it.
        let touched = if depth == 1 {
            Arc::default()
        } else {
            self.touched.clone()
        };
        let c = self.ready().await?;
        if depth == 1 {
            limit_idle(c).await?;
            c.query_drop("START TRANSACTION").await?;
            if let Err(e) = c.query_drop(WRITE_LOCK).await {
                undo.lock().push(rollback(1));
                return Err(e.into());
            }
        } else {
            c.query_drop(format!("SAVEPOINT flwrs_{depth}")).await?;
        }
        Ok(Box::new(Handle {
            conn: Slot::Borrowed(c),
            undo,
            topic,
            touched,
            depth,
            done: false,
        }))
    }
}

#[async_trait]
impl WriteTx for Handle<'_> {
    async fn commit(mut self: Box<Self>) -> Result<()> {
        let (depth, topic) = (self.depth, self.topic);
        if depth == 0 {
            return Ok(());
        }
        let feed = (depth == 1).then(super::feed).flatten();
        let touched = self.touched.lock().clone();
        let c = self.ready().await?;
        if depth == 1 {
            if let Some(feed) = feed {
                for statement in (feed.bump)(topic, &touched) {
                    c.query_drop(statement).await?;
                }
            }
            c.query_drop("COMMIT").await?;
            // Committed, whatever this says: a connection it fails on is
            // gone, which its next statement finds.
            let _ = unlimit_idle(c).await;
        } else {
            c.query_drop(format!("RELEASE SAVEPOINT flwrs_{depth}"))
                .await?;
        }
        self.done = true;
        if let Some(feed) = feed {
            (feed.committed)();
        }
        Ok(())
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
        my!(self, scenes::get_scene, id)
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
        my!(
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
        my!(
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
        my!(self, scenes::bump_revision, scene_id)
    }

    async fn set_scene_enabled(&mut self, id: &str, enabled: bool) -> Result<Scene, StoreError> {
        self.touch(id);
        my!(self, scenes::set_scene_enabled, id, enabled)
    }

    async fn delete_scene(&mut self, id: &str) -> Result<u64, StoreError> {
        self.touch(id);
        my!(self, scenes::delete_scene, id)
    }

    async fn set_managed_by(
        &mut self,
        id: &str,
        managed_by: Option<&str>,
    ) -> Result<(), StoreError> {
        self.touch(id);
        my!(self, scenes::set_managed_by, id, managed_by)
    }

    async fn managed_scene_id(&mut self, managed_by: &str) -> Result<Option<String>, StoreError> {
        my!(self, scenes::managed_scene_id, managed_by)
    }

    async fn all_scenes(&mut self) -> Result<Vec<Scene>, StoreError> {
        my!(self, scenes::all_scenes)
    }

    async fn scene_page(&mut self, filters: &ListFilters) -> Result<Vec<ScenePageRow>> {
        my!(self, scenes::scene_page, filters)
    }

    async fn scene_names(&mut self, ids: &[String]) -> Result<Vec<SceneNameRow>, StoreError> {
        my!(self, scenes::scene_names, ids)
    }

    async fn count_scenes(&mut self, filters: &ListFilters) -> Result<i64, StoreError> {
        my!(self, scenes::count_scenes, filters)
    }

    async fn enabled_scene_ids(&mut self) -> Result<Vec<String>, StoreError> {
        my!(self, scenes::enabled_scene_ids)
    }

    async fn plugin_usage(&mut self, plugin_ids: &[String]) -> Result<Vec<PluginUse>, StoreError> {
        my!(self, scenes::plugin_usage, plugin_ids)
    }

    async fn tunnel_nodes(&mut self) -> Result<Vec<crate::storage::TunnelNodeRow>, StoreError> {
        my!(self, scenes::tunnel_nodes)
    }
}

#[async_trait]
impl GraphOps for Handle<'_> {
    async fn list_nodes(
        &mut self,
        store: Store,
        scene_id: &str,
    ) -> Result<Vec<NodeRow>, StoreError> {
        my!(self, scenes::list_nodes, store, scene_id)
    }

    async fn get_node(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
    ) -> Result<NodeRow, StoreError> {
        my!(self, scenes::get_node, store, scene_id, id)
    }

    async fn insert_node(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
        v: &NodeValues<'_>,
    ) -> Result<NodeRow, StoreError> {
        self.touch(scene_id);
        my!(self, scenes::insert_node, store, scene_id, id, v)
    }

    async fn update_node(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
        v: &NodeValues<'_>,
    ) -> Result<NodeRow, StoreError> {
        self.touch(scene_id);
        my!(self, scenes::update_node, store, scene_id, id, v)
    }

    async fn get_ui(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
    ) -> Result<Option<Option<String>>, StoreError> {
        my!(self, scenes::get_ui, store, scene_id, id)
    }

    async fn set_ui(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
        ui: Option<&str>,
    ) -> Result<bool, StoreError> {
        self.touch(scene_id);
        my!(self, scenes::set_ui, store, scene_id, id, ui)
    }

    async fn set_edge_ui(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
        ui: Option<&str>,
    ) -> Result<bool, StoreError> {
        self.touch(scene_id);
        my!(self, scenes::set_edge_ui, store, scene_id, id, ui)
    }

    async fn delete_node(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
    ) -> Result<u64, StoreError> {
        self.touch(scene_id);
        my!(self, scenes::delete_node, store, scene_id, id)
    }

    async fn list_edges(
        &mut self,
        store: Store,
        scene_id: &str,
    ) -> Result<Vec<EdgeRow>, StoreError> {
        my!(self, scenes::list_edges, store, scene_id)
    }

    async fn get_edge(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
    ) -> Result<EdgeRow, StoreError> {
        my!(self, scenes::get_edge, store, scene_id, id)
    }

    async fn insert_edge(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
        v: &EdgeValues<'_>,
    ) -> Result<EdgeRow, StoreError> {
        self.touch(scene_id);
        my!(self, scenes::insert_edge, store, scene_id, id, v)
    }

    async fn update_edge(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
        v: &EdgeValues<'_>,
    ) -> Result<EdgeRow, StoreError> {
        self.touch(scene_id);
        my!(self, scenes::update_edge, store, scene_id, id, v)
    }

    async fn delete_edge(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
    ) -> Result<u64, StoreError> {
        self.touch(scene_id);
        my!(self, scenes::delete_edge, store, scene_id, id)
    }
}

#[async_trait]
impl UploadOps for Handle<'_> {
    async fn list_uploads(
        &mut self,
        store: Store,
        node_id: &str,
    ) -> Result<Vec<NodeUpload>, StoreError> {
        my!(self, scenes::list_uploads, store, node_id)
    }

    async fn list_scene_uploads(
        &mut self,
        store: Store,
        scene_id: &str,
    ) -> Result<Vec<NodeUpload>, StoreError> {
        my!(self, scenes::list_scene_uploads, store, scene_id)
    }

    async fn get_upload(
        &mut self,
        store: Store,
        node_id: &str,
        name: &str,
    ) -> Result<NodeUpload, StoreError> {
        my!(self, scenes::get_upload, store, node_id, name)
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
        my!(self, scenes::put_upload, store, node_id, name, sha256, size)
    }

    async fn delete_upload(
        &mut self,
        store: Store,
        node_id: &str,
        name: &str,
    ) -> Result<u64, StoreError> {
        self.touch_all();
        my!(self, scenes::delete_upload, store, node_id, name)
    }

    async fn stored_files(&mut self) -> Result<Vec<(String, String)>, StoreError> {
        my!(self, scenes::stored_files)
    }

    async fn replace_uploads(
        &mut self,
        store: Store,
        node_id: &str,
        uploads: &[NodeUpload],
    ) -> Result<(), StoreError> {
        self.touch_all();
        my!(self, drafts::replace_uploads, store, node_id, uploads)
    }

    async fn draft_uploads(&mut self, scene_id: &str) -> Result<Vec<NodeUpload>, StoreError> {
        my!(self, drafts::all_uploads, scene_id)
    }
}

#[async_trait]
impl DraftOps for Handle<'_> {
    async fn clear_submit(&mut self, scene_id: &str) -> Result<u64, StoreError> {
        self.touch(scene_id);
        my!(self, drafts::clear_submit, scene_id)
    }

    async fn mark_waiting(&mut self, scene_id: &str, id: &str) -> Result<(), StoreError> {
        self.touch(scene_id);
        my!(self, drafts::mark_waiting, scene_id, id)
    }

    async fn set_wait_problems(
        &mut self,
        scene_id: &str,
        id: &str,
        problems: &str,
    ) -> Result<(), StoreError> {
        self.touch(scene_id);
        my!(self, drafts::set_wait_problems, scene_id, id, problems)
    }

    async fn mark_failed(
        &mut self,
        scene_id: &str,
        id: &str,
        problems: &str,
        message: Option<&str>,
    ) -> Result<(), StoreError> {
        self.touch(scene_id);
        my!(self, drafts::mark_failed, scene_id, id, problems, message)
    }

    async fn fail_all_waiting(&mut self, message: &str) -> Result<u64, StoreError> {
        my!(self, drafts::fail_all_waiting, message)
    }

    async fn get_draft(&mut self, scene_id: &str) -> Result<Option<DraftRow>, StoreError> {
        my!(self, drafts::get, scene_id)
    }

    async fn insert_draft(
        &mut self,
        scene: &Scene,
        base_hash: &str,
    ) -> Result<DraftRow, StoreError> {
        self.touch(&scene.id);
        my!(self, drafts::insert, scene, base_hash)
    }

    async fn draft_touched(&mut self, scene_id: &str) -> Result<(), StoreError> {
        self.touch(scene_id);
        my!(self, drafts::touched, scene_id)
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
        my!(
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
        my!(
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
        my!(self, drafts::set_base_revision, scene_id, revision)
    }

    async fn delete_draft(&mut self, scene_id: &str) -> Result<u64, StoreError> {
        self.touch(scene_id);
        my!(self, drafts::delete, scene_id)
    }

    async fn draft_nodes(&mut self, scene_id: &str) -> Result<Vec<(NodeRow, RowMeta)>, StoreError> {
        my!(self, drafts::all_nodes, scene_id)
    }

    async fn draft_edges(&mut self, scene_id: &str) -> Result<Vec<(EdgeRow, RowMeta)>, StoreError> {
        my!(self, drafts::all_edges, scene_id)
    }

    async fn row_meta(
        &mut self,
        kind: RowKind,
        scene_id: &str,
        id: &str,
    ) -> Result<Option<RowMeta>, StoreError> {
        my!(self, drafts::meta, kind, scene_id, id)
    }

    async fn set_row_meta(
        &mut self,
        kind: RowKind,
        id: &str,
        meta: &RowMeta,
    ) -> Result<(), StoreError> {
        my!(self, drafts::set_meta, kind, id, meta)
    }

    async fn delete_draft_row(&mut self, kind: RowKind, id: &str) -> Result<(), StoreError> {
        my!(self, drafts::delete_row, kind, id)
    }

    async fn put_draft_node(&mut self, row: &NodeRow, meta: &RowMeta) -> Result<(), StoreError> {
        my!(self, drafts::put_node, row, meta)
    }

    async fn put_draft_edge(&mut self, row: &EdgeRow, meta: &RowMeta) -> Result<(), StoreError> {
        my!(self, drafts::put_edge, row, meta)
    }
}

#[async_trait]
impl HistoryOps for Handle<'_> {
    async fn history_snapshot(&mut self, scene_id: &str) -> Result<String, StoreError> {
        my!(self, history::history_snapshot, scene_id)
    }

    async fn history_at(&mut self, scene_id: &str) -> Result<i64, StoreError> {
        my!(self, history::history_at, scene_id)
    }

    async fn history_set_at(&mut self, scene_id: &str, seq: i64) -> Result<(), StoreError> {
        my!(self, history::history_set_at, scene_id, seq)
    }

    async fn history_state(
        &mut self,
        scene_id: &str,
        seq: i64,
    ) -> Result<Option<(String, Option<String>, String)>, StoreError> {
        my!(self, history::history_state, scene_id, seq)
    }

    async fn history_drop_after(&mut self, scene_id: &str, at: i64) -> Result<(), StoreError> {
        my!(self, history::history_drop_after, scene_id, at)
    }

    async fn history_delete(&mut self, scene_id: &str, seq: i64) -> Result<(), StoreError> {
        my!(self, history::history_delete, scene_id, seq)
    }

    async fn history_insert(
        &mut self,
        scene_id: &str,
        seq: i64,
        label: &str,
        group: Option<&str>,
        snapshot: &str,
    ) -> Result<(), StoreError> {
        my!(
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
        my!(
            self,
            history::history_trim,
            scene_id,
            at,
            max_steps,
            max_bytes
        )
    }

    async fn history_has_before(&mut self, scene_id: &str, at: i64) -> Result<bool, StoreError> {
        my!(self, history::history_has_before, scene_id, at)
    }

    async fn history_label(
        &mut self,
        scene_id: &str,
        seq: i64,
    ) -> Result<Option<String>, StoreError> {
        my!(self, history::history_label, scene_id, seq)
    }

    async fn history_next(
        &mut self,
        scene_id: &str,
        at: i64,
        back: bool,
    ) -> Result<Option<(i64, String)>, StoreError> {
        my!(self, history::history_next, scene_id, at, back)
    }

    async fn history_moved(&mut self, scene_id: &str, seq: i64) -> Result<(), StoreError> {
        my!(self, history::history_moved, scene_id, seq)
    }

    async fn history_restore(&mut self, scene_id: &str, snapshot: &str) -> Result<(), StoreError> {
        my!(self, history::history_restore, scene_id, snapshot)
    }
}

#[async_trait]
impl NotesOps for Handle<'_> {
    async fn upload_hashes(
        &mut self,
        store: Store,
        node_id: &str,
    ) -> Result<Vec<(String, String)>, StoreError> {
        my!(self, notes::upload_hashes, store, node_id)
    }

    async fn clear_run_notes(&mut self, node_id: &str, key: &str) -> Result<(), StoreError> {
        my!(self, notes::clear_run_notes, node_id, key)
    }

    async fn put_run_warnings(
        &mut self,
        node_id: &str,
        key: &str,
        warnings: &[String],
    ) -> Result<(), StoreError> {
        my!(self, notes::put_run_warnings, node_id, key, warnings)
    }

    async fn put_run_refusal(
        &mut self,
        node_id: &str,
        key: &str,
        errors: &[String],
    ) -> Result<(), StoreError> {
        my!(self, notes::put_run_refusal, node_id, key, errors)
    }

    async fn keep_recent_runs(&mut self, node_id: &str, runs: i64) -> Result<(), StoreError> {
        my!(self, notes::keep_recent_runs, node_id, runs)
    }

    async fn run_notes(
        &mut self,
        node_id: &str,
        key: &str,
    ) -> Result<Option<RunNotes>, StoreError> {
        my!(self, notes::run_notes, node_id, key)
    }

    async fn forget_run_notes(&mut self) -> Result<(), StoreError> {
        my!(self, notes::forget_run_notes)
    }
}

#[async_trait]
impl PluginOps for Handle<'_> {
    async fn get_plugin(&mut self, id: &str) -> Result<Plugin, StoreError> {
        my!(self, plugins::get, id)
    }

    async fn plugin_page(&mut self, query: &PageQuery) -> Result<Vec<Plugin>, StoreError> {
        my!(self, plugins::page, query)
    }

    async fn count_plugins(&mut self, query: &PageQuery) -> Result<i64, StoreError> {
        my!(self, plugins::count, query)
    }

    async fn list_plugins(&mut self) -> Result<Vec<Plugin>, StoreError> {
        my!(self, plugins::list)
    }

    async fn insert_plugin(&mut self, p: &NewPlugin) -> Result<Plugin, StoreError> {
        my!(self, plugins::insert, p)
    }

    async fn update_plugin_package(&mut self, p: &NewPlugin) -> Result<Plugin, StoreError> {
        my!(self, plugins::update_package, p)
    }

    async fn delete_plugin(&mut self, id: &str) -> Result<u64, StoreError> {
        my!(self, plugins::delete, id)
    }

    async fn nodes_using(&mut self, plugin_id: &str) -> Result<Vec<(String, String)>, StoreError> {
        my!(self, plugins::nodes_using, plugin_id)
    }

    async fn set_nodes_plugin_version(
        &mut self,
        plugin_id: &str,
        version: &str,
    ) -> Result<(), StoreError> {
        my!(self, plugins::set_nodes_plugin_version, plugin_id, version)
    }

    async fn set_node_config(&mut self, node_id: &str, config: &str) -> Result<(), StoreError> {
        my!(self, plugins::set_node_config, node_id, config)
    }

    async fn enabled_scenes_using(&mut self, plugin_id: &str) -> Result<Vec<String>, StoreError> {
        my!(self, plugins::enabled_scenes_using, plugin_id)
    }
}

#[async_trait]
impl CheckOps for Handle<'_> {
    async fn stale_checks(&mut self) -> Result<Vec<String>> {
        my!(self, checks::stale_checks)
    }

    async fn all_scene_ids(&mut self) -> Result<Vec<String>> {
        my!(self, checks::all_scene_ids)
    }

    async fn check_keys(&mut self, scene_id: &str) -> Result<Vec<String>> {
        my!(self, checks::check_keys, scene_id)
    }

    async fn set_check_keys(&mut self, scene_id: &str, keys: &[String]) -> Result<()> {
        self.touch(scene_id);
        my!(self, checks::set_check_keys, scene_id, keys)
    }

    async fn scenes_with_keys(
        &mut self,
        except: &str,
        exact: &[String],
        prefixes: &[String],
        enabled_only: bool,
    ) -> Result<Vec<String>> {
        my!(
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
        my!(self, checks::mark_checks_stale, scene_ids)
    }

    async fn put_check(&mut self, row: &CheckRow) -> Result<()> {
        self.touch(&row.scene_id);
        my!(self, checks::put_check, row)
    }

    async fn put_state(&mut self, row: &StateRow, alive: Alive) -> Result<bool> {
        my!(self, checks::put_state, row, &alive)
    }

    async fn delete_state(&mut self, scene_id: &str, instance_id: &str) -> Result<()> {
        my!(self, checks::delete_state, scene_id, instance_id)
    }

    async fn states_of(&mut self, instance_id: &str) -> Result<Vec<StateRow>> {
        my!(self, checks::states_of, instance_id)
    }

    async fn clear_states(&mut self, instance_id: Option<&str>) -> Result<()> {
        my!(self, checks::clear_states, instance_id)
    }

    async fn state_counts(&mut self, alive: Alive) -> Result<StateCounts> {
        my!(self, checks::state_counts, alive)
    }

    async fn attention_page(
        &mut self,
        q: &PageQuery,
        alive: Alive,
    ) -> Result<(Vec<AttentionRow>, i64)> {
        my!(self, checks::attention_page, q, alive)
    }
}

#[async_trait]
impl ProbeOps for Handle<'_> {
    async fn list_probes(&mut self) -> Result<Vec<ProbeRow>, StoreError> {
        my!(self, probes::list)
    }

    async fn get_probe(&mut self, name: &str) -> Result<(ProbeRow, Vec<u8>), StoreError> {
        my!(self, probes::get, name)
    }

    async fn put_probe(&mut self, p: &NewProbe<'_>) -> Result<ProbeRow, StoreError> {
        my!(self, probes::put, p)
    }

    async fn delete_probe(&mut self, name: &str) -> Result<u64, StoreError> {
        my!(self, probes::delete, name)
    }
}
