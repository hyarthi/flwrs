//! The migrator every backend shares: which migrations to run, in which
//! order, and rolling a failed upgrade back. Each backend is a [`Target`]
//! (its `migrations` table, and running one script in a transaction).

use crate::db::DbError;
use crate::db::migrations::{MigrationDef, Version};

/// A migration's state in the `migrations` table (stored as its number).
#[derive(Clone, Copy, Eq, PartialEq, Debug)]
#[allow(dead_code)] // `None` is the table's "never ran", not written by this code
pub(crate) enum MigrationState {
    None = 0,
    Started = 1,
    Done = 2,
    Error = 3,
    Rollback = 4,
}

/// A database the migrator works on.
pub(crate) trait Target {
    /// Its name, for logs.
    fn id(&self) -> &str;

    /// Creates the `migrations` table if it's missing.
    async fn init(&self) -> Result<(), DbError>;

    /// Highest version whose migration completed successfully, or `0.0.0-0`.
    async fn current_version(&self) -> Result<Version, DbError>;

    /// The schema's compatibility floor: the highest version whose
    /// completed migration was breaking, or `0.0.0-0`.
    async fn compat_floor(&self) -> Result<Version, DbError>;

    /// Runs one script in a transaction and records the outcome (`state` on
    /// success, `Error` on failure).
    async fn run_migration(
        &self,
        migration: &MigrationDef,
        state: MigrationState,
    ) -> Result<(), DbError>;
}

/// Whether a binary whose migrations end at `known` may work on a schema at
/// `current` with compatibility floor `floor`: refused below the floor; a
/// newer schema above it is used as it is (an instance of a newer version
/// migrated it; its changes are expand-only).
pub(crate) fn check_compatible(
    database: &str,
    known: Version,
    current: Version,
    floor: Version,
) -> Result<(), DbError> {
    if known < floor {
        return Err(DbError::Incompatible {
            database: database.to_string(),
            known,
            current,
            floor,
        });
    }
    if current > known {
        log::info!(
            "Migrator [{database}]: the schema is at [{current}], newer than this build's \
             [{known}] (compatible from [{floor}]): used as it is."
        );
    }
    Ok(())
}

/// Applies versioned migrations and records them in the `migrations` table.
///
/// Each migration runs in its own transaction, so a failed migration leaves no
/// partial changes. If an upgrade fails, the migrations already applied in that
/// run are rolled back with their `down` scripts.
pub(crate) struct Migrator {
    /// Sorted ascending by version.
    up_migrations: Vec<MigrationDef>,
    /// Sorted descending by version.
    down_migrations: Vec<MigrationDef>,
    max_version: Version,
}

impl Migrator {
    pub(crate) async fn new(
        db: &impl Target,
        mut up_migrations: Vec<MigrationDef>,
        mut down_migrations: Vec<MigrationDef>,
    ) -> Result<Self, DbError> {
        let database = db.id();
        log::debug!("Creating new database migrator for [{database}].");
        log::trace!("Migrator [{database}]: establishing base migrator tables.");
        db.init().await?;

        up_migrations.sort_by_key(MigrationDef::version);
        down_migrations.sort_by_key(|m| std::cmp::Reverse(m.version()));
        if log::log_enabled!(log::Level::Trace) {
            for migration in &up_migrations {
                log::trace!(
                    "Migrator [{database}]: UP migration found {}",
                    migration.version()
                );
            }
            for migration in &down_migrations {
                log::trace!(
                    "Migrator [{database}]: DOWN migration found {}",
                    migration.version()
                );
            }
        }

        let max_version = up_migrations
            .last()
            .map(MigrationDef::version)
            .unwrap_or_default();
        check_compatible(
            database,
            max_version,
            db.current_version().await?,
            db.compat_floor().await?,
        )?;
        log::debug!("Migrator for database [{database}] created.");

        Ok(Self {
            up_migrations,
            down_migrations,
            max_version,
        })
    }

    #[cfg(test)]
    pub(crate) async fn current_version(&self, db: &impl Target) -> Result<Version, DbError> {
        db.current_version().await
    }

    /// Migrates up to `target_version` (default: the latest available).
    pub(crate) async fn migrate_up(
        &self,
        db: &impl Target,
        target_version: Option<Version>,
    ) -> Result<(), DbError> {
        let database = db.id();
        let target = target_version.unwrap_or(self.max_version);
        log::debug!("Migrator [{database}]: migrating UP to [{target}].");

        let base_version = db.current_version().await?;
        log::trace!("Migrator [{database}]: current schema version: [{base_version}]");

        let pending: Vec<&MigrationDef> = self
            .up_migrations
            .iter()
            .filter(|m| m.version() > base_version && m.version() <= target)
            .collect();
        if pending.is_empty() {
            log::debug!("Migrator [{database}]: DB schema is up to date.");
            return Ok(());
        }

        for migration in pending {
            let version = migration.version();
            log::trace!("Migrator [{database}]: migrating UP to [{version}].");
            if let Err(e) = db.run_migration(migration, MigrationState::Done).await {
                log::error!("Migrator [{database}]: failed to migrate to version [{version}]: {e}");
                log::warn!(
                    "Migrator [{database}]: rolling back to initial version: [{base_version}]."
                );
                if let Err(rollback_err) = self.migrate_down(db, base_version).await {
                    log::error!("Migrator [{database}]: rollback failed: {rollback_err}");
                }
                return Err(e);
            }
            log::trace!("Migrator [{database}]: migration UP to [{version}]: success.");
        }

        Ok(())
    }

    /// Rolls back completed migrations newer than `target_version`, newest first.
    pub(crate) async fn migrate_down(
        &self,
        db: &impl Target,
        target_version: Version,
    ) -> Result<(), DbError> {
        let database = db.id();
        log::debug!("Migrator [{database}]: migrating DOWN to [{target_version}].");

        let current = db.current_version().await?;
        log::trace!("Migrator [{database}]: current schema version: [{current}]");

        let pending: Vec<&MigrationDef> = self
            .down_migrations
            .iter()
            .filter(|m| m.version() > target_version && m.version() <= current)
            .collect();
        if pending.is_empty() {
            log::debug!("Migrator [{database}]: nothing to roll back.");
            return Ok(());
        }

        for migration in pending {
            let version = migration.version();
            log::trace!("Migrator [{database}]: migrating DOWN from [{version}].");
            if let Err(e) = db.run_migration(migration, MigrationState::Rollback).await {
                log::error!(
                    "Migrator [{database}]: failed to roll back version [{version}]: {e}. \
                     Cancelling rollback; the database stays at [{version}]."
                );
                return Err(e);
            }
            log::trace!("Migrator [{database}]: migration DOWN from [{version}]: success.");
        }

        Ok(())
    }
}
