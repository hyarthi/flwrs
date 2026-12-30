//! The server's own storage, behind backend-neutral traits: the main
//! database's entities (scenes, graphs, uploads, drafts, undo history,
//! configurator notes, plugins). Services talk to an [`Ops`] handle (a
//! connection; [`Ops::begin`] gives a [`WriteTx`] on it) and never see
//! SQL; each backend implements the traits (`sqlite`, `postgres`,
//! `mysql`). The node queues' storage is the director's (`director::queue::store`).

#[cfg(feature = "mysql")]
pub(crate) mod mysql;
#[cfg(feature = "postgres")]
pub(crate) mod postgres;
pub(crate) mod sqlite;

use crate::modules::node_config::SceneDefaults;
use crate::modules::plugin::service::{NewPlugin, Plugin};
use crate::modules::scene::service::{EdgeRow, ListFilters, NodeRow, NodeUpload, PluginUse, Scene};
use async_trait::async_trait;
use chrono::Local;
use flwrs_types::groups::Group;
use std::sync::OnceLock;

pub(crate) use flwrs_core::store::StoreError;

/// Which graph a call reads or writes: the live one, or the scene's draft.
/// A draft's removed rows are tombstones, which reads leave out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Store {
    Live,
    Draft,
}

/// A draft row's kind: a node or an edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RowKind {
    Node,
    Edge,
}

/// A node's own columns, for inserts and updates.
pub(crate) struct NodeValues<'a> {
    pub name: Option<&'a str>,
    pub node_type: &'a str,
    pub plugin_id: &'a str,
    pub plugin_version: Option<&'a str>,
    pub config: &'a str,
}

/// A live tunnel node (`modules/tunnel.rs`), as `SceneOps::tunnel_nodes`
/// lists it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TunnelNodeRow {
    pub scene_id: String,
    pub scene_name: String,
    pub scene_enabled: bool,
    pub node_id: String,
    pub node_name: Option<String>,
    pub plugin_id: String,
    /// The node's config (JSON).
    pub config: String,
}

impl TunnelNodeRow {
    pub(crate) fn is_sink(&self) -> bool {
        self.plugin_id == crate::modules::tunnel::SINK
    }

    pub(crate) fn launch_args(&self) -> serde_json::Value {
        serde_json::from_str::<serde_json::Value>(&self.config)
            .ok()
            .and_then(|c| c.get("launch_args").cloned())
            .unwrap_or(serde_json::Value::Null)
    }
}

/// An edge's own columns, for inserts and updates.
pub(crate) struct EdgeValues<'a> {
    pub name: Option<&'a str>,
    pub source_node_id: &'a str,
    pub target_node_id: &'a str,
    pub mapping: Option<&'a str>,
}

/// A draft's own row: its scene settings and where it started from.
#[derive(Debug, Clone)]
pub(crate) struct DraftRow {
    pub scene_id: String,
    pub base_revision: i64,
    pub name: String,
    pub max_hops: Option<u32>,
    pub defaults: SceneDefaults,
    pub groups: Vec<Group>,
    pub base_hash: String,
    pub conflict: Option<String>,
    pub create_time: chrono::DateTime<Local>,
    pub update_time: chrono::DateTime<Local>,
    /// A submit held back by its pre-flight check: `WAITING` or `FAILED`.
    pub submit_state: Option<String>,
    /// Its problems (`PreflightIssue`s, JSON).
    pub submit_problems: Option<String>,
    pub submit_message: Option<String>,
    pub submit_time: Option<chrono::DateTime<Local>>,
    /// The wait in progress.
    pub submit_id: Option<String>,
}

/// A draft node's or edge's own columns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RowMeta {
    pub id: String,
    /// The live row's content hash at the base; `None` = added in the draft.
    pub base_hash: Option<String>,
    /// Removed in the draft (a tombstone).
    pub removed: bool,
    pub conflict: Option<String>,
}

/// What the configurator run behind some settings had to say.
#[derive(Debug, Clone)]
pub(crate) struct RunNotes {
    pub warnings: Vec<String>,
    /// It refused these settings (only a draft keeps them).
    pub errors: Vec<String>,
    pub time: chrono::DateTime<Local>,
}

/// The main database, whatever its backend.
#[derive(Clone, Debug)]
/// A page of a list (offset, limit) and its search: words that must each
/// be in one of the list's searched columns (case aside).
pub(crate) struct PageQuery {
    pub(crate) offset: i64,
    pub(crate) limit: i64,
    /// Lowercase words; none = every row.
    pub(crate) search: Vec<String>,
    /// Scenes only: enabled ones, or disabled ones (none: both).
    pub(crate) enabled: Option<bool>,
}

impl PageQuery {
    /// At most this many search words count (the rest are ignored).
    pub(crate) const MAX_WORDS: usize = 8;

    pub(crate) fn new(offset: i64, limit: i64) -> Self {
        Self {
            offset,
            limit,
            search: vec![],
            enabled: None,
        }
    }

    /// The same, searching for the words of `query`.
    pub(crate) fn searching(mut self, query: &str) -> Self {
        self.search = query
            .split_whitespace()
            .take(Self::MAX_WORDS)
            .map(str::to_lowercase)
            .collect();
        self
    }

