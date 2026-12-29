//! A plugin's own node state, wherever its settings put it (feature
//! `node-state`): what the stateful plugins share.
//!
//! - `local`: the plugin's own file in the node folder (not here: each
//!   plugin keeps its own; a move to another instance starts it over);
//! - `server`: kept by the hub (capability `STATE`, the SDK's
//!   [`State`]), in the server's state store;
//! - `database`: in a PostgreSQL or MySQL / MariaDB database the node's
//!   settings name (`state.database`: the connection, a schema (MySQL: a
//!   database), made when missing unless `create_schema` is off), in tables
//!   of the node's own (this module's parent), fenced by the node's
//!   ownership epoch (the SDK's [`Fence`]: `InitializeResponse.fence`), so a
//!   previous owner's late writes are refused.
//!
//! [`NodeStore`] answers `server` and `database` alike (async); [`block`]
//! runs it from a plugin's synchronous code (a multi-threaded runtime).

#![cfg_attr(
    not(any(feature = "node-state-postgres", feature = "node-state-mysql")),
    allow(
        unreachable_code,
        unused_variables,
        dead_code,
        reason = "a build without database back-ends"
    )
)]

use super::{Commit, Committed, Page, Rules, Tables};
use crate::configurator::Problem;
#[cfg(any(feature = "node-state-postgres", feature = "node-state-mysql"))]
use crate::sql::bounded;
use crate::sql::{ConnectionConfig, Credentials, SqlError};
use flwrs_plugin::plugin::core::InitializeRequest;
use flwrs_plugin::plugin::fence::Fence;
use flwrs_plugin::plugin::state::{Change, State, StateError};
use flwrs_plugin::plugin::trace;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as Json, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use tokio::sync::OnceCell;

/// The environment variable the database's password comes in (the
/// `state_password` secret).
pub const PASSWORD_ENV: &str = "STATE_PASSWORD";

/// Where a node's state lives (`state.backend`).
#[derive(Deserialize, Serialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
    /// A file in the node's folder: fast, but a move to another instance
    /// starts it over.
    #[default]
    Local,
    /// Kept by the hub, in the server's state store.
    Server,
    /// A database the node's settings name (`state.database`).
    Database,
}

impl Backend {
    /// The manifest's `state.values` for these names.
    pub fn manifest_values() -> Json {
        json!({"local": "local", "server": "server", "database": "durable"})
    }
}

fn yes() -> bool {
    true
}

/// `state.database`: where a `database` backend keeps the node's tables.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DatabaseConfig {
    /// A PostgreSQL or MySQL / MariaDB server (the SQL plugins' form; the
    /// password is the `state_password` secret).
    pub connection: ConnectionConfig,
    /// The schema (MySQL: the database) holding the node's tables.
    pub schema: String,
    /// Make the schema when it's missing (else: a pre-flight problem).
    #[serde(default = "yes")]
    pub create_schema: bool,
    /// The tables' name prefix; default `n_` + a hash of the node id. Set it
    /// for nodes whose ids aren't unique (remote nodes sharing a remote id).
    #[serde(default)]
    pub name: Option<String>,
}

impl DatabaseConfig {
    /// Every problem with the settings (at `state.database`).
    pub fn check(&self) -> Vec<String> {
        self.check_at("state.database")
    }

    /// Every problem with the settings, at the launch args' `at`.
    pub fn check_at(&self, at: &str) -> Vec<String> {
        let mut problems: Vec<String> = self
            .connection
            .check()
            .into_iter()
            .map(|p| format!("{at}.{p}"))
            .collect();
        if !self.connection.is_server() {
            problems.push(format!("{at}.connection: a postgres or mysql server"));
        }
        if let Err(e) = super::check_schema(&self.schema) {
            problems.push(format!("{at}.{e}"));
        }
        if let Some(name) = &self.name
            && let Err(e) = Tables::new(None, name)
        {
            problems.push(format!("{at}.name: {e}"));
        }
        problems
    }

    /// The node's tables: `name`, or a hash of `node_id`.
    pub fn tables(&self, node_id: &str) -> Result<Tables, String> {
        let prefix = match &self.name {
            Some(name) => name.clone(),
            None => Tables::node_prefix(node_id),
        };
        Tables::new(Some(&self.schema), &prefix)
    }
}

