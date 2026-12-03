use crate::storage::MainStore;
use crate::storage::sqlite::SqliteMain;
use flwrs_core::db::migrations::MigrationDef;
use flwrs_core::db::{Database, DbError, Migrations, build_db};
use rust_embed::Embed;
use std::sync::Arc;
use tokio::sync::OnceCell;

#[derive(Embed)]
#[folder = "resources/migrations/sqlite/main/"]
struct MigrationDefs;

static DB: OnceCell<Arc<dyn MainStore>> = OnceCell::const_new();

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
        store_of(db)
    })
    .await
    .as_ref()
}

/// The storage traits over a database the core layer opened.
fn store_of(db: Database) -> Arc<dyn MainStore> {
    match db {
        Database::SQLite(db) => Arc::new(SqliteMain::new(db.delegate)),
    }
}

async fn build_main_db() -> Result<Database, DbError> {
    build_db("main", migrations()?, None).await
}

/// The main DB's embedded migrations, per backend (SQLite only so far).
fn migrations() -> Result<Migrations, DbError> {
    let load = |suffix: &str| -> Result<Vec<MigrationDef>, DbError> {
        MigrationDefs::iter()
            .filter(|file_name| file_name.ends_with(suffix))
            .map(|file_name| {
                let file = MigrationDefs::get(file_name.as_ref()).expect("embedded file listed");
                MigrationDef::new(file_name.to_string(), file)
            })
            .collect()
    };
    Ok(Migrations::default().with("sqlite", load(".up.sql")?, load(".down.sql")?))
}

/// A fully migrated main DB in a fresh SQLite file, for tests. Leaked so it
/// can be handed to services that expect `&'static dyn MainStore`.
#[cfg(test)]
pub(crate) async fn test_db(path: &std::path::Path) -> &'static dyn MainStore {
    let db =
        flwrs_core::db::build_db_at("main", &path.to_string_lossy(), migrations().unwrap(), None)
            .await
            .unwrap();
    let store: &'static Arc<dyn MainStore> = Box::leak(Box::new(store_of(db)));
    store.as_ref()
}
