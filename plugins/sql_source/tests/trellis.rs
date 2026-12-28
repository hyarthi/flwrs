//! The SQL reader checked with trellis against a PostgreSQL server: the
//! protocol audit, the behaviour tests and the configurator's tests in
//! `tests/trellis/`, against the binaries cargo built for this test. The PostgreSQL ones run
//! when `FLWRS_TEST_POSTGRES` names a server (a URL), each in a schema of its
//! own (dropped afterwards), and are skipped otherwise; the SQLite ones
//! (`sqlite_*`) always run, each on a file of its own; the MySQL / MariaDB
//! ones (`mysql_*`) run on each server `FLWRS_TEST_MYSQL` and
//! `FLWRS_TEST_MARIADB` name, each in a fresh database.

use flwrs_plugin_kit::sql::Credentials;
use flwrs_plugin_kit::sql::postgres::execute;
use flwrs_plugin_kit::sql::postgres::{Postgres, test_config};
use flwrs_trellis::{Audit, Outcome, Target, Tester};
use std::path::{Path, PathBuf};

fn target() -> Target {
    Target::from_package(Path::new(env!("CARGO_MANIFEST_DIR")))
        .unwrap()
        .with_executable(env!("CARGO_BIN_EXE_flwrs-sql-source"))
        .with_configurator_executable(env!("CARGO_BIN_EXE_flwrs-sql-source-config"))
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
            format!("CREATE TABLE {schema}.t (id int8 PRIMARY KEY, v text)"),
            format!("INSERT INTO {schema}.t VALUES (1, 'a'), (2, 'b')"),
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
    let text = std::fs::read_to_string(dir().join("all.json"))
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
        "new.test.toml",
        "new.configure.toml",
        "bad_cursor.configure.toml",
    ] {
        results.push(db.tester().run_file(&dir().join(file)).await);
    }
    db.drop().await;
    for result in results {
        assert_eq!(
            result.outcome,
            Outcome::Pass,
            "{}",
            flwrs_trellis::testing::report(std::slice::from_ref(&result))
        );
    }
}

const SQLITE_SETUP: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT);
     INSERT INTO t VALUES (1, 'a'), (2, 'b');";
const AUDIT_ARGS: &str = "sqlite_all.json";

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
            "sqlite_new.test.toml",
            "sqlite_new.configure.toml",
            "sqlite_listen.configure.toml",
        ],
    )
    .await;
}

const MYSQL_SETUP: &[&str] = &[
    "CREATE TABLE t (id BIGINT PRIMARY KEY, v TEXT)",
    "INSERT INTO t VALUES (1, 'a'), (2, 'b')",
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
        let text = std::fs::read_to_string(dir().join("mysql_all.json"))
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
            "mysql_new.test.toml",
            "mysql_new.configure.toml",
            "mysql_listen.configure.toml",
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
    }
}

/// sqlite_new.json on `path`, its cursor kept by `state`.
fn sqlite_with_state(path: &str, state: serde_json::Value) -> Target {
    let text = std::fs::read_to_string(dir().join("sqlite_new.json"))
        .unwrap()
        .replace("${sqlite}", path);
    let mut args: serde_json::Value = serde_json::from_str(&text).unwrap();
    args["state"] = state;
    target().with_launch_args(args).unwrap()
}

async fn run_target(target: Target, file: &str) {
    let result = Tester::new(target).run_file(&dir().join(file)).await;
    assert_eq!(
        result.outcome,
        Outcome::Pass,
        "{}",
        flwrs_trellis::testing::report(std::slice::from_ref(&result))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn keeps_its_cursor_on_the_server() {
    let (_dir, path) = sqlite(SQLITE_SETUP);
    let target = sqlite_with_state(&path, serde_json::json!({"backend": "server"}));
    run_target(target, "node_new.test.toml").await;
}

/// The cursor in the node's own tables, on every database the test
/// variables name; a node started in a fresh folder goes on from it.
#[tokio::test(flavor = "multi_thread")]
async fn keeps_its_cursor_in_a_database() {
    use flwrs_plugin_kit::sql::{mysql, postgres, testing::test_name};
    let mut servers = vec![];
    if let Some(pg) = postgres::test_config().and_then(|c| c.direct()) {
        let schema = test_name();
        let cleanup = postgres::drop_later(&pg, &schema);
        servers.push(("postgres", pg.url.clone(), schema, cleanup));
    }
    for var in ["FLWRS_TEST_MYSQL", "FLWRS_TEST_MARIADB"] {
        let Ok(url) = std::env::var(format!("{var}_DIRECT")).or_else(|_| std::env::var(var)) else {
            continue;
        };
        let schema = test_name();
        let cleanup = mysql::drop_later(&url, &schema);
        servers.push(("mysql", url, schema, cleanup));
    }
    for (kind, url, schema, _cleanup) in servers {
        let (_dir, path) = sqlite(SQLITE_SETUP);
        let state = serde_json::json!({"backend": "database", "database": {
            "connection": {"type": kind, "url": url, "tls": "disable"},
            "schema": schema, "name": "reader"}});
        run_target(
            sqlite_with_state(&path, state.clone()),
            "node_new.test.toml",
        )
        .await;
        run_target(sqlite_with_state(&path, state), "node_moved.test.toml").await;
    }
}