/// The database's TLS files (uploads), as flags; the password comes in
/// [`PASSWORD_ENV`].
#[derive(clap::Args, Debug, Clone, Default)]
pub struct StateArgs {
    /// Uploaded PEM file: the CA(s) of the state database's certificate
    #[arg(long)]
    pub state_tls_ca: Option<PathBuf>,
    /// Uploaded PEM file: a client certificate for the state database
    #[arg(long)]
    pub state_tls_cert: Option<PathBuf>,
    /// Uploaded PEM file: the client certificate's key
    #[arg(long)]
    pub state_tls_key: Option<PathBuf>,
}

impl StateArgs {
    /// The password (from the environment) and the TLS files.
    pub fn credentials(&self) -> Result<Credentials, Vec<String>> {
        credentials(
            self.state_tls_ca.as_deref(),
            self.state_tls_cert.as_deref(),
            self.state_tls_key.as_deref(),
        )
    }
}

/// The password from [`PASSWORD_ENV`] and the files named (read here).
pub fn credentials(
    ca: Option<&Path>,
    cert: Option<&Path>,
    key: Option<&Path>,
) -> Result<Credentials, Vec<String>> {
    let mut credentials = Credentials::read(ca, cert, key).map_err(|ps| {
        ps.into_iter()
            .map(|p| format!("state_{p}"))
            .collect::<Vec<_>>()
    })?;
    credentials.password = std::env::var(PASSWORD_ENV).ok().filter(|p| !p.is_empty());
    Ok(credentials)
}

/// A state call that failed.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeError {
    pub message: String,
    /// Worth trying again (a redelivery): the store didn't answer, or the
    /// node's ownership moved on.
    pub retryable: bool,
}

impl std::fmt::Display for NodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl From<SqlError> for NodeError {
    fn from(e: SqlError) -> Self {
        NodeError {
            message: format!("state database: {}", e.message),
            retryable: e.retryable,
        }
    }
}

impl From<StateError> for NodeError {
    fn from(e: StateError) -> Self {
        NodeError {
            retryable: e.retryable() || matches!(e, StateError::Fenced(_)),
            message: e.to_string(),
        }
    }
}

fn fenced(ours: i64, theirs: i64) -> NodeError {
    NodeError {
        message: format!(
            "the node's state is owned at epoch {theirs} now (this connection's is {ours})"
        ),
        retryable: true,
    }
}

/// A node's state in the hub or in its database. Cheap to clone: clones
/// share it.
#[derive(Clone)]
pub struct NodeStore {
    inner: Inner,
}

#[derive(Clone)]
enum Inner {
    Server(State),
    Database(Arc<Db>),
}

struct Db {
    conn: DbConn,
    tables: Tables,
    create_schema: bool,
    node_id: String,
    fence: Fence,
    ensured: OnceCell<()>,
    /// The epoch the fence was raised to (0: none yet).
    claimed: AtomicI64,
}

enum DbConn {
    #[cfg(feature = "node-state-postgres")]
    Postgres(crate::sql::postgres::Postgres),
    #[cfg(feature = "node-state-mysql")]
    Mysql(crate::sql::mysql::Mysql),
    /// A build without database back-ends has no connections.
    #[cfg(not(any(feature = "node-state-postgres", feature = "node-state-mysql")))]
    #[allow(dead_code, reason = "never made")]
    None(std::convert::Infallible),
}

/// A database client error as the SQL plugins class it.
#[cfg(feature = "node-state-postgres")]
fn pg(e: tokio_postgres::Error) -> NodeError {
    crate::sql::postgres::error(&e).into()
}

#[cfg(feature = "node-state-mysql")]
fn my(e: mysql_async::Error) -> NodeError {
    crate::sql::mysql::error(&e).into()
}

impl NodeStore {
    /// State kept by the hub: `outbox_window` / `outbox_ttl_ms` as
    /// [`State::new`] takes them. Its requests don't wait for a connection
    /// ([`State::no_wait`]: callers [`block`] the runner's task, which would
    /// reconnect): one cut off fails, retryable.
    pub fn server(outbox_window: u64, outbox_ttl_ms: u64) -> Self {
        NodeStore {
            inner: Inner::Server(State::new(outbox_window, outbox_ttl_ms).no_wait()),
        }
    }