    /// The search words as `LIKE` patterns (`%word%`, lowercase), with `!` as
    /// the escape character for `%`, `_` and `!` in them.
    pub(crate) fn like_patterns(&self) -> Vec<String> {
        self.search
            .iter()
            .map(|w| {
                let mut p = String::with_capacity(w.len() + 2);
                p.push('%');
                for c in w.chars() {
                    if matches!(c, '%' | '_' | '!') {
                        p.push('!');
                    }
                    p.push(c);
                }
                p.push('%');
                p
            })
            .collect()
    }
}

#[async_trait]
pub(crate) trait MainStore: Send + Sync {
    /// A connection (each call stands alone, unless in a transaction from
    /// [`Ops::begin`]) whose writes count as changes to every [`Topic`].
    async fn conn(&self) -> Result<Box<dyn Ops>, StoreError> {
        self.conn_on(Topic::All).await
    }

    /// A connection whose write transactions count as changes to `topic`
    /// in cluster mode's change feed.
    async fn conn_on(&self, topic: Topic) -> Result<Box<dyn Ops>, StoreError>;

    /// A connection for a short read, which callers may already hold a
    /// connection for: it comes from a reserve, so they never wait for each
    /// other. While it's held, no other connection is asked for.
    async fn lookup(&self) -> Result<Box<dyn Ops>, StoreError> {
        self.conn().await
    }

    /// Checks that the database answers (readiness).
    async fn ping(&self) -> Result<(), StoreError>;

    /// Tests run raw SQL against the database (setting up odd states).
    #[cfg(test)]
    fn raw(&self) -> Raw<'_>;
}

/// Tests: the database underneath, for raw SQL. Statements are written for
/// both backends (`?N` parameters, plain SQL); [`Raw::execute`] turns them
/// into Postgres' form when the tests run there.
#[cfg(test)]
pub(crate) enum Raw<'a> {
    Sqlite(&'a flwrs_core::sqlite::Pool),
    #[cfg(feature = "postgres")]
    Postgres(&'a flwrs_core::postgres::Pool),
    #[cfg(feature = "mysql")]
    Mysql(&'a flwrs_core::mysql::Pool),
}

#[cfg(test)]
impl<'a> Raw<'a> {
    /// The SQLite pool (tests of SQLite-only behaviour), if that's the backend.
    pub(crate) fn sqlite(&self) -> Option<&'a flwrs_core::sqlite::Pool> {
        match self {
            Raw::Sqlite(pool) => Some(pool),
            #[cfg(feature = "postgres")]
            Raw::Postgres(_) => None,
            #[cfg(feature = "mysql")]
            Raw::Mysql(_) => None,
        }
    }

    /// Runs one statement with `?N` parameters; the rows it changed.
    pub(crate) async fn execute(
        &self,
        sql: &str,
        params: Vec<flwrs_core::sqlite::rusqlite::types::Value>,
    ) -> Result<u64, StoreError> {
        match self {
            Raw::Sqlite(pool) => Ok(pool.execute(sql.to_string(), params).await? as u64),
            #[cfg(feature = "postgres")]
            Raw::Postgres(pool) => {
                use flwrs_core::postgres::GenericClient;
                let (sql, params) = postgres_form(&marked(sql), params);
                let refs: Vec<&(dyn flwrs_core::postgres::tokio_postgres::types::ToSql + Sync)> =
                    params.iter().map(|p| p.as_ref() as _).collect();
                Ok(pool.get().await?.execute(&sql, &refs).await?)
            }
            #[cfg(feature = "mysql")]
            Raw::Mysql(pool) => {
                use flwrs_core::mysql::Queryable;
                let (sql, params) = mysql_form(&marked(sql), params);
                let mut c = pool.get().await?;
                c.exec_drop(sql, params).await?;
                Ok(c.affected_rows())
            }
        }
    }

    /// One integer `sql` answers (e.g. a count).
    pub(crate) async fn query_i64(
        &self,
        sql: &str,
        params: Vec<flwrs_core::sqlite::rusqlite::types::Value>,
    ) -> Result<i64, StoreError> {
        match self {
            Raw::Sqlite(pool) => Ok(pool.query_one(sql.to_string(), params).await?),
            #[cfg(feature = "postgres")]
            Raw::Postgres(pool) => {
                use flwrs_core::postgres::GenericClient;
                let (sql, params) = postgres_form(&marked(sql), params);
                let refs: Vec<&(dyn flwrs_core::postgres::tokio_postgres::types::ToSql + Sync)> =
                    params.iter().map(|p| p.as_ref() as _).collect();
                Ok(pool.get().await?.query_one(&sql, &refs).await?.try_get(0)?)
            }
            #[cfg(feature = "mysql")]
            Raw::Mysql(pool) => {
                use flwrs_core::mysql::Queryable;
                let (sql, params) = mysql_form(&marked(sql), params);
                let mut c = pool.get().await?;
                let n: Option<i64> = c.exec_first(sql, params).await?;
                n.ok_or(StoreError::NotFound)
            }
        }
    }
}

/// Statements shared with SQLite name their tables plainly: marked here, as
/// the database backends' own SQL is.
#[cfg(all(test, any(feature = "postgres", feature = "mysql")))]
fn marked(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len() + 8);
    let mut after = false;
    for word in sql.split_inclusive(char::is_whitespace) {
        if after && word.starts_with(|c: char| c.is_ascii_lowercase()) {
            out.push_str(flwrs_core::pools::SCHEMA_MARK);
        }
        after = matches!(word.trim_end(), "FROM" | "INTO" | "UPDATE" | "JOIN")
            || word.trim().is_empty() && after;
        out.push_str(word);
    }
    out
}

