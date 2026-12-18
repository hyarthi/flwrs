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
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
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
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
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
                #[cfg(feature = "sql-postgres")]
                if let Err(e) = pg.url.parse::<tokio_postgres::Config>() {
                    problems.push(format!("connection.url: {e}"));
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