    /// State in the database `config` names, for node `node_id` (the
    /// plugin's `--id`). Connects on first use.
    pub fn database(
        config: &DatabaseConfig,
        credentials: &Credentials,
        node_id: &str,
    ) -> Result<Self, String> {
        let tables = config.tables(node_id)?;
        let conn = match &config.connection {
            #[cfg(feature = "node-state-postgres")]
            ConnectionConfig::Postgres(pg) => DbConn::Postgres(
                crate::sql::postgres::Postgres::new(pg, credentials).map_err(|e| e.message)?,
            ),
            #[cfg(feature = "node-state-mysql")]
            ConnectionConfig::Mysql(my) => DbConn::Mysql(
                crate::sql::mysql::Mysql::new(my, credentials).map_err(|e| e.message)?,
            ),
            other => {
                let _ = credentials;
                return Err(format!(
                    "state.database.connection: this build keeps no state in {}",
                    other.type_name()
                ));
            }
        };
        Ok(NodeStore {
            inner: Inner::Database(Arc::new(Db {
                conn,
                tables,
                create_schema: config.create_schema,
                node_id: node_id.to_string(),
                fence: Fence::new(),
                ensured: OnceCell::new(),
                claimed: AtomicI64::new(0),
            })),
        })
    }

    /// `request` with what this store needs of the hub: the state (`STATE`)
    /// or the ownership epoch.
    pub fn attach(&self, request: InitializeRequest) -> InitializeRequest {
        match &self.inner {
            Inner::Server(state) => request.with_state(state.clone()),
            Inner::Database(db) => request.with_fence(db.fence.clone()),
        }
    }

    /// Whether it keeps a partitioned scene's slots apart (the server's
    /// store does; see [`in_slot`](Self::in_slot)).
    pub fn keeps_slots(&self) -> bool {
        matches!(self.inner, Inner::Server(_))
    }

    /// The same store, its requests about `slot` (a partitioned scene's
    /// slot an event came in, `SLOTS`): fenced by that slot's fence on the
    /// server. A database keeps no slots (a partitioned scene's nodes keep
    /// their state on the server): itself.
    pub fn in_slot(&self, slot: u32) -> NodeStore {
        match &self.inner {
            Inner::Server(state) => NodeStore {
                inner: Inner::Server(state.in_slot(slot)),
            },
            Inner::Database(_) => self.clone(),
        }
    }

    pub fn describe(&self) -> String {
        match &self.inner {
            Inner::Server(_) => "the server's state store".into(),
            Inner::Database(db) => format!(
                "tables {}_* in {}",
                db.tables.prefix,
                db.tables.schema.as_deref().unwrap_or("")
            ),
        }
    }

    /// The committed, unexpired values of `keys` (absent ones left out).
    pub async fn get(
        &self,
        keys: &[String],
        now: i64,
    ) -> Result<Vec<(String, Vec<u8>)>, NodeError> {
        match &self.inner {
            Inner::Server(state) => Ok(state.get(keys.iter().cloned()).await?),
            Inner::Database(db) => trace::client("state get").run(db.get(keys, now)).await,
        }
    }

    /// Committed, unexpired entries with `from <= key < to` (`to` empty: no
    /// bound), in byte order, at most `limit`.
    pub async fn scan(
        &self,
        from: &str,
        to: &str,
        limit: u32,
        now: i64,
    ) -> Result<Page, NodeError> {
        match &self.inner {
            Inner::Server(state) => {
                let page = state.scan(from, to, limit).await?;
                Ok((page.entries, page.more))
            }
            Inner::Database(db) => {
                trace::client("state scan")
                    .run(db.scan(from, to, limit, now))
                    .await
            }
        }
    }

    /// What a commit recorded under outbox id `id`, if it's kept (and, in a
    /// database, written at or after `oldest`).
    pub async fn outbox(&self, id: &str, oldest: i64) -> Result<Option<Vec<u8>>, NodeError> {
        match &self.inner {
            Inner::Server(state) => Ok(state.outbox(id).await?),
            Inner::Database(db) => {
                trace::client("state outbox")
                    .run(db.outbox(id, oldest))
                    .await
            }
        }
    }

