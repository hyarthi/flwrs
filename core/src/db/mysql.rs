//! A database in a MySQL / MariaDB store: the store's pool, for the
//! feature's own database (`[db.<name>] schema`, default `flwrs_<name>`),
//! and the migrator's target. Migrations run on a connection of their own,
//! working in the database (so the scripts name tables plainly), under a
//! named lock (`GET_LOCK`), so servers sharing it never migrate at once.
//!
//! MySQL commits each schema change (DDL) on its own, so a migration script
//! isn't one transaction there: a script that fails halfway leaves what it
//! did, recorded as failed. Scripts are written to be safe to run again
//! (`IF NOT EXISTS`) where that matters.

use crate::db::DbError;
use crate::db::migrations::{MigrationDef, Version};
use crate::db::migrator::{MigrationState, Target};
use crate::mysql::{Conn, Pool, Queryable};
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
    /// The last migration this build has for it.
    pub(crate) known: Version,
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
    let known = up
        .iter()
        .map(MigrationDef::version)
        .max()
        .unwrap_or_default();
    let mut conn = crate::mysql::open_direct(store, database).await?;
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
    drop(target);
    Ok(Database {
        pool: crate::mysql::open(store, database).await?,
        schema: database.to_string(),
        known,
    })
}

impl Database {
    /// The migrator's view of it on a pooled connection (no lock: reads).
    pub(crate) async fn target(&self) -> Result<MysqlTarget, DbError> {
        let conn = self.pool.get().await?;
        Ok(MysqlTarget {
            id: self.schema.clone(),
            conn: Mutex::new(conn),
        })
    }
}

/// The migrator's view of the database: one connection (holding the lock,
/// to migrate).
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

impl MysqlTarget {
    /// The highest completed migration's version (`filter`: more conditions).
    async fn highest(&self, filter: &str) -> Result<Version, DbError> {
        let row: Option<(i64, i64, i64, i64)> = self
            .conn
            .lock()
            .await
            .exec_first(
                format!(
                    "SELECT version_major, version_minor, version_patch, build_number \
                     FROM ~.migrations WHERE state = ?{filter} \
                     ORDER BY version_major DESC, version_minor DESC, version_patch DESC, build_number DESC \
                     LIMIT 1"
                ),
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
}

impl Target for MysqlTarget {
    fn id(&self) -> &str {
        &self.id
    }

    async fn init(&self) -> Result<(), DbError> {
        let file = MigrationDefs::get("migrator.sql").ok_or(DbError::MigratorNoFile)?;
        let script = str::from_utf8(file.data.as_ref())?;
        let mut conn = self.conn.lock().await;
        conn.query_drop(script).await.map_err(my)?;
        // Tables made before the column existed (MySQL has no ADD COLUMN IF NOT EXISTS).
        let has: Option<i64> = conn
            .query_first(
                "SELECT COUNT(*) FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = DATABASE() \
                 AND TABLE_NAME = 'migrations' AND COLUMN_NAME = 'breaking'",
            )
            .await
            .map_err(my)?;
        if has == Some(0) {
            conn.query_drop("ALTER TABLE migrations ADD COLUMN breaking BIGINT NOT NULL DEFAULT 0")
                .await
                .map_err(my)?;
        }
        Ok(())
    }

    async fn current_version(&self) -> Result<Version, DbError> {
        self.highest("").await
    }

    async fn compat_floor(&self) -> Result<Version, DbError> {
        self.highest(" AND breaking = 1").await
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
                 file_name, file_hash, start_time, state, breaking) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON DUPLICATE KEY UPDATE file_name = VALUES(file_name), file_hash = VALUES(file_hash), \
                 start_time = VALUES(start_time), finish_time = NULL, state = VALUES(state), \
                 breaking = VALUES(breaking)",
            (
                key.0,
                key.1,
                key.2,
                key.3,
                &migration.file_name,
                &migration.file_hash,
                now(),
                MigrationState::Started as i64,
                i64::from(migration.breaking),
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