/// `?N` → `?`, with the values in the order they're used.
#[cfg(all(test, feature = "mysql"))]
fn mysql_form(
    sql: &str,
    params: Vec<flwrs_core::sqlite::rusqlite::types::Value>,
) -> (String, Vec<flwrs_core::mysql::mysql_async::Value>) {
    use flwrs_core::mysql::mysql_async::Value as My;
    use flwrs_core::sqlite::rusqlite::types::Value;
    let mut out = String::with_capacity(sql.len());
    let mut values = vec![];
    let mut chars = sql.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '?' {
            out.push(ch);
            continue;
        }
        let mut digits = String::new();
        while let Some(d) = chars.peek().filter(|d| d.is_ascii_digit()) {
            digits.push(*d);
            chars.next();
        }
        let n: usize = digits.parse().expect("?N parameters");
        out.push('?');
        values.push(match &params[n - 1] {
            Value::Integer(i) => My::from(*i),
            Value::Real(f) => My::from(*f),
            Value::Text(t) => My::from(t.as_str()),
            Value::Blob(b) => My::from(b.as_slice()),
            Value::Null => My::NULL,
        });
    }
    (out, values)
}

/// A raw statement's text parameter: text, or JSON for a `jsonb` column.
#[cfg(all(test, feature = "postgres"))]
#[derive(Debug)]
struct RawText(String);

#[cfg(all(test, feature = "postgres"))]
impl flwrs_core::postgres::tokio_postgres::types::ToSql for RawText {
    fn to_sql(
        &self,
        ty: &flwrs_core::postgres::tokio_postgres::types::Type,
        out: &mut bytes::BytesMut,
    ) -> Result<
        flwrs_core::postgres::tokio_postgres::types::IsNull,
        Box<dyn std::error::Error + Sync + Send>,
    > {
        use flwrs_core::postgres::JsonParam;
        use flwrs_core::postgres::tokio_postgres::types::Type;
        if *ty == Type::JSONB || *ty == Type::JSON {
            JsonParam(&self.0).to_sql(ty, out)
        } else {
            self.0.to_sql(ty, out)
        }
    }

    fn accepts(ty: &flwrs_core::postgres::tokio_postgres::types::Type) -> bool {
        <String as flwrs_core::postgres::tokio_postgres::types::ToSql>::accepts(ty)
            || <flwrs_core::postgres::JsonParam<'_> as flwrs_core::postgres::tokio_postgres::types::ToSql>::accepts(ty)
    }

    flwrs_core::postgres::tokio_postgres::types::to_sql_checked!();
}

/// `?N` → `$N` (a null as `NULL` in place, since Postgres types parameters
/// by their place), and the values as Postgres parameters.
#[cfg(all(test, feature = "postgres"))]
#[allow(clippy::type_complexity)]
fn postgres_form(
    sql: &str,
    params: Vec<flwrs_core::sqlite::rusqlite::types::Value>,
) -> (
    String,
    Vec<Box<dyn flwrs_core::postgres::tokio_postgres::types::ToSql + Sync + Send>>,
) {
    use flwrs_core::sqlite::rusqlite::types::Value;
    let mut out = String::with_capacity(sql.len());
    let mut chars = sql.chars().peekable();
    let mut numbers: Vec<usize> = Vec::new();
    while let Some(ch) = chars.next() {
        if ch != '?' {
            out.push(ch);
            continue;
        }
        let mut digits = String::new();
        while let Some(d) = chars.peek().filter(|d| d.is_ascii_digit()) {
            digits.push(*d);
            chars.next();
        }
        let n: usize = digits.parse().expect("?N parameters");
        if matches!(params.get(n - 1), Some(Value::Null)) {
            out.push_str("NULL");
        } else {
            if !numbers.contains(&n) {
                numbers.push(n);
            }
            out.push('$');
            out.push_str(&(numbers.iter().position(|&m| m == n).unwrap() + 1).to_string());
        }
    }
    let values = numbers
        .iter()
        .map(
            |&n| -> Box<dyn flwrs_core::postgres::tokio_postgres::types::ToSql + Sync + Send> {
                match &params[n - 1] {
                    Value::Integer(i) => Box::new(*i),
                    Value::Real(f) => Box::new(*f),
                    Value::Text(t) => Box::new(RawText(t.clone())),
                    Value::Blob(b) => Box::new(b.clone()),
                    Value::Null => unreachable!(),
                }
            },
        )
        .collect();
    (out, values)
}

