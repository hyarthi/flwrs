use crate::config;
use crate::config::main_config;
use crate::db::DbError;
use crate::db::migrations::{MigrationDef, Version};
use crate::db::migrator::{MigrationState, Target};
use crate::sqlite::{OptionalRow, Options, Pool, SqlTime};
use chrono::Local;
use rusqlite::params;
use rust_embed::Embed;
use serde::{Deserialize, Serialize};
use std::str;

/// `[db.<name>]`: a database (`main`; `cluster` in cluster mode).
#[derive(Deserialize, Serialize, Default, Clone, Debug, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DbConfig {
    /// The store holding this database (`[stores.<name>]`; default `sqlite`,
    /// the built-in one; for `cluster`, the main database's store).
    pub(crate) store: Option<String>,
    /// For file stores: the SQLite file (default `<name>.db`; relative to the
    /// store's `dir`); parent folders are created.
    filename: Option<String>,
    /// For Postgres stores: the schema holding its tables; MySQL stores: the
    /// database (default `flwrs_<name>`; created if missing). Lowercase
    /// letters, digits, `_`.
    pub(crate) schema: Option<String>,
}

impl DbConfig {
    /// A config for a database file at `filename`, bypassing the main config.
    pub(crate) fn at(filename: &str) -> Self {
        Self {
            store: None,
            filename: Some(filename.to_string()),
            schema: None,
        }
    }

    /// The file this database has in `store`.
    pub(crate) fn placed(self, name: &str, store: &crate::store::SqliteStore) -> Self {
        let file = self.filename.unwrap_or_else(|| format!("{name}.db"));
        Self {
            store: self.store,
            schema: self.schema,
            filename: Some(
                store
                    .resolve(std::path::Path::new(&file))
                    .to_string_lossy()
                    .into_owned(),
            ),
        }
    }

    /// Reads `[db.<name>]` from the main config. The file defaults to `<name>.db`.
    pub fn read(name: &str) -> Self {
        let config: DbConfig =
            config::read_struct(main_config(), &["db".to_string(), name.to_string()])
                .unwrap_or_default();
        Self {
            store: config.store,
            filename: Some(config.filename.unwrap_or_else(|| format!("{name}.db"))),
            schema: config.schema,
        }
    }
}

pub struct Database {
    id: String,
    pub pool: Pool,
    /// The last migration this build has for it.
    pub(crate) known: Version,
}

pub async fn build_db(name: &str, config: DbConfig) -> Result<Database, DbError> {
    let filename = config.filename.unwrap_or_else(|| format!("{name}.db"));
    // SQLite creates the file but not its folder (e.g. `.data/main.db` on a fresh checkout).
    if let Some(parent) = std::path::Path::new(&filename).parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(DbError::CreateDir)?;
    }
    let pool = Pool::open(
        Options::new(filename)
            .create_if_missing(true)
            .auto_vacuum_incremental(true)
            // WAL: readers (e.g. the director loading a scene) don't block a
            // writer, and a writer doesn't block readers.
            .wal(true)
            .busy_timeout(std::time::Duration::from_secs(5)),
    )
    .await?;

    Ok(Database {
        id: name.to_string(),
        pool,
        known: Version::default(),
    })
}

#[derive(Embed)]
#[folder = "resources/migrations/sqlite/"]
struct MigrationDefs;

const FLOOR_QUERY_SQLITE: &str = "SELECT version_major, version_minor, version_patch, build_number \
     FROM migrations WHERE state = ?1 AND breaking = 1 \
     ORDER BY version_major DESC, version_minor DESC, version_patch DESC, build_number DESC \
     LIMIT 1";

/// SQLite stores a migration's state as its number.
struct State(MigrationState);

impl rusqlite::ToSql for State {
    fn to_sql(&self, a: rusqlite::types::Assign) -> rusqlite::Result<()> {
        a.assign_int(self.0 as i64)
    }
}

impl Target for Database {
    fn id(&self) -> &str {
        &self.id
    }

