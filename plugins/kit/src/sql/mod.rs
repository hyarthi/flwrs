//! Relational databases (feature `sql`), shared by the SQL source, sink and
//! transform: the connection settings ([`ConnectionConfig`], tagged by
//! `type`; `postgres` with feature `sql-postgres`, `sqlite` with
//! `sql-sqlite`, `mysql` (MySQL or MariaDB) with `sql-mysql`), named
//! parameters in the user's SQL ([`params`]), the columns a statement
//! returns as payload fields ([`columns`]), the back-ends ([`postgres`],
//! [`sqlite`], [`mysql`]) and what the plugins use of them,
//! whichever is configured ([`db::Database`]).
//!
//! The user's SQL is passed on as written; only `:name` parameters are
//! replaced by the back-end's placeholders.

pub mod args;
pub mod bind;
#[cfg(any(feature = "sql-cdc", feature = "sql-mysql-cdc"))]
pub mod cdc;
pub mod columns;
#[cfg(any(
    feature = "sql-postgres",
    feature = "sql-sqlite",
    feature = "sql-mysql"
))]
pub mod db;
pub mod dialect;
#[cfg(feature = "sql-mysql")]
pub mod mysql;
pub mod params;
#[cfg(feature = "sql-postgres")]
pub mod postgres;
#[cfg(feature = "sql-sqlite")]
pub mod sqlite;
#[doc(hidden)]
pub mod testing;

use columns::Column;
use params::ParamRef;
use serde::{Deserialize, Serialize};

/// A statement as the database describes it (nothing runs).
#[derive(Debug, Clone)]
pub struct Described {
    /// The SQL with the back-end's placeholders.
    pub sql: String,
    /// What each parameter takes its value from, by placeholder.
    pub params: Vec<ParamRef>,
    /// The parameters' types, for messages (SQLite: none, it takes any).
    pub param_types: Vec<String>,
    /// The columns it returns (none for a statement without rows).
    pub columns: Vec<Column>,
}

impl Described {
    /// The statement's rows as payload fields (`declared`: a row schema
    /// the user gave), with warnings.
    pub fn rows(
        &self,
        declared: Option<&flwrs_plugin::schema::payload::SchemaDefinition>,
    ) -> Result<(columns::Rows, Vec<String>), Vec<String>> {
        columns::Rows::plan(&self.columns, declared)
    }

    /// What the parameters take their values from.
    pub fn refs(&self) -> Vec<ParamRef> {
        self.params.clone()
    }
}

/// The password's environment variable (a secret: never on the command
/// line). The configurator gets it the same way, so it can describe the
/// statements against the database.
pub const PASSWORD_ENV: &str = "SQL_PASSWORD";

/// A database error, and whether trying again may help (the database
/// can't be reached, a connection broke, a serialization failure or a
/// deadlock, a timeout).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlError {
    pub message: String,
    pub retryable: bool,
}

impl SqlError {
    pub fn permanent(message: impl Into<String>) -> Self {
        SqlError {
            message: message.into(),
            retryable: false,
        }
    }

    pub fn retryable(message: impl Into<String>) -> Self {
        SqlError {
            message: message.into(),
            retryable: true,
        }
    }
}

impl std::fmt::Display for SqlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// How the client checks the server's certificate.
#[derive(Deserialize, Serialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TlsMode {
    /// Plain TCP (a database on this machine or a private network).
    Disable,
    /// TLS, with the server's certificate checked against `tls_ca` (else
    /// the public roots) and its name against the host's.
    #[default]
    VerifyFull,
}

/// A Postgres server.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct PostgresConfig {
    /// `postgres://user@host:port/database?…` or libpq's `key=value` form.
    /// The password goes in the `password` secret, not here.
    pub url: String,
    #[serde(default)]
    pub tls: TlsMode,
    /// Connections at most (default 4).
    pub max_connections: Option<usize>,
    /// Default 10 000.
    pub connect_timeout_ms: Option<u64>,
    /// The longest a statement may run (default 30 000; 0: no limit).
    pub statement_timeout_ms: Option<u64>,
    /// Default "flwrs".
    pub application_name: Option<String>,
    /// `url` goes through a pooler that lends connections per transaction
    /// (PgBouncer, ProxySQL): nothing is set at start-up that it refuses,
    /// and the plugin keeps the statement timeout itself.
    #[serde(default)]
    pub pooler: bool,
    /// With `pooler`: the server itself, for what needs a session of its
    /// own (notifications, the change stream).
    pub direct_url: Option<String>,
}

