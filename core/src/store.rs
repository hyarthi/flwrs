//! Named stores: where the server keeps its data. `[stores.<name>]` defines a
//! store (its backend and that backend's connection settings); each feature
//! that keeps data (the main database, node queues) names the store it uses.
//! Several features may share one store; each sets up its own part of it.
//!
//! A store named [`BUILT_IN`] (SQLite, files where each feature's own settings
//! put them) always exists, so a config without `[stores]` works as before.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use crate::config::{self, main_config};

/// The store every feature uses unless configured otherwise.
pub const BUILT_IN: &str = "sqlite";

/// `[stores.<name>]`: one store, tagged by its backend.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, utoipa::ToSchema)]
#[serde(tag = "backend", rename_all = "snake_case")]
pub enum StoreConfig {
    /// SQLite files on this machine.
    Sqlite(SqliteStore),
    /// A Postgres server (builds with the `postgres` feature).
    Postgres(PostgresStore),
    /// A MySQL or MariaDB server (builds with the `mysql` feature).
    Mysql(MysqlStore),
}

impl StoreConfig {
    /// The backend's name, as written in `backend`.
    pub fn backend(&self) -> &'static str {
        match self {
            StoreConfig::Sqlite(_) => "sqlite",
            StoreConfig::Postgres(_) => "postgres",
            StoreConfig::Mysql(_) => "mysql",
        }
    }
}

/// `backend = "sqlite"`: files on this machine.
#[derive(Deserialize, Serialize, Clone, Debug, Default, PartialEq, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SqliteStore {
    /// Base folder for this store's files: relative file settings of the
    /// features using it (`[db.<name>] filename`, `[director] spool_dir`)
    /// resolve against it. None = as written (the working directory).
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub dir: Option<PathBuf>,
}

impl SqliteStore {
    /// `path` as this store places it.
    pub fn resolve(&self, path: &Path) -> PathBuf {
        match &self.dir {
            Some(dir) if path.is_relative() => dir.join(path),
            _ => path.to_path_buf(),
        }
    }
}

/// `backend = "postgres"`: a Postgres server (12 or newer). Each feature
/// keeps its tables in a schema of its own (the main DB: `[db.main]
/// schema`), so several features, or servers, may share one database.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PostgresStore {
    /// Where to connect: a URL (`postgres://user@host:5432/database`) or
    /// libpq's `key=value` form. A password may be in it, or below.
    pub url: String,
    /// The password, unless the URL has it (or `password_file`).
    #[serde(default)]
    pub password: Option<String>,
    /// A file holding the password (trailing whitespace ignored).
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub password_file: Option<PathBuf>,
    /// `verify_full` (the default): TLS, the server's certificate checked
    /// against `ca` (or the public roots) and its name; `disable`: plain TCP
    /// (a socket on this machine, or a trusted network).
    #[serde(default)]
    pub tls: PostgresTls,
    /// CA certificates (PEM) the server's certificate must chain to.
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub ca: Option<PathBuf>,
    /// A client certificate (PEM chain) and its key, for servers that ask.
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub client_cert: Option<PathBuf>,
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub client_key: Option<PathBuf>,
    /// Connections per feature using the store (the main DB, the queues).
    #[serde(default = "PostgresStore::default_max_connections")]
    pub max_connections: usize,
    /// How long to wait for a connection to open.
    #[serde(default = "PostgresStore::default_connect_timeout_ms")]
    pub connect_timeout_ms: u64,
}

impl PostgresStore {
    fn default_max_connections() -> usize {
        10
    }

    fn default_connect_timeout_ms() -> u64 {
        10_000
    }

    /// A store at `url` with the defaults (tests and tools).
    pub fn at(url: &str) -> Self {
        Self {
            url: url.to_string(),
            password: None,
            password_file: None,
            tls: PostgresTls::default(),
            ca: None,
            client_cert: None,
            client_key: None,
            max_connections: Self::default_max_connections(),
            connect_timeout_ms: Self::default_connect_timeout_ms(),
        }
    }
}

