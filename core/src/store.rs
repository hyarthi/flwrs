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
}

impl StoreConfig {
    /// The backend's name, as written in `backend`.
    pub fn backend(&self) -> &'static str {
        match self {
            StoreConfig::Sqlite(_) => "sqlite",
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
    /// Anything else.
    #[error("{0}")]
    Other(Box<dyn std::error::Error + Send + Sync>),
}

impl StoreError {
    pub fn other(e: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        StoreError::Other(e.into())
    }
}

impl From<sqlx::Error> for StoreError {
    fn from(e: sqlx::Error) -> Self {
        use sqlx::error::ErrorKind;
        match e {
            sqlx::Error::RowNotFound => StoreError::NotFound,
            sqlx::Error::Database(ref db) => match db.kind() {
                ErrorKind::UniqueViolation => StoreError::Unique(db.message().to_string()),
                ErrorKind::ForeignKeyViolation => StoreError::ForeignKey(db.message().to_string()),
                _ => StoreError::Other(Box::new(e)),
            },
            sqlx::Error::PoolTimedOut | sqlx::Error::PoolClosed | sqlx::Error::Io(_) => {
                StoreError::Unavailable(e.to_string())
            }
            other => StoreError::Other(Box::new(other)),
        }
    }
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
        let StoreConfig::Sqlite(local) = stores.get("local").unwrap();
        assert_eq!(
            local.resolve(Path::new("main.db")),
            Path::new("/data/main.db")
        );
        assert_eq!(local.resolve(Path::new("/abs.db")), Path::new("/abs.db"));
        let StoreConfig::Sqlite(built_in) = stores.get(BUILT_IN).unwrap();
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