impl PostgresConfig {
    /// Tests: as a node's `connection` setting (plain TCP).
    #[doc(hidden)]
    pub fn test_json(&self) -> serde_json::Value {
        let mut v = serde_json::json!({"type": "postgres", "url": self.url, "tls": "disable"});
        if self.pooler {
            v["pooler"] = true.into();
            v["direct_url"] = self.direct_url.clone().into();
        }
        v
    }

    /// The server itself: `direct_url` behind a pooler, else `url`. `None`:
    /// behind a pooler, and `direct_url` isn't set.
    pub fn direct(&self) -> Option<Self> {
        if !self.pooler {
            return Some(self.clone());
        }
        Some(PostgresConfig {
            url: self.direct_url.clone()?,
            pooler: false,
            direct_url: None,
            ..self.clone()
        })
    }
}

/// A SQLite database file.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SqliteConfig {
    /// The file, an absolute path; it must exist (the plugins don't make
    /// databases).
    pub path: String,
    /// Opened read-only (writes are refused).
    #[serde(default)]
    pub read_only: bool,
    /// How long a statement waits for another connection's lock (default
    /// 5 000).
    pub busy_timeout_ms: Option<u64>,
    /// The longest a statement may run (default 30 000; 0: no limit).
    pub statement_timeout_ms: Option<u64>,
    /// Connections at most (default 4).
    pub max_connections: Option<usize>,
    /// Foreign keys enforced on the plugin's connections (default true;
    /// SQLite's own default is off).
    pub foreign_keys: Option<bool>,
}

/// A MySQL or MariaDB server.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct MysqlConfig {
    /// `mysql://user@host:3306/database`. The password goes in the
    /// `password` secret, not here.
    pub url: String,
    #[serde(default)]
    pub tls: TlsMode,
    /// Connections at most (default 4).
    pub max_connections: Option<usize>,
    /// Default 10 000.
    pub connect_timeout_ms: Option<u64>,
    /// The longest a statement may run (default 30 000; 0: no limit;
    /// MySQL bounds only `SELECT`s, MariaDB every statement).
    pub statement_timeout_ms: Option<u64>,
    /// `url` goes through a pooler that lends connections per transaction
    /// (PgBouncer, ProxySQL): nothing is set at start-up that it refuses,
    /// and the plugin keeps the statement timeout itself.
    #[serde(default)]
    pub pooler: bool,
    /// With `pooler`: the server itself, for what needs a session of its
    /// own (notifications, the change stream).
    pub direct_url: Option<String>,
}

impl MysqlConfig {
    /// Tests: as a node's `connection` setting (plain TCP).
    #[doc(hidden)]
    pub fn test_json(&self) -> serde_json::Value {
        let mut v = serde_json::json!({"type": "mysql", "url": self.url, "tls": "disable"});
        if self.pooler {
            v["pooler"] = true.into();
            v["direct_url"] = self.direct_url.clone().into();
        }
        v
    }

    /// The server itself: `direct_url` behind a pooler, else `url`. `None`:
    /// behind a pooler, and `direct_url` isn't set.
    pub fn direct(&self) -> Option<Self> {
        if !self.pooler {
            return Some(self.clone());
        }
        Some(MysqlConfig {
            url: self.direct_url.clone()?,
            pooler: false,
            direct_url: None,
            ..self.clone()
        })
    }
}

/// Where the database is, tagged by `type`.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ConnectionConfig {
    Postgres(PostgresConfig),
    Sqlite(SqliteConfig),
    Mysql(MysqlConfig),
}

