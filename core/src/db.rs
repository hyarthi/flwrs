use crate::db::migrations::{MigrationDef, Version};
use crate::db::sqlite::Migrator;
use crate::store::{BUILT_IN, StoreConfig, StoreError, stores};
use std::collections::BTreeMap;
use std::str::Utf8Error;
use thiserror::Error;

pub mod migrations;
mod sqlite;

pub use sqlite::DbConfig;

#[derive(Error, Debug)]
pub enum DbError {
    #[error("SQLite db error: {0}")]
    SQLite(#[from] sqlx::Error),
    #[error("failed to get migrator file: no file found")]
    MigratorNoFile,
    #[error("migration malformed: {0}")]
    MigrationMalformed(String),
    #[error("failed to parse UTF8: {0}")]
    UTF8ParseFailed(#[from] Utf8Error),
    #[error("failed to create database folder: {0}")]
    CreateDir(std::io::Error),
    #[error("{0}")]
    Store(#[from] StoreError),
    #[error("no migrations for the {backend} backend (store \"{store}\")")]
    NoMigrations {
        store: String,
        backend: &'static str,
    },
}

/// A database's migrations, per backend: each backend has its own chain
/// (`resources/migrations/<backend>/<db>/`), since schemas aren't portable.
#[derive(Default)]
pub struct Migrations {
    by_backend: BTreeMap<&'static str, (Vec<MigrationDef>, Vec<MigrationDef>)>,
}

impl Migrations {
    /// Adds `backend`'s up and down migrations.
    pub fn with(
        mut self,
        backend: &'static str,
        up: Vec<MigrationDef>,
        down: Vec<MigrationDef>,
    ) -> Self {
        self.by_backend.insert(backend, (up, down));
        self
    }

    fn take(
        mut self,
        store: &str,
        backend: &'static str,
    ) -> Result<(Vec<MigrationDef>, Vec<MigrationDef>), DbError> {
        self.by_backend
            .remove(backend)
            .ok_or_else(|| DbError::NoMigrations {
                store: store.to_string(),
                backend,
            })
    }
}

pub enum Database {
    SQLite(sqlite::Database),
}

/// Opens the database configured under `[db.<name>]` in the store it names
/// (`store`, default the built-in one) and migrates it up to `schema_version`
/// (default: the latest migration). Migrating is the database's set-up: other
/// features sharing the store set up their own parts.
pub async fn build_db(
    name: &str,
    migrations: Migrations,
    schema_version: Option<Version>,
) -> Result<Database, DbError> {
    let config = sqlite::DbConfig::read(name);
    let store_name = config.store.clone().unwrap_or_else(|| BUILT_IN.to_string());
    let store = stores().get(&store_name)?;
    let (up, down) = migrations.take(&store_name, store.backend())?;
    match store {
        StoreConfig::Sqlite(sqlite_store) => {
            let config = config.placed(name, sqlite_store);
            let db = sqlite::build_db(name, config).await?;
            let migrator = Migrator::new(&db, up, down).await?;
            migrator.migrate_up(&db, schema_version).await?;
            Ok(Database::SQLite(db))
        }
    }
}

/// Like [`build_db`], but opens the SQLite file at `filename` instead of reading
/// `[db.<name>]` from the main config. Used by tests and tools.
pub async fn build_db_at(
    name: &str,
    filename: &str,
    migrations: Migrations,
    schema_version: Option<Version>,
) -> Result<Database, DbError> {
    let (up, down) = migrations.take(BUILT_IN, "sqlite")?;
    let db = sqlite::build_db(name, sqlite::DbConfig::at(filename)).await?;
    let migrator = Migrator::new(&db, up, down).await?;
    migrator.migrate_up(&db, schema_version).await?;
    Ok(Database::SQLite(db))
}
