//! The SQL writer checked with trellis against a PostgreSQL server: the
//! protocol audit, the behaviour tests and the configurator's tests in
//! `tests/trellis/`, against the binaries cargo built for this test. The PostgreSQL ones run
//! when `FLWRS_TEST_POSTGRES` names a server (a URL), each in a schema of its
//! own (dropped afterwards), and are skipped otherwise; the SQLite ones
//! (`sqlite_*`) always run, each on a file of its own; the MySQL / MariaDB
//! ones (`mysql_*`) run on each server `FLWRS_TEST_MYSQL` and
//! `FLWRS_TEST_MARIADB` name, each in a fresh database.

use flwrs_plugin_kit::sql::Credentials;
use flwrs_plugin_kit::sql::postgres::{Postgres, test_config};
use flwrs_plugin_kit::sql::postgres::{execute, query};
use flwrs_trellis::{Audit, Outcome, Target, Tester};
use flwrs_types::value::Value;
use std::path::{Path, PathBuf};

fn target() -> Target {
    Target::from_package(Path::new(env!("CARGO_MANIFEST_DIR")))
        .unwrap()
        .with_executable(env!("CARGO_BIN_EXE_flwrs-sql-sink"))
        .with_configurator_executable(env!("CARGO_BIN_EXE_flwrs-sql-sink-config"))
}

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/trellis")
}

/// A schema with the tables the test files use; dropped when dropped.
struct Db {
    pg: Postgres,
    url: String,
    schema: String,
    /// Drops the schema when the test ends.
    _cleanup: flwrs_plugin_kit::sql::testing::Cleanup,
}

impl Db {
    async fn new() -> Option<Db> {
        // (The test files name no pooler.)
        let Some(config) = test_config().and_then(|c| c.direct()) else {
            eprintln!("FLWRS_TEST_POSTGRES isn't set: skipped");
            return None;
        };
        let pg = Postgres::connect(&config, &Credentials::default())
            .await
            .unwrap();
        let schema = flwrs_plugin_kit::sql::testing::test_name();
        let client = pg.client().await.unwrap();
        for sql in [
            format!("CREATE SCHEMA {schema}"),
            format!("CREATE TABLE {schema}.log (event_id text PRIMARY KEY, body jsonb NOT NULL)"),
            format!(
                "CREATE TABLE {schema}.readings (id text PRIMARY KEY, device text NOT NULL, value float8)"
            ),
        ] {
            execute(&client, &sql, &[]).await.unwrap();
        }
        Some(Db {
            pg,
            _cleanup: flwrs_plugin_kit::sql::postgres::drop_later(&config, &schema),
            url: config.url,
            schema,
        })
    }

    /// The URL with the schema first on the search path (the configured
    /// statements name tables without it, so they're the same every run).
    fn url_in_schema(&self) -> String {
        let sep = if self.url.contains('?') { '&' } else { '?' };
        format!("{}{sep}options=-csearch_path%3D{}", self.url, self.schema)
    }

    fn tester(&self) -> Tester {
        Tester::new(target())
            .var("pg", self.url_in_schema())
            .var("schema", &self.schema)
            .update(std::env::var_os("FLWRS_UPDATE").is_some())
    }