/// The secrets and files a connection takes besides its settings.
#[derive(Default, Clone)]
pub struct Credentials {
    pub password: Option<String>,
    /// PEM: the server certificate's CA(s).
    pub ca: Option<Vec<u8>>,
    /// PEM: a client certificate and its key (mTLS).
    pub cert: Option<Vec<u8>>,
    pub key: Option<Vec<u8>>,
}

impl Credentials {
    /// The password from [`PASSWORD_ENV`] and the files named (read here).
    pub fn read(
        ca: Option<&std::path::Path>,
        cert: Option<&std::path::Path>,
        key: Option<&std::path::Path>,
    ) -> Result<Credentials, Vec<String>> {
        let mut problems = vec![];
        let mut read = |name: &str, path: Option<&std::path::Path>| {
            path.and_then(|p| match std::fs::read(p) {
                Ok(b) => Some(b),
                Err(e) => {
                    problems.push(format!("{name}: {}: {e}", p.display()));
                    None
                }
            })
        };
        let credentials = Credentials {
            password: std::env::var(PASSWORD_ENV).ok().filter(|p| !p.is_empty()),
            ca: read("tls_ca", ca),
            cert: read("tls_cert", cert),
            key: read("tls_key", key),
        };
        if problems.is_empty() {
            Ok(credentials)
        } else {
            Err(problems)
        }
    }
}

fn direct_problem(pooler: bool, direct_url: &Option<String>) -> Option<String> {
    (!pooler && direct_url.is_some())
        .then(|| "connection.direct_url: only with pooler (url is the server itself)".into())
}

/// What to say when something needs the server itself and the connection
/// only names a pooler.
pub fn needs_direct(what: &str) -> String {
    format!(
        "{what} needs a session of its own, which a pooler doesn't give: set connection.direct_url (the server itself)"
    )
}

/// The error of a statement stopped after `limit` (behind a pooler, where
/// the server isn't told the timeout).
#[cfg(any(feature = "sql-postgres", feature = "sql-mysql"))]
pub(crate) fn timed_out(limit: std::time::Duration) -> SqlError {
    SqlError::retryable(format!(
        "the statement ran longer than statement_timeout_ms ({} ms): cancelled",
        limit.as_millis()
    ))
}

/// How long a stopped statement has to end.
#[cfg(any(feature = "sql-postgres", feature = "sql-mysql"))]
pub(crate) const STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// A connection's work held to the statement timeout, where the pool keeps
/// it itself (`pooler`); as long as it takes otherwise. `$statements`: how
/// many it runs, each allowed the timeout. Past it, the server is told to
/// stop the statement, and how it ended decides: done after all is done
/// (never tried again as if it weren't). The connection isn't used again (a
/// late stop must not hit its next statement).
#[cfg(any(feature = "sql-postgres", feature = "sql-mysql"))]
macro_rules! bounded {
    ($db:expr, $statements:expr, |$c:ident| $work:expr) => {{
        #[allow(unused_mut)]
        let mut $c = $db.lease().await?;
        match $db.own_timeout() {
            None => $work.await,
            Some(limit) => {
                let limit =
                    limit.saturating_mul(u32::try_from($statements).unwrap_or(u32::MAX).max(1));
                let watch = $db.watch(&$c);
                let (done, stopped) = {
                    let mut work = std::pin::pin!($work);
                    match tokio::time::timeout(limit, &mut work).await {
                        Ok(done) => (Some(done), false),
                        Err(_) => {
                            let wait = $crate::sql::STOP_WAIT;
                            let _ = tokio::time::timeout(wait, watch.stop()).await;
                            let done = tokio::time::timeout(wait, &mut work).await;
                            (done.ok().filter(|d| d.is_ok()), true)
                        }
                    }
                };
                if stopped {
                    $db.close($c).await;
                }
                done.unwrap_or_else(|| Err($crate::sql::timed_out(limit).into()))
            }
        }
    }};
}
#[cfg(any(feature = "sql-postgres", feature = "sql-mysql"))]
pub(crate) use bounded;

