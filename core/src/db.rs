use crate::db::migrations::{MigrationDef, Version};
use crate::db::migrator::Migrator;
use crate::store::{BUILT_IN, StoreConfig, StoreError, stores};
use std::collections::BTreeMap;
use std::str::Utf8Error;
use thiserror::Error;

pub mod migrations;
mod migrator;
#[cfg(feature = "mysql")]
mod mysql;
#[cfg(feature = "postgres")]
mod postgres;
mod sqlite;

pub use sqlite::DbConfig;

#[derive(Error, Debug)]
pub enum DbError {
    #[error("SQLite db error: {0}")]
    SQLite(#[from] crate::sqlite::Error),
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
    #[error("store \"{store}\": this build has no {backend} support (feature `{backend}`)")]
    Unsupported {
        store: String,
        backend: &'static str,
    },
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
    #[cfg(feature = "postgres")]
    Postgres(postgres::Database),
    #[cfg(feature = "mysql")]
    Mysql(mysql::Database),
}

impl Database {
    /// Checks that the database answers (a trivial query).
    pub async fn ping(&self) -> Result<(), StoreError> {
        match self {
            Database::SQLite(db) => Ok(db.pool.ping().await?),
            #[cfg(feature = "postgres")]
            Database::Postgres(db) => crate::postgres::ping(&db.pool).await,
            #[cfg(feature = "mysql")]
            Database::Mysql(db) => db.pool.ping().await,
        }
    }
}

/// The store `[db.<name>]` names, if it names one.
pub fn configured_store(name: &str) -> Option<String> {
    sqlite::DbConfig::read(name).store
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
    build_db_or(name, BUILT_IN, migrations, schema_version).await
}

/// Like [`build_db`], with `default_store` for a `[db.<name>]` that names no
/// store (e.g. the cluster DB defaults to the main DB's store).
pub async fn build_db_or(
    name: &str,
    default_store: &str,
    migrations: Migrations,
    schema_version: Option<Version>,
) -> Result<Database, DbError> {
    let config = sqlite::DbConfig::read(name);
    let store_name = config
        .store
        .clone()
        .unwrap_or_else(|| default_store.to_string());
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
        #[cfg(feature = "postgres")]
        StoreConfig::Postgres(pg) => {
            let schema = config
                .schema
                .unwrap_or_else(|| postgres::default_schema(name));
            let db = postgres::build_db(name, pg, &schema, up, down, schema_version).await?;
            Ok(Database::Postgres(db))
        }
        #[cfg(not(feature = "postgres"))]
        StoreConfig::Postgres(_) => Err(DbError::Unsupported {
            store: store_name,
            backend: "postgres",
        }),
        #[cfg(feature = "mysql")]
        StoreConfig::Mysql(my) => {
            let database = config.schema.unwrap_or_else(|| default_database(name));
            let db = mysql::build_db(name, my, &database, up, down, schema_version).await?;
            Ok(Database::Mysql(db))
        }
        #[cfg(not(feature = "mysql"))]
        StoreConfig::Mysql(_) => Err(DbError::Unsupported {
            store: store_name,
            backend: "mysql",
        }),
    }
}

/// The default database of database `name` in a MySQL store (as
/// `postgres::default_schema` is a Postgres store's).
#[cfg_attr(
    not(feature = "mysql"),
    allow(dead_code, reason = "used by the MySQL backend")
)]
fn default_database(name: &str) -> String {
    format!("flwrs_{name}")
}

/// Like [`build_db`], in `database` of the MySQL / MariaDB store `store`
/// (tests and tools).
#[cfg(feature = "mysql")]
pub async fn build_db_in_mysql(
    name: &str,
    store: &crate::store::MysqlStore,
    database: &str,
    migrations: Migrations,
    schema_version: Option<Version>,
) -> Result<Database, DbError> {
    let (up, down) = migrations.take("mysql", "mysql")?;
    let db = mysql::build_db(name, store, database, up, down, schema_version).await?;
    Ok(Database::Mysql(db))
}

/// Like [`build_db`], in `schema` of the Postgres store `store` (tests and
/// tools).
#[cfg(feature = "postgres")]
pub async fn build_db_in_postgres(
    name: &str,
    store: &crate::store::PostgresStore,
    schema: &str,
    migrations: Migrations,
    schema_version: Option<Version>,
) -> Result<Database, DbError> {
    let (up, down) = migrations.take("postgres", "postgres")?;
    let db = postgres::build_db(name, store, schema, up, down, schema_version).await?;
    Ok(Database::Postgres(db))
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