/// `backend = "mysql"`: a MySQL (8.0 or newer) or MariaDB (10.6 or newer)
/// server. Each feature keeps its tables in a database of its own (the main
/// DB: `[db.main] schema`, created if missing), so several features, or
/// servers, may share one server.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MysqlStore {
    /// Where to connect: `mysql://user@host:3306`. A password may be in it,
    /// or below; a database in it is only where the connection starts.
    pub url: String,
    /// The password, unless the URL has it (or `password_file`).
    #[serde(default)]
    pub password: Option<String>,
    /// A file holding the password (trailing whitespace ignored).
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub password_file: Option<PathBuf>,
    /// `verify_full` (the default): TLS, the server's certificate checked
    /// against `ca` (or the public roots) and its name; `disable`: plain TCP
    /// (a socket on this machine, or a trusted network).
    #[serde(default)]
    pub tls: PostgresTls,
    /// CA certificates (PEM) the server's certificate must chain to.
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub ca: Option<PathBuf>,
    /// A client certificate (PEM chain) and its key, for servers that ask.
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub client_cert: Option<PathBuf>,
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub client_key: Option<PathBuf>,
    /// Connections per feature using the store (the main DB, the queues).
    #[serde(default = "PostgresStore::default_max_connections")]
    pub max_connections: usize,
    /// How long to wait for a connection to open.
    #[serde(default = "PostgresStore::default_connect_timeout_ms")]
    pub connect_timeout_ms: u64,
}

impl MysqlStore {
    /// A store at `url` with the defaults (tests and tools).
    pub fn at(url: &str) -> Self {
        Self {
            url: url.to_string(),
            password: None,
            password_file: None,
            tls: PostgresTls::default(),
            ca: None,
            client_cert: None,
            client_key: None,
            max_connections: PostgresStore::default_max_connections(),
            connect_timeout_ms: PostgresStore::default_connect_timeout_ms(),
        }
    }
}

/// A Postgres or MySQL store's TLS.
#[derive(Deserialize, Serialize, Clone, Copy, Debug, Default, PartialEq, Eq, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PostgresTls {
    /// Plain TCP.
    Disable,
    /// TLS, with the certificate and the host name checked.
    #[default]
    VerifyFull,
}

/// Errors from any store, whatever its backend. Backends map their own errors
/// into these, so callers never match a backend's error types.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// The row (or record) asked for doesn't exist.
    #[error("not found")]
    NotFound,
    /// A uniqueness rule refused a write.
    #[error("already exists: {0}")]
    Unique(String),
    /// A reference rule refused a write (missing or still referenced).
    #[error("reference refused: {0}")]
    ForeignKey(String),
    /// The store couldn't be reached or opened.
    #[error("store unavailable: {0}")]
    Unavailable(String),
    /// A feature names a store `[stores]` doesn't define.
    #[error("unknown store \"{0}\" (not in [stores])")]
    UnknownStore(String),
    /// The store exists, but this server may not use it for this (e.g. a
    /// SQLite store in cluster mode); the message says why.
    #[error("{0}")]
    Refused(String),
    /// A write fenced off: another owner has taken over what it writes to
    /// (cluster mode: a scene that now runs on another instance).
    #[error("fenced: {0}")]
    Fenced(String),
    /// Anything else.
    #[error("{0}")]
    Other(Box<dyn std::error::Error + Send + Sync>),
}

impl StoreError {
    pub fn other(e: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        StoreError::Other(e.into())
    }
}

impl From<crate::sqlite::Error> for StoreError {
    fn from(e: crate::sqlite::Error) -> Self {
        use crate::sqlite::Error;
        use rusqlite::ErrorCode;
        match e {
            Error::Sqlite(rusqlite::Error::QueryReturnedNoRows) => StoreError::NotFound,
            Error::Sqlite(rusqlite::Error::SqliteFailure(ref f, ref message))
                if f.code == ErrorCode::ConstraintViolation =>
            {
                let message = message.clone().unwrap_or_else(|| f.to_string());
                match f.extended_code.get() {
                    rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
                    | rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY => StoreError::Unique(message),
                    rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY => StoreError::ForeignKey(message),
                    _ => StoreError::Other(Box::new(e)),
                }
            }
            Error::Sqlite(rusqlite::Error::SqliteFailure(ref f, _))
                if matches!(
                    f.code,
                    ErrorCode::CannotOpen | ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked
                ) =>
            {
                StoreError::Unavailable(e.to_string())
            }
            Error::Unavailable(_) | Error::Lost => StoreError::Unavailable(e.to_string()),
            other => StoreError::Other(Box::new(other)),
        }
    }
}