    /// Applies `commit` at once, or nothing. The server applies its own
    /// limits (`rules` only count in a database).
    pub async fn commit(
        &self,
        commit: &Commit,
        rules: &Rules,
        now: i64,
    ) -> Result<Committed, NodeError> {
        match &self.inner {
            Inner::Server(state) => {
                let changes = commit.changes.iter().map(|(key, change)| {
                    let change = match change {
                        Some((value, expire)) => Change::Put {
                            value: value.clone(),
                            ttl_ms: expire.map_or(0, |t| (t - now).max(1) as u64),
                        },
                        None => Change::Delete,
                    };
                    (key.clone(), change)
                });
                let outbox = commit
                    .outbox
                    .as_ref()
                    .map(|(i, d)| (i.as_str(), d.as_slice()));
                match state.commit(changes, outbox).await {
                    Ok(usage) => Ok(Committed::Applied(super::Usage {
                        keys: usage.keys,
                        bytes: usage.bytes,
                    })),
                    Err(StateError::AlreadyApplied(data)) => Ok(Committed::AlreadyApplied(data)),
                    Err(e) => Err(e.into()),
                }
            }
            Inner::Database(db) => {
                trace::client("state commit")
                    .run(db.commit(commit, rules, now))
                    .await
            }
        }
    }
}