    async fn drop(self) {
        let client = self.pg.client().await.unwrap();
        execute(
            &client,
            &format!("DROP SCHEMA {} CASCADE", self.schema),
            &[],
        )
        .await
        .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn follows_the_plugin_protocol() {
    let Some(db) = Db::new().await else { return };
    let text = std::fs::read_to_string(dir().join("statement.json"))
        .unwrap()
        .replace("${pg}", &db.url_in_schema())
        .replace("${schema}", &db.schema);
    let target = target()
        .with_launch_args(serde_json::from_str(&text).unwrap())
        .unwrap();
    let results = Audit::new(target).run().await;
    db.drop().await;
    assert!(
        results.iter().all(|r| r.outcome == Outcome::Pass),
        "{}",
        flwrs_trellis::report(&results)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn behaves() {
    let Some(db) = Db::new().await else { return };
    let mut results = vec![];
    for file in [
        "table.test.toml",
        "statement.test.toml",
        "table.configure.toml",
        "default_columns.configure.toml",
        "bad_column.configure.toml",
    ] {
        results.push(db.tester().run_file(&dir().join(file)).await);
    }
    // What the test files wrote.
    let count = |table: &str| {
        let sql = format!("SELECT count(*) FROM {}.{table}", db.schema);
        let pg = &db.pg;
        async move {
            let client = pg.client().await.unwrap();
            let rows = query(&client, &sql, &[]).await.unwrap();
            rows[0][0].clone()
        }
    };
    let counts = (count("readings").await, count("log").await);
    db.drop().await;
    // a and b once each; a, b and the event without a device in the log.
    assert_eq!(counts, (Value::I64(2), Value::I64(3)));
    for result in results {
        assert_eq!(
            result.outcome,
            Outcome::Pass,
            "{}",
            flwrs_trellis::testing::report(std::slice::from_ref(&result))
        );
    }
}

const SQLITE_SETUP: &str =
    "CREATE TABLE log (event_id TEXT PRIMARY KEY, body TEXT NOT NULL CHECK (json_valid(body)));
     CREATE TABLE readings (id TEXT PRIMARY KEY, device TEXT NOT NULL, value REAL);";
const AUDIT_ARGS: &str = "sqlite_statement.json";

/// A SQLite file with `setup` run, and its path as test files take it
/// (`${sqlite}`; forward slashes, which SQLite takes everywhere). These
/// tests need no server, so they always run.
fn sqlite(setup: &str) -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let config = flwrs_plugin_kit::sql::sqlite::test_database(dir.path(), setup);
    (dir, config.path.replace('\\', "/"))
}

fn sqlite_tester(path: &str) -> Tester {
    Tester::new(target())
        .var("sqlite", path)
        .update(std::env::var_os("FLWRS_UPDATE").is_some())
}

#[tokio::test(flavor = "multi_thread")]
async fn follows_the_plugin_protocol_with_sqlite() {
    let (_dir, path) = sqlite(SQLITE_SETUP);
    let text = std::fs::read_to_string(dir().join(AUDIT_ARGS))
        .unwrap()
        .replace("${sqlite}", &path);
    let target = target()
        .with_launch_args(serde_json::from_str(&text).unwrap())
        .unwrap();
    let results = Audit::new(target).run().await;
    assert!(
        results.iter().all(|r| r.outcome == Outcome::Pass),
        "{}",
        flwrs_trellis::report(&results)
    );
}

/// Runs the test files against `path`.
async fn run_sqlite(path: &str, files: &[&str]) {
    for file in files {
        let result = sqlite_tester(path).run_file(&dir().join(file)).await;
        assert_eq!(
            result.outcome,
            Outcome::Pass,
            "{}",
            flwrs_trellis::testing::report(std::slice::from_ref(&result))
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn behaves_with_sqlite() {
    let (_dir, path) = sqlite(SQLITE_SETUP);
    run_sqlite(
        &path,
        &[
            "sqlite_table.test.toml",
            "sqlite_statement.test.toml",
            "sqlite_table.configure.toml",
        ],
    )
    .await;
    // What the test files wrote: a and b once each; a, b and the event
    // without a device in the log.
    let conn = rusqlite::Connection::open(&path).unwrap();
    let count = |table: &str| -> i64 {
        conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!((count("readings"), count("log")), (2, 3));
}

const MYSQL_SETUP: &[&str] = &[
    "CREATE TABLE log (event_id VARCHAR(64) PRIMARY KEY, body JSON NOT NULL)",
    "CREATE TABLE readings (id VARCHAR(64) PRIMARY KEY, device VARCHAR(64) NOT NULL, value DOUBLE)",
];

/// A fresh database on each MySQL / MariaDB server named
/// (`FLWRS_TEST_MYSQL`, `FLWRS_TEST_MARIADB`; none without them), `setup`
/// run in it: (server, its URL as test files take it, `${mysql}`).
async fn mysql(setup: &[&str]) -> Vec<(String, String, flwrs_plugin_kit::sql::testing::Cleanup)> {
    let mut out = vec![];
    for (server, config, cleanup) in flwrs_plugin_kit::sql::mysql::test_configs().await {
        let my = flwrs_plugin_kit::sql::mysql::Mysql::connect(
            &config,
            &flwrs_plugin_kit::sql::Credentials::default(),
        )
        .await
        .unwrap();
        for sql in setup {
            my.execute(sql, vec![]).await.unwrap();
        }
        out.push((server, config.url, cleanup));
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn follows_the_plugin_protocol_with_mysql() {
    for (server, url, _drop) in mysql(MYSQL_SETUP).await {
        let text = std::fs::read_to_string(dir().join("mysql_statement.json"))
            .unwrap()
            .replace("${mysql}", &url);
        let target = target()
            .with_launch_args(serde_json::from_str(&text).unwrap())
            .unwrap();
        let results = Audit::new(target).run().await;
        assert!(
            results.iter().all(|r| r.outcome == Outcome::Pass),
            "{server}: {}",
            flwrs_trellis::report(&results)
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn behaves_with_mysql() {
    for (server, url, _drop) in mysql(MYSQL_SETUP).await {
        for file in [
            "mysql_table.test.toml",
            "mysql_statement.test.toml",
            "mysql_table.configure.toml",
        ] {
            let result = Tester::new(target())
                .var("mysql", &url)
                .update(std::env::var_os("FLWRS_UPDATE").is_some())
                .run_file(&dir().join(file))
                .await;
            assert_eq!(
                result.outcome,
                Outcome::Pass,
                "{server}: {}",
                flwrs_trellis::testing::report(std::slice::from_ref(&result))
            );
        }
        // What the test files wrote: a and b once each; a, b and the event
        // without a device in the log.
        let config = flwrs_plugin_kit::sql::MysqlConfig {
            url,
            tls: flwrs_plugin_kit::sql::TlsMode::Disable,
            max_connections: None,
            connect_timeout_ms: None,
            statement_timeout_ms: None,
            pooler: false,
            direct_url: None,
        };
        let db = flwrs_plugin_kit::sql::mysql::Mysql::connect(
            &config,
            &flwrs_plugin_kit::sql::Credentials::default(),
        )
        .await
        .unwrap();
        let mut counts = vec![];
        for table in ["readings", "log"] {
            let d = db
                .describe_sql(&format!("SELECT count(*) AS n FROM {table}"))
                .await
                .unwrap();
            let rows = db.query(&d.sql, vec![], &d.columns).await.unwrap();
            counts.push(rows[0][0].clone());
        }
        use flwrs_types::value::Value;
        assert_eq!(counts, [Value::I64(2), Value::I64(3)], "{server}");
    }
}