/// A connection to the main database: every entity's operations.
#[async_trait]
pub(crate) trait Ops:
    SceneOps
    + GraphOps
    + UploadOps
    + DraftOps
    + HistoryOps
    + NotesOps
    + PluginOps
    + ProbeOps
    + CheckOps
    + Send
{
    /// A write transaction on this connection: its changes apply together at
    /// [`WriteTx::commit`], or not at all if it's dropped. It takes the
    /// database's write lock up front, so writers wait for each other rather
    /// than fail.
    async fn begin(&mut self) -> Result<Box<dyn WriteTx + '_>, StoreError>;
}

/// What a connection's writes change, for cluster mode's change feed: the
/// other instances re-read what they show of a topic when it moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Topic {
    /// Scenes, their graphs, drafts and uploads.
    Scenes,
    /// The plugin registry.
    Plugins,
    /// Uploaded probes.
    Probes,
    /// Every topic (a connection that may write anything).
    All,
}

#[cfg_attr(
    not(feature = "cluster"),
    allow(dead_code, reason = "cluster mode's change feed")
)]
impl Topic {
    /// The topics' names in the feed (`All` stands for all of them).
    pub(crate) const NAMES: [&str; 3] = ["scenes", "plugins", "probes"];

    pub(crate) fn names(self) -> &'static [&'static str] {
        match self {
            Topic::Scenes => &Self::NAMES[0..1],
            Topic::Plugins => &Self::NAMES[1..2],
            Topic::Probes => &Self::NAMES[2..3],
            Topic::All => &Self::NAMES,
        }
    }
}

/// Cluster mode's change feed: the statement every outermost write
/// transaction of a shared main database runs just before it commits (it
/// bumps the cluster schema's counters, so a change and its notice commit
/// together), and what to call once it has (the cluster runtime then tells
/// the other instances). Set once, at start-up, before anything writes.
#[cfg_attr(
    not(any(feature = "postgres", feature = "mysql")),
    allow(dead_code, reason = "the shared backends run it")
)]
pub(crate) struct Feed {
    /// The statements counting a topic's transaction, which touched these
    /// scenes (in order).
    pub bump: fn(Topic, &Touched) -> Vec<String>,
    pub committed: fn(),
}

/// What a write transaction of a shared main database touched, for the
/// change feed: scenes by id, or something no scene names (`unknown`: the
/// others read everything of the topic again).
#[derive(Debug, Default, Clone)]
#[cfg_attr(
    not(feature = "cluster"),
    allow(dead_code, reason = "cluster mode's change log")
)]
pub(crate) struct Touched {
    pub scenes: std::collections::BTreeSet<String>,
    pub unknown: bool,
}

/// A transaction's [`Touched`], shared with its savepoints.
#[cfg_attr(
    not(any(feature = "postgres", feature = "mysql")),
    allow(dead_code, reason = "the shared backends track it")
)]
pub(crate) type TouchedSet = std::sync::Arc<parking_lot::Mutex<Touched>>;

static FEED: OnceLock<Feed> = OnceLock::new();

#[cfg_attr(
    not(feature = "cluster"),
    allow(dead_code, reason = "cluster mode sets it")
)]
pub(crate) fn set_feed(feed: Feed) {
    let _ = FEED.set(feed);
}

#[cfg_attr(
    not(any(feature = "postgres", feature = "mysql")),
    allow(dead_code, reason = "the shared backends run it")
)]
pub(crate) fn feed() -> Option<&'static Feed> {
    FEED.get()
}

/// A write transaction.
#[async_trait]
pub(crate) trait WriteTx: Ops {
    async fn commit(self: Box<Self>) -> Result<(), StoreError>;
}

#[async_trait]
pub(crate) trait SceneOps: Send {
    async fn get_scene(&mut self, id: &str) -> Result<Scene, StoreError>;

    async fn create_scene(
        &mut self,
        id: &str,
        name: &str,
        max_hops: Option<u32>,
        defaults: &SceneDefaults,
        groups: &[Group],
    ) -> Result<Scene, StoreError>;

    async fn update_scene(
        &mut self,
        id: &str,
        name: &str,
        max_hops: Option<u32>,
        defaults: &SceneDefaults,
        groups: &[Group],
    ) -> Result<Scene, StoreError>;

    /// Counts a committed change to the scene's live graph.
    async fn bump_revision(&mut self, scene_id: &str) -> Result<(), StoreError>;

    async fn set_scene_enabled(&mut self, id: &str, enabled: bool) -> Result<Scene, StoreError>;

    async fn delete_scene(&mut self, id: &str) -> Result<u64, StoreError>;

    /// Who keeps the scene from outside (`Scene::managed_by`); `None`: nobody.
    async fn set_managed_by(
        &mut self,
        id: &str,
        managed_by: Option<&str>,
    ) -> Result<(), StoreError>;

    /// The scene `managed_by` keeps, if there's one.
    async fn managed_scene_id(&mut self, managed_by: &str) -> Result<Option<String>, StoreError>;

    /// Every scene, newest first (ids are ULIDs: within a second, too; the live
    /// list; no paging).
    async fn all_scenes(&mut self) -> Result<Vec<Scene>, StoreError>;

    /// One page of scenes, newest first, matching `filters.search` (every
    /// word in the name or the id, case aside): each with its node and edge
    /// counts and its stored check.
    async fn scene_page(&mut self, filters: &ListFilters) -> Result<Vec<ScenePageRow>, StoreError>;