impl Db {
    /// The node's tables, made on first use.
    async fn ensure(&self) -> Result<(), NodeError> {
        self.ensured
            .get_or_try_init(|| async {
                let (t, create) = (&self.tables, self.create_schema);
                match &self.conn {
                    #[cfg(feature = "node-state-postgres")]
                    DbConn::Postgres(p) => {
                        bounded!(p, 20, |c| async {
                            super::postgres::ensure(&mut c, t, create, "", &self.node_id)
                                .await
                                .map_err(pg)
                        })
                    }
                    #[cfg(feature = "node-state-mysql")]
                    DbConn::Mysql(m) => {
                        bounded!(m, 20, |c| async {
                            super::mysql::ensure(&mut c, t, create, "", &self.node_id)
                                .await
                                .map_err(my)
                        })
                    }
                    #[cfg(not(any(
                        feature = "node-state-postgres",
                        feature = "node-state-mysql"
                    )))]
                    DbConn::None(never) => match *never {},
                }
            })
            .await
            .map(|_| ())
    }

    async fn get(&self, keys: &[String], now: i64) -> Result<Vec<(String, Vec<u8>)>, NodeError> {
        self.ensure().await?;
        let t = &self.tables;
        match &self.conn {
            #[cfg(feature = "node-state-postgres")]
            DbConn::Postgres(p) => {
                bounded!(p, 1, |c| async {
                    super::postgres::get(&c, t, keys, now).await.map_err(pg)
                })
            }
            #[cfg(feature = "node-state-mysql")]
            DbConn::Mysql(m) => {
                bounded!(m, 1, |c| async {
                    super::mysql::get(&mut c, t, keys, now).await.map_err(my)
                })
            }
            #[cfg(not(any(feature = "node-state-postgres", feature = "node-state-mysql")))]
            DbConn::None(never) => match *never {},
        }
    }

    async fn scan(&self, from: &str, to: &str, limit: u32, now: i64) -> Result<Page, NodeError> {
        self.ensure().await?;
        let t = &self.tables;
        match &self.conn {
            #[cfg(feature = "node-state-postgres")]
            DbConn::Postgres(p) => {
                bounded!(p, 1, |c| async {
                    super::postgres::scan(&c, t, from, to, limit, now)
                        .await
                        .map_err(pg)
                })
            }
            #[cfg(feature = "node-state-mysql")]
            DbConn::Mysql(m) => {
                bounded!(m, 1, |c| async {
                    super::mysql::scan(&mut c, t, from, to, limit, now)
                        .await
                        .map_err(my)
                })
            }
            #[cfg(not(any(feature = "node-state-postgres", feature = "node-state-mysql")))]
            DbConn::None(never) => match *never {},
        }
    }

    async fn outbox(&self, id: &str, oldest: i64) -> Result<Option<Vec<u8>>, NodeError> {
        self.ensure().await?;
        let t = &self.tables;
        match &self.conn {
            #[cfg(feature = "node-state-postgres")]
            DbConn::Postgres(p) => {
                bounded!(p, 1, |c| async {
                    super::postgres::outbox(&c, t, id, oldest).await.map_err(pg)
                })
            }
            #[cfg(feature = "node-state-mysql")]
            DbConn::Mysql(m) => {
                bounded!(m, 1, |c| async {
                    super::mysql::outbox(&mut c, t, id, oldest)
                        .await
                        .map_err(my)
                })
            }
            #[cfg(not(any(feature = "node-state-postgres", feature = "node-state-mysql")))]
            DbConn::None(never) => match *never {},
        }
    }

    /// The fence for this connection's epoch, raised first if it isn't yet
    /// (`None`: no fencing, a single server).
    async fn fence(&self) -> Result<Option<i64>, NodeError> {
        let epoch = self.fence.current().unwrap_or(0).min(i64::MAX as u64) as i64;
        if epoch == 0 {
            return Ok(None);
        }
        if self.claimed.load(Ordering::Acquire) != epoch {
            let t = &self.tables;
            let standing = match &self.conn {
                #[cfg(feature = "node-state-postgres")]
                DbConn::Postgres(p) => bounded!(p, 2, |c| async {
                    super::postgres::claim(&c, t, epoch).await.map_err(pg)
                })?,
                #[cfg(feature = "node-state-mysql")]
                DbConn::Mysql(m) => bounded!(m, 2, |c| async {
                    super::mysql::claim(&mut c, t, epoch).await.map_err(my)
                })?,
                #[cfg(not(any(feature = "node-state-postgres", feature = "node-state-mysql")))]
                DbConn::None(never) => match *never {},
            };
            if standing != epoch {
                return Err(fenced(epoch, standing));
            }
            self.claimed.store(epoch, Ordering::Release);
        }
        Ok(Some(epoch))
    }

    async fn commit(
        &self,
        commit: &Commit,
        rules: &Rules,
        now: i64,
    ) -> Result<Committed, NodeError> {
        self.ensure().await?;
        let epoch = self.fence().await?;
        let fence = epoch.map(super::Fence::Node);
        let t = &self.tables;
        let committed = match &self.conn {
            #[cfg(feature = "node-state-postgres")]
            DbConn::Postgres(p) => bounded!(p, 20, |c| async {
                super::postgres::commit(&mut c, t, fence, commit, rules, now)
                    .await
                    .map_err(pg)
            })?,
            #[cfg(feature = "node-state-mysql")]
            DbConn::Mysql(m) => bounded!(m, 20, |c| async {
                super::mysql::commit(&mut c, t, fence, commit, rules, now)
                    .await
                    .map_err(my)
            })?,
            #[cfg(not(any(feature = "node-state-postgres", feature = "node-state-mysql")))]
            DbConn::None(never) => match *never {},
        };
        match committed {
            Committed::Fenced { theirs } => Err(fenced(epoch.unwrap_or(0), theirs)),
            other => Ok(other),
        }
    }
}

/// The pre-flight check of a `database` backend: the server answers, and
/// the schema is there when the node may not make it.
pub async fn preflight(config: &DatabaseConfig, credentials: &Credentials) -> Vec<Problem> {
    let problems = config.check();
    if !problems.is_empty() {
        return problems.into_iter().map(Problem::permanent).collect();
    }
    let missing = || {
        Problem::permanent(format!(
            "state.database.schema: {:?} doesn't exist, and create_schema is off",
            config.schema
        ))
    };
    let unreachable = |e: NodeError| {
        let message = format!(
            "state database: {}",
            e.message.trim_start_matches("state database: ")
        );
        if e.retryable {
            Problem::retryable(message)
        } else {
            Problem::permanent(message)
        }
    };
    match &config.connection {
        #[cfg(feature = "node-state-postgres")]
        ConnectionConfig::Postgres(pgc) => {
            let found = async {
                let p = crate::sql::postgres::Postgres::new(pgc, credentials)?;
                let c = p.client().await?;
                super::postgres::schema_exists(&c, &config.schema)
                    .await
                    .map_err(pg)
            }
            .await;
            match found {
                Ok(true) => vec![],
                Ok(false) if config.create_schema => vec![],
                Ok(false) => vec![missing()],
                Err(e) => vec![unreachable(e)],
            }
        }
        #[cfg(feature = "node-state-mysql")]
        ConnectionConfig::Mysql(myc) => {
            let found = async {
                let m = crate::sql::mysql::Mysql::new(myc, credentials)?;
                let mut c = m.conn().await?;
                super::mysql::schema_exists(&mut c, &config.schema)
                    .await
                    .map_err(my)
            }
            .await;
            match found {
                Ok(true) => vec![],
                Ok(false) if config.create_schema => vec![],
                Ok(false) => vec![missing()],
                Err(e) => vec![unreachable(e)],
            }
        }
        other => vec![Problem::permanent(format!(
            "state.database.connection: this build keeps no state in {}",
            other.type_name()
        ))],
    }
}

