//! A database in a Postgres store: the store's pool, for the database's
//! schema (`[db.<name>] schema`, default `flwrs_<name>`), and the migrator's
//! target. Migrations run on a connection of their own, working in the
//! schema (so the scripts name tables plainly), under a session advisory
//! lock, so servers sharing the schema never migrate at once.

use crate::db::DbError;
use crate::db::migrations::{MigrationDef, Version};
use crate::db::migrator::{MigrationState, Target};
use crate::postgres::{Client, GenericClient, Pool};
use crate::store::{PostgresStore, StoreError};
use chrono::Local;
use rust_embed::Embed;
use std::str;
use tokio::sync::Mutex;

/// Held while migrating (session-scoped: released by [`unlock`]).
const MIGRATE_LOCK: &str =
    "SELECT pg_advisory_lock(hashtextextended('flwrs-migrate:' || current_schema(), 0))";
const MIGRATE_UNLOCK: &str =
    "SELECT pg_advisory_unlock(hashtextextended('flwrs-migrate:' || current_schema(), 0))";

#[derive(Embed)]
#[folder = "resources/migrations/postgres/"]
struct MigrationDefs;

pub struct Database {
    pub pool: Pool,
    pub schema: String,
    /// The last migration this build has for it.
    pub(crate) known: Version,
}

/// The default schema of database `name`.
pub(crate) fn default_schema(name: &str) -> String {
    format!("flwrs_{name}")
}

/// Opens `name` in `schema` of `store` and migrates it (see `db::build_db`).
pub(crate) async fn build_db(
    name: &str,
    store: &PostgresStore,
    schema: &str,
    up: Vec<MigrationDef>,
    down: Vec<MigrationDef>,
    schema_version: Option<Version>,
) -> Result<Database, DbError> {
    let known = up
        .iter()
        .map(MigrationDef::version)
        .max()
        .unwrap_or_default();
    let client = crate::postgres::open_direct(store, schema).await?;
    client
        .batch_execute(MIGRATE_LOCK)
        .await
        .map_err(StoreError::from)?;
    let target = PgTarget {
        id: name.to_string(),
        client: Mutex::new(client),
    };
    let migrated = async {
        let migrator = crate::db::migrator::Migrator::new(&target, up, down).await?;
        migrator.migrate_up(&target, schema_version).await
    }
    .await;
    // Released either way (closing the connection would too, a moment later).
    let unlocked = target
        .client
        .lock()
        .await
        .batch_execute(MIGRATE_UNLOCK)
        .await;
    migrated?;
    unlocked.map_err(StoreError::from)?;
    drop(target);
    Ok(Database {
        pool: crate::postgres::open(store, schema).await?,
        schema: schema.to_string(),
        known,
    })
}

impl Database {
    /// The migrator's view of it on a pooled connection (no lock: reads).
    pub(crate) async fn target(&self) -> Result<PgTarget, DbError> {
        let client = self.pool.get().await?;
        Ok(PgTarget {
            id: self.schema.clone(),
            client: Mutex::new(client),
        })
    }
}

/// The migrator's view of the database: one connection (holding the lock,
/// to migrate).
pub(crate) struct PgTarget {
    id: String,
    client: Mutex<Client>,
}

fn pg(e: crate::postgres::tokio_postgres::Error) -> DbError {
    DbError::Store(e.into())
}

fn version_part(n: u32) -> i64 {
    i64::from(n)
}

impl PgTarget {
    /// The highest completed migration's version (`filter`: more conditions).
    async fn highest(&self, filter: &str) -> Result<Version, DbError> {
        let row = self
            .client
            .lock()
            .await
            .query_opt(
                &format!(
                    "SELECT version_major, version_minor, version_patch, build_number \
                     FROM ~.migrations WHERE state = $1{filter} \
                     ORDER BY version_major DESC, version_minor DESC, version_patch DESC, build_number DESC \
                     LIMIT 1"
                ),
                &[&(MigrationState::Done as i64)],
            )
            .await
            .map_err(pg)?;
        let Some(row) = row else {
            return Ok(Version::default());
        };
        let part = |i: usize| -> Result<u32, DbError> {
            let n: i64 = row.try_get(i).map_err(pg)?;
            u32::try_from(n).map_err(|_| DbError::MigrationMalformed(format!("version part {n}")))
        };
        Ok(Version {
            major: part(0)?,
            minor: part(1)?,
            patch: part(2)?,
            build_number: part(3)?,
        })
    }
}

impl Target for PgTarget {
    fn id(&self) -> &str {
        &self.id
    }

    async fn init(&self) -> Result<(), DbError> {
        let file = MigrationDefs::get("migrator.sql").ok_or(DbError::MigratorNoFile)?;
        let script = str::from_utf8(file.data.as_ref())?;
        self.client
            .lock()
            .await
            .batch_execute(script)
            .await
            .map_err(pg)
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
        let mut client = self.client.lock().await;
        log::trace!("Migrator [{database}]: [{version}]: recording start.");
        let id: i64 = client
            .query_one(
                "INSERT INTO migrations (version_major, version_minor, version_patch, build_number, \
                     file_name, file_hash, start_time, state, breaking) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
                 ON CONFLICT (version_major, version_minor, version_patch, build_number) \
                 DO UPDATE SET file_name = $5, file_hash = $6, start_time = $7, finish_time = NULL, state = $8, breaking = $9 \
                 RETURNING id",
                &[
                    &version_part(version.major),
                    &version_part(version.minor),
                    &version_part(version.patch),
                    &version_part(version.build_number),
                    &migration.file_name,
                    &migration.file_hash,
                    &Local::now(),
                    &(MigrationState::Started as i64),
                    &i64::from(migration.breaking),
                ],
            )
            .await
            .map_err(pg)?
            .get(0);
        let script = str::from_utf8(migration.data.as_ref())?;

        log::trace!("Migrator [{database}]: [{version}]: running script.");
        let applied = async {
            let tx = client.transaction().await?;
            // Migration scripts are embedded in the binary, so they're trusted.
            tx.batch_execute(script).await?;
            tx.execute(
                "UPDATE migrations SET state = $1, finish_time = $2 WHERE id = $3",
                &[&(state as i64), &Local::now(), &id],
            )
            .await?;
            tx.commit().await
        }
        .await;
        match applied {
            Ok(()) => Ok(()),
            Err(e) => {
                client
                    .execute(
                        "UPDATE migrations SET state = $1, finish_time = $2 WHERE id = $3",
                        &[&(MigrationState::Error as i64), &Local::now(), &id],
                    )
                    .await
                    .map_err(pg)?;
                Err(pg(e))
            }
        }
    }
}