#[cfg(feature = "postgres")]
impl From<tokio_postgres::Error> for StoreError {
    fn from(e: tokio_postgres::Error) -> Self {
        use tokio_postgres::error::SqlState;
        let Some(db) = e.as_db_error() else {
            // No answer from the server: the connection, TLS, a timeout.
            return StoreError::Unavailable(e.to_string());
        };
        let message = db.message().to_string();
        match *db.code() {
            SqlState::UNIQUE_VIOLATION => StoreError::Unique(message),
            SqlState::FOREIGN_KEY_VIOLATION => StoreError::ForeignKey(message),
            SqlState::ADMIN_SHUTDOWN
            | SqlState::CRASH_SHUTDOWN
            | SqlState::CANNOT_CONNECT_NOW
            | SqlState::TOO_MANY_CONNECTIONS
            | SqlState::CONNECTION_EXCEPTION
            | SqlState::CONNECTION_FAILURE
            | SqlState::IDLE_IN_TRANSACTION_SESSION_TIMEOUT
            | SqlState::INVALID_PASSWORD
            | SqlState::INVALID_AUTHORIZATION_SPECIFICATION => {
                StoreError::Unavailable(e.to_string())
            }
            _ => StoreError::Other(Box::new(e)),
        }
    }
}

#[cfg(feature = "postgres")]
impl From<deadpool_postgres::PoolError> for StoreError {
    fn from(e: deadpool_postgres::PoolError) -> Self {
        match e {
            deadpool_postgres::PoolError::Backend(e) => e.into(),
            other => StoreError::Unavailable(other.to_string()),
        }
    }
}

#[cfg(feature = "mysql")]
impl From<mysql_async::Error> for StoreError {
    fn from(e: mysql_async::Error) -> Self {
        use mysql_async::Error as E;
        match &e {
            E::Server(s) => match s.code {
                1062 | 1586 => StoreError::Unique(s.message.clone()),
                1216 | 1217 | 1451 | 1452 => StoreError::ForeignKey(s.message.clone()),
                // Too many connections, shutting down, access denied, read
                // only (a failover), killed, idle for too long.
                1040 | 1045 | 1053 | 1290 | 1792 | 1836 | 1927 | 4031 => {
                    StoreError::Unavailable(e.to_string())
                }
                _ => StoreError::Other(Box::new(e)),
            },
            // No answer from the server: the connection, TLS, the pool.
            E::Io(_) | E::Driver(_) => StoreError::Unavailable(e.to_string()),
            _ => StoreError::Other(Box::new(e)),
        }
    }
}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        crate::sqlite::Error::from(e).into()
    }
}

/// See [`limit_idle_transactions`].
static IDLE_TRANSACTION_LIMIT: std::sync::OnceLock<std::time::Duration> =
    std::sync::OnceLock::new();

/// Has the database servers end every session of ours that sits idle inside
/// a transaction for longer than `limit` (whole seconds, at least one), for
/// the stores opened from here on. Cluster mode asks for it before it opens
/// any: an instance that stalls (or loses its network) in the middle of a
/// transaction would otherwise keep its locks, and so keep the others from
/// taking over, for as long as its connections last. Set once.
pub fn limit_idle_transactions(limit: std::time::Duration) {
    let _ = IDLE_TRANSACTION_LIMIT.set(limit);
}

/// The limit asked for, if any.
#[cfg(any(feature = "postgres", feature = "mysql"))]
pub(crate) fn idle_transaction_limit() -> Option<std::time::Duration> {
    IDLE_TRANSACTION_LIMIT.get().copied()
}

/// The stores the config defines, plus [`BUILT_IN`].
#[derive(Debug, Clone, PartialEq)]
pub struct Stores {
    entries: BTreeMap<String, StoreConfig>,
}

impl Default for Stores {
    fn default() -> Self {
        Self::from_entries(BTreeMap::new())
    }
}