/// A configurator's pre-flight check of a node's state, from its launch
/// args (`state.backend`, `state.database`, the `state_tls_*` uploads, in
/// the configurator's `config/` folder; the password from the environment):
/// problems only for a `database` backend.
pub fn preflight_args(launch_args: &Json) -> Vec<Problem> {
    let state = launch_args.get("state").cloned().unwrap_or(Json::Null);
    let backend = state
        .get("backend")
        .cloned()
        .map(serde_json::from_value::<Backend>)
        .transpose();
    match backend {
        Ok(Some(Backend::Database)) => {}
        Ok(_) => return vec![],
        Err(e) => return vec![Problem::permanent(format!("state.backend: {e}"))],
    }
    let config: DatabaseConfig = match state.get("database").cloned() {
        None => {
            return vec![Problem::permanent(
                "state.database: the database (backend database)",
            )];
        }
        Some(v) => match serde_json::from_value(v) {
            Ok(c) => c,
            Err(e) => return vec![Problem::permanent(format!("state.database: {e}"))],
        },
    };
    let file = |key: &str| {
        launch_args
            .get(key)
            .and_then(Json::as_str)
            .map(|name| Path::new("config").join(name))
    };
    let credentials = match credentials(
        file("state_tls_ca").as_deref(),
        file("state_tls_cert").as_deref(),
        file("state_tls_key").as_deref(),
    ) {
        Ok(c) => c,
        Err(ps) => return ps.into_iter().map(Problem::permanent).collect(),
    };
    crate::sql::args::block_on(preflight(&config, &credentials))
}

/// The `state` launch arg of a plugin whose state is only progress (a
/// position, a cursor): where it lives, and the database for `database`.
#[derive(Deserialize, Serialize, Clone, Debug, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StateSettings {
    #[serde(default)]
    pub backend: Backend,
    pub database: Option<DatabaseConfig>,
}

impl StateSettings {
    /// Every problem (at `state`).
    pub fn check(&self) -> Vec<String> {
        match (self.backend, &self.database) {
            (Backend::Database, Some(db)) => db.check(),
            (Backend::Database, None) => vec!["state.database: needed for backend database".into()],
            (_, Some(_)) => vec!["state.database: only for backend database".into()],
            (_, None) => vec![],
        }
    }

    /// The node's store for `server` and `database` (`None`: `local`, the
    /// plugin's own file).
    pub fn open(
        &self,
        node_id: &str,
        credentials: &Credentials,
    ) -> Result<Option<Arc<NodeStore>>, String> {
        Ok(match (self.backend, &self.database) {
            (Backend::Local, _) => None,
            (Backend::Server, _) => Some(Arc::new(NodeStore::server(1, 0))),
            (Backend::Database, Some(db)) => {
                Some(Arc::new(NodeStore::database(db, credentials, node_id)?))
            }
            (Backend::Database, None) => {
                return Err("state.database: needed for backend database".into());
            }
        })
    }

    /// Whether the runtime needs a second thread ([`block`]).
    pub fn blocks(&self) -> bool {
        self.backend != Backend::Local
    }
}

/// Synchronous keyed progress on a [`NodeStore`] ([`block`]: a
/// multi-threaded runtime), for plugins whose own file held a few keyed
/// records: no outbox, no limits of the plugin's (the server's apply).
impl NodeStore {
    /// `key`'s value.
    pub fn load(&self, key: &str) -> Result<Option<Vec<u8>>, NodeError> {
        let now = now_ms();
        Ok(block(self.get(&[key.to_string()], now))?
            .into_iter()
            .next()
            .map(|(_, v)| v))
    }

