//! A database in a MySQL / MariaDB store: a pool working in the feature's
//! own database (`[db.<name>] schema`, default `flwrs_<name>`), and the
//! migrator's target. Migrations run under a named lock (`GET_LOCK`), so
//! servers sharing the database never migrate at once.
//!
//! MySQL commits each schema change (DDL) on its own, so a migration script
//! isn't one transaction there: a script that fails halfway leaves what it
//! did, recorded as failed. Scripts are written to be safe to run again
//! (`IF NOT EXISTS`) where that matters.

use crate::db::DbError;
use crate::db::migrations::{MigrationDef, Version};
use crate::db::migrator::{MigrationState, Target};
use crate::mysql::Pool;
use crate::mysql::mysql_async::Conn;
use crate::mysql::mysql_async::prelude::Queryable;
use crate::store::{MysqlStore, StoreError};
use rust_embed::Embed;
use std::str;
use tokio::sync::Mutex;

#[derive(Embed)]
#[folder = "resources/migrations/mysql/"]
struct MigrationDefs;

pub struct Database {
    pub pool: Pool,
    pub schema: String,
}

/// Opens `name` in `database` of `store` and migrates it (see `db::build_db`).
pub(crate) async fn build_db(
    name: &str,
    store: &MysqlStore,
    database: &str,
    up: Vec<MigrationDef>,
    down: Vec<MigrationDef>,
    schema_version: Option<Version>,
) -> Result<Database, DbError> {
    let pool = crate::mysql::open(store, database).await?;
    let mut conn = pool.get().await?;
    let lock = format!("flwrs-migrate:{database}");
    // Waits as long as another server migrates (a day at most).
    let got: Option<i64> = conn
        .exec_first("SELECT GET_LOCK(?, 86400)", (&lock,))
        .await
        .map_err(StoreError::from)?;
    if got != Some(1) {
        return Err(StoreError::Unavailable(format!("the lock {lock} wasn't granted")).into());
    }
    let target = MysqlTarget {
        id: name.to_string(),
        conn: Mutex::new(conn),
    };
    let migrated = async {
        let migrator = crate::db::migrator::Migrator::new(&target, up, down).await?;
        migrator.migrate_up(&target, schema_version).await
    }
    .await;
    let unlocked = target
        .conn
        .lock()
        .await
        .exec_drop("SELECT RELEASE_LOCK(?)", (&lock,))
        .await;
    migrated?;
    unlocked.map_err(StoreError::from)?;
    Ok(Database {
        pool,
        schema: database.to_string(),
    })
}

/// The migrator's view of the database: one connection, holding the lock.
pub(crate) struct MysqlTarget {
    id: String,
    conn: Mutex<Conn>,
}

fn my(e: crate::mysql::mysql_async::Error) -> DbError {
    DbError::Store(e.into())
}

fn now() -> chrono::NaiveDateTime {
    chrono::Utc::now().naive_utc()
}

impl Target for MysqlTarget {
    fn id(&self) -> &str {
        &self.id
    }

    async fn init(&self) -> Result<(), DbError> {
        let file = MigrationDefs::get("migrator.sql").ok_or(DbError::MigratorNoFile)?;
        let script = str::from_utf8(file.data.as_ref())?;
        self.conn.lock().await.query_drop(script).await.map_err(my)
    }

    async fn current_version(&self) -> Result<Version, DbError> {
        let row: Option<(i64, i64, i64, i64)> = self
            .conn
            .lock()
            .await
            .exec_first(
                "SELECT version_major, version_minor, version_patch, build_number \
                 FROM migrations WHERE state = ? \
                 ORDER BY version_major DESC, version_minor DESC, version_patch DESC, build_number DESC \
                 LIMIT 1",
                (MigrationState::Done as i64,),
            )
            .await
            .map_err(my)?;
        let Some((major, minor, patch, build)) = row else {
            return Ok(Version::default());
        };
        let part = |n: i64| -> Result<u32, DbError> {
            u32::try_from(n).map_err(|_| DbError::MigrationMalformed(format!("version part {n}")))
        };
        Ok(Version {
            major: part(major)?,
            minor: part(minor)?,
            patch: part(patch)?,
            build_number: part(build)?,
        })
    }

    async fn run_migration(
        &self,
        migration: &MigrationDef,
        state: MigrationState,
    ) -> Result<(), DbError> {
        let database = &self.id;
        let version = migration.version();
        let mut conn = self.conn.lock().await;
        log::trace!("Migrator [{database}]: [{version}]: recording start.");
        let key = (
            i64::from(version.major),
            i64::from(version.minor),
            i64::from(version.patch),
            i64::from(version.build_number),
        );
        conn.exec_drop(
            "INSERT INTO migrations (version_major, version_minor, version_patch, build_number, \
                 file_name, file_hash, start_time, state) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
             ON DUPLICATE KEY UPDATE file_name = VALUES(file_name), file_hash = VALUES(file_hash), \
                 start_time = VALUES(start_time), finish_time = NULL, state = VALUES(state)",
            (
                key.0,
                key.1,
                key.2,
                key.3,
                &migration.file_name,
                &migration.file_hash,
                now(),
                MigrationState::Started as i64,
            ),
        )
        .await
        .map_err(my)?;
        let script = str::from_utf8(migration.data.as_ref())?;

        log::trace!("Migrator [{database}]: [{version}]: running script.");
        // Migration scripts are embedded in the binary, so they're trusted.
        // Schema changes commit on their own; the rest of the script runs
        // in a transaction with them where it can.
        let applied = async {
            conn.query_drop("START TRANSACTION").await?;
            conn.query_drop(script).await?;
            conn.query_drop("COMMIT").await
        }
        .await;
        let finished = match &applied {
            Ok(()) => state,
            Err(_) => {
                let _ = conn.query_drop("ROLLBACK").await;
                MigrationState::Error
            }
        };
        conn.exec_drop(
            "UPDATE migrations SET state = ?, finish_time = ? \
             WHERE version_major = ? AND version_minor = ? AND version_patch = ? AND build_number = ?",
            (finished as i64, now(), key.0, key.1, key.2, key.3),
        )
        .await
        .map_err(my)?;
        applied.map_err(my)
    }
}