    /// The scenes named (the ones there are): name, and what their stored
    /// check says a move would lose.
    #[cfg_attr(
        not(feature = "cluster"),
        allow(dead_code, reason = "the cluster page's placements")
    )]
    async fn scene_names(&mut self, ids: &[String]) -> Result<Vec<SceneNameRow>, StoreError>;

    /// How many scenes match `filters.search` (its offset and limit aside).
    async fn count_scenes(&mut self, filters: &ListFilters) -> Result<i64, StoreError>;

    async fn enabled_scene_ids(&mut self) -> Result<Vec<String>, StoreError>;

    /// Which nodes use which plugins: live ones, and nodes only in a draft.
    /// `plugin_ids`: only nodes of these plugins (none: every node).
    async fn plugin_usage(&mut self, plugin_ids: &[String]) -> Result<Vec<PluginUse>, StoreError>;

    /// Every live tunnel node (`modules/tunnel.rs`), in every scene.
    async fn tunnel_nodes(&mut self) -> Result<Vec<TunnelNodeRow>, StoreError>;
}

#[async_trait]
pub(crate) trait GraphOps: Send {
    async fn list_nodes(
        &mut self,
        store: Store,
        scene_id: &str,
    ) -> Result<Vec<NodeRow>, StoreError>;

    async fn get_node(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
    ) -> Result<NodeRow, StoreError>;

    async fn insert_node(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
        v: &NodeValues<'_>,
    ) -> Result<NodeRow, StoreError>;

    async fn update_node(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
        v: &NodeValues<'_>,
    ) -> Result<NodeRow, StoreError>;

    /// A node's layout (`ui`), tombstones included: `None` = no such node.
    async fn get_ui(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
    ) -> Result<Option<Option<String>>, StoreError>;

    /// Sets a node's layout (`ui`), tombstones included; no update time: layout
    /// isn't content. Returns whether the node is there.
    async fn set_ui(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
        ui: Option<&str>,
    ) -> Result<bool, StoreError>;

    /// As [`set_ui`], for an edge.
    async fn set_edge_ui(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
        ui: Option<&str>,
    ) -> Result<bool, StoreError>;

    /// Deletes the row (a draft's tombstone too: drafts mark removals with
    /// `draft::query::remove_node` instead).
    async fn delete_node(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
    ) -> Result<u64, StoreError>;

    async fn list_edges(
        &mut self,
        store: Store,
        scene_id: &str,
    ) -> Result<Vec<EdgeRow>, StoreError>;

    async fn get_edge(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
    ) -> Result<EdgeRow, StoreError>;

    async fn insert_edge(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
        v: &EdgeValues<'_>,
    ) -> Result<EdgeRow, StoreError>;

    async fn update_edge(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
        v: &EdgeValues<'_>,
    ) -> Result<EdgeRow, StoreError>;

    async fn delete_edge(
        &mut self,
        store: Store,
        scene_id: &str,
        id: &str,
    ) -> Result<u64, StoreError>;
}

#[async_trait]
pub(crate) trait UploadOps: Send {
    async fn list_uploads(
        &mut self,
        store: Store,
        node_id: &str,
    ) -> Result<Vec<NodeUpload>, StoreError>;

    async fn list_scene_uploads(
        &mut self,
        store: Store,
        scene_id: &str,
    ) -> Result<Vec<NodeUpload>, StoreError>;

    async fn get_upload(
        &mut self,
        store: Store,
        node_id: &str,
        name: &str,
    ) -> Result<NodeUpload, StoreError>;

    /// Adds or replaces the node's upload named `name`.
    async fn put_upload(
        &mut self,
        store: Store,
        node_id: &str,
        name: &str,
        sha256: &str,
        size: i64,
    ) -> Result<NodeUpload, StoreError>;

    async fn delete_upload(
        &mut self,
        store: Store,
        node_id: &str,
        name: &str,
    ) -> Result<u64, StoreError>;

    /// Every stored file some node still has, live or in a draft (tombstones
    /// included: a restore brings their files back): (name, sha256).
    async fn stored_files(&mut self) -> Result<Vec<(String, String)>, StoreError>;

    /// Makes `node_id`'s uploads in `store` exactly `uploads`.
    async fn replace_uploads(
        &mut self,
        store: Store,
        node_id: &str,
        uploads: &[NodeUpload],
    ) -> Result<(), StoreError>;

    /// Every upload of the scene's draft nodes, tombstones included.
    async fn draft_uploads(&mut self, scene_id: &str) -> Result<Vec<NodeUpload>, StoreError>;
}

#[async_trait]
pub(crate) trait DraftOps: Send {
    /// Clears the mark. Returns whether there was one.
    async fn clear_submit(&mut self, scene_id: &str) -> Result<u64, StoreError>;

    async fn mark_waiting(&mut self, scene_id: &str, id: &str) -> Result<(), StoreError>;

    /// The problems of the wait `id`, if it's still the draft's.
    async fn set_wait_problems(
        &mut self,
        scene_id: &str,
        id: &str,
        problems: &str,
    ) -> Result<(), StoreError>;