    /// Every key starting with `prefix`, with its value, in byte order.
    pub fn load_prefix(&self, prefix: &str) -> Result<Vec<(String, Vec<u8>)>, NodeError> {
        let now = now_ms();
        let to = prefix_end(prefix);
        let mut out = vec![];
        let mut from = prefix.to_string();
        loop {
            let (page, more) = block(self.scan(&from, &to, 1000, now))?;
            let last = page.last().map(|(k, _)| k.clone());
            out.extend(page);
            match (more, last) {
                (true, Some(last)) => from = format!("{last}\0"),
                _ => return Ok(out),
            }
        }
    }

    /// `changes` (`None`: removed) at once.
    pub fn save(&self, changes: Vec<(String, Option<Vec<u8>>)>) -> Result<(), NodeError> {
        if changes.is_empty() {
            return Ok(());
        }
        let commit = Commit {
            changes: changes
                .into_iter()
                .map(|(k, v)| (k, v.map(|v| (v, None))))
                .collect(),
            outbox: None,
        };
        let rules = Rules {
            limits: super::Limits {
                max_keys: u64::MAX,
                max_bytes: u64::MAX,
            },
            outbox_window: 1,
            outbox_oldest: 0,
        };
        match block(self.commit(&commit, &rules, now_ms()))? {
            Committed::Applied(_) | Committed::AlreadyApplied(_) => Ok(()),
            Committed::Refused(broken) => Err(NodeError {
                message: broken.message("[plugins] state_max_keys", "[plugins] state_max_bytes"),
                retryable: false,
            }),
            Committed::Fenced { theirs } => Err(NodeError {
                message: format!("the node's state is owned at epoch {theirs} now"),
                retryable: true,
            }),
        }
    }
}

/// The first string after every one starting with `prefix` (empty: none).
fn prefix_end(prefix: &str) -> String {
    let mut chars: Vec<char> = prefix.chars().collect();
    while let Some(c) = chars.pop() {
        if let Some(next) = char::from_u32(c as u32 + 1) {
            chars.push(next);
            return chars.into_iter().collect();
        }
    }
    String::new()
}

fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

/// Runs `f` to the end from synchronous code on a multi-threaded runtime
/// (the plugins' `process_event`): the thread is handed over meanwhile.
pub fn block<F: std::future::Future>(f: F) -> F::Output {
    tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(f))
}

/// `state.database`'s schema (the launch-args schema's part).
pub fn database_schema() -> Json {
    // The SQL plugins' top-level `connection`, nested here: without its
    // delivery and placement.
    let mut connection = crate::sql::args::connection_schema_for(&["postgres", "mysql"]);
    if let Some(o) = connection.as_object_mut() {
        o.retain(|k, _| !k.starts_with("x-flwrs-"));
    }
    // State needs no session of its own.
    for variant in connection["oneOf"].as_array_mut().into_iter().flatten() {
        if let Some(properties) = variant["properties"].as_object_mut() {
            properties.remove("direct_url");
        }
    }
    json!({
        "title": "Database",
        "type": "object",
        "description": "Backend database: where the node's tables are. Each node has tables of its own (named by a hash of its id, or name), so nodes don't slow each other down.",
        "additionalProperties": false,
        "required": ["connection", "schema"],
        "properties": {
            "connection": connection,
            "schema": {
                "title": "Schema",
                "type": "string",
                "minLength": 1,
                "maxLength": 63,
                "description": "The schema (MySQL / MariaDB: the database) holding the node's tables."
            },
            "create_schema": {
                "title": "Create the schema",
                "type": "boolean",
                "default": true,
                "description": "Make the schema when it's missing. Off: a missing schema is a pre-flight problem."
            },
            "name": {
                "title": "Table name prefix",
                "type": "string",
                "pattern": "^[a-z_][a-z0-9_]{0,39}$",
                "description": "Default: n_ and a hash of the node id. Set it for remote nodes sharing a remote id."
            }
        }
    })
}

