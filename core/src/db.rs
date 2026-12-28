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
    #[error(
        "store \"{store}\" is a {backend} broker: it holds node queues only, a database needs \
         a SQLite, Postgres or MySQL / MariaDB store"
    )]
    Broker {
        store: String,
        backend: &'static str,
    },
    #[error("no migrations for the {backend} backend (store \"{store}\")")]
    NoMigrations {
        store: String,
        backend: &'static str,
    },
    #[error(
        "database \"{database}\": its schema ({current}) needs a newer build: this one knows \
         migrations up to {known}, the schema works only with builds that know {floor} or later"
    )]
    Incompatible {
        database: String,
        known: Version,
        current: Version,
        floor: Version,
    },
}

/// Where a database's schema stands for this build (rolling upgrades):
/// `known`, the last migration this build has; `current`, the schema's;
/// `floor`, the oldest migration a build must know to work on it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Compat {
    pub known: Version,
    pub current: Version,
    pub floor: Version,
}

impl Compat {
    /// Whether this build may still work on the schema.
    pub fn compatible(&self) -> bool {
        self.known >= self.floor
    }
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
    /// Where its schema stands for this build: the last migration this build
    /// has, the schema's version and its compatibility floor (read again).
    pub async fn compat(&self) -> Result<Compat, DbError> {
        use migrator::Target;
        let (known, current, floor) = match self {
            Database::SQLite(db) => (
                db.known,
                db.current_version().await?,
                db.compat_floor().await?,
            ),
            #[cfg(feature = "postgres")]
            Database::Postgres(db) => {
                let target = db.target().await?;
                (
                    db.known,
                    target.current_version().await?,
                    target.compat_floor().await?,
                )
            }
            #[cfg(feature = "mysql")]
            Database::Mysql(db) => {
                let target = db.target().await?;
                (
                    db.known,
                    target.current_version().await?,
                    target.compat_floor().await?,
                )
            }
        };
        Ok(Compat {
            known,
            current,
            floor,
        })
    }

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
    if store.is_broker() {
        return Err(DbError::Broker {
            store: store_name,
            backend: store.backend(),
        });
    }
    let (up, down) = migrations.take(&store_name, store.backend())?;
    let known = latest(&up);
    match store {
        StoreConfig::Sqlite(sqlite_store) => {
            let config = config.placed(name, sqlite_store);
            let mut db = sqlite::build_db(name, config).await?;
            let migrator = Migrator::new(&db, up, down).await?;
            migrator.migrate_up(&db, schema_version).await?;
            db.known = known;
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
        StoreConfig::Nats(_) | StoreConfig::Kafka(_) => unreachable!("brokers are refused above"),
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

/// The last migration of a chain.
fn latest(up: &[MigrationDef]) -> Version {
    up.iter()
        .map(MigrationDef::version)
        .max()
        .unwrap_or_default()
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
    let known = latest(&up);
    let mut db = sqlite::build_db(name, sqlite::DbConfig::at(filename)).await?;
    let migrator = Migrator::new(&db, up, down).await?;
    migrator.migrate_up(&db, schema_version).await?;
    db.known = known;
    Ok(Database::SQLite(db))
}

/// The compatibility floor on the database backends (the SQLite case is in
/// `sqlite.rs`): an older build refuses a schema a breaking migration moved
/// past it, and a `migrations` table made before the `breaking` column gets it.
#[cfg(all(test, any(feature = "postgres", feature = "mysql")))]
mod compat_tests {
    use super::*;

    fn def(name: &str, sql: &'static str) -> MigrationDef {
        MigrationDef::from_bytes(name.to_string(), sql.as_bytes()).unwrap()
    }

    fn chain(n: usize) -> Migrations {
        let all = [
            def("1.0.0-1.up.sql", "CREATE TABLE a (id BIGINT);"),
            def("1.0.0-2.up.sql", "ALTER TABLE a ADD COLUMN b BIGINT;"),
            def(
                "1.0.0-3.up.sql",
                "-- flwrs:breaking\nALTER TABLE a DROP COLUMN b;",
            ),
        ];
        let ups = all[..n].to_vec();
        Migrations::default()
            .with("postgres", ups.clone(), Vec::new())
            .with("mysql", ups, Vec::new())
    }

    /// Runs the scenario through `open(chain)`: expand-only migrations keep
    /// the older build working, a breaking one refuses it.
    async fn scenario<F, Fut>(open: F)
    where
        F: Fn(Migrations) -> Fut,
        Fut: std::future::Future<Output = Result<Database, DbError>>,
    {
        let old = open(chain(1)).await.unwrap();
        open(chain(2)).await.unwrap();
        let seen = old.compat().await.unwrap();
        assert_eq!(seen.current, Version::new(1, 0, 0, 2));
        assert!(seen.compatible());
        open(chain(1))
            .await
            .expect("an older build on an expand-only schema");

        open(chain(3)).await.unwrap();
        let seen = old.compat().await.unwrap();
        assert_eq!(seen.floor, Version::new(1, 0, 0, 3));
        assert!(!seen.compatible());
        let refused = open(chain(2)).await.err().expect("refused below the floor");
        assert!(matches!(refused, DbError::Incompatible { .. }), "{refused}");
    }

    const OLD_TABLE: &str = "CREATE TABLE ~.migrations (id BIGINT NOT NULL PRIMARY KEY, \
         version_major BIGINT NOT NULL, version_minor BIGINT NOT NULL, \
         version_patch BIGINT NOT NULL, build_number BIGINT NOT NULL, \
         file_name VARCHAR(255) NOT NULL, file_hash VARCHAR(255) NOT NULL, \
         start_time TIMESTAMP NULL, finish_time TIMESTAMP NULL, state BIGINT NOT NULL)";

    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn the_floor_holds_on_postgres() {
        let Some(store) = crate::postgres::test_store() else {
            return;
        };
        use crate::postgres::GenericClient;
        let (schema, _cleanup) = crate::postgres::test_schema(&store);
        scenario(|m| build_db_in_postgres("compat", &store, &schema, m, None)).await;

        // A table from before the column: given it on the next start.
        let (schema, _cleanup2) = crate::postgres::test_schema(&store);
        let pool = crate::postgres::open(&store, &schema).await.unwrap();
        pool.get()
            .await
            .unwrap()
            .batch_execute(OLD_TABLE)
            .await
            .unwrap();
        let db = build_db_in_postgres(
            "compat",
            &store,
            &schema,
            Migrations::default().with("postgres", Vec::new(), Vec::new()),
            None,
        )
        .await
        .unwrap();
        assert_eq!(db.compat().await.unwrap().floor, Version::default());
    }

    #[cfg(feature = "mysql")]
    #[tokio::test]
    async fn the_floor_holds_on_mysql_and_mariadb() {
        use crate::mysql::Queryable;
        for var in ["FLWRS_TEST_MYSQL", "FLWRS_TEST_MARIADB"] {
            let Some(store) = crate::mysql::test_store_from(var) else {
                continue;
            };
            let (database, _cleanup) = crate::mysql::test_database(&store);
            scenario(|m| build_db_in_mysql("compat", &store, &database, m, None)).await;

            let (database, _cleanup2) = crate::mysql::test_database(&store);
            let pool = crate::mysql::open(&store, &database).await.unwrap();
            pool.get()
                .await
                .unwrap()
                .query_drop(OLD_TABLE.replace("TIMESTAMP", "DATETIME(6)"))
                .await
                .unwrap();
            let db = build_db_in_mysql(
                "compat",
                &store,
                &database,
                Migrations::default().with("mysql", Vec::new(), Vec::new()),
                None,
            )
            .await
            .unwrap();
            assert_eq!(
                db.compat().await.unwrap().floor,
                Version::default(),
                "{var}"
            );
        }
    }
}