    /// Ends the wait `id` as `FAILED`, if it's still the draft's.
    async fn mark_failed(
        &mut self,
        scene_id: &str,
        id: &str,
        problems: &str,
        message: Option<&str>,
    ) -> Result<(), StoreError>;

    /// Every `WAITING` mark becomes `FAILED` (at start-up).
    async fn fail_all_waiting(&mut self, message: &str) -> Result<u64, StoreError>;

    async fn get_draft(&mut self, scene_id: &str) -> Result<Option<DraftRow>, StoreError>;

    /// A draft of `scene`'s settings as they are now.
    async fn insert_draft(
        &mut self,
        scene: &Scene,
        base_hash: &str,
    ) -> Result<DraftRow, StoreError>;

    /// Marks the draft as changed now (a submit's mark no longer applies).
    async fn draft_touched(&mut self, scene_id: &str) -> Result<(), StoreError>;

    async fn set_draft_settings(
        &mut self,
        scene_id: &str,
        name: &str,
        max_hops: Option<u32>,
        defaults: &SceneDefaults,
        groups: &[Group],
    ) -> Result<(), StoreError>;

    /// The settings' base and conflict (a rebase or a resolution).
    async fn set_draft_settings_meta(
        &mut self,
        scene_id: &str,
        base_hash: &str,
        conflict: Option<&str>,
    ) -> Result<(), StoreError>;

    async fn set_draft_base_revision(
        &mut self,
        scene_id: &str,
        revision: i64,
    ) -> Result<(), StoreError>;

    /// Deletes the draft (its rows and uploads go by cascade).
    async fn delete_draft(&mut self, scene_id: &str) -> Result<u64, StoreError>;

    async fn draft_nodes(&mut self, scene_id: &str) -> Result<Vec<(NodeRow, RowMeta)>, StoreError>;

    async fn draft_edges(&mut self, scene_id: &str) -> Result<Vec<(EdgeRow, RowMeta)>, StoreError>;

    /// A node's or edge's own columns, tombstone or not.
    async fn row_meta(
        &mut self,
        kind: RowKind,
        scene_id: &str,
        id: &str,
    ) -> Result<Option<RowMeta>, StoreError>;

    async fn set_row_meta(
        &mut self,
        kind: RowKind,
        id: &str,
        meta: &RowMeta,
    ) -> Result<(), StoreError>;

    /// Deletes a node's or edge's row (a node's edges and uploads go with it).
    async fn delete_draft_row(&mut self, kind: RowKind, id: &str) -> Result<(), StoreError>;

    /// Writes a live node's content into the draft (a new row, or over the
    /// draft's row with the same id), with its own columns.
    async fn put_draft_node(&mut self, row: &NodeRow, meta: &RowMeta) -> Result<(), StoreError>;

    /// As [`put_node`], for an edge.
    async fn put_draft_edge(&mut self, row: &EdgeRow, meta: &RowMeta) -> Result<(), StoreError>;
}

#[async_trait]
pub(crate) trait HistoryOps: Send {
    /// The draft's state now, as a snapshot (equal snapshots = equal states).
    async fn history_snapshot(&mut self, scene_id: &str) -> Result<String, StoreError>;

    /// The current state's seq.
    async fn history_at(&mut self, scene_id: &str) -> Result<i64, StoreError>;

    /// Makes `seq` the current state.
    async fn history_set_at(&mut self, scene_id: &str, seq: i64) -> Result<(), StoreError>;

    /// A state: its snapshot, undo group and label.
    async fn history_state(
        &mut self,
        scene_id: &str,
        seq: i64,
    ) -> Result<Option<(String, Option<String>, String)>, StoreError>;

    /// Drops the states after `at` (undone ones).
    async fn history_drop_after(&mut self, scene_id: &str, at: i64) -> Result<(), StoreError>;

    /// Drops one state.
    async fn history_delete(&mut self, scene_id: &str, seq: i64) -> Result<(), StoreError>;

    /// Stores a state (and keeps the uploads it names from garbage collection).
    async fn history_insert(
        &mut self,
        scene_id: &str,
        seq: i64,
        label: &str,
        group: Option<&str>,
        snapshot: &str,
    ) -> Result<(), StoreError>;

    /// Drops the oldest states beyond `max_steps` and `max_bytes` of snapshots
    /// (never the current one, `at`).
    async fn history_trim(
        &mut self,
        scene_id: &str,
        at: i64,
        max_steps: i64,
        max_bytes: i64,
    ) -> Result<(), StoreError>;

    /// Whether there's a state before `at`.
    async fn history_has_before(&mut self, scene_id: &str, at: i64) -> Result<bool, StoreError>;

    /// A state's label.
    async fn history_label(
        &mut self,
        scene_id: &str,
        seq: i64,
    ) -> Result<Option<String>, StoreError>;

    /// The state just before (`back`) or after `at`: its seq and snapshot.
    async fn history_next(
        &mut self,
        scene_id: &str,
        at: i64,
        back: bool,
    ) -> Result<Option<(i64, String)>, StoreError>;

    /// After an undo or redo: `seq` is the current state, the draft changed now,
    /// and a submit's mark no longer applies.
    async fn history_moved(&mut self, scene_id: &str, seq: i64) -> Result<(), StoreError>;