/// The top-level launch args a `database` backend takes besides
/// `state.database`: its password (a secret) and TLS files (uploads).
pub fn schema_properties() -> Map<String, Json> {
    let group = |order: u32, mut v: Json| {
        let o = v.as_object_mut().expect("an object");
        o.insert("x-flwrs-group".into(), "State".into());
        o.insert("x-flwrs-order".into(), (100 + order).into());
        o.insert("x-flwrs-advanced".into(), true.into());
        v
    };
    let mut out = Map::new();
    out.insert(
        "state_password".into(),
        group(
            1,
            json!({
        "title": "State database password", "type": "string", "writeOnly": true,
        "description": "The state database user's password (backend database).",
        "x-flwrs-launch": { "via": "env", "alias": PASSWORD_ENV } }),
        ),
    );
    out.insert("state_tls_ca".into(), group(2, json!({
        "title": "State database CA certificate", "type": "string",
        "description": "An uploaded PEM file: the CA(s) the state database's certificate is checked with (else the public roots).",
        "x-flwrs-launch": { "via": "file", "source": "upload" } })));
    out.insert("state_tls_cert".into(), group(3, json!({
        "title": "State database client certificate", "type": "string",
        "description": "An uploaded PEM file: a client certificate, for a state database that asks for one.",
        "x-flwrs-launch": { "via": "file", "source": "upload" } })));
    out.insert(
        "state_tls_key".into(),
        group(
            4,
            json!({
        "title": "State database client key", "type": "string", "writeOnly": true,
        "description": "An uploaded PEM file: the client certificate's key.",
        "x-flwrs-launch": { "via": "file", "source": "upload" } }),
        ),
    );
    out
}

#[cfg(all(
    test,
    any(feature = "node-state-postgres", feature = "node-state-mysql")
))]
mod tests;

/// `state.backend`'s schema.
pub fn backend_schema() -> Json {
    json!({
        "title": "Backend",
        "description": "Where the node's state lives. local: a file in the node's folder (fast; when the scene moves to another server, the node starts over). server: kept by the server, so it moves with the scene (each access is a round trip through the hub). database: tables of the node's own in a PostgreSQL or MySQL / MariaDB database (Database).",
        "enum": ["local", "server", "database"],
        "default": "local"
    })
}

/// The manifest's `state` declaration for a plugin with a `state`
/// launch arg (`lossless_drain`: once drained, a local node loses nothing
/// by moving).
pub fn manifest_state(lossless_drain: bool) -> Json {
    let mut decl = json!({
        "setting": "/state/backend",
        "values": Backend::manifest_values(),
        "default": "local"
    });
    if lossless_drain {
        decl["lossless_drain"] = json!(true);
    }
    decl
}

/// A launch-args schema with the kit's state parts in it: `state.backend`,
/// `state.database` (the `state` object's other properties are the
/// plugin's) and the database's password and TLS files.
pub fn with_state_parts(schema: &Json) -> Json {
    let mut schema = schema.clone();
    let properties = schema["properties"].as_object_mut().expect("properties");
    let state = properties.entry("state").or_insert_with(|| {
        json!({
            "title": "State",
            "type": "object",
            "additionalProperties": false,
            "properties": {},
            "x-flwrs-group": "State",
            "x-flwrs-advanced": true
        })
    });
    let inner = state["properties"]
        .as_object_mut()
        .expect("state.properties");
    inner.insert("backend".into(), backend_schema());
    inner.insert("database".into(), database_schema());
    for (k, v) in schema_properties() {
        properties.insert(k, v);
    }
    schema
}

/// The package test's check: `path` (a launch-args schema) has the kit's
/// state parts; `FLWRS_UPDATE=1` writes them in.
pub fn check_schema_file(path: &Path) {
    let text = std::fs::read_to_string(path).expect("the schema");
    let schema: Json = serde_json::from_str(&text).expect("JSON");
    let expected = with_state_parts(&schema);
    if expected != schema {
        if std::env::var_os("FLWRS_UPDATE").is_some() {
            let text = serde_json::to_string_pretty(&expected).expect("JSON") + "\n";
            std::fs::write(path, text).expect("written");
        } else {
            panic!(
                "{}: the state parts differ from the kit's (FLWRS_UPDATE=1 rewrites)",
                path.display()
            );
        }
    }
}