impl ConnectionConfig {
    /// Every problem with the settings.
    pub fn check(&self) -> Vec<String> {
        let mut problems = vec![];
        match self {
            ConnectionConfig::Postgres(pg) => {
                if pg.url.trim().is_empty() {
                    problems.push("connection.url: where the server is".into());
                }
                if pg.max_connections == Some(0) {
                    problems.push("connection.max_connections: at least 1".into());
                }
                if pg.max_connections.is_some_and(|n| n > 256) {
                    problems.push("connection.max_connections: at most 256".into());
                }
                if pg.connect_timeout_ms == Some(0) {
                    problems.push("connection.connect_timeout_ms: at least 1".into());
                }
                problems.extend(direct_problem(pg.pooler, &pg.direct_url));
                #[cfg(feature = "sql-postgres")]
                if pg.pooler
                    && let Ok(c) = pg.url.parse::<tokio_postgres::Config>()
                    && c.get_options().is_some()
                {
                    problems.push(
                        "connection.url: no options behind a pooler: its server connections are shared, so a search path would reach other clients (name tables with their schema, or set the role's search_path)"
                            .into(),
                    );
                }
                #[cfg(feature = "sql-postgres")]
                for (key, url) in [
                    ("url", Some(&pg.url)),
                    ("direct_url", pg.direct_url.as_ref()),
                ] {
                    if let Some(Err(e)) = url.map(|u| u.parse::<tokio_postgres::Config>()) {
                        problems.push(format!("connection.{key}: {e}"));
                    }
                }
            }
            ConnectionConfig::Mysql(my) => {
                if my.url.trim().is_empty() {
                    problems.push("connection.url: where the server is".into());
                } else if !my.url.starts_with("mysql://") {
                    problems.push("connection.url: mysql://user@host:3306/database".into());
                }
                if my.max_connections == Some(0) {
                    problems.push("connection.max_connections: at least 1".into());
                }
                if my.max_connections.is_some_and(|n| n > 256) {
                    problems.push("connection.max_connections: at most 256".into());
                }
                if my.connect_timeout_ms == Some(0) {
                    problems.push("connection.connect_timeout_ms: at least 1".into());
                }
                problems.extend(direct_problem(my.pooler, &my.direct_url));
                if let Some(url) = &my.direct_url
                    && !url.starts_with("mysql://")
                {
                    problems.push("connection.direct_url: mysql://user@host:3306/database".into());
                }
                #[cfg(feature = "sql-mysql")]
                if my.url.starts_with("mysql://")
                    && let Err(e) = mysql_async::Opts::from_url(&my.url)
                {
                    problems.push(format!("connection.url: {e}"));
                }
            }
            ConnectionConfig::Sqlite(lite) => {
                if lite.path.trim().is_empty() {
                    problems.push("connection.path: the database file".into());
                } else if !std::path::Path::new(&lite.path).is_absolute() {
                    problems.push(format!(
                        "connection.path: {:?} isn't an absolute path",
                        lite.path
                    ));
                }
                if lite.max_connections == Some(0) {
                    problems.push("connection.max_connections: at least 1".into());
                }
                if lite.max_connections.is_some_and(|n| n > 64) {
                    problems.push("connection.max_connections: at most 64".into());
                }
            }
        }
        problems
    }

    /// How the back-end's statements spell their parameters.
    pub fn placeholders(&self) -> params::Placeholders {
        match self {
            ConnectionConfig::Postgres(_) => params::Placeholders::Numbered,
            ConnectionConfig::Sqlite(_) => params::Placeholders::Indexed,
            ConnectionConfig::Mysql(_) => params::Placeholders::Positional,
        }
    }

    /// Whether the back-end is a server (with a password and TLS).
    pub fn is_server(&self) -> bool {
        matches!(
            self,
            ConnectionConfig::Postgres(_) | ConnectionConfig::Mysql(_)
        )
    }

    /// The back-end's name, for messages.
    pub fn type_name(&self) -> &'static str {
        match self {
            ConnectionConfig::Postgres(_) => "postgres",
            ConnectionConfig::Sqlite(_) => "sqlite",
            ConnectionConfig::Mysql(_) => "mysql",
        }
    }
}
