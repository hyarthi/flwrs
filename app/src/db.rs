use crate::storage::MainStore;
use crate::storage::sqlite::SqliteMain;
use flwrs_core::db::migrations::MigrationDef;
use flwrs_core::db::{Database, DbError, Migrations, build_db};
use rust_embed::Embed;
use std::sync::Arc;
use tokio::sync::OnceCell;

#[derive(Embed)]
#[folder = "resources/migrations/sqlite/main/"]
struct SqliteMigrations;

#[derive(Embed)]
#[folder = "resources/migrations/postgres/main/"]
struct PostgresMigrations;

#[derive(Embed)]
#[folder = "resources/migrations/mysql/main/"]
struct MysqlMigrations;

static DB: OnceCell<Arc<dyn MainStore>> = OnceCell::const_new();
/// The main database as the core layer opened it (its schema's state).
static MAIN: std::sync::OnceLock<Database> = std::sync::OnceLock::new();

/// The main database (`[db.main]`, in the store it names), set up (migrated)
/// on first use. The process stops if it can't be.
pub(crate) async fn main_db() -> &'static dyn MainStore {
    DB.get_or_init(|| async {
        let db = match build_main_db().await {
            Ok(d) => d,
            Err(e) => {
                log::error!("Error: failed to initialise main DB: {e}");
                std::process::exit(1);
            }
        };
        let store = store_of(&db);
        let _ = MAIN.set(db);
        store
    })
    .await
    .as_ref()
}

/// The main database as the core layer opened it, once [`main_db`] has.
pub(crate) fn main_database() -> Option<&'static Database> {
    MAIN.get()
}

/// Where the main database's schema stands for this build (rolling
/// upgrades: a newer instance may have migrated it); `None` before it's open.
#[cfg_attr(
    not(feature = "cluster"),
    allow(dead_code, reason = "checked while running in cluster mode")
)]
pub(crate) async fn main_compat() -> Option<Result<flwrs_core::db::Compat, DbError>> {
    Some(MAIN.get()?.compat().await)
}

/// The storage traits over a database the core layer opened.
fn store_of(db: &Database) -> Arc<dyn MainStore> {
    match db {
        Database::SQLite(db) => Arc::new(SqliteMain::new(db.pool.clone())),
        #[cfg(feature = "postgres")]
        Database::Postgres(db) => {
            Arc::new(crate::storage::postgres::PostgresMain::new(db.pool.clone()))
        }
        #[cfg(feature = "mysql")]
        Database::Mysql(db) => Arc::new(crate::storage::mysql::MysqlMain::new(db.pool.clone())),
    }
}

async fn build_main_db() -> Result<Database, DbError> {
    build_db("main", migrations()?, None).await
}

/// A chain's migrations (`suffix`: `.up.sql` or `.down.sql`).
fn load<E: Embed>(suffix: &str) -> Result<Vec<MigrationDef>, DbError> {
    E::iter()
        .filter(|file_name| file_name.ends_with(suffix))
        .map(|file_name| {
            let file = E::get(file_name.as_ref()).expect("embedded file listed");
            MigrationDef::new(file_name.to_string(), file)
        })
        .collect()
}

/// The main DB's embedded migrations, per backend.
fn migrations() -> Result<Migrations, DbError> {
    Ok(Migrations::default()
        .with(
            "sqlite",
            load::<SqliteMigrations>(".up.sql")?,
            load::<SqliteMigrations>(".down.sql")?,
        )
        .with(
            "postgres",
            load::<PostgresMigrations>(".up.sql")?,
            load::<PostgresMigrations>(".down.sql")?,
        )
        .with(
            "mysql",
            load::<MysqlMigrations>(".up.sql")?,
            load::<MysqlMigrations>(".down.sql")?,
        ))
}

#[cfg(feature = "cluster")]
#[derive(Embed)]
#[folder = "resources/migrations/postgres/cluster/"]
struct PostgresClusterMigrations;

#[cfg(feature = "cluster")]
#[derive(Embed)]
#[folder = "resources/migrations/mysql/cluster/"]
struct MysqlClusterMigrations;

/// The cluster DB's embedded migrations (`[db.cluster]`, cluster mode only):
/// Postgres and MySQL / MariaDB, no SQLite chain (cluster mode refuses SQLite).
#[cfg(feature = "cluster")]
pub(crate) fn cluster_migrations() -> Result<Migrations, DbError> {
    Ok(Migrations::default()
        .with(
            "postgres",
            load::<PostgresClusterMigrations>(".up.sql")?,
            load::<PostgresClusterMigrations>(".down.sql")?,
        )
        .with(
            "mysql",
            load::<MysqlClusterMigrations>(".up.sql")?,
            load::<MysqlClusterMigrations>(".down.sql")?,
        ))
}