    async fn init(&self) -> Result<(), DbError> {
        let migrations_file = MigrationDefs::get("migrator.sql").ok_or(DbError::MigratorNoFile)?;
        let script = str::from_utf8(migrations_file.data.as_ref())?.to_string();
        self.pool
            .call(move |c| {
                c.execute_batch(&script)?;
                // Tables made before the column existed.
                let has: bool = c.query_row(
                    "SELECT count(*) > 0 FROM pragma_table_info('migrations') WHERE name = 'breaking'",
                    [],
                    |r| r.get(0),
                )?;
                if !has {
                    c.execute_batch(
                        "ALTER TABLE migrations ADD COLUMN breaking INTEGER NOT NULL DEFAULT 0",
                    )?;
                }
                Ok(())
            })
            .await?;
        Ok(())
    }

    async fn compat_floor(&self) -> Result<Version, DbError> {
        let row = self
            .pool
            .call(|c| {
                c.query_row(FLOOR_QUERY_SQLITE, [State(MigrationState::Done)], |r| {
                    Ok(Version {
                        major: r.get(0)?,
                        minor: r.get(1)?,
                        patch: r.get(2)?,
                        build_number: r.get(3)?,
                    })
                })
                .optional()
            })
            .await?;
        Ok(row.unwrap_or_default())
    }

    /// Highest version whose migration completed successfully, or `0.0.0-0`.
    async fn current_version(&self) -> Result<Version, DbError> {
        let row = self
            .pool
            .call(|c| {
                c.query_row(
                    "SELECT version_major, version_minor, version_patch, build_number \
                     FROM migrations WHERE state = ?1 \
                     ORDER BY version_major DESC, version_minor DESC, version_patch DESC, build_number DESC \
                     LIMIT 1",
                    [State(MigrationState::Done)],
                    |r| {
                        Ok(Version {
                            major: r.get(0)?,
                            minor: r.get(1)?,
                            patch: r.get(2)?,
                            build_number: r.get(3)?,
                        })
                    },
                )
                .optional()
            })
            .await?;
        Ok(row.unwrap_or_default())
    }