    /// Puts a snapshot's rows in place of the draft's (layout shared with live
    /// moves back there too).
    async fn history_restore(&mut self, scene_id: &str, snapshot: &str) -> Result<(), StoreError>;
}

#[async_trait]
pub(crate) trait NotesOps: Send {
    /// A node's uploads: name and content hash.
    async fn upload_hashes(
        &mut self,
        store: Store,
        node_id: &str,
    ) -> Result<Vec<(String, String)>, StoreError>;

    /// Drops the notes kept for these settings.
    async fn clear_run_notes(&mut self, node_id: &str, key: &str) -> Result<(), StoreError>;

    /// A run's warnings for these settings (clears an earlier refusal).
    async fn put_run_warnings(
        &mut self,
        node_id: &str,
        key: &str,
        warnings: &[String],
    ) -> Result<(), StoreError>;

    /// What a run refused about these settings (clears earlier warnings).
    async fn put_run_refusal(
        &mut self,
        node_id: &str,
        key: &str,
        errors: &[String],
    ) -> Result<(), StoreError>;

    /// Keeps the node's `runs` most recent runs' notes.
    async fn keep_recent_runs(&mut self, node_id: &str, runs: i64) -> Result<(), StoreError>;

    /// The notes of the run behind these settings.
    async fn run_notes(&mut self, node_id: &str, key: &str)
    -> Result<Option<RunNotes>, StoreError>;

    /// Drops the notes of nodes that are in neither the live graph nor a draft.
    async fn forget_run_notes(&mut self) -> Result<(), StoreError>;
}

/// A probe uploaded through the API (a row of `probes`, without its content).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProbeRow {
    pub name: String,
    /// Run only on this OS / architecture.
    pub os: Option<String>,
    pub arch: Option<String>,
    pub sha256: String,
    pub size: i64,
    pub create_time: chrono::DateTime<chrono::Local>,
    pub update_time: chrono::DateTime<chrono::Local>,
}

/// A probe to store.
pub(crate) struct NewProbe<'a> {
    pub name: &'a str,
    pub os: Option<&'a str>,
    pub arch: Option<&'a str>,
    pub content: &'a [u8],
    pub sha256: &'a str,
}

/// A scene on a page of the list.
#[derive(Debug, Clone)]
pub(crate) struct ScenePageRow {
    pub scene: Scene,
    pub nodes: i64,
    pub edges: i64,
    /// Its check as last stored (`None`: not checked yet).
    pub check: Option<StoredCheck>,
}

/// A scene's check as stored: what lists show of it.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct StoredCheck {
    pub problems: Vec<String>,
    pub warnings: Vec<String>,
}

/// A scene's name, and its stored check's mobility.
#[derive(Debug, Clone)]
#[cfg_attr(
    not(feature = "cluster"),
    allow(dead_code, reason = "the cluster page's placements")
)]
pub(crate) struct SceneNameRow {
    pub id: String,
    pub name: String,
    /// JSON (`scene::mobility::SceneMobility`); none outside cluster mode.
    pub mobility: Option<String>,
    /// The scene's `defaults` (JSON).
    pub defaults: String,
}

/// A scene's check to store.
#[derive(Debug, Clone)]
pub(crate) struct CheckRow {
    pub scene_id: String,
    /// The scene's revision and enabled state as checked.
    pub revision: i64,
    pub enabled: bool,
    pub problems: Vec<String>,
    pub warnings: Vec<String>,
    /// `2 problems: <the first>`; none without problems.
    pub summary: Option<String>,
    /// What a move would lose, as JSON (`scene::mobility::SceneMobility`);
    /// none outside cluster mode.
    pub mobility: Option<String>,
}

/// What the director reports of a scene it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StateRow {
    pub scene_id: String,
    /// `""` on a single server.
    pub instance_id: String,
    /// `RUNNING`, `WAITING` or `FAILED`.
    pub state: String,
    /// `danger` / `warn`: why it needs attention (none: it doesn't).
    pub level: Option<String>,
    pub reason: Option<String>,
}

/// Something about a scene that needs a look.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AttentionRow {
    pub scene_id: String,
    pub scene_name: String,
    /// `danger` or `warn`.
    pub level: String,
    pub reason: String,
    /// The instance the state comes from (cluster mode).
    pub instance_id: Option<String>,
}

/// Scenes by state: running, waiting, failed as their instances last
/// reported them; the rest enabled but not running, or disabled.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct StateCounts {
    pub total: i64,
    pub running: i64,
    pub waiting: i64,
    pub failed: i64,
    pub not_running: i64,
    pub disabled: i64,
}

/// Which instances' states count: every one (a single server), or the live
/// ones (cluster mode; a dead instance's scenes count as not running).
pub(crate) type Alive = Option<Vec<String>>;

/// `s` as a `LIKE` pattern matching what starts with it (`!` escapes).
pub(crate) fn like_prefix(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 1);
    for c in s.chars() {
        if matches!(c, '%' | '_' | '!') {
            out.push('!');
        }
        out.push(c);
    }
    out.push('%');
    out
}