impl Stores {
    fn from_entries(mut entries: BTreeMap<String, StoreConfig>) -> Self {
        entries
            .entry(BUILT_IN.to_string())
            .or_insert_with(|| StoreConfig::Sqlite(SqliteStore::default()));
        Self { entries }
    }

    /// Parses the `[stores]` table. Every problem is reported.
    pub fn parse(section: &toml::Table) -> Result<Self, Vec<String>> {
        let mut entries = BTreeMap::new();
        let mut problems = vec![];
        for (name, value) in section {
            if !valid_name(name) {
                problems.push(format!(
                    "[stores.{name}]: a store name is letters, digits, '_' and '-'"
                ));
                continue;
            }
            match value.clone().try_into::<StoreConfig>() {
                Ok(store) => {
                    entries.insert(name.clone(), store);
                }
                Err(e) => problems.push(format!("[stores.{name}]: {e}")),
            }
        }
        if problems.is_empty() {
            Ok(Self::from_entries(entries))
        } else {
            Err(problems)
        }
    }

    /// The store called `name`.
    pub fn get(&self, name: &str) -> Result<&StoreConfig, StoreError> {
        self.entries
            .get(name)
            .ok_or_else(|| StoreError::UnknownStore(name.to_string()))
    }

    /// Every store, by name.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &StoreConfig)> {
        self.entries
            .iter()
            .map(|(name, store)| (name.as_str(), store))
    }

    /// The stores' names, sorted.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.keys().map(String::as_str)
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

static STORES: LazyLock<Stores> = LazyLock::new(|| {
    let section: toml::Table =
        config::read_struct(main_config(), &["stores".to_string()]).unwrap_or_default();
    match Stores::parse(&section) {
        Ok(stores) => stores,
        Err(problems) => {
            // Read before the logger may exist, like the main config itself.
            for p in problems {
                eprintln!("Config error: {p}");
            }
            std::process::exit(1);
        }
    }
});

/// The stores of the main config, read on first use. An invalid `[stores]`
/// section stops the process.
pub fn stores() -> &'static Stores {
    &STORES
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<Stores, Vec<String>> {
        Stores::parse(&text.parse::<toml::Table>().unwrap())
    }

    #[test]
    fn the_built_in_store_is_always_there() {
        let stores = parse("").unwrap();
        assert_eq!(stores.names().collect::<Vec<_>>(), [BUILT_IN]);
        assert_eq!(stores.get(BUILT_IN).unwrap().backend(), "sqlite");
    }

    #[test]
    fn stores_are_read_by_name_and_the_built_in_one_may_be_overridden() {
        let stores = parse(
            r#"
            [local]
            backend = "sqlite"
            dir = "/data"
            [sqlite]
            backend = "sqlite"
            dir = "/elsewhere"
            "#,
        )
        .unwrap();
        assert_eq!(stores.names().collect::<Vec<_>>(), ["local", "sqlite"]);
        let StoreConfig::Sqlite(local) = stores.get("local").unwrap() else {
            panic!("a SQLite store")
        };
        assert_eq!(
            local.resolve(Path::new("main.db")),
            Path::new("/data/main.db")
        );
        assert_eq!(local.resolve(Path::new("/abs.db")), Path::new("/abs.db"));
        let StoreConfig::Sqlite(built_in) = stores.get(BUILT_IN).unwrap() else {
            panic!("a SQLite store")
        };
        assert_eq!(built_in.dir.as_deref(), Some(Path::new("/elsewhere")));
    }

    #[test]
    fn every_problem_is_reported() {
        let problems = parse(
            r#"
            [a]
            backend = "postgres"
            [b]
            backend = "sqlite"
            colour = "blue"
            [c]
            dir = "x"
            ["bad name"]
            backend = "sqlite"
            "#,
        )
        .unwrap_err();
        assert_eq!(problems.len(), 4, "{problems:?}");
        assert!(problems[0].starts_with("[stores.a]"), "{problems:?}");
        assert!(
            problems.iter().any(|p| p.contains("colour")),
            "{problems:?}"
        );
    }

    #[test]
    fn an_unknown_store_is_named() {
        let err = Stores::default().get("pg").unwrap_err();
        assert_eq!(err.to_string(), "unknown store \"pg\" (not in [stores])");
    }
}