    /// Runs one script in a transaction and records the outcome.
    async fn run_migration(
        &self,
        migration_def: &MigrationDef,
        new_state: MigrationState,
    ) -> Result<(), DbError> {
        let db = self;
        let database = &db.id;
        let version = migration_def.version();
        let mut conn = db.pool.get().await?;

        log::trace!("Migrator [{database}]: [{version}]: recording start.");
        let (file_name, file_hash, breaking) = (
            migration_def.file_name.clone(),
            migration_def.file_hash.clone(),
            migration_def.breaking,
        );
        let id: i64 = conn
            .call(move |c| {
                c.query_row(
                    "INSERT INTO migrations (\
                        version_major, version_minor, version_patch, build_number, \
                        file_name, file_hash, start_time, state, breaking) \
                     VALUES ( ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9 ) \
                     ON CONFLICT (version_major, version_minor, version_patch, build_number) \
                     DO UPDATE SET file_name = ?5, file_hash = ?6, start_time = ?7, finish_time = NULL, state = ?8, breaking = ?9 \
                     RETURNING id",
                    params![
                        version.major,
                        version.minor,
                        version.patch,
                        version.build_number,
                        file_name,
                        file_hash,
                        SqlTime(Local::now()),
                        State(MigrationState::Started),
                        breaking,
                    ],
                    |r| r.get(0),
                )
            })
            .await?;
        let script = str::from_utf8(migration_def.data.as_ref())?.to_string();

        log::trace!("Migrator [{database}]: [{version}]: running script.");
        let mut tx = conn.begin().await?;
        let applied = tx
            .call(move |c| {
                // Migration scripts are embedded in the binary, so they're trusted.
                c.execute_batch(&script)?;
                c.execute(
                    "UPDATE migrations SET state = ?1, finish_time = ?2 WHERE id = ?3",
                    params![State(new_state), SqlTime(Local::now()), id],
                )
            })
            .await;

        match applied {
            Ok(_) => {
                tx.commit().await?;
                Ok(())
            }
            Err(e) => {
                drop(tx);
                conn.call(move |c| {
                    c.execute(
                        "UPDATE migrations SET state = ?1, finish_time = ?2 WHERE id = ?3",
                        params![State(MigrationState::Error), SqlTime(Local::now()), id],
                    )
                })
                .await?;
                Err(DbError::from(e))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::migrator::Migrator;

    fn def(name: &str, sql: &'static str) -> MigrationDef {
        MigrationDef::from_bytes(name.to_string(), sql.as_bytes()).unwrap()
    }

    async fn temp_db(dir: &tempfile::TempDir) -> Database {
        let path = dir.path().join("test.db");
        build_db("test", DbConfig::at(&path.to_string_lossy()))
            .await
            .unwrap()
    }

    async fn tables(db: &Database) -> Vec<String> {
        db.pool
            .call(|c| {
                c.prepare(
                    "SELECT name FROM sqlite_master WHERE type = 'table' \
                     AND name NOT IN ('migrations', 'sqlite_sequence') ORDER BY name",
                )?
                .query_map([], |r| r.get(0))?
                .collect()
            })
            .await
            .unwrap()
    }

    fn ups() -> Vec<MigrationDef> {
        // Deliberately unsorted, and 0.10 vs 0.9 exercises version ordering:
        // b is created from a, so it fails if run first.
        vec![
            def("0.10.0-1.up.sql", "CREATE TABLE b AS SELECT * FROM a;"),
            def("0.9.0-1.up.sql", "CREATE TABLE a (id INTEGER);"),
        ]
    }

    fn downs() -> Vec<MigrationDef> {
        vec![
            def("0.9.0-1.down.sql", "DROP TABLE a;"),
            def("0.10.0-1.down.sql", "DROP TABLE b;"),
        ]
    }

    /// Rolling upgrades: a newer build's expand-only migrations leave the
    /// schema usable by an older one; a breaking one raises the floor past
    /// it, and the older build refuses the schema.
    #[tokio::test]
    async fn an_older_build_works_on_a_newer_schema_down_to_its_floor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let path = path.to_string_lossy().into_owned();
        let migrations = |ups: Vec<MigrationDef>| {
            crate::db::Migrations::default().with("sqlite", ups, Vec::new())
        };
        let v1 = || vec![def("1.0.0-1.up.sql", "CREATE TABLE a (id INTEGER);")];
        let v2 = || {
            let mut ups = v1();
            ups.push(def("1.0.0-2.up.sql", "ALTER TABLE a ADD COLUMN b TEXT;"));
            ups
        };
        let v3 = || {
            let mut ups = v2();
            ups.push(def(
                "1.0.0-3.up.sql",
                "-- flwrs:breaking\nALTER TABLE a DROP COLUMN b;",
            ));
            ups
        };
        let open = |ups| crate::db::build_db_at("test", &path, migrations(ups), None);

        let old = open(v1()).await.unwrap();
        let newer = open(v2()).await.unwrap();
        let state = newer.compat().await.unwrap();
        assert_eq!(state.current, Version::new(1, 0, 0, 2));
        assert_eq!(state.floor, Version::default());
        // The older build, already running and started again: still fine.
        let seen = old.compat().await.unwrap();
        assert_eq!(seen.known, Version::new(1, 0, 0, 1));
        assert!(seen.compatible());
        open(v1()).await.unwrap();

        open(v3()).await.unwrap();
        let seen = old.compat().await.unwrap();
        assert_eq!(seen.floor, Version::new(1, 0, 0, 3));
        assert!(
            !seen.compatible(),
            "the running older build sees it can't go on"
        );
        let refused = open(v2()).await.err().expect("refused below the floor");
        assert!(
            matches!(refused, DbError::Incompatible { known, floor, .. }
                if known == Version::new(1, 0, 0, 2) && floor == Version::new(1, 0, 0, 3)),
            "{refused}"
        );
    }

    /// A `migrations` table made before the `breaking` column gets it.
    #[tokio::test]
    async fn an_old_migrations_table_gets_the_breaking_column() {
        let dir = tempfile::tempdir().unwrap();
        let db = temp_db(&dir).await;
        db.pool
            .call(|c| {
                c.execute_batch(
                    "CREATE TABLE migrations (id INTEGER PRIMARY KEY AUTOINCREMENT, \
                     version_major INTEGER NOT NULL, version_minor INTEGER NOT NULL, \
                     version_patch INTEGER NOT NULL, build_number INTEGER NOT NULL, \
                     file_name TEXT NOT NULL, file_hash TEXT NOT NULL, start_time DATETIME NOT NULL, \
                     finish_time DATETIME NULL, state INTEGER NOT NULL)",
                )
            })
            .await
            .unwrap();
        let migrator = Migrator::new(&db, ups(), downs()).await.unwrap();
        migrator.migrate_up(&db, None).await.unwrap();
        assert_eq!(db.compat_floor().await.unwrap(), Version::default());
        assert_eq!(
            db.current_version().await.unwrap(),
            Version::new(0, 10, 0, 1)
        );
    }

    #[test]
    fn a_database_file_goes_in_its_stores_folder() {
        let store = crate::store::SqliteStore {
            dir: Some("/data".into()),
        };
        let placed = |filename: Option<&str>| {
            DbConfig {
                store: Some("local".into()),
                filename: filename.map(str::to_string),
                schema: None,
            }
            .placed("main", &store)
            .filename
            .map(std::path::PathBuf::from)
        };
        // As paths: Windows joins with its own separator.
        assert_eq!(placed(None), Some("/data/main.db".into()));
        assert_eq!(placed(Some("db/x.db")), Some("/data/db/x.db".into()));
        assert_eq!(placed(Some("/abs/x.db")), Some("/abs/x.db".into()));
    }

    #[tokio::test]
    async fn creates_missing_parent_folders() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/deeper/test.db");
        build_db("test", DbConfig::at(&path.to_string_lossy()))
            .await
            .unwrap();
        assert!(path.exists());
    }

    #[tokio::test]
    async fn migrates_up_in_version_order_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let db = temp_db(&dir).await;
        let migrator = Migrator::new(&db, ups(), downs()).await.unwrap();
        migrator.migrate_up(&db, None).await.unwrap();
        assert_eq!(tables(&db).await, vec!["a", "b"]);
        assert_eq!(
            migrator.current_version(&db).await.unwrap(),
            Version::new(0, 10, 0, 1)
        );

        // running again is a no-op
        migrator.migrate_up(&db, None).await.unwrap();
        assert_eq!(tables(&db).await, vec!["a", "b"]);
    }