/// Stored checks, the keys checks compare scenes by, and the director's
/// scene states: written as things change, read by the lists and the
/// overview, so nothing checks a scene to show it.
#[async_trait]
pub(crate) trait CheckOps: Send {
    /// Scenes without a stored check, or checked at another revision or
    /// enabled state.
    async fn stale_checks(&mut self) -> Result<Vec<String>, StoreError>;

    async fn all_scene_ids(&mut self) -> Result<Vec<String>, StoreError>;

    async fn check_keys(&mut self, scene_id: &str) -> Result<Vec<String>, StoreError>;

    /// Replaces the scene's keys (none if the scene is gone).
    async fn set_check_keys(&mut self, scene_id: &str, keys: &[String]) -> Result<(), StoreError>;

    /// The scenes but `except` holding a key in `exact`, or one starting
    /// with an entry of `prefixes` (enabled ones only, if asked).
    async fn scenes_with_keys(
        &mut self,
        except: &str,
        exact: &[String],
        prefixes: &[String],
        enabled_only: bool,
    ) -> Result<Vec<String>, StoreError>;

    /// Stores a check (nothing if the scene is gone).
    /// Marks the scenes' stored checks out of date (something they
    /// depend on changed); they're kept until checked again.
    async fn mark_checks_stale(&mut self, scene_ids: &[String]) -> Result<(), StoreError>;
    async fn put_check(&mut self, row: &CheckRow) -> Result<(), StoreError>;

    /// Writes the scene's state (nothing if the scene is gone) unless
    /// another instance's row is there and that instance is in `alive`
    /// (`None`: written whoever's it is). Whether it was written.
    async fn put_state(&mut self, row: &StateRow, alive: Alive) -> Result<bool, StoreError>;

    /// Removes the scene's state if `instance_id` wrote it.
    async fn delete_state(&mut self, scene_id: &str, instance_id: &str) -> Result<(), StoreError>;

    /// The states `instance_id` wrote (`""` on a single server).
    async fn states_of(&mut self, instance_id: &str) -> Result<Vec<StateRow>, StoreError>;

    /// Removes the instance's states (`None`: every one).
    async fn clear_states(&mut self, instance_id: Option<&str>) -> Result<(), StoreError>;

    async fn state_counts(&mut self, alive: Alive) -> Result<StateCounts, StoreError>;

    /// A page of what needs attention, errors first, then by scene name,
    /// matching `q.search` (scene name, reason, `error` / `warning`), and
    /// how many match: stored problems (errors of enabled scenes, warnings
    /// of disabled ones), reported states, states of instances not alive,
    /// enabled scenes nothing runs.
    async fn attention_page(
        &mut self,
        q: &PageQuery,
        alive: Alive,
    ) -> Result<(Vec<AttentionRow>, i64), StoreError>;
}

/// Probes uploaded through the API.
#[async_trait]
pub(crate) trait ProbeOps: Send {
    async fn list_probes(&mut self) -> Result<Vec<ProbeRow>, StoreError>;

    /// A probe and its content (`NotFound` if there's none by that name).
    async fn get_probe(&mut self, name: &str) -> Result<(ProbeRow, Vec<u8>), StoreError>;

    /// Adds a probe, or replaces the one of that name.
    async fn put_probe(&mut self, p: &NewProbe<'_>) -> Result<ProbeRow, StoreError>;

    async fn delete_probe(&mut self, name: &str) -> Result<u64, StoreError>;
}

#[async_trait]
pub(crate) trait PluginOps: Send {
    async fn get_plugin(&mut self, id: &str) -> Result<Plugin, StoreError>;

    async fn list_plugins(&mut self) -> Result<Vec<Plugin>, StoreError>;

    /// One page of plugins by id, matching `query.search` (each word in the
    /// id, the name or the type).
    async fn plugin_page(&mut self, query: &PageQuery) -> Result<Vec<Plugin>, StoreError>;

    /// How many plugins match `query.search`.
    async fn count_plugins(&mut self, query: &PageQuery) -> Result<i64, StoreError>;

    async fn insert_plugin(&mut self, p: &NewPlugin) -> Result<Plugin, StoreError>;

    /// Replaces the package-derived columns of an existing plugin. `type` never
    /// changes on upgrade; `install_path` follows the version (`<dir>/<id>/<version>`).
    async fn update_plugin_package(&mut self, p: &NewPlugin) -> Result<Plugin, StoreError>;

    async fn delete_plugin(&mut self, id: &str) -> Result<u64, StoreError>;

    /// `(node id, node config JSON)` of every scene node that uses the plugin.
    async fn nodes_using(&mut self, plugin_id: &str) -> Result<Vec<(String, String)>, StoreError>;

    /// After an upgrade (which re-validated them): the nodes using the plugin are
    /// now configured for the new version.
    async fn set_nodes_plugin_version(
        &mut self,
        plugin_id: &str,
        version: &str,
    ) -> Result<(), StoreError>;

    /// A node's config, rewritten by an upgrade (its configurator's results).
    async fn set_node_config(&mut self, node_id: &str, config: &str) -> Result<(), StoreError>;

    /// Ids of enabled scenes with at least one node using the plugin.
    async fn enabled_scenes_using(&mut self, plugin_id: &str) -> Result<Vec<String>, StoreError>;
}