/// A fully migrated main DB for tests: a fresh SQLite file at `path`, or,
/// with `FLWRS_TEST_MAIN_DB=postgres`, a fresh schema on the Postgres server
/// `FLWRS_TEST_POSTGRES` names, or with `FLWRS_TEST_MAIN_DB=mysql` /
/// `mariadb` a fresh database on the server `FLWRS_TEST_MYSQL` /
/// `FLWRS_TEST_MARIADB` names (so the whole suite runs on any). Leaked so it
/// can be handed to services that expect `&'static dyn MainStore`; the
/// schema or database goes when the returned clean-up is dropped (keep it
/// for the test's length).
#[cfg(test)]
pub(crate) async fn test_db(
    path: &std::path::Path,
) -> (&'static dyn MainStore, flwrs_core::testing::Cleanup) {
    #[cfg(feature = "mysql")]
    if let Ok(which @ ("mysql" | "mariadb")) = std::env::var("FLWRS_TEST_MAIN_DB").as_deref() {
        let var = format!("FLWRS_TEST_{}", which.to_ascii_uppercase());
        let store = flwrs_core::mysql::test_store_from(&var)
            .unwrap_or_else(|| panic!("FLWRS_TEST_MAIN_DB={which} needs {var}"));
        let (database, cleanup) = flwrs_core::mysql::test_database(&store);
        let db = flwrs_core::db::build_db_in_mysql(
            "main",
            &store,
            &database,
            migrations().unwrap(),
            None,
        )
        .await
        .unwrap();
        let store: &'static Arc<dyn MainStore> = Box::leak(Box::new(store_of(&db)));
        return (store.as_ref(), cleanup);
    }
    #[cfg(feature = "postgres")]
    if std::env::var("FLWRS_TEST_MAIN_DB").as_deref() == Ok("postgres") {
        let store = flwrs_core::postgres::test_store()
            .expect("FLWRS_TEST_MAIN_DB=postgres needs FLWRS_TEST_POSTGRES");
        let (schema, cleanup) = flwrs_core::postgres::test_schema(&store);
        let db = flwrs_core::db::build_db_in_postgres(
            "main",
            &store,
            &schema,
            migrations().unwrap(),
            None,
        )
        .await
        .unwrap();
        let store: &'static Arc<dyn MainStore> = Box::leak(Box::new(store_of(&db)));
        return (store.as_ref(), cleanup);
    }
    (
        test_sqlite_db(path).await,
        flwrs_core::testing::Cleanup::none(),
    )
}

/// Tests: a fresh, migrated main database on SQLite (at `path`) and on
/// every database server the test variables name (`FLWRS_TEST_POSTGRES`,
/// `FLWRS_TEST_MYSQL`, `FLWRS_TEST_MARIADB`), each with its clean-up.
#[cfg(test)]
pub(crate) async fn test_databases(
    path: &std::path::Path,
) -> Vec<(&'static str, Database, flwrs_core::testing::Cleanup)> {
    #[cfg_attr(
        not(any(feature = "postgres", feature = "mysql")),
        allow(unused_mut, reason = "only database servers add to it")
    )]
    let mut out = vec![(
        "sqlite",
        flwrs_core::db::build_db_at("main", &path.to_string_lossy(), migrations().unwrap(), None)
            .await
            .unwrap(),
        flwrs_core::testing::Cleanup::none(),
    )];
    #[cfg(feature = "postgres")]
    if let Some(store) = flwrs_core::postgres::test_store() {
        let (schema, cleanup) = flwrs_core::postgres::test_schema(&store);
        let db = flwrs_core::db::build_db_in_postgres(
            "main",
            &store,
            &schema,
            migrations().unwrap(),
            None,
        )
        .await
        .unwrap();
        out.push(("postgres", db, cleanup));
    }
    #[cfg(feature = "mysql")]
    for (label, var) in [
        ("mysql", "FLWRS_TEST_MYSQL"),
        ("mariadb", "FLWRS_TEST_MARIADB"),
    ] {
        let Some(store) = flwrs_core::mysql::test_store_from(var) else {
            continue;
        };
        let (database, cleanup) = flwrs_core::mysql::test_database(&store);
        let db = flwrs_core::db::build_db_in_mysql(
            "main",
            &store,
            &database,
            migrations().unwrap(),
            None,
        )
        .await
        .unwrap();
        out.push((label, db, cleanup));
    }
    out
}

/// [`test_db`] in SQLite, whatever the tests run on (SQLite-only tests).
#[cfg(test)]
pub(crate) async fn test_sqlite_db(path: &std::path::Path) -> &'static dyn MainStore {
    let db =
        flwrs_core::db::build_db_at("main", &path.to_string_lossy(), migrations().unwrap(), None)
            .await
            .unwrap();
    let store: &'static Arc<dyn MainStore> = Box::leak(Box::new(store_of(&db)));
    store.as_ref()
}