    #[tokio::test]
    async fn migrates_up_to_target_then_down() {
        let dir = tempfile::tempdir().unwrap();
        let db = temp_db(&dir).await;
        let migrator = Migrator::new(&db, ups(), downs()).await.unwrap();

        migrator
            .migrate_up(&db, Some(Version::new(0, 9, 0, 1)))
            .await
            .unwrap();
        assert_eq!(tables(&db).await, vec!["a"]);

        migrator.migrate_up(&db, None).await.unwrap();
        assert_eq!(tables(&db).await, vec!["a", "b"]);

        migrator
            .migrate_down(&db, Version::new(0, 9, 0, 1))
            .await
            .unwrap();
        assert_eq!(tables(&db).await, vec!["a"]);
        assert_eq!(
            migrator.current_version(&db).await.unwrap(),
            Version::new(0, 9, 0, 1)
        );

        migrator
            .migrate_down(&db, Version::default())
            .await
            .unwrap();
        assert!(tables(&db).await.is_empty());
    }

    #[tokio::test]
    async fn failed_migration_rolls_back_the_whole_run() {
        let dir = tempfile::tempdir().unwrap();
        let db = temp_db(&dir).await;
        let mut up = ups();
        up.push(def(
            "1.0.0-1.up.sql",
            "CREATE TABLE c (id INTEGER); THIS IS NOT SQL;",
        ));
        let mut down = downs();
        down.push(def("1.0.0-1.down.sql", "DROP TABLE c;"));

        let migrator = Migrator::new(&db, up, down).await.unwrap();
        assert!(migrator.migrate_up(&db, None).await.is_err());
        // c never committed (transaction); a and b were rolled back by their downs
        assert!(tables(&db).await.is_empty());
        assert_eq!(
            migrator.current_version(&db).await.unwrap(),
            Version::default()
        );
    }

    #[tokio::test]
    async fn failed_migration_keeps_earlier_runs() {
        let dir = tempfile::tempdir().unwrap();
        let db = temp_db(&dir).await;
        Migrator::new(&db, ups(), downs())
            .await
            .unwrap()
            .migrate_up(&db, None)
            .await
            .unwrap();

        let mut up = ups();
        up.push(def("1.0.0-1.up.sql", "NOT SQL;"));
        let migrator = Migrator::new(&db, up, downs()).await.unwrap();
        assert!(migrator.migrate_up(&db, None).await.is_err());
        // only this run is rolled back; the schema from the earlier run stays
        assert_eq!(tables(&db).await, vec!["a", "b"]);
        assert_eq!(
            migrator.current_version(&db).await.unwrap(),
            Version::new(0, 10, 0, 1)
        );
    }
}
